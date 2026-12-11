#!/usr/bin/env python3
"""Rust 词法状态机（保守子集），供「剥离 #[cfg(test)] 条目」类工具复用。

为什么是**复制**而不是 import scripts/verify-prod-untouched.py：该脚本已被冻结
（另一条流水线正以它做验收，任何为复用而做的改动都会改变它的行为）。工具链这一层，
重复比共享可变更好管，因此下面 _raw_open_len / _char_lit_start / _code_mask 三个函数
是从该文件提交 3674a7f 的 65~221 行**逐字节复制**的副本，不是重写。
复制段与本仓 3674a7f 的同名段落 shasum 一致，可用报告里的命令自行核验。

本模块只额外新增 item_end()：在词法掩码之上定位一个 `#[cfg(test)]` 条目的结束位置，
并把「到文件尾都没配平」如实回报给调用方，由调用方显式失败 —— 调用方绝不可把它
当成「这一块一直到文件尾都是测试」而静默吞掉。
"""

from __future__ import annotations

import re

# ── 以下三函数为 verify-prod-untouched.py@3674a7f 第 65~221 行的逐字节副本 ──────

_NORM, _LINE, _BLOCK, _STR, _RAW, _CHAR = range(6)

# 原始字符串起始定界符：r" r#" r##" rb" rb#"，以及字节前缀在前的 br" br#"
_RAW_OPEN = re.compile(r'r(?:b)?#*"')
_BRAW_OPEN = re.compile(r'br#*"')


def _raw_open_len(src: str, i: int) -> int:
    """src[i:] 若是原始字符串的起始定界符，返回其长度；否则返回 0。"""
    prev = src[i - 1] if i > 0 else ""
    if prev.isalnum() or prev == "_":
        return 0  # 前一个字符是标识符的一部分，说明这个 r/b 不是字符串前缀
    m = _RAW_OPEN.match(src, i) or _BRAW_OPEN.match(src, i)
    return len(m.group(0)) if m else 0


def _char_lit_start(src: str, i: int) -> bool:
    r"""判断 src[i] 的 `'` 是否是字符字面量的开引号（否则按生命周期/标签处理）。

    这是 Rust 词法里唯一需要**猜测**的地方：`'a` 是生命周期，`'{'` 才是字符字面量。
    规则：只有当 `'` 之后能在「一个字符 + 闭引号」的形态内闭合时才当字面量。
      · `'{'`      → 引号、字符、闭引号                    认
      · `'\''` `'\\'` `'\n'` → 反斜杠转义后再闭引号          认
      · `'a` `'static` `<'_>` → 闭不上                     不认（按普通字符，归生命周期）
      · `b'{'` `b'}'` → 字节字面量，同样要认（本仓 configtmpl/mod.rs 真有这种写法，
        不认就会把 `{` 当代码计数，深度永远回不了零 → 触发过度剥离）
    """
    prev = src[i - 1] if i > 0 else ""
    if prev == "b":
        prev2 = src[i - 2] if i > 1 else ""  # 只允许 b'x' 这一种前缀
        if prev2.isalnum() or prev2 == "_":
            return False
    elif prev.isalnum() or prev == "_":
        return False
    a = src[i + 1] if i + 1 < len(src) else ""
    b = src[i + 2] if i + 2 < len(src) else ""
    c = src[i + 3] if i + 3 < len(src) else ""
    if a == "":
        return False
    if a == "\\":
        return c == "'"  # '\'' '\\' '\n' '\x41' '\u{1F600}' 一律按「转义 + 闭引号」识别
    return b == "'" and a != "\n"


def _code_mask(src: str):
    r"""返回与 src 逐字符对齐的布尔表：True = 参与大括号配平的真代码字符。

    判定为 False（不计入深度）的：字符串/字符字面量的**内容与定界符**、行注释、
    块注释（含 `/** */` 文档注释，Rust 块注释**可嵌套**，按 block 计数闭合）。

    明确未覆盖（一律降级为「按普通代码字符处理」）：
      · 长度不是「一个字符 + 闭引号」的字符字面量写法（本文件用 len==1 判定，
        非 ASCII 的 `'中'` 恰好满足所以是覆盖的；不覆盖的是转义体与闭引号位置异常的畸形写法）。
      · `r#"..."#` 内部再出现 `r##"` 之类的前缀 —— 已在原始串内，按内容处理，正确。
      · 被 `r#"..."#` 包裹的**未闭合**字符串、未闭合块注释、未闭合字符字面量。
        处理是 fail-fast：一旦识别出「这一行就闭合不了」就立刻退回代码态（字符串态
        遇换行即失效），宁可少剥一块 → 误报 RC=1，绝不吞掉后面的生产码。
      · `include_str!` 指向的**外部文件**里的花括号 —— 那根本不在本文件文本内，
        任何单文件剥离器都看不到（含 Rust 的 `#[cfg_attr]` 多行属性同理，见下）。
      · 属性写成多行的 `#[cfg(` + 换行 + `test)]`、或 `#[cfg(test, feature = "x")]`
        这类带参属性 —— 属性识别仍沿用原有的整行精确匹配（**既有口径，本次未放宽**）。
    """
    n = len(src)
    mask = [True] * n
    state = _NORM
    block = 0          # 块注释嵌套层级
    raw = 0            # 当前原始字符串的 # 个数
    i = 0
    while i < n:
        c = src[i]
        if state == _LINE:                      # 行注释：整行非代码
            mask[i] = False
            if c == "\n":
                state = _NORM
            i += 1
        elif state == _BLOCK:                   # 块注释：可嵌套
            mask[i] = False
            if c == "/" and i + 1 < n and src[i + 1] == "*":
                mask[i + 1] = False
                block += 1
                i += 2
            elif c == "*" and i + 1 < n and src[i + 1] == "/":
                mask[i + 1] = False
                block -= 1
                i += 2
                if block <= 0:
                    block = 0
                    state = _NORM
            else:
                i += 1
        elif state == _STR:                     # 普通字符串
            mask[i] = False
            if c == "\\" and i + 1 < n:         # \" \\ \n(续行) 一律吃掉下一字符
                mask[i + 1] = False
                i += 2
            elif c == '"':
                state = _NORM
                i += 1
            elif c == "\n":                     # 未闭合 → 立刻失效，宁可误报不漏报
                state = _NORM
                i += 1
            else:
                i += 1
        elif state == _RAW:                      # 原始字符串：无反斜杠转义
            mask[i] = False
            if c == '"':
                j, got = i + 1, 0
                while got < raw and j < n and src[j] == "#":
                    mask[j] = False
                    got += 1
                    j += 1
                if got == raw:                   # 凑够 # 数才是结束定界符
                    state = _NORM
                    i = j
                    continue
            i += 1
        elif state == _CHAR:                     # 字符字面量
            mask[i] = False
            if c == "\\" and i + 1 < n:
                mask[i + 1] = False
                i += 2
            elif c == "'":
                state = _NORM
                i += 1
            elif c == "\n":                      # 未闭合 → 同上，保守失效
                state = _NORM
                i += 1
            else:
                i += 1
        else:                                    # _NORM
            if c == "/" and i + 1 < n and src[i + 1] == "/":
                mask[i] = mask[i + 1] = False
                state = _LINE
                i += 2
            elif c == "/" and i + 1 < n and src[i + 1] == "*":
                mask[i] = mask[i + 1] = False
                state = _BLOCK
                block = 1
                i += 2
            elif c == '"':
                mask[i] = False
                state = _STR
                i += 1
            elif c == "'" and _char_lit_start(src, i):
                mask[i] = False
                state = _CHAR
                i += 1
            elif (c == "r" or c == "b") and _raw_open_len(src, i):
                ln = _raw_open_len(src, i)
                raw = src.count("#", i, i + ln)
                for k in range(i, i + ln):
                    mask[k] = False
                state = _RAW
                i += ln
            else:
                i += 1
    return mask


# ── 副本到此为止；以下是本模块新增 ────────────────────────────────────────────

CFG_TEST_RE = re.compile(r"#\[\s*cfg\(\s*test\s*\)\s*\]")


def code_mask(src: str):
    """_code_mask 的公开别名：返回与 src 逐字符对齐的布尔表，True = 真代码字符。"""
    return _code_mask(src)


def item_end(src: str, mask, start: int):
    """定位紧跟 `#[cfg(test)]` 之后的那个条目在哪里结束。

    `start` 是属性文本之后的第一个字符下标，`mask` 来自 code_mask(src)。
    只有 mask[i] 为 True 的字符才参与结构判定，因此字面量与注释里的
    `{` `}` `;` 不会骗过这里 —— 那正是旧实现（朴素逐字符配平）两向出错的根因。

    返回 (end, kind)：
      kind == "block"       条目是 `{ ... }` 且在 src 内配平闭合，end 为闭合 `}` 之后一位
      kind == "decl"        条目没有大括号（`#[cfg(test)] mod socket_tests;`），
                            end 为分号之后一位。旧实现这种情况会继续向后找**下一个**
                            `{`，于是把该声明之后的生产代码当测试块吞掉 —— 漏报方向，
                            本仓 crates/nyanyabot/src 里真有 `#[cfg(test)] mod x;` 这种写法。
      kind == "none"        属性之后既没有代码态 `{` 也没有 `;`（例如文件就此结束，
                            或后面只剩注释）。调用方应按「这里没有条目可剥」处理，
                            从属性之后继续往后找下一个属性 —— 与原实现同方向。
      kind == "unbalanced"  已找到代码态 `{`，但一路扫到文件尾都没配平。
                            调用方**必须显式报出**（本仓快照脚本据此退出码 2），
                            并在返回的生产区里**保留**这块文本而不吞掉：
                            宁可多留一块导致误报，绝不少留而让后续生产码逃过核对。
    """
    n = len(src)
    i = start
    depth = 0
    started = False          # 是否已进入条目的外层大括号
    while i < n:
        if not mask[i]:
            i += 1
            continue
        c = src[i]
        if c == "{":
            depth += 1
            started = True
        elif c == "}":
            if started:
                depth -= 1
                if depth == 0:
                    return i + 1, "block"
        elif c == ";" and not started:
            return i + 1, "decl"
        i += 1
    return (n, "unbalanced") if started else (n, "none")


def strip_cfg_test_blocks(src: str, problems=None):
    r"""删除所有 `#[cfg(test)]` 条目，返回 (生产区文本, 是否可靠)。

    与 verify-prod-untouched.py 的 strip_cfg_test() **不是同一口径**，两者有意保留差异：
    本函数沿用快照比对脚本原有的「正则搜属性」口径（允许属性后同行紧跟条目、
    允许 `#[ cfg( test ) ]` 这类空白差异、也不回溯剔除属性上方的 `///` 注释行），
    只把**大括号配平**换成词法感知。收窄口径会让剥离结果与历史比对结果不可比，
    而本轮要修的只是配平缺陷。

    problems 若传入列表，则把「剥不干净」的原因 append 进去；返回值第二个元素
    在有不干净项时为 False，由调用方连同文件名一起以非零码报出。
    """
    mask = code_mask(src)
    out: list[str] = []
    i = 0
    reliable = True
    while True:
        m = CFG_TEST_RE.search(src, i)
        if not m:
            out.append(src[i:])
            break
        if not mask[m.start()]:
            # 这段文本在注释或字符串里（例如文档注释中的示例），不是真属性。
            # 旧实现会在这里当成属性并吞掉后一块 —— 方向不可控，故按普通文本保留。
            out.append(src[i : m.end()])
            i = m.end()
            continue
        end, kind = item_end(src, mask, m.end())
        if kind == "none":
            out.append(src[i : m.end()])
            i = m.end()
            continue
        out.append(src[i : m.start()])
        if kind == "unbalanced":
            reliable = False
            if problems is not None:
                problems.append(
                    "第 "
                    + str(src.count("\n", 0, m.start()) + 1)
                    + " 行的 #[cfg(test)] 块大括号到文件尾未配平，已按原样保留而非吞掉"
                )
            out.append(src[m.start() :])
            break
        i = end
    return "".join(out), reliable
