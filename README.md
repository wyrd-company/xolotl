<p align="center"><img src="brand/xolotl-emblem.png" alt="xolotl" height="240"></p>

# Xolotl Proxy Gateway

## Why

- Avoid having the actual secrets in agent devcontainers, where they may accidentally leak secrets
- Integrate with my OpenBao server, so secrets aren't sitting on disk or in ENV vars.
- Centralized so I can set it up in one place
- Metrics, Logs, and Traces so I can monitor/alert using OpenObserve
- Use multiple subscription accounts and track usage/limits
- Works with T3Code usage reporting via hubs
- Fast and lightweight
- One MCP gateway for agents, with per-key access to MCP servers and their credentials kept out of the devcontainer

## Implementation Notes

- Written in Rust
    - `xolotl` cli
    - Container image on GHCR
    - ci + cd, deploy on version tag `0.0.0` (no v)
- OpenBao/Vault integration
    - Upstream provider key storage
    - Downstream client key management (issue, rotate, revoke)
    - Access vault using AppRole
- OpenTelemetry
- LLM Subscription Proxy server <!-- Supporting the services I subscribe to now -->
    - Reference implementations: CLIProxyAPI & opencodex
    - Supports:
        - Codex oauth
        - Claude oath
        - OpenCode Go (API)
    - Simple CLI authentication device flows
    - Subscription usage/remaining
    - Multi-account load balancing/routing
    - Supports clients:
        - codex cli
        - claude code cli
- AI Gateway Server <!-- These are the services I use now -->
    - Reference implementations: bifrost, litellm
    - Provider support:
        - Anthropic API and OpenAI API - API keys, service accounts, workload identity federation
        - Vercel AI Gateway - all methods
        - Mistral AI
            - OCR
            - Batch
        - llama.cpp (OpenAI-compatible)
        - OpenCode Go
- MCP gateway
    - Upstream: Streamable HTTP MCP servers, several instances of one server with different credentials: header secrets or OAuth logins, kept in OpenBao
    - Downstream: one code-mode MCP server at `/mcp` (`search` + `execute`, QuickJS sandbox), MCP 2026-07-28 and older clients
    - Policies select MCP servers and tools
- T3Code Hubs compatibility (CLIProxyAPI)
    - `GET /v0/management/auth-files` to list accounts. It uses enabled Codex and Claude accounts.
    - `POST /v0/management/api-call` to fetch each account’s provider usage. The provider URLs are Codex’s usage endpoint and Anthropic’s OAuth usage endpoint. For Codex, it also fetches reset credits and can redeem one.
    - `POST /v0/management/reset-quota` after a reset credit is redeemed, to clear that account’s hub cooldown

- Learn from others implementations:
  - Already established providers for capabilities, we are just putting it together
    - Use best of class implementation as reference - copy what works, but not bugs. Make sensisble improvements when the opportunity presents itself.

## Documentation

User and developer documentation is published on [wyrd.foo](https://wyrd.foo/docs/xolotl/). Its source lives in [`docs/user/`](docs/user/):

- **Users:** [Quickstart](docs/user/quickstart.md), [Installation](docs/user/install.md), [Web UI](docs/user/web-ui.md), [Accounts](docs/user/accounts.md), [Policies and client keys](docs/user/policies-and-keys.md), [Connect coding clients](docs/user/clients.md), [MCP gateway](docs/user/mcp-gateway.md), [Forward proxy](docs/user/forward-proxy.md), [Telemetry](docs/user/telemetry.md), [ClickHouse export](docs/user/clickhouse-export.md), [NATS export](docs/user/nats-export.md), [Overview](docs/user/overview.md), [Routing, sessions, and failover](docs/user/routing-and-sessions.md), [Known limitations](docs/user/limitations.md), [CLI reference](docs/user/cli.md), and [Configuration reference](docs/user/configuration.md).
- **Developers:** [Developer quickstart](docs/user/developer-quickstart.md), [Integrate SDKs and MCP code mode](docs/user/integrate-sdks.md), [Automate client key provisioning](docs/user/automate-keys.md), [Wire formats and code mode](docs/user/wire-formats-and-translation.md), and [HTTP API reference](docs/user/api-reference.md).

Design notes (architecture, routing, accounts, keys, MCP, web UI, releases) are in [`docs/design/`](docs/design/README.md) and canonical machine-readable specifications are in [`docs/specifications/`](docs/specifications/configuration.yml).

## Quick start

```sh
# OpenBao: an AppRole for xolotl and the bootstrap admin token (see docs/user/install.md)
bao kv put secret/xolotl/admin token="$(openssl rand -base64 32)"

# Run
cp config.example.toml config.toml   # edit [vault] at least
docker run -d --name xolotl -p 8317:8317 \
  -v $PWD/config.toml:/etc/xolotl/config.toml:ro -v xolotl-data:/data \
  -e XOLOTL_VAULT_ROLE_ID=... -e XOLOTL_VAULT_SECRET_ID=... \
  ghcr.io/wyrd-company/xolotl:latest

# Administer in the web UI at http://xolotl:8317/ once [ui.oidc] is set
# (see docs/user/web-ui.md), or with the xolotl binary from a release archive:
export XOLOTL_ADMIN_TOKEN=$(bao kv get -field=token secret/xolotl/admin)
xolotl auth login codex
xolotl policies put examples/policies/devcontainer.toml
xolotl keys issue --policy devcontainer --name laptop --ttl 90d

# Use
export ANTHROPIC_BASE_URL=http://xolotl:8317/claude
export ANTHROPIC_AUTH_TOKEN=$(bao kv get -field=api_key secret/xolotl/keys/devcontainer/laptop)
claude
```

## Contributing

### Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings

# Web UI (Vite + React + Tailwind + shadcn/ui), in ui/
pnpm install
pnpm dev     # proxies /admin to a xolotl on 127.0.0.1:8317 (XOLOTL_URL)
pnpm build   # ui/dist: embedded into release builds, read from disk by debug builds
```

### Documentation

`docs/user/` is the wyrd.foo v2 docs tree. User and developer pages live in `docs/user/**/*.md` with `product: xolotl` in front matter; `docs/user/docs.yml` declares the catalog entry, `Users`/`Developers` navigation, and every published asset. Generated reference pages (`cli.md`, `configuration.md`, `api-reference.md`), published definition copies (`docs/user/definitions/`), and downloadable examples (`docs/user/examples/`) are produced deterministically by `scripts/docs-gen.sh` and verified by `scripts/docs-gen.sh --check` and `cargo test --locked --test docs_gen`. `cargo test --locked --test docs_links` checks every link, fragment, nav rule, and listed-implies-used asset invariant across published pages, changelogs, intents, and this README.

Record the web UI demo again after a change it shows (needs Docker, `agent-browser`, and `ffmpeg`):

```sh
docs/web-ui-demo.sh docs/web-ui-demo-record.sh docs/user/assets/demo.gif
```

### Releases

Versions are managed with [Intentional](https://github.com/wyrd-company/intentional) (`cargo install intentional-cli --version 0.4.1 --locked`). Tags are plain versions (`0.1.0`, no `v`) for `xolotl` and `xolotl-docs@0.1.0` for `xolotl-docs`; `0.0.0` is the baseline.

Each user-visible change ships with an intent:

```sh
intentional add --release-unit xolotl:minor --message "Describe the change."
```

Do not run `intentional apply` or push release tags by hand. When a commit with pending intents merges to `main` and CI (`ci.yml`) succeeds, `Version` (`.github/workflows/version.yml`) runs automatically: it applies the pending intents, runs `cargo update --workspace` to keep `Cargo.lock` in step, commits the version projections and changelogs to `main`, tags the commit with `intentional tag --plan`, marks the release in flight, and dispatches `Release` (`.github/workflows/release.yml`) at the release's tag.

When `xolotl` is in the release plan, `Release` builds and smoke-tests the release archives (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`, plus a combined `SHA256SUMS`), the Homebrew formula, and the multi-arch container image (`ghcr.io/wyrd-company/xolotl`, `amd64` + `arm64`), publishes the GitHub Release, Homebrew formula, and GHCR tags, and runs the `publish-docs.yml` hooks for `xolotl` and `xolotl-docs`. A docs-only release (`xolotl-docs` alone) runs only the `publish-docs.yml` docs hook before publishing notes, without binary, Homebrew, or image publication. Either way, `Release` clears the in-flight mark so any queued intents cut next.

To retry a failed release, re-run the failed jobs on its `Release` workflow run. To abandon an in-flight release, run `Abandon release` (`.github/workflows/abandon.yml`) on `main` with its version tag. See [docs/design/releases.md](docs/design/releases.md) for details.
