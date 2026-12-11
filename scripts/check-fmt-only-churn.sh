#!/usr/bin/env bash
# 找出「只有格式化、没有实质内容变化」的改动文件。
#
# 为什么需要它
# ------------
# 本仓库本来就是 `cargo fmt --all --check` 全绿的状态，所以**无法**从「格式是否规范」
# 反推「谁顺手跑了 workspace 级 cargo fmt」——跑完之后一切看起来都很规范。
# 换个口径就稳定可判：把 `git diff -w --ignore-blank-lines` 下**完全消失**的文件
# 认定为**纯空白/换行改动**，即格式化重排，而不是真实改动。
#
# 典型场景：补测任务只该动自己认领的文件的 #[cfg(test)] 块，却有代理顺手跑了
# `cargo fmt` ，把别人测试代码重排上百行，污染 diff、掩盖真实改动、制造冲突。
#
# 用法
# ----
#   scripts/check-fmt-only-churn.sh [BASE_REF]        # 默认 HEAD
#   FMT_CHURN_OK="a.rs b.rs" scripts/check-fmt-only-churn.sh   # 显式豁免
#
# 退出码：0 = 无纯格式化改动（或全部已豁免）；1 = 发现未豁免的纯格式化改动。
#
# 已知局限（不要高估它）
#   - 只改缩进/换行/空格才会被抓到；**重排 item 顺序**（rustfmt 的 reorder 类改动）
#     在 -w 下仍然存在，因此不会被判为纯格式化。
#   - 合法的空白修正（如清理行尾空格）也会被抓到，需走 FMT_CHURN_OK 显式豁免——
#     这是刻意的：让「顺手格式化」必须留下一次显式记录，而不是静默发生。

set -euo pipefail

BASE="${1:-HEAD}"
cd "$(dirname "$0")/.."

if ! git rev-parse --verify --quiet "$BASE" >/dev/null; then
    echo "FAIL: 基线引用不存在：$BASE" >&2
    exit 2
fi

mapfile_t() { git diff "$@" --name-only -- '*.rs' | sort -u; }

CHANGED=$(mapfile_t "$BASE" || true)
SUBSTANTIVE=$(mapfile_t -w --ignore-blank-lines "$BASE" || true)

PURE=$(comm -23 <(printf '%s\n' "$CHANGED") <(printf '%s\n' "$SUBSTANTIVE"))

# 已豁免的（显式声明过的顺手格式化）
if [[ -n "${FMT_CHURN_OK:-}" ]]; then
    OK_LIST=$(printf '%s\n' ${FMT_CHURN_OK} | sort -u)
    PURE=$(comm -23 <(printf '%s\n' "$PURE") <(printf '%s\n' "$OK_LIST"))
fi

if [[ -z "$(printf '%s' "$PURE" | tr -d '[:space:]')" ]]; then
    echo "OK: 相对 ${BASE} 没有「仅格式化」的 .rs 改动（所有改动都含实质内容变化）"
    exit 0
fi

echo "!!! 发现只有格式化、无实质内容变化的 .rs 改动（很可能是顺手跑了 workspace 级 cargo fmt）:"
printf '%s\n' "$PURE" | sed '/^$/d; s/^/    /'
echo "    处置：把这些文件恢复到基线（git checkout $BASE -- <文件>），"
echo "          只对自己认领的文件运行 rustfmt；若确属有意的大范围格式化，"
echo "          用 FMT_CHURN_OK=\"<文件列表>\" 显式豁免并在提交信息里说明理由。"
exit 1
