use std::{net::IpAddr, ops::RangeInclusive};

use anyhow::Result;
use clap::{Parser, Subcommand};
use localtunnel_client::{broadcast, open_tunnel, ClientConfig};
use localtunnel_server::{start, ServerConfig};
use tokio::signal;

mod config;

#[derive(Parser)]
#[clap(author, version, about)]
#[clap(propagate_version = true)]
struct Cli {
    #[clap(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Builds connection between remote proxy server and local api.
    Client {
        /// Address of proxy server
        #[clap(long)]
        host: String,
        /// Subdomain of the proxied url
        #[clap(long)]
        subdomain: String,
        /// The local host to expose.
        #[clap(long, default_value = "127.0.0.1")]
        local_host: String,
        /// The local port to expose.
        #[clap(short, long)]
        port: u16,
        /// Max connections allowed to server.
        #[clap(long, default_value = "10")]
        max_conn: u8,
        #[clap(long)]
        credential: Option<String>,
    },

    /// Starts proxy server to accept user connections and proxy setup connection.
    Server {
        /// Domain name of the proxy server, required if use subdomain like lt.example.com.
        #[clap(long)]
        domain: String,
        /// The port to accept initialize proxy endpoint.
        #[clap(short, long, default_value = "3000")]
        port: u16,
        /// The flag to indicate proxy over https.
        #[clap(long)]
        secure: bool,
        /// Maximum number of tcp sockets each client to establish at one time.
        #[clap(long, default_value = "10")]
        max_sockets: u8,
        /// The port to accept user request for proxying.
        #[clap(long, default_value = "3001")]
        proxy_port: u16,
        #[clap(long)]
        require_auth: bool,
        /// Address the API and proxy ports listen on. Use 127.0.0.1 when a
        /// reverse proxy on the same host is their only client. The per-tunnel
        /// endpoint ports always listen on all interfaces regardless, as that
        /// is where tunnel clients connect.
        #[clap(long, default_value = "0.0.0.0")]
        bind: IpAddr,
        /// Port range for tunnel client connections, e.g. 4000-4099. One
        /// port per tunnel. Any free port is used if not set.
        #[clap(long, value_parser = parse_port_range)]
        tunnel_ports: Option<RangeInclusive<u16>>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    config::setup();
    log::info!("Run localtunnel CLI!");

    let command = Cli::parse().command;

    match command {
        Command::Client {
            host,
            subdomain,
            local_host,
            port,
            max_conn,
            credential,
        } => {
            let (notify_shutdown, _) = broadcast::channel(1);
            let config = ClientConfig {
                server: Some(host),
                subdomain: Some(subdomain),
                local_host: Some(local_host),
                local_port: port,
                shutdown_signal: notify_shutdown.clone(),
                max_conn,
                credential,
                reregister_after: None,
            };
            let result = open_tunnel(config).await?;
            log::info!("Tunnel url: {:?}", result);

            signal::ctrl_c().await?;
            log::info!("Quit");
        }
        Command::Server {
            domain,
            port,
            secure,
            max_sockets,
            proxy_port,
            require_auth,
            bind,
            tunnel_ports,
        } => {
            let config = ServerConfig {
                domain,
                api_port: port,
                secure,
                max_sockets,
                proxy_port,
                require_auth,
                bind,
                tunnel_ports,
            };
            start(config).await?;
        }
    }

    Ok(())
}

fn parse_port_range(value: &str) -> Result<RangeInclusive<u16>, String> {
    let (start, end) = value
        .split_once('-')
        .ok_or("expected a range like 4000-4099")?;
    let start: u16 = start.parse().map_err(|err| format!("{err}"))?;
    let end: u16 = end.parse().map_err(|err| format!("{err}"))?;
    if start == 0 || start > end {
        return Err("expected a range like 4000-4099".to_string());
    }
    Ok(start..=end)
}
