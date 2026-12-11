# 第十一轮铺测试量：milky / satori 响应造型成对实现

- 基线：`7e77a3a test(milky): 补齐 translate 层边界与字段判别的测试`（全程所有 diff 均以该提交为准，未使用 HEAD）
- 分支：`review-fixes`
- 目标文件：
  - `crates/nyanyabot/src/protocol/milky/response.rs`
  - `crates/nyanyabot/src/protocol/satori/response.rs`
- 改动性质：只新增 `#[cfg(test)]` 测试，生产代码零改动（机械证据见「验收数字原文粘贴」）
- 新增规模：milky `+350` 行 / 6 条测试；satori `+347` 行 / 6 条测试；删除行数两文件均为 `0`

---

## 1. 读完现有测试后判断的真差距

### 1.1 先说结论：这一对文件的既有覆盖度**高于**派单时的直觉，真缺口只有 4 个

两文件各自的 `mod tests` 分别有 21 / 26 条测试，且写法已经是「边界导向」而非「冒烟导向」：
`null` 短路、`action.trim()`、`{}` 与 `null` 的区别、标量 payload 不 panic、
`pick_int` 的浮点数据丢失、`u64::MAX` 回绕、`list_at` 的四种形状、
role 只能收紧不能放宽、`get_msg` 三种场景、`created_at` 毫秒截断、
FNV 折叠的稳定性与正区间、`self_id` 废弃兜底、`sex`/`age` 不编造 —— 全部已钉。

因此本轮**没有**按「注解数偏少」去凑数，而是把力气放在「两边都会红才算防线」的
非对称点上。真正新增的缺口（每一条都经变异自检验证或反向验证）：

| 编号 | 缺口 | 证据 | 本轮处置 |
| --- | --- | --- | --- |
| G1 | Satori 的 `member_count` / `max_member_count` 硬编码 0，**payload 里真给了也不许读**，此前完全无防线 | 变异 M5：把 `0` 改成读 payload，补测前**只有新测试会红**（旧 26 条全绿） | satori `member_counts_present_in_the_payload_are_still_reported_as_zero` |
| G2 | Satori `get_msg` 的 `sender.role` 在无 `member` 时为 `"member"`，而 Milky 私聊/临时为 `""`，两侧都没钉过 Satori 侧 | 读码：`sender_object` 的 `unwrap_or_else` 分支 vs `message_sender` 的 `_` 分支；旧 satori 测试只查 `sender` 的 `user_id`/`nickname` | milky `only_the_group_scene_gets_a_role_and_the_others_stay_empty` + satori `every_sender_without_a_member_object_gets_the_member_role` |
| G3 | 类型不符的 id：Milky 落 `0` 哨兵，Satori 折成 FNV **正数**（插件用「==0 表示缺失」会在 Satori 链路上把垃圾值当真实 id） | 读码：`pick_int` 的 `_ => 0` vs `js_string` + `id_from_str` 的哈希分支；旧测试只钉了 `"abc"` 类字符串，未钉 `bool`/数组/对象/浮点 | milky `malformed_and_out_of_range_ids_degrade_to_zero_or_wrap` + satori `type_mismatched_ids_fold_to_a_hash_instead_of_the_missing_sentinel` |
| G4 | Milky 群聊 `group_id` 只认顶层 `peer_id`、丢弃嵌套 `group.group_id`，这条「单一来源」语义无人看守 | 变异 M9：给该行加一个「peer_id 没有就读嵌套 group」的兜底，**整套 26 条测试全绿（SURVIVED）** | milky `group_scene_group_id_is_taken_from_peer_id_only`；复测 M9R 已被杀死 |

另外补了两类结构性防线（不是补分支，是补「整表看守」）：

- **造型表清单本身**：此前两侧各只随手钉了 1 个表外 action。任何一侧偷偷多认一个
  action（例如给 Satori 加 `get_friend_list`），全仓没有任何测试会红。
  现在两侧各钉 `SHAPED_ACTIONS` 10 项的**完整产出对象**，加同一份 13 项表外清单的
  **逐字节透传**，两份清单内容完全相同，改一边必红一边。
- **输出键集合**：此前只有 milky 的 `group_info` 钉过键序。现在 `sender`（4 键，两侧）、
  satori 的群成员对象（5 键）、以及 10 个 action 的完整对象都被钉住，
  防的是跨仓 `sender_object` 变更后本仓静默漂移。

### 1.2 放弃写哪些，以及为什么

| 放弃项 | 原因 |
| --- | --- |
| `pick_int` / `pick_text` / `list_at` 的原语级分支 | 既有 `pick_int_coercions_and_the_float_data_loss`、`pick_text_stringifies_unexpected_types_instead_of_dropping_them`、`list_at_accepts_wrapped_bare_and_malformed_shapes` 已逐值钉死，再写是纯重复。变异 M4/M10 也证明这三条确有牙 |
| FNV 折叠的稳定性 / 非零 / 不冲突 | 既有 `non_numeric_ids_fold_to_a_stable_non_zero_number` 已覆盖；本轮只补它没碰的「非字符串类型入口」 |
| 同一个测试里同时调用两个 `shape_onebot_data` 做真·跨协议对比 | 被可见性挡住：`protocol/milky/mod.rs:25` 与 `protocol/satori/mod.rs:50` 都是私有 `mod response;`，全仓无 `pub use ... response`，`crate::protocol::satori::response` 对 `milky::response` 不可见。生产码不许改 ⇒ 物理上做不到。退而求其次：两侧各放一个**同名成对**模块 `pair_parity_tests`，action 清单、payload 形状、断言顺序逐行对齐，只允许产出值不同 |
| 在 e2e 层补 `data` 断言 | `tests/e2e_full/**` 在禁改清单内；且 `fake_im::persona_dispatch` 按 OneBot 动作名精确匹配，协议侧名字（`api/get_login_info`、`message.get`）一律落 `_ => json!({})`，走这条路只能重测「空对象摊成全零」，测不到真实原生形状分支 |
| 消息段（CQ 串、`at`/`image` 段）翻译 | 属 `milky::translate` / 跨仓 `satori_translate` 层，上一轮（`7e77a3a`）已单独补测，本轮重复不增加防线 |
| `get_msg` 未知场景的兜底方向 | 两侧既有测试已各自钉住（Milky→private、Satori→group）。变异 M2 验证了 Milky 侧确实有牙，故不重复；但记录为已知分歧，见 §2 |

---

## 2. milky vs satori 非对称对照表

以下每一行均由读码得出，并标注本轮由哪个测试钉住。「已钉」指本轮之前既有测试已覆盖。

| 维度 | Milky | Satori | 本轮之前 | 本轮新增防线 |
| --- | --- | --- | --- | --- |
| `null` data | 原样返回 `null` | 同 | 已钉（各 1 例） | 扩到 10 个 action 全量 |
| `action` 预处理 | `.trim()` 后匹配 | 同 | 已钉 | 不重复 |
| 表外 action | 原样透传 | 同 | 各钉 1-2 个名字 | 双侧各钉同一份 13 项清单 + 投毒 payload |
| 造型表内容 | 10 个 action | 同样 10 个 | **无人看守清单本身** | 双侧 `shaped_table_rebuilds_every_covered_action` |
| id 取值 | `pick_int`：类型不符→`0`；浮点→`0`；非十进制串→`0` | `js_string`+`id_from_str`：类型不符→FNV 正数；浮点→文本哈希；非数字串→FNV 正数 | 各钉自己一侧 | 双侧各钉，并在文档里写明分歧 |
| id 越界 | `u64::MAX` → `as i64` → `-1` | 数字与字符串两种写法都 → `-1` | Milky 已钉，Satori **未钉** | satori `type_mismatched_ids_...`（对称性） |
| 文本字段类型不符 | `text_of` 把数字/容器 JSON 化成字符串（`123`、`[1,2]`） | `as_str()` 一律视为缺失 → `""` | Satori 侧已注明「故意不同」并钉住 | 不重复 |
| `member_count` / `max_member_count` | 从 payload 实读 | 硬编码 `0`，**payload 有也不读** | Satori 侧**零防线**（M5 证明） | satori `member_counts_present_...` + 双侧造型表整对象断言 |
| `sex` / `age` | 从 payload 实读 | 恒 `""` / `0` | 已钉（对称的「不编造」） | 表格里再钉一次 |
| 无 `member` 时的 `sender.role` | `""`（`friend` / `temp` / 未知场景 / scene 缺失） | `"member"` | Satori 侧**零防线** | 双侧各 1 条测试 |
| `sender` 键集合 | 恒 4 键 | 恒 4 键（由跨仓 `sender_object` 决定） | 都没钉 | 双侧各钉键集合 |
| 群成员对象键集合 | 5 键 | 5 键（`sender_object` 4 + 补 `group_id`） | 都没钉 | 双侧 |
| 群聊 `group_id` 来源 | 只认顶层 `peer_id`，丢弃嵌套 `group.group_id` | 用 `channel.id` | 都没钉「不许加兜底」（M9 证明） | milky `group_scene_group_id_is_taken_from_peer_id_only` |
| `get_msg` 未知场景方向 | → `private`（宁少报群） | → `group`（宁多报群） | 已钉 | 不重复，登记为已知分歧 |
| `time` 单位 | 原样透传（协议给秒） | `created_at / 1000` 向零截断 | 已钉 | 表格再钉一次 |
| `get_msg` 包装解包 | 解 `message` 一层，非对象回退 data 本体 | 不解包 | 已钉 | 不重复 |
| 列表包裹键 | `groups` / `members`（分开） | `data`（两个列表共用） | 已钉 | 补空形 / 裸数组 / 非空裸数组 |
| 空表退化 | `[]`（绝不 `null`） | `[]`（绝不 `null`） | 原语级已钉，入口级未钉 | 双侧 `empty_null_and_unicode_...` |
| 文本不 trim | 群名等字段逐字保留 | 同 | 都没钉 | 双侧（含 emoji 与前后空白） |

**给插件消费方的两条硬结论**（本轮首次成为可执行契约）：

1. 不能把两个协议的 `sender.role` 当同一语义：Milky 私聊是空串，Satori 是 `member`。
   判定「是否群成员」必须用 `message_type`，不能用 `role` 非空。
2. 不能把「id 等于 0」当两协议通用的缺失哨兵：Satori 会把布尔、数组、对象、
   浮点类型的 id 折成一个很大的正数，只有 `null` 与空白串才是 0。

---

## 3. 变异自检表

驱动器：`/tmp/r11-backup/mutate.sh`（仓库外，未新建任何仓库文件）。每个变异体在
**单条命令**内完成 `cp` 备份 → `python3` 精确替换（`count==1` 硬断言，不满足则
`MUTANT_INVALID` 且不落盘）→ `cargo test -p nyanyabot --lib <精确模块>` → `cp` 还原
→ `cmp` 打印，并设 `trap restore EXIT INT TERM` 兜底。

时间窗：逐秒计时只对 M10 采样（`/usr/bin/time -p`，见原文），其余为同形单条命令，
未逐个计时；每次调用内含一次增量编译 + 一次测试运行，量级按 M10 实测 `real 41.00s`
（其中 `cargo test` 本体 `0.00s`，窗口几乎全是 rustc 重编）。停手信号见 §6。

| ID | 变异内容（生产分支/常量/映射） | 结果 | 杀掉数（新 / 旧） | 说明 |
| --- | --- | --- | --- | --- |
| M1 | milky `role_of`：`"admin" => "admin"` 改成 `"admin" => "owner"` | KILLED | 4（1 / 3） | 权限放宽，新表格 + 3 条旧测试 |
| M2 | milky `message`：未知场景兜底 `_ => ("private", 0)` 改成 `("group", 0)` | KILLED | 1（0 / 1） | 兜底方向由旧测试 `message_scene_drives_message_type_and_group_id` 独守 |
| M3 | milky `send_result`：读 `message_seq` 改成读 `message_id` | KILLED | 3（2 / 1） | 新表格与新增溢出测试都抓到 |
| M4 | milky `list_at`：删掉裸数组回退，直接 `&[]` | KILLED（初测 1 杀，补测后 2 杀） | 2（1 / 1） | 初测暴露我新增的「空数组」断言无牙（空裸数组 mutant 下仍为 `[]`），已补**非空**裸数组断言，复测 M4R 由新测试独立杀到 |
| M5 | satori `group_info`：`"member_count": 0` 改成从 payload 实读 | KILLED | 2（2 / **0**） | **旧 26 条全绿**，缺口 G1 确认成立，新测试是唯一防线 |
| M6 | satori `message`：`direct = channel_type == CHANNEL_DIRECT` 取反 | KILLED | 6（2 / 4） | 全模块最大面积命中 |
| M7 | satori `group_info`：id 键序 `["id","guild_id"]` 互换 | KILLED | 1（0 / 1） | 由旧测试 `a_present_but_null_id_shadows_the_fallback_key` 独守 |
| M8 | satori `message`：删掉毫秒→秒换算（`ms / 1000` → `ms`） | KILLED | 3（1 / 2） | 时间戳放大 1000 倍 |
| M9 | milky `message`：群聊 `group_id` 增加「peer_id 缺失时读嵌套 `group.group_id`」兜底 | **SURVIVED** | 0（0 / 0），`26 passed; 0 failed`，`TEST_RC=0` | 真实盲区，非等价变异：`peer_id` 缺失而嵌套值存在时结果由 `0` 变非 `0`，两协议对同一 action 会给出不同数字 |
| M9R | 补 `group_scene_group_id_is_taken_from_peer_id_only` 后重放 M9 | KILLED | 1（1 / 0） | 新测试独立杀，闭环 |
| M10 | milky `pick_text`：非字符串 `other.to_string()` 改成丢弃成空串 | KILLED | 2（0 / 2） | 既有原语测试确有牙；实测窗口 `real 41.00s` |

**等价性审查**：M9 不是等价变异。它的行为差在「顶层 `peer_id` 缺失/为 0，但嵌套
`group.group_id` 存在」这一形态上，而全部 26 条测试在该形态下都恰好让两条取数路径
给出同一个数（`123/123`、`111/缺失`、`3/缺失`），因此差额从不显现。
这正是「一边加了兜底、另一边忘了加」的典型漂移形状，本轮已关。

**没有 COMPILE-FAIL 变异体**：11 次替换全部 `MUTANT_APPLIED`。

---

## 4. 验收数字原文粘贴

以下全部为命令实际输出，未凭记忆改写。仓库根 `Cargo.toml` 的 `default-members=["crates/nyanyabot"]`，
因此所有命令均显式带 `-p nyanyabot`。

### 4.1 静态对账（注解数 == passed 数）

```
=== 测试注解数 ===
crates/nyanyabot/src/protocol/milky/response.rs:27
crates/nyanyabot/src/protocol/satori/response.rs:32
=== 对账 1：milky response 全模块 passed ===
test result: ok. 27 passed; 0 failed; 0 ignored; 0 measured; 914 filtered out; finished in 0.00s
=== 对账 2：satori response 全模块 passed ===
test result: ok. 32 passed; 0 failed; 0 ignored; 0 measured; 909 filtered out; finished in 0.00s
```

新增部分单独过滤（补测前的原始记录）：

```
running 5 tests        (milky pair_parity_tests，补测前)
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 935 filtered out; finished in 0.00s
running 6 tests        (satori pair_parity_tests)
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 934 filtered out; finished in 0.00s
```

### 4.2 基数三档反证（证明过滤词真的在过滤）

```
LIST[protocol::milky::response] = 27
LIST[protocol::milky::response::zzz_absent] = 0
LIST[protocol::] = 351
LIST[protocol::satori::response] = 32
LIST[protocol::satori::response::zzz_absent] = 0
```

自己模块 = N（27 / 32），不存在的模块 = 0，更宽前缀 = 351 > N。

### 4.3 同一份代码连跑 3 次（剥离 `finished in` 耗时后缀后逐字比对）

```
test result: ok. 941 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; 
test result: ok. 941 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; 
test result: ok. 941 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; 
IDENTICAL_3_RUNS
```

补测前的另 3 次同样一致（`940 passed`），6 次运行无一失败，无 flaky。
说明：`test result` 行的计时后缀对任何测试运行都必然变化，故比对时按
`sed 's/finished in.*//'` 剥离，结果行的计数与状态部分逐字相同。

### 4.4 clippy（含反向对照）

```
CLIPPY_RC=0
error行数=0
```

反向对照（不存在的 crate 必须非 0）：

```
CLIPPY_NEG_RC=101
error: package ID specification `nyanyabot_definitely_not_a_crate` did not match any packages
```

`clippy` 自身输出中仍有 3 条 `warning:`，全部来自 `nyanyabot` 的 manifest
（`Cargo.toml:27 futures`、`Cargo.toml:51 tower-http` 等 unused dependency 提示），
非 error、非本次改动引入，且 `Cargo.toml` 在禁改清单内，故未处理。

### 4.5 `cargo fmt --all --check`

```
FMT_ALL_RC=0
fmt diff 文件数=0
```

全 workspace 干净，没有「别人的文件红了」需要申辩。两个目标文件在改动前后都用
`rustfmt --edition 2024 <文件>` 单独格式化（改前先对基线副本 `--check` 确认 RC=0，
证明格式化不会重排既有行）。

### 4.6 只增不删（`git diff --numstat 7e77a3a`）

```
382	0	.agents/docs/tooling-fix-verify-prod-untouched.md
350	0	crates/nyanyabot/src/protocol/milky/response.rs
347	0	crates/nyanyabot/src/protocol/satori/response.rs
285	22	scripts/verify-prod-untouched.py
84	42	scripts/verify-snapshot-untouched.py
```

我的两个文件删除列均为 `0`。其余 3 个文件（`.agents/docs/tooling-fix-verify-prod-untouched.md`、
两个 `scripts/*.py`）是另一路 agent 在修 `#[cfg(test)]` 剥离器产生的改动，
**本轮从未打开更未写入这些路径**（本轮对 `scripts/` 只做了一次只读执行，见 §4.7）。

补充：本轮期间 HEAD 已从 `7e77a3a` 移动到 `3674a7f fix(scripts): 剥离器识别字符串与注释，
消除假阳性与漏报`，上述 3 个文件的删除行全部来自该提交，与本轮无关。
本轮所有 diff 一律显式对 `7e77a3a` 取值，未使用 HEAD；`git status --porcelain` 显示
本轮的两个目标文件仍是未提交的工作区改动（` M`），本轮未做任何 git 写操作。

另有逐行前缀比对作为不受该脚本影响的独立口径 —— 取基线副本行数，截当前文件同行数与基线 `cmp`：

```
baseline milky=675 satori=747
MILKY_PREFIX_IDENTICAL
SATORI_PREFIX_IDENTICAL
```

（milky 补测后重跑，仍为 `MILKY_PREFIX_IDENTICAL`。）

### 4.7 工具脚本口径（旁证，非自证）

```
OK: 已核对 2 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与基线 HEAD 逐字节一致
SCRIPT_RC=0
```

本轮全程未在该脚本的字符串或注释里写不配平的单个大括号，未触发上一轮的误报。

---

## 5. 本轮推翻了派单里的哪一条前提

前提 1（`mod response;` 私有）与前提 2（`protocol/` 内零 `pub use ... response`）**成立**，
已复核：`protocol/milky/mod.rs:25`、`protocol/satori/mod.rs:50`、全仓 `shape_onebot_data`
只出现在两个 `mod.rs` 的 `call()` 内部。前提「注解数 21 / 26」也**成立**。

**前提 3 被推翻，而且推翻得比上一轮更彻底**：

> 「`tests/protocol_semantics.rs`、`tests/e2e_full/scenario_protocols.rs`、
> `tests/e2e_full/scenario_fault_isolation.rs` 里有大量 milky/satori 字样
> ⇒ 协议层公开面在集成测试里确实被碰过」

逐文件核实结果：

1. `crates/nyanyabot/tests/protocol_semantics.rs`（838 行）：**造型函数一行都没跑**。
   `grep -cE 'MilkyAdapter|SatoriAdapter|serve_milky|serve_satori|TcpListener'` = **0**。
   该文件用的是文件内自定义的 `FakeAdapter`（L32-L131）自己 `impl ProtocolAdapter`，
   `call()` 直接返回硬编码 `data`，从不构造真实适配器，也没有任何网络监听。
   文件里的 milky/satori 字样是 `ProtocolKind` 枚举、能力清单文案与
   `is_unsupported_action` 的错误字符串。派单里「大量字样 ⇒ 被碰过」这条推理不成立。
2. `tests/e2e_full/scenario_protocols.rs`（295 行）：**0 处** `"data"` / `"retcode"` /
   `"status"` 断言（grep 无命中）。它断言的是出站请求 body 的 method 名与 params、
   以及宿主日志文本，方向是入站翻译 + 出站请求，与响应造型无关。
3. `tests/e2e_full/scenario_fault_isolation.rs`（695 行）：造型函数**确实执行**
   （`/full_native get_msg ...` 不带 `native:` 前缀 ⇒ 走 `ProtocolRegistry::call`
   ⇒ 适配器 `call` ⇒ `shape_onebot_data`），但**没有任何一条断言看过造型后的 `data`**。
   唯一贴近的是 L436 `failed["data"].is_null()`，而它落在失败分支上 —— 两个 `mod.rs`
   都有 `if response.status == "ok"` 守卫（`milky/mod.rs:132`、`satori/mod.rs:341`），
   失败时根本不调用造型函数；L468 的 `ob["data"]["user_id"]` 属于 OneBot 链路，
   OneBot 适配器不调 `shape_onebot_data`；L451 / L663 的 `caps["data"]` 是
   `get_capabilities`，由注册表构造，也不在造型表内。

因此本轮的实际处境是：**这对文件在集成层的断言覆盖为零**（比派单描述更弱），
但在模块内单测层的覆盖**显著强于**「非对称风险无人看守」的直觉（比派单描述更强）。
真正的价值不在「补 47 条之外再补几条」，而在 §1.1 那 4 个缺口 —— 其中 2 个（G1、G4）
经变异证明「生产码怎么改都不会红」，另 2 个（G2、G3）是两协议对同一 OneBot
action 给出**语义不同**的字段而此前无人写下这个分歧。

顺带一条与本轮相关的观察（未处理，仅登记）：两个 fake（`fake_im::serve_milky`
L756 / `serve_satori` L914）共用 `persona_dispatch`，后者按 OneBot 动作名精确匹配，
协议侧记录到的 `api/xxx`、`a.b.c` 名字全部落 `_ => json!({})` 分支。
这意味着即便将来解禁 `tests/e2e_full/**`，只要不改 fake，
在 e2e 层也测不到任何真实原生形状分支 —— 这对「协议造型」而言是结构性死角，
建议后续单独立项。

---

## 6. 停手信号

**当前无变异在飞。** 全部 11 次变异调用均已同步返回并各自完成还原，无后台任务残留，
无被杀命令，无待还原状态。

### 6.1 每个变异体的还原原文（`RESTORED_OK` 由 `cmp -s $SAVE $FILE` 打印）

```
RESTORED_OK  M1-milky-admin-as-owner
RESTORED_OK  M2-milky-unknown-scene-to-group
RESTORED_OK  M3-milky-send_result-key
RESTORED_OK  M4-milky-list_at-drop-bare-array
RESTORED_OK  M5-satori-member_count-read-from-payload
RESTORED_OK  M6-satori-direct-flag-flip
RESTORED_OK  M7-satori-group_id-key-order
RESTORED_OK  M8-satori-drop-ms-to-seconds
RESTORED_OK  M9-milky-group-scene-adds-nested-group_id-fallback
RESTORED_OK  M9R-milky-group-scene-adds-nested-group_id-fallback
RESTORED_OK  M4R-milky-list_at-drop-bare-array
RESTORED_OK  M10-milky-pick_text-drop-stringify
```

（12 行对应 12 次调用：M1-M10 共 10 次，加 M9、M4 的补测后复放 2 次。）

### 6.2 停手时的文件指纹

```
efcc7eaf90431b6fccf4c0aad12388c9287720e9150c56d035635e4905f2256b  crates/nyanyabot/src/protocol/milky/response.rs
ffe03daa99cdeeb5e3593038fc26d898762a0109c134126e773163024469de88  crates/nyanyabot/src/protocol/satori/response.rs
```

### 6.3 残留变异扫描（5 个 mutant 特征串，全部应为 0）

```
grep -c 'Some(_) => String::new()'            milky/response.rs  -> 0
grep -c '"admin" => "owner"'                  milky/response.rs  -> 0
grep -c 'max(pick_int'                        milky/response.rs  -> 0
grep -c 'let direct = channel_type != CHANNEL_DIRECT'  satori/response.rs -> 0
grep -c 'get("member_count")'                 satori/response.rs -> 0
```

### 6.4 停手时的 `git diff --numstat 7e77a3a` 原文

```
382	0	.agents/docs/tooling-fix-verify-prod-untouched.md
350	0	crates/nyanyabot/src/protocol/milky/response.rs
347	0	crates/nyanyabot/src/protocol/satori/response.rs
285	22	scripts/verify-prod-untouched.py
84	42	scripts/verify-snapshot-untouched.py
```

（前 3 项删除列为 0；后 2 项属另一路 agent。本报告文件 `.agents/docs/testing-round-11-response-pair.md`
为新建文件，不在 diff 数字内，未 commit。）

### 6.5 停手时的最终一次全量验证

```
test result: ok. 941 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;
CLIPPY_RC=0
FMT_ALL_RC=0
verify-prod-untouched.py: OK ... SCRIPT_RC=0
```

未 commit、未 push、未 stash、未 checkout。工作区保留改动供父代理复核。

---

## 附：本轮新增测试清单

`crates/nyanyabot/src/protocol/milky/response.rs`，模块 `pair_parity_tests`（L687-L1025）：

| 行号 | 测试 | 钉住的缺口 |
| --- | --- | --- |
| 727 | `shaped_table_rebuilds_every_covered_action` | 10 个 action 的完整产出对象 |
| 806 | `actions_outside_the_table_are_passed_through_byte_identical` | 表外 13 项逐字节透传 |
| 838 | `only_the_group_scene_gets_a_role_and_the_others_stay_empty` | G2（空串侧）+ `sender` 键集合 |
| 877 | `malformed_and_out_of_range_ids_degrade_to_zero_or_wrap` | G3（零哨兵侧）+ 溢出 |
| 926 | `empty_null_and_unicode_inputs_keep_the_output_shape_stable` | null / 空表 / 裸数组 / unicode |
| 989 | `group_scene_group_id_is_taken_from_peer_id_only` | G4（由 SURVIVED 逼出） |

`crates/nyanyabot/src/protocol/satori/response.rs`，模块 `pair_parity_tests`（L757-L1094）：

| 行号 | 测试 | 钉住的缺口 |
| --- | --- | --- |
| 797 | `shaped_table_rebuilds_every_covered_action` | 与 milky 同构的 10 行对照表 |
| 881 | `actions_outside_the_table_are_passed_through_byte_identical` | 同一份表外清单 |
| 913 | `every_sender_without_a_member_object_gets_the_member_role` | G2（member 侧）+ `sender` 键集合 |
| 978 | `type_mismatched_ids_fold_to_a_hash_instead_of_the_missing_sentinel` | G3（哈希正数侧）+ 溢出对称 |
| 1030 | `member_counts_present_in_the_payload_are_still_reported_as_zero` | G1 + 群成员键集合 |
| 1057 | `empty_null_and_unicode_inputs_keep_the_output_shape_stable` | null / 空表 / unicode |
