use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use localtunnel_client::{broadcast, open_tunnel, ClientConfig};
use localtunnel_server::{start, ServerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

#[tokio::test]
async fn request_goes_through_tls_tunnel() {
    let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_port = local.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = local.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                    )
                    .await;
            });
        }
    });

    let api_port = free_port().await;
    let proxy_port = free_port().await;
    // actix's server future is not Send, so it runs on its own runtime.
    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(start(ServerConfig {
                domain: "127.0.0.1".to_string(),
                api_port,
                secure: false,
                max_sockets: 4,
                proxy_port,
                require_auth: false,
                bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            }))
    });
    timeout(Duration::from_secs(10), async {
        while TcpStream::connect(("127.0.0.1", api_port)).await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("server should start");

    let (shutdown, _) = broadcast::channel(1);
    open_tunnel(ClientConfig {
        server: Some(format!("http://127.0.0.1:{api_port}")),
        subdomain: Some("demo".to_string()),
        local_host: Some("127.0.0.1".to_string()),
        local_port,
        shutdown_signal: shutdown.clone(),
        max_conn: 4,
        credential: None,
        reregister_after: None,
    })
    .await
    .unwrap();

    let response = timeout(Duration::from_secs(10), async {
        loop {
            let mut conn = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
            conn.write_all(b"GET / HTTP/1.1\r\nHost: demo.127.0.0.1\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = String::new();
            let _ = conn.read_to_string(&mut response).await;
            if response.starts_with("HTTP/1.1 200") {
                return response;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("request should reach the local service");
    assert!(response.ends_with("hello"), "{response}");

    let _ = shutdown.send(());
}
