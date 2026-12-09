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


def scan(path: str) -> list[str]:
    problems: list[str] = []
    try:
        with open(path, encoding="utf-8") as fh:
            lines = fh.read().split("\n")
    except (OSError, UnicodeDecodeError) as exc:            # 读不了就说出来，不要静默跳过
        return [f"{path}: 无法读取（{exc}）"]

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
    return problems


def main(argv: list[str]) -> int:
    targets = argv[1:] or ["."]
    all_problems: list[str] = []
    for target in targets:
        all_problems.extend(scan(target))

    if all_problems:
        print(f"!!! 发现 {len(all_problems)} 处 bash 3.2 变量解析隐患：")
        for p in all_problems:
            print("   ", p)
        print("    修法：变量统一加花括号（${VAR}），或在全角标点前留一个空格。")
        return 1

    print(f"OK: 已检查 {len(targets)} 个 shell 文件，无「变量紧跟多字节字符」写法")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
