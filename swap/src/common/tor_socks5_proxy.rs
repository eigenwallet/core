//! A local SOCKS5 proxy that forwards every connection through our arti client.
//!
//! Libraries that can only dial through a SOCKS5 proxy (like `electrum-client`)
//! use it to reach their servers over Tor.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use arti_client::{TorAddr, TorClient};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;
use tor_rtcompat::tokio::TokioRustlsRuntime;

const SOCKS5_VERSION: u8 = 0x05;
const SOCKS5_METHOD_NO_AUTHENTICATION: u8 = 0x00;
const SOCKS5_METHOD_NONE_ACCEPTABLE: u8 = 0xFF;
const SOCKS5_COMMAND_CONNECT: u8 = 0x01;
const SOCKS5_ADDRESS_TYPE_IPV4: u8 = 0x01;
const SOCKS5_ADDRESS_TYPE_DOMAIN: u8 = 0x03;
const SOCKS5_ADDRESS_TYPE_IPV6: u8 = 0x04;
const SOCKS5_REPLY_SUCCEEDED: u8 = 0x00;
const SOCKS5_REPLY_GENERAL_FAILURE: u8 = 0x01;

const TOR_SOCKS5_PROXY_ACCEPT_ERROR_BACKOFF: Duration = Duration::from_secs(1);

/// A SOCKS5 proxy listening on localhost. Stops accepting connections and
/// closes all open ones when dropped.
pub struct TorSocks5Proxy {
    address: SocketAddr,
    _task: AbortOnDropHandle<()>,
}

impl TorSocks5Proxy {
    pub async fn start(tor_client: Arc<TorClient<TokioRustlsRuntime>>) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .context("Failed to bind the Tor SOCKS5 proxy listener")?;
        let address = listener
            .local_addr()
            .context("Failed to get the Tor SOCKS5 proxy listener address")?;

        tracing::debug!(%address, "Started Tor SOCKS5 proxy");

        Ok(Self {
            address,
            _task: AbortOnDropHandle::new(tokio::spawn(accept_connections(listener, tor_client))),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }
}

async fn accept_connections(listener: TcpListener, tor_client: Arc<TorClient<TokioRustlsRuntime>>) {
    let mut connections = JoinSet::new();

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        tracing::warn!(%error, "Tor SOCKS5 proxy failed to accept a connection");
                        tokio::time::sleep(TOR_SOCKS5_PROXY_ACCEPT_ERROR_BACKOFF).await;
                        continue;
                    }
                };

                let tor_client = tor_client.clone();
                connections.spawn(async move {
                    if let Err(error) = forward_connection(stream, &tor_client).await {
                        tracing::debug!(error = format!("{error:#}"), "Tor SOCKS5 proxy connection failed");
                    }
                });
            }
            Some(_) = connections.join_next() => {}
        }
    }
}

async fn forward_connection(
    mut client: TcpStream,
    tor_client: &TorClient<TokioRustlsRuntime>,
) -> Result<()> {
    let target = read_socks5_connect_request(&mut client).await?;

    let mut tor_stream = match tor_client.connect(target).await {
        Ok(tor_stream) => tor_stream,
        Err(error) => {
            client
                .write_all(&socks5_reply(SOCKS5_REPLY_GENERAL_FAILURE))
                .await
                .context("Failed to send SOCKS5 failure reply")?;
            return Err(error).context("Failed to connect through Tor");
        }
    };

    client
        .write_all(&socks5_reply(SOCKS5_REPLY_SUCCEEDED))
        .await
        .context("Failed to send SOCKS5 success reply")?;

    tokio::io::copy_bidirectional(&mut client, &mut tor_stream)
        .await
        .context("Failed to forward data between SOCKS5 client and Tor")?;

    Ok(())
}

/// Reads an unauthenticated SOCKS5 CONNECT request (RFC 1928) and returns its target.
///
/// IP targets are accepted because the user typed them in, so no DNS lookup leaked.
async fn read_socks5_connect_request(
    client: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> Result<TorAddr> {
    let [version, method_count] = read_array(client).await?;
    ensure!(
        version == SOCKS5_VERSION,
        "Unsupported SOCKS version {version}"
    );

    let mut methods = vec![0; method_count.into()];
    client.read_exact(&mut methods).await?;

    if !methods.contains(&SOCKS5_METHOD_NO_AUTHENTICATION) {
        client
            .write_all(&[SOCKS5_VERSION, SOCKS5_METHOD_NONE_ACCEPTABLE])
            .await?;
        bail!("SOCKS5 client does not offer unauthenticated access");
    }
    client
        .write_all(&[SOCKS5_VERSION, SOCKS5_METHOD_NO_AUTHENTICATION])
        .await?;

    let [version, command, _reserved, address_type] = read_array(client).await?;
    ensure!(
        version == SOCKS5_VERSION,
        "Unsupported SOCKS version {version}"
    );
    ensure!(
        command == SOCKS5_COMMAND_CONNECT,
        "Unsupported SOCKS5 command {command}"
    );

    let target = match address_type {
        SOCKS5_ADDRESS_TYPE_IPV4 => {
            let ip = IpAddr::from(read_array::<4>(client).await?);
            let port = u16::from_be_bytes(read_array(client).await?);
            TorAddr::dangerously_from((ip, port))?
        }
        SOCKS5_ADDRESS_TYPE_IPV6 => {
            let ip = IpAddr::from(read_array::<16>(client).await?);
            let port = u16::from_be_bytes(read_array(client).await?);
            TorAddr::dangerously_from((ip, port))?
        }
        SOCKS5_ADDRESS_TYPE_DOMAIN => {
            let [length] = read_array(client).await?;
            let mut domain = vec![0; length.into()];
            client.read_exact(&mut domain).await?;
            let domain = String::from_utf8(domain).context("SOCKS5 domain is not UTF-8")?;
            let port = u16::from_be_bytes(read_array(client).await?);
            TorAddr::from((domain, port))?
        }
        other => bail!("Unsupported SOCKS5 address type {other}"),
    };

    Ok(target)
}

fn socks5_reply(reply: u8) -> [u8; 10] {
    [
        SOCKS5_VERSION,
        reply,
        0x00,
        SOCKS5_ADDRESS_TYPE_IPV4,
        0,
        0,
        0,
        0,
        0,
        0,
    ]
}

async fn read_array<const N: usize>(stream: &mut (impl AsyncRead + Unpin)) -> Result<[u8; N]> {
    let mut buffer = [0; N];
    stream.read_exact(&mut buffer).await?;
    Ok(buffer)
}
