#!/usr/bin/env python3
"""孤儿 .rs 文件检测：找出「存在但永不参与编译」的源文件。

为什么需要：Rust 只有被 `mod` 声明（或 `#[path]` 引用）的文件才会进入编译单元。
一个没被任何 `mod` 声明的 .rs 文件**完全不参与编译**——里面的 `#[test]` 永远不会执行、
里的 `#[cfg(test)]` 永远不会进 `cargo test` 统计，编译器也一行都不检查它。
本会话已三次踩到这一类问题（宿主侧 1892 行 satori 死副本、Connect 侧 200 行
downstream/satori_translate.rs、以及一次新建测试夹具忘了在 main.rs 加 `mod rig;`），
靠人眼是扫不出来的，故立此机检。

用法（参数是 **crate 根**目录，即含 Cargo.toml 的那一层）：
    python3 scripts/check-orphan-rs.py <crate根> [<crate根> ...] [--allow 相对路径 ...]

示例：
    python3 scripts/check-orphan-rs.py crates/nyanyabot crates/nyanyabot-plugin-e2efull \\
        ../NyanyaBotConnect --allow src/downstream/satori_translate.rs

退出码：0 = 无孤儿（或全部在 allowlist 内）；1 = 发现未登记的孤儿文件。
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

# `mod name;` / `pub mod name;`（不含带体的 `mod name { ... }`，那不算文件引用）
MOD_DECL = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;", re.M)
# `#[path = "..."]` 会把文件挂到别的名字下，必须跟着走
PATH_ATTR = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]')
MODULE_DOC_ATTRS = re.compile(r"^#!?\[(!?:path|cfg|allow|deny|warn|forbid|doc|feature)\b")


def is_cfg_test_only_attr_block(text: str, pos: int) -> bool:
    """粗判 mod 声明是否位于 #[cfg(test)] 块内——tests/ 下常见 `#[cfg(test)] mod x;`，
    这些在 `cargo build` 时不编译但 `cargo test` 时编译，不算孤儿。"""
    return "#[cfg(test)]" in text[:pos] or "#[cfg(test)]" in text[max(0, pos - 200) : pos]


def referenced_children(file_text: str) -> tuple[set[str], set[str]]:
    """返回该文件声明的子模块名，以及 #[path] 显式指向的相对路径。"""
    names: set[str] = set()
    paths: set[str] = set()
    for m in MOD_DECL.finditer(file_text):
        # 排除带花括号的内联模块（那不是文件引用）——正则已要求紧跟分号
        names.add(m.group(1))
        if is_cfg_test_only_attr_block(file_text, m.start()):
            names.add(m.group(1))  # 仍算被引用，只是仅测试构建
    for m in PATH_ATTR.finditer(file_text):
        paths.add(m.group(1))
    return names, paths


def reachable_files(crate_root: Path) -> tuple[set[Path], list[str]]:
    """从一个 **crate 根**出发，按 mod 声明做可达闭包。

    crate 根 = 含 `Cargo.toml` 的目录（如 `crates/nyanyabot`、`NyanyaBotConnect`）。
    编译入口候选：
      - `src/lib.rs`、`src/main.rs`、`src/mod.rs`
      - `tests/*.rs`、`tests/*/main.rs`、`benches/*.rs`、`examples/*.rs`
        —— 这些**每个文件都是独立 crate 根**（cargo 的 `[[test]]` 自动发现），
        所以绝不能把它们当「未被 mod 引用的孤儿」，那是本工具最初的一版误报来源。
    """
    entries: list[Path] = []
    src = crate_root / "src"
    for cand in ("lib.rs", "main.rs", "mod.rs"):
        if (src / cand).is_file():
            entries.append(src / cand)
    for sub in ("tests", "benches", "examples"):
        d = crate_root / sub
        if d.is_dir():
            entries.extend(sorted(d.glob("*.rs")))
            entries.extend(sorted(d.glob("*/main.rs")))

    seen: set[Path] = set()
    notes: list[str] = []
    queue = [e.resolve() for e in entries]
    while queue:
        cur = queue.pop()
        if cur in seen or not cur.is_file():
            continue
        seen.add(cur)
        try:
            text = cur.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            notes.append(f"跳过非 UTF-8 文件 {cur}")
            continue
        names, paths = referenced_children(text)
        base = cur.parent
        for rel in paths:
            p = (base / rel).resolve()
            if p.is_file():
                queue.append(p)
            else:
                notes.append(f"#[path] 指向不存在的文件: {cur} -> {rel}")
        for name in names:
            for cand in (base / f"{name}.rs", base / name / "mod.rs"):
                if cand.is_file():
                    queue.append(cand.resolve())
    if not entries:
        notes.append(f"未发现任何编译入口（src/lib.rs|src/main.rs|tests/*.rs）: {crate_root}")
    return seen, notes


def check_root(crate_root: Path, allow: set[str]) -> tuple[list[str], list[str]]:
    """返回 (孤儿相对路径, 说明性 note)。参数是 **crate 根**目录。"""
    # 必须整体 resolve：CLI 可能传相对路径，而可达闭包里全是 resolve 后的绝对路径，
    # 两者混用会让 relative_to 抛 "not in the subpath of"。
    crate_root = crate_root.resolve()
    if not crate_root.is_dir():
        return [], [f"目录不存在，跳过: {crate_root}"]
    if not (crate_root / "Cargo.toml").is_file():
        return [], [f"提示: {crate_root} 下没有 Cargo.toml，可能不是 crate 根，已跳过"]

    universe: set[Path] = set()
    for sub in ("src", "tests", "benches", "examples"):
        d = crate_root / sub
        if d.is_dir():
            universe.update(p.resolve() for p in d.rglob("*.rs"))

    seen, notes = reachable_files(crate_root)
    if not seen:
        return [], notes

    orphans: list[str] = []
    for f in sorted(universe - seen):
        try:
            rel = f.relative_to(crate_root).as_posix()
        except ValueError:  # 理论上不会发生（已 resolve 且同树），防御性兜底
            rel = f.as_posix()
        if rel in allow or f.name in allow:
            notes.append(f"已登记为已知死文件（--allow）: {rel}")
            continue
        orphans.append(rel)
    return orphans, notes


def main(argv: list[str]) -> int:
    roots: list[Path] = []
    allow: set[str] = set()
    i = 0
    while i < len(argv):
        a = argv[i]
        if a == "--allow":
            i += 1
            while i < len(argv) and not argv[i].startswith("--"):
                allow.add(argv[i])
                i += 1
            continue
        roots.append(Path(a))
        i += 1

    if not roots:
        print(__doc__)
        return 2

    total_orphans: list[str] = []
    unchecked: list[Path] = []              # 非 crate 根 ⇒ 根本没做检查，绝不能算通过
    for root in roots:
        if not (root / "Cargo.toml").is_file():
            unchecked.append(root)
            print(f"  跳过 {root}: 其下没有 Cargo.toml，不是 crate 根 ⇒ mod 可达闭包无法建立")
            continue
        orphans, notes = check_root(root, allow)
        for n in notes:
            print(f"  note: {n}")
        if orphans:
            print(f"ORPHANED .rs（存在但永不参与编译）in {root}:")
            for o in orphans:
                print(f"  - {o}")
            total_orphans.extend(orphans)
        else:
            print(f"OK: {root} 无孤儿 .rs 文件")

    if total_orphans:
        print(
            f"\nVERDICT: FAIL —— {len(total_orphans)} 个 .rs 文件未被任何 mod 声明引用。\n"
            "它们不参与编译：其中的 #[test] 永不执行、编译器不检查其中任何错误。\n"
            "处理：① 若应有测试生效，请在对应 mod.rs/main.rs 补 `mod <name>;`；\n"
            "② 若确属废弃代码，请删除；③ 若需临时保留，用 --allow <相对路径> 显式登记并说明原因。"
        )
        return 1

    if unchecked:
        # 这是本工具原来的假绿缺陷：传 `…/src`（不是 crate 根）时只打一行 note，
        # 然后照样输出 `VERDICT: OK —— 所有 .rs 文件均在编译单元内`，
        # 让**一次根本没执行的检查**看起来像通过。空结果必须自己喊出来。
        print("\nVERDICT: 未检查 —— 以下目标不是 crate 根，孤儿检测**没有执行**：")
        for r in unchecked:
            print(f"  - {r}")
        print("请传 crate 根（其下有 Cargo.toml），例如 `crates/nyanyabot`。")
        print("在真正检查过之前，本工具不给出 OK。")
        return 2

    print("VERDICT: OK —— 所有 .rs 文件均在编译单元内")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
