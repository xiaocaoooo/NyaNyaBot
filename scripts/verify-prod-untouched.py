#!/usr/bin/env python3
"""严格校验：剥掉所有 #[cfg(test)] 标注的条目后，生产代码是否与 HEAD 完全一致。

比「diff 只有新增行」更强：它能把测试模块里的新增代码完全排除在外，
只有真正改动了非测试代码才会报出来。

「排除测试块」靠的是大括号配平，而配平**必须先做词法扫描**：测试字面量或注释里
一个孤立的 `}` 就会让朴素计数提前收尾（误报生产码被改），孤立 `{` 则会把测试模块
之后的生产码一起吞掉（漏报）。所以本脚本自带一个保守的 Rust 词法状态机，见 _code_mask。

退出码：0=生产码逐字节一致；1=生产码被改动；2=有文件剥不干净，比对结果不成立（不得当通过）；
        3=相对基线核到 0 个文件（空转，不得当通过）。
"""
import subprocess, sys, re, os

REPO = sys.argv[1] if len(sys.argv) > 1 else "."

# 测试替身 crate：仅供 e2e 场景拉起的外部插件二进制，不含任何生产逻辑。
# 排除依据（本轮核实，不是为了让检查变绿而排除）：
#   ① crates/nyanyabot/src/ 内零引用；② 无任何生产 crate 在 Cargo.toml 里依赖它
#   （只有 workspace 的 members 列表提到它，那是为了能被构建）
#   ③ 引用方只有 tests/e2e_full/rig.rs、scenario_webui_api.rs、scenario_events.rs
#   ④ 它是 [[bin]]，用途就是被 e2e 当「外来插件」拉起，其行为本身是被测对象的一部分
FIXTURE_CRATES = ("crates/nyanyabot-plugin-e2efull/",)

# 只核对 src/** —— tests/** 本身就是纯测试目标（没有 #[cfg(test)] 一说），
# 把它们纳入「生产码」比对是范畴错误，会持续误报（本会话已误报两次）。
# 比对基线：默认 HEAD（工作树未提交时适用）。**改动一旦 commit，工作树 vs HEAD 就是空集，
# 本脚本会核到 0 个文件然后打印 OK —— 那是「什么都没检查」伪装成「检查过且干净」**（执行方
# 于 2026-12-11 报出，与我修过的 9f61878 同一类缺陷）。所以：
#   · 传第二个参数或设 PROD_BASE=<ref> 显式指定基线（例如本轮起点提交）；
#   · 没有基线且核到 0 个文件时，退出码 3 = SKIP，调用方不得当成通过。
BASE = (sys.argv[2] if len(sys.argv) > 2 else os.environ.get("PROD_BASE")) or "HEAD"
_all = subprocess.run(
    ["git", "-C", REPO, "diff", "--name-only", BASE, "--", "*/src/*", "src/*"],
    capture_output=True, text=True).stdout.split()
files, fixtures = [], []
for f in _all:
    if "/tests/" in f or f.startswith("tests/"):
        continue
    if f.startswith(FIXTURE_CRATES):
        fixtures.append(f)
        continue
    files.append(f)
if fixtures:
    print("NOTE: 以下属测试替身（e2e 探针插件），不计入生产码比对：")
    for f in fixtures:
        print(f"      {f}")

# ─────────────────────────────────────────────────────────────────────────────
# 词法感知的字符掩码
#
# 原缺陷（本轮修，前一轮执行方在 testing-round-10 §4-10 实证过两次）：
# 剥离 #[cfg(test)] 块时按**字符**配平大括号，于是测试代码里的
#   - 注释：`// 例：把 } 当作结束符`
#   - 字符串：`assert_eq!(s, "[CQ:at,qq=1]}")`
# 里一个孤立花括号就会让剥离提前结束（漏下的测试尾巴被当成生产码 → 误报 RC=1），
# 或在反方向（孤立 `{`）把测试模块**之后**的生产代码一并吞掉（漏报，闸门被拆松）。
# 结论：必须先做一次词法扫描，把「注释/字面量内部的字符」从大括号计数里排除。
#
# 覆盖（详见 _code_mask 的 docstring）：行注释、可嵌套块注释、"..."（含 \" 与行末
# 续行）、r"..." / r#"..."# / br#"..."#、字符字面量 '{' '\''（并区分生命周期 'a）。
# ─────────────────────────────────────────────────────────────────────────────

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


def _brace_by_line(src: str, lines, mask, starts):
    """按行统计「代码字符」里的 { 、} 、; 数量（与 lines 一一对应）。

    `;` 用来识别**没有大括号的条目**（`#[cfg(test)] mod socket_tests;` 这种声明）。
    """
    opens, closes, semis = [], [], []
    for k, line in enumerate(lines):
        base = starts[k]
        o = cl = sm = 0
        for off in range(len(line)):
            if not mask[base + off]:
                continue
            ch = line[off]
            if ch == "{":
                o += 1
            elif ch == "}":
                cl += 1
            elif ch == ";":
                sm += 1
        opens.append(o)
        closes.append(cl)
        semis.append(sm)
    return opens, closes, semis


_CFG_ATTR = re.compile(r"^\s*#\[cfg\(test\)\]\s*$")
_LEADING_CTX = re.compile(r"^\s*(///|//|/\*|\*|#\[)")


def _delta_from(line: str, off: int, base: int, mask) -> int:
    """line[off:] 中代码字符的 ({ 数 - } 数)。"""
    d = 0
    for k in range(off, len(line)):
        if not mask[base + k]:
            continue
        if line[k] == "{":
            d += 1
        elif line[k] == "}":
            d -= 1
    return d


def strip_cfg_test(src: str, problems=None) -> str:
    """去掉 #[cfg(test)] 属性紧跟的条目（按**词法感知**的大括号配平吞掉整个块）。

    problems 若传入列表，则把「剥不干净」的原因 append 进去，由调用方连同文件名报出来。
    """
    lines = src.split("\n")
    mask = _code_mask(src)
    starts, pos = [], 0
    for line in lines:
        starts.append(pos)
        pos += len(line) + 1
    opens, closes, semis = _brace_by_line(src, lines, mask, starts)
    delta = [opens[k] - closes[k] for k in range(len(lines))]

    out, i = [], 0
    while i < len(lines):
        line = lines[i]
        # 属性行本身必须落在代码区：/* ... #[cfg(test)] ... */ 里的示例不算属性
        if _CFG_ATTR.match(line) and mask[starts[i] + line.index("#")]:
            # 先回头把**紧邻其上的注释/属性行**一并剔除：
            # `///` 文档注释在语法上属于紧随其后的条目，若只删 `#[cfg(test)]` 那行，
            # 给测试模块写的说明注释会被误当成生产代码（本会话真实误报过一次，
            # 差异就是两行 `///`）。
            while out and _LEADING_CTX.match(out[-1]):
                out.pop()
            j = i + 1
            depth = 0
            started = False   # 是否已经找到条目的「代码 {」
            closed = False    # 块是否在文件内配平闭合
            decl = False      # 是否命中无大括号的条目（`mod x;`）
            while j < len(lines):
                if not started:
                    if opens[j] == 0 and semis[j] == 0:
                        j += 1            # 声明的续行（泛型、参数列表换行等）
                        continue
                    if opens[j] == 0:
                        decl = True       # `#[cfg(test)]` + `mod socket_tests;`
                        break
                    off = 0               # 定位这一行第一个**代码 {**
                    while not (lines[j][off] == "{" and mask[starts[j] + off]):
                        off += 1
                    depth = _delta_from(lines[j], off, starts[j], mask)
                    started = True
                else:
                    depth += delta[j]
                if depth <= 0:
                    closed = True
                    break
                j += 1
            if closed or decl:
                i = j + 1
                continue
            # 找到了代码 `{` 却一路到文件尾都没配平：本脚本剥不干净这个文件。
            # 已收集的生产区照样保留（与原实现同方向），但**必须显式报出来**（调用方
            # 会以 RC=2 失败）：静默截断等于让该块之后的生产码逃过核对 —— 那是拆闸门。
            if problems is not None:
                problems.append("大括号到文件尾未配平，该块之后的生产码未能核对")
            break
        out.append(line)
        i += 1
    # 折叠空白差异，避免纯格式化误报
    return "\n".join(l.rstrip() for l in out if l.strip() != "")

bad = []
unreliable = []  # 剥不干净 / 读不了的文件：比对结果对它们不成立，不得当成通过
for f in files:
    head = subprocess.run(["git", "-C", REPO, "show", f"{BASE}:{f}"],
                          capture_output=True, text=True)
    if head.returncode != 0:
        continue  # 新增文件
    try:
        work = open(f"{REPO}/{f}" if not f.startswith("/") else f, encoding="utf-8").read()
    except (OSError, UnicodeDecodeError) as e:
        unreliable.append((f, f"读取失败：{e}"))
        continue
    probs = []
    same = strip_cfg_test(head.stdout, probs) == strip_cfg_test(work, probs)
    if probs:
        unreliable.append((f, probs[-1]))
    if not same:
        bad.append(f)

if bad:
    print("!!! 生产代码被改动（剥离 #[cfg(test)] 后仍有差异）:")
    for b in bad:
        print("   ", b)
    sys.exit(1)
if not files:
    # 核到 0 个文件不等于通过：要么是「真的没改任何 src」，要么是「改动已经 commit、
    # 而我们还在拿工作树跟 HEAD 比」。后者是空转，必须自己喊出来。
    print(f"SKIP: 相对基线 {BASE} 未核到任何改动 .rs 文件 —— 这不构成通过。")
    print("      若改动已提交，请显式传基线：verify-prod-untouched.py <repo> <base-ref>（或 PROD_BASE=<ref>）")
    sys.exit(3)
if unreliable:
    # 新增的退出码 2：这些文件「比过了」其实不成立，静默放行等于拆闸门，所以宁可红。
    print("!!! 无法可靠剥离，以下文件的比对结果不成立（既非通过也非改动，请人工核验）:")
    for f, why in unreliable:
        print(f"    {f}: {why}")
    print(f"    其余 {len(files) - len(unreliable)} 个文件比对一致。")
    sys.exit(2)
print(f"OK: 已核对 {len(files)} 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与基线 {BASE} 逐字节一致")
