use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use swap_feed::kraken;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{advance, pause, resume, timeout};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

async fn accept(listener: &TcpListener) -> WebSocketStream<TcpStream> {
    let (stream, _) = listener.accept().await.unwrap();
    let mut ws = accept_async(stream).await.unwrap();
    let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&request).unwrap(),
        json!({
            "event":"subscribe","pair":["XMR/USD","XBT/USD"],"subscription":{"name":"ticker"}
        })
    );
    ws.send(r#"{"event":"subscriptionStatus","status":"subscribed","pair":"XMR/USD"}"#.into())
        .await
        .unwrap();
    ws
}

#[tokio::test]
async fn reconnects_after_close_and_silence_with_fresh_quotes() {
    timeout(Duration::from_secs(30), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let mut feed = kraken::connect(url).unwrap();
        let mut ws = accept(&listener).await;
        let xmr = r#"[1,{"a":["500",1,"1"],"b":["490",1,"1"]},"ticker","XMR/USD"]"#;
        let btc = r#"[2,{"a":["51000",1,"1"],"b":["50000",1,"1"]},"ticker","XBT/USD"]"#;
        ws.send(btc.into()).await.unwrap();
        ws.send(xmr.into()).await.unwrap();
        assert_eq!(
            feed.wait_for_next_update()
                .await
                .unwrap()
                .unwrap()
                .1
                .ask
                .to_sat(),
            1_000_000
        );
        ws.close(None).await.unwrap();
        assert!(matches!(
            feed.wait_for_next_update().await.unwrap(),
            Err(kraken::Error::TemporaryFailure(_))
        ));

        let mut ws = accept(&listener).await;
        ws.send(xmr.into()).await.unwrap();
        // Wait until the client has processed the first leg.
        ws.send(Message::Ping(vec![1])).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::Pong(vec![1]));
        assert!(feed.latest_update().is_err());
        ws.send(btc.replace("50000", "100000").into())
            .await
            .unwrap();
        assert_eq!(
            feed.wait_for_next_update()
                .await
                .unwrap()
                .unwrap()
                .1
                .ask
                .to_sat(),
            500_000
        );

        pause();
        advance(Duration::from_secs(16)).await;
        resume();
        assert!(matches!(
            feed.wait_for_next_update().await.unwrap(),
            Err(kraken::Error::TemporaryFailure(_))
        ));
        let _reconnected = accept(&listener).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn heartbeats_do_not_extend_the_initial_snapshot_deadline() {
    timeout(Duration::from_secs(30), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let mut feed = kraken::connect(url).unwrap();
        let mut ws = accept(&listener).await;
        pause();
        advance(Duration::from_secs(10)).await;
        resume();
        ws.send(r#"{"event":"heartbeat"}"#.into()).await.unwrap();
        ws.send(Message::Ping(vec![2])).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::Pong(vec![2]));
        pause();
        advance(Duration::from_secs(6)).await;
        resume();
        let Err(kraken::Error::TemporaryFailure(error)) =
            feed.wait_for_next_update().await.unwrap()
        else {
            panic!("expected an initial snapshot timeout");
        };
        assert!(error.to_string().contains("both Kraken ticker snapshots"));
    })
    .await
    .unwrap();
}
