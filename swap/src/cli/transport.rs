use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use crate::network::transport::{AUTH_AND_MULTIPLEX_TIMEOUT, authenticate_and_multiplex};
use anyhow::{Context, Result};
use arti_client::TorClient;
use libp2p::core::muxing::StreamMuxerBox;
use libp2p::core::transport::timeout::TransportTimeout;
use libp2p::core::transport::{Boxed, OptionalTransport};
use libp2p::{PeerId, Transport, identity};
use libp2p::{dns, tcp, websocket};
use libp2p_tor::{
    AddressConversion, DialLimiter, DialLimiterTransport, DialPriorityConfig, DialPriorityTracker,
    TorTransport,
};
use tor_rtcompat::tokio::TokioRustlsRuntime;

// Higher priority gets more concurrency and tighter spacing; low priority gets
// the smallest budget.
const TOR_DIAL_HIGH_PRIORITY_MAX_CONCURRENT: usize = 5;
const TOR_DIAL_HIGH_PRIORITY_MIN_DELAY: Duration = Duration::from_millis(100);
const TOR_DIAL_NORMAL_PRIORITY_MAX_CONCURRENT: usize = 2;
const TOR_DIAL_NORMAL_PRIORITY_MIN_DELAY: Duration = Duration::from_secs(1);
const TOR_DIAL_LOW_PRIORITY_MAX_CONCURRENT: usize = 1;
const TOR_DIAL_LOW_PRIORITY_MIN_DELAY: Duration = Duration::from_secs(4);

fn new_dial_limiter(priority_tracker: &DialPriorityTracker) -> DialLimiter {
    let high = DialPriorityConfig {
        max_concurrent: NonZeroUsize::new(TOR_DIAL_HIGH_PRIORITY_MAX_CONCURRENT)
            .expect("TOR_DIAL_HIGH_PRIORITY_MAX_CONCURRENT to be non-zero"),
        min_delay: TOR_DIAL_HIGH_PRIORITY_MIN_DELAY,
    };
    let normal = DialPriorityConfig {
        max_concurrent: NonZeroUsize::new(TOR_DIAL_NORMAL_PRIORITY_MAX_CONCURRENT)
            .expect("TOR_DIAL_NORMAL_PRIORITY_MAX_CONCURRENT to be non-zero"),
        min_delay: TOR_DIAL_NORMAL_PRIORITY_MIN_DELAY,
    };
    let low = DialPriorityConfig {
        max_concurrent: NonZeroUsize::new(TOR_DIAL_LOW_PRIORITY_MAX_CONCURRENT)
            .expect("TOR_DIAL_LOW_PRIORITY_MAX_CONCURRENT to be non-zero"),
        min_delay: TOR_DIAL_LOW_PRIORITY_MIN_DELAY,
    };

    DialLimiter::new(priority_tracker.clone(), high, normal, low)
}

fn new_dns_transport(
    inner: tcp::tokio::Transport,
) -> std::io::Result<dns::tokio::Transport<tcp::tokio::Transport>> {
    if cfg!(target_os = "android") {
        return Ok(dns::tokio::Transport::custom(
            inner,
            dns::ResolverConfig::cloudflare(),
            dns::ResolverOpts::default(),
        ));
    }

    dns::tokio::Transport::system(inner)
}

/// Creates the libp2p transport for the swap CLI.
///
/// The CLI's transport needs the following capabilities:
/// - Establish TCP connections
/// - Resolve DNS entries
/// - Dial websocket addresses (ws), including over Tor
/// - Dial onion-addresses through a running Tor daemon by connecting to the
///   socks5 port. If the port is not given, we will fall back to the regular
///   TCP transport.
#[allow(clippy::type_complexity)]
pub fn new(
    identity: &identity::Keypair,
    maybe_tor_client: Option<Arc<TorClient<TokioRustlsRuntime>>>,
    allow_onion_dials: bool,
) -> Result<(Boxed<(PeerId, StreamMuxerBox)>, Option<DialPriorityTracker>)> {
    let maybe_tor_priority_tracker = maybe_tor_client
        .is_some()
        .then(DialPriorityTracker::default);

    // Build the websocket transport first. WsConfig strips the /ws suffix and
    // delegates to its inner transport, so we give it a Tor-or-TCP+DNS chain so
    // that ws connections are routed over Tor when available.
    let ws_inner_tcp = tcp::tokio::Transport::new(tcp::Config::new().nodelay(true));
    let ws_inner_tcp_dns = new_dns_transport(ws_inner_tcp)
        .context("Failed to create DNS transport for websocket transport")?;
    let ws_inner_tor: OptionalTransport<TorTransport> = match &maybe_tor_client {
        Some(client) => OptionalTransport::some(TorTransport::from_client(
            Arc::clone(client),
            AddressConversion::IpAndDns,
        )),
        None => OptionalTransport::none(),
    };
    let ws_inner = ws_inner_tor.or_transport(ws_inner_tcp_dns);
    let ws_transport = websocket::WsConfig::new(ws_inner);

    // Build the plain Tor-or-TCP+DNS transport for non-websocket addresses.
    let tcp = tcp::tokio::Transport::new(tcp::Config::new().nodelay(true));
    let tcp_with_dns =
        new_dns_transport(tcp).context("Failed to create DNS transport for TCP transport")?;
    let maybe_tor_transport: OptionalTransport<TorTransport> = match maybe_tor_client {
        Some(client) => OptionalTransport::some(TorTransport::from_client(
            client,
            AddressConversion::IpAndDns,
        )),
        None => OptionalTransport::none(),
    };
    let plain_transport = maybe_tor_transport.or_transport(tcp_with_dns);

    // WsConfig only matches addresses ending in /ws or /wss, so it must come
    // first — otherwise Tor or TCP would eagerly claim the address (ignoring the
    // /ws suffix) and establish a raw connection without a WebSocket handshake.
    let transport = ws_transport.or_transport(plain_transport).boxed();

    let transport = authenticate_and_multiplex(transport, identity)?;

    // Onion and clearnet dials have separate limiters, so an unreachable onion
    // address does not hold back a clearnet dial.
    let transport = match &maybe_tor_priority_tracker {
        Some(priority_tracker) => DialLimiterTransport::new(
            transport,
            allow_onion_dials.then(|| new_dial_limiter(priority_tracker)),
            new_dial_limiter(priority_tracker),
            AUTH_AND_MULTIPLEX_TIMEOUT,
        )
        .boxed(),
        None => TransportTimeout::new(transport, AUTH_AND_MULTIPLEX_TIMEOUT).boxed(),
    };

    Ok((transport, maybe_tor_priority_tracker))
}
