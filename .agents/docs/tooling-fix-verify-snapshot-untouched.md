# 工具链修复：`scripts/verify-snapshot-untouched.py` 的大括号剥离缺陷

- 仓库：`amiahana-milky/NyaNyaBot-wt`，分支 `review-fixes`，基线 HEAD `3674a7f`
- 本次改动：`scripts/verify-snapshot-untouched.py`（+89 / -42）、新建 `scripts/_rust_lex.py`（278 行）
- 明确未触碰：`scripts/verify-prod-untouched.py`、`crates/**`、`plugins/**`、任何 `Cargo.toml`/`Cargo.lock`、`.github/**`、`scripts/` 下其它脚本
- 本文档不含 emoji；引用脚本输出时保留其原文（旧脚本的 `PRODUCTION CHANGED` 行本身带一个非 ASCII 符号，属既有输出，未作改写）

---

## 1. 根因

`verify-snapshot-untouched.py` 的 `production_only()` 用来把「`#[cfg(test)]` 属性及其后的条目」从
`.rs` 文本里删掉，只留下生产区，然后与快照侧同样处理后的结果比对。它的条目边界靠**逐字符大括号计数**
确定（`3674a7f` 之前原文，第 54-65 行）：

```python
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
```

这个循环把**字符串字面量、字符字面量、行注释、块注释里的花括号也当成结构**，于是两向都错：

| 方向 | 触发条件 | 后果 |
| --- | --- | --- |
| 假阳性 | 测试块内的字面量或注释里有孤立 `}` | 配平提前归零，测试尾巴被当成生产区 → 报「生产码被改动」 |
| 漏报 | 测试块内有孤立 `{` | 深度永不归零，一路吞到文件尾 → 块之后的**真生产码**从不进入比较 → 报「逐字节一致」 |

第二个方向是致命的：闸门在漏报方向上会**主动产出绿色结论**。

本轮另外发现两个同源缺陷（都在同一函数）：

1. **属性文本没有做词法归属判定**。`CFG_TEST.search()` 会命中注释或字符串里的
   `#[cfg(test)]` 示例文字（本仓 `crates/nyanyabot/tests/protocol_semantics.rs` 的模块级文档注释里
   就有 `//! 与库内 \`#[cfg(test)]\` 单测的分工`），旧版把注释从中间切断并把后文当测试块吞掉。
2. **声明式条目（无花括号）处理错误**。`#[cfg(test)]\nmod socket_tests;` 这种写法，旧版
   `text.find("{", m.end())` 找不到 `{` 便 `i = m.end()` 继续搜索，于是属性文本被丢弃而
   `mod socket_tests;` 被**留在生产区**（本仓 `crates/nyanyabot/src/onebot/reversews/mod.rs:1350` 真实存在）。

此外 `main()` 有一处独立的假绿，与剥离无关但必须一并修：

3. **可比文件为空时报通过**。快照目录为空、被 `/tmp` 清理或路径拼错时，所有当前文件都只被记成
   `NOTE: 快照后新增文件`，而 `new_files` 从不参与退出码判定，于是脚本打印 `VERDICT: OK` 并退出 0
   —— 「什么都没比对」伪装成「比对干净」。

---

## 2. 复用了什么、新写了什么

### 2.1 冻结约束

`scripts/verify-prod-untouched.py` 在本轮开始前已被父叙述者冻结（另一条流水线正以它做验收）。
本文件从头到尾**未对其做过任何写入**，完工后复核：

```
$ shasum -a 256 scripts/verify-prod-untouched.py
5892992737da3bee692d4049b688e24f3dd386a78b0a0565ffead57efaec7425   # 工作区
$ git show 3674a7f:scripts/verify-prod-untouched.py | shasum -a 256
5892992737da3bee692d4049b688e24f3dd386a78b0a0565ffead57efaec7425   # 基线提交
$ git diff --stat HEAD -- scripts/verify-prod-untouched.py
（空）
```

### 2.2 逐字节复制，而非 import

新建 `scripts/_rust_lex.py`。其中的 `_raw_open_len`、`_char_lit_start`、`_code_mask` 及
`_NORM/_LINE/_BLOCK/_STR/_RAW/_CHAR`、`_RAW_OPEN`、`_BRAW_OPEN` 是
`verify-prod-untouched.py@3674a7f` **第 65~221 行的逐字节副本**，由程序化切片生成（不经任何人重打），
可这样自行核验（差异只有切片方式带来的 1 个尾部换行字节）：

```bash
$ git show 3674a7f:scripts/verify-prod-untouched.py | sed -n '65,221p' | printf '%s' "$(cat)" | shasum -a 256
2af0ceffec4a0f3ee20d0d131b9cb0498919ed42a1bcf5982fc8182fec360643
$ # 与 _rust_lex.py 内 "# ── 以下三函数 …" 到 "# ── 副本到此为止" 之间的同一段落，shasum 相同
```

**为什么不 import**：为复用而修改冻结文件会改变另一条流水线的验收行为，风险不可控；工具链这一层，
重复实现比共享可变更好管。副本已在模块 docstring 里注明来源文件、来源提交与来源行号。

**没有复制** `strip_cfg_test`、`_brace_by_line`、`_delta_from`：那三个函数承载的是 prod 脚本的
**行级属性口径**（整行精确匹配 `^\s*#\[cfg\(test\)\]\s*$`、并回退剔除紧邻其上的 `///` 注释行）。
快照脚本历来用「正则搜索属性」口径，把行级口径搬过来会同时改掉判定范围，让本轮剥离结果与历史比对
结果不可比 —— 而本轮要修的只是**配平**。

### 2.3 本模块新增

| 符号 | 作用 |
| --- | --- |
| `CFG_TEST_RE` | 沿用快照脚本原有的属性正则（允许 `#[ cfg( test ) ]` 空白差异、允许属性后同行紧跟条目） |
| `code_mask()` | `_code_mask` 的公开别名 |
| `item_end()` | 在掩码之上定位条目结束点，返回 `(end, kind)`，`kind ∈ {block, decl, none, unbalanced}` |
| `strip_cfg_test_blocks()` | 完整的「属性搜索 + 词法配平 + 不可靠上报」，返回 `(生产区文本, 是否可靠)` |

`item_end` 的四种返回是本修复的核心。尤其 `unbalanced`：一旦「已找到代码态 `{` 但扫到文件尾都没配平」，
就**如实上报**，调用方把这块文本**原样保留**在生产区（而不是像旧版那样吞掉），并以非零码拒绝下结论。
失效方向因此恒定为「宁可误报，绝不漏报」。

### 2.4 脚本侧改动

`production_only()` 改为薄封装（保持「文本入 → 文本出」签名，便于与旧实现逐字符对照），
新增可选 `problems` 出参；`main()` 新增：

- 两侧输入目录存在性检查（不存在 → `RC=2`，并提示参数应传仓库根）
- 逐文件读取异常与剥离不可靠的收集（→ `RC=2`）
- 可比文件数 `comparable = strict_same + ws_only + changed`，为 0 时 → `RC=3` SKIP
- 所有汇总行改为**先打印基数**，让「核对了多少文件」成为可见量
- `sys.dont_write_bytecode = True`，导入共享模块时不在仓库留下 `__pycache__`
- `_rust_lex` 导入失败 → 打印明确原因并 `RC=2`（不让 traceback 冒充「发现生产改动」）

---

## 3. 四条金丝雀（两向，含原文）

场景全部建在 `mktemp -d` 下（`/tmp/nysnap_canary/cases/<case>/{snap,cur}/src/...`，
含 `protocol/`、`webui/` 式子目录以覆盖递归发现），**未在仓库工作区内创建任何夹具**。
修复前 = `git show 3674a7f:scripts/verify-snapshot-untouched.py` 提取到临时目录后直接运行；
修复后 = 仓库当前 `scripts/verify-snapshot-untouched.py`。`RC` 一律由 `$?` 捕获。

### 结果汇总（含两条附加场景）

| 编号 | 场景 | 修复前 | 修复后 | 判定 |
| --- | --- | --- | --- | --- |
| S1 | 只在测试块内加含孤立 `}` 的测试，生产码一字未动 | **1 假阳性** | **0** | 达标 |
| S2 | 测试块在前且内含不配平 `{`，其后生产码真改 | **0 假绿** | **1** | 达标 |
| S3 | 普通真改生产码 | 1 | 1 | 未拆松 |
| S4a | 快照 `src` 为空目录 | **0 假绿** | **3 SKIP** | 达标 |
| S4b | 两侧 `src` 均为空 | **0 假绿** | **3 SKIP** | 达标 |
| S4c | 当前侧路径拼成 `src/src` 的既有踩坑 | 1 | 1 | 响亮失败未削弱 |
| S5 | 测试块确实未闭合 + 其后生产码真改 | **0 假绿** | **1** | 达标 |
| S6 | 两侧同为未闭合测试块、生产区真的一致 | **0 假绿** | **2 UNKNOWN** | 达标 |

### S1 假阳性 —— 修复前 `RC=1` 原文

```
PRODUCTION CHANGED ❌ protocol/mod.rs
    --- 
    +++ 
    @@ -6,2 +6,7 @@
         "1.0.0"
     }
    +
    +".len(), 1);
    +        assert_eq!(render("]}"), "[CQ:at,qq=]}]");
    +    }
    +}

生产区严格一致文件 0 个；仅空白差异 0 个；语义改动 1 个；快照后新增 0 个；消失 0 个
测试注解数（快照 src 内可比文件）1 -> 现 2
VERDICT: FAIL —— 存在生产代码改动
```

被当成生产改动的这四行全是**测试代码的尾巴**：字面量 `"}"` 里那个孤立 `}` 让配平在字符串中间提前归零。
生产区文本两侧完全相同。注入的测试原文：

```rust
    #[test]
    fn brace_in_literal() {
        // 注释里一个孤立的 } 会骗过朴素的大括号计数
        assert_eq!("}".len(), 1);
        assert_eq!(render("]}"), "[CQ:at,qq=]}]");
    }
```

### S1 —— 修复后 `RC=0` 原文

```
可比对（两侧都存在、都读得到）文件 1 个：生产区严格一致 1；仅空白差异 0；语义改动 0
快照后新增 0 个；消失 0 个；剥离不可靠 0 个
测试注解数（快照 src 内可比文件）1 -> 现 2
VERDICT: OK —— 已核对 1 个文件，生产代码无语义改动（#[cfg(test)] 之外的逻辑未被修改）
```

### S2 漏报 —— 修复前 `RC=0` 原文（假绿）

`version()` 的实际改动是 `"1.0.0"` → `"2.0.0"`，测试块两侧一字未动，块内含
`assert_eq!("{{{", "1");`、`assert_eq!("{".len(), 1);` 和一行以 `{` 结尾的注释：

```
生产区严格一致文件 1 个；仅空白差异 0 个；语义改动 0 个；快照后新增 0 个；消失 0 个
测试注解数（快照 src 内可比文件）2 -> 现 2
VERDICT: OK —— 生产代码无语义改动（#[cfg(test)] 之外的逻辑未被修改）
```

闸门明确宣称「严格一致」，而它比较的两侧生产区都是**空串** —— 三个孤立 `{` 让深度从 1 涨到 7，
一路吞到文件尾。这是最坏形状的错误：不仅没报错，还主动出具了通过证明。

### S2 —— 修复后 `RC=1` 原文

```
PRODUCTION CHANGED ❌ lib.rs
    --- 
    +++ 
    @@ -4,4 +4,4 @@
     
     pub fn version() -> &'static str {
    -    "1.0.0"
    +    "2.0.0"
     }

可比对（两侧都存在、都读得到）文件 1 个：生产区严格一致 0；仅空白差异 0；语义改动 1
快照后新增 0 个；消失 0 个；剥离不可靠 0 个
测试注解数（快照 src 内可比文件）2 -> 现 2
VERDICT: FAIL —— 存在生产代码改动
```

### S3 未拆松 —— 修复后 `RC=1` 原文（修复前同为 1）

```
PRODUCTION CHANGED ❌ cq.rs
    --- 
    +++ 
    @@ -1,4 +1,4 @@
    -pub fn render(target: &str) -> String {
    -    format!("[CQ:at,qq={}]", target)
    +pub fn render(who: &str) -> String {
    +    format!("[CQ:at,qq={}]", who)
     }

可比对（两侧都存在、都读得到）文件 1 个：生产区严格一致 0；仅空白差异 0；语义改动 1
VERDICT: FAIL —— 存在生产代码改动
```

### S4a 空集假绿 —— 修复前 `RC=0` 原文

```
NOTE: 快照后新增文件（若为测试夹具请人工确认）: lib.rs

生产区严格一致文件 0 个；仅空白差异 0 个；语义改动 0 个；快照后新增 1 个；消失 0 个
测试注解数（快照 src 内可比文件）0 -> 现 0
VERDICT: OK —— 生产代码无语义改动（#[cfg(test)] 之外的逻辑未被修改）
```

### S4a —— 修复后 `RC=3` 原文

```
NOTE: 快照后新增文件（若为测试夹具请人工确认）: lib.rs

可比对（两侧都存在、都读得到）文件 0 个：生产区严格一致 0；仅空白差异 0；语义改动 0
快照后新增 1 个；消失 0 个；剥离不可靠 0 个
测试注解数（快照 src 内可比文件）0 -> 现 0
VERDICT: SKIP —— 相对快照未核到任何可比 .rs 文件，这不构成通过。请检查快照目录是否真实存在、是否被 /tmp 清理过。
```

### S6 新增退出码 2 —— 修复后 `RC=2` 原文（修复前 `RC=0`）

```
可比对（两侧都存在、都读得到）文件 1 个：生产区严格一致 1；仅空白差异 0；语义改动 0
快照后新增 0 个；消失 0 个；剥离不可靠 2 个
VERDICT: UNKNOWN —— 以下文件剥离不可靠，其比对结果不成立（请人工核验）:
    broken.rs: 快照侧：第 9 行的 #[cfg(test)] 块大括号到文件尾未配平，已按原样保留而非吞掉
    broken.rs: 当前侧：第 9 行的 #[cfg(test)] 块大括号到文件尾未配平，已按原样保留而非吞掉
    其余 0 个可比文件结论不变。
```

注意这里「生产区严格一致 1」与「UNKNOWN」并存是**有意的**：即使文本看起来一致，只要剥离不可靠，
就不出具通过结论。

---

## 4. 与 `verify-prod-untouched.py` 的退出码语义对齐

| 情形 | 修复前退出码 | 修复后退出码 | 说明 |
| --- | --- | --- | --- |
| 生产区有语义改动 / 快照文件消失 | 1 | 1 | 不变 |
| 生产区一致且核到 >=1 个文件 | 0 | 0 | 不变 |
| 仅行尾空白 / EOF 空行差异 | 0（列出） | 0（列出） | 容忍口径不变 |
| 快照目录不存在 | 1 | **2** | 从「发现改动」改归「比对未发生」 |
| 当前目录不存在 | 1（经 missing 全量报出） | **2** | 同上，并直接指出多半是 `src` 传重了 |
| 可比文件数为 0 | **0（假绿）** | **3 SKIP** | 本次必须修掉的假绿 |
| 有文件剥不干净（未配平） | **0（假绿）** | **2 UNKNOWN** | 同上 |
| 文件读取失败 / 共享模块缺失 | traceback 或 1 | **2** | 同上 |

`2` 与 `3` 为新增，与 `verify-prod-untouched.py` 的 `2=无法可靠剥离`、`3=空集 SKIP` 同义。
两者都是非零，因此**不可能把原先的失败变成通过**，只会把原先的静默通过变成显式不通过。
仓库内 `grep -rn "verify-snapshot-untouched"` 在 `.github/`、`scripts/`、`*.toml` 中**均无调用点**
（唯一命中是 `tooling-fix-verify-prod-untouched.md:341` 的记录），因此不存在需要按 `!= 0` 改写的外部
调用方；若将来接入 CI，请按 `!= 0` 判失败，不要按 `== 1` 判失败。

---

## 5. 全仓真实文件的新旧剥离器对照

对照方法：旧实现按行提取 `3674a7f` 脚本第 37~66 行（`CFG_TEST` 与 `production_only` 原文）后
`exec`，**不经任何人重打**；新实现为 `scripts/_rust_lex.strip_cfg_test_blocks`。对同一份文本分别
剥离，逐字符比较输出。

### 基数与结果

| 输入集合 | 候选 | 核对文件数（基数） | 逐字符一致 | 不一致 | 其中仅块尾换行（规范化后等价） | 实质不一致 | 新版报不可靠 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 本仓 `crates/` 工作树内容 | 93 | **93** | 86 | 7 | 5 | 2 | 0 |
| 本仓 `crates/` @`3674a7f` 提交树内容 | 93 | **93** | 86 | 7 | 5 | 2 | 0 |
| `NyaNyaBotConnect/src/` 工作树内容 | 21 | **21** | 16 | 5 | 5 | 0 | 0 |
| **合计** | 207 | **207** | **188** | **19** | **15** | **4 条记录 = 2 个文件 × 2 套输入** | **0** |

- `plugins/` 目录在本仓**不存在**（`ls` 确认 `No such file or directory`），因此原指令中的
  「`crates/` 与 `plugins/`」实际基数全部来自 `crates/`（93 个）。未虚构该项。
- 同一组 93 个文件分别以「工作树内容」和「`3674a7f` 提交树内容」两套输入各跑一次，是为了避免
  工作区里另外两个 agent 正在写的 `protocol/milky/response.rs`、`protocol/satori/response.rs`
  造成撕裂读影响基数。两套输入结论完全相同（各 7 处不一致，同一批文件）。
- 新版在 207 个真实文件上**一次都没有**报「不可靠」，说明 `unbalanced` → `RC=2` 这条分支不会被
  真实代码意外触发（只有畸形文件才触发，见 S6）。

### 19 处不一致的逐个说明

**类别 A（15 处记录，全部等价，不影响判定）**：来自 `Connect/src` 的 5 个文件各 1 处
（`config.rs`、`downstream/milky.rs`、`downstream/onebot_multi.rs`、`downstream/satori.rs`、
`protocol.rs`），加上本仓 5 个文件在两套输入下各计一次共 10 处
（`onebot/httpwebhook.rs`、`pluginhost/host_service.rs`、`protocol/milky/api.rs`、
`protocol/milky/event.rs`、`web/mod.rs`）。
差异恒为**文件末尾 1 个换行符**，`normalize()` 后完全相等。根因值得记录：以
`Connect/src/config.rs` 为例，它的 `#[cfg(test)]` 出现在偏移 3042，而旧版输出长度恰好也是 3042
—— 旧版在该块的字符串字面量（`format!("{what} is not valid base64")` 一类）上**确实误配平并一路吞到
EOF**，只是该块位于文件末尾、块后没有生产码，吞掉的内容全是测试代码，生产区文本才因此等价。
新版正确停在块尾，于是保留了块后那 1 个换行。**这 15 处证明：旧剥离器在真实代码上确实已经算错，
只是尚未歪曲结论。**

**类别 B（2 个文件，实质不一致，均为旧实现的错误）**：

1. `crates/nyanyabot/src/onebot/reversews/mod.rs`（该文件在 `src/` 下，属本闸门扫描范围）
   第 1350 行是 `#[cfg(test)]\nmod socket_tests;`。旧版找不到 `{` 就把属性丢掉而把
   `mod socket_tests;` 留在生产区：

   ```diff
   --- OLD(3674a7f)
   +++ NEW
   @@ -577,3 +577,2 @@
    
   -mod socket_tests;
   -
   +
   ```

   新版按 `decl` 正确剥掉整条声明。方向上是「新版多剥一行测试声明」，且新版剥的依据是显式的
   `kind == "decl"`，不是「找不到就吞到 EOF」。

2. `crates/nyanyabot/tests/protocol_semantics.rs` 第 3 行文档注释含
   `//! 与库内 \`#[cfg(test)]\` 单测的分工`。旧版把注释从 `#[` 处切断并吞掉后续块（首个分歧点在
   偏移 45，长度差 432）。新版因掩码判定该位置 `mask == False` 而按普通文本保留。
   该文件位于 `tests/`，不在本闸门扫描范围（脚本只扫 `<root>/src`），对本闸门历史结论无影响。

---

## 6. 能力测试：在真实文件上做变异注入（比逐字符对照更硬的证据）

对照只能说明「这批输入上结论没被歪曲」，不能说明工具**有那个能力**。因此以每个真实文件为底板注入
两类改动，测量检出率：

- 变异 A（漏报方向）：在文件**末尾**追加 `pub fn __probe_marker__() -> u8 { 7 }`（真生产码，
  位于测试块之后）。判定：若「追加后的剥离结果」与「原文件的剥离结果」规范化后相等，即为漏报。
- 变异 B（误报方向）：在 `#[cfg(test)]` 块**内部**（用新词法掩码精确定位闭合 `}` 之前）追加
  `#[test] fn brace_probe() { assert_eq!("}", 1); }`，生产区一字未动。判定：若剥离结果发生变化
  即为误报。

| 输入集合 | 变异 A 注入数 | 旧版漏报 | 新版漏报 | 变异 B 注入数 | 旧版误报 | 新版误报 |
| --- | --- | --- | --- | --- | --- | --- |
| `Connect/src` | 21 | **5** | **0** | 18 | **13** | **0** |
| `crates/` | 93 | **5** | **0** | 42 | **37** | **0** |
| `plugins/` | 0（目录不存在） | — | — | 0 | — | — |

即：修复前的剥离器在 **Connect 真实代码**上有 5/21 的文件会**完全看不见**追加在测试块之后的生产码，
有 13/18 的文件会在「只加了一个测试」时**谎报生产码被改**。修复后两项均为 0。

### 危险位置普查（旧版漏报通道在真实代码上的可达性）

| 输入集合 | 文件数 | 真属性块数（已排除注释/字符串内的示例） | 旧版发生误配平的文件 | 「块之后仍有生产码」的块 | 其中旧版真会漏报的 |
| --- | --- | --- | --- | --- | --- |
| `Connect/src` | 21 | 18 | 5 | **0** | 0 |
| `crates/`（`src/`） | 93 | 58 | 7 | **16** | 0 |

`Connect` 侧「块之后仍有生产码」为 **0**：18 个测试块全部位于文件末尾，因此旧版「吞到 EOF」这个错误
在这批输入上**吞不掉任何生产码**。本仓 `src/` 里有 16 个块后面还有生产码（危险布局真实存在），
只是那 7 个误配平文件与之不相交，才没构成实际漏报。**这是代码布局惯例带来的侥幸，不是工具的功劳。**

---

## 7. 端到端运行状况

### 7.1 真实环境：无法端到端复现

- 默认快照路径 `/tmp/nny-connect-pristine` **不存在**（`ls` 确认；`/tmp` 已被清理）。
- `NyaNyaBotConnect` **不是 git 仓库**（`git rev-parse --is-inside-work-tree` 返回
  `fatal: not a git repository`），因此**无法**从只读来源还原当时那份 pristine 快照。
- 原因：缺少可信的历史版本来源。故本轮**不声称**复现了 round-4/5 的那次运行。

真实无参调用的结果（这本身验证了第 1.3 节那个假绿通道已被关闭）：

```
$ python3 scripts/verify-snapshot-untouched.py
SKIP-FAIL: 快照目录不存在 /tmp/nny-connect-pristine/src —— 比对无法进行，不构成通过
           （参数请传**仓库根**，脚本内部会自己再拼一层 src/）
$ echo $?
2
```

修复前同一命令输出 `FAIL: 快照不存在 …` 并返回 1。

### 7.2 合成快照端到端（真实 Connect 代码规模，明确标注为合成）

以下端到端用 `Connect/src` 的 21 个真实文件**从当前目录派生**合成快照，目的是验证 `main()` 的新语义
在真实文件规模上的行为；它**不是** 7.1 那份 pristine 快照的复现，不用于为 round-4/5 重新背书。

| 用例 | 当前侧注入 | 修复前 | 修复后 |
| --- | --- | --- | --- |
| E1 | 与快照完全相同 | RC=0，21 严格一致 | RC=0，可比对 21 |
| E2 | 每文件末尾多一个 EOF 空行 | RC=0（5 严格 + 16 仅空白） | RC=0（**21 全部仅空白**） |
| E3 | `lib.rs` 测试块之前插入一个新公函数 | RC=1，报 1 个 | RC=1，报 1 个 |
| E4 | 18 个文件的测试块内各加一个含 `"}"` 的测试 | **RC=1，误报 13 个文件** | **RC=0，无误报** |
| E5 | 每个文件末尾追加一段真生产码 | RC=1，**只报 16/21** | RC=1，报 **21/21** |

两处要点：

- E4 是补测轮次实际做的事（往 Connect 既有测试块里追加测试）。修复前它会把闸门打成红色误报，
  修复后干净通过。方向上误报是安全的，但它解释了为什么这类闸门容易被"调松"。
- E5 中修复前只报出 16 个文件，另外 **5 个文件被追加的真生产码完全没有进入比较**。整轮仍红只是因为
  其余 16 个文件替它报了。若某一轮只改了那 5 个文件，修复前的闸门会输出 `VERDICT: OK`。
- E2 的差异也值得一提：修复前把 EOF 空行也一起吞掉，因此 5 个文件被判「严格一致」；修复后正确停在
  块尾，如实看到 EOF 空白差异并归入 `WHITESPACE-ONLY`。分类更准确，退出码不变。

---

## 8. round-4/5 的 Connect 结论是否需要重新背书

**判断：结论不必撤回，但必须把背书等级标注为「背书工具当时存在漏报能力，现已修复；原始运行不可复现」，
并在下一轮用新脚本重建快照后重跑一次，才算重新闭环。**

支持「不必撤回」的三条实证：

1. **同输入同结论**：新剥离器对 `Connect/src` 全部 21 个真实文件的输出，与修复前的输出
   **规范化后 100% 等价**（16 个逐字符一致 + 5 个仅差 1 个块尾换行）。也就是说，round-4/5 当时
   真正进入比较的那两份生产区文本，用可靠工具重算也得到同样的比较结果。
2. **漏报通道在这批输入上不可达**：Connect 的 18 个 `#[cfg(test)]` 块**没有一个**之后还留有生产码
   （第 6 节普查表），因此旧版「吞到 EOF」这一缺陷吞不掉任何生产码；而变异扫描证明的 5/21 漏报，
   需要「在测试块之后追加生产码」才触发，Connect 的实际布局不产生这种位置。
3. **误报方向不产生假绿**：旧版更常见的错误（变异 B，13/18）是报红。round-4/5 当时闸门给出的是 OK，
   说明未落入该通道。

必须如实标注的两点局限：

1. **端到端不可复现**：pristine 快照已丢失且 Connect 非 git，无法重新验证「当时那份快照确实
   pristine」这一前提。本报告只背书「剥离器未歪曲这批文件的比较」，不背书快照来源的可信性 ——
   后者只能依赖当时的操作记录。
2. **该结论的正确性依赖布局事实，而旧工具对这一依赖毫无保护**：第 6 节证明本仓 `src/` 已存在 16 个
   「块后仍有生产码」的位置。今后任何人把生产码写在测试块之后（或在 Connect 里这么写），修复前的工具
   会直接放行；修复后的工具会抓住（E5 的 21/21）。

**建议在 `testing-round-5-summary.md` 等既有文档中做的标注，本轮未代改**（禁碰范围），请父叙述者裁定
后由有权轮次写入。重新闭环的最小动作：

```bash
# 1) 由人工确认并重建 pristine 快照（必须是改动前的那份，不是当前状态）
cp -R <改动前的 NyaNyaBotConnect 副本> /tmp/nny-connect-pristine
# 2) 两个参数都传**仓库根**（脚本内部各自再拼一层 src/）
python3 scripts/verify-snapshot-untouched.py /tmp/nny-connect-pristine \
        /Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBotConnect
# 3) 读退出码：0 才算通过；1 有改动；2 比对不成立（含快照缺失）；3 空集 SKIP
```

---

## 9. 未覆盖的边角（明确列出「没覆盖什么」）

以下均为**已知未做**，不代表完备：

1. **属性识别口径未放宽**（沿用旧口径，有意为之）：多行属性
   `#[cfg(` 换行 `test)]`、带参属性 `#[cfg(test, feature = "x")]`、
   `#[cfg_attr(feature = "x", test)]` 仍不被识别为测试属性。前作报告已把这条列为 prod 脚本的既有口径，
   本轮保持一致，未扩大改动面。
2. **与 `verify-prod-untouched.py` 口径不同**：本脚本**不回退剔除**紧邻属性上方的 `///` / `//` 注释行
   （prod 脚本会）。后果：若某轮**新增整个测试模块且其上方带文档注释**，那几行注释会被算进生产区而
   误报 `RC=1`。本轮未改，因为放宽口径会让剥离结果与历史比对不可比。这是**残留的已知误报源**。
3. **宏体不感知**：`#[cfg(test)] lazy_static! { … }`、`macro_rules!` 之类的 DSL 体，配平仍只按
   `{`/`}` 计，若体内出现非常规的花括号写法（如 `$` 元变量拼接出的畸形片段）仍可能算错。失效方向是
   `unbalanced` → `RC=2`，不会静默放行。
4. **`include_str!` / `include!` 指向的外部文件**里的花括号完全看不到；任何单文件剥离器都做不到。
5. **未闭合构造**（原始字符串、块注释、字符字面量）按 fail-fast 退回代码态，与前作同一处理，
   可能少剥一块 → 误报；且畸形写法若两侧对称，两侧会同时进 `unreliable`（S6 正是这种形态，已报 `RC=2`）。
6. **非 UTF-8 文件**：`read_text(encoding="utf-8")` 抛异常 → 记入 `unreliable` → `RC=2`。本轮新增，
   但只用 S6 类合成场景验证，未在真实非 UTF-8 文件上验证（本仓与 Connect 均无非 UTF-8 `.rs`）。
7. **文件系统边角**：`src` 下 `foo.rs` 与 `foo/mod.rs` 并存、符号链接、大小写不敏感卷上的同名文件，
   均未特殊处理（沿用旧版的 `rglob("*.rs")` + `relative_to` 逻辑，未改）。
8. **新增分发依赖**：脚本现在需要同目录的 `_rust_lex.py`。单独拷走 `verify-snapshot-untouched.py`
   会打印明确原因并 `RC=2`，但仍需分发时带上该模块。
9. **未采用语法级真解析**（`syn`/`rustup`），与前作结论一致：那会引入构建依赖，且失败模式从
   「保守剥错并显式上报」变成「解析器版本不匹配直接崩」，对闸门未必更强。
10. **对照仅覆盖 207 个真实文件**（本仓 93 + Connect 21，双输入集），且 `plugins/` 不存在故该项
    基数为 0。其它仓库/其它 Rust 写法（异步 `impl` 块里的 `#[cfg(test)]` 内嵌属性、
    `#[cfg(test)]` 用于函数而非模块的密集用法）未被批量验证 —— 本仓 Connect 侧的 18 个块中
    有 1 个是函数级（`reversews/mod.rs:561` 的 `#[cfg(test)] fn event_self_id(`），已在对照中通过。
11. **未验证并发安全**：脚本一次性读全目录，若快照目录在运行期间被改写，可能读到混合状态。未加
    校验和或快照锁定。

---

## 10. 清理与自检

```
$ find <仓库> -name '__pycache__' -not -path '*/target/*'
（空）
$ git status --porcelain
 M crates/nyanyabot/src/protocol/milky/response.rs     # 非本轮改动（其他 agent）
 M crates/nyanyabot/src/protocol/satori/response.rs    # 非本轮改动（其他 agent）
 M scripts/verify-snapshot-untouched.py                # 本轮
?? .agents/docs/testing-round-11-response-pair.md      # 非本轮产物（其他 agent）
?? scripts/_rust_lex.py                                # 本轮（新建）
```

- 未执行任何 git 写操作（无 commit / push / stash / checkout / reset）。
- 全部夹具与对照脚本建在 `/tmp/nysnap_canary`，收尾时删除；本轮结束时该目录已删（见第 11 节命令）。
- 本报告是 `.agents/docs/` 下本轮唯一新增/修改的文件。

---

## 11. 复现附录

### 11.1 旧剥离器（不经重打）

```bash
git show 3674a7f:scripts/verify-snapshot-untouched.py > /tmp/old-verify-snapshot.py
```

```python
# 把旧 production_only 原样取出来用（第 37~66 行 = CFG_TEST + production_only）
old_src = subprocess.run(["git", "-C", WT, "show",
                          "3674a7f:scripts/verify-snapshot-untouched.py"],
                         capture_output=True, text=True).stdout.split("\n")
seg = "\n".join(old_src[36:66])
assert seg.startswith("CFG_TEST = ") and seg.rstrip().endswith('return "".join(out)')
ns = {"re": re}
exec(compile(seg, "<old-3674a7f>", "exec"), ns)
old_production_only = ns["production_only"]
```

### 11.2 四条金丝雀的注入片段

```rust
// 生产区（两侧完全相同，S1 用它证明「一字未动」）
pub fn render(target: &str) -> String {
    format!("[CQ:at,qq={}]", target)
}

pub fn version() -> &'static str {
    "1.0.0"
}

// 测试块（S2 用；三个孤立 `{` 让朴素配平永不归零）
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn braces_in_literal() {
        assert_eq!("{{{", "1");
        assert_eq!("{".len(), 1);
        // 块注释里再来一个 {
    }

    #[test]
    fn renders_at() {
        assert_eq!(render("1"), "[CQ:at,qq=1]");
    }
}
```

```rust
// S1 追加到测试块内的测试（生产区未动）
    #[test]
    fn brace_in_literal() {
        // 注释里一个孤立的 } 会骗过朴素的大括号计数
        assert_eq!("}".len(), 1);
        assert_eq!(render("]}"), "[CQ:at,qq=]}]");
    }
```

```rust
// S2 的"真改"：仅把上面 version() 的 "1.0.0" 改为 "2.0.0"
// S3 的"真改"：把 render 的参数名 target 全部改为 who
// S5/S6 的畸形块：故意只写开括号
#[cfg(test)]
mod tests {
    #[test]
    fn unclosed() {
        assert!(true);
// ← 文件到此结束
```

### 11.3 运行方式

```bash
T=$(mktemp -d)                       # 夹具必须在临时区，不得建在仓库工作区
# 每个用例目录：$T/cases/<case>/snap/src/**.rs 与 $T/cases/<case>/cur/src/**.rs
for c in s1 s2 s3 s4a s4b s4c s5 s6; do
  for v in old new; do
    if [ "$v" = old ]; then S=$T/old/verify-snapshot-untouched.py
    else S=$W/scripts/verify-snapshot-untouched.py; fi
    python3 "$S" "$T/cases/$c/snap" "$T/cases/$c/cur"; echo "$c $v RC=$?"
  done
done
rm -rf "$T"
```

对照与变异扫描的两个脚本逻辑分别见第 5 节（逐字符比较 + `normalize()` 分类）与第 6 节
（变异 A/B 注入与判定），两者的完整实现本轮未落盘到仓库（受"可改文件仅限三处"约束），
按上两节的定义可在 20 行 Python 内重写。若需要把它们长期纳入仓库作为回归测试，请另行授权
（建议位置：`tests/tooling/` 下的 Python 回归，而非 `scripts/`）。
