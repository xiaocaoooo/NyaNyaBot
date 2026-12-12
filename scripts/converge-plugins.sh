#!/usr/bin/env bash
# 插件 crate 铺量收口（第七轮起复用）。
#
# 三条血的教训，都写成了守卫，别删：
#   ① 仓库根 Cargo.toml 有 default-members=["crates/nyanyabot"] ⇒ 裸 cargo test 只跑主 crate，
#      六个插件 crate 与 xtask 一个都不执行，输出却像"全部通过"。所以这里一律按包 -p。
#   ② verify-prod-untouched.py 只比对 */src/*，**看不见 Cargo.toml** ⇒ manifest 改动必须单独核查。
#   ③ e2e 的 ensure_bin 只在二进制缺失时才 build ⇒ 替身源码改了但不重建，34 场景绿灯验的是旧产物。
#      所以 e2e 前强制重建 + 校验产物 mtime >= 源码 mtime，并做跑前/跑后源码指纹比对。
#
# 必须用 bash 跑：本环境的默认 shell 是 zsh 5.9，它**不对未加引号的参数展开做分词**，
# `git diff -- $VAR` 会静默匹配 0 个文件并让「删除列合计=0」这类门槛假绿（已实测复现）。
if [[ -z "${BASH_VERSION:-}" ]]; then
  echo "FATAL: 必须用 bash 运行（当前不是 bash）。zsh 下数组与分词语义不同，门槛会静默失效。"
  exit 2
fi
set -uo pipefail

WT=${WT:-/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt}
cd "$WT" || { echo "FATAL: 无法进入 $WT"; exit 2; }
CN=${CONNECT_DIR:-"$(cd "$WT/.." && pwd)/NyanyaBotConnect"}
LOGDIR=${LOGDIR:-"$WT/.."/testkit/logs}
mkdir -p "$LOGDIR"

CRATES=(nyanyabot-plugin-echo nyanyabot-plugin-cron nyanyabot-plugin-configdump
        nyanyabot-plugin-builtin-status nyanyabot-plugin-e2efull nyanyabot-plugin-e2eprobe)
DOUBLES=(nyanyabot-plugin-e2efull nyanyabot-plugin-e2eprobe)

FAIL=0
SKIPPED=""
TOTAL_ANNOT=0
TOTAL_PASSED=0
step(){ echo; echo "───── $1 ─────"; }
note(){ echo "      $1"; }

# 跑前指纹：验证期间源码若被改动，本轮所有绿灯一律作废
fp_all(){ for c in "${CRATES[@]}"; do shasum -a 256 "$c/src/main.rs" 2>/dev/null || shasum -a 256 "crates/$c/src/main.rs"; done; }
PRE=$(fp_all)

step "⓪ 前置：仓库与磁盘"
df -m "$WT" | awk 'NR==2 {printf "      可用 %d MiB\n", $4}'
git rev-parse --short HEAD | sed 's/^/      HEAD /'

step "① 逐包 cargo test（必须 -p）＋ 每包「通过数 == 静态注解数」对账"
for c in "${CRATES[@]}"; do
  d="crates/$c"
  n=$(grep -rc '#\[test\]\|#\[tokio::test' "$d/src" --include='*.rs' 2>/dev/null | awk -F: '{s+=$2} END{print s+0}')
  cargo test -p "$c" > "$LOGDIR/t-$c.log" 2>&1; rc=$?
  p=$(awk '/^test result:/{s+=$4} END{print s+0}' "$LOGDIR/t-$c.log")
  f=$(awk '/^test result:/{s+=$6} END{print s+0}' "$LOGDIR/t-$c.log")
  TOTAL_ANNOT=$((TOTAL_ANNOT+n)); TOTAL_PASSED=$((TOTAL_PASSED+p))
  if [[ $rc -ne 0 || $f -ne 0 || "$p" != "$n" ]]; then
    echo "    ✗ $c rc=$rc passed=$p failed=$f 注解=$n"
    [[ $rc -ne 0 ]] && note "  ↑ 测试未通过"
    [[ $f -ne 0 ]] && note "  ↑ 有失败用例"
    [[ "$p" != "$n" ]] && note "  ↑ 对账不符：有测试没进编译单元（孤儿），或注解口径有误"
    FAIL=1
  else
    printf "    ✓ %-34s passed=%-3s 注解=%-3s\n" "$c" "$p" "$n"
  fi
done
echo "      合计：通过 $TOTAL_PASSED / 注解 $TOTAL_ANNOT"
[[ "$TOTAL_PASSED" == "$TOTAL_ANNOT" ]] || { echo "    ✗ 总数对账不符"; FAIL=1; }

step "② 六包 clippy --all-targets -D warnings"
args=(); for c in "${CRATES[@]}"; do args+=(-p "$c"); done
cargo clippy "${args[@]}" --all-targets -- -D warnings > "$LOGDIR/clippy.log" 2>&1
if [[ $? -ne 0 ]]; then echo "    ✗ clippy 未过"; tail -8 "$LOGDIR/clippy.log" | sed 's/^/      /'; FAIL=1
else echo "    ✓ RC=0"; fi

step "③ 零生产码改动（逐字节比对 src）"
# 该 python 工具硬比 HEAD（只接受仓库路径参数）。工作区一旦 commit 就无差异可比 ⇒
# 它会打印「已核对 0 个文件 … OK」。**0 个文件的 OK 不是通过，是没检查**，
# 所以这里绝不把这种情况打成 ✓，只登记为 SKIPPED 并在 VERDICT 里显式念出来。
python3 scripts/verify-prod-untouched.py "$PWD" > "$LOGDIR/prod.log" 2>&1
prc=$?
NCHK=$(grep -oE '已核对 [0-9]+' "$LOGDIR/prod.log" | grep -oE '[0-9]+' | head -1)
NCHK=${NCHK:-0}
if [[ $prc -ne 0 ]]; then
  echo "    ✗ 生产码有改动"; tail -6 "$LOGDIR/prod.log" | sed 's/^/      /'; FAIL=1
elif [[ "$NCHK" == 0 ]]; then
  echo "    ⓘ SKIPPED：比对到 0 个文件（工作区相对 HEAD 干净 ⇒ 改动已 commit）"
  note "本步只应在 commit 之前跑；本会话第七轮已在 commit 前实测 6 文件 RC=0。"
  note "若要以已提交状态复核，请用 HEAD~1 作为基线（见 ⑤ 的 DIFFBASE 做法）。"
  SKIPPED="$SKIPPED ③prod-untouched"
else
  echo "    ✓ 已比对 $NCHK 个文件，逐字节一致"; 
  if grep -q "不计入生产码比对" "$LOGDIR/prod.log"; then
    note "⚠ 存在被豁免比对的文件 ⇒ 该文件唯一防越界证据是 ⑦⑧ 的重建与 e2e 回归，不得跳过"
  fi
fi

step "④ manifest 核查（脚本看不见 Cargo.toml）"
MANI=$(git status --porcelain -- '*Cargo.toml' | awk '{print $2}')
if [[ -z "$MANI" ]]; then
  echo "    ✓ 无 Cargo.toml 改动"
else
  echo "    ⓘ manifest 改动（须仅涉及 [dev-dependencies] 测试特性）："
  echo "$MANI" | sed 's/^/      - /'
  git diff -- '*Cargo.toml' | grep -E '^[-+][^-+]' | sed 's/^/        /'
  if git diff -- '*Cargo.toml' | grep -qE '^-[^-]'; then
    echo "    ✗ manifest 有删除行 = 动了既有依赖声明，超出零改动授权"; FAIL=1
  fi
fi

step "⑤ numstat 分类（生产码删除必须 0，且必须报告基数）"
# 基数与结论必须并排打印：zsh 下 `git diff -- $VAR` 不分词会静默匹配 0 个文件，
# 于是「删除列合计=0」和「VERDICT: OK」同时出现 —— 那是没检查，不是干净。
# 工作区已 commit 时改用 HEAD~1 作基线，保证这一步永远有真实基数。
WT_DIRTY=$(git diff --name-only -- crates | wc -l | tr -d ' ')
if [[ "$WT_DIRTY" == 0 ]]; then DIFFBASE=HEAD~1; else DIFFBASE=HEAD; fi
FILES=$(git diff --name-only "$DIFFBASE" -- crates | wc -l | tr -d ' ')
echo "      比对基线=${DIFFBASE}（工作区相对 HEAD 的改动文件数=${WT_DIRTY}）"
git diff "$DIFFBASE" --numstat -- crates/ | awk -v nf="$FILES" '
  { add += $1 }
  $2 != 0 { if ($3 ~ /\/tests\//) { fx += $2; print "    ⓘ 夹具删除: " $3 " -" $2 } else { print "    ✗ 生产码删除: " $3 " -" $2; bad=1 } }
  END {
    printf "    改动文件数=%s 新增行=%s\n", nf, add+0
    if (bad) print "    ⇒ 判失败"; else print "    ✓ 生产码删除 0"
  }'
if [[ "$FILES" == 0 ]]; then
  echo "    ✗ 基数为 0：既可能 pathspec 失效（zsh 分词），也可能基线选错 —— 没有基数的「0」不算通过"
  FAIL=1
fi
git diff "$DIFFBASE" --shortstat -- crates/ | sed 's/^/      /'

step "⑥ 第 0 层机检（孤儿 .rs + 纯格式化扰动 + bash 多字节）"
python3 scripts/check-orphan-rs.py crates/nyanyabot "${CRATES[@]/#/crates/}" > "$LOGDIR/orphan.log" 2>&1
if [[ $? -ne 0 ]]; then echo "    ✗ 孤儿检测未过"; tail -4 "$LOGDIR/orphan.log" | sed 's/^/      /'; FAIL=1
else tail -1 "$LOGDIR/orphan.log" | sed 's/^/    ✓ /'; fi
bash scripts/check-fmt-only-churn.sh HEAD > "$LOGDIR/fmt.log" 2>&1
if [[ $? -ne 0 ]]; then echo "    ✗ 存在纯格式化改动"; FAIL=1; else echo "    ✓ 无顺手格式化扰动"; fi
# check-bash-multibyte.py 必须显式传文件：不给参数会退化成扫 '.'，读不了还被计成隐患。
if [[ -f scripts/check-bash-multibyte.py ]]; then
  # 把自己也扫进来：scripts/ 之外的脚本不在仓库检查范围内，
  # 本脚本 2026-12-09 就因 `$DIFFBASE（` 全角括号紧跟变量而炸过（bash 把多字节吞进变量名）。
  SELF="${BASH_SOURCE[0]}"
  SHS="$(ls scripts/*.sh 2>/dev/null) $SELF"
  SHS=$(echo "$SHS" | tr '\n' ' ' | xargs)
  if [[ -z "${SHS// }" ]]; then
    echo "    ⓘ SKIPPED：scripts/ 下没有 .sh 文件可查"; SKIPPED="$SKIPPED ⑥multibyte"
  else
    # shellcheck disable=SC2086
    python3 scripts/check-bash-multibyte.py $SHS > "$LOGDIR/mb.log" 2>&1
    if [[ $? -ne 0 ]]; then echo "    ✗ bash 多字节隐患（已传 $(echo "$SHS" | wc -w | tr -d ' ') 个文件）"; tail -3 "$LOGDIR/mb.log" | sed 's/^/      /'; FAIL=1
    else echo "    ✓ bash 多字节 OK（$(echo "$SHS" | wc -w | tr -d ' ') 个 .sh）"; fi
  fi
fi

step "⑦ 替身重建 + 产物新鲜度（不重建则 e2e 绿灯可能验旧二进制）"
for c in "${DOUBLES[@]}"; do
  cargo build -p "$c" > "$LOGDIR/build-$c.log" 2>&1 || { echo "    ✗ $c 构建失败"; FAIL=1; }
  s=$(stat -f %m "crates/$c/src/main.rs"); b=$(stat -f %m "target/debug/$c" 2>/dev/null || echo 0)
  if [[ "$b" -ge "$s" ]]; then
    printf "    ✓ %-28s 产物 %s 不早于源码 %s\n" "$c" "$(date -r "$b" +%H:%M:%S)" "$(date -r "$s" +%H:%M:%S)"
  else
    printf "    ✗ %-28s 产物 %s 比源码 %s 旧 ⇒ e2e 绿灯无效\n" "$c" "$(date -r "$b" +%H:%M:%S)" "$(date -r "$s" +%H:%M:%S)"
    FAIL=1
  fi
done

step "⑧ e2e 全量回归（独自跑；先确认无并发）"
if [[ "${SKIP_E2E:-0}" == 1 ]]; then
  echo "    ⓘ SKIPPED：SKIP_E2E=1 —— 本轮未跑 34 场景回归"
  note "这只允许用于快速自检脚本本身；commit 前必须去掉该变量完整跑一次。"
  SKIPPED="$SKIPPED ⑧e2e"
else
RUNNING=$(ps -Ao comm | awk '$1 ~ /e2e_full/' | wc -l | tr -d ' ')
if [[ "$RUNNING" != 0 ]]; then echo "    ✗ 已有 e2e 在跑，拒绝并发（并发会因端口争用 + 固定 20s 预算造假红灯）"; FAIL=1
else
  note "并发检查：当前 e2e_full 进程数 = $RUNNING"
  CONNECT_DIR="$CN" cargo test -p nyanyabot --test e2e_full > "$LOGDIR/e2e.log" 2>&1
  rc=$?; grep '^test result' "$LOGDIR/e2e.log" | tail -1 | sed 's/^/      /'
  if [[ $rc -ne 0 ]]; then echo "    ✗ e2e 未通过"; FAIL=1; else echo "    ✓ e2e RC=0"; fi
  lp=$(cargo test -p nyanyabot --test e2e_full -- --list 2>/dev/null | grep -c ': test$')
  tp=$(awk '/^test result:/{s+=$4} END{print s}' "$LOGDIR/e2e.log")
  if [[ "$lp" == "$tp" && "$lp" != 0 ]]; then echo "    ✓ --list($lp) == test result($tp)"; else echo "    ✗ --list($lp) != test result($tp)"; FAIL=1; fi
fi
fi

step "⑨ 防抖：验证期间源码必须未被改动"
POST=$(fp_all)
if [[ "$PRE" == "$POST" ]]; then echo "    ✓ 跑前/跑后源码指纹一致 ⇒ 上述绿灯对应当前状态"
else echo "    ✗ 验证期间源码被改动 ⇒ 本轮结果作废，请静止后重跑"; FAIL=1; fi
echo "      当前指纹（交付方可用它核对「绿灯属于哪份代码」）："
echo "$POST" | sed 's#crates/##' | sed 's/^/        /'

step "⑩ 纪律扫描（报告项；命中须人工回读，0 命中不代表检查活着）"
python3 scripts/check-test-discipline.py HEAD > "$LOGDIR/disc.log" 2>&1
# 打印结论行本身（含「新增测试 N 个」的基数），而不是 tail -1 —— 上一版 tail -1 抓到的是提示语，
# 让人以为扫过了。基数为 0 时明确说明是「无新增可比」，不算通过。
grep -E '新增测试|没有新增|无可比' "$LOGDIR/disc.log" | tail -2 | sed 's/^/      /'
if grep -qE '新增测试 0 个' "$LOGDIR/disc.log"; then
  echo "    ⓘ 无新增测试可比（改动已 commit）⇒ 本步不构成通过证据"
  SKIPPED="$SKIPPED ⑩discipline"
fi

echo; echo "════════════════════════════"
if [[ -n "$SKIPPED" ]]; then echo "本次未真正执行的检查：$SKIPPED"; fi
if [[ $FAIL -eq 0 ]]; then
  echo "VERDICT: OK 插件铺量收口全绿（$TOTAL_PASSED 测 / 生产码删除 0 / manifest 零改动）"
  [[ -n "$SKIPPED" ]] && echo "        ⚠ 但上面列出的检查被跳过 —— 不等于它们通过了"
else
  echo "VERDICT: 有失败项，见上面 ✗（不要 commit）"
fi
exit $FAIL
