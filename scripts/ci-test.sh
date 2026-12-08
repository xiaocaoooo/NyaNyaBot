#!/usr/bin/env bash
# NyaNyaBot 完整测试脚本（本地 / CI 通用）。
#
# 覆盖四个层级，任何一步失败即退出：
#   1. cargo fmt --check          —— 格式门槛
#   2. cargo clippy --all-targets —— 静态检查门槛（-D warnings，零告警）
#   3. 宿主 cargo test --workspace —— 全部单元测试 + 14 个集成测试二进制
#      （含真实 TCP e2e、OneBot 四传输 e2e、插件 gRPC 子进程、
#        Web REST/鉴权；postgres_logs 连不上 PG 时自动 skip）
#   4. Connect 侧测试             —— 166 单元 + dual_process_e2e 双进程 e2e
#
# 用法：
#   ./scripts/ci-test.sh              # 完整跑（默认）
#   CONNECT_DIR=/path/to/NyaNyaBotConnect ./scripts/ci-test.sh
#
# 环境变量：
#   CONNECT_DIR  —— NyaNyaBotConnect 的路径（CI 中由 workflow 重接线后传入）
#   CARGO_BIN    —— cargo 可执行文件（默认自动探测：zsh -lc 下含 /opt/homebrew）

set -euo pipefail

# ---------- 工具函数 ----------
log()  { printf '\033[1;36m[ci-test]\033[0m %s\n' "$*"; }
fail() { printf '\033[1;31m[ci-test][FAIL]\033[0m %s\n' "$*"; exit 1; }

# ---------- cargo 探测 ----------
# 本地 macOS 环境 cargo 在 /opt/homebrew/bin（需要 zsh -l 加载），
# CI（ubuntu）cargo 在 PATH 里。两处都试。
detect_cargo() {
    if [[ -n "${CARGO_BIN:-}" ]]; then
        echo "$CARGO_BIN"; return
    fi
    if command -v cargo >/dev/null 2>&1; then
        command -v cargo; return
    fi
    if [[ -x /opt/homebrew/bin/cargo ]]; then
        echo /opt/homebrew/bin/cargo; return
    fi
    local from_zsh
    from_zsh=$(zsh -l -c 'command -v cargo' 2>/dev/null || true)
    [[ -n "$from_zsh" ]] && { echo "$from_zsh"; return; }
    echo ""
}
CARGO=$(detect_cargo)
[[ -n "$CARGO" ]] || fail "找不到 cargo：请通过 CARGO_BIN 指定，或确认 PATH"
log "cargo = $CARGO ($("$CARGO" --version))"

# ---------- 仓库定位 ----------
# 脚本位于 NyaNyaBot 仓库的 scripts/ 下；Connect 默认是同级目录。
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HOST_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
CONNECT_DIR="${CONNECT_DIR:-$(cd "$HOST_DIR/.." && pwd)/NyaNyaBotConnect}"

[[ -d "$HOST_DIR/crates/nyanyabot" ]] || fail "宿主目录结构异常：$HOST_DIR"
if [[ ! -d "$CONNECT_DIR/src" ]]; then
    log "警告：未找到 Connect 仓库（$CONNECT_DIR），将跳过第 4 层 Connect 测试"
    CONNECT_DIR=""
else
    log "宿主   = $HOST_DIR"
    log "Connect = $CONNECT_DIR"
fi

# ---------- 第 1 层：格式 ----------
log "── [1/4] cargo fmt --check"
cd "$HOST_DIR"
if ! "$CARGO" fmt --check 2>&1; then
    fail "格式检查未通过：请运行 cargo fmt 后重试"
fi
log "格式检查通过"

# ---------- 第 2 层：clippy（零告警门槛）----------
log "── [2/4] cargo clippy --all-targets -D warnings"
"$CARGO" clippy --workspace --all-targets -- -D warnings 2>&1 | tail -5
log "clippy 通过（零告警）"

# ---------- 第 3 层：宿主全量测试（单元 + 集成）----------
log "── [3/4] 宿主 cargo test --workspace（单元 + 集成 e2e；不含 e2e_full 场景）"
# e2e_full 的 25 个生产场景留到 3.5 层独占跑：它们拉真实宿主/插件进程，
# 与其余测试并行会在 2 核 runner 上抢 CPU 导致等待超时（实测 6/12 失败）。
# 所有场景函数名以 scenario_ 开头，--skip 不会误伤（已 grep 验证）。
cd "$HOST_DIR"
set +e
TEST_OUTPUT=$("$CARGO" test --workspace -- --skip scenario_)
TEST_STATUS=$?
set -e
echo "$TEST_OUTPUT" | grep -E "^test result|Running tests/" || true
PASSED=$(echo "$TEST_OUTPUT" | grep -E "^test result" | awk -F'[ ;]' '{p+=$4} END{print p+0}')
FAILED_TOTAL=$(echo "$TEST_OUTPUT" | grep -E "^test result" | awk -F'[ ;]' '{f+=$6} END{print f+0}')
[[ $TEST_STATUS -eq 0 ]] || fail "宿主测试退出码非零（$TEST_STATUS）"
[[ $FAILED_TOTAL -eq 0 ]] || fail "宿主测试有 $FAILED_TOTAL 个失败"
log "宿主全部通过：$PASSED 个测试（含集成 e2e）"

# ---------- 第 3.5 层：生产环境黑盒 E2E（tests/e2e_full） ----------
# 真实进程全链路：宿主 + Connect + 插件二进制 + FakeIM 模拟器。
# 串行锁内部保证（约 35-60s）；PG 落库场景读 $NYANYABOT_TEST_DATABASE_URI，
# 不可达时优雅跳过（CI 有 Postgres service 时真跑）。
log "── [3.5/4] 生产环境黑盒 E2E（e2e_full：25 场景）"
# 预热构建全部场景二进制——**关键**：场景内 ensure_bin/ensure_external_bin
# 的冷编译会同步阻塞异步 runtime（cargo build 数十秒），且逐场景重复编译
# 直接吃光等待预算（ubuntu 实测 4 场景 45s 超时）。这里一次构建完，
# 场景内就秒过。
if [[ -n "$CONNECT_DIR" ]]; then
    "$CARGO" build --manifest-path "$CONNECT_DIR/Cargo.toml" --bin nyanyabot-connect 2>&1 | tail -2 || true
fi
cd "$HOST_DIR"
"$CARGO" build -p nyanyabot -p nyanyabot-plugin-echo     -p nyanyabot-plugin-configdump -p nyanyabot-plugin-e2eprobe -p nyanyabot-plugin-e2efull 2>&1 | tail -2 || true
# Connect 缺失时跳过依赖 nyanyabot-connect 二进制的 2 个场景（其余 23 个场景不依赖 Connect）。
E2E_SKIP=()
if [[ -z "$CONNECT_DIR" ]]; then
    E2E_SKIP+=(--skip scenario_connect_noise_full_chain --skip scenario_lifecycle_heartbeat_timeout)
fi
set +e
# --test-threads=1：libtest 并发会同时拉 25 份宿主+插件进程（即使场景体
# 有 E2E_SERIAL 串行锁，进程启动本身也并发），2 核 runner 直接资源耗尽。
E2E_OUTPUT=$("$CARGO" test -p nyanyabot --test e2e_full -- --test-threads=1 ${E2E_SKIP[@]+"${E2E_SKIP[@]}"} 2>&1)
E2E_STATUS=$?
set -e
echo "$E2E_OUTPUT" | grep -E "^test scenario|^test result: (ok|FAILED)" || true
echo "$E2E_OUTPUT" | grep -E "panicked at" -A26 || true
# 注意：脚本 set -euo pipefail —— grep 无匹配 rc=1 会经 pipefail 杀死整条
# 管道再触发 set -e 静默退出。子 shell 分组 + || true 归零返回码。
E2E_FAILED=$(echo "$E2E_OUTPUT" | { grep -E "^test result: FAILED" || true; } | awk -F'[ ;]' '{f+=$6} END{print f+0}')
E2E_PASSED=$(echo "$E2E_OUTPUT" | grep -E "^test result" | awk -F'[ ;]' '{p+=$4} END{print p+0}')
[[ $E2E_STATUS -eq 0 ]] || fail "e2e_full 退出码非零（$E2E_STATUS）——输出尾部见上"
[[ $E2E_FAILED -eq 0 ]] || fail "e2e_full 有 $E2E_FAILED 个场景失败"
log "e2e_full 全部通过：$E2E_PASSED 个场景"
PASSED=$((PASSED + E2E_PASSED))

# ---------- 第 4 层：Connect 侧测试 ----------
if [[ -n "$CONNECT_DIR" ]]; then
    log "── [4/4] Connect cargo test（单元 + dual_process_e2e）"
    cd "$CONNECT_DIR"
    set +e
    CT_OUTPUT=$("$CARGO" test 2>&1)
    CT_STATUS=$?
    set -e
    echo "$CT_OUTPUT" | grep -E "^test result" || true
    CT_PASSED=$(echo "$CT_OUTPUT" | grep -E "^test result" | awk -F'[ ;]' '{p+=$4} END{print p+0}')
    CT_FAILED=$(echo "$CT_OUTPUT" | grep -E "^test result" | awk -F'[ ;]' '{f+=$6} END{print f+0}')
    [[ $CT_STATUS -eq 0 ]] || fail "Connect 测试退出码非零（$CT_STATUS）"
    [[ $CT_FAILED -eq 0 ]] || fail "Connect 测试有 $CT_FAILED 个失败"
    log "Connect 全部通过：$CT_PASSED 个测试"

    log "══════════════════════════════════════"
    log "总结：宿主 $PASSED + Connect $CT_PASSED = $((PASSED + CT_PASSED)) 个测试全部通过"
else
    log "══════════════════════════════════════"
    log "总结：宿主 $PASSED 个测试全部通过（Connect 未配置，已跳过）"
fi
