# NyaNyaBot Agent Notes

## Stack
- Rust 2024 workspace
- Plugin transport: gRPC via `nyanyabot-proto` (`nyanyabot.plugin.v1`)
- WebUI: `webui/` Next.js (TypeScript) retained; `crates/nyanyabot/build.rs` embeds `webui/out` (or `frontend-placeholder`) into `generated/frontend` at compile time
- DB: PostgreSQL via `sqlx` (chat/trigger logs)

## Layout
- `crates/nyanyabot` host
- `crates/nyanyabot-plugin-builtin-status`
- `crates/nyanyabot-plugin-echo`
- `crates/nyanyabot-plugin-configdump` — config-dump 探针（e2e 用）
- `crates/nyanyabot-plugin-e2eprobe` — e2e 探针插件
- `crates/nyanyabot-plugin-e2efull` — 全功能探针（供 `tests/e2e_full` 的黑盒场景拉起；场景数会随补测增长，取实时数量用 `grep -c '^async fn scenario_' crates/nyanyabot/tests/e2e_full/main.rs`，别在文档里写死）
- `crates/xtask` (`cargo xtask stage`)
- protocol path dep: `../nyanyabot-proto`
- connect path dep: `../../../NyaNyaBotConnect`（仓库外 sibling，Milky/Satori/Connect 协议翻译住在该 crate；CI 用 `sed -i` 重接线，本地目录名必须为 `amiahana-milky`）

## Plugin handshake
1. Plugin listens on `127.0.0.1:0`
2. Prints one readiness JSON line on stdout: `{protocol_version, addr, token}`
3. Logs go to stderr
4. Host connects with `x-nyanyabot-token`, calls Describe/AttachHost/Configure

## Compatibility kept
- config JSON keys, REST API shapes, OneBot 11 behavior, plugin IDs, listener IDs, export names, binary names `nyanyabot-plugin-*`

## Not compatible
- Old Go / hashicorp go-plugin binaries

## Checks
```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo xtask stage
```
