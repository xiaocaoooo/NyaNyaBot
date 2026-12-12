#!/usr/bin/env python3
"""核对 Markdown 文档里的 `path.rs:NN` 锚点是否真实可定位。

存在的理由：协调者曾经因为只在宿主仓库里 find，就把一条位于同级仓库 `nyanyabot-proto`
的正确引用判成虚构，并把假结论写进了任务队列（见 `.agents/docs/state-and-handoff.md`
第六之一节）。人眼查锚点会漏，所以把它变成机器门。

本工作区的代码来自三个来源，其中**只有两个是 git 仓库**：
  - NyaNyaBot-wt      git 仓库（宿主 + 全部插件 crate）
  - nyanyabot-proto   git 仓库（宿主与插件共享的协议 crate，被两个检出以 path 依赖共用）
  - NyaNyaBotConnect  **不是 git 仓库**（无 .git），因此用文件系统遍历取文件

用法：
    python3 scripts/check-anchor-refs.py [doc.md ...]
    NN_ROOT=/path/to/amiahana-milky python3 scripts/check-anchor-refs.py

退出码：
    0  全部锚点可唯一定位且行号未越界
    1  发现越界行号 / 无法在任何来源找到 / 同名歧义
    2  无法取得文件清单或文档里没有可核对的锚点（**这是"未检查"，不是通过**）

已知局限（不要超出这个范围信任它）：
    - 只做**文件名与行号边界**检查，不校验该行内容是否与描述相符。
    - 按名字匹配，同名文件（如多个 crate 的 main.rs）会被判为歧义并要求写成
      `仓库名/路径` 的限定形式，这是有意的。
    - 不跟随 `mod` 声明，纯文本级。
"""
from __future__ import annotations

import os
import re
import subprocess
import sys

GIT_REPOS = ["NyaNyaBot-wt", "nyanyabot-proto"]
PLAIN_DIRS = ["NyaNyaBotConnect"]

ANCHOR = re.compile(r"`([A-Za-z0-9_./-]+\.(?:rs|ts))(?::(\d+(?:\s*[-,/]\s*\d+)*))?`")


def index_files(root: str) -> list[tuple[str, str]]:
    """返回 (仓库限定全路径, 仓库内相对路径) 列表。"""
    out: list[tuple[str, str]] = []
    for repo in GIT_REPOS:
        d = os.path.join(root, repo)
        try:
            r = subprocess.run(["git", "-C", d, "ls-files"], capture_output=True,
                               text=True, timeout=60)
        except Exception as e:  # noqa: BLE001
            print(f"  ! 无法枚举 {repo}: {e}", file=sys.stderr)
            continue
        if r.returncode != 0:
            print(f"  ! {repo} 不是 git 仓库：{r.stderr.strip().splitlines()[:1]}", file=sys.stderr)
            continue
        out += [(f"{repo}/{f}", f) for f in r.stdout.split() if f.endswith((".rs", ".ts"))]
    for d_name in PLAIN_DIRS:
        base = os.path.join(root, d_name)
        if not os.path.isdir(base):
            continue
        for dirpath, dirnames, filenames in os.walk(base):
            dirnames[:] = [x for x in dirnames if x not in ("target", "node_modules", ".next", "dist")]
            for fn in filenames:
                if fn.endswith((".rs", ".ts")):
                    rel = os.path.relpath(os.path.join(dirpath, fn), base)
                    out.append((f"{d_name}/{rel}", rel))
    return out


def main() -> int:
    root = os.environ.get("NN_ROOT") or os.getcwd()
    docs = sys.argv[1:] or [os.path.join(root, "NyaNyaBot-wt/.agents/docs/state-and-handoff.md")]
    files = index_files(root)
    if not files:
        print("RC=2：取不到任何源文件清单（三个来源都不存在？）—— 这是**未检查**，不是通过",
              file=sys.stderr)
        return 2
    print(f"  已索引 {len(files)} 个源文件（git: {', '.join(GIT_REPOS)}；非 git: {', '.join(PLAIN_DIRS)}）")

    problems: list[str] = []
    checked = 0
    for doc in docs:
        if not os.path.isfile(doc):
            problems.append(f"文档不存在：{doc}")
            continue
        text = open(doc, encoding="utf-8").read()
        seen: set[tuple[str, str | None]] = set()
        for m in ANCHOR.finditer(text):
            path, line = m.group(1), m.group(2)
            if (path, line) in seen:
                continue
            seen.add((path, line))
            checked += 1
            head = path.split("/")[0]
            if head == "..":
                problems.append(f"{os.path.basename(doc)}: `{path}` 用了 `../` 相对形式，机器无法定位；改成 `仓库名/路径`")
                continue
            repo = head if head in GIT_REPOS + PLAIN_DIRS else None
            core = path.split("/", 1)[1] if repo else path
            if repo:
                hits = [full for full, _rel in files if full == f"{repo}/{core}"]
            else:
                hits = [full for full, rel in files if rel == core or rel.endswith("/" + core)]
            hits = sorted(set(hits))
            if not hits:
                problems.append(f"{os.path.basename(doc)}: `{path}` 在三个来源里都不存在")
                continue
            if len(hits) > 1:
                problems.append(f"{os.path.basename(doc)}: `{path}` 有 {len(hits)} 个同名候选"
                                f"（例：{', '.join(hits[:2])} …）；请写成限定形式")
                continue
            fp = os.path.join(root, hits[0])
            try:
                n = sum(1 for _ in open(fp, encoding="utf-8", errors="replace"))
            except OSError as e:
                problems.append(f"{os.path.basename(doc)}: 无法读 {hits[0]}: {e}")
                continue
            over = [int(x) for x in re.findall(r"\d+", line or "") if int(x) > n]
            if over:
                problems.append(f"{os.path.basename(doc)}: `{path}:{line}` 行号越界"
                                f"（{hits[0]} 仅 {n} 行）: {over}")

    if checked == 0:
        print("RC=2：文档里没抓到任何 `xxx.rs:NN` 形式的锚点 —— 这是**未检查**，不是通过",
              file=sys.stderr)
        return 2
    if problems:
        print(f"  ✗ 共 {len(problems)} 处问题（核对 {checked} 处锚点）:")
        for p in problems:
            print(f"     - {p}")
        return 1
    print(f"  ✓ VERDICT: OK —— {checked} 处锚点全部可唯一定位且行号未越界")
    return 0


if __name__ == "__main__":
    sys.exit(main())
