use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt, stream::BoxStream};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::{self, timeout};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

/// Subscribe to both USD markets on Kraken WebSocket v1 (BTC is named XBT).
pub fn connect(url: Url) -> Result<PriceUpdates> {
    crate::ticker::connect_timestamped("Kraken", url, connection::new)
}

pub type PriceUpdates = crate::ticker::PriceUpdates<wire::PriceUpdate>;
pub type PriceUpdate = crate::ticker::PriceUpdate<wire::PriceUpdate>;
pub type Error = crate::ticker::Error;

mod connection {
    use super::*;
    use rust_decimal::Decimal;

    const SUBSCRIBE: &str =
        r#"{"event":"subscribe","pair":["XMR/USD","XBT/USD"],"subscription":{"name":"ticker"}}"#;
    const TIMEOUT: Duration = Duration::from_secs(15);

    pub async fn new(
        url: Arc<Url>,
    ) -> Result<BoxStream<'static, Result<(Instant, wire::PriceUpdate), Error>>> {
        let socket = timeout(TIMEOUT, async {
            let (mut socket, _) = tokio_tungstenite::connect_async(&*url).await?;
            socket.send(SUBSCRIBE.into()).await?;
            Ok::<_, tokio_tungstenite::tungstenite::Error>(socket)
        })
        .await
        .context("Kraken subscription timed out")??;

        let stream = futures::stream::try_unfold(
            (socket, Quotes::default()),
            |(mut socket, mut quotes)| async move {
                // Both snapshots are due on subscription, even on a quiet market.
                let initial = quotes.xmr_ask.is_none() || quotes.btc_bid.is_none();
                let deadline = time::Instant::now() + TIMEOUT;
                loop {
                    let frame = if initial {
                        time::timeout_at(deadline, socket.next())
                            .await
                            .map_err(|_| Error::MissingSnapshot)?
                    } else {
                        // Heartbeats keep the socket alive, but never refresh either price.
                        timeout(TIMEOUT, socket.next()).await?
                    };
                    let Some(frame) = frame else {
                        return Ok(None);
                    };
                    match frame? {
                        Message::Text(text) => {
                            if let Some(update) = quotes.parse(&text, Instant::now())? {
                                return Ok(Some((update, (socket, quotes))));
                            }
                        }
                        Message::Close(frame) => return Err(Error::Closed(format!("{frame:?}"))),
                        _ => {}
                    }
                }
            },
        );
        Ok(stream.boxed())
    }

    #[derive(Default)]
    struct Quotes {
        xmr_ask: Option<(Instant, Decimal)>,
        btc_bid: Option<(Instant, Decimal)>,
    }

    impl Quotes {
        #[allow(clippy::result_large_err)]
        fn parse(
            &mut self,
            text: &str,
            now: Instant,
        ) -> Result<Option<(Instant, wire::PriceUpdate)>, Error> {
            use wire::{Event, Pair, Ticker};
            if text.trim_start().starts_with('{') {
                match serde_json::from_str(text)? {
                    Event::Error { error_message } => return Err(Error::Server(error_message)),
                    Event::SubscriptionStatus {
                        status,
                        error_message,
                    } if status != "subscribed" => {
                        return Err(Error::Subscription(status, error_message));
                    }
                    _ => return Ok(None),
                }
            }
            let Ticker(_, data, _, pair) = serde_json::from_str(text)?;
            match pair {
                Pair::Xmr => self.xmr_ask = Some((now, data.ask.0)),
                Pair::Btc => self.btc_bid = Some((now, data.bid.0)),
            }
            let (Some((xmr_time, ask)), Some((btc_time, bid))) = (self.xmr_ask, self.btc_bid)
            else {
                return Ok(None);
            };
            // Sell BTC for USD at the bid, then buy XMR at the ask.
            let ask = crate::cross_rate::cross_rate(ask, bid)?;
            Ok(Some((xmr_time.min(btc_time), wire::PriceUpdate { ask })))
        }
    }

    #[derive(Debug, thiserror::Error)]
    pub enum Error {
        #[error("Kraken websocket closed: {0}")]
        Closed(String),
        #[error("Kraken subscription failed: {0} {1:?}")]
        Subscription(String, Option<String>),
        #[error("Kraken server error: {0}")]
        Server(String),
        #[error("Timed out waiting for both Kraken ticker snapshots")]
        MissingSnapshot,
        #[error("Kraken websocket was silent for 15 seconds")]
        Timeout(#[from] tokio::time::error::Elapsed),
        #[error(transparent)]
        WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
        #[error(transparent)]
        Parse(#[from] serde_json::Error),
        #[error(transparent)]
        CrossRate(#[from] crate::cross_rate::Error),
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const XMR: &str = r#"[1,{"a":["441.13",7,"7.35"],"b":["440",2,"2"]},"ticker","XMR/USD"]"#;
        const BTC: &str =
            r#"[2,{"a":["60000",1,"1"],"b":["59242.21",7,"7.57"]},"ticker","XBT/USD"]"#;

        #[test]
        fn ask_uses_the_older_leg_even_when_btc_keeps_trading() {
            let mut quotes = Quotes::default();
            let start = Instant::now();
            let later = start + Duration::from_secs(601);
            assert!(quotes.parse(XMR, start).unwrap().is_none());
            let (time, update) = quotes.parse(BTC, later).unwrap().unwrap();
            assert_eq!(time, start);
            assert_eq!(update.ask.to_sat(), 744_622);
            assert!(
                quotes
                    .parse(r#"{"event":"heartbeat"}"#, later)
                    .unwrap()
                    .is_none()
            );
            let (time, update) = quotes
                .parse(&BTC.replace("59242.21", "50000"), later)
                .unwrap()
                .unwrap();
            assert_eq!(time, start);
            assert_eq!(update.ask.to_sat(), 882_260);
            let (time, _) = quotes.parse(XMR, later).unwrap().unwrap();
            assert_eq!(time, later);
        }

        #[test]
        fn rejects_invalid_quotes_and_subscription_failures() {
            let mut quotes = Quotes::default();
            let now = Instant::now();
            assert!(quotes.parse(BTC, now).unwrap().is_none());
            assert!(quotes.parse(&XMR.replace("441.13", "0"), now).is_err());
            assert!(
                quotes
                    .parse(&XMR.replace("XMR/USD", "XMR/XBT"), now)
                    .is_err()
            );
            assert!(quotes.parse(&XMR.replace("ticker", "trade"), now).is_err());
            assert!(matches!(
                quotes.parse(
                    r#"{"event":"subscriptionStatus","status":"error","errorMessage":"bad pair"}"#,
                    now
                ),
                Err(Error::Subscription(..))
            ));
            assert!(matches!(
                quotes.parse(r#"{"event":"error","errorMessage":"bad request"}"#, now),
                Err(Error::Server(_))
            ));
        }
    }
}

pub mod wire {
    use rust_decimal::Decimal;
    use serde::{Deserialize, de::IgnoredAny};

    #[derive(Clone, Debug)]
    pub struct PriceUpdate {
        pub ask: bitcoin::Amount,
    }

    #[derive(Deserialize)]
    #[serde(tag = "event", rename_all = "camelCase")]
    pub(super) enum Event {
        SubscriptionStatus {
            status: String,
            #[serde(rename = "errorMessage")]
            error_message: Option<String>,
        },
        Error {
            #[serde(rename = "errorMessage")]
            error_message: String,
        },
        #[serde(other)]
        Other,
    }

    #[derive(Deserialize)]
    pub(super) struct Ticker(pub IgnoredAny, pub Data, pub Channel, pub Pair);

    #[derive(Deserialize)]
    pub(super) enum Channel {
        #[serde(rename = "ticker")]
        Ticker,
    }

    #[derive(Deserialize)]
    pub(super) enum Pair {
        #[serde(rename = "XMR/USD")]
        Xmr,
        #[serde(rename = "XBT/USD")]
        Btc,
    }

    #[derive(Deserialize)]
    pub(super) struct Data {
        #[serde(rename = "a")]
        pub ask: (Decimal, IgnoredAny, IgnoredAny),
        #[serde(rename = "b")]
        pub bid: (Decimal, IgnoredAny, IgnoredAny),
    }
}
