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
"""

from __future__ import annotations

import re
import subprocess
import sys
import pathlib

BLOCK_SPLIT = re.compile(r"\n(?=[ \t]*#\[tokio::test\b|[ \t]*#\[test\])")
ATTR = re.compile(r"#\[(?:tokio::)?test\b")
ASSERTION = re.compile(
    r"assert[^\s(]*!\s*\(|\.expect(?:_err)?\s*\(|\.unwrap(?:_err)?\s*\(|panic!\s*\("
)
WEAK = re.compile(
    r"assert!\s*\(\s*[^,;]{0,140}?\.\s*"
    r"(?:is_object|is_array|is_some|is_ok|is_err|is_empty)\s*\(\s*\)\s*[,)]"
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

            n_assert, n_weak = len(ASSERTION.findall(block)), len(WEAK.findall(block))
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

    for p in problems:
        print(f"    ⚠ {p}")
    print(
        f"    新增测试 {scanned} 个，可疑 {len(problems)} 项"
        "（启发式：只看测试函数体；命中项须人工回读，不要直接当判决）"
    )
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
