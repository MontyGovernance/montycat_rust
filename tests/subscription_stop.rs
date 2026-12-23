//! Stopping a subscription must not depend on another event arriving, and a
//! custom key must be sent the way inserts store it.

use montycat::{Engine, Keyspace, PersistentKeyspace};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

const STARTED: &[u8] = b"{\"status\":true,\"message\":\"Subscription started\"}\n";

/// Subscribes to a stub server that confirms and then stays silent. Returns
/// once the confirmation has reached the callback.
async fn quiet_subscription() -> (
    watch::Sender<bool>,
    TcpStream,
    mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let engine = Engine::new(
        "127.0.0.1".into(),
        port,
        "u".into(),
        "p".into(),
        Some("s".into()),
        false,
    );
    let (tx, mut frames) = mpsc::unbounded_channel();
    let stop = PersistentKeyspace::new("k", &engine)
        .subscribe(
            Some(port),
            None,
            None,
            Arc::new(move |frame: &mut [u8]| {
                let _ = tx.send(frame.to_vec());
            }),
        )
        .await
        .unwrap();

    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = [0u8; 1024];
    assert!(socket.read(&mut request).await.unwrap() > 0);
    socket.write_all(STARTED).await.unwrap();
    timeout(Duration::from_secs(5), frames.recv())
        .await
        .unwrap()
        .unwrap();
    (stop, socket, frames)
}

#[tokio::test]
async fn stop_ends_a_quiet_subscription() {
    let (stop, mut socket, _frames) = quiet_subscription().await;

    stop.send(true).unwrap();

    timeout(Duration::from_secs(5), stop.closed())
        .await
        .expect("the subscription kept running after stop");
    let mut rest = Vec::new();
    timeout(Duration::from_secs(5), socket.read_to_end(&mut rest))
        .await
        .expect("the connection stayed open after stop")
        .unwrap();
}

#[tokio::test]
async fn dropping_the_sender_keeps_the_subscription_running() {
    let (stop, mut socket, mut frames) = quiet_subscription().await;

    drop(stop);
    tokio::time::sleep(Duration::from_millis(100)).await;
    socket.write_all(STARTED).await.unwrap();

    timeout(Duration::from_secs(5), frames.recv())
        .await
        .expect("no event after the sender was dropped")
        .expect("the subscription ended when the sender was dropped");
}

#[tokio::test]
async fn a_custom_key_is_sent_hashed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let engine = Engine::new(
        "127.0.0.1".into(),
        port,
        "u".into(),
        "p".into(),
        Some("s".into()),
        false,
    );
    let _stop = PersistentKeyspace::new("k", &engine)
        .subscribe(
            Some(port),
            None,
            Some("watched".into()),
            Arc::new(|_: &mut [u8]| {}),
        )
        .await
        .unwrap();
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = vec![0u8; 1024];
    let read = socket.read(&mut request).await.unwrap();
    let request = String::from_utf8_lossy(&request[..read]).into_owned();
    // xxHash32 of "watched", as every client computes it.
    assert!(request.contains("\"key\":\"4192600117\""), "{request}");
}
