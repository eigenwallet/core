use super::event_loop::EventLoopService;
use crate::network::quote::BidQuote;
use anyhow::{Context, Result};
use futures::FutureExt;
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{ACCESS_CONTROL_ALLOW_ORIGIN, ALLOW, CACHE_CONTROL, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use libp2p::PeerId;
use serde::Serialize;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use swap_p2p::futures_util::BoundedKeyedFutures;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::task::AbortOnDropHandle;

const MAX_CONNECTIONS: usize = 128;
const MAX_CONNECTIONS_PER_IP: usize = 32;
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(20);

struct QuoteRequests {
    pending: Notify,
    replies: watch::Sender<Option<Response<Full<Bytes>>>>,
}

impl QuoteRequests {
    fn new() -> Self {
        Self {
            pending: Notify::new(),
            replies: watch::channel(None).0,
        }
    }

    fn subscribe(&self) -> watch::Receiver<Option<Response<Full<Bytes>>>> {
        let reply = self.replies.subscribe();
        self.pending.notify_one();
        reply
    }
}

#[derive(Serialize)]
struct QuoteResponse<'a> {
    peer_id: String,
    quote: &'a BidQuote,
}

pub async fn start(
    bind: (String, u16),
    peer_id: PeerId,
    service: EventLoopService,
) -> Result<AbortOnDropHandle<()>> {
    let listener = TcpListener::bind(bind)
        .await
        .context("Failed to bind the quote HTTP server")?;
    let addr = listener.local_addr()?;
    tracing::info!(%addr, %peer_id, "Quote HTTP server listening");
    Ok(AbortOnDropHandle::new(tokio::spawn(serve(
        listener, peer_id, service,
    ))))
}

async fn serve(listener: TcpListener, peer_id: PeerId, service: EventLoopService) {
    let requests = Arc::new(QuoteRequests::new());
    let replies = serve_quotes(requests.clone(), peer_id, service);
    tokio::pin!(replies);
    let mut connections = BoundedKeyedFutures::new(MAX_CONNECTIONS_PER_IP, CONNECTION_TIMEOUT);
    let mut active = 0;
    let mut retry_at = None;
    loop {
        tokio::select! {
            _ = &mut replies => break,
            (_, result) = connections.next() => {
                active -= 1;
                if let Err(error) = result {
                    tracing::debug!(%error, "Quote HTTP connection timed out");
                }
            }
            result = async {
                if let Some(deadline) = retry_at {
                    sleep_until(deadline).await;
                }
                listener.accept().await
            }, if active < MAX_CONNECTIONS => {
                match result {
                    Ok((stream, addr)) => {
                        retry_at = None;
                        if connections.try_push(addr.ip(), serve_connection(stream, requests.clone())) {
                            active += 1;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Failed to accept quote HTTP connection");
                        retry_at = Some(Instant::now() + Duration::from_secs(1));
                    }
                }
            }
        }
    }
}

async fn serve_connection(stream: TcpStream, requests: Arc<QuoteRequests>) {
    let handler = service_fn(move |request| handle_request(request, requests.clone()));
    if let Err(error) = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .keep_alive(false)
        .max_buf_size(16 * 1024)
        .serve_connection(TokioIo::new(stream), handler)
        .await
    {
        tracing::debug!(%error, "Quote HTTP connection closed with an error");
    }
}

async fn handle_request(
    request: Request<Incoming>,
    requests: Arc<QuoteRequests>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    if request.uri().path() != "/quote" || request.uri().query().is_some() {
        return Ok(response(StatusCode::NOT_FOUND, Bytes::new()));
    }
    if request.method() != Method::GET {
        return Ok(response(StatusCode::METHOD_NOT_ALLOWED, Bytes::new()));
    }

    let mut reply = requests.subscribe();
    if let Ok(Ok(())) = timeout(REQUEST_TIMEOUT, reply.changed()).await
        && let Some(response) = reply.borrow().clone()
    {
        return Ok(response);
    }
    Ok(quote_error(StatusCode::SERVICE_UNAVAILABLE))
}

// Keep one request in the event loop even if all HTTP clients disconnect.
async fn serve_quotes(requests: Arc<QuoteRequests>, peer_id: PeerId, service: EventLoopService) {
    loop {
        requests.pending.notified().await;
        if requests.replies.receiver_count() == 0 {
            continue;
        }
        let response = current_quote(peer_id, &service).await;
        // Subscribers that arrived during the lookup share this reply.
        let _ = requests.pending.notified().now_or_never();
        let _ = requests.replies.send(Some(response));
    }
}

async fn current_quote(peer_id: PeerId, service: &EventLoopService) -> Response<Full<Bytes>> {
    let quote = match service.get_current_quote().await {
        Ok(quote) => quote,
        Err(error) => {
            tracing::debug!(error = %format!("{error:#}"), "HTTP quote unavailable");
            return quote_error(StatusCode::SERVICE_UNAVAILABLE);
        }
    };
    match serde_json::to_vec(&QuoteResponse {
        peer_id: peer_id.to_string(),
        quote: &quote,
    }) {
        Ok(body) => response(StatusCode::OK, Bytes::from(body)),
        Err(error) => {
            tracing::error!(%error, "Failed to serialize the HTTP quote");
            quote_error(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn quote_error(status: StatusCode) -> Response<Full<Bytes>> {
    response(
        status,
        Bytes::from_static(br#"{"error":"quote unavailable"}"#),
    )
}

fn response(status: StatusCode, body: Bytes) -> Response<Full<Bytes>> {
    let mut builder = Response::builder()
        .status(status)
        .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    if !body.is_empty() {
        builder = builder.header(CONTENT_TYPE, "application/json; charset=utf-8");
    }
    if status == StatusCode::METHOD_NOT_ALLOWED {
        builder = builder.header(ALLOW, "GET");
    }
    if status == StatusCode::OK {
        builder = builder
            .header(
                CACHE_CONTROL,
                "public, max-age=0, s-maxage=5, must-revalidate",
            )
            .header(
                "cloudflare-cdn-cache-control",
                "public, max-age=5, must-revalidate",
            );
    } else {
        builder = builder.header(CACHE_CONTROL, "no-store");
    }
    builder
        .body(Full::new(body))
        .expect("valid HTTP response headers")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asb::event_loop::EventLoopRequest;
    use crate::network::quote::ReserveProofWithAddress;
    use monero_address::MoneroAddress;
    use swap_core::bitcoin::Amount;
    use tokio::sync::mpsc;

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn only_get_quote_reaches_the_asb_and_only_success_is_cacheable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let peer_id = PeerId::random();
        let (sender, mut requests) = mpsc::unbounded_channel();
        let _server = AbortOnDropHandle::new(tokio::spawn(serve(
            listener,
            peer_id,
            EventLoopService::new(sender),
        )));
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(TEST_TIMEOUT)
            .build()
            .unwrap();

        for (method, path, status) in [
            (Method::GET, "/metrics", StatusCode::NOT_FOUND),
            (Method::GET, "/quote?amount=1", StatusCode::NOT_FOUND),
            (Method::POST, "/quote", StatusCode::METHOD_NOT_ALLOWED),
        ] {
            let response = client
                .request(method, format!("{url}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
            assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        }
        assert!(requests.is_empty());

        let address = "44Ato7HveWidJYUAVw5QffEcEtSH1DwzSP3FPPkHxNAS4LX9CqgucphTisH978FLHE34YNEx7FcbBfQLQUU8m3NUC4VqsRa";
        let quote = BidQuote {
            price: Amount::from_sat(150_000),
            min_quantity: Amount::from_sat(20_000),
            max_quantity: Amount::from_sat(500_000),
            reserve_proof: Some(ReserveProofWithAddress {
                address: MoneroAddress::from_str_with_unchecked_network(address).unwrap(),
                proof: "test proof".into(),
                message: peer_id.to_string(),
            }),
            ..BidQuote::ZERO
        };
        let request = || client.get(format!("{url}/quote")).send();
        let (response, ()) = tokio::join!(request(), async {
            let EventLoopRequest::GetCurrentQuote { respond_to } =
                timeout(TEST_TIMEOUT, requests.recv())
                    .await
                    .unwrap()
                    .unwrap()
            else {
                panic!("expected a quote request")
            };
            respond_to.send(Ok(Arc::new(quote))).unwrap();
        });
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(
            response.headers()[CACHE_CONTROL],
            "public, max-age=0, s-maxage=5, must-revalidate"
        );
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            serde_json::json!({
                "peer_id": peer_id.to_string(),
                "quote": {
                    "price": 150_000,
                    "min_quantity": 20_000,
                    "max_quantity": 500_000,
                    "refund_policy": {"type": "FullRefund"},
                    "reserve_proof": {
                        "address": address,
                        "proof": "test proof",
                        "message": peer_id.to_string(),
                    },
                },
            })
        );

        drop(requests);
        let response = request().await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        assert_eq!(
            response.text().await.unwrap(),
            r#"{"error":"quote unavailable"}"#
        );
    }

    #[tokio::test]
    async fn disconnected_clients_do_not_queue_more_work_in_the_event_loop() {
        let (sender, mut requests) = mpsc::unbounded_channel();
        let http = Arc::new(QuoteRequests::new());
        let _worker = AbortOnDropHandle::new(tokio::spawn(serve_quotes(
            http.clone(),
            PeerId::random(),
            EventLoopService::new(sender),
        )));
        let first = http.subscribe();
        let EventLoopRequest::GetCurrentQuote { respond_to } =
            timeout(TEST_TIMEOUT, requests.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected a quote request")
        };
        drop(first);
        for _ in 0..MAX_CONNECTIONS {
            drop(http.subscribe());
        }
        let mut second = http.subscribe();
        assert_eq!(http.replies.receiver_count(), 1);
        respond_to.send(Ok(Arc::new(BidQuote::ZERO))).unwrap();
        timeout(TEST_TIMEOUT, second.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.borrow().as_ref().unwrap().status(), StatusCode::OK);
        assert!(requests.is_empty());
    }
}
