#!/usr/bin/env python3
"""检查 shell 脚本里「变量引用未加花括号且紧跟多字节字符」的写法。

为什么需要它
------------
macOS 自带的是 **bash 3.2.57**。它解析 `$NAME` 时，如果紧随其后的是一个**多字节字符**
（中文、全角标点「（」，、「：」等），会把该字符的**首字节吞进变量名**，于是：

    $VAR）        →  bash: VAR<0xEF>: unbound variable      (rc=127)
    ${VAR}）      →  正常

在 `set -u` 下这会**直接中断脚本**。本仓库真实踩过：e2e 全部跑完之后，
残留进程检查那一行 log 里的 `$ORPHANS_AFTER（` 让 ci-test.sh 当场退出，
**第 4 层 Connect 测试静默没执行**，而门禁的退出码又被 `| tail` 吃掉，
看起来像"跑完了"。

最坏的是：这类写法通常出现在 **失败路径的报错语句**里——也就是最需要它说话的时候，
它自己先崩，把真实故障盖掉。

规则
----
命中：`$IDENT` 紧跟一个 >U+007F 的字符，且该行不是纯注释。
不报：`${IDENT}` 形式（已安全）、`$1`/`$?` 等特殊变量、单引号内（无展开）。

用法：python3 scripts/check-bash-multibyte.py scripts/*.sh
退出码：0 = 干净；1 = 发现隐患。
"""

from __future__ import annotations

import re
import sys

# 只匹配「无花括号」形式，因此 ${VAR} 天然不会命中。
PATTERN = re.compile(r"\$([A-Za-z_][A-Za-z0-9_]*)([^\x00-\x7F])")


def scan(path: str) -> tuple[list[str], str | None]:
    """返回 (隐患列表, 读取错误)。读取错误**单独返回**，绝不混进隐患列表。

    教训：原来读不了时把「无法读取」当成一条隐患返回，于是我少传参数去扫目录 `.`
    就会得到 `!!! 发现 1 处 bash 3.2 变量解析隐患` —— **用法错误伪装成代码缺陷**。
    """
    problems: list[str] = []
    try:
        with open(path, encoding="utf-8") as fh:
            lines = fh.read().split("\n")
    except (OSError, UnicodeDecodeError) as exc:
        return [], f"{path}: 无法读取（{exc}）"

    for no, line in enumerate(lines, 1):
        stripped = line.strip()
        if stripped.startswith("#"):                        # 注释里没有展开，无害
            continue
        # 去掉行尾注释再判，避免把注释里的举例当成代码
        code = re.split(r"(?<!\\)\s#", line, maxsplit=1)[0]
        for m in PATTERN.finditer(code):
            var, nxt = m.group(1), m.group(2)
            problems.append(
                f"{path}:{no}: ${var}{nxt}  →  请写成 ${{{var}}}{nxt}"
            )
    return problems, None


def main(argv: list[str]) -> int:
    targets = argv[1:]
    if not targets:
        print("用法: python3 scripts/check-bash-multibyte.py FILE...   # 显式传要检查的 .sh 文件")
        print("     不给参数**不再**退化成扫目录 '.' —— 那会读不了又被计成一条「隐患」。")
        return 2

    problems: list[str] = []
    unreadable: list[str] = []
    for target in targets:
        found, err = scan(target)
        problems.extend(found)
        if err:
            unreadable.append(err)

    if unreadable:
        print(f"!!! {len(unreadable)} 个目标无法读取（**不计入隐患**，属用法/路径问题）：")
        for u in unreadable:
            print("   ", u)

    if problems:
        print(f"!!! 发现 {len(problems)} 处 bash 3.2 变量解析隐患：")
        for p in problems:
            print("   ", p)
        print("    修法：变量统一加花括号（${VAR}），或在全角标点前留一个空格。")
        return 1

    if unreadable:
        # 关键：一个都没读成功时绝不能报 OK —— 空结果必须自己喊出来。
        print("    ⚠ 没有任何文件被真正检查过 —— **这不是通过**。")
        return 2

    print(f"OK: 已检查 {len(targets)} 个目标，无「变量紧跟多字节字符」写法")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
