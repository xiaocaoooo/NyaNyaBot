# 第十轮铺量：`protocol/milky/translate.rs` 边界与类型判别测试

- 执行：第十轮子代理
- 基线：`5aaa33e`（分支 `review-fixes`）
- 工作目录：`/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt`
- 唯一改动文件：`crates/nyanyabot/src/protocol/milky/translate.rs`（**纯追加**，`git diff --numstat 5aaa33e` = `1206  0`）
- 并行说明：同一 crate 内另有第九轮 agent 在写 `crates/nyanyabot/src/pluginhost/process.rs`。本轮**从未**对该文件发起任何写操作；下文凡全仓口径的计数均已剔除它。

## 0. 一句话结论

这个文件不是"覆盖很薄"，而是"只覆盖了正常形状"：原有 24 个测试全部走 happy path 且断言精确（无一条弱断言），
但**缺字段补 0、数字/字符串/null 的可区分性、群与私聊互斥、降级段静默消失**这四类边界一个都没人看守。
本轮新增 47 个测试（模块内 24 → 71），把这四类钉住，并修正了父代理任务书里 3 处与本文件实际不符的前提。

## 1. 验收命令与输出原文

| 命令 | 结果 |
| --- | --- |
| `cargo test -p nyanyabot --lib protocol::milky::translate` | `test result: ok. 71 passed; 0 failed; 0 ignored; 0 measured; 858 filtered out; finished in 0.01s` |
| 同上，第 2 次 | `test result: ok. 71 passed; 0 failed; 0 ignored; 0 measured; 858 filtered out; finished in 0.00s` |
| 同上，第 3 次 | `test result: ok. 71 passed; 0 failed; 0 ignored; 0 measured; 858 filtered out; finished in 0.00s` |
| `cargo clippy -p nyanyabot --all-targets -- -D warnings` | `RC=0`（日志中 `translate.rs` 出现 **0** 次；3 条 warning 全来自 `Cargo.toml` 的既有 manifest 告警 `axum-extra`/`futures`/`tower-http`） |
| `python3 scripts/verify-prod-untouched.py "$PWD" 5aaa33e` | `OK: 已核对 2 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与基线 5aaa33e 逐字节一致`，`RC=0` |
| `git diff --numstat 5aaa33e -- crates/nyanyabot/src/protocol/milky/translate.rs` | `1206	0	crates/nyanyabot/src/protocol/milky/translate.rs` |
| `cargo fmt --all --check` | `RC=0` |
| `python3 scripts/check-test-discipline.py 5aaa33e` | `新增测试 62 个，可疑 0 项`，`RC=0` |

### 基数自证（口径警告 #8：凡给出 0 必须附基数与反证）

- 测试数用 cargo 自己的 `--list` 复核，不用 grep 数源码：
  `-- --list protocol::milky::translate` → **71**；`-- --list protocol::milky::translate::edge_tests` → **47**（本轮新增）。
  反证 A：`-- --list protocol::milky::translate::zzz` → **0**（证明该管道能正确产出 0，前面的 0 不是命令写错）。
  反证 B：更宽的 `-- --list protocol::milky` → **147**（严格大于 71，证明过滤词真的在生效）。
  `71 - 47 = 24`，与开工时 `grep -c '#[test]'` 的 24 独立吻合。
- `check-test-discipline.py` 的 62 = 我的 47 + 第九轮的 15；`verify-prod-untouched` 的"2 个文件"= 我的 + `process.rs`。**全仓口径本轮互相污染，判读只看自己那一条。**
- 复算了父代理的三个数字：本文件 **1541 行**（`wc -l` 报 1540，因末行有换行；StructView 与 git 均按 1541）、**24 个测试**、**20 个私有 fn**。
  20 个私有 fn 名在测试区（原 1083-1541 行）出现次数**确实全为 0**（逐个 `grep -c` 复核，附基数：该区间含 24 个 `#[test]`）。

### 对父代理任务书的三处修正（我复算后的事实）

1. **`mod translate` 是 `pub mod`，不是私有模块**（`protocol/milky/mod.rs:23`）。文件内 5 个 `pub fn`
   （`translate_event`/`segments_from_milky`/`segments_to_milky`/`segments_to_cq`/`translate_action`）
   可被集成测试直接触达。所以"私有 helper ⇒ 无人看守"的推论路径在这里不成立，
   真正的判据退回到父代理自己列的第 4 条：**读现有测试断言了什么**。结论见下。
2. **`message_seq` 没有回退链**。任务书猜的 `seq` / `message_seq` / `real_seq` 回退链**不存在**：
   `translate_message` 只读 `message_seq`（`translate.rs:260`），`real_seq` 是**输出**键而非输入别名。
   我把"没有回退"这件事本身钉成了测试（见 §3 D2）。
3. **`native:milky.*` 吞上游失败与本文件无关**。已核：`milky/mod.rs:138-141` 的 `call_native` 直接返回
   `response.data`（同文件的 `call` 在 132-134 行**有** `status == "ok"` 判据，`call_native` 没有），
   再被 `protocol/mod.rs:377-386` 包成 `status:"ok"`。`translate_*` 是纯函数，只产 endpoint+body，
   **拿不到 response**。所以这一条我没有在本文件写任何"顺手钉住"的断言 —— 那会是假断言。

## 2. 原有 24 个测试的实际覆盖面（先读再判断）

已看守：群/私聊/临时三种场景的正常翻译、5 类 notice、2 类 request、`bot_offline`、未知事件返回 None、
`send_group_msg`/`send_private_msg`/`send_msg` 分派、CQ 合成与转义、段数组双向 roundtrip、
`json`/`file` 段降级、本地路径转 `file://`、`delete_msg`/群管理/表情回应/上传文件/无参 action/`get_msg` 缺对端/不支持 action/群转发。

未看守（本轮补齐的对象）：任何**字段缺失或类型异常**的输入、`notice_peer_pin` 整个函数（此前 0 覆盖）、
`friend_recall` 分支、`lift_ban` 分支、`approve`/`leave` 的 0 值判别、`is_add` 等布尔的**默认值方向**、
入站 12 种段类型里的 9 种、`build_forward` 的无 `data` 包裹形态、`get_forward_msg` 的回退链、
`media_uri` 的 url/file 优先级、以及所有"整段消失"类降级的**警告序号**。

## 3. 新增 47 个测试：每条锁住的真实故障

按"用户看得见的症状"分组，不写"覆盖了 xx 函数"。

### A. 缺字段补 0 —— 宿主去重被整体绕过（3 条）

| 测试 | 锁住的故障 |
| --- | --- |
| `missing_peer_sender_seq_are_filled_with_zero_not_dropped` | Milky 重发同一条消息时机器人**重复应答**。缺 `peer_id`/`sender_id`/`message_seq` 的帧不丢弃而是补数字 0，且 `real_seq`/`group_id` 键必须存在；宿主 `dispatch/mod.rs:71-72` 的去重前置条件是 `group_id > 0 && real_seq > 0` ⇒ 补 0 的帧绕过守卫 |
| `absent_null_and_zero_ids_produce_identical_translation` | 缺字段、`null`、显式 `0` 三种上游形态译出的 id 形状**完全相同** ⇒ 任何"只在缺字段时拒收"的补丁都挡不住另外两种；这是对将来边界拒收方案的硬约束 |
| `message_seq_has_no_alias_fallback_seq_is_ignored` | 上游把序号字段改名成 `seq`（或只回填 `real_seq`）后**去重静默失效**、重复应答。钉住"本文件没有别名回退" |

### B. 数值型判别字段的类型判别（5 条）

| 测试 | 锁住的故障 |
| --- | --- |
| `string_typed_ids_resolve_to_the_same_numbers` | 上游把 id 传成 JSON 字符串时**回错对象**并重复应答。若有人把 `as_i64` 收窄成只认数字，这些 id 全部静默变 0（退化成 A 组的绕过） |
| `id_whitespace_is_trimmed_but_unparseable_ids_become_zero` | 脏 id 一律变 0 且不报错。钉住不对称：字符串 `"12.5"` → 0，而 JSON 浮点 `12.5` → 12 |
| `float_ids_truncate_toward_zero_and_saturate_out_of_range` | 浮点 id 静默丢小数位（发送者变成另一个人）；超出 i64 时**饱和成 `i64::MAX`** 而不报错 |
| `numeric_message_scene_degrades_a_group_message_to_private` | **群消息被当私聊**：`message_scene` 是数字 1 / 0 / null 时 `str_field` 取空 ⇒ 走 `_` 分支 ⇒ `private`/`friend`，且 `group_id` 被清成 0，用户在群里看不到应答 |
| `card_and_title_params_accept_numbers_while_reason_string_field_does_not` | 两个取值助手对数字结果相反：`param_string` 把数字转字符串（名片 `"123"`），`str_field` 当字段不存在（`reason` 丢失）。混用会让"改名片为数字"静默清空名片 |

### B′. 判别字段的 0 值等价性与默认值方向（2 条）

| 测试 | 锁住的故障 |
| --- | --- |
| `unparseable_is_add_defaults_to_true` | 用户**取消**表情回应被上报成"新增表情回应"。`is_add` 走 `bool_field`，解析失败（如 `"maybe"`）时默认 **true**，与同文件 `is_mute`/`is_filtered` 的默认 false 方向相反；同时钉住 `"0"`/`0`/`"no"`/`false` 四种关闭形态都要真判成 false |
| `zero_operator_reads_as_self_leave_and_zero_invitor_as_self_join` | **管理员踢人被记成主动退群**，群流失统计与"谁踢的"审计全错。判别用的是 `operator_id`/`invitor_id` 的真值，显式 `0` 与缺失等价；字符串 `"8"` 必须仍判成踢人 |

### C. 群与私聊的互斥性（5 条）

`missing_or_unknown_scene_keeps_the_message`（未知场景宁可降级成私聊也**不丢消息**）、
`group_message_without_member_card_defaults_role_to_member`（缺成员资料时 `role` 回落 `"member"`，否则插件权限判定失效、管理员命令被当普通成员拒绝）、
`temp_scene_without_source_group_does_not_invent_group_id`（缺来源群时不伪造群号，否则"本群专用命令"被错误放行）、
`peer_pin_group_and_private_ids_are_mutually_exclusive`（置顶通知同时填群号与私聊号 ⇒ 事件被投给错误会话；该函数此前 0 覆盖）、
`private_recall_forces_group_id_to_zero`（私聊撤回被当群撤回，带着 `group_id=0` 在群里广播）。

### D. 幂等键与时间（4 条，全部零墙钟）

`event_time_falls_back_to_message_time_without_any_wall_clock`（时间戳显示成 1970 或与内容不一致；
三级优先：事件级 > 消息级 > 0，全部来自输入 JSON）、
`essence_and_reaction_events_emit_real_seq_equal_to_message_id`（宿主去重与 `message_id` 回填都读 `real_seq`，漏发即绕过守卫；
顺带钉住缺 `is_set` ⇒ `delete` 的方向）、
`self_id_hint_is_used_only_when_the_event_omits_it`（多账号实例下事件被归到错误账号）、
`mute_without_duration_reads_as_lift_ban`（**方向反转**：缺 `duration` 的禁言通知被报成"解除禁言"）。

### E. 出站段降级与"整段消失"（9 条）

`non_numeric_at_degrades_to_text_and_numeric_forms_are_accepted`（`@群管` 变裸文本可接受，但数字 qq 被误判 ⇒ @ 变成文字，被 @ 的人收不到提醒）、
`unparseable_reply_and_unknown_segment_are_dropped_with_exact_reasons`（引用回复**整段消失**变普通消息；缺 `type` 的段静默消失）、
`warning_index_tracks_input_position_not_output_position`（日志说"#1 被丢弃"而实际丢的是第 3 段 ⇒ 排障指错段；丢弃不得让后续序号前移）、
`media_uri_prefers_url_only_when_url_is_already_a_uri`（url/file 同时存在时挑错 ⇒ 本地文件被当远程 URL 发送失败，或 CDN 地址被换成本机路径让用户收到坏图。四种组合逐个钉，含"url 不是 URI 时 file 优先，即使 url 是可用绝对路径"）、
`media_segment_without_any_source_is_dropped_silently_from_payload`（图片整段消失且**不得**降级成空 text 占位）、
`scheme_handling_is_case_sensitive_and_relative_paths_get_file_scheme`（相对路径原样交给 Milky ⇒ 发送失败；大写 scheme 不被识别成 URI ⇒ 被补成坏链接）、
`video_and_record_map_uri_and_omit_empty_optional_fields`（无封面时塞 `thumb_uri:""` 会被 Milky 严格校验**整条拒收**）、
`image_optional_fields_are_passed_through_only_when_present`（表情包 `sub_type` 丢失后按大图渲染；空 `summary` 触发校验失败）、
`face_segment_id_is_stringified_and_is_large_defaults_false`（`face_id` 必须是字符串否则表情发不出去）。

### F. 入站段：内容不静默丢失（4 条）

`unknown_inbound_segment_becomes_visible_placeholder_not_nothing`（新段类型表现为"消息缺一块"，现状是留 `[milky:类型名]` 可见占位）、
`inbound_media_without_temp_url_uses_resource_id_and_omits_zero_dimensions`（只有 `resource_id` 时图裂；`width=0` 若透传客户端按 0 尺寸渲染 ⇒ 图片"看不见"）、
`inbound_at_reply_and_face_carry_the_shapes_plugins_parse`（回复段 id 必须是字符串序号，否则插件比对不上；缺 `user_id` 的 mention 变成 `qq="0"` 钉住现状）、
`rich_inbound_segments_keep_their_payload_out_of_the_bitbucket`（markdown / market_face / light_app / xml / file / forward 六种载荷字段名，丢了就是空白卡片）。

### G. CQ 码形状（2 条）

`cq_code_skips_typeless_segments_and_omits_empty_attributes`（`url=` 这类空值属性会让 `plugin-common` 的手写解析器切出空字段 ⇒ 整条 `raw_message` 解析错位、命令前缀匹配不上）、
`cq_code_renders_non_string_scalars_and_escapes_attribute_values`（属性值里的 `,` `]` 不转义会提前闭合 CQ 段，把后半截内容暴露成裸文本）。

### H. 出站 action 的取值链与默认值方向（13 条）

`forward_node_without_data_wrapper_and_without_nickname_falls_back_to_user_id`（转发记录发送者显示空白）、
`forward_without_any_node_is_dropped_rather_than_sent_empty`（空 forward 段发出去 = 对方收到空白卡片）、
`get_forward_msg_prefers_id_then_falls_back_to_forward_id`（本文件**唯一真实存在的回退链**；取空 ⇒ 用户"看转发记录"得到空列表）、
`emoji_reaction_falls_back_to_code_and_defaults_is_add_true`（只传 `code` 时 reaction 取空 ⇒ 回应失败；缺 `set` 时取消回应变成"再点一次"）、
`whole_group_mute_defaults_to_muting_when_enable_is_absent`（默认值改反 ⇒ 管理员的"禁言"命令变成"解禁"且无报错）、
`kick_reject_add_request_defaults_to_false_but_accepts_strings`（默认值决定踢人后是否**永久**拒绝再加，必须保守）、
`action_name_is_trimmed_and_error_reports_the_trimmed_name`（多带一个空格的 action 名时好时坏）、
`send_group_msg_without_group_id_still_dispatches_with_zero`（群号缺失时请求照发并带 `group_id=0`）、
`send_msg_routes_numeric_and_string_zero_message_type_to_different_endpoints`（**同一个意图被发到两个会话**：数字 `message_type:0` 视为缺失 ⇒ 按群号推断 ⇒ 正确进群；字符串 `"0"` 非空 ⇒ 判为非群 ⇒ 发到 `user_id=0` 的私聊，群号 42 被丢弃）、
`get_msg_resolves_private_peer_and_names_message_type_in_the_error`（查私聊消息被当群消息查 ⇒ "引用一条消息让机器人看"失败）、
`upload_group_file_derives_name_from_uri_and_keeps_query_string`（文件名取成 `a.zip?t=1` 或空串 ⇒ 用户无法保存）、
`read_only_and_profile_actions_map_their_ids`（4 个只读 action 此前无人看守，群号丢失表现为"查群成员永远返回同一个群"）、
`string_message_is_sent_as_one_text_segment_and_cq_codes_stay_literal`（`message` 传纯字符串时静默不回；或把用户想发的字面 CQ 文本当语法解析掉）。

> 分组对账（逐条比对 `cargo test --lib -- --list protocol::milky::translate::edge_tests` 的 47 个测试名）：
> A 3 + B 5 + B′ 2 + C 5 + D 4 + E 9 + F 4 + G 2 + H 13 = **47**，与本节列出的名称一一对应、无重复无遗漏。
> 这份对账是**第二稿**：初稿把 H 组写成"11 条 / 列出 14 条名称"，并且整条漏掉了
> `unparseable_is_add_defaults_to_true` 与 `zero_operator_reads_as_self_leave_and_zero_invitor_as_self_join`
> —— 我拿 `--list` 的实际输出复算才抓到，见 §7 第 5 条。

## 4. 缺陷清单（严格三档，不合并成"发现漏洞"）

### 已证（本轮实跑通过 = 代码今天就是这个行为）

1. `translate.rs:1048` `i64_field` 对**缺失 / `null` / 显式 0** 三种输入产出完全相同的数字 0，且产出的键必然存在。
2. `translate.rs:1039-1045` `str_field` 只认 JSON 字符串；数字值等价于"字段不存在"。
   后果（已证行为）：数字 `message_scene` ⇒ 群消息译成 `private`，`group_id` 清 0。
3. `translate.rs:1052-1059` `param_string` 与 `str_field` 对同一数字值结果相反（`"123"` vs `""`）。
4. `translate.rs:705-711` `send_msg` 对数字 `message_type` 与字符串 `"0"` 路由到**不同端点**（群 vs 私聊）。
5. `translate.rs:198` `is_add` 解析失败默认 **true**；`:222` `is_mute`、`:61` `is_filtered`、`:111` `is_set` 默认 **false**；`:829` `enable`、`:864` `set` 缺失默认 **true**。同一文件内布尔兜底方向不一致。
6. `translate.rs:260` `message_seq` 无别名回退；输入里的 `seq`/`real_seq` 被完全忽略。
7. `translate.rs:205` `duration` 缺失或为 0 ⇒ `sub_type = "lift_ban"`（与"禁言"语义相反）。
8. `translate.rs:1000-1004` `is_uri` 大小写敏感：`HTTP://cdn/a.png` ⇒ 产出 `file://HTTP://cdn/a.png`。
9. `translate.rs:1030-1037` `base_name` 保留查询串：`a.zip?t=1`。
10. **工具缺陷（已证）**：`scripts/verify-prod-untouched.py` 的 `strip_cfg_test` 按字符配平大括号，
    **不识别字符串字面量与注释**。测试里出现不配平的 `{`/`}`（例：断言字面量 `"[CQ:at,qq=1]}"`）会让它提前结束剥离，
    把测试模块尾部误判成生产代码改动 —— 我实际撞上一次：`verify-prod-untouched` RC=1，而 `numstat` 删除列为 0、
    基线 1541 行逐行等于当前前 1541 行。本轮靠"不在字面量/注释里放孤立花括号"规避，并在 §3-E 的注释里留了警示。
    该脚本属禁碰范围，**我没有修改它**。

### 静态推断（读了两侧代码，但我没有端到端复现）

11. **补 0 帧绕过宿主去重 ⇒ 重复应答**。链路：`translate.rs:1048` 补 0 → `dispatch/mod.rs:65,71-72` 要求
    `group_id > 0 && message_seq > 0`。我核到了两侧代码条件成立；"已端到端复现"是父代理会话的结论，
    **我没有复现**，因此不写成已证。
12. `media_uri` 的 `file://` 兜底会让"上游给了相对路径"变成一次必然失败的远端拉取 —— 行为已证（第 8 条同源），但"上游真会发相对路径"未证。

### 未证（我不下结论的部分）

13. Milky 上游**实际**是否会发缺 `peer_id`/`message_seq` 的帧。没有抓包、没有真协议端，
    这是"补 0 是否可被真实触发"的关键未知。补 0 的可达性未证 ⇒ 上面第 11 条的严重性不能定级。
14. 数字 `message_scene` / 数字 `duration` 是否真实出现在上游报文里（我的测试钉的是"若发生则表现为何"）。
15. `native:milky.*` 吞失败是否与本文件任何判定耦合 —— **已核实为不耦合**，因此本文件未为其写任何断言。

## 5. 结构缺陷（测不到的分支：位置 + 为何不可测 + 建议缝）

1. **上游失败被压成 `ok/data:null`**
   位置：`crates/nyanyabot/src/protocol/milky/mod.rs:138-141`（`call_native` 无 `status` 判据，对照同文件 `call` 在 132-134 行**有**）
   ＋ `crates/nyanyabot/src/protocol/mod.rs:377-386`（无条件包成 `status:"ok"`）。
   为何本文件测不到：`translate_action` 只返回 `(endpoint, body)`，输入里没有 response，
   任何在此文件写的"失败被吞"断言都必须自己伪造 response 形状，等于测我自己编的代码。
   建议缝：在 `milky/mod.rs` 抽纯函数 `fn native_should_report_error(status: &str, data: &Value) -> bool`，
   单测它；`call_native` 调用它。**不要改 `translate.rs`。**

2. **补 0 帧无法在边界拒收**
   位置：`translate.rs:256-260`（`translate_message` 取 id）＋ `:1048`（兜底值）。
   为何测不到"应当拒收"：当前无任何配置/特性开关能让同一输入走两条路径，
   本轮只能钉住"补的是 0"这一事实，不能同时钉"应该拒收"（那是需求不是行为）。
   建议缝：`translate_message` 已是 `Option<Value>` 返回类型 —— 拒收只需在 260 行后加一次校验，
   **不需要改签名**，因此这条不是"不可测"，而是"需要先有决策"。

3. **`translate.rs:270` 的 time 回落判据是 `time != 0`**
   显式 `time: 0` 与缺失不可区分。行为已证（§3 D 组），但"应当区分"缺语义定义，故不写成缺陷。

4. **墙钟**：本文件**不含任何** `chrono`/`SystemTime`/`Instant::now`/`now_ms` 调用
   （`grep -c` = 1，唯一命中是我自己在 1895 行写的注释；基数对照：本文件 25 个 fn 声明）。
   所以任务书警告的"chrono 不受虚拟时钟控制"在本文件**不构成阻塞**，全部时间断言均由输入 JSON 驱动、天然确定。
   本轮没有使用 `start_paused`、没有固定 sleep。

## 6. 变异自检

窗口（生产码改动全部落在单条命令内，命令含 `trap 'cp ... EXIT INT TERM'` 兜底还原）：

- `23:05:17 → 23:05:18`：首轮 9 个变异 **全部 UNKNOWN** —— 我给 `cargo test` 传了**两个位置参数**
  （模块前缀 + 测试名），cargo 立即报 unexpected argument 退出，**变异根本没跑**。见 §7。
- `约 23:06 → 23:08:45`：单条变异诊断（`i64_field` 兜底 0 → -1），cargo 真跑 2m25s
  （stderr 含 `Blocking waiting for file lock on build directory`，锁属第九轮）。**父代理 23:07-23:08 采到的 `-1`/line 1077 差异即此窗口。**
- `23:08:59 → 23:10:45`：正式 6 个变异。

| 变异体 | 结果 |
| --- | --- |
| `as_i64` 去掉字符串分支（`Value::String(s) => s.trim().parse().ok(),` → `Value::String(_s) => None,`） | **KILLED** |
| 表情回应 `is_add` 默认 `true` → `false` | **KILLED** |
| `reply` 丢弃警告序号 `{idx}` 写死成 `0` | **KILLED** |
| `send_msg` 的 `message_type` 由 `str_field` 改 `param_string` | **KILLED** |
| `notice_peer_pin` 群场景 `"group_id": if is_group { peer_id } else { 0 }` → `peer_id` | **KILLED** |
| `i64_field` 兜底 `0` → `-1`（单条诊断窗口） | **KILLED**（断言左值变 `[Number(-1);4]`） |
| `media_uri` 的 `let raw = if is_uri(&url) \|\| file.is_empty() {` → `let raw = url; if false {` | **COMPILE-FAIL，变异无效**（我的改法破坏语法，不是测试漏抓） |

还原证明：每次变异后 `cp` 回写 + 全模块 `RESTORED_IDENTICAL = True` + `cmp /tmp/translate.orig <file>` = **IDENTICAL**；
命令结束后 `git diff --numstat` 仍为 `1206  0`；最强口径是逐行比对 —— 基线全部 1541 行与当前文件前 1541 行**逐行相等（True）**，
第 1077 行两侧均为 `        Value::String(s) => s.trim().parse().ok(),`。

## 7. 我被实跑推翻的假设

这一节是本轮最有价值的部分 —— 5 项里全部是我的错或被我的错放大，且**全部由实跑/实测复算纠正，不是靠推理想通的**。

1. **"字符串 `message_type: 0` 与数字 0 表现一致"** → 错。首跑失败：
   数字 0 走 `str_field` 取空 ⇒ 退回按 `group_id` 推断 ⇒ `send_group_message`（我断言了 `send_private_message`）。
   真相比我猜的更有意思：**数字 0 和字符串 `"0"` 路由到不同端点**，这才是值得钉的不对称（§4 第 4 条）。
2. **"`url` 是相对名、`file` 是绝对路径时会告警"** → 错。首跑失败（`left: 0 right: 1`）。
   我把"被丢弃的 url"和"最终选中的 raw"混为一谈：告警只在**选中的那个值**既非 URI 又非绝对路径时才发。
   改成按实测断言：该组合 0 条告警，并补了"只有相对 url"的形态去命中真正的告警分支。
3. **"单条命令 = 毫秒级变异窗口"**（这是父代理的规矩，我照做后才发现不成立）→ 错。
   命令里含 `cargo test`，一次 30s～2m25s，**窗口长度 = 命令时长**，外部无法区分"变异中"与"真改了生产码"。
   父代理已认领这条调度漏洞并改了协议；我这轮的采样冲突就是实证。
4. **"`verify-prod-untouched.py` 报我的文件 = 我改了生产码"** → 我一开始也是这样怀疑自己的。
   实际是脚本的字符串不感知配平器撞上我一个字面量里的孤立右花括号（§4 第 10 条）。
   讽刺的是我**第一版解释注释里又写了一个孤立 `}`**，第二次 RC=1 是注释触发的 —— 同一把刀割了两次。
5. **我自己报告里的测试分组计数** → 错。初稿把 H 组写成"11 条 / 列出 14 条名称"，并且整条漏掉了 2 个测试
   （`unparseable_is_add_defaults_to_true`、`zero_operator_reads_as_self_leave_and_zero_invitor_as_self_join`），
   分组名册实际只有 45 条却自称 47。是拿 `cargo test --lib -- --list` 的真实输出逐条比对才发现的。
   教训：**报告里的任何计数都必须用被测系统自己的输出对账（`--list`），不能数自己写的 markdown。**

## 8. 我明确没做的事（空手也要喊）

1. **没有一行生产码改动**。不改语义、不加 `pub`、不抽函数、不改签名。§5 的三条按结构缺陷上交。
2. **没有新建 `.rs` 文件**；没有在已有 `mod tests` 里改任何行，新增用的是**独立模块名 `edge_tests`**
   （同名会撞，这是"只能追加"约束下的必然选择，不是风格偏好）。
3. **没有复现"重复应答"端到端**，没有起协议端、没有抓包。所以 §4 第 11 条只到静态推断，
   第 13 条（补 0 是否可被真实触发）**本轮未证，我不替它背书**。
4. **没有为 `native:milky.*` 吞失败写任何断言**。它不在本文件，硬钉就是假断言。位置已交 §5.1。
5. **没有碰** `pluginhost/process.rs`、`tests/e2e_full/**`、`scripts/*.py`（含 §4 第 10 条那个我刚证实的缺陷）、
   `crates/xtask`、六个插件 crate、`Cargo.toml`。**尤其：`Cargo.toml` 本轮零改动 —— `verify-prod-untouched` 只看 `*/src/*`，看不见 manifest，特此单独自报。**
6. **没有 commit、没有 push、没有跑 `./scripts/ci-test.sh`**。
7. **没有跑全 lib 测试**，也没有格式化 `process.rs`（`cargo fmt -p` 会连它一起改）。格式只作用于我这一个文件：
   `rustfmt --edition 2024`，且格式化前已证明 24 处差异锚点全部落在 1593-2653 行（原文件止于 1541）。
8. **没有用 `start_paused` / 任何 sleep**；本文件无墙钟依赖，时间断言全部由输入 JSON 驱动。
9. **没有覆盖 4 个 `pub fn` 的部分组合**：`segments_to_cq` 的嵌套对象属性、`translate_event` 的
   `group_disband`/`group_name_change`/`group_whole_mute`/`group_nudge`/`friend_file_upload`/`friend_nudge`/
   `group_invited_join_request`/`group_invitation` 等**纯字段搬运**分支本轮未写测试 —— 它们只做 `i64_field`/`str_field`
   直取，风险已被 §3-B 的助手层测试覆盖；再逐事件重复是填数，不是加防线。这是取舍，不是遗漏。
10. **未解决项**：§4 第 10 条的脚本缺陷需要有人改 `scripts/verify-prod-untouched.py`（禁碰范围之外的人）；
    在那之前，任何在测试字面量里放不配平花括号的人都会被误判为"改了生产码"。
