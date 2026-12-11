#!/usr/bin/env python3
"""Connect 生产区零改动校验（对照 /tmp/nny-connect-pristine 快照）。

为什么需要它：NyanyaBotConnect **不是 git 仓库**，无法用 `git diff` 区分
「只加了 #[cfg(test)]」和「顺手改了生产逻辑」；而宿主把 Connect 当 path 依赖，
一旦生产逻辑被动过而没被发现，整轮补测的「零生产码改动」结论就是假的。

做法：对每个 .rs 文件，剥离 `#[cfg(test)]` 属性及其后整个条目，只比较剩下的生产区。
判定分两级：
  - 严格逐字节一致        → 完全没动（理想）
  - 仅尾部空白/空行差异    → 单文件 rustfmt 规范 EOF 空行所致，**可接受**，但会显式列出
其余任何差异都算生产改动，打印 unified diff 并以非零码退出。

「剥离条目」靠大括号配平，而配平**必须先做词法扫描**（与 verify-prod-untouched.py 同一
族缺陷，见提交 3674a7f）：测试字面量或注释里一个孤立的 `}` 会让朴素逐字符计数提前收尾
（把测试尾巴当成生产码 → 误报 RC=1）；一个孤立的 `{` 则会一路吞到文件尾，把测试块之后
**真正被改动的生产码**一起吞掉（漏报，假绿 RC=0）。本脚本因此改用 _rust_lex 的词法状态机，
并且把「到文件尾仍未配平」显式报成 RC=2，而不是静默吞完。

用法：python3 scripts/verify-snapshot-untouched.py [快照目录] [当前目录]
      **两个参数都是「仓库/快照根目录」，脚本内部会自己再拼一层 src/**。
      绝大多数情况直接无参运行即可（默认路径已写死）。
      踩过的坑：把 `.../NyaNyaBotConnect/src` 当作第二个参数传入，会变成比对
      `.../NyaNyaBotConnect/src/src`，于是所有文件都报「已消失」并以 FAIL 收场——
      结论是错的，但方向安全（该脚本对错误路径是**响亮失败**，不会静默放行）。
      另一个坑（本次修掉）：快照目录为空或拼错时，所有当前文件都只被记成「新增」并打
      NOTE，旧版照样打印 VERDICT: OK 并退出 0 —— 那是「什么都没比对」伪装成「比对干净」。
退出码：0 = 生产区无语义改动，且确实核到了可比文件；
        1 = 发现生产改动，或快照中的文件现已消失；
        2 = 有文件剥不干净、或输入目录不可用 —— 比对结果不成立，**不得当成通过**；
        3 = 相对快照核到 0 个可比文件（空转，**不得当成通过**）。
        2 与 3 是本次新增；旧版对这两类情形一律输出 0（假绿）。
"""

from __future__ import annotations

import difflib
import re
import sys
from pathlib import Path

# 导入同目录的共享模块时不要在仓库里留下 __pycache__
sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
try:
    from _rust_lex import strip_cfg_test_blocks  # noqa: E402
except ImportError as e:  # 共享模块没跟着拷过来：这是比对做不了，不是发现了改动
    print(f"SKIP-FAIL: 无法导入词法模块 _rust_lex（应与本脚本同目录）：{e}")
    print("           分发本脚本时必须一并分发 scripts/_rust_lex.py")
    raise SystemExit(2)

SNAP = Path(sys.argv[1] if len(sys.argv) > 1 else "/tmp/nny-connect-pristine")
CUR = Path(
    sys.argv[2]
    if len(sys.argv) > 2
    else "/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBotConnect"
)

def production_only(text: str, problems: list[str] | None = None) -> str:
    """删除所有 #[cfg(test)] 条目，返回生产区文本。

    配平逻辑在 _rust_lex.strip_cfg_test_blocks（词法感知：字符串 / 字符字面量 /
    行注释 / **可嵌套**块注释里的花括号不参与计数）。本函数只是薄封装，并保持旧的
    「输入文本 → 输出文本」签名，便于把新旧两版实现逐字符对照。

    problems 传入列表时会收集「剥不干净」的原因；此时返回的生产区**原样保留**那块
    未能配平的文本，而不是像旧版那样一路吞到文件尾 —— 宁可多留一块造成误报，
    也绝不少留而让后续生产码逃过核对。
    """
    stripped, _reliable = strip_cfg_test_blocks(text, problems)
    return stripped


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
    # 输入不可用 = 比对根本没发生，和「比过且干净」是两回事，因此用 2 而不是 1/0。
    if not snap_root.is_dir():
        print(f"SKIP-FAIL: 快照目录不存在 {snap_root} —— 比对无法进行，不构成通过")
        print("           （参数请传**仓库根**，脚本内部会自己再拼一层 src/）")
        return 2
    if not cur_root.is_dir():
        print(f"SKIP-FAIL: 当前目录不存在 {cur_root} —— 比对无法进行，不构成通过")
        print("           （参数请传**仓库根**，传 .../src 会变成比对 .../src/src）")
        return 2

    strict_same = ws_only = changed = 0
    new_files: list[str] = []
    missing: list[str] = []
    unreliable: list[tuple[str, str]] = []  # 剥不干净/读不了：比对其结论不成立
    total_tests_before = total_tests_after = 0

    snap_files = sorted(p.relative_to(snap_root) for p in snap_root.rglob("*.rs"))
    cur_files = sorted(p.relative_to(cur_root) for p in cur_root.rglob("*.rs"))

    for rel in cur_files:
        cur_path = cur_root / rel
        snap_path = snap_root / rel
        try:
            cur_text = cur_path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as e:
            unreliable.append((str(rel), f"当前文件读取失败：{e}"))
            continue
        total_tests_after += count_tests(cur_text)
        if not snap_path.exists():
            new_files.append(str(rel))
            continue
        try:
            snap_text = snap_path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as e:
            unreliable.append((str(rel), f"快照文件读取失败：{e}"))
            continue
        total_tests_before += count_tests(snap_text)
        probs_a: list[str] = []
        probs_b: list[str] = []
        a, b = production_only(snap_text, probs_a), production_only(cur_text, probs_b)
        for why in probs_a:
            unreliable.append((str(rel), f"快照侧：{why}"))
        for why in probs_b:
            unreliable.append((str(rel), f"当前侧：{why}"))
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

    # 真正被比对过生产区的文件数。0 意味着这道闸门本轮什么都没看，不得报通过。
    comparable = strict_same + ws_only + changed
    print(
        f"\n可比对（两侧都存在、都读得到）文件 {comparable} 个："
        f"生产区严格一致 {strict_same}；仅空白差异 {ws_only}；语义改动 {changed}"
    )
    print(
        f"快照后新增 {len(new_files)} 个；消失 {len(missing)} 个；"
        f"剥离不可靠 {len(unreliable)} 个"
    )
    print(f"测试注解数（快照 src 内可比文件）{total_tests_before} -> 现 {total_tests_after}")

    if changed or missing:
        print("VERDICT: FAIL —— 存在生产代码改动")
        return 1
    if unreliable:
        # 与 verify-prod-untouched.py 的 RC=2 同义：这些文件的「一致」其实不成立。
        print("VERDICT: UNKNOWN —— 以下文件剥离不可靠，其比对结果不成立（请人工核验）:")
        for f, why in unreliable:
            print(f"    {f}: {why}")
        print(f"    其余 {comparable - len({f for f, _ in unreliable})} 个可比文件结论不变。")
        return 2
    if comparable == 0:
        # 旧版在这里打印 VERDICT: OK 并退出 0：一个空/拼错的快照目录会把全部文件记成
        # 「新增」NOTE，于是「什么都没比对」伪装成「比对干净」。那是假绿，必须自己喊出来。
        print(
            "VERDICT: SKIP —— 相对快照未核到任何可比 .rs 文件，这不构成通过。"
            "请检查快照目录是否真实存在、是否被 /tmp 清理过。"
        )
        return 3
    print(f"VERDICT: OK —— 已核对 {comparable} 个文件，生产代码无语义改动（#[cfg(test)] 之外的逻辑未被修改）")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
