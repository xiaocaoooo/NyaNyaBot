#!/usr/bin/env python3
"""Connect 生产区零改动校验（对照 /tmp/nny-connect-pristine 快照）。

为什么需要它：NyanyaBotConnect **不是 git 仓库**，无法用 `git diff` 区分
「只加了 #[cfg(test)]」和「顺手改了生产逻辑」；而宿主把 Connect 当 path 依赖，
一旦生产逻辑被动过而没被发现，整轮补测的「零生产码改动」结论就是假的。

做法：对每个 .rs 文件，剥离 `#[cfg(test)]` 属性及其后整个平衡大括号块，
只比较剩下的生产区。判定分两级：
  - 严格逐字节一致        → 完全没动（理想）
  - 仅尾部空白/空行差异    → 单文件 rustfmt 规范 EOF 空行所致，**可接受**，但会显式列出
其余任何差异都算生产改动，打印 unified diff 并以非零码退出。

用法：python3 scripts/verify-snapshot-untouched.py [快照目录] [当前目录]
      **两个参数都是「仓库/快照根目录」，脚本内部会自己再拼一层 src/**。
      绝大多数情况直接无参运行即可（默认路径已写死）。
      踩过的坑：把 `.../NyaNyaBotConnect/src` 当作第二个参数传入，会变成比对
      `.../NyaNyaBotConnect/src/src`，于是所有文件都报「已消失」并以 FAIL 收场——
      结论是错的，但方向安全（该脚本对错误路径是**响亮失败**，不会静默放行）。
退出码：0 = 生产区无语义改动；1 = 发现生产改动。
"""

from __future__ import annotations

import difflib
import re
import sys
from pathlib import Path

SNAP = Path(sys.argv[1] if len(sys.argv) > 1 else "/tmp/nny-connect-pristine")
CUR = Path(
    sys.argv[2]
    if len(sys.argv) > 2
    else "/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBotConnect"
)

CFG_TEST = re.compile(r"#\[\s*cfg\(\s*test\s*\)\s*\]")


def production_only(text: str) -> str:
    """删除所有 #[cfg(test)] 块，返回生产区文本。"""
    out: list[str] = []
    i = 0
    while True:
        m = CFG_TEST.search(text, i)
        if not m:
            out.append(text[i:])
            break
        out.append(text[i : m.start()])
        j = text.find("{", m.end())
        if j == -1:
            i = m.end()
            continue
        depth, k = 0, j
        while k < len(text):
            c = text[k]
            if c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
                if depth == 0:
                    k += 1
                    break
            k += 1
        i = k
    return "".join(out)


def normalize(text: str) -> str:
    """忽略行尾空白与文件首尾空行——rustfmt 会规范这些，不属语义改动。"""
    return "\n".join(line.rstrip() for line in text.strip("\n").splitlines()) + "\n"


def count_tests(text: str) -> int:
    # 必须匹配到 `tokio::test` 为止，**不能要求紧跟右方括号**：
    # `#[tokio::test(start_paused = true)]` 这类带参写法会被 `\]` 模式静默漏掉。
    # 本仓库真实踩过（一次少算 13 个测试，进度值全线偏低）。
    return len(re.findall(r"#\[\s*tokio::test\b|#\[\s*test\s*\]", text))


def main() -> int:
    snap_root, cur_root = SNAP / "src", CUR / "src"
    if not snap_root.is_dir():
        print(f"FAIL: 快照不存在 {snap_root}")
        return 1

    strict_same = ws_only = changed = 0
    new_files: list[str] = []
    missing: list[str] = []
    total_tests_before = total_tests_after = 0

    snap_files = sorted(p.relative_to(snap_root) for p in snap_root.rglob("*.rs"))
    cur_files = sorted(p.relative_to(cur_root) for p in cur_root.rglob("*.rs"))

    for rel in cur_files:
        cur_path = cur_root / rel
        cur_text = cur_path.read_text(encoding="utf-8")
        total_tests_after += count_tests(cur_text)
        snap_path = snap_root / rel
        if not snap_path.exists():
            new_files.append(str(rel))
            continue
        snap_text = snap_path.read_text(encoding="utf-8")
        total_tests_before += count_tests(snap_text)
        a, b = production_only(snap_text), production_only(cur_text)
        if a == b:
            strict_same += 1
        elif normalize(a) == normalize(b):
            ws_only += 1
            print(f"WHITESPACE-ONLY（rustfmt 规范 EOF 空行，语义未变）: {rel}")
        else:
            changed += 1
            print(f"PRODUCTION CHANGED ❌ {rel}")
            for line in difflib.unified_diff(
                normalize(a).splitlines(), normalize(b).splitlines(), lineterm="", n=2
            ):
                print("   ", line)

    for rel in snap_files:
        if rel not in cur_files:
            missing.append(str(rel))

    for p in new_files:
        print(f"NOTE: 快照后新增文件（若为测试夹具请人工确认）: {p}")
    for p in missing:
        print(f"NOTE: 快照中存在但现已消失（被删除？）: {p}")

    print(
        f"\n生产区严格一致文件 {strict_same} 个；仅空白差异 {ws_only} 个；语义改动 {changed} 个"
        f"；快照后新增 {len(new_files)} 个；消失 {len(missing)} 个"
    )
    print(f"测试注解数（快照 src 内可比文件）{total_tests_before} -> 现 {total_tests_after}")

    if changed or missing:
        print("VERDICT: FAIL —— 存在生产代码改动")
        return 1
    print("VERDICT: OK —— 生产代码无语义改动（#[cfg(test)] 之外的逻辑未被修改）")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
