#![allow(unused_crate_dependencies)]

use swap_orchestrator::compose::{
    CloudflaredConfig, IntoSpec, MetricsConfig, OrchestratorDirectories, OrchestratorImage,
    OrchestratorImages, OrchestratorInput, OrchestratorNetworks, OrchestratorPorts, PromtailConfig,
    SWAP_SITE_PAGE_MAX_BYTES, SwapSiteConfig, build_prometheus_agent_yml, build_promtail_yml,
    build_swap_site_page,
};
use swap_orchestrator::images;

fn make_input(
    want_tor: bool,
    cloudflared: Option<CloudflaredConfig>,
    promtail: Option<PromtailConfig>,
    metrics: Option<MetricsConfig>,
) -> OrchestratorInput {
    let source_build_context = images::source_build_context(None);
    OrchestratorInput {
        ports: OrchestratorPorts {
            monerod_rpc: 38081,
            bitcoind_rpc: 18332,
            bitcoind_p2p: 18333,
            electrs: 60001,
            tor_socks: 9050,
            asb_libp2p: 9839,
            asb_rpc_port: 9944,
            asb_metrics_port: 9945,
            rendezvous_node_port: 8888,
        },
        networks: OrchestratorNetworks {
            monero: monero_address::Network::Stagenet,
            bitcoin: bitcoin::Network::Testnet,
        },
        images: OrchestratorImages {
            monerod: OrchestratorImage::Registry(images::MONEROD_IMAGE.to_string()),
            electrs: OrchestratorImage::Registry(images::ELECTRS_IMAGE.to_string()),
            bitcoind: OrchestratorImage::Registry(images::BITCOIND_IMAGE.to_string()),
            tor: OrchestratorImage::Registry(images::TOR_IMAGE.to_string()),
            rendezvous_node: OrchestratorImage::Build(images::rendezvous_node_image_from_source(
                &source_build_context,
            )),
            asb: OrchestratorImage::Build(images::asb_image_from_source(&source_build_context)),
            asb_controller: OrchestratorImage::Build(images::asb_controller_image_from_source(
                &source_build_context,
            )),
            asb_tracing_logger: OrchestratorImage::Registry(
                images::ASB_TRACING_LOGGER_IMAGE.to_string(),
            ),
            cloudflared: OrchestratorImage::Registry(images::CLOUDFLARED_IMAGE.to_string()),
            promtail: OrchestratorImage::Registry(images::PROMTAIL_IMAGE.to_string()),
            docker_socket_proxy: OrchestratorImage::Registry(
                images::DOCKER_SOCKET_PROXY_IMAGE.to_string(),
            ),
            cadvisor: OrchestratorImage::Registry(images::CADVISOR_IMAGE.to_string()),
            prometheus_agent: OrchestratorImage::Registry(images::PROMETHEUS_IMAGE.to_string()),
            bitcoin_exporter: OrchestratorImage::Registry(
                images::BITCOIN_PROMETHEUS_EXPORTER_IMAGE.to_string(),
            ),
            haproxy: OrchestratorImage::Registry(images::HAPROXY_IMAGE.to_string()),
        },
        directories: OrchestratorDirectories {
            asb_data_dir: std::path::PathBuf::from(swap_orchestrator::compose::ASB_DATA_DIR),
        },
        want_tor,
        cloudflared,
        promtail,
        metrics,
    }
}

fn sample_cloudflared_config() -> CloudflaredConfig {
    CloudflaredConfig {
        token: "test-token".to_string(),
        external_host: "atomic.exolix.com".to_string(),
        external_port: 443,
        internal_port: 8080,
        swap_site: None,
    }
}

fn sample_swap_site_cloudflared_config() -> CloudflaredConfig {
    CloudflaredConfig {
        swap_site: Some(SwapSiteConfig {
            peer_id: "12D3KooWRV7oDNZDoKL7FGfaZ1dGUPd33yiqXmEELbM1sFCC9eDr"
                .parse()
                .expect("peer ID to be valid"),
        }),
        external_host: "swap.example.com".to_string(),
        ..sample_cloudflared_config()
    }
}

fn sample_promtail_config() -> PromtailConfig {
    PromtailConfig {
        loki_push_url: "https://loki-asb-logs.example.com/loki/api/v1/push".to_string(),
        loki_push_token: "test-token".to_string(),
        instance: "asb-test-1".to_string(),
    }
}

fn sample_metrics_config() -> MetricsConfig {
    MetricsConfig {
        remote_write_url: "https://loki-asb-logs.example.com/api/v1/write".to_string(),
        token: "test-token".to_string(),
        instance: "asb-test-1".to_string(),
    }
}

#[test]
fn test_orchestrator_spec_generation() {
    // `to_spec` runs `validate_compose` internally, so generating each
    // variant is enough to catch indentation regressions in the optional
    // tor / cloudflared / promtail segments.
    let _ = make_input(false, None, None, None).to_spec();
    let _ = make_input(true, None, None, None).to_spec();
    let _ = make_input(false, Some(sample_cloudflared_config()), None, None).to_spec();
    let _ = make_input(true, Some(sample_cloudflared_config()), None, None).to_spec();
    let compose = make_input(false, None, Some(sample_promtail_config()), None).to_spec();
    let _ = make_input(true, None, Some(sample_promtail_config()), None).to_spec();

    // promtail's docker SD needs the networks API, not just containers, or
    // discovery 403s on /networks and no node logs ship.
    assert!(compose.contains("NETWORKS=1"));
    let _ = make_input(
        true,
        Some(sample_cloudflared_config()),
        Some(sample_promtail_config()),
        None,
    )
    .to_spec();
    let _ = make_input(
        true,
        Some(sample_cloudflared_config()),
        Some(sample_promtail_config()),
        Some(sample_metrics_config()),
    )
    .to_spec();

    // With metrics enabled, both cadvisor and the prometheus agent must appear.
    let metrics_compose = make_input(
        true,
        Some(sample_cloudflared_config()),
        Some(sample_promtail_config()),
        Some(sample_metrics_config()),
    )
    .to_spec();
    assert!(metrics_compose.contains("container_name: cadvisor"));
    assert!(metrics_compose.contains("container_name: prometheus-agent"));
    assert!(metrics_compose.contains("prometheus-agent-data:"));

    assert!(metrics_compose.contains("container_name: bitcoin-exporter"));
    assert!(metrics_compose.contains("BITCOIN_RPC_HOST=bitcoind"));
    assert!(metrics_compose.contains("\"-rpcauth=metrics:"));
    assert!(metrics_compose.contains("--monitoring-addr=0.0.0.0:4224"));

    // Without metrics, none of the metrics services or endpoints are generated.
    let plain = make_input(false, None, None, None).to_spec();
    assert!(!plain.contains("cadvisor"));
    assert!(!plain.contains("prometheus-agent"));
    assert!(!plain.contains("bitcoin-exporter"));
    assert!(!plain.contains("-rpcauth"));
    assert!(!plain.contains("--monitoring-addr"));
}

#[test]
fn test_gh_token_inlined_into_build_context() {
    let context = images::source_build_context(Some("ghp_exampletoken"));
    assert!(context.starts_with("https://ghp_exampletoken@github.com/"));

    // A spec built from the authenticated context must still validate, and the
    // token must reach the build attribute of every source-built service.
    let mut input = make_input(false, None, None, None);
    input.images.asb = OrchestratorImage::Build(images::asb_image_from_source(&context));
    input.images.asb_controller =
        OrchestratorImage::Build(images::asb_controller_image_from_source(&context));
    input.images.rendezvous_node =
        OrchestratorImage::Build(images::rendezvous_node_image_from_source(&context));

    let compose = input.to_spec();
    assert_eq!(compose.matches("ghp_exampletoken@github.com").count(), 3);
    assert_eq!(compose.matches("BUILDKIT_CONTEXT_KEEP_GIT_DIR").count(), 1);
}

#[test]
fn test_source_build_context_without_token_is_clean() {
    let context = images::source_build_context(None);
    assert!(context.starts_with("https://github.com/"));
    assert!(!context.contains('@'));
}

#[test]
fn test_promtail_yml_is_valid_yaml() {
    let yml = build_promtail_yml(&sample_promtail_config());
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&yml).expect("promtail.yml must be valid YAML");

    // Sanity-check that the labels and the bearer token actually landed
    // where promtail expects them. If the template is mis-formatted these
    // lookups will fail loudly.
    let host = parsed["scrape_configs"][0]["static_configs"][0]["labels"]["host"]
        .as_str()
        .expect("host label must be present");
    assert_eq!(host, "asb-test-1");

    let token = parsed["clients"][0]["bearer_token"]
        .as_str()
        .expect("bearer_token must be present");
    assert_eq!(token, "test-token");
}

#[test]
fn test_promtail_yml_escapes_single_quotes() {
    // A token with an embedded single quote would break naive interpolation;
    // verify the YAML still parses and the round-trip preserves the value.
    let cfg = PromtailConfig {
        loki_push_url: "https://loki.example.com/loki/api/v1/push".to_string(),
        loki_push_token: "abc'def".to_string(),
        instance: "asb-quote-1".to_string(),
    };
    let yml = build_promtail_yml(&cfg);
    let parsed: serde_yaml::Value = serde_yaml::from_str(&yml).expect("must be valid YAML");
    assert_eq!(
        parsed["clients"][0]["bearer_token"].as_str(),
        Some("abc'def")
    );
}

#[test]
fn test_promtail_yml_ships_node_container_logs() {
    let yml = build_promtail_yml(&sample_promtail_config());
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&yml).expect("promtail.yml must be valid YAML");

    let node_job = parsed["scrape_configs"]
        .as_sequence()
        .expect("scrape_configs must be a list")
        .iter()
        .find(|job| job["job_name"].as_str() == Some("node"))
        .expect("a `node` scrape job must be present");

    // The node logs are read through the docker-socket-proxy, not a file path.
    assert_eq!(
        node_job["docker_sd_configs"][0]["host"].as_str(),
        Some("tcp://docker-socket-proxy:2375")
    );

    // Only the daemon containers are shipped.
    let keep = node_job["relabel_configs"][0]["regex"]
        .as_str()
        .expect("keep regex must be present");
    assert_eq!(keep, "/?(bitcoind|monerod|electrs|tor)");

    // Node logs carry the same `host` label as the asb logs so a whole
    // deployment selects with one query.
    let host_relabel = node_job["relabel_configs"]
        .as_sequence()
        .expect("relabel_configs must be a list")
        .iter()
        .find(|rc| rc["target_label"].as_str() == Some("host"))
        .expect("a host relabel must be present");
    assert_eq!(host_relabel["replacement"].as_str(), Some("asb-test-1"));
}

#[test]
fn test_prometheus_agent_yml_is_valid_and_wired() {
    let yml = build_prometheus_agent_yml(&sample_metrics_config(), 9945, false);
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&yml).expect("prometheus.yml must be valid YAML");

    // The host external label must match the Promtail instance so metrics and
    // logs share one selector in Grafana.
    assert_eq!(
        parsed["global"]["external_labels"]["host"].as_str(),
        Some("asb-test-1")
    );

    // The agent scrapes the local cadvisor and pushes to the remote endpoint
    // with the shared bearer token.
    assert_eq!(
        parsed["scrape_configs"][0]["static_configs"][0]["targets"][0].as_str(),
        Some("cadvisor:8080")
    );

    // The agent also scrapes the ASB's libp2p Prometheus endpoint.
    assert_eq!(
        parsed["scrape_configs"][1]["static_configs"][0]["targets"][0].as_str(),
        Some("asb:9945")
    );

    assert_eq!(
        parsed["scrape_configs"][2]["job_name"].as_str(),
        Some("bitcoind")
    );
    assert_eq!(
        parsed["scrape_configs"][2]["static_configs"][0]["targets"][0].as_str(),
        Some("bitcoin-exporter:9332")
    );
    assert_eq!(
        parsed["scrape_configs"][3]["job_name"].as_str(),
        Some("electrs")
    );
    assert_eq!(
        parsed["scrape_configs"][3]["static_configs"][0]["targets"][0].as_str(),
        Some("electrs:4224")
    );

    let remote = &parsed["remote_write"][0];
    assert_eq!(
        remote["url"].as_str(),
        Some("https://loki-asb-logs.example.com/api/v1/write")
    );
    assert_eq!(remote["bearer_token"].as_str(), Some("test-token"));

    // Without the tunnel, cloudflared is not scraped.
    assert!(parsed["scrape_configs"][4].is_null());
}

#[test]
fn test_prometheus_agent_scrapes_cloudflared_when_enabled() {
    let yml = build_prometheus_agent_yml(&sample_metrics_config(), 9945, true);
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&yml).expect("prometheus.yml must be valid YAML");

    // cloudflared is appended after the four always-present jobs.
    assert_eq!(
        parsed["scrape_configs"][4]["job_name"].as_str(),
        Some("cloudflared")
    );
    assert_eq!(
        parsed["scrape_configs"][4]["static_configs"][0]["targets"][0].as_str(),
        Some("cloudflared:2000")
    );
}

#[test]
fn test_asb_publishes_libp2p_port() {
    let spec = make_input(false, None, None, None).to_spec();

    assert!(spec.contains("- '0.0.0.0:9839:9839'"));
    assert!(spec.contains("http://asb:9944"));
    assert!(spec.contains("net.ipv4.tcp_tw_reuse=1"));
}

#[test]
fn test_swap_site_compose_inlines_haproxy_config_and_page() {
    // Without the site, cloudflared forwards to the asb directly.
    let tunnel_only = make_input(false, Some(sample_cloudflared_config()), None, None).to_spec();
    assert!(!tunnel_only.contains("wss-filter"));
    assert!(!tunnel_only.contains("--quote-http-bind"));
    assert!(!tunnel_only.contains("configs:"));
    let tunnel_only: serde_yaml::Value = serde_yaml::from_str(&tunnel_only).expect("valid YAML");
    assert!(tunnel_only["services"]["cloudflared"]["depends_on"].is_null());

    let compose = make_input(
        false,
        Some(sample_swap_site_cloudflared_config()),
        None,
        None,
    )
    .to_spec();
    let parsed: serde_yaml::Value = serde_yaml::from_str(&compose).expect("valid YAML");

    assert_eq!(
        parsed["services"]["cloudflared"]["depends_on"][0].as_str(),
        Some("wss-filter")
    );

    assert!(compose.contains("--quote-http-bind-host=0.0.0.0"));
    assert!(compose.contains("--quote-http-bind-port=9946"));
    assert!(!compose.contains("9946:9946"));

    let wss_filter = &parsed["services"]["wss-filter"];
    assert_eq!(wss_filter["image"].as_str(), Some(images::HAPROXY_IMAGE));
    assert_eq!(
        wss_filter["configs"][0]["target"].as_str(),
        Some("/usr/local/etc/haproxy/haproxy.cfg")
    );

    let haproxy_cfg = parsed["configs"]["haproxy-cfg"]["content"]
        .as_str()
        .expect("haproxy.cfg to be inline");
    assert!(haproxy_cfg.contains("server asb asb:8080 resolvers docker init-addr none"));

    assert!(haproxy_cfg.contains("use_backend asb-quote if quote !websocket"));
    assert!(haproxy_cfg.contains("server asb asb:9946 resolvers docker init-addr none"));

    // Page loads count towards the per-IP limits.
    let track = haproxy_cfg.find("track-sc0").expect("per-IP tracking");
    let page = haproxy_cfg.find("swap-site.html").expect("page rule");
    assert!(track < page);

    let page = parsed["configs"]["swap-site-page"]["content"]
        .as_str()
        .expect("page to be inline");
    assert!(page.contains(r#"network="testnet""#));
    assert!(page.contains("/dns4/swap.example.com/tcp/443/wss/p2p/12D3KooWRV7oDNZDoKL7FGfaZ1dGUPd33yiqXmEELbM1sFCC9eDr"));
    assert!(!page.contains("<script"));
}

#[test]
fn test_swap_site_page_fits_one_haproxy_buffer() {
    let cf = sample_swap_site_cloudflared_config();
    let site = cf.swap_site.clone().expect("swap site to be set");
    let page = build_swap_site_page(&cf, &site, bitcoin::Network::Bitcoin);

    assert!(page.len() <= SWAP_SITE_PAGE_MAX_BYTES);
    assert!(page.contains(r#"network="mainnet""#));
    assert!(
        page.contains("maker='{&quot;address&quot;:&quot;/dns4/swap.example.com/tcp/443/wss/p2p/")
    );
}
