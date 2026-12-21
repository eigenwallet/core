# Orchestrator

The `orchestrator` tool helps you setup a secure, reliable and production environment for running an ASB. It guides you through a series of prompts to generate a customized [Docker](https://docs.docker.com/) environment using [Docker Compose](https://docs.docker.com/compose/).

## Getting started

Ensure you have [Docker](https://docs.docker.com/engine/install/) and [Docker Compose](https://docs.docker.com/compose/install/) installed on your machine.

If you're not compiling the `orchestrator` from source you can grab the latest [release](https://github.com/eigenwallet/core/releases) from the download section.

> [!TIP]
> **Linux x86_64 quick install**
>
> Run the commands below if you're on a Linux x86 server.
> It'll download the latest archive from Github, extract the binary and make it executable.
> You can also run this to update a pre-existing `orchestrator` install.
>
> Download the archive which contains the pre-compiled binary:
>
> ```bash
> name="$(
>   curl -fsSL https://api.github.com/repos/eigenwallet/core/releases/latest \
>   | grep -oE '"name":\s*"orchestrator_[^"]*_Linux_x86_64\.tar"' \
>   | head -n1 | cut -d'"' -f4
> )"
> curl -fL -o "orchestrator_linux.tar" "https://github.com/eigenwallet/core/releases/latest/download/$name"
> ```
>
> Extract the archive to get the `orchestrator` binary
>
> ```bash
> tar -xf ./orchestrator_linux.tar
> ```
>
> Make the binary executable
>
> ```bash
> chmod +x orchestrator
> ```

Run the command below to start the wizard. It’ll guide you through a bunch of questions to generate the `config.toml` file and the `docker-compose.yml` file based on your needs. You can always modify the `config.toml` later on to modify specific things about your `asb` like the minimum swap amount or the configured markup.

To also ship the `asb` tracing logs and the `bitcoind`/`monerod`/`electrs`/`tor` container logs to a Loki endpoint, set `PROMTAIL_LOKI_PUSH_URL`, `PROMTAIL_LOKI_PUSH_TOKEN`, and `PROMTAIL_INSTANCE` before running the orchestrator — this adds `promtail` and `docker-socket-proxy` services to the generated `docker-compose.yml`. All streams are labelled with `host=<instance>`; the daemon logs additionally carry `job=node` and `container=<name>`.

To additionally ship per-container resource metrics (cpu, memory, pids, network, fs) to a Prometheus `remote_write` endpoint, set `METRICS_REMOTE_WRITE_URL` — this adds `cadvisor` and `prometheus-agent` services to the generated `docker-compose.yml`. The agent also scrapes `bitcoind` (through a [bitcoin-prometheus-exporter](https://github.com/jvstein/bitcoin-prometheus-exporter) service, which authenticates with a static `-rpcauth` credential added to `bitcoind` — the cookie that `electrs` uses stays intact) and `electrs`' own built-in Prometheus endpoint (enabled via `--monitoring-addr`). Metrics reuse the Promtail bearer token and `host=<instance>` label (so metrics and logs share one Grafana selector), so the `PROMTAIL_*` variables must be set as well. The central collector (`scripts/logging`) gates the metrics endpoint with the same token as the Loki push, behind the same Cloudflare tunnel.

If the `asb`/`asb-controller`/`rendezvous-node` images are built from a **private** GitHub repository, set `GH_TOKEN` to a token with read access before running the orchestrator. The token is inlined into the build-context URL in the generated `docker-compose.yml` so `docker compose build` can clone the repository.

```bash
./orchestrator
```

To build the images, run this command. Also run this after upgrading the `orchestrator` and re-generating `docker-compose.yml`:

```bash
docker compose build --no-cache # --no-cache fixes a git caching issue (error: tag clobbered)
```

### Set the JSON-RPC password

The `asb` authenticates its JSON-RPC endpoint, and refuses to start it without an auth keyfile. Before starting the environment, generate one:

```bash
./orchestrator gen-rpc-auth
```

This prompts for a strong password and writes a hashed verifier to `./rpc-auth` (mounted read-only into the `asb` container); the password itself is never stored. Keep the password — you enter it when attaching to `asb-controller`.

To start the environment, run a command [such as](https://docs.docker.com/reference/cli/docker/compose/up/):

```bash
docker compose up -d
```

To view logs, run commands [such as](https://docs.docker.com/reference/cli/docker/compose/logs/):

```bash
docker compose logs -f --tail 100
docker compose logs -f --tail 100 asb
docker compose logs -f --tail 100 bitcoind
docker compose logs -f --tail 100 electrs
```

To view high-verbosity logs of the asb, peek inside the `asb-tracing-logger` container by running commands [such as](https://docs.docker.com/reference/cli/docker/compose/logs/):

```bash
docker compose logs -f --tail 100 asb-tracing-logger
```

Once the `asb` is running properly you can get a shell. It prompts for the RPC password you set with `gen-rpc-auth` before granting access.

```bash
$ docker compose attach asb-controller

ASB RPC password: ********

ASB Control Shell - Type 'help' for commands, 'quit' to exit

asb> help
Available commands:

Usage: <COMMAND>

Commands:
  check-connection    Check connection to ASB server
  bitcoin-balance     Get Bitcoin balance
  monero-balance      Get Monero balance
  monero-address      Get Monero wallet address
  multiaddresses      Get external multiaddresses
  active-connections  Get active connection count
  get-swaps           Get list of swaps
  help                Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help


Additional shell commands:
  help                 Show this help message
  quit, exit, :q       Exit the shell
asb>
```

### Cloudflare Tunnel

To make the `asb` reachable over WebSockets through a [Cloudflare Tunnel](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/), set these four variables before running the orchestrator. Set all of them or none:

- `CLOUDFLARE_TUNNEL_TOKEN`: the tunnel's run token from the Cloudflare Zero Trust dashboard.
- `CLOUDFLARE_TUNNEL_EXTERNAL_HOST`: the public hostname of the tunnel, such as `asb.example.com`.
- `CLOUDFLARE_TUNNEL_EXTERNAL_PORT`: the port peers dial on that hostname, usually `443`.
- `CLOUDFLARE_TUNNEL_INTERNAL_PORT`: the port the `asb` listens on for WebSockets inside the Docker network. It must differ from the other ports of the `asb`.

This adds a `cloudflared` service to the generated `docker-compose.yml`, and the `asb` advertises `/dns4/<host>/tcp/<port>/wss` to peers. The orchestrator then prints the public hostname to add to the tunnel in the dashboard.

### Swap site

The swap site is a page at `https://<CLOUDFLARE_TUNNEL_EXTERNAL_HOST>/` that lets visitors swap with your `asb` through the Eigenwallet browser extension. To enable it, set `SWAP_SITE_PEER_ID` to the peer ID of your `asb`, in addition to the `CLOUDFLARE_TUNNEL_*` variables. It needs `CLOUDFLARE_TUNNEL_EXTERNAL_PORT=443` and a lowercase hostname of at most 64 characters.

The `asb` creates its peer ID on first start, so the setup takes two passes:

1. Run the orchestrator without `SWAP_SITE_PEER_ID` and start the environment with `docker compose up -d`.
2. Read the peer ID with the `peer-id` command of `asb-controller`:

   ```bash
   docker compose attach asb-controller
   asb> peer-id
   ```

3. Set `SWAP_SITE_PEER_ID` to that peer ID, run the orchestrator again, and run `docker compose up -d` again.

This adds a `wss-filter` service (HAProxy) to the generated `docker-compose.yml`. It serves the page and forwards WebSocket connections to the `asb`. With the swap site enabled, the tunnel's public hostname must point at `wss-filter` instead of the `asb`; the orchestrator prints the exact URL.

### HTTP quote

With the swap site enabled, `GET https://<CLOUDFLARE_TUNNEL_EXTERNAL_HOST>/quote` returns the ASB's peer ID (`peer_id`) and its current peer-to-peer quote (`quote`) as JSON.
The quote includes the price and trade limits in satoshis, the refund policy and, when available, the reserve proof with the maker's Monero address.
Anyone can read the quote, including websites on other origins.
HAProxy forwards this route to `asb:9946` inside the Compose network.
Keep this port free in the ASB container.

To enable the same endpoint on a standalone ASB, run
`asb start --quote-http-bind-host 127.0.0.1 --quote-http-bind-port 9946`.
The listener is off by default and separate from the controller RPC server.
It accepts only `GET /quote` without a query string.
The ASB uses the same quote cache as its peers and controller.
Shared HTTP caches can reuse a successful response for five seconds.
The listener returns an uncached HTTP 503 if the quote is unavailable.

## Architecture

The `orchestrator` generates a `docker-compose.yml` file that includes the following containers:

- `asb`: Accepts connections from the outside world. Provides sell offers to the outside world. Manages your Bitcoin and Monero wallet. Controls the swap process.
- `asb-controller`: Shell to send control commands to the `asb` container.
- `bitcoind`: Bitcoin node.
- `electrs`: Electrum server.
- `monerod`: Monero node.

<img width="1364" height="709" alt="image" src="https://github.com/user-attachments/assets/cdc47e64-7ffb-4da9-811a-d020b1b20bd2" />

## Why Docker?

Your ASB will potentially be managing fairly large amounts of funds. This means you have to keep it secure and running reliably. Docker handles some of this for you.

Most importantly Docker provides:

- **System Isolation**: Containers are isolated from each other on the operating system level. If one of the nodes were to be affected by a vulnerability, your funds are still safe.
- **Network Isolation**: Docker only exposes the peer-to-peer port of your ASB to the outside world. Bitcoin, Monero and Electrum containers are only allowed outbound connections. The RPC control port of your ASB is only accessible within Docker inside of an internal network, accessible only to the `asb-controller` container.
- **Reproducibility**: A virtual environment is created for each container. This means that quirks on your system (e.g outdated `glibc`) will not become an issue.
- **Building from source**: Building from source is as simple as passing a flag to Docker. You do not have to install any dependencies on your system.

## Demo

[![demo](https://github.com/user-attachments/assets/21d82a48-8f2e-41dc-9020-9439a98bd543)](https://asciinema.org/a/tKE8IPyP5dI9KjmPGhBcBPtWg)
