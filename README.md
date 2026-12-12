# NyaNyaBot

A plugin-based chat bot **host** written in Rust: the bot logic lives in separate
plugin processes, the host owns the chat-protocol connections, the configuration,
the scheduler and the admin web console.

The host speaks **OneBot 11** as its pivot protocol and can additionally be driven
through **Milky**, **Satori** or **NyaNyaBotConnect**; it serves a **Next.js** admin
WebUI from the same binary, and keeps the historical `data/config.json` layout and
REST response shapes.

> Plugins built for the previous Go / HashiCorp go-plugin host are **not** loaded.
> Only the `nyanyabot.plugin.v1` gRPC contract described below is supported.

## Contents

1. [Features](#1-features)
2. [Architecture](#2-architecture)
3. [Repository layout and crates](#3-repository-layout-and-crates)
4. [Quick start](#4-quick-start)
5. [Configuration reference](#5-configuration-reference)
6. [Plugin development](#6-plugin-development)
7. [WebUI](#7-webui)
8. [Testing](#8-testing)
9. [Deployment with Docker](#9-deployment-with-docker)
10. [Known limitations](#10-known-limitations)
11. [Related repositories, license and contributing](#11-related-repositories-license-and-contributing)

## 1. Features

Runtime and integrations (dependencies are declared in
[`Cargo.toml`](Cargo.toml) and [`crates/nyanyabot/Cargo.toml`](crates/nyanyabot/Cargo.toml)):

- Async runtime `tokio`; HTTP/WebSocket server `axum` 0.8 (`ws` feature); gRPC via `tonic` 0.12.
- OneBot 11 over four transports: reverse WebSocket (host listens), forward WebSocket
  (host dials out), HTTP API (host posts actions), HTTP webhook (host receives events).
- Optional protocol adapters, each independently switchable: Milky, Satori, NyaNyaBotConnect.
  Events arriving on any adapter are normalized to the OneBot 11 shape before plugin code runs.
- Plugin manager: binary discovery, descriptor validation, dependency ordering,
  multi-instance plugins, config hot push, idle sleep, crash watch with automatic restart,
  graceful shutdown.
- One shared local `HostService` for all plugins, with a per-connection token.
- Optional PostgreSQL persistence: chat log (`group_message_logs`) and plugin trigger log
  (`plugin_trigger_logs`), via `sqlx` 0.8.
- Cron scheduler for the `crons` listeners declared in plugin descriptors (`cron` 0.15).
- Message de-duplication with an in-memory TTL cache.
- Per-command message reactions (NapCat `set_msg_emoji_like`).
- Admin WebUI (Next.js 14, static export) embedded into the binary with `rust-embed`.
- Built-in sample plugins: status, echo, cron/time, config-dump, plus two end-to-end probe plugins.

## 2. Architecture

```text
                 chat platform / implementation endpoint
                    ^   (OneBot 11, Milky, Satori, Connect)
                    |
                    v
 +------------------+--------------------------------------------+
 | nyanyabot host (one process, one binary)                      |
 |                                                               |
 |  onebot/*    protocol/*      dispatch      cron   reaction    |
 |  transports  adapters        (prefix +     (cron)  (emoji)    |
 |  4x          4x              gating +                        |
 |              \                fan-out                         |
 |               \                  |                            |
 |  config (Store, data/config.json)  \                          |
 |  stats     dedup     chatlog / triggerlog (PostgreSQL)        |
 |                                                               |
 |  web (axum)  --- embedded WebUI assets (rust-embed)           |
 |  pluginhost  --- gRPC client to plugins + HostService server   |
 +------------------+--------------------------------------------+
                    |  localhost gRPC, nyanyabot.plugin.v1
        +-----------+-----------+----------------+
        |                       |                |
   plugin process A       plugin process B   plugin process C
   (nyanyabot-plugin-*)   (own binary,        (talks back to the
                           own descriptor)     host through HostService)
```

Four pieces cooperate:

1. **The host** (`crates/nyanyabot`) owns every inbound connection. Protocol adapters
   convert foreign events into the OneBot 11 shape, then a single `Dispatcher` applies
   configuration (enable flags, access lists, prefix, overrides) and fans the message
   out to matching plugin listeners.
2. **Plugin processes** are ordinary executables named `nyanyabot-plugin-*`. Each one
   starts a gRPC server on `127.0.0.1` with an ephemeral port and implements
   `PluginService`. The host supervises the child process, reads its readiness line,
   and drives its lifecycle.
3. **The protocol** (`nyanyabot.plugin.v1`, plus the `HostService` the host exposes)
   is **not defined in this repository**. It lives in
   [`nyanyabot-proto`](https://github.com/xiaocaoooo/nyanyabot-proto), which is consumed
   as a path dependency so that host and plugins compile against one single contract.
4. **`NyaNyaBotConnect`** ([repository](https://github.com/xiaocaoooo/NyaNyaBotConnect))
   provides the message layer and Noise-based encryption for the Connect protocol, shared
   verbatim by the host and the Connect client bridge. It is also a path dependency.
   See [Prerequisites](#41-prerequisites) for the required directory layout.

The **WebUI** is a static site built from `webui/` and embedded into the host binary at
compile time; the same axum application serves both the site and the `/api/*` endpoints.

## 3. Repository layout and crates

Cargo workspace members (from the root `Cargo.toml`; `default-members` is the host, so a
bare `cargo build` builds only the host):

| Crate | Artifact | Responsibility |
|-------|----------|----------------|
| `crates/nyanyabot` | `nyanyabot` (lib + bin) | The host: config store, protocol registry and adapters, OneBot transports, dispatcher, plugin host, WebUI server, cron, logs, stats |
| `crates/nyanyabot-plugin-builtin-status` | `nyanyabot-plugin-builtin-status` | Sample plugin, id `builtin.status`; reports host/plugin status |
| `crates/nyanyabot-plugin-echo` | `nyanyabot-plugin-echo` | Sample plugin, id `external.echo`; `cmd.echo` / `cmd.echo.cfg`; declares a dependency on `external.configdump` |
| `crates/nyanyabot-plugin-cron` | `nyanyabot-plugin-cron` | Sample plugin, id `external.cron_time`; demonstrates a scheduled (`crons`) listener |
| `crates/nyanyabot-plugin-configdump` | `nyanyabot-plugin-configdump` | Sample plugin, id `external.configdump`; demonstrates `exports` + `Invoke` (dependency target for `external.echo`) |
| `crates/nyanyabot-plugin-e2eprobe` | `nyanyabot-plugin-e2eprobe` | Test-only probe, id `external.e2eprobe`; re-plays arbitrary OneBot actions for black-box assertions |
| `crates/nyanyabot-plugin-e2efull` | `nyanyabot-plugin-e2efull` | Test-only probe, id `external.e2efull`; broad assertion surface for the plugin ecosystem itself |
| `crates/xtask` | `xtask` | `cargo xtask frontend` / `cargo xtask stage` build helpers |

Other directories:

| Path | Contents |
|------|----------|
| `webui/` | Next.js 14 (App Router) admin console, statically exported to `webui/out` |
| `crates/nyanyabot/tests/` | Integration and end-to-end tests (see [Testing](#8-testing)) |
| `scripts/` | `ci-test.sh` (full test driver) and repository hygiene checks |
| `designs/` | Original design notes: `tech_stack.md`, `plugin_interface.md`. The notes predate parts of the current code; where they disagree with the sources, the sources win |
| `.github/workflows/ci.yml` | The CI job: check out the three repositories, rewire path dependencies, run `scripts/ci-test.sh` |
| `Dockerfile`, `docker-compose.yml`, `DOCKER.md` | Image build; see [Deployment](#9-deployment-with-docker) |
| `config.example.json` | Minimal example configuration; see [Quick start](#43-a-working-configuration) for the two things you must change in it |

Inside the host crate, `crates/nyanyabot/src/lib.rs` declares these modules:

| Module | Responsibility |
|--------|----------------|
| `app` | Builds and wires every component; owns startup order (`App::new`) |
| `config` | `AppConfig` schema, defaults/normalisation, `Store` (atomic read/write of `data/config.json`) |
| `configtmpl` | `${global:NAME}` / `${env:NAME}` substitution inside per-plugin configuration |
| `onebot` | OneBot 11 wire shapes (`ob11`) and the four transports (`reversews`, `forwardws`, `httpapi`, `httpwebhook`, `transport`) |
| `protocol` | Protocol registry, `EventSink`, and the `milky`, `satori`, `connect` adapters (Connect includes the frame/link/server layers) |
| `dispatch` | Command/event fan-out: de-duplication, prefix stripping, overrides, access checks, listener invocation, tracing |
| `plugin` | Plugin manager: registry of loaded plugins and their descriptors |
| `pluginhost` | Process supervision (`process`), `HostService` implementation (`host_service`), idle-sleep wrapper (`lazy`) |
| `web` | axum router, session authentication, static asset serving, `/api/plugins/*` handlers |
| `cron` | Scheduler for descriptor-declared `crons` |
| `chatlog` / `triggerlog` | Optional PostgreSQL persistence |
| `dedup` | In-memory message de-duplication cache |
| `reaction` | Per-command message emoji reactions |
| `stats` | Runtime counters and snapshot shape |
| `util` | Filesystem helpers, `OverrideRule` |

## 4. Quick start

### 4.1 Prerequisites

- **Rust** toolchain that supports **edition 2024**. The workspace does not declare a
  `rust-version`; the `Dockerfile` pins `rust:1.97-bookworm` and CI installs the current
  `stable`.
- **The two sibling repositories.** The workspace uses path dependencies that leave the
  repository, so the three checkouts must sit next to each other:

  ```text
  <parent>/
    NyaNyaBot/            # this repository
    nyanyabot-proto/      # ../nyanyabot-proto            (root Cargo.toml)
    NyaNyaBotConnect/     # ../../../NyaNyaBotConnect     (crates/nyanyabot/Cargo.toml)
  ```

  The relative path in `crates/nyanyabot/Cargo.toml` is resolved against
  `crates/nyanyabot/`, so `../../../NyaNyaBotConnect` means **a sibling of this
  repository**, not a subdirectory of it. A build fails during dependency resolution if
  either sibling checkout is missing.

  This is also why CI rewires the paths: the workflow checks out all three repositories
  *inside* the CI workspace and then rewrites the two path dependencies to the shorter
  relative paths (`.github/workflows/ci.yml`, "重接线 path 依赖" step) because the CI
  directory depth differs from the local layout.

- **Node.js 22 and pnpm** only if you want to rebuild the WebUI (`pnpm` is what the
  lockfile, the `Dockerfile` and `cargo xtask frontend` use). Without them you still get
  a compiling binary, but with a placeholder front end - see [WebUI](#7-webui).
- **PostgreSQL** only if you enable `chat_log` or `trigger_log`.
- Plugins are local child processes, so the host runs only on platforms where it can
  spawn them: Linux, Windows, macOS.

### 4.2 Build and stage

```bash
# from the NyaNyaBot repository root
cargo xtask stage
```

`cargo xtask` is a cargo alias defined in `.cargo/config.toml` (`xtask = "run -p xtask --"`).
`stage` does the following (see `crates/xtask/src/main.rs`):

1. `cargo build --release` for the host and four plugin packages (`nyanyabot`,
   `nyanyabot-plugin-builtin-status`, `-echo`, `-cron`, `-configdump`).
   The two `e2e*` probe plugins are **not** staged; they exist for the test suite.
2. Copies the host binary to the repository root as `nyanyabot` (or `nyanyabot.exe`).
3. Copies the plugin binaries into `./plugins/`, marking them `0755` on Unix.

`cargo xtask frontend` (alias `prepare-frontend`) runs `pnpm build` in `webui/` and
verifies `webui/out/index.html`. Run it **before** `stage` if you want the real WebUI
embedded; otherwise a warning is printed and a placeholder is embedded instead.

### 4.3 A working configuration

The host reads `./data/config.json` and the plugins from `./plugins/`, both resolved
**relative to the current working directory** - start it from the repository root.

If `data/config.json` does not exist, the host creates it from built-in defaults. If you
prefer to start from `config.example.json`:

```bash
mkdir -p data plugins
cp config.example.json data/config.json
```

Before the first run there are **two things to change in that example file**, both of
which stop commands from working rather than stopping the host from starting:

1. **Every plugin is disabled by default.** A plugin only runs when
   `plugin_controls.<plugin_id>.enabled` is explicitly `true`; a missing entry or a
   missing `enabled` key means *disabled* (`is_plugin_enabled`, `crates/nyanyabot/src/config/mod.rs`).
   `config.example.json` contains no `plugin_controls` section at all, so out of the box
   nothing answers your messages. Enable what you staged:

   ```json
   {
     "plugin_controls": {
       "builtin.status":  { "enabled": true },
       "external.echo":   { "enabled": true },
       "external.cron_time":    { "enabled": true },
       "external.configdump":   { "enabled": true }
     }
   }
   ```

   The same switches are available in the WebUI under the Plugins page.

2. **`config.example.json` sets `message_prefix` to `"^>(?P<content>.+)$"`, so commands
   are triggered by a leading `>`.** The built-in default is `"^/(?P<content>.+)$"`
   (a leading `/`), and the sample plugins are written for that convention - the echo
   plugin's pattern is `^/?echo\s+(.+)$`. Pick one convention and keep
   `message_prefix` and your plugin patterns consistent.

### 4.4 Run

```bash
./nyanyabot
```

Default ports (both overridable in `data/config.json`):

| Port | Service | Source of the default |
|------|---------|-----------------------|
| `3000` | WebUI and REST API on one axum listener | `webui.listen_addr` |
| `3001` | OneBot 11 reverse WebSocket | `onebot.reverse_ws.listen_addr` |
| `9443` | Connect protocol listener, **only when the `protocols.connect` section is present** | `ConnectSettings::default()` |

Logging uses `tracing`; the `RUST_LOG` environment filter is honoured and defaults to
`info` (`crates/nyanyabot/src/main.rs`).

**Finding the WebUI password.** `ensure_defaults` fills an empty `webui.password` with a
randomly generated 24-character value and rewrites `data/config.json`. On startup the host
logs both the plain URL and an auto-login URL that already contains the password
(`main.rs`, the `webui listening` line), so you can open the console without reading the
file. Set `webui.password` yourself if you want a stable secret.

### 4.5 Daily development loop

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
./scripts/ci-test.sh          # the full gate, see Testing
```

## 5. Configuration reference

The file is `./data/config.json`, parsed into `AppConfig`
(`crates/nyanyabot/src/config/mod.rs`). Every section is `#[serde(default)]`, so a
minimal file is valid, and unknown keys are ignored - leftovers from removed plugins do
not break startup.

`Store::ensure_defaults` runs on every load and after every WebUI/API write. It fills in
missing values **and rewrites the file** when it changes anything, so a config that was
hand-written with empty values comes back with the normalised ones. Its normalisations:

| Field | Normalisation |
|-------|---------------|
| `onebot.reverse_ws.listen_addr` | blank -> `0.0.0.0:3001` |
| `webui.listen_addr` | blank -> `0.0.0.0:3000` |
| `webui.password` | blank -> random 24 chars from `[A-Za-z0-9]` |
| `webui.refresh_interval` | `<= 0` -> `1` |
| `webui.auto_refresh` | absent -> `true` |
| `message_prefix` | blank -> `^/(?P<content>.+)$` |
| `dedup.ttl_seconds` | `0` -> `3600` |
| `dedup.backend` | blank -> `memory`; must be `memory` or `redis` after trimming/lowercasing, otherwise loading **fails** |
| `global_sleep_timeout` | `<= 0` -> `60` |
| `bot_access.default_policy` | anything but `allow`/`deny` -> `allow` |
| `bot_access.reject_behavior` | anything but `disconnect`/`ignore` -> `disconnect` |
| `trigger_log.queue_size` / `batch_size` | `<= 0` -> `1000` / `100` |
| `trigger_log.batch_interval` | blank -> `5s` |
| `message_dedup` | absent -> `true` |

### 5.1 Top-level keys

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `onebot` | object | see 5.2 | OneBot 11 transports |
| `webui` | object | see 5.3 | Admin console listener and authentication |
| `message_prefix` | string | `^/(?P<content>.+)$` | Regex that decides whether a message is a command; see 5.7 |
| `globals` | map string->string | `{}` | Named values substituted into plugin configuration (`${global:NAME}`) and merged into plugin environment |
| `plugins` | map plugin_id->any JSON | `{}` | Per-plugin configuration, delivered verbatim (after substitution) through `Configure` |
| `plugin_controls` | map plugin_id->object | `{}` | Per-plugin switches, see 5.8 |
| `global_access` | object | empty | The access list that is actually enforced, see 5.9 |
| `chat_log` | object | see 5.4 | Optional chat persistence |
| `trigger_log` | object | see 5.4 | Optional trigger log |
| `message_dedup` | bool | `true` | Whether the de-duplication check runs at all |
| `dedup` | object | see 5.5 | De-duplication cache settings |
| `global_sleep_timeout` | int (seconds) | `60` | Idle threshold before a plugin process is stopped, see 5.10 |
| `bot_access` | object | see 5.6 | Which bot accounts may connect |
| `plugin_env` | map string->string | `{}` | Environment variables injected into every plugin process |
| `protocols` | object | `{}` | Non-OneBot protocol adapters, see 5.11 |

### 5.2 `onebot`

OneBot 11 is the pivot protocol and is always registered. `OneBotConfig::validate`
requires at least one active transport; because `reverse_ws.listen_addr` has a default,
an empty section still counts as "reverse WebSocket enabled". The check exists to catch
the opposite case: an explicitly blanked `listen_addr` with no other transport.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `reverse_ws.listen_addr` | string | `0.0.0.0:3001` | Host listens; the implementation endpoint connects to it |
| `reverse_ws.access_token` | string | `""` (no check) | Accepted as `Authorization: Bearer <t>` or `?access_token=<t>` |
| `forward_ws` | object or absent | absent | Host dials out to the endpoint |
| `forward_ws.url` | string | - | e.g. `ws://127.0.0.1:6700` |
| `forward_ws.access_token` | string | `""` | Sent as `Authorization: Bearer` |
| `forward_ws.reconnect_backoff_start_secs` | int | `1` | First reconnect delay |
| `forward_ws.reconnect_backoff_max_secs` | int | `60` | Backoff ceiling |
| `http_api` | object or absent | absent | Host POSTs actions to the endpoint |
| `http_api.base_url` | string | - | e.g. `http://127.0.0.1:5700` |
| `http_api.access_token` | string | `""` | Omitted when empty |
| `http_api.timeout_secs` | int | `30` | Per-request timeout |
| `http_webhook` | object or absent | absent | Endpoint POSTs events to the host; **inbound only**, no outgoing calls |
| `http_webhook.listen_addr` | string | - | e.g. `0.0.0.0:5701` |
| `http_webhook.secret` | string | `""` (no check) | Verification token |
| `http_webhook.path` | string | `/` | Event receive path |

### 5.3 `webui`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `listen_addr` | string | `0.0.0.0:3000` | Serves the static site and `/api/*` on one port |
| `password` | string | generated if empty | Single admin password |
| `auto_refresh` | bool or null | `true` | Dashboard auto-refresh preference consumed by the UI |
| `refresh_interval` | int (seconds) | `1` | Refresh interval; forced to at least `1` |

Sessions use the `nyanyabot_session` cookie with a 30-day max age
(`crates/nyanyabot/src/web/mod.rs`).

### 5.4 `chat_log` and `trigger_log`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `chat_log.database_uri` | string | `""` (disabled) | PostgreSQL DSN; when set, messages are written to `group_message_logs` |
| `chat_log.queue.size` | int | `1000` | In-memory write queue length |
| `trigger_log.enabled` | bool | `false` | Master switch for the trigger log |
| `trigger_log.database_uri` | string | `""` | PostgreSQL DSN; writes to `plugin_trigger_logs` |
| `trigger_log.queue_size` | int | `1000` | Queue length |
| `trigger_log.batch_size` | int | `100` | Rows per batch insert |
| `trigger_log.batch_interval` | string | `5s` | Flush interval |

Both tables are created with `CREATE TABLE IF NOT EXISTS` on startup.

### 5.5 `dedup` and `message_dedup`

Two switches cooperate, mirroring the historical behaviour:

- `message_dedup` (default `true`) gates the check in the dispatcher.
- `dedup.enabled` (default `true`) decides whether a de-duplicator is constructed at all.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `dedup.enabled` | bool | `true` | Build a de-duplicator |
| `dedup.backend` | string | `memory` | `memory` or `redis` (validated; `redis` is accepted by the config layer) |
| `dedup.ttl_seconds` | int | `3600` | Forgetting time for a seen message |

The runtime check applies to group messages only, keyed by `(group_id, real_seq)`.

### 5.6 `bot_access`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `whitelist_bots` | array of int | `[]` | Always allowed bot ids |
| `blacklist_bots` | array of int | `[]` | Always rejected bot ids |
| `default_policy` | string | `allow` | `allow` or `deny` for everyone else |
| `reject_behavior` | string | `disconnect` | `disconnect` or `ignore` |

### 5.7 `message_prefix`

The prefix decides whether a message is a command, and what the plugin command pattern is
matched against. `strip_message_prefix` (`crates/nyanyabot/src/dispatch/mod.rs`) works as
follows:

- An empty pattern passes the whole text through.
- The regex must match **starting at index 0**; a match further into the string is treated
  as "not a command" and the message is skipped.
- If the pattern defines a named group `content` and it is non-empty, that group becomes
  the command input; otherwise the remainder of the string after the whole match is used.
- `plugins.<id>`/`plugin_controls.<id>.command_prefix` can override this per plugin.

So `"^/(?P<content>.+)$"` turns `/echo hi` into `echo hi`.

### 5.8 `plugin_controls.<plugin_id>`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `enabled` | bool or null | null = **disabled** | Master switch for the whole plugin |
| `disabled_commands` | array of listener id | `[]` | Suppress individual command listeners |
| `disabled_events` | array of listener id | `[]` | Suppress individual event listeners |
| `disabled_crons` | array of listener id | `[]` | Suppress individual cron listeners |
| `access` | object | empty | Stored and shown in the WebUI; not enforced at runtime (see 5.9) |
| `command_access` | map listener id->object | `{}` | Same: stored, not enforced |
| `event_access` | map listener id->object | `{}` | Same: stored, not enforced |
| `command_overrides` | map listener id or `"global"` -> array | `{}` | Input rewrites applied before the command regex; `"global"` rules apply to every listener and run first |
| `command_prefix` | string | `""` | Per-plugin replacement for `message_prefix` when non-empty |
| `enable_sleep` | bool or null | null = `true` | Whether this plugin may idle-sleep |
| `sleep_timeout` | int or null | null | Per-plugin idle threshold in seconds; `null` or `0` falls back to `global_sleep_timeout` |
| `env` | map string->string | `{}` | Extra environment for this plugin's process |
| `command_reactions` | map listener id->object | `{}` | Per-command emoji reactions |

`command_reactions.<listener_id>`:

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `enabled` | bool | `false` | Master switch for this command's reactions |
| `start_enabled` / `end_enabled` | bool | `true` | Sub-switches, effective when `enabled` is true |
| `start_emoji_id` / `end_emoji_id` | string | `""` | Emoji id passed to the protocol |

### 5.9 Access control

`global_access` holds `whitelist_users`, `blacklist_users`, `whitelist_groups`,
`blacklist_groups` (arrays of ids, all empty by default). Evaluation order in
`AccessControl::allowed`: user whitelist hit allows, user blacklist hit denies, group
whitelist hit allows (only when `group_id > 0`), group blacklist hit denies; if either
whitelist is non-empty and nothing matched, the request is denied; otherwise allowed.

Only `global_access` is enforced at dispatch time. The per-plugin and per-listener access
maps are persisted and returned by the API for the WebUI, but `AppConfig::is_allowed`
consults the global list only.

### 5.10 Plugin environment and idle sleep

`globals`, `plugin_env` and `plugin_controls.<id>.env` reach plugins in two distinct ways:

- **Configuration templating.** Before `Configure` is sent, the plugin's JSON from
  `plugins.<id>` has `${global:NAME}` and `${env:NAME}` placeholders substituted
  (`crates/nyanyabot/src/configtmpl/mod.rs`); a backslash-escaped `\${...}` stays literal.
- **Process environment.** The child process starts with a cleared environment
  (`env_clear`), then receives the host's own environment, overridden by `plugin_env`,
  overridden by `plugin_controls.<id>.env`.

Idle sleep is resolved by `sleep_timeout_for`: `enable_sleep: false` disables sleeping for
that plugin; otherwise a positive `sleep_timeout` wins, then `global_sleep_timeout`,
then `60`. A plugin is only put to sleep when it has no calls in flight; on the next
matching command or event the host restarts it before invoking it.

### 5.11 `protocols`

Each sub-section (`milky`, `satori`, `connect`) is off unless the section **is present**,
and can be switched off without deleting it by writing `"enabled": false`. A section with
a type error disables only that protocol; the others still start.

`protocols.milky` - all fields optional:

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `enabled` | bool | `false` | Explicit switch |
| `endpoint` | string | `""` | e.g. `http://127.0.0.1:8080`; `https://` is not supported |
| `access_token` | string | `""` | Leave empty when the endpoint has no auth |
| `self_id` | int | `0` | Bot account; `0` means unknown |

`protocols.satori` - all fields optional:

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `enabled` | bool | `false` | Explicit switch |
| `endpoint` | string | `http://127.0.0.1:5140` | `http://` or `ws://`, `/v1` suffix accepted |
| `access_token` | string | `""` | Bearer token |
| `platform` | string | `qq` | Sent as the `X-Platform` header |
| `self_id` | string | `""` | Satori ids are strings; a non-numeric value is hashed into the internal numeric id |

`protocols.connect` - all fields optional:

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `enabled` | bool | `false` | Explicit switch |
| `listen_addr` | string | `0.0.0.0:9443` | WebSocket listener |
| `path` | string | `/connect` | Endpoint path |
| `tls_cert` / `tls_key` | string | `""` | PEM file paths; empty means **no TLS** (trusted network or test only) |
| `identity_key_file` | string | `""` | Path to the local static private key (base64, mode `0600`). Deliberately a file, not a config value |
| `peers` | array | `[]` | Paired peers; an unknown `key_id` is always rejected |
| `peers[].key_id` | string | - | 8 bytes as 16 hex characters |
| `peers[].public_key` | string | - | Peer static public key, base64 |
| `peers[].psk` | string | - | Pre-shared key for this pair, base64, must decode to 32 bytes |
| `heartbeat_interval_secs` | int | `30` | Heartbeat period |
| `heartbeat_timeout_secs` | int | `90` | Link is considered down past this |
| `call_timeout_secs` | int | `30` | Per-call timeout |

## 6. Plugin development

A plugin is a standalone executable. The wire contract, the plugin-side runtime and the
host client all come from
[`nyanyabot-proto`](https://github.com/xiaocaoooo/nyanyabot-proto) - read its README and
`proto/nyanyabot/plugin/v1/plugin.proto` before writing a plugin; this section summarises
what the host actually does with them.

### 6.1 Two services

`PluginService`, implemented by every plugin process:
`Describe`, `Configure`, `Invoke`, `Handle`, `Status`, `AttachHost`, `Shutdown`.

`HostService`, implemented once by the host and shared by all plugins:
`CallOneBot`, `CallDependency`, `GetStats`, `ReportCommandProgress`.

Most message payloads are UTF-8 JSON in `bytes` fields so that plugins can pass structures
through without regenerating types.

### 6.2 What a plugin implements

The proto crate exposes a `Plugin` trait with `descriptor`, `configure`, `invoke`,
`handle`, `status` and `shutdown`, and an entry point `run_plugin(Arc<dyn Plugin>)` that
boots the whole handshake for you. `crates/nyanyabot-plugin-echo/src/main.rs` is the
shortest complete example.

`descriptor()` returns the plugin's self-description (JSON, field names as in the proto
crate's `Descriptor`):

| Field | Notes |
|-------|-------|
| `name`, `plugin_id`, `version`, `author`, `description` | Identity; `plugin_id` is the key used everywhere in configuration |
| `dependencies` | Plugin ids this plugin calls through `CallDependency`; ordering and multi-instance rules depend on it |
| `exports` | Methods other plugins may call: `name`, `description`, `params_schema`, `result_schema` |
| `config` | `version`, `description`, `schema` (JSON Schema), `default`; drives the WebUI config form |
| `commands` | Command listeners: `name`, `id`, `description`, `pattern` (regex), `match_raw`, `handler` |
| `events` | Event listeners: `name`, `id`, `description`, `event`, `handler` |
| `crons` | Scheduled listeners: `name`, `id`, `description`, `schedule`, `handler` |

`handle(listener_id, event_json, match, trace_id)` is invoked for command, event and cron
triggers; the event payload is the OneBot-shaped JSON, with the host additionally
injecting a `content` field holding the message text. For command listeners `match`
carries `full` and the captured `groups`.

### 6.3 Startup handshake

1. The host spawns the binary with stdin closed, stdout and stderr piped, `kill_on_drop`
   set, and the merged environment described in [5.10](#510-plugin-environment-and-idle-sleep).
2. The plugin binds `127.0.0.1:0`, mints a random token, and prints exactly one readiness
   JSON line on **stdout**; all logging must go to **stderr** (the host forwards it to its
   own output prefixed with `[plugin] `).
3. The readiness line is validated strictly:

   ```json
   {"protocol_version":"nyanyabot.plugin.v1","addr":"127.0.0.1:41234","token":"<64 hex chars>"}
   ```

   `protocol_version` must equal `nyanyabot.plugin.v1`, `addr` must be non-empty, and
   `token` must be 64 hex characters. The whole handshake must complete within
   `START_TIMEOUT`, 10 seconds.
4. The host connects to `addr` and calls `Describe`.
5. The host calls `AttachHost` with its own listen address, its own freshly generated
   token, and the plugin id.
6. The host calls `Configure` with the plugin's JSON from `plugins.<plugin_id>`, after
   placeholder substitution.
7. The plugin is registered and starts receiving `Handle` calls.

### 6.4 Authentication

Two independent tokens, both 32 random bytes hex-encoded:

- **Plugin token**, generated by the plugin and reported in the readiness line. The host
  presents it when calling `PluginService`.
- **Host token**, generated by the host and delivered in `AttachHost`. The plugin
  presents it on every `HostService` call through the gRPC metadata key
  `x-nyanyabot-token`. A missing or mismatching value yields `UNAUTHENTICATED`.

### 6.5 Discovery, ordering and supervision

- Discovery scans the `plugins` directory resolved against the **current working
  directory**; a candidate must start with `nyanyabot-plugin-` and be executable
  (`.exe` on Windows).
- The host probes descriptors first, then orders plugins with `resolve_dependency_order`
  so that dependencies come before their dependents. A plugin whose dependency failed or
  is not loaded is **skipped** with an explicit error (`dependency not ready`,
  `dependency failed during registration`).
- Dependency plugins are never multi-instance; functional plugins may run several
  instances (`base@name`), which is why `plugin_id` and instance id differ.
- If a supervised process exits while the plugin is not marked as sleeping, the host marks
  it crashed and queues a restart onto a single background restart worker; successes and
  failures are logged as `plugin auto-restarted` / `plugin auto-restart failed`.
- On shutdown the host stops cron, the web and OneBot listeners, the log writers, then the
  plugin host.

### 6.6 Sample plugins in this repository

| Plugin id | Binary | What it demonstrates |
|-----------|--------|----------------------|
| `builtin.status` | `nyanyabot-plugin-builtin-status` | Minimal status command |
| `external.echo` | `nyanyabot-plugin-echo` | Command patterns, config schema, a `dependencies` entry on `external.configdump` |
| `external.cron_time` | `nyanyabot-plugin-cron` | A `crons` listener on a schedule |
| `external.configdump` | `nyanyabot-plugin-configdump` | `exports` + `Invoke`, i.e. being a dependency target |
| `external.e2eprobe` | `nyanyabot-plugin-e2eprobe` | Test-only: replays arbitrary OneBot actions |
| `external.e2efull` | `nyanyabot-plugin-e2efull` | Test-only: broad plugin-ecosystem assertion surface |

Only the first four are staged by `cargo xtask stage`; only `builtin.status` and
`external.echo` are copied into the Docker image.

### 6.7 External plugin sets

Plugins built in other repositories work the same way: build them, then place their
`nyanyabot-plugin-*` binaries where the host looks (the `plugins` directory under the
current working directory). The host does not care which repository a binary came from,
only that it satisfies the contract above.

## 7. WebUI

`webui/` holds a Next.js 14 App Router application (TypeScript, Tailwind CSS, HeroUI)
exported as a fully static site: `output: "export"`, `trailingSlash: true`, optimised
images disabled. Pages: the dashboard, `/plugins`, `/config`, `/trigger-logs`, `/login`.

Build it with pnpm (the repository carries `pnpm-lock.yaml`, and both the `Dockerfile` and
`cargo xtask frontend` use pnpm):

```bash
cd webui
pnpm install
pnpm build          # writes webui/out
pnpm dev            # dev server on port 3100
```

In development the Next config proxies `/api/*` and `/assets/*` to
`NEXT_PUBLIC_BACKEND_ORIGIN` (default `http://127.0.0.1:3000`), so the console talks to a
running host.

**Embedding mechanism.** `crates/nyanyabot/build.rs` copies `webui/out` into the
git-ignored directory `crates/nyanyabot/generated/frontend`, and `web/mod.rs` embeds that
directory with `rust-embed`. If `webui/out/index.html` is missing, the build script embeds
`crates/nyanyabot/frontend-placeholder` instead and emits a cargo warning - that is enough
for tests and for the API to work, but it is not the real console. Whatever is embedded,
the build script guarantees that `index.html`, `login/index.html`, `plugins/index.html`
and `404.html` exist, so the routes never 404 into nothing. Rebuild the Rust binary after
changing the front end; run `cargo xtask frontend` first for production builds.

The axum application serves the embedded assets and the API on the same port, guarded by
one middleware: unauthenticated `/api/*` requests get `401` JSON, unauthenticated page
requests are redirected to `/login` with a return path.

HTTP surface (from `crates/nyanyabot/src/web/mod.rs` and `web/plugins_api.rs`):

| Endpoint | Methods | Purpose |
|----------|---------|---------|
| `/api/auth/login`, `/api/auth/logout`, `/api/auth/status` | POST/POST/GET | Password session |
| `/api/config` | GET, PUT | Whole configuration |
| `/api/globals` | GET, PUT | `globals` map |
| `/api/plugin-env` | GET, PUT | `plugin_env` map |
| `/api/stats` | GET | Runtime counters |
| `/api/bots` | GET | Connected bot accounts |
| `/api/plugins` | GET | Loaded plugins |
| `/api/plugins/<id>` | GET | Descriptor |
| `/api/plugins/<id>/config` | GET, PUT | `plugins.<id>` |
| `/api/plugins/<id>/control` | GET, PUT | `plugin_controls.<id>` |
| `/api/plugins/<id>/switches` | PUT | Enable/disable switches only |
| `/api/plugins/<id>/test-override` | POST | Dry-run command override matching |
| `/api/trigger-logs`, `/api/trigger-logs/stats` | GET | Trigger log queries |
| `/api/info` | GET | Build/runtime information |

## 8. Testing

### 8.1 The driver

`scripts/ci-test.sh` is the single entry point used locally and in CI. It is
`set -euo pipefail`: **a failing layer stops the script**. It prints six top-level labels,
`[0/4]` through `[4/4]` with a `[3.5/4]` inserted between 3 and 4 (the header comment calls
this "five layers"; the labels number six steps, and layer 4 itself has sub-steps
`[4a] [4b] [4c]`):

| Label | What runs | Notes |
|-------|-----------|-------|
| `[0/4]` | `scripts/check-orphan-rs.py` on the host and probe-plugin crates | Finds `.rs` files not referenced by any `mod` declaration: they never compile, so their `#[test]` functions silently never run |
| `[0/4]` (cont.) | `scripts/check-bash-multibyte.py scripts/*.sh`, `scripts/check-fmt-only-churn.sh <base-ref>` | Shell multi-byte safety; "only formatting changed" detection (skips when no baseline reference is available) |
| `[1/4]` | `cargo fmt --check` | |
| `[2/4]` | `cargo clippy --workspace --all-targets -- -D warnings` | Zero-warning gate |
| `[3/4]` | `cargo test --workspace -- --skip scenario_` | Unit tests plus the integration binaries; the `e2e_full` scenarios are deliberately excluded here |
| `[3.5/4]` | `cargo test -p nyanyabot --test e2e_full -- --test-threads=1` | Black-box scenarios in separate processes, then an orphaned-process delta check |
| `[4/4]` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, all inside `$CONNECT_DIR` | Separate because `NyaNyaBotConnect` is not a workspace member, so `[1/4]` and `[2/4]` cannot reach it |

When the `NyaNyaBotConnect` checkout is not found, the script warns, clears `CONNECT_DIR`,
**skips layer `[4/4]` entirely** and adds `--skip scenario_connect_noise_full_chain
--skip scenario_lifecycle_heartbeat_timeout` to layer `[3.5/4]`. Everything else runs.

```bash
./scripts/ci-test.sh                                     # everything
CONNECT_DIR=/path/to/NyaNyaBotConnect ./scripts/ci-test.sh
```

The script **accepts no command-line arguments**; the only knobs are environment variables:

| Variable | Default | Effect |
|----------|---------|--------|
| `CONNECT_DIR` | the sibling `../NyaNyaBotConnect` | Where to find the Connect repository; absent means layer `[4/4]` is skipped |
| `CARGO_BIN` | auto-detected (`PATH`, then `/opt/homebrew/bin/cargo`, then a login shell) | Explicit cargo binary |
| `PYTHON_BIN` | `python3` | Interpreter for the layer `[0/4]` checkers |
| `CI_BASE_REF`, `GITHUB_BASE_REF` | empty | Baseline reference for the formatting-churn check |
| `E2E_LEAK_GATE` | `1` | `0` disables the orphaned-process gate of layer `[3.5/4]` |

`NYANYABOT_TEST_DATABASE_URI` is **not** read by the script; it is read by the tests
themselves (`crates/nyanyabot/tests/postgres_logs.rs`, `tests/e2e_full/scenario_persist.rs`),
which fall back to `postgres://amiabot:amiabot_password@127.0.0.1:5432/amiabot`.

There is no built-in "run one layer" switch, so run individual gates directly (each line
below mirrors a command the script itself issues; the orphan check also accepts the
optional Connect directory as a third argument):

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --skip scenario_                   # layer [3/4]
cargo test -p nyanyabot --test e2e_full -- --test-threads=1  # layer [3.5/4]
cargo test -p nyanyabot --test reverse_ws_e2e                # one integration binary
python3 scripts/check-orphan-rs.py crates/nyanyabot crates/nyanyabot-plugin-e2efull \
  --allow "src/downstream/satori_translate.rs"
```

Integration binaries build what they need: helpers such as `ensure_plugin_bin` run
`cargo build -p <name>` when the binary is missing from `target/debug`, so a fresh
checkout does not require a prior `cargo xtask stage`. Nothing in `crates/nyanyabot` is
marked `#[ignore]`.

### 8.2 Integration tests

`crates/nyanyabot/tests/` holds 18 top-level test files plus the `e2e_full/` directory -
19 test targets in total. Their own header comments describe their scope; in brief:

| File | Covers |
|------|--------|
| `plugin_grpc_subprocess.rs` | Real subprocess handshake, `Describe`/`Configure`/`Handle`, wrong-token rejection, graceful close |
| `host_service_auth.rs` | `HostService` token enforcement and call forwarding |
| `reverse_ws_e2e.rs` | Reverse WebSocket login, event dispatch, hot reload, `CallOneBot` after registration |
| `fake_onebot_e2e.rs` | Fake OneBot endpoint driving the plugin event path |
| `onebot_transports_e2e.rs` | `forward_ws`, `http_api`, `http_webhook` against real mock endpoints |
| `onebot_wire_shape.rs` | OneBot v11 wire/response shapes and `util::fs` primitives |
| `connect_realnet_e2e.rs`, `connect_ws_e2e.rs` | Connect over real TCP and over real axum WebSocket, in-process against the linked crate (no external checkout needed) |
| `protocol_semantics.rs` | Public API semantics of the protocol layer |
| `web_rest_api.rs`, `web_plugins_api.rs`, `web_auth_redirect.rs` | REST shapes, plugin endpoints, auth redirect/401 behaviour (raw HTTP against a live server) |
| `config_semantics.rs`, `config_access.rs` | Access-control and switch semantics, `Store` |
| `command_reaction_and_template.rs` | Emoji reactions and config templating contracts |
| `json_float_gotcha.rs` | Observed `serde_json` behaviour for non-finite floats |
| `host_smoke.rs` | Real host process plus `configdump`/`echo`/`builtin-status` and the web server |
| `postgres_logs.rs` | Chat and trigger log against PostgreSQL; **reports as passed** when no database is reachable |
| `e2e_full/` | Multi-file black-box suite that launches real host and plugin processes |

### 8.3 Counting the end-to-end scenarios

The black-box suite keeps one `#[tokio::test]` per scenario, all declared in
`crates/nyanyabot/tests/e2e_full/main.rs`, with implementations split across 19
`scenario_*.rs` modules (`fake_im.rs`, `host.rs`, `rig.rs` are fixtures). Scenarios grow
over time, so the repository deliberately refuses to hard-code the number anywhere -
`ci-test.sh` recomputes it on every run. Count it the same way:

```bash
cargo test -p nyanyabot --test e2e_full -- --list | grep -c ': test$'
```

That count was `34` when this document was written (the comment in `ci-test.sh` still says
`28`, which shows exactly why the number is not pinned). Scenario modules: `concurrent_fanout`,
`connect`, `edge`, `event_routing`, `events`, `fault_isolation`, `host_api`,
`host_call_surface`, `lifecycle`, `messages`, `persist`, `personas`, `platform_ops`,
`plugin_ecosystem`, `protocols`, `reactions`, `reversews`, `transports`, `webui_api`.

Layer `[3.5/4]` runs the scenarios with `--test-threads=1` because each scenario starts its
own host and plugin processes, and it fails when the run leaves new orphaned `nyanyabot*`
processes behind (disable with `E2E_LEAK_GATE=0`).

### 8.4 Scale, as a reproducible count

The suite is large; measure it rather than trusting a quoted figure:

```bash
grep -rn '^[[:space:]]*#\[test\]'     crates/nyanyabot/src --include='*.rs' | wc -l   # 557
grep -rn '#\[tokio::test'             crates/nyanyabot/src --include='*.rs' | wc -l   # 384
```

The host crate also carries the integration targets listed above and the `e2e_full`
scenarios. There are no documentation tests.

### 8.5 CI

`.github/workflows/ci.yml` runs on pushes and pull requests to `main`: it checks out this
repository, `xiaocaoooo/NyaNyaBotConnect` and `xiaocaoooo/nyanyabot-proto`, rewrites the
two path dependencies for the CI directory layout, installs `stable` with `rustfmt` and
`clippy`, starts a PostgreSQL service (optional; log tests skip without it), then runs
`scripts/ci-test.sh` and uploads `target/debug/deps/*.log` on failure. **CI does not build
or publish a container image.**

## 9. Deployment with Docker

### 9.1 Building the image

There is **no published image** for this project. Build the image yourself from the
`Dockerfile` in the repository root - and note first that the `Dockerfile` as committed
does not yet account for the `NyaNyaBotConnect` dependency, [see below](#92-the-dockerfile-does-not-copy-nyanyabotconnect).

**The build context is the parent directory, not the repository.** The `Dockerfile`
references paths inside the context as `NyaNyaBot/...` and `nyanyabot-proto`, so all the
sibling checkouts described in [Prerequisites](#41-prerequisites) must be present next to
each other and the build must be invoked from their common parent:

```bash
cd <parent>            # contains NyaNyaBot/, nyanyabot-proto/, NyaNyaBotConnect/
docker build -f NyaNyaBot/Dockerfile -t nyanyabot .
```

BuildKit is required (the image uses `--mount=type=cache`). Stages:

1. `node:22-bookworm` - `pnpm build` for the WebUI, asserting `out/index.html` and
   `out/plugins/index.html`. Needs network access to the npm registry and to Google Fonts
   (`next/font/google`).
2. `rust:1.97-bookworm` with `cargo-chef` - `prepare`, then `cook` for the dependency
   layers, then `cargo build --release` for the host plus `builtin-status` and `echo`.
   `webui/out` is copied in and `crates/nyanyabot/build.rs` is touched so the embedded
   assets are regenerated even with a cached `target/` mount.
3. `debian:bookworm-slim` runtime with `ca-certificates` and `tzdata`, running as
   uid/gid `10001`, `WORKDIR /app`, `EXPOSE 3000 3001`, `ENTRYPOINT ["./nyanyabot"]`.

Compose file (`docker-compose.yml`) already sets `context: ..` and
`dockerfile: NyaNyaBot/Dockerfile`, so from the repository:

```bash
docker compose build && docker compose up -d
```

Run manually. The container listens on `3000` and `3001` and reads `./data` and `./plugins`
under `/app`, and the image runs as uid/gid `10001`, so mounted directories must be
writable by that uid:

```bash
docker run --rm -p 3000:3000 -p 3001:3001 \
  -v "$PWD/NyaNyaBot/data:/app/data" \
  -v "$PWD/NyaNyaBot/plugins:/app/plugins" \
  nyanyabot
```

`DOCKER.md` adds notes about cache layering and about which files the build context should
exclude; read it before optimising your build cache.

### 9.2 The `Dockerfile` does not copy `NyaNyaBotConnect`

The `Dockerfile` copies exactly two repositories into the build tree:

```dockerfile
COPY nyanyabot-proto /src/nyanyabot-proto
COPY NyaNyaBot      /src/NyaNyaBot
```

but the host crate declares `nyanyabot-connect = { path = "../../../NyaNyaBotConnect" }`,
which inside `/src/NyaNyaBot/crates/nyanyabot` resolves to `/src/NyaNyaBotConnect` - a
directory no `COPY` creates. **`docker build` as written therefore fails** when Cargo
resolves the dependency graph (at `cargo chef prepare` in the `planner` stage, before any
compilation).

Scope of that claim, stated precisely: it comes from reproducing the same directory layout
with `cargo metadata` on a synthetic tree - the layout without `NyaNyaBotConnect` fails with
`failed to load manifest for dependency 'nyanyabot-connect'` / `No such file or directory`,
and the same layout with the directory added at the `/src` level succeeds. **A full
`docker build` has not been executed.**

The same experiment supports the obvious fix, though it too is **not verified by a real
image build**: put `NyaNyaBotConnect` into the build context and copy it next to the other
two, for instance

```dockerfile
COPY NyaNyaBotConnect /src/NyaNyaBotConnect
```

in both the `planner` and `builder` stages (mirroring what the CI job achieves by checking
the repository out and rewiring the paths). Alternatively rewire the path for the container
build the way `.github/workflows/ci.yml` does for CI.

Note also that `DOCKER.md` still describes this build as needing only the sibling
`nyanyabot-proto`, so the two files disagree; trust `crates/nyanyabot/Cargo.toml`.

## 10. Known limitations

These are facts about using the project, not defects in it:

- **The three sibling repositories are required.** A checkout of this repository alone
  cannot build: the workspace needs `../nyanyabot-proto` and the host crate needs
  `../../../NyaNyaBotConnect`, which is a sibling of this repository. CI works because it
  checks all three out and rewires the two paths.
- **`docker build` fails as committed**, because the `Dockerfile` copies only
  `nyanyabot-proto` and `NyaNyaBot` into the build tree while the host crate still needs
  `NyaNyaBotConnect` at `/src/NyaNyaBotConnect`. Details, the exact scope of the evidence
  (`cargo metadata` on a reproduced directory layout, **no full `docker build` was run**)
  and a suggested `COPY` line, all unverified by a real image build, are in
  [9.2](#92-the-dockerfile-does-not-copy-nyanyabotconnect).
- **`DOCKER.md` and the `Dockerfile` disagree with `Cargo.toml`.** `DOCKER.md` still
  describes the build as needing only the sibling `nyanyabot-proto`, and it describes a
  monorepo root `.dockerignore`. With the build context set to the parent directory Docker
  reads only `<context>/.dockerignore`, so if that file is absent the exclusions the
  document lists (including build output) do not apply and the context can be very large.
- **The image ships only two plugins** (`builtin.status`, `external.echo`); `cron` and
  `configdump` are staged by `cargo xtask stage` but not built into the image, and the two
  `e2e*` probe plugins are built by neither.
- **The `cron` and `configdump` sample plugins reference each other**: `external.echo`
  declares a dependency on `external.configdump`, and a missing dependency causes the
  dependent plugin to be skipped rather than partially loaded.
- **Protocols other than OneBot 11 do not preserve native payloads end-to-end.** Inbound
  events are normalised to the OneBot 11 shape before plugins see them, so plugin code sees
  one common shape; features a given platform lacks are simply absent.
- **`dedup.redis` is accepted by the configuration layer** but the de-duplicator the host
  constructs is the in-memory one.
- **`milky.endpoint` does not support `https://`**, and **`connect` without
  `tls_cert`/`tls_key` runs without TLS**: put it behind a trusted network or a TLS
  terminating proxy.

## 11. Related repositories, license and contributing

- [`nyanyabot-proto`](https://github.com/xiaocaoooo/nyanyabot-proto) - the
  `nyanyabot.plugin.v1` protocol, the plugin-side runtime (`Plugin`, `run_plugin`) and the
  host client. **Start here when writing a plugin.**
- [`NyaNyaBotConnect`](https://github.com/xiaocaoooo/NyaNyaBotConnect) - the Connect
  protocol: shared message layer, Noise-style encryption, and the client bridge.
- [`AmiaBot`](https://github.com/xiaocaoooo/AmiaBot) - the external plugin set referenced
  by the earlier Go host.

### License

The workspace declares `license = "MIT"` in `[workspace.package]`
([`Cargo.toml`](Cargo.toml)) and `publish = false`. **The repository does not contain a
`LICENSE` file**, so the metadata is the only license statement at the moment.

### Contributing

- Run `./scripts/ci-test.sh` before opening a pull request; CI runs exactly that script,
  so formatting, `clippy -D warnings` and every test layer must pass.
- Keep behaviour compatible with the historical shapes: the `data/config.json` key set and
  the REST response shapes are treated as a compatibility promise, and unknown keys are
  ignored on purpose so leftovers from removed plugins do not break upgrades.
- Changes to the plugin contract belong in `nyanyabot-proto`, not here.
