#!/usr/bin/env bash
# NyaNyaBot 完整测试脚本（本地 / CI 通用）。
#
# 覆盖五个层级，任何一步失败即退出：
#   0. 孤儿 .rs 检测              —— 找出未被任何 mod 声明引用、因此**完全不参与编译**的文件
#      （其中的 #[test] 永不执行；本会话已三次踩到这一类问题，详见第 0 层注释）
#   1. cargo fmt --check          —— 格式门槛
#   2. cargo clippy --all-targets —— 静态检查门槛（-D warnings，零告警）
#   3. 宿主 cargo test --workspace —— 全部单元测试 + 集成测试二进制
#      （含真实 TCP e2e、OneBot 四传输 e2e、插件 gRPC 子进程、
#        Web REST/鉴权；postgres_logs 连不上 PG 时自动 skip）
#   3.5 生产环境黑盒 E2E          —— e2e_full 场景（拉真实宿主/插件进程，串行跑）
#   4. Connect 侧测试             —— lib 单元 + dual_process_e2e 双进程 e2e
#      注意：Connect 不是宿主 workspace 的 member，第 2 层的 clippy/fmt **盖不到它**，
#      需按其仓库自身门槛单独检查（见 .agents/docs/ci-testing.md）。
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
# CONNECT_DIR 会被**测试进程继承**（e2e_full 用它定位外部仓库），而 cargo 把测试二进制的
# CWD 设成 crate 根，与本脚本的 CWD 不同 ⇒ 同一个相对路径在两边指向不同位置。
# 实测后果（本仓库真踩过）：传 CONNECT_DIR=../NyanyaBotConnect 时脚本侧解析成功、
# 测试侧解析成 crates/NyanyaBotConnect，2 个老场景报「外部仓库不存在：../NyanyaBotConnect」，
# 于是 CI 与本地对同一份代码给出相反结论。
# 一律规范成绝对路径再导出；目录不存在时**不向子进程传相对值/空串**（场景侧
# env::var().ok() 把空串当"有值"，会跳过兄弟目录推断、报出「外部仓库不存在：」这种
# 后面什么都没有的空路径错误），让它回落到自身的推断逻辑。
if [[ -d "$CONNECT_DIR" ]]; then
  CONNECT_DIR="$(cd "$CONNECT_DIR" && pwd)"
  export CONNECT_DIR
else
  export -n CONNECT_DIR 2>/dev/null || true
fi

[[ -d "$HOST_DIR/crates/nyanyabot" ]] || fail "宿主目录结构异常：$HOST_DIR"
if [[ ! -d "$CONNECT_DIR/src" ]]; then
    log "警告：未找到 Connect 仓库（${CONNECT_DIR}），将跳过第 4 层 Connect 测试"
    CONNECT_DIR=""
else
    log "宿主   = $HOST_DIR"
    log "Connect = $CONNECT_DIR"
fi

# ---------- 第 0 层：孤儿 .rs 检测（存在但永不参与编译的文件）----------
# 为什么要有这一层：Rust 里未被任何 `mod` 声明的 .rs 文件**完全不进编译单元**——
# 其中的 #[test] 永不执行、编译器一行都不检查。本会话已三次踩到：
#   ① 宿主侧 1892 行 satori translate.rs/element.rs 死副本（PR #16 消除重复的漏网）
#   ② Connect 侧 src/downstream/satori_translate.rs（200 行，被顶层同名模块整体取代）
#   ③ 新建测试夹具 tests/e2e_full/rig.rs 忘了在 main.rs 加 `mod rig;`
# 人眼扫不出来，故立此机检。--allow 里的是**已上报待批准删除**的已知死文件，
# 显式登记而非默默放过：一旦有人给它加了 mod 声明或删了文件，这里都要跟着改。
log "── [0/4] 孤儿 .rs 检测（未被任何 mod 引用的文件不参与编译）"
ORPHAN_ALLOW=(--allow "src/downstream/satori_translate.rs")
if [[ -s "$SCRIPT_DIR/check-orphan-rs.py" ]]; then
  PYTHON_BIN="${PYTHON_BIN:-python3}"
  if command -v "$PYTHON_BIN" >/dev/null 2>&1; then
    "$PYTHON_BIN" "$SCRIPT_DIR/check-orphan-rs.py" \
      "$HOST_DIR/crates/nyanyabot" \
      "$HOST_DIR/crates/nyanyabot-plugin-e2efull" \
      ${CONNECT_DIR:+"$CONNECT_DIR"} \
      "${ORPHAN_ALLOW[@]}" \
      || fail "存在孤儿 .rs 文件：它们不参与编译，测试不会执行、错误也不会被发现"
  else
    log "跳过（未找到 ${PYTHON_BIN}）"
  fi
else
  log "跳过（scripts/check-orphan-rs.py 不存在）"
fi

# ---- 第 0 层附加：bash 3.2 变量解析隐患机检 ----
# macOS 自带 bash 3.2 解析「变量引用未加花括号且紧跟全角字符」时，会把该字符首字节
# 吞进变量名，配合 set -u 直接中断脚本。本仓库真实踩过：e2e 全部跑完后，残留检查那行
# log 让脚本当场退出、第 4 层 Connect 静默未跑，而退出码又被管道吃掉，看起来像跑完了。
# 这类写法多发于**失败路径的报错语句**——最需要它说话时它自己先崩，把真故障盖掉。
if [[ -s "$SCRIPT_DIR/check-bash-multibyte.py" ]]; then
  "${PYTHON_BIN:-python3}" "$SCRIPT_DIR/check-bash-multibyte.py" "$SCRIPT_DIR"/*.sh \
    || fail "shell 脚本里有变量未加花括号且紧跟全角字符的写法：macOS bash 3.2 会把它当成未定义变量并中断脚本。修法：改成带花括号的形式"
fi

# ---- 第 0 层附加：顺手格式化检测（`cargo fmt` 重排他人代码）----
# 仓库本身 fmt-clean，所以「跑过 cargo fmt」不留格式异常，无法事后从格式状态分辨；
# 改用「在 git diff -w 下完全消失的文件」判定纯格式化改动。需要基线引用才能比，
# 没有基线时**明确跳过并说明**，绝不假装检查通过。
if [[ -s "$SCRIPT_DIR/check-fmt-only-churn.sh" ]]; then
  FMT_BASE="${CI_BASE_REF:-${GITHUB_BASE_REF:-}}"
  if [[ -n "${FMT_BASE}" ]]; then
    # 退出码必须区分：1 = 真发现顺手格式化（该 fail）；2 = 基线 ref 解析不了。
    # 后者在 GitHub 上很常见：actions/checkout@v4 默认 fetch-depth:1 是浅克隆，
    # PR 的 base ref 未必被抓下来，此时脚本 exit 2。若一律 `|| fail`，
    # 就会让**每个 PR 都红**且错误信息莫名其妙——那是把门禁变成噪声，比没门禁更糟。
    set +e
    "${SCRIPT_DIR}/check-fmt-only-churn.sh" "${FMT_BASE}"
    FMT_CHURN_STATUS=$?
    set -e
    if [[ $FMT_CHURN_STATUS -eq 1 ]]; then
      fail "存在只有格式化、无实质内容的改动：请恢复这些文件，只对自己认领的文件跑 rustfmt（有意的大范围格式化请用 FMT_CHURN_OK 显式豁免并在提交信息说明）"
    elif [[ $FMT_CHURN_STATUS -eq 2 ]]; then
      log "跳过纯格式化检测：基线引用 '${FMT_BASE}' 在当前检出中不可解析（浅克隆常见）。"
      log "  如需在 CI 生效，请把 actions/checkout 的 fetch-depth 设为 0。"
    fi
  else
    log "跳过纯格式化检测（未提供基线引用；PR 场景设 CI_BASE_REF 或 GITHUB_BASE_REF 即生效）"
  fi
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
# e2e_full 的生产场景留到 3.5 层独占跑：它们拉真实宿主/插件进程，
# 与其余测试并行会在 2 核 runner 上抢 CPU 导致等待超时（实测 6/12 失败）。
# 所有场景函数名以 scenario_ 开头，--skip 不会误伤（已 grep 验证）。
#
# 场景数**必须现场计算、且由 cargo 自己给出**：不许写死，也不许用 grep 数。
# 本轮在这里连错两次（按 `^async fn scenario_` 数得 30、按测试注解数得 29，真值 28），
# 原因见本层下方 `--list` 处的注释。说谎的计数比没有计数更糟——而「看起来在现场计算」
# 的计数最容易骗人，因为它形式上是对的。
E2E_MAIN_DIR="$HOST_DIR/crates/nyanyabot/tests/e2e_full"
E2E_MAIN="$E2E_MAIN_DIR/main.rs"
if [[ ! -d "$E2E_MAIN_DIR" ]]; then
    log "警告：未找到 ${E2E_MAIN_DIR}，e2e 层将无从运行"
fi
cd "$HOST_DIR"
set +e
TEST_OUTPUT=$("$CARGO" test --workspace -- --skip scenario_)
TEST_STATUS=$?
set -e
echo "$TEST_OUTPUT" | grep -E "^test result|Running tests/" || true
PASSED=$(echo "$TEST_OUTPUT" | grep -E "^test result" | awk -F'[ ;]' '{p+=$4} END{print p+0}')
FAILED_TOTAL=$(echo "$TEST_OUTPUT" | grep -E "^test result" | awk -F'[ ;]' '{f+=$6} END{print f+0}')
[[ $TEST_STATUS -eq 0 ]] || fail "宿主测试退出码非零（${TEST_STATUS}）"
[[ $FAILED_TOTAL -eq 0 ]] || fail "宿主测试有 $FAILED_TOTAL 个失败"
log "宿主全部通过：$PASSED 个测试（含集成 e2e）"

# ---------- 第 3.5 层：生产环境黑盒 E2E（tests/e2e_full） ----------
# 真实进程全链路：宿主 + Connect + 插件二进制 + FakeIM 模拟器。
# 串行锁内部保证（约 35-60s）；PG 落库场景读 $NYANYABOT_TEST_DATABASE_URI，
# 不可达时优雅跳过（CI 有 Postgres service 时真跑）。
log "── [3.5/4] 生产环境黑盒 E2E（e2e_full）"
# 预热构建全部场景二进制——**关键**：场景内 ensure_bin/ensure_external_bin
# 的冷编译会同步阻塞异步 runtime（cargo build 数十秒），且逐场景重复编译
# 直接吃光等待预算（ubuntu 实测 4 场景 45s 超时）。这里一次构建完，
# 场景内就秒过。
if [[ -n "$CONNECT_DIR" ]]; then
    "$CARGO" build --manifest-path "$CONNECT_DIR/Cargo.toml" --bin nyanyabot-connect 2>&1 | tail -2 || true
fi
cd "$HOST_DIR"
"$CARGO" build -p nyanyabot -p nyanyabot-plugin-echo     -p nyanyabot-plugin-configdump -p nyanyabot-plugin-e2eprobe -p nyanyabot-plugin-e2efull 2>&1 | tail -2 || true
# 场景数**必须由 cargo 自己列**，不能 grep。本轮在这里连错两次，都是 grep 的结构性缺陷：
#   ① 数 `^async fn scenario_` 得 30 —— 多算了 scenario_*.rs 里两个**无注解的内部 helper**
#      （scenario_reversews_pump / scenario_body，main.rs 并不调用它们）
#   ② 数测试注解得 29 —— 多算了 rig.rs:28 **文档注释里**那句「专用于 main.rs 的
#      `#[tokio::test]` 入口」
# 讽刺的是那句注释本身就在警告「别在场景清单里误判」。--list 走的是编译后的真实测试
# 表，对注释、命名前缀、cfg 屏蔽一律免疫；二进制此处已预热，代价只有几秒。
# 真值实测 28，与随后 `test result: ok. 28 passed` 逐一对齐。
SCENARIO_COUNT=$("$CARGO" test -p nyanyabot --test e2e_full -- --list 2>/dev/null | grep -c ': test$')
log "  e2e_full 场景数（cargo --list 权威口径）：$SCENARIO_COUNT"
[[ $SCENARIO_COUNT -gt 0 ]] || fail "e2e_full 场景数为 0：要么测试文件丢失，要么 --list 输出格式变了导致计数失效"
# Connect 缺失时跳过依赖 nyanyabot-connect 二进制的 2 个场景；其余场景都不依赖
# Connect。**这里刻意不写「其余 N 个」**——场景数一直在涨（19→25→28），写死的数字
# 必然变成假话；需要精确数就用上面现场算出的 $SCENARIO_COUNT 减去 2。
E2E_SKIP=()
if [[ -z "$CONNECT_DIR" ]]; then
    E2E_SKIP+=(--skip scenario_connect_noise_full_chain --skip scenario_lifecycle_heartbeat_timeout)
fi

# ---- 残留进程基线（第 3.5 层跑之前采集，跑完比对差值）----
# 为什么只数 ppid==1：插件的 argv[0] 是相对路径 `plugins/nyanyabot-plugin-*`，
# 不含 target/debug/，用 `grep target/debug/nyanyabot` 会**结构性扫不到插件**
# （本仓库曾因此误报过一次「零残留」）。
# 为什么用差值而不是绝对值：开发机可能积压上千个历史孤儿（实测曾 1835 个 / RSS 4.9GB），
# 绝对值毫无信号；只有本次运行新增的才说明 teardown 有问题。
# 历史背景：host.stop() 曾只回收宿主、插件被 reparent 到 launchd，
# 每跑一次全套滞留约 900MB；已靠 ManagedProc 的 process_group(0)+组杀修复。
count_orphans() {
    ps -Ao pid=,ppid=,comm= 2>/dev/null | awk '$2 == 1 && $3 ~ /nyanyabot/' | wc -l | tr -d ' '
}
ORPHANS_BEFORE=$(count_orphans)
set +e
# --test-threads=1：libtest 并发会同时拉起等量于场景数的宿主+插件进程（即使场景体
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
[[ $E2E_STATUS -eq 0 ]] || fail "e2e_full 退出码非零（${E2E_STATUS}）——输出尾部见上"
[[ $E2E_FAILED -eq 0 ]] || fail "e2e_full 有 $E2E_FAILED 个场景失败"
log "e2e_full 全部通过：$E2E_PASSED 个场景"
PASSED=$((PASSED + E2E_PASSED))

# ---- 残留进程门禁：e2e 场景必须把自己拉起的宿主/插件收干净 ----
# 判据只看增量，理由见上面基线处的注释。允许 E2E_LEAK_GATE=0 临时关闭
# （排查用），但默认开启——teardown 泄漏曾经每跑一次全套滞留约 900MB，
# 不能只靠人自觉。
ORPHANS_AFTER=$(count_orphans)
ORPHAN_DELTA=$((ORPHANS_AFTER - ORPHANS_BEFORE))
# 注意：变量必须写成 ${VAR} 花括号形式。macOS 自带 bash 3.2 在 `$VAR` 紧跟**多字节字符**
# （这里是全角括号「（」）时，会把该字符的首字节吞进变量名，配合 set -u 直接报
# unbound variable 并中断整个脚本——本仓库真实踩过，症状是 e2e 跑完后第 4 层静默不执行。
log "e2e 残留进程检查：跑前 ${ORPHANS_BEFORE} → 跑后 ${ORPHANS_AFTER}（净增 ${ORPHAN_DELTA}）"
if [[ $ORPHAN_DELTA -gt 0 && "${E2E_LEAK_GATE:-1}" == "1" ]]; then
    fail "e2e 泄漏了 $ORPHAN_DELTA 个孤儿进程（ppid==1）。检查 ManagedProc::stop 是否仍走 process_group(0)+组杀；若场景新增了自行 spawn 的进程，必须纳入 Rig/ManagedProc 生命周期。排查可用 scripts/check-orphan-procs.sh"
fi

# ---------- 第 4 层：Connect 侧测试 ----------
if [[ -n "$CONNECT_DIR" ]]; then
    log "── [4/4] Connect cargo test（单元 + dual_process_e2e）"
    cd "$CONNECT_DIR"
    # Connect 是宿主的 **path 依赖，但不是宿主 workspace 的 member**，所以宿主第 2 层的
    # `clippy --workspace --all-targets` 和 `cargo fmt --check` **都盖不到它**。本轮实测它身上
    # 有 8 个 clippy error（protocol.rs 常量断言、satori_translate 恒真比较、多处多余
    # clone/引用、session.rs 四处 useless vec），**没有任何自动门槛会拦下**，全靠人手工清零。
    # 故把它自己的门槛补在这里。
    log "  [4a] Connect cargo fmt --check"
    if ! "$CARGO" fmt --check 2>&1; then
        fail "Connect 格式检查未通过：请在 ${CONNECT_DIR} 内运行 cargo fmt"
    fi
    log "  [4b] Connect cargo clippy --all-targets（-D warnings）"
    # 用 --all-targets 而非 --lib --tests：后者**漏掉 [[bin]]**，Connect 的 main.rs（286 行）
    # 就完全不在 lint 范围内。实测 --all-targets 当前 0 error，故收紧到此口径。
    # （同理 [4c] 的 `cargo test` 不加过滤，已经会跑 bins —— 说明 bin 里的单元测试是可达的，
    #   「[[bin]] 结构上盖不到」是我记录了两轮的错误排除理由，只是 `--lib` 盖不到而已。）
    # 刻意不用 `if ! cmd | tail`：那样判断的是 tail 的状态（恒 0），门槛永远不会变红。
    # 本会话已两次被「管道吃掉退出码」坑到，这里显式落盘再取 $?。
    set +e
    "$CARGO" clippy --all-targets -- -D warnings >/tmp/ci-connect-clippy.log 2>&1
    CC_STATUS=$?
    set -e
    if [[ $CC_STATUS -ne 0 ]]; then
        tail -25 /tmp/ci-connect-clippy.log
        fail "Connect clippy 未过门槛：Connect 不在宿主 workspace 内，宿主 clippy 盖不到它，只有这里能拦"
    fi
    log "  [4c] Connect cargo test（单元 + dual_process_e2e）"
    set +e
    CT_OUTPUT=$("$CARGO" test 2>&1)
    CT_STATUS=$?
    set -e
    echo "$CT_OUTPUT" | grep -E "^test result" || true
    CT_PASSED=$(echo "$CT_OUTPUT" | grep -E "^test result" | awk -F'[ ;]' '{p+=$4} END{print p+0}')
    CT_FAILED=$(echo "$CT_OUTPUT" | grep -E "^test result" | awk -F'[ ;]' '{f+=$6} END{print f+0}')
    [[ $CT_STATUS -eq 0 ]] || fail "Connect 测试退出码非零（${CT_STATUS}）"
    [[ $CT_FAILED -eq 0 ]] || fail "Connect 测试有 $CT_FAILED 个失败"
    log "Connect 全部通过：$CT_PASSED 个测试"

    log "══════════════════════════════════════"
    log "总结：宿主 $PASSED + Connect $CT_PASSED = $((PASSED + CT_PASSED)) 个测试全部通过"
else
    log "══════════════════════════════════════"
    log "总结：宿主 $PASSED 个测试全部通过（Connect 未配置，已跳过）"
fi
