use std::{
    collections::HashMap,
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{bail, Result};
use ring::rand::{SecureRandom, SystemRandom};
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, Interest},
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore},
    task::JoinHandle,
    time::timeout,
};
use tokio_rustls::rustls::{
    crypto::ring::default_provider, pki_types::PrivatePkcs8KeyDer, version::TLS13,
    ServerConfig as TlsConfig,
};
use tokio_rustls::{server::TlsStream, TlsAcceptor};

// See https://tldp.org/HOWTO/html_single/TCP-Keepalive-HOWTO to understand how keepalive work.
const TCP_KEEPALIVE_TIME: Duration = Duration::from_secs(30);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(not(target_os = "windows"))]
const TCP_KEEPALIVE_RETRIES: u32 = 5;

/// How long before an unused client is cleaned up.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// How long a tunnel client has to finish the TLS handshake and send its token.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A pooled tunnel connection that passed the token check.
pub type TunnelStream = TlsStream<TcpStream>;

/// App state holds all the client connection and status info.
pub struct State {
    pub manager: Arc<Mutex<ClientManager>>,
    pub max_sockets: u8,
    pub require_auth: bool,
    pub secure: bool,
    pub domain: String,
    /// SHA-256 of the tunnel certificate, hex encoded, for clients to pin.
    pub cert_fingerprint: String,
}

pub struct ClientManager {
    pub clients: HashMap<String, Arc<Mutex<Client>>>,
    pub _tunnels: u16,
    pub default_max_sockets: u8,
    tls: TlsAcceptor,
}

impl ClientManager {
    pub fn new(max_sockets: u8, tls: TlsAcceptor) -> Self {
        ClientManager {
            clients: HashMap::new(),
            _tunnels: 0,
            default_max_sockets: max_sockets,
            tls,
        }
    }

    /// Returns the tunnel port and the token the client has to send on it.
    pub async fn put(&mut self, url: String) -> io::Result<(u16, String)> {
        let mut bytes = [0u8; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| io::Error::other("failed to generate a tunnel token"))?;
        let token = to_hex(&bytes);

        let client = Arc::new(Mutex::new(Client::new(
            self.default_max_sockets,
            self.tls.clone(),
            token.clone(),
        )));
        self.clients.insert(url, client.clone());

        let mut client = client.lock().await;
        let port = client.listen().await?;
        Ok((port, token))
    }

    /// clean up old unused clients
    pub async fn cleanup(&mut self) {
        let mut to_remove = vec![];

        for (url, client) in self.clients.iter() {
            let client = client.lock().await;
            if client.should_cleanup().await {
                to_remove.push(url.clone());
            }
        }

        for url in to_remove {
            log::debug!("cleanup client {url}");
            self.clients.remove(url.as_str());
        }
    }
}

pub struct Client {
    pub available_sockets: Arc<Mutex<Vec<TunnelStream>>>,
    pub port: Option<u16>,
    pub max_sockets: u8,
    tls: TlsAcceptor,
    token: String,
    listen_task: Option<JoinHandle<()>>,
    /// last time a new connection was established
    last_connection_time: Instant,
}

impl Client {
    pub fn new(max_sockets: u8, tls: TlsAcceptor, token: String) -> Self {
        Client {
            available_sockets: Arc::new(Mutex::new(vec![])),
            port: None,
            max_sockets,
            tls,
            token,
            listen_task: None,
            last_connection_time: std::time::Instant::now(),
        }
    }

    pub async fn listen(&mut self) -> io::Result<u16> {
        // Always all interfaces, whatever `ServerConfig::bind` says: this is
        // the port the tunnel client dials in on, so it has to be reachable
        // from wherever that client runs.
        let listener = TcpListener::bind("0.0.0.0:0").await?;
        let port = listener.local_addr()?.port();
        self.port = Some(port);

        let sockets = self.available_sockets.clone();
        let max_sockets = self.max_sockets;
        let tls = self.tls.clone();
        let token = self.token.clone();
        let handshakes = Arc::new(Semaphore::new(max_sockets.into()));

        let listen_task = tokio::spawn(async move {
            loop {
                match timeout(Duration::from_secs(20), listener.accept()).await {
                    Ok(Ok((socket, addr))) => {
                        log::info!("new client connection: {:?}", addr);

                        let Ok(permit) = handshakes.clone().try_acquire_owned() else {
                            log::warn!("Too many tunnel handshakes in progress, dropping {addr:?}");
                            continue;
                        };

                        let ka = TcpKeepalive::new()
                            .with_time(TCP_KEEPALIVE_TIME)
                            .with_interval(TCP_KEEPALIVE_INTERVAL);
                        #[cfg(not(target_os = "windows"))]
                        let ka = ka.with_retries(TCP_KEEPALIVE_RETRIES);
                        let sf = SockRef::from(&socket);
                        if let Err(err) = sf.set_tcp_keepalive(&ka) {
                            log::warn!("failed to enable TCP keepalive: {err}");
                        }

                        let sockets = sockets.clone();
                        let tls = tls.clone();
                        let token = token.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let mut stream = match timeout(
                                HANDSHAKE_TIMEOUT,
                                accept_tunnel(&tls, socket, &token),
                            )
                            .await
                            {
                                Ok(Ok(stream)) => stream,
                                Ok(Err(err)) => {
                                    log::warn!("Rejected tunnel connection {addr:?}: {err}");
                                    return;
                                }
                                Err(_) => {
                                    log::warn!("Tunnel handshake with {addr:?} timed out");
                                    return;
                                }
                            };

                            let mut sockets = sockets.lock().await;
                            let sockets_len = sockets.len();
                            if sockets_len >= max_sockets as usize {
                                log::warn!("Reached sockets max: {sockets_len}/{max_sockets}");
                                return;
                            }
                            if stream.write_all(&[1]).await.is_ok() && stream.flush().await.is_ok()
                            {
                                log::debug!("Add a new socket {}/{max_sockets}", sockets_len + 1);
                                sockets.push(stream);
                            }
                        });
                    }
                    Ok(Err(e)) => log::info!("Couldn't get client: {:?}", e),
                    Err(_) => {
                        // timeout clean up timeout connections
                        let mut sockets = sockets.lock().await;
                        let sockets_len = sockets.len();
                        let mut connected_sockets = vec![];
                        while let Some(s) = sockets.pop() {
                            if socket_is_writable(s.get_ref().0).await {
                                connected_sockets.push(s);
                            }
                        }

                        if sockets_len != connected_sockets.len() {
                            log::debug!(
                                "removed {} old disconnected sockets",
                                sockets_len - connected_sockets.len()
                            );
                        }
                        *sockets = connected_sockets;
                    }
                }
            }
        });
        self.listen_task = Some(listen_task);

        Ok(port)
    }

    pub async fn take(&mut self) -> Option<TunnelStream> {
        self.last_connection_time = Instant::now();
        let mut sockets = self.available_sockets.lock().await;

        let sockets_len = sockets.len();
        let mut i = sockets_len;
        while let Some(socket) = sockets.pop() {
            log::debug!(
                "try using socket {i}/{sockets_len} (max: {})",
                self.max_sockets
            );

            if socket_is_writable(socket.get_ref().0).await {
                return Some(socket);
            }

            log::warn!(
                "socket {} is no longer writable, discard it",
                sockets.len() + 1
            );

            i -= 1;
        }
        None
    }

    /// If the client has not been used for a while and so should be cleaned up.
    pub async fn should_cleanup(&self) -> bool {
        let sockets = self.available_sockets.lock().await;

        sockets.is_empty() && self.last_connection_time.elapsed() > CLEANUP_TIMEOUT
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(task) = self.listen_task.take() {
            task.abort();
        }
    }
}

/// Creates the self-signed certificate the tunnel ports present. Returns the
/// acceptor and the certificate's SHA-256, which clients get at registration
/// and pin.
pub fn tunnel_tls() -> Result<(TlsAcceptor, String)> {
    let certified = rcgen::generate_simple_self_signed(vec!["localtunnel".to_string()])?;
    let fingerprint =
        to_hex(ring::digest::digest(&ring::digest::SHA256, certified.cert.der()).as_ref());
    let key = PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der());
    let config = TlsConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key.into())?;
    Ok((TlsAcceptor::from(Arc::new(config)), fingerprint))
}

/// Runs TLS on a new tunnel connection and checks the token the client sends
/// first.
async fn accept_tunnel(tls: &TlsAcceptor, socket: TcpStream, token: &str) -> Result<TunnelStream> {
    let mut stream = tls.accept(socket).await?;
    let mut received = vec![0u8; token.len()];
    stream.read_exact(&mut received).await?;
    let diff = received
        .iter()
        .zip(token.as_bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    if diff != 0 {
        bail!("wrong tunnel token");
    }
    Ok(stream)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn socket_is_writable(socket: &TcpStream) -> bool {
    socket
        .ready(Interest::WRITABLE)
        .await
        // `is_write_closed` is set to `true` when keepalive times out
        .map(|ready| !ready.is_write_closed())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plain_tcp_connection_is_not_pooled() {
        let (tls, _) = tunnel_tls().unwrap();
        let mut manager = ClientManager::new(4, tls);
        let (port, _) = manager.put("demo".to_string()).await.unwrap();

        let mut conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        let mut buf = [0u8; 64];
        let closed = timeout(Duration::from_secs(5), async {
            while !matches!(conn.read(&mut buf).await, Ok(0) | Err(_)) {}
        })
        .await;
        assert!(
            closed.is_ok(),
            "server should close a connection without TLS"
        );

        let client = manager.clients["demo"].lock().await;
        assert!(client.available_sockets.lock().await.is_empty());
    }
}
