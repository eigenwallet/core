use crate::containers;
use crate::containers::*;
use crate::images::PINNED_GIT_REPOSITORY;
use compose_spec::Compose;
use libp2p::PeerId;
use std::{
    fmt::{self, Display},
    path::PathBuf,
};

/// Per-container docker `json-file` log rotation, referenced by every service.
/// `max-file * max-size` is the hard cap on a container's daemon logs before the
/// oldest file is dropped (5 * 1g = 5GB).
pub const DOCKER_LOG_MAX_SIZE: &str = "1g";
pub const DOCKER_LOG_MAX_FILE: &str = "5";

pub const ASB_DATA_DIR: &str = "/asb-data";
pub const ASB_CONFIG_FILE: &str = "config.toml";
pub const ASB_RPC_AUTH_FILE_ON_HOST: &str = "./rpc-auth";
pub const ASB_RPC_AUTH_FILE_IN_CONTAINER: &str = "/rpc-auth";
pub const DOCKER_COMPOSE_FILE: &str = "./docker-compose.yml";
pub const PROMTAIL_CONFIG_FILE: &str = "./promtail.yml";
pub const PROMETHEUS_CONFIG_FILE: &str = "./prometheus.yml";

/// Port `cloudflared` serves its built-in Prometheus metrics on, scraped by the
/// prometheus-agent over the docker network.
pub const CLOUDFLARED_METRICS_PORT: u16 = 2000;

/// `bitcoin-exporter`'s default `METRICS_PORT`.
pub const BITCOIN_EXPORTER_METRICS_PORT: u16 = 9332;

/// `electrs`' default `--monitoring-addr` port.
pub const ELECTRS_MONITORING_PORT: u16 = 4224;

/// The HAProxy service between `cloudflared` and the ASB when the swap site
/// is enabled. The tunnel's ingress rule points at `<service>:<port>`.
pub const WSS_FILTER_SERVICE: &str = "wss-filter";
pub const WSS_FILTER_PORT: u16 = 8080;

/// Loopback port of the TCP hop inside `wss-filter` that applies the
/// per-tunnel bandwidth limit to upgraded WebSocket connections.
const WSS_FILTER_TUNNEL_LIMITER_PORT: u16 = 8081;

/// Denial-of-service limits of `wss-filter`, per `CF-Connecting-IP`.
const WSS_MAX_CONNECTIONS_PER_IP: u32 = 5;
const WSS_BAN_THRESHOLD: u32 = 100;
const WSS_BAN_WINDOW_SECS: u32 = 10;
const WSS_BAN_DURATION_SECS: u32 = 86_400;
const WSS_TUNNEL_BANDWIDTH_LIMIT_BYTES_PER_SEC: u32 = 102_400;
const WSS_TUNNEL_IDLE_TIMEOUT_SECS: u32 = 300;

const HAPROXY_CONFIG_FILE_IN_CONTAINER: &str = "/usr/local/etc/haproxy/haproxy.cfg";
const SWAP_SITE_PAGE_FILE_IN_CONTAINER: &str = "/usr/local/etc/haproxy/swap-site.html";

/// HAProxy answers `GET /` from one buffer (16 KiB by default), which must
/// also hold the response headers.
pub const SWAP_SITE_PAGE_MAX_BYTES: usize = 12 * 1024;

const SWAP_SITE_PAGE_TEMPLATE: &str = include_str!("swap-site.html");

/// Response headers of the swap site page. The page has no script; the
/// extension's frame is the only subresource that is not inline.
const SWAP_SITE_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-src moz-extension: chrome-extension:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub struct OrchestratorInput {
    pub ports: OrchestratorPorts,
    pub networks: OrchestratorNetworks<monero_address::Network, bitcoin::Network>,
    pub images: OrchestratorImages<OrchestratorImage>,
    pub directories: OrchestratorDirectories,
    pub want_tor: bool,
    pub cloudflared: Option<CloudflaredConfig>,
    pub promtail: Option<PromtailConfig>,
    pub metrics: Option<MetricsConfig>,
}

/// Cloudflare Tunnel configuration.
///
/// When set, the orchestrator adds a `cloudflared` service to the compose file
/// and configures the ASB to listen on a WebSocket transport and advertise the
/// tunnel's public hostname as an external libp2p address.
#[derive(Clone)]
pub struct CloudflaredConfig {
    /// The tunnel run token from the Cloudflare Zero Trust dashboard.
    pub token: String,
    /// The public hostname assigned to the tunnel in the Cloudflare dashboard
    /// (e.g. `asb.example.com`). Advertised to peers as `/dns4/<host>/tcp/<port>/wss`.
    pub external_host: String,
    /// The port clients will dial on the public hostname.
    /// Almost always `443` for `wss`.
    pub external_port: u16,
    /// The port the ASB will listen on inside the docker network for the
    /// WebSocket transport. Without the swap site, the tunnel's ingress rule
    /// should point at `http://asb:<internal_port>`.
    pub internal_port: u16,
    /// When set, `wss-filter` sits between `cloudflared` and the ASB and
    /// also serves the swap site on the tunnel's hostname.
    pub swap_site: Option<SwapSiteConfig>,
}

/// The swap site: one static page at `https://<external_host>/`.
///
/// The Eigenwallet browser extension replaces the page's `<eigenwallet-swap>`
/// tag with its swap form, which dials this ASB over the tunnel. The
/// extension accepts only `/dns4/<host>/tcp/443/wss/p2p/<peer>` routes, so
/// the tunnel's external port must be 443.
#[derive(Clone)]
pub struct SwapSiteConfig {
    /// The ASB's libp2p peer ID. The ASB creates its identity on first start,
    /// so the orchestrator cannot know it when it generates the compose file.
    pub peer_id: PeerId,
}

/// Promtail log-shipper configuration.
///
/// When set, the orchestrator adds `promtail` and `docker-socket-proxy`
/// services to the compose file and writes a `promtail.yml` next to
/// `docker-compose.yml`. The shipper tails the JSON tracing logs from the
/// `asb-data` volume (mounted read-only) and the stdout of the
/// `bitcoind`/`monerod`/`electrs`/`tor` containers (read via the socket proxy),
/// then pushes everything to a Loki endpoint over HTTPS with a bearer token.
#[derive(Clone)]
pub struct PromtailConfig {
    /// Loki push endpoint, e.g.
    /// `https://loki-asb-logs.example.com/loki/api/v1/push`.
    pub loki_push_url: String,
    /// Bearer token presented to the Loki endpoint. Baked into the generated
    /// `promtail.yml` only — never written to `docker-compose.yml`.
    pub loki_push_token: String,
    /// Short identifier for this host (e.g. `asb-de-1`). Exported as the
    /// `host` Loki label on both the asb and node log streams so operators
    /// can filter a whole deployment in Grafana.
    pub instance: String,
}

#[derive(Clone)]
pub struct MetricsConfig {
    pub remote_write_url: String,
    pub token: String,
    pub instance: String,
}

pub struct OrchestratorDirectories {
    pub asb_data_dir: PathBuf,
}

#[derive(Clone)]
pub struct OrchestratorNetworks<MN: IntoFlag + Clone, BN: IntoFlag + Clone> {
    pub monero: MN,
    pub bitcoin: BN,
}

pub struct OrchestratorImages<T: IntoImageAttribute> {
    pub monerod: T,
    pub electrs: T,
    pub bitcoind: T,
    pub tor: T,
    pub asb: T,
    pub asb_controller: T,
    pub asb_tracing_logger: T,
    pub rendezvous_node: T,
    pub cloudflared: T,
    pub promtail: T,
    pub docker_socket_proxy: T,
    pub cadvisor: T,
    pub prometheus_agent: T,
    pub bitcoin_exporter: T,
    pub haproxy: T,
}

pub struct OrchestratorPorts {
    pub monerod_rpc: u16,
    pub bitcoind_rpc: u16,
    pub bitcoind_p2p: u16,
    pub electrs: u16,
    pub tor_socks: u16,
    pub asb_libp2p: u16,
    pub asb_rpc_port: u16,
    pub asb_metrics_port: u16,
    pub rendezvous_node_port: u16,
}

impl From<OrchestratorNetworks<monero_address::Network, bitcoin::Network>> for OrchestratorPorts {
    fn from(val: OrchestratorNetworks<monero_address::Network, bitcoin::Network>) -> Self {
        match (val.monero, val.bitcoin) {
            (monero_address::Network::Mainnet, bitcoin::Network::Bitcoin) => OrchestratorPorts {
                monerod_rpc: 18081,
                bitcoind_rpc: 8332,
                bitcoind_p2p: 8333,
                electrs: 50001,
                tor_socks: 9050,
                asb_libp2p: 9939,
                asb_rpc_port: 9944,
                asb_metrics_port: 9945,
                rendezvous_node_port: 8888,
            },
            (monero_address::Network::Stagenet, bitcoin::Network::Testnet) => OrchestratorPorts {
                monerod_rpc: 38081,
                bitcoind_rpc: 18332,
                bitcoind_p2p: 18333,
                electrs: 50001,
                tor_socks: 9050,
                asb_libp2p: 9839,
                asb_rpc_port: 9944,
                asb_metrics_port: 9945,
                rendezvous_node_port: 8888,
            },
            _ => panic!("Unsupported Bitcoin / Monero network combination"),
        }
    }
}

impl From<OrchestratorNetworks<monero_address::Network, bitcoin::Network>> for asb::Network {
    fn from(val: OrchestratorNetworks<monero_address::Network, bitcoin::Network>) -> Self {
        containers::asb::Network::new(val.monero, val.bitcoin)
    }
}

impl From<OrchestratorNetworks<monero_address::Network, bitcoin::Network>> for electrs::Network {
    fn from(val: OrchestratorNetworks<monero_address::Network, bitcoin::Network>) -> Self {
        containers::electrs::Network::new(val.bitcoin)
    }
}

impl OrchestratorDirectories {
    pub fn asb_config_path_inside_container(&self) -> PathBuf {
        self.asb_data_dir.join(ASB_CONFIG_FILE)
    }

    pub fn asb_config_path_on_host(&self) -> &'static str {
        // The config file is in the same directory as the docker-compose.yml file
        "./config.toml"
    }

    pub fn asb_config_path_on_host_as_path_buf(&self) -> PathBuf {
        PathBuf::from(self.asb_config_path_on_host())
    }
}

/// See: https://docs.docker.com/reference/compose-file/build/#illustrative-example
#[derive(Debug, Clone)]
pub struct DockerBuildInput {
    // Root of the Cargo workspace; may embed a token in the URL userinfo for a private repo.
    pub context: String,
    // Usually this is the path to the Dockerfile
    pub dockerfile: &'static str,
    pub keep_git_dir: bool,
}

/// Specified a docker image to use
/// The image can either be pulled from a registry or built from source
pub enum OrchestratorImage {
    Registry(String),
    Build(DockerBuildInput),
}

#[macro_export]
macro_rules! flag {
    ($flag:expr) => {
        Flag(Some($flag.to_string()))
    };
    ($flag:expr, $($args:expr),*) => {
        flag!(format!($flag, $($args),*))
    };
    ($want:expr; $flag:expr, $($args:expr),*) => {
        Flag(if $want { Some(format!($flag, $($args),*)) } else { None })
    };
}

macro_rules! command {
    ($command:expr $(, $flag:expr)* $(,)?) => {
        Flags(vec![flag!($command) $(, $flag)*])
    };
}

fn build(input: OrchestratorInput) -> String {
    // Every docker compose project has a name
    // The name is prefixed to the container names
    // See: https://docs.docker.com/compose/how-tos/project-name/#set-a-project-name
    let project_name = format!(
        "{}_monero_{}_bitcoin",
        input.networks.monero.to_display(),
        input.networks.bitcoin.to_display()
    );

    let asb_config_path = PathBuf::from(ASB_DATA_DIR).join(ASB_CONFIG_FILE);
    let asb_network: asb::Network = input.networks.clone().into();

    let command_asb = command![
        "asb",
        asb_network.to_flag(),
        flag!("--config={}", asb_config_path.display()),
        flag!("start"),
        flag!("--rpc-bind-port={}", input.ports.asb_rpc_port),
        flag!("--rpc-bind-host=0.0.0.0"),
        flag!("--rpc-auth-file={}", ASB_RPC_AUTH_FILE_IN_CONTAINER),
    ];

    // monerod's --proxy addr:port and --tx-proxy tor,addr;port can only take numeric addr,
    // and fail with "Exception in main! Failed to initialize p2p server." if given a hostname,
    // so we must resolve the name ourselves. Userland is busybox.
    let command_monerod = command![
        "sh",
        flag!("-xc"),
        flag!(
            r#"
        if {:?}; then
            tor="$(nslookup tor | awk '/answer/,0 {{ if(/Address/) {{ print $2; exit }} }}')"
            set -- "$@" "--proxy=$tor:{}"
        fi
        exec "$@""#,
            input.want_tor,
            input.ports.tor_socks
        ),
        flag!(""),
        flag!("monerod"),
        input.networks.monero.to_flag(),
        flag!("--rpc-bind-ip=0.0.0.0"),
        flag!("--rpc-bind-port={}", input.ports.monerod_rpc),
        flag!("--data-dir=/monerod-data/"),
        flag!("--confirm-external-bind"),
        flag!("--restricted-rpc"),
        flag!("--non-interactive"),
        flag!("--enable-dns-blocklist"),
        // flag!(input.want_tor; "--proxy=tor:{}", input.ports.tor_socks), // the shell program above does the equivalent of this
    ];

    // bitcoind `-rpcauth` credential the bitcoin-exporter authenticates with;
    // the plaintext password is reused in the exporter's environment below.
    let bitcoind_metrics_auth: Option<(String, String)> = input
        .metrics
        .is_some()
        .then(|| generate_bitcoind_rpcauth("metrics"));

    let mut command_bitcoind = command![
        "bitcoind",
        input.networks.bitcoin.to_flag(),
        flag!("-rpcallowip=0.0.0.0/0"),
        flag!("-rpcbind=0.0.0.0:{}", input.ports.bitcoind_rpc),
        flag!("-bind=0.0.0.0:{}", input.ports.bitcoind_p2p),
        flag!("-datadir=/bitcoind-data/"),
        flag!(input.want_tor; "-proxy=tor:{}", input.ports.tor_socks),
        flag!("-dbcache=16384"),
        // These are required for electrs
        // See: See: https://github.com/romanz/electrs/blob/master/doc/config.md#bitcoind-configuration
        flag!("-server=1"),
        flag!("-prune=0"),
        flag!("-txindex=1"),
    ];

    if let Some((rpcauth, _)) = bitcoind_metrics_auth.as_ref() {
        command_bitcoind.0.push(flag!("-rpcauth={}", rpcauth));
    }

    let electrs_network: containers::electrs::Network = input.networks.clone().into();

    let command_electrs = command![
        "electrs",
        electrs_network.to_flag(),
        flag!("--daemon-dir=/bitcoind-data/"),
        flag!("--db-dir=/electrs-data/db"),
        flag!("--daemon-rpc-addr=bitcoind:{}", input.ports.bitcoind_rpc),
        flag!("--daemon-p2p-addr=bitcoind:{}", input.ports.bitcoind_p2p),
        flag!("--electrum-rpc-addr=0.0.0.0:{}", input.ports.electrs),
        flag!(input.metrics.is_some(); "--monitoring-addr=0.0.0.0:{}", ELECTRS_MONITORING_PORT),
        flag!("--log-filters=INFO"),
    ];

    let command_asb_controller = command![
        "asb-controller",
        flag!("--url=http://asb:{}", input.ports.asb_rpc_port),
    ];

    let command_asb_tracing_logger = command![
        "sh",
        flag!("-c"),
        flag!("exec tail -f /asb-data/logs/tracing*.log"),
    ];

    let command_rendezvous_node = command![
        "rendezvous-node",
        flag!("--data-dir=/rendezvous-data"),
        flag!("--port={}", input.ports.rendezvous_node_port),
    ];

    let date = chrono::Utc::now()
        .format("%Y-%m-%d %H:%M:%S UTC")
        .to_string();

    let (cloudflared_segment, configs_segment) = if let Some(cf) = input.cloudflared.as_ref() {
        // We clear the image's ENTRYPOINT below, so `command` must start with
        // the binary name, matching every other service in this compose file.
        let command_cloudflared = command![
            "cloudflared",
            flag!("--no-autoupdate"),
            flag!("tunnel"),
            flag!("--metrics"),
            flag!("0.0.0.0:{}", CLOUDFLARED_METRICS_PORT),
            flag!("run"),
            flag!("--token"),
            flag!("{}", cf.token),
        ];

        // The tunnel's ingress points at `wss-filter` when the swap site is
        // enabled, and Cloudflare answers 502 until HAProxy listens.
        let cloudflared_depends_on = match cf.swap_site {
            Some(_) => format!("\n    depends_on:\n      - {WSS_FILTER_SERVICE}"),
            None => String::new(),
        };

        let cloudflared_segment = format!(
            "\
  cloudflared:
    container_name: cloudflared
    {image_cloudflared}
    restart: unless-stopped
    logging: *default-logging{cloudflared_depends_on}
    expose:
      - {port_cloudflared_metrics}
    entrypoint: ''
    command: {command_cloudflared}\
",
            image_cloudflared = input.images.cloudflared.to_image_attribute(),
            port_cloudflared_metrics = CLOUDFLARED_METRICS_PORT,
        );

        match cf.swap_site.as_ref() {
            None => (cloudflared_segment, String::new()),
            Some(site) => {
                // HAProxy reads its config and the page from top-level
                // configs that are inline in this file, so no file on the
                // host can go missing and stop the WebSocket route.
                let wss_filter_segment = format!(
                    "\
  {WSS_FILTER_SERVICE}:
    container_name: {WSS_FILTER_SERVICE}
    {image_haproxy}
    restart: unless-stopped
    logging: *default-logging
    depends_on:
      - asb
    expose:
      - {WSS_FILTER_PORT}
    configs:
      - source: haproxy-cfg
        target: {HAPROXY_CONFIG_FILE_IN_CONTAINER}
      - source: swap-site-page
        target: {SWAP_SITE_PAGE_FILE_IN_CONTAINER}\
",
                    image_haproxy = input.images.haproxy.to_image_attribute(),
                );

                let configs_segment = format!(
                    "\
configs:
  haproxy-cfg:
    content: |
{haproxy_cfg}  swap-site-page:
    content: |
{swap_site_page}",
                    haproxy_cfg =
                        yaml_block_content(&build_wss_filter_haproxy_config(cf.internal_port)),
                    swap_site_page =
                        yaml_block_content(&build_swap_site_page(cf, site, input.networks.bitcoin)),
                );

                (
                    format!("{cloudflared_segment}\n  {wss_filter_segment}"),
                    configs_segment,
                )
            }
        }
    } else {
        (String::new(), String::new())
    };

    let (promtail_segment, promtail_volume) = if input.promtail.is_some() {
        // The promtail config file lives next to docker-compose.yml on the
        // host. It is generated by the orchestrator at the same time as the
        // compose file, with the URL/token/instance values baked in.
        //
        // docker-socket-proxy is the only container that mounts the docker
        // socket. It exposes only the read-only container + network APIs
        // (CONTAINERS=1, NETWORKS=1; POST stays disabled). promtail's docker
        // service discovery needs /networks to compute the network labels in
        // addition to listing containers, so both are required - but it still
        // never holds write/root-equivalent access to the host.
        let promtail_segment = format!(
            "\
  docker-socket-proxy:
    container_name: docker-socket-proxy
    {image_docker_socket_proxy}
    restart: unless-stopped
    logging: *default-logging
    environment:
      - CONTAINERS=1
      - NETWORKS=1
    volumes:
      - '/var/run/docker.sock:/var/run/docker.sock:ro'
    expose:
      - 2375
  promtail:
    container_name: promtail
    {image_promtail}
    restart: unless-stopped
    logging: *default-logging
    depends_on:
      - docker-socket-proxy
    volumes:
      - '{promtail_config_file}:/etc/promtail/promtail.yml:ro'
      - 'asb-data:/asb-data:ro'
      - 'promtail-positions:/var/lib/promtail'
    command: [\"-config.file=/etc/promtail/promtail.yml\"]\
",
            image_docker_socket_proxy = input.images.docker_socket_proxy.to_image_attribute(),
            image_promtail = input.images.promtail.to_image_attribute(),
            promtail_config_file = PROMTAIL_CONFIG_FILE,
        );
        (promtail_segment, "promtail-positions:")
    } else {
        (String::new(), "")
    };

    let (metrics_segment, metrics_volume) = if input.metrics.is_some() {
        let (_, exporter_password) = bitcoind_metrics_auth
            .as_ref()
            .expect("bitcoind metrics auth is generated whenever metrics are enabled");

        let metrics_segment = format!(
            "\
  bitcoin-exporter:
    container_name: bitcoin-exporter
    {image_bitcoin_exporter}
    restart: unless-stopped
    logging: *default-logging
    depends_on:
      - bitcoind
    environment:
      - BITCOIN_RPC_HOST=bitcoind
      - BITCOIN_RPC_PORT={bitcoind_rpc}
      - BITCOIN_RPC_USER=metrics
      - BITCOIN_RPC_PASSWORD={exporter_password}
      - METRICS_PORT={bitcoin_exporter_metrics_port}
    expose:
      - {bitcoin_exporter_metrics_port}
  cadvisor:
    container_name: cadvisor
    {image_cadvisor}
    restart: unless-stopped
    logging: *default-logging
    privileged: true
    cgroup: host
    command:
      # Workaround for cadvisor#3860
      - '--disable_metrics=disk'
    devices:
      - /dev/kmsg:/dev/kmsg
    volumes:
      - '/:/rootfs:ro'
      - '/var/run:/var/run:ro'
      - '/sys:/sys:ro'
      - '/var/lib/docker/:/var/lib/docker:ro'
      - '/dev/disk/:/dev/disk:ro'
    expose:
      - 8080
  prometheus-agent:
    container_name: prometheus-agent
    {image_prometheus_agent}
    restart: unless-stopped
    logging: *default-logging
    volumes:
      - '{prometheus_config_file}:/etc/prometheus/prometheus.yml:ro'
      - 'prometheus-agent-data:/prometheus'
    command: [\"--config.file=/etc/prometheus/prometheus.yml\", \"--agent\", \"--storage.agent.path=/prometheus\"]\
",
            image_bitcoin_exporter = input.images.bitcoin_exporter.to_image_attribute(),
            image_cadvisor = input.images.cadvisor.to_image_attribute(),
            image_prometheus_agent = input.images.prometheus_agent.to_image_attribute(),
            prometheus_config_file = PROMETHEUS_CONFIG_FILE,
            bitcoind_rpc = input.ports.bitcoind_rpc,
            bitcoin_exporter_metrics_port = BITCOIN_EXPORTER_METRICS_PORT,
        );
        (metrics_segment, "prometheus-agent-data:")
    } else {
        (String::new(), "")
    };

    let (tor_segment, tor_volume) = if input.want_tor {
        // This image comes with an empty /etc/tor/, so this is the entire config
        let command_tor = command![
            "tor",
            flag!("SocksPort"),
            flag!("0.0.0.0:{}", input.ports.tor_socks),
            flag!("DataDirectory"),
            flag!("/var/lib/tor"),
        ];

        let tor_segment = format!(
            "\
  tor:
    container_name: tor
    {image_tor}
    restart: unless-stopped
    logging: *default-logging
    volumes:
      - 'tor-data:/var/lib/tor/'
    expose:
      - {port_tor_socks}
    entrypoint: ''
    command: {command_tor}\
",
            port_tor_socks = input.ports.tor_socks,
            image_tor = input.images.tor.to_image_attribute(),
        );
        (tor_segment, "tor-data:")
    } else {
        (String::new(), "")
    };

    let electrs_monitoring_expose = if input.metrics.is_some() {
        format!("\n      - {ELECTRS_MONITORING_PORT}")
    } else {
        String::new()
    };

    let compose_str = format!(
        "\
# This file was auto-generated by `orchestrator` on {date}
#
# It is pinned to build the `asb` and `asb-controller` images from this commit:
# {PINNED_GIT_REPOSITORY}
#
# If the code does not match the hash, the build will fail. This ensures that the code cannot be altered by Github.
# The compiled `orchestrator` has this hash burned into the binary.
#
# To update the `asb` and `asb-controller` images, you need to either:
# - re-compile the `orchestrator` binary from a commit from Github
# - download a newer pre-compiled version of the `orchestrator` binary from Github.
#
# After updating the `orchestrator` binary, re-generate the compose file by running `orchestrator` again.
#
# The used images for `bitcoind`, `monerod`, `electrs`, `tor` are pinned to specific hashes which prevents them from being altered by the Docker registry.
#
# Please check for new releases regularly. Breaking network changes are rare, but they do happen from time to time.
name: {project_name}
x-logging: &default-logging
  driver: json-file
  options:
    max-size: '{log_max_size}'
    max-file: '{log_max_file}'
services:
  monerod:
    container_name: monerod
    {image_monerod}
    restart: unless-stopped
    logging: *default-logging
    user: root
    volumes:
      - 'monerod-data:/monerod-data/'
    expose:
      - {port_monerod_rpc}
    entrypoint: ''
    command: {command_monerod}
  bitcoind:
    container_name: bitcoind
    {image_bitcoind}
    restart: unless-stopped
    logging: *default-logging
    volumes:
      - 'bitcoind-data:/bitcoind-data/'
    expose:
      - {port_bitcoind_rpc}
      - {port_bitcoind_p2p}
    user: root
    entrypoint: ''
    command: {command_bitcoind}
  electrs:
    container_name: electrs
    {image_electrs}
    restart: unless-stopped
    logging: *default-logging
    user: root
    depends_on:
      - bitcoind
    volumes:
      - 'bitcoind-data:/bitcoind-data'
      - 'electrs-data:/electrs-data'
    expose:
      - {electrs_port}{electrs_monitoring_expose}
    entrypoint: ''
    command: {command_electrs}
  {tor_segment}
  {cloudflared_segment}
  {promtail_segment}
  {metrics_segment}
  asb:
    container_name: asb
    {image_asb}
    restart: unless-stopped
    logging: *default-logging
    cap_add:
      - SYS_PTRACE
    sysctls:
      - net.ipv4.tcp_tw_reuse=1
    ulimits:
      nofile: 524288
    depends_on:
      - electrs
    volumes:
      - '{asb_config_path_on_host}:{asb_config_path_inside_container}'
      # makes `docker compose up` fail if the keyfile is missing
      - type: bind
        source: '{asb_rpc_auth_file_on_host}'
        target: '{asb_rpc_auth_file_in_container}'
        read_only: true
        bind:
          create_host_path: false
      - 'asb-data:{asb_data_dir}'
    ports:
      - '0.0.0.0:{asb_libp2p_port}:{asb_libp2p_port}'
    entrypoint: ''
    command: {command_asb}
  asb-controller:
    container_name: asb-controller
    {image_asb_controller}
    stdin_open: true
    tty: true
    restart: unless-stopped
    logging: *default-logging
    depends_on:
      - asb
    entrypoint: ''
    command: {command_asb_controller}
  asb-tracing-logger:
    container_name: asb-tracing-logger
    {image_asb_tracing_logger}
    restart: unless-stopped
    logging: *default-logging
    depends_on:
      - asb
    volumes:
      - 'asb-data:/asb-data:ro'
    entrypoint: ''
    command: {command_asb_tracing_logger}
  rendezvous-node:
    container_name: rendezvous-node
    {image_rendezvous_node}
    restart: unless-stopped
    logging: *default-logging
    volumes:
      - 'rendezvous-data:/rendezvous-data'
    ports:
      - '0.0.0.0:{rendezvous_node_port}:{rendezvous_node_port}'
    entrypoint: ''
    command: {command_rendezvous_node}
volumes:
  monerod-data:
  bitcoind-data:
  electrs-data:
  asb-data:
  rendezvous-data:
  {tor_volume}
  {promtail_volume}
  {metrics_volume}
{configs_segment}",
        log_max_size = DOCKER_LOG_MAX_SIZE,
        log_max_file = DOCKER_LOG_MAX_FILE,
        port_monerod_rpc = input.ports.monerod_rpc,
        port_bitcoind_rpc = input.ports.bitcoind_rpc,
        port_bitcoind_p2p = input.ports.bitcoind_p2p,
        electrs_port = input.ports.electrs,
        electrs_monitoring_expose = electrs_monitoring_expose,
        asb_libp2p_port = input.ports.asb_libp2p,
        rendezvous_node_port = input.ports.rendezvous_node_port,
        image_monerod = input.images.monerod.to_image_attribute(),
        image_electrs = input.images.electrs.to_image_attribute(),
        image_bitcoind = input.images.bitcoind.to_image_attribute(),
        image_asb = input.images.asb.to_image_attribute(),
        image_asb_controller = input.images.asb_controller.to_image_attribute(),
        image_asb_tracing_logger = input.images.asb_tracing_logger.to_image_attribute(),
        image_rendezvous_node = input.images.rendezvous_node.to_image_attribute(),
        command_rendezvous_node = command_rendezvous_node,
        asb_data_dir = input.directories.asb_data_dir.display(),
        asb_config_path_on_host = input.directories.asb_config_path_on_host(),
        asb_config_path_inside_container = input.directories.asb_config_path_inside_container().display(),
        asb_rpc_auth_file_on_host = ASB_RPC_AUTH_FILE_ON_HOST,
        asb_rpc_auth_file_in_container = ASB_RPC_AUTH_FILE_IN_CONTAINER,
    );

    validate_compose(&compose_str);

    compose_str
}

/// Builds the YAML body of `promtail.yml`.
///
/// Values from [`PromtailConfig`] are baked directly into the file — the
/// container does not need env-var expansion at runtime, and the bearer
/// token never appears in `docker-compose.yml`.
///
/// Two scrape jobs are emitted, both labelled with the same `host` so a
/// deployment can be selected as a whole:
/// - `asb-tracing` tails every `*.log` file under `/asb-data/logs/` (where
///   `asb` writes `tracing.*`, `tracing-libp2p.*`, `tracing-monero-wallet.*`,
///   `tracing-tor.*`, etc.) and labels each stream with the component
///   extracted from the file name.
/// - `node` discovers the `bitcoind`/`monerod`/`electrs`/`tor` containers
///   through the docker-socket-proxy and tails their stdout, labelling each
///   stream with `job: node` and the `container` name. These daemons log plain
///   text (electrs has no log file at all), so they are shipped as raw lines
///   rather than parsed as JSON.
pub fn build_promtail_yml(cfg: &PromtailConfig) -> String {
    // The single quote in YAML single-quoted strings is escaped by doubling
    // it. We single-quote every interpolated value so URLs containing
    // colons/slashes and tokens with special characters stay literal.
    fn yaml_single_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    format!(
        "\
server:
  http_listen_port: 9080
  grpc_listen_port: 0

positions:
  filename: /var/lib/promtail/positions.yaml

clients:
  - url: {url}
    bearer_token: {token}
    backoff_config:
      min_period: 1s
      max_period: 5m
      max_retries: 0

scrape_configs:
  - job_name: asb-tracing
    static_configs:
      - targets: [localhost]
        labels:
          job: asb
          host: {instance}
          __path__: /asb-data/logs/*.log
    pipeline_stages:
      - regex:
          source: filename
          expression: '/asb-data/logs/(?P<component>[^./]+)'
      - labels:
          component:
      - json:
          expressions:
            level: level
            ts: timestamp
            msg: fields.message
      - timestamp:
          source: ts
          format: RFC3339Nano
          fallback_formats:
            - RFC3339
          action_on_failure: skip
      - labels:
          level:
  - job_name: node
    docker_sd_configs:
      - host: tcp://docker-socket-proxy:2375
        refresh_interval: 5s
    relabel_configs:
      - source_labels: [__meta_docker_container_name]
        regex: '/?(bitcoind|monerod|electrs|tor)'
        action: keep
      - source_labels: [__meta_docker_container_name]
        regex: '/?(.*)'
        target_label: container
        replacement: '$1'
      - target_label: job
        replacement: node
      - target_label: host
        replacement: {instance}
",
        url = yaml_single_quote(&cfg.loki_push_url),
        token = yaml_single_quote(&cfg.loki_push_token),
        instance = yaml_single_quote(&cfg.instance),
    )
}

/// Builds `prometheus.yml`. Always scrapes cadvisor, the ASB's libp2p endpoint,
/// the bitcoin-exporter and electrs; also scrapes cloudflared when
/// `scrape_cloudflared` is set.
pub fn build_prometheus_agent_yml(
    cfg: &MetricsConfig,
    asb_metrics_port: u16,
    scrape_cloudflared: bool,
) -> String {
    fn yaml_single_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    let cloudflared_scrape = if scrape_cloudflared {
        format!(
            "
  - job_name: cloudflared
    static_configs:
      - targets: ['cloudflared:{CLOUDFLARED_METRICS_PORT}']"
        )
    } else {
        String::new()
    };

    format!(
        "\
global:
  scrape_interval: 30s
  external_labels:
    host: {instance}

scrape_configs:
  - job_name: cadvisor
    static_configs:
      - targets: ['cadvisor:8080']
  - job_name: asb
    static_configs:
      - targets: ['asb:{asb_metrics_port}']
  - job_name: bitcoind
    static_configs:
      - targets: ['bitcoin-exporter:{bitcoin_exporter_metrics_port}']
  - job_name: electrs
    static_configs:
      - targets: ['electrs:{electrs_monitoring_port}']{cloudflared_scrape}

remote_write:
  - url: {url}
    bearer_token: {token}
",
        instance = yaml_single_quote(&cfg.instance),
        bitcoin_exporter_metrics_port = BITCOIN_EXPORTER_METRICS_PORT,
        electrs_monitoring_port = ELECTRS_MONITORING_PORT,
        url = yaml_single_quote(&cfg.remote_write_url),
        token = yaml_single_quote(&cfg.token),
    )
}

/// Builds the `haproxy.cfg` of `wss-filter`.
///
/// The public frontend only accepts requests that carry exactly one valid
/// `CF-Connecting-IP` header and tracks each client IP in a stick table: too
/// many concurrent connections are refused, and a client above the request
/// rate is banned. Then it routes:
/// - a WebSocket upgrade goes to the ASB through a loopback TCP hop that
///   limits the bandwidth of each tunnel;
/// - `GET /` and `HEAD /` get the swap site page, answered by HAProxy;
/// - everything else is answered by HAProxy and never reaches the ASB.
///
/// The page rule comes after the stick table rules, so page loads count
/// towards the per-IP limits.
pub fn build_wss_filter_haproxy_config(asb_ws_port: u16) -> String {
    format!(
        "\
global
  log stdout format raw local0

frontend tunnel-limiter
  bind 127.0.0.1:{WSS_FILTER_TUNNEL_LIMITER_PORT}
  mode tcp
  timeout client {WSS_TUNNEL_IDLE_TIMEOUT_SECS}s
  filter bwlim-in upload default-limit {WSS_TUNNEL_BANDWIDTH_LIMIT_BYTES_PER_SEC} default-period 1s
  tcp-request content set-bandwidth-limit upload
  default_backend asb-ws
  no log

backend asb-ws
  mode tcp
  timeout connect 5s
  timeout server {WSS_TUNNEL_IDLE_TIMEOUT_SECS}s
  filter bwlim-out download default-limit {WSS_TUNNEL_BANDWIDTH_LIMIT_BYTES_PER_SEC} default-period 1s
  tcp-response content set-bandwidth-limit download
  server asb asb:{asb_ws_port} resolvers docker init-addr none
  no log

defaults
  log global
  mode http
  option httplog
  option dontlognull
  option http-server-close
  timeout connect 5s
  timeout client 30s
  timeout client-fin 5s
  timeout server 30s
  timeout server-fin 5s
  timeout http-request 5s
  timeout tunnel {WSS_TUNNEL_IDLE_TIMEOUT_SECS}s

resolvers docker
  nameserver docker 127.0.0.11:53

frontend wss
  bind :{WSS_FILTER_PORT}
  stick-table type ipv6 size 100k expire {WSS_BAN_DURATION_SECS}s store http_req_rate({WSS_BAN_WINDOW_SECS}s),conn_cur,gpc0
  acl one_client_ip req.hdr_cnt(cf-connecting-ip) eq 1
  acl valid_client_ip req.hdr_ip(cf-connecting-ip) -m found
  http-request deny deny_status 400 unless one_client_ip valid_client_ip
  http-request track-sc0 req.hdr_ip(cf-connecting-ip)
  http-request sc-inc-gpc0(0) if {{ sc_http_req_rate(0) gt {WSS_BAN_THRESHOLD} }} {{ sc_get_gpc0(0) eq 0 }}
  http-request deny deny_status 429 if {{ sc_get_gpc0(0) gt 0 }}
  http-request deny deny_status 429 if {{ sc_conn_cur(0) gt {WSS_MAX_CONNECTIONS_PER_IP} }}
  acl websocket req.hdr(upgrade) -i websocket
  acl site_page path /
  http-request return status 200 content-type \"text/html; charset=utf-8\" file {SWAP_SITE_PAGE_FILE_IN_CONTAINER} hdr cache-control \"no-cache\" hdr x-content-type-options \"nosniff\" hdr x-frame-options \"DENY\" hdr content-security-policy \"{SWAP_SITE_CONTENT_SECURITY_POLICY}\" hdr referrer-policy \"no-referrer\" if site_page METH_GET !websocket
  http-request return status 405 hdr allow \"GET, HEAD\" if site_page !websocket
  http-request deny deny_status 404 unless websocket
  default_backend tunnel-limiter-entry

backend tunnel-limiter-entry
  server limiter 127.0.0.1:{WSS_FILTER_TUNNEL_LIMITER_PORT}
"
    )
}

/// Builds the swap site page from its template.
///
/// The `<eigenwallet-swap>` tag names this ASB as the maker, with the
/// tunnel's hostname as its label and its only route.
pub fn build_swap_site_page(
    cf: &CloudflaredConfig,
    site: &SwapSiteConfig,
    bitcoin_network: bitcoin::Network,
) -> String {
    let network = match bitcoin_network {
        bitcoin::Network::Bitcoin => "mainnet",
        bitcoin::Network::Testnet => "testnet",
        other => panic!("The swap site does not support the Bitcoin network {other}"),
    };
    let maker = serde_json::json!({
        "label": cf.external_host,
        "address": format!("/dns4/{}/tcp/{}/wss/p2p/{}", cf.external_host, cf.external_port, site.peer_id),
    });

    let page = SWAP_SITE_PAGE_TEMPLATE
        .replace("%NETWORK%", network)
        .replace("%MAKER%", &html_escape(&maker.to_string()))
        .replace("%HOST%", &html_escape(&cf.external_host));

    assert!(
        page.len() <= SWAP_SITE_PAGE_MAX_BYTES,
        "The swap site page has {} bytes, but HAProxy serves at most {SWAP_SITE_PAGE_MAX_BYTES}",
        page.len()
    );

    page
}

pub struct Flags(Vec<Flag>);

/// Displays a list of flags into the "Exec form" supported by Docker
/// This is documented here:
/// https://docs.docker.com/reference/dockerfile/#exec-form
///
/// E.g ["/bin/bash", "-c", "echo hello"]
impl Display for Flags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Collect all non-none flags
        let flags = self
            .0
            .iter()
            .filter_map(|f| f.0.as_ref())
            .collect::<Vec<_>>();

        // String-escape each flag (""s, newline -> \n), join with a comma, put the whole thing in [], escape $ (which is a docker variable)
        write!(
            f,
            "[{}]",
            flags
                .into_iter()
                .map(|f| format!("{:?}", f.replace('$', "$$")))
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

pub struct Flag(pub Option<String>);

pub trait IntoFlag {
    /// Converts into a flag that can be used in a docker compose file
    fn to_flag(self) -> Flag;
    /// Converts into a string that can be used for display purposes
    fn to_display(self) -> &'static str;
}

pub trait IntoSpec {
    fn to_spec(self) -> String;
}

impl IntoSpec for OrchestratorInput {
    fn to_spec(self) -> String {
        build(self)
    }
}

/// Converts something into either a:
/// - image: <image>
/// - build: <url to git repo>
pub trait IntoImageAttribute {
    fn to_image_attribute(self) -> String;
}

impl IntoImageAttribute for OrchestratorImage {
    fn to_image_attribute(self) -> String {
        match self {
            OrchestratorImage::Registry(image) => format!("image: {image}"),
            OrchestratorImage::Build(input) if input.keep_git_dir => format!(
                r#"build: {{ context: "{}", dockerfile: "{}", network: "host", args: {{ BUILDKIT_CONTEXT_KEEP_GIT_DIR: "1" }} }}"#,
                input.context, input.dockerfile
            ),
            OrchestratorImage::Build(input) => format!(
                r#"build: {{ context: "{}", dockerfile: "{}", network: "host" }}"#,
                input.context, input.dockerfile
            ),
        }
    }
}

/// Generates a bitcoind `-rpcauth` credential and the matching plaintext
/// password, in Bitcoin Core's `rpcauth.py` format
/// `<user>:<salt_hex>$<hmac_sha256(salt_hex, password)>`.
///
/// `-rpcauth` rather than `-rpcpassword` because the latter suppresses
/// bitcoind's `.cookie` file, which electrs authenticates with. The password
/// is alphanumeric so it is safe in an HTTP Basic Auth header and the compose
/// file.
fn generate_bitcoind_rpcauth(username: &str) -> (String, String) {
    use hmac::{Hmac, Mac};
    use rand::Rng;
    use rand::distributions::Alphanumeric;
    use sha2::Sha256;

    let mut rng = rand::thread_rng();

    // 16-byte salt, hex-encoded, exactly as rpcauth.py does.
    let mut salt = [0u8; 16];
    rng.fill(&mut salt[..]);
    let salt = hex::encode(salt);

    let password: String = (&mut rng)
        .sample_iter(&Alphanumeric)
        .take(32)
        .map(char::from)
        .collect();

    let mut mac =
        Hmac::<Sha256>::new_from_slice(salt.as_bytes()).expect("HMAC accepts any key length");
    mac.update(password.as_bytes());
    let hash = hex::encode(mac.finalize().into_bytes());

    (format!("{username}:{salt}${hash}"), password)
}

/// Indents `content` as the body of a YAML block scalar under `content: |`.
///
/// Compose interpolates `content`, so every `$` is escaped as `$$`.
fn yaml_block_content(content: &str) -> String {
    content
        .replace('$', "$$")
        .lines()
        .map(|line| match line {
            "" => "\n".to_string(),
            line => format!("      {line}\n"),
        })
        .collect()
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn validate_compose(compose_str: &str) {
    serde_yaml::from_str::<Compose>(compose_str).unwrap_or_else(|_| {
        panic!("Expected generated compose spec to be valid. But it was not. This is the spec: \n\n{compose_str}")
    });
}
