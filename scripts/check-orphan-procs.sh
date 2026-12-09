#!/usr/bin/env bash
# 残留进程**只读**统计：区分「本次运行泄漏」与「机器上的存量噪音」
#
# 为什么需要：`ps aux | grep nyanyabot` 这种写法在本机毫无信号——实测本机积压了
# 1700+ 个跨天的孤儿进程（最老 2 天 20 小时，约 4.2GB RSS），任何新泄漏都会被淹没。
# 更糟的是 BSD grep 不支持 `\|`，我用 `grep "a\|b"` 时曾得到一个荒谬数字，
# 差点当成结论（幸好用 awk 对照组复核）。所以：
#   ① 用 awk 匹配 comm，不用 grep 的交替语法
#   ② 按 **年龄** 分桶，新泄漏（<15 分钟）与历史存量分开看
#   ③ 按 **父进程** 区分：ppid==1 是父死子孤（真泄漏），ppid!=1 可能正在被测试管着
#   ④ 本脚本**绝不 kill 任何东西**——清理是人的决定，不是脚本的副作用
#
# 实测背景（2026-12-09）：本机曾积压 1830+ 个 nyanyabot 相关进程 / RSS 约 5.0 GB，
# 其中 15 分钟内新增 316 个，来源是 e2e 全套复跑：host.stop() 只回收宿主，
# 宿主名下的插件子进程被 reparent 到 launchd 后永久挂着。
#
# 用法：bash scripts/check-orphan-procs.sh [新泄漏阈值分钟数，默认 15]
#
# 状态说明（勿误信）：本脚本**尚未接入 ci-test.sh**，目前仅供人工/收口时调用。
# 接入前请先确认 e2e 的 Rig::teardown() 已回收插件子进程，否则每次 e2e 都会让它红。
# 退出码：0 = 阈值内无残留；1 = 有残留（收口脚本可据此判定 teardown 失败）

set -uo pipefail
THRESH_MIN="${1:-15}"

# etime 格式：[[DD-]hh:]mm:ss  → 换算成分钟
to_minutes() {
  local t="$1" d=0 h=0 m=0 s=0
  if [[ "$t" == *-* ]]; then d="${t%%-*}"; t="${t#*-}"; fi
  local IFS=:
  read -r -a parts <<< "$t"
  case ${#parts[@]} in
    3) h=${parts[0]}; m=${parts[1]}; s=${parts[2]} ;;
    2) m=${parts[0]}; s=${parts[1]} ;;
    1) s=${parts[0]} ;;
  esac
  echo $(( 10#${d}*1440 + 10#${h}*60 + 10#${m} + 10#${s}/60 ))
}

# 注意：macOS 自带 bash 3.2 **没有 mapfile/readarray**，必须用 while-read 收集，
# 否则脚本在这里直接炸（实测报 `mapfile: command not found`）。
ROWS=()
while IFS= read -r line; do
  [[ -n "$line" ]] && ROWS+=("$line")
done < <(ps -Ao pid=,ppid=,etime=,comm= | awk '$4 ~ /nyanyabot/ {print $1" "$2" "$3" "$4}')

total=${#ROWS[@]}
if [[ $total -eq 0 ]]; then
  echo "OK: 无 nyanyabot 相关进程"
  exit 0
fi

fresh_orphan=0; old_orphan=0; with_live_parent=0; rss_total=0
for r in "${ROWS[@]}"; do
  read -r pid ppid etime comm <<< "$r"
  mins=$(to_minutes "$etime")
  rss=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ' || echo 0)
  rss_total=$(( rss_total + ${rss:-0} ))
  if [[ "$ppid" -eq 1 ]]; then
    if [[ $mins -le $THRESH_MIN ]]; then
      fresh_orphan=$((fresh_orphan + 1))
      echo "  NEW-ORPHAN pid=$pid age=${mins}min $comm"
    else
      old_orphan=$((old_orphan + 1))
    fi
  else
    with_live_parent=$((with_live_parent + 1))
  fi
done

echo "──────── nyanyabot 进程统计（阈值 ${THRESH_MIN} 分钟）────────"
printf '  总数                 : %d\n' "$total"
printf '  本次新泄漏(ppid=1 且 <=%smin): %d   ← 收口判定看这个\n' "$THRESH_MIN" "$fresh_orphan"
printf '  历史存量(ppid=1，更老) : %d   ← 机器积压，与本次运行无关\n' "$old_orphan"
printf '  仍有活父进程          : %d   ← 可能是正在跑的测试，别动\n' "$with_live_parent"
printf '  RSS 合计             : %.0f MB\n' "$(echo "$rss_total / 1024" | bc -l)"
echo

if [[ $fresh_orphan -gt 0 ]]; then
  echo "VERDICT: FAIL —— 本次运行泄漏了 $fresh_orphan 个孤儿进程，teardown 未覆盖它们"
  echo "提示：宿主 stop() 只回收宿主；插件子进程需进程组 killpg 或父死自检才会退出。"
  exit 1
fi
echo "VERDICT: OK —— 本次运行无新孤儿（历史存量 $old_orphan 个属机器积压，需人工决定是否清理）"
