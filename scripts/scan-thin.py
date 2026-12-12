#!/usr/bin/env python3
"""薄点扫描器：找低覆盖文件，并同时给出「跨文件覆盖证据」。

为什么要有这个脚本（第八轮协调者自犯的两个错，都在这里被结构性地堵掉）：
  ① 我只报了四列数字、没报列名，口述时把上下两行读串，
     于是给执行方派了一份「translate.rs 1426/13」的单子 —— 那是 process.rs 的数字。
     ⇒ 本脚本每个结论都带路径与列名，且把最关键的三样打印在同一行，读不错。
  ② 我用**裸词** `grep -rl pluginhost tests/` 得出「被 9 个集成测试引用」，
     据此劝退了真正的最薄文件。改用模块路径严格查是 **0**。
     ⇒ 本脚本查引用只用模块路径 / `mod_name::` / `mod_name/file` 形式，
       并且**同时打印裸词命中数**，让两者差异本身可见。

重要口径（必须记住，否则这个数字会骗你）：
  「无模块路径引用」≠「未被测到」。集成测试看不见私有模块，
  它可能通过公开 API（HostService、宿主二进制、e2e 场景）被间接压到。
  本脚本只负责**缩小怀疑范围**，最终判断必须读现有测试实际断言了什么。

用法：
  ./scan-thin.py <repo_root> [--crate nyanyabot] [--min-lines 100] [--top 12]
"""
from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys

TEST_ATTR = re.compile(r"#\[tokio::test|#\[test\]|#\[[^\]]*test[^\]]*\]\s*\n\s*(?:async\s+)?fn\s")
PLAIN_ATTR = re.compile(r"#\[tokio::test\b|#\[test\b")


def crate_root(repo: str, crate: str) -> str | None:
    try:
        out = subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1", "--manifest-path",
             os.path.join(repo, "Cargo.toml")],
            cwd=repo, text=True, stderr=subprocess.DEVNULL)
    except Exception as exc:  # cargo 不可用时必须明说，不能返回空列表冒充「没有薄点」
        print(f"FATAL: cargo metadata 失败：{exc}", file=sys.stderr)
        sys.exit(2)
    import json
    meta = json.loads(out)
    for p in meta["packages"]:
        if p["name"] == crate:
            return os.path.dirname(p["manifest_path"])
    return None


def read(path: str) -> str:
    with open(path, encoding="utf-8", errors="replace") as fh:
        return fh.read()


def module_chain(root: str, path: str) -> list[str]:
    """把文件路径还原成模块链，用于严格引用匹配。crates/x/src/a/b.rs -> ['a','b']"""
    rel = os.path.relpath(path, os.path.join(root, "src"))[:-3]
    parts = rel.replace(os.sep, "/").split("/")
    if parts and parts[-1] in ("mod", "lib", "main"):
        parts = parts[:-1]
    return parts


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("repo")
    ap.add_argument("--crate", default="nyanyabot")
    ap.add_argument("--min-lines", type=int, default=100)
    ap.add_argument("--top", type=int, default=12)
    args = ap.parse_args()

    root = crate_root(args.repo, args.crate)
    if root is None:
        print(f"FATAL: 找不到 crate {args.crate}", file=sys.stderr)
        return 2
    src = os.path.join(root, "src")
    tests_dir = os.path.join(root, "tests")

    # 预读 tests/ 全部文本，只做一次
    tfiles: dict[str, str] = {}
    if os.path.isdir(tests_dir):
        for base, _, files in os.walk(tests_dir):
            for f in files:
                if f.endswith(".rs"):
                    fp = os.path.join(base, f)
                    tfiles[os.path.relpath(fp, root)] = read(fp)

    rows = []
    scanned = 0
    for base, _, files in os.walk(src):
        for f in files:
            if not f.endswith(".rs"):
                continue
            fp = os.path.join(base, f)
            txt = read(fp)
            lines = txt.count("\n") + 1
            scanned += 1
            if lines < args.min_lines:
                continue
            n_tests = len(PLAIN_ATTR.findall(txt))
            chain = module_chain(root, fp)
            leaf = chain[-1] if chain else ""
            strict_hits, bare_hits = set(), set()
            for rel, t in tfiles.items():
                if leaf and (re.search(r"\b" + re.escape(leaf) + r"::", t) or leaf + "/" in t
                             or (chain and any(s in t for s in [":".join(chain)]))):
                    strict_hits.add(rel)
                if leaf and re.search(r"\b" + re.escape(leaf) + r"\b", t):
                    bare_hits.add(rel)
            rows.append((n_tests / max(lines, 1) * 100, n_tests, lines,
                         os.path.relpath(fp, src), sorted(strict_hits), sorted(bare_hits)))

    rows.sort(key=lambda r: r[0])
    print(f"crate={args.crate}  扫描 .rs 文件数={scanned}  参与排名(≥{args.min_lines}行)={len(rows)}"
          f"  tests/ 可读文件数={len(tfiles)}")
    print(f"\n{'密度':>6} {'测数':>5} {'行数':>7}  {'严格':>4} {'裸词':>4}  文件路径")
    print(f"{'/百行':>6} {'':>5} {'':>7}  {'引用':>4} {'引用':>4}  (列名已印出，避免读串行)")
    for d, t, l, p, sh, bh in rows[: args.top]:
        # 本身就是测试模块的文件（`*_tests.rs`，或整份被 #[cfg(test)] 包住）不是铺量目标：
        # 它的"行数"是测试代码，算密度必然低，混进排名会误导派单。
        tag = ""
        if p.endswith("_tests.rs") or os.path.basename(p).startswith("test_"):
            tag = "   ← 本身即测试模块，不参与铺量目标排名"
        print(f"{d:>7.1f} {t:>5} {l:>7}  {len(sh):>4} {len(bh):>4}  {p}{tag}")
        if sh:
            for r in sh[:3]:
                print(f"{'':>30}严格引用来自: {r}")
        elif bh:
            print(f"{'':>30}⚠ 只有裸词命中 {len(bh)} 个（注释/同名符号），不构成覆盖证据")
        else:
            print(f"{'':>30}ⓘ tests/ 无模块路径引用 —— 但不等于未测：可能经公开 API/e2e 间接触达")
    print("\n判读规则：先读现有测试**实际断言了什么**再派单；密度只用来缩小怀疑范围。")
    # 2026-12-11 第八轮：执行方的实测推翻了这个脚本的整条推理轴 ——
    # 引用数（严格或裸词）都不是关键维度。**可见性才是**：
    # 若模块是私有的（`mod x;` 且只 `pub use x::Type`），集成测试**永远触不到**其私有
    # helper，无论有多少测试文件"引用"了它。所以「严格引用=6」既不代表已覆盖，
    # 「严格引用=0」也不代表没覆盖。
    print("⚠ 引用数不是关键轴：**可见性才是**。先查该模块是否私有（`mod x;` / `pub mod x;`）、")
    print("  对外只暴露了什么（`pub use`）；私有 helper 无论被多少测试文件提及都可能无人看守。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
