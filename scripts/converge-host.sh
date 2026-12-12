#!/usr/bin/env bash
# 宿主 crate（nyanyabot）测试铺量收口。
#
# 为什么要有这个脚本：第九轮之前我每次都是手敲五道门，手敲就会漏 —— 本会话已经因为
# 「漏了按包 -p」「漏了 manifest」「在变异窗口里采样」「拿 HEAD 比导致空转」各错过一次。
#
# 必须用 bash 跑（本环境默认 shell 是 zsh 5.9：不对未加引号的展开分词，
# `git diff -- $VAR` 会静默匹配 0 个文件，让「删除列=0」变成假结论）。
if [[ -z "${BASH_VERSION:-}" ]]; then
  echo "FATAL: 必须用 bash 运行。zsh 下分词与数组语义不同，门槛会静默失效。"
  exit 2
fi
set -uo pipefail

# 基线必须显式给：拿 HEAD 比会在「改动已 commit」后退化成自我比对（verify-prod-untouched
# 的同类缺陷已于 27f47e1 修复，这里同样要求显式基线）。
BASE="${BASE:-}"
if [[ -z "$BASE" ]]; then
  echo "FATAL: 必须指定基线，例如 BASE=5aaa33e $0"
  echo "       没有基线的「删除列=0」不成立 —— 它可能只是「改动已进 HEAD」。"
  exit 2
fi

WT=${WT:-/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt}
cd "$WT" || { echo "FATAL: 无法进入 $WT"; exit 2; }

# 目标文件与测试过滤，用数组传，避免字符串分词陷阱
FILES=(${TARGET_FILES:-crates/nyanyabot/src/pluginhost/process.rs})
# 过滤词必须跟着目标文件走 —— 第十轮实测教训：我换 TARGET_FILES 却忘了换 FILTER，
# 于是①静态口径=71 与②cargo passed=56（那是上一轮 process.rs 的模块）对不上。
# 「能靠环境变量覆盖」不是保险，「默认就从目标文件推导」才是。FILTER 仍可显式覆盖。
_derive_filter(){
  local p="$1"
  p="${p#crates/}"; p="${p#*/src/}"; p="${p%.rs}"
  case "$(basename "$p")" in mod|main) p="$(dirname "$p")";; esac
  printf '%s' "$p" | sed 's|/|::|g'
}
FILTER=${FILTER:-$(_derive_filter "${FILES[0]}")}
# 守卫：推导退化（main.rs → "."、或空）时**必须停下来要人显式指定**，
# 否则过滤词匹配不到任何测试 → passed=0，若静态注解也=0 就会出现 0==0 的**假绿**。
if [[ -z "${FILTER// }" || "$FILTER" == "." || "$FILTER" == *".. "* ]]; then
  echo "FATAL: 无法从 ${FILES[0]} 推导出可靠的模块过滤词（得到「${FILTER}」）。"
  echo "       请显式指定，例如 FILTER=protocol::milky::translate $0"
  exit 2
fi
RUNS=${RUNS:-3}
LOGDIR=${LOGDIR:-"$WT/../testkit/logs"}
mkdir -p "$LOGDIR"

FAIL=0
SKIPPED=""
TOTAL_ANNOT=0
step(){ echo; echo "───── $1 ─────"; }
note(){ echo "      $1"; }

fp(){ for f in "${FILES[@]}"; do shasum -a 256 "$f"; done; }
# 全仓改动文件的指纹（第九轮实测教训：verify-prod-untouched 扫的是**所有** src 文件，
# 若只给目标文件做防抖，另一个并行写入者会让第⑤门出现**撕裂读 RC=1**，被误判成本轮失败）
fp_all_changed(){ git diff --name-only "$BASE" -- '*.rs' | while IFS= read -r f; do [[ -f "$f" ]] && shasum -a 256 "$f"; done; }

step "⓪ 前置"
echo "      基线=${BASE}  HEAD=$(git rev-parse --short HEAD)  目标文件数=${#FILES[@]}"
echo "      过滤词=${FILTER} （从 ${FILES[0]} 推导；FILTER= 可覆盖）"
df -m "$WT" | awk 'NR==2 {printf "      可用 %d MiB\n", $4}'
MISSING=0
for f in "${FILES[@]}"; do [[ -f "$f" ]] || { echo "    ✗ 文件不存在: $f"; MISSING=1; }; done
[[ $MISSING -eq 1 ]] && { echo "    ✗ 目标文件缺失 ⇒ 后面全部无意义"; exit 2; }

PRE=$(fp)
PRE_ALL=$(fp_all_changed)   # 全仓快照必须在**开头**取，否则第⑨步是跟自己比
note "跑前指纹:"; echo "$PRE" | awk '{print "        " substr($1,1,16) " " $2}'

step "① 逐文件静态注解数（基数先摆出来）"
for f in "${FILES[@]}"; do
  n=$(grep -c '#\[test\]\|#\[tokio::test' "$f")
  TOTAL_ANNOT=$((TOTAL_ANNOT+n))
  printf "    %-56s 注解=%s\n" "$(basename "$f")" "$n"
done
echo "      合计注解 ${TOTAL_ANNOT}（这是「应该跑多少条」的独立口径）"

step "② cargo test 跑 ${RUNS} 次（同一次改动结果必须一致）"
for i in $(seq 1 "$RUNS"); do
  cargo test -p nyanyabot --lib "$FILTER" > "$LOGDIR/host-lib-$i.log" 2>&1
  rc=$?
  line=$(grep '^test result' "$LOGDIR/host-lib-$i.log" | tail -1)
  printf "      第 %s 次 rc=%s  %s\n" "$i" "$rc" "$line"
  if [[ $rc -ne 0 ]]; then
    echo "    ✗ 第 $i 次未通过 ⇒ 红测试必须保留原样交回，不许为绿灯抹事实"
    awk '/^failures:/{f=1;next} f&&/^    [a-z]/{print "        "$1}' "$LOGDIR/host-lib-$i.log" | sort -u | head -8
    FAIL=1
  fi
done
# 按**列名**取数，不按位置。上一版写 `s+=$5` 取 filtered，实际 $5 是 `passed;` 这个
# 带分号的词，数值恒为 0 —— 读数错位不会报错，只会安静地骗下一个我。
PASSED=$(awk '/^test result:/{for(i=1;i<=NF;i++) if($i ~ /^passed/) s+=$(i-1)} END{print s+0}' "$LOGDIR/host-lib-1.log")
FILTERED=$(awk '/^test result:/{for(i=1;i<=NF;i++) if($i == "filtered") s+=$(i-1)} END{print s+0}' "$LOGDIR/host-lib-1.log")
note "第 1 次 passed=${PASSED} filtered=${FILTERED} ；静态注解=${TOTAL_ANNOT}"
if [[ "$PASSED" == "$TOTAL_ANNOT" ]]; then
  echo "    ✓ 对账一致：cargo 通过数 == 目标文件静态注解数"
else
  echo "    ⓘ 两数不等（常见原因：过滤范围小于目标文件所在编译单元，或全 lib 与局部之差）"
  note "于是再核一次全 lib 口径，避免把「口径不同」误判成「有孤儿测试」"
fi

step "③ 全 lib 对账（防孤儿测试：写了但没进编译单元）"
cargo test -p nyanyabot --lib > "$LOGDIR/host-lib-all.log" 2>&1
rc=$?
grep '^test result' "$LOGDIR/host-lib-all.log" | tail -1 | sed 's/^/      /'
ALL_LIST=$(cargo test -p nyanyabot --lib -- --list 2>/dev/null | grep -c ': test$')
ALL_PASS=$(awk '/^test result:/{s+=$4} END{print s+0}' "$LOGDIR/host-lib-all.log")
ALL_FAIL=$(awk '/^test result:/{s+=$6} END{print s+0}' "$LOGDIR/host-lib-all.log")
printf "      --list=%s  passed=%s  failed=%s  rc=%s\n" "$ALL_LIST" "$ALL_PASS" "$ALL_FAIL" "$rc"
if [[ "$ALL_LIST" == "$ALL_PASS" && "$ALL_FAIL" == 0 ]]; then
  echo "    ✓ 全 lib：列出的测试数 == 通过数，且无失败 ⇒ 没有孤儿、没有红"
else
  echo "    ✗ 全 lib 对账不符或有失败 ⇒ 必须查明后才能 commit"; FAIL=1
fi

step "④ clippy --all-targets -D warnings"
cargo clippy -p nyanyabot --all-targets -- -D warnings > "$LOGDIR/host-clippy.log" 2>&1
if [[ $? -ne 0 ]]; then echo "    ✗ clippy 未过"; tail -10 "$LOGDIR/host-clippy.log" | sed 's/^/      /'; FAIL=1
else echo "    ✓ RC=0"; fi

step "⑤ 零生产码改动（以显式基线 ${BASE} 比对）"
python3 scripts/verify-prod-untouched.py "$PWD" "$BASE" > "$LOGDIR/host-prod.log" 2>&1
prc=$?
NCHK=$(grep -oE '已核对 [0-9]+' "$LOGDIR/host-prod.log" | grep -oE '[0-9]+' | head -1); NCHK=${NCHK:-0}
if [[ $prc -eq 3 ]]; then
  echo "    ⓘ SKIPPED：相对基线核到 0 个文件 ⇒ 不构成通过证据"; SKIPPED="$SKIPPED ⑤prod-untouched"
elif [[ $prc -ne 0 ]]; then
  # 区分三种情况：真改了生产码 / 撕裂读（并行写入者）/ 其他。
  # 判据：报错里列出的文件是否全都在本次目标文件之外。
  REPORTED=$(grep -oE '[A-Za-z0-9_./-]+\.rs' "$LOGDIR/host-prod.log" | sort -u)
  OUTSIDE=""; INSIDE=""
  for rf in $REPORTED; do
    hit=0
    for tf in "${FILES[@]}"; do
      [[ "$tf" == *"$rf"* || "$rf" == *"$tf"* ]] && hit=1
    done
    if [[ $hit -eq 1 ]]; then INSIDE="$INSIDE $rf"; else OUTSIDE="$OUTSIDE $rf"; fi
  done
  if [[ -n "${INSIDE// }" ]]; then
    echo "    ✗ 生产码改动发生在**本轮目标文件内**：$INSIDE"
    tail -6 "$LOGDIR/host-prod.log" | sed 's/^/      /'; FAIL=1
  elif [[ -n "${OUTSIDE// }" ]]; then
    echo "    ⓘ 第⑤门报的文件**全在本次目标之外**:$OUTSIDE"
    echo "      两种可能：①那是尚未提交的并行工作（合法，先 commit 它再回来收本轮）"
    echo "              ②撕裂读（对方正在写）—— 第十轮 23:07 实测过这种"
    note "两种情况都**不算本轮失败**，但本轮不得宣告通过"
    SKIPPED="$SKIPPED ⑤prod-untouched(目标外文件)"
  else
    echo "    ✗ 生产码改动且无法归因（报错里没有文件名）"
    tail -6 "$LOGDIR/host-prod.log" | sed 's/^/      /'; FAIL=1
  fi
else
  echo "    ✓ 已核对 $NCHK 个文件，剥离 cfg(test) 后与基线逐字节一致"
  note "注意基数：$NCHK 必须等于本次真正改动的 src 文件数，别把 0 当通过"
fi

step "⑥ numstat（删除列必须为 0；判定作用域 = 本轮目标文件）"
# 第三次同类修正（⑤撕裂读、⑨只盯目标、⑥全仓口径）：闸门按全仓读数、结论却按单轮归因。
# 第十一轮实测：并行 agent 正在重构 scripts/verify-snapshot-untouched.py（+89/-42，
# python 重构有删除是合法的），被本门算成本轮违规 ⇒ 两路验收一起**假失败**。
IN_NUMSTAT=$(git diff --numstat "$BASE" -- "${FILES[@]}")
ALL_NUMSTAT=$(git diff --numstat "$BASE")
BAD_IN=$(printf '%s\n' "$IN_NUMSTAT" | awk -F'\t' '$2 != 0 && $1 != "-" {print "    ✗ 目标文件有删除行: " $3 " +" $1 " -" $2}')
BAD_OUT=$(printf '%s\n' "$ALL_NUMSTAT" | awk -F'\t' -v tgt="$IN_NUMSTAT" '
  BEGIN { n = split(tgt, L, "\n"); for (i = 1; i <= n; i++) { split(L[i], C, "\t"); T[C[3]] = 1 } }
  $2 != 0 && $1 != "-" && !($3 in T) { print "    ⓘ 目标之外有删除行（并行工作，不判本轮失败）: " $3 " +" $1 " -" $2 }')
printf '%s\n' "$IN_NUMSTAT" | awk -v base="$BASE" '{a += $1} END {printf "    基线=%s 目标文件数=%d 目标新增=%d\n", base, NR, a+0}'
if [[ -n "$BAD_IN" ]]; then
  printf '%s\n' "$BAD_IN"
  echo "    ⇒ 判失败：本会话约束是目标文件纯追加"
  FAIL=1
else
  echo "    ✓ 目标文件删除列全 0 ⇒ 本轮确为纯追加（生产码零改动的机械证明）"
fi
if [[ -n "$BAD_OUT" ]]; then
  printf '%s\n' "$BAD_OUT"
  SKIPPED="$SKIPPED ⑥全仓口径(存在目标外删除)"
fi
git diff --shortstat "$BASE" | sed 's/^/      全仓口径（仅供参考，不作判定）: /'

step "⑦ manifest 核查（零改动脚本看不见 Cargo.toml）"
MANI=$(git status --porcelain -- '*Cargo.toml'; git diff --name-only "$BASE" -- '*Cargo.toml')
if [[ -z "${MANI// }" ]]; then echo "    ✓ 无 Cargo.toml 改动"
else
  echo "    ⓘ manifest 改动（须仅 [dev-dependencies] 测试特性）："; echo "$MANI" | sed 's/^/      - /'
  if git diff "$BASE" -- '*Cargo.toml' | grep -qE '^-[^-]'; then
    echo "    ✗ manifest 有删除行 = 动了既有依赖声明"; FAIL=1
  fi
fi

step "⑧ 格式与第 0 层机检"
cargo fmt --all --check > "$LOGDIR/host-fmt.log" 2>&1
if [[ $? -ne 0 ]]; then
  echo "    ✗ cargo fmt --check 有差异（CI 第 1 层会红）"
  grep "^Diff in" "$LOGDIR/host-fmt.log" | sed 's|.*/crates/|      crates/|' | sort -u | head -5
  FAIL=1
else echo "    ✓ cargo fmt --all --check RC=0"; fi
python3 scripts/check-orphan-rs.py crates/nyanyabot > "$LOGDIR/host-orphan.log" 2>&1
if [[ $? -ne 0 ]]; then echo "    ✗ 孤儿检测未过"; tail -3 "$LOGDIR/host-orphan.log" | sed 's/^/      /'; FAIL=1
else tail -1 "$LOGDIR/host-orphan.log" | sed 's/^/    ✓ /'; fi
python3 scripts/check-test-discipline.py "$BASE" > "$LOGDIR/host-disc.log" 2>&1
grep -E '新增测试|可疑|没有新增' "$LOGDIR/host-disc.log" | tail -2 | sed 's/^/      /'

step "⑨ 防抖：验证期间源码必须未被改动（含目标之外的并行写入者）"
POST=$(fp)
POST_ALL=$(fp_all_changed)
if [[ "$PRE" != "$POST" ]]; then
  echo "    ✗ 本轮目标文件在验证期间被改动 ⇒ 结果作废"
  diff <(echo "$PRE") <(echo "$POST") | sed 's/^/      /'
  FAIL=1
fi
if [[ "$PRE_ALL" != "$POST_ALL" ]]; then
  echo "    ⓘ 目标之外的文件在验证期间也有改动（并行写入者）⇒ 本轮可继续，但"
  echo "      第③⑤⑥类**全仓口径**的结论只对该快照有效，不能推广为「整个仓库已验收」"
  diff <(echo "$PRE_ALL") <(echo "$POST_ALL") | awk '{print "      " $0}' | head -6
  SKIPPED="$SKIPPED ⑨全仓快照（存在并行写入）"
fi
[[ "$PRE" == "$POST" ]] && echo "    ✓ 目标文件跑前/跑后指纹一致 ⇒ 上述绿灯对应当前状态"

echo; echo "════════════════════════════"
[[ -n "$SKIPPED" ]] && echo "本次未真正执行的检查：$SKIPPED"
if [[ $FAIL -eq 0 ]]; then
  echo "VERDICT: OK 宿主收口全绿（基线 ${BASE}，全 lib ${ALL_PASS} 测，删除列 0）"
else
  echo "VERDICT: 有失败项 ⇒ 不要 commit"
fi
exit $FAIL
