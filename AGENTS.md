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

## Formatting discipline
- Do **not** run workspace-level formatting (`cargo fmt`, `cargo fmt --all`). It silently
  reindents other people's code. Run `rustfmt --edition 2024 <file>` only on files you
  actually changed, and verify with `--check`.
- Why a rule and not just a habit: the repository is already fmt-clean, so running
  workspace-level fmt leaves **no** formatting anomaly — `cargo fmt --check` stays green and
  cannot tell you anything afterwards. The only detectable signal is the diff itself, which
  is what `scripts/check-fmt-only-churn.sh` uses: a `.rs` file whose change disappears under
  `git diff -w --ignore-blank-lines` is formatting-only and gets flagged. It needs a base
  ref (set `CI_BASE_REF` / `GITHUB_BASE_REF`; without one the gate logs that it skipped
  rather than pretending to pass). Deliberate mass reformatting must be declared via
  `FMT_CHURN_OK="<files>"` so it always leaves a record.
- Known limit: reorder-style rustfmt changes (item reordering) survive `-w` and are not
  flagged by this check.
- **Don't over-trust the CI wiring**: the check only runs when a base ref resolves.
  `actions/checkout@v4` defaults to `fetch-depth: 1`, so on PR runs the base ref often can't
  be resolved and the gate exits `2` (= skipped with a log line), not `1`. Until
  `fetch-depth: 0` is set, treat this as a **local/pre-push** guard and keep doing it by hand.

## CI validators: language and a known hole

The repository's own scripts are shell (`scripts/*.sh`). The five **validators** currently
used by `scripts/ci-test.sh` are Python (`scripts/*.py`, ~680 lines) because they need
structure-aware parsing that regex-over-lines gets wrong in exactly the way that has already
burned this project: mod-reachability closure, stripping `#[cfg(test)]` regions before a
byte-for-byte production diff, brace-balanced function bodies. A regex counter there silently
undercounted `#[tokio::test(start_paused = true)]`.

- **Known hole (as of this writing)**: `ci-test.sh` guards each validator with
  `command -v "$PYTHON_BIN"` and otherwise `log "跳过"`. So on a machine without `python3`
  those gates **disappear while CI stays green**. Treat "CI passed" as "CI passed *with*
  python3 available".
- Whether to (a) make a missing interpreter a hard failure, (b) port the validators to Rust
  (e.g. an `xtask` member or `tests/` integration tests, reusing the existing
  `--all-targets` gate), or (c) port to shell — **is an open maintainer decision**. Do not
  add new Python validators before that is settled; if you must add a gate, prefer shell or a
  Rust test so it cannot silently vanish.
