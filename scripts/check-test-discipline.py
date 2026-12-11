#!/usr/bin/env python3
"""扫描本次改动里**新增**的测试函数，报告四类「断言/时序纪律」可疑写法。

为什么是报告项而不是硬门槛
--------------------------
这是**启发式**：只看测试函数体本身，helper 里的等待、通过辅助函数间接做的断言都看不到。
把它接成 `fail` 的门禁会误报，而一个会误报的硬门槛，人们学会的是绕过它，不是写好测试。
所以本脚本默认只报告；命中项**必须人工回读**再判断。

四类可疑写法
------------
1. **零断言**：测试体里没有任何 `assert*!/expect/unwrap/panic!`。跑过了什么也没证明。
2. **仅弱断言**：整个测试只有 `is_ok()/is_err()/is_some()/is_empty()/is_object()/is_array()`
   这类谓词。它们对太多输入成立，锁不住行为。
   注意：`close()` 之后断言 `is_empty()` 是**精确后件**，属合法；所以这里只报「**只有**弱断言」
   的测试，供人工确认，而不是直接判错。
3. **断言之前固定 sleep**：`(tokio::)time::sleep` / `thread::sleep` 出现在第一个断言之前，
   且该行不含 `spawn`。这是「赌副作用已经发生」的 flaky 形态。
   **不算违规的**：sleep 位于被 spawn 的参与者内部（虚拟时钟下由 `start_paused` 推进）——
   那种写法是确定性的，本脚本用「行内是否含 spawn」做粗略区分，仍可能误报，需回读。
4. **`start_paused` 与真实时钟混用**：测试标了 `start_paused = true` 却同时出现
   `SystemTime` / `Instant::now` / `now_ms`。虚拟时钟管不到真实时钟，这类测试通常
   在赌真实时间流逝。

用法
----
    python3 scripts/check-test-discipline.py [<ref>]      # 默认 HEAD
输出
----
始终打印统计；**发现可疑项时以 1 退出**（便于将来确实要接门槛时直接复用），
并逐项给出 `文件::测试名`。判定权在人。

已知盲区（读结果前必看，别把「没报」当成「没问题」）
--------------------------------------------------
* **只扫带 `#[test]` / `#[tokio::test]` 注解的函数体**。e2e 的常见结构是「`main.rs` 里一个
  `#[tokio::test]` 入口 + 真正逻辑在 `scenario_*.rs` 的无注解 `pub async fn` 里」，
  那种**场景体不会被本脚本扫到**。所以黑盒场景的断言纪律要靠人工回读或 `--list` 覆盖率兜底。
* 只看测试函数体本身：通过 helper 做的等待与断言看不见（helper 里藏固定 sleep 会漏）。
* 「仅弱断言」按宏的数量比例判断，`close()` 之后 `assert!(x.is_empty())` 这类**精确后件**
  会被报出来，属预期——它是给人看的线索，不是判决。
"""

from __future__ import annotations

import re
import subprocess
import sys
import pathlib

BLOCK_SPLIT = re.compile(r"\n(?=[ \t]*#\[tokio::test\b|[ \t]*#\[test\])")
ATTR = re.compile(r"#\[(?:tokio::)?test\b")
# 断言的等价形态不止 assert!：e2e 夹具普遍用 anyhow 的 `ensure!(cond, "…")` 表达
# 「不满足就失败」，语义上就是带错误信息的 assert。初版只认 assert!/expect/unwrap，
# 会把一个含 25 条 ensure! 的黑盒场景**误报成「零断言」**——误报会冤枉写好测试的人，
# 比漏报更伤纪律的可信度。（发现自己工具的假阳性，来自拿它跑真实在途代码。）
ASSERTION = re.compile(
    r"assert[^\s(]*!\s*\(|\.expect(?:_err)?\s*\(|\.unwrap(?:_err)?\s*\("
    r"|\bpanic!\s*\(|\bunreachable!\s*\(|\bensure!\s*\("
)
# 弱谓词同样要覆盖 ensure!：`ensure!(x.is_ok(), "..")` 与 `assert!(x.is_ok())` 一样松。
#
# 2026-12-09 修正：原来把 `is_empty` 也当弱谓词，产生**假阳性**。
# 起因是插件 agent 写了一条正确契约测试：
#     assert!(d.exports.is_empty(), "不得导出方法：{:?}", d.exports);
#     assert!(d.crons.is_empty(), …);  assert!(d.dependencies.is_empty(), …);
# 被我的扫描器报成"只有弱断言"。**正向 is_empty() 断言的是具体期望值「必须为空」**，
# 而"这个组件不导出任何东西 / 不声明任何依赖"本身就是契约内容，与 `is_ok()`
# （丢掉 payload 只问成没成）根本不是一类。
# 真正弱的是**取反**形式：`assert!(!v.is_empty())` 只说"有东西"，不说有什么 —— 那才留得住
# 行为漂移。所以拆成两条判据：WEAK 不含 is_empty；WEAK_NONEMPTY 专抓取反的 is_empty。
WEAK = re.compile(
    r"(?:assert|ensure)!\s*\(\s*[^,;]{0,140}?\.\s*"
    r"(?:is_object|is_array|is_some|is_ok|is_err)\s*\(\s*\)\s*[,)]"
)
WEAK_NONEMPTY = re.compile(
    r"(?:assert|ensure)!\s*\(\s*!\s*[^,;]{0,140}?\.\s*is_empty\s*\(\s*\)\s*[,)]"
)
SLEEP = re.compile(r"(?:tokio::)?time::sleep|thread::sleep")
WALLCLOCK = re.compile(r"SystemTime|Instant::now|now_ms")


def changed_rs(ref: str) -> list[str]:
    out = subprocess.run(
        ["git", "diff", "--name-only", ref, "--", "*.rs"],
        capture_output=True, text=True,
    ).stdout.split()
    out += subprocess.run(
        ["git", "ls-files", "--others", "--exclude-standard", "--", "*.rs"],
        capture_output=True, text=True,
    ).stdout.split()
    return out


def main(argv: list[str]) -> int:
    ref = argv[1] if len(argv) > 1 else "HEAD"
    problems: list[str] = []
    scanned = 0

    for rel in changed_rs(ref):
        path = pathlib.Path(rel)
        if not path.is_file():
            continue
        text = path.read_text(encoding="utf-8", errors="replace")

        shown = subprocess.run(
            ["git", "show", f"{ref}:{rel}"], capture_output=True, text=True,
        )
        # 新增测试 = 名字不在基线文件里出现的 fn（基线取不到时视为全新文件）
        known = (
            set(re.findall(r"\bfn\s+([a-z0-9_]+)\s*\(", shown.stdout))
            if shown.returncode == 0 else set()
        )

        for block in BLOCK_SPLIT.split(text)[1:]:
            if not ATTR.match(block.lstrip()):
                continue
            m = re.search(r"\bfn\s+([a-z0-9_]+)", block)
            name = m.group(1) if m else "?"
            if name in known:
                continue
            scanned += 1
            tag = f"{path.name}::{name}"

            # 两类弱判据互斥（一条要求 `.is_ok()` 之类，一条要求 `!….is_empty()`），
            # 相加不会重复计数；正向 `is_empty()` 不计入弱断言（见 WEAK 上方注释）。
            n_assert = len(ASSERTION.findall(block))
            n_weak = len(WEAK.findall(block)) + len(WEAK_NONEMPTY.findall(block))
            if n_assert == 0:
                problems.append(f"{tag}  零断言（跑过了什么也没证明）")
            elif n_assert == n_weak:
                problems.append(f"{tag}  只有弱断言×{n_weak}（锁不住行为）")

            # 按**字符位置**而不是按行判断：一行式测试体（sleep 与 assert 同行）
            # 用行切片会漏 —— 金丝雀实测过这个假阴性。
            first_assert_idx = len(block)
            for am in re.finditer(r"assert[^\s(]*!|\.expect(?:_err)?\s*\(|\.unwrap(?:_err)?\s*\(", block):
                first_assert_idx = min(first_assert_idx, am.start())
            hit_sleep_before_assert = False
            for sm in SLEEP.finditer(block):
                if sm.start() >= first_assert_idx:
                    continue
                # 取该 sleep 所在的整行，判断它是否在被 spawn 的参与者内部
                line_start = block.rfind("\n", 0, sm.start()) + 1
                line_end = block.find("\n", sm.start())
                line = block[line_start:(line_end if line_end != -1 else len(block))]
                if "spawn" not in line:
                    hit_sleep_before_assert = True
                    break
            if hit_sleep_before_assert:
                problems.append(f"{tag}  断言之前固定 sleep（flaky 形态）")

            if "start_paused" in block and WALLCLOCK.search(block):
                problems.append(f"{tag}  start_paused 与真实时钟混用")

    if scanned == 0:
        # 被误用时（例如把文件列表当成 <ref> 传进来）`git diff <文件> -- *.rs` 会返回空，
        # 于是输出「新增 0 / 可疑 0」——**一个看起来完全像通过的结果**。
        # 空结果必须自己喊出来，不能让人靠肉眼看数字发现用错了。
        print(
            "    ⚠ 未发现任何新增测试 —— 这通常意味着**用法错了**（第一个位置参数是 git 基线"
            f"引用，当前按 '{ref}' 解析），不是「测试很干净」。\n"
            "      正确用法：python3 scripts/check-test-discipline.py [REF]   # REF 默认 HEAD\n"
            "      确认确实没有新增测试再忽略本提示。"
        )
        return 2

    for p in problems:
        print(f"    ⚠ {p}")
    print(
        f"    新增测试 {scanned} 个，可疑 {len(problems)} 项"
        "（启发式：只看测试函数体；命中项须人工回读，不要直接当判决）"
    )
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
