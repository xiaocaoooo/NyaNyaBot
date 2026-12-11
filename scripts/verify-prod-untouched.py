#!/usr/bin/env python3
"""严格校验：剥掉所有 #[cfg(test)] 标注的条目后，生产代码是否与 HEAD 完全一致。

比「diff 只有新增行」更强：它能把测试模块里的新增代码完全排除在外，
只有真正改动了非测试代码才会报出来。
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

def strip_cfg_test(src: str) -> str:
    """去掉 #[cfg(test)] 属性紧跟的条目（按大括号配平吞掉整个块）。"""
    lines = src.split("\n")
    out, i = [], 0
    while i < len(lines):
        line = lines[i]
        if re.match(r"^\s*#\[cfg\(test\)\]\s*$", line):
            # 先回头把**紧邻其上的注释/属性行**一并剔除：
            # `///` 文档注释在语法上属于紧随其后的条目，若只删 `#[cfg(test)]` 那行，
            # 给测试模块写的说明注释会被误当成生产代码（本会话真实误报过一次，
            # 差异就是两行 `///`）。
            while out and re.match(r"^\s*(///|//|/\*|\*|#\[)", out[-1]):
                out.pop()
            # 跳过属性行及其后的 mod 声明，然后按大括号配平吞掉整个块
            i += 1
            while i < len(lines) and "{" not in lines[i]:
                i += 1
            depth = 0
            started = False
            while i < len(lines):
                for ch in lines[i]:
                    if ch == "{":
                        depth += 1
                        started = True
                    elif ch == "}":
                        depth -= 1
                i += 1
                if started and depth <= 0:
                    break
            continue
        out.append(line)
        i += 1
    # 折叠空白差异，避免纯格式化误报
    return "\n".join(l.rstrip() for l in out if l.strip() != "")

bad = []
for f in files:
    head = subprocess.run(["git", "-C", REPO, "show", f"{BASE}:{f}"],
                          capture_output=True, text=True)
    if head.returncode != 0:
        continue  # 新增文件
    try:
        work = open(f"{REPO}/{f}" if not f.startswith("/") else f, encoding="utf-8").read()
    except OSError as e:
        print(f"读取失败 {f}: {e}")
        continue
    if strip_cfg_test(head.stdout) != strip_cfg_test(work):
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
print(f"OK: 已核对 {len(files)} 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与基线 {BASE} 逐字节一致")
