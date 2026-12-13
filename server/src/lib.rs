//! Start a localtunnel server,
//! request a proxy endpoint at `domain.tld/<your-endpoint>`,
//! user's request then proxied via `<your-endpoint>.domain.tld`.

#[macro_use]
extern crate lazy_static;

use std::time::Duration;
use std::{
    net::{IpAddr, SocketAddr},
    ops::RangeInclusive,
    sync::Arc,
};

use actix_web::{web, App, HttpServer};
use anyhow::Result;
use dotenv::dotenv;
use hyper::{server::conn::http1, service::service_fn};
use tokio::{net::TcpListener, sync::Mutex, time::timeout};

use crate::api::{api_status, request_endpoint};
use crate::config::Config;
use crate::proxy::proxy_handler;
use crate::state::{ClientManager, State};

mod api;
mod auth;
mod config;
mod error;
mod proxy;
mod state;

/// The interval between cleanup checks
const CLEANUP_CHECK_INTERVAL: Duration = Duration::from_secs(60);

lazy_static! {
    static ref CONFIG: Config = {
        dotenv().ok();
        envy::from_env::<Config>().unwrap_or_default()
    };
}

pub struct ServerConfig {
    pub domain: String,
    pub api_port: u16,
    pub secure: bool,
    pub max_sockets: u8,
    pub proxy_port: u16,
    pub require_auth: bool,
    /// Address the API and proxy ports listen on.
    ///
    /// Set this to a loopback address when a reverse proxy on the same host is
    /// the only thing that should reach them. The per-tunnel endpoint
    /// ports are unaffected and always listen on all interfaces.
    pub bind: IpAddr,
    /// Ports the per-tunnel endpoints listen on. `None` lets the OS pick any
    /// free port. Set a range to publish these ports from a container or open
    /// them in a firewall.
    pub tunnel_ports: Option<RangeInclusive<u16>>,
}

/// Start the proxy use low level api from hyper.
/// Proxy endpoint request is served via actix-web.
pub async fn start(config: ServerConfig) -> Result<()> {
    let ServerConfig {
        domain,
        api_port,
        secure,
        max_sockets,
        proxy_port,
        require_auth,
        bind,
        tunnel_ports,
    } = config;
    log::info!("Api server listens at {} {} on {}", &domain, api_port, bind);
    log::info!(
        "Start proxy server at {} {} on {}, options: {} {}, require auth: {}",
        &domain,
        proxy_port,
        bind,
        secure,
        max_sockets,
        require_auth
    );

    let manager = Arc::new(Mutex::new(ClientManager::new(max_sockets, tunnel_ports)));
    let api_state = web::Data::new(State {
        manager: manager.clone(),
        max_sockets,
        require_auth,
        secure,
        domain,
    });

    let proxy_addr = SocketAddr::new(bind, proxy_port);
    let listener = TcpListener::bind(proxy_addr).await?;
    tokio::spawn(async move {
        loop {
            match timeout(CLEANUP_CHECK_INTERVAL, listener.accept()).await {
                Ok(Ok((stream, _))) => {
                    log::info!("Accepted a new proxy request");

                    let proxy_manager = manager.clone();
                    let service = service_fn(move |req| proxy_handler(req, proxy_manager.clone()));

                    tokio::spawn(async move {
                        if let Err(err) = http1::Builder::new()
                            .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                            .with_upgrades()
                            .await
                        {
                            log::error!("Failed to serve connection: {:?}", err);
                        }
                    });
                }
                Ok(Err(e)) => log::error!("Failed to accept the request: {:?}", e),
                Err(_) => {
                    // timeout, cleanup old connections
                    let mut manager = manager.lock().await;
                    manager.cleanup().await;
                }
            }
        }
    });

    HttpServer::new(move || {
        App::new()
            .app_data(api_state.clone())
            .service(api_status)
            .service(request_endpoint)
    })
    .bind(SocketAddr::new(bind, api_port))?
    .run()
    .await?;

    Ok(())
}
