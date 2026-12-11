# 文档 ↔ 测试 对照矩阵

> 目的：把 `.agents/docs/` 中的**每一条可验证契约**落到具体测试上，
> 使文档从「说明」变成「可回归的约束」。
>
> 维护方式：新增/修改文档中的行为描述时，必须同步更新本表并在「对应测试」列填上测试名。

## 一、总体覆盖

| 侧 | 单元测试 | 集成测试 | 黑盒 E2E |
|---|---|---|---|
`nyanyabot-connect` | 以实测为准（曾写 104）| 3（`tests/dual_process_e2e.rs`）| — |
`nyanyabot`（宿主） | 以实测为准（曾写 245）| 13+ 个集成测试二进制（`tests/*.rs`，ci-test.sh 第 3 层全含；曾写「282」）| `tests/e2e_full/` 场景（3.5 层，见 `e2e-production.md`；曾写「25」）|

> **本表刻意不写测试总数。** 本表的作用是「文档 ↔ 测试的映射是否齐全」，
> 而计数会随每轮补测增长——这里曾同时写着 104 / 245 / 282 / 25，**四个数字全部过期**。
> 取当前真实数量：
> `cargo test -p nyanyabot --lib`、`cargo test -p nyanyabot-connect --lib`、
> `grep -c '^async fn scenario_' crates/nyanyabot/tests/e2e_full/main.rs`，
> 或直接看 `./scripts/ci-test.sh` 的 `[ci-test]` 汇总行。

---

## 二、`connect-protocol.md`（协议规范）

| 契约 | 对应测试 |
|---|---|
帧格式 `u32 BE len + ciphertext` | `frame::tests::big_endian_length_prefix` |
帧往返编解码 | `frame::tests::roundtrip` |
空/半包不算错误（`.decode_frame` 返回 `None`） | `frame::tests::incomplete_prefix_returns_none_not_error`、`frame::tests::incomplete_body_returns_none_not_error` |
粘包：一帧解完剩余留给下一帧 | `frame::tests::trailing_bytes_are_left_for_next_frame` |
密文长度上下界（16 / 65535） | `frame::tests::too_short_ciphertext_is_refused`、`frame::tests::too_long_ciphertext_is_refused`、`frame::tests::declared_length_out_of_range_is_an_error` |
最大帧往返 | `frame::tests::max_sized_frame_roundtrips` |
`KKpsk0` 握手 + 双向通信 | `crypto::tests::handshake_and_bidirectional_traffic` |
重放帧必须解密失败 | `crypto::tests::replay_is_rejected` |
PSK 不一致则握手失败 | `crypto::tests::wrong_psk_fails_handshake` |
握手未完成不得转 transport | `crypto::tests::into_transport_before_finished_is_refused` |
密钥材料长度校验 | `crypto::tests::bad_key_lengths_are_rejected`、`crypto::tests::keypair_lengths_are_correct` |
明文上限 65519 | `crypto::tests::oversized_plaintext_is_refused` |
key_id 8 字节前导 | `session::tests::key_id_len_matches_protocol`、`link::tests::key_id_len_matches_protocol` |
未知 key_id 一律拒绝且不泄露存在性 | `link::tests::unknown_key_id_is_rejected_without_leaking`、集成测试 `unknown_key_id_is_rejected_over_real_tcp` |
分片：超过单帧上限时切块 | `fragment::tests::oversized_message_is_fragmented_and_round_trips`、`fragment::tests::small_message_is_not_fragmented` |
分片乱序重组 | `fragment::tests::oversized_message_is_fragmented_and_round_trips`（逆序喂入）|
分片重复幂等 | `fragment::tests::duplicate_piece_is_idempotent` |
分片资源上限（16 条 / 8MiB / 60s） | `fragment::tests::pending_message_limit_is_enforced` |
分片参数非法（`seq>=total`、`total==0`、坏 base64） | `fragment::tests::seq_out_of_range_is_rejected`、`fragment::tests::zero_total_is_rejected`、`fragment::tests::invalid_base64_is_rejected` |
分片 `total` 不一致则丢弃整条 | `fragment::tests::inconsistent_total_drops_the_message` |
心跳：收到 Pong 刷新时刻；收到 Ping 回 Pong | `link::tests::pong_updates_last_pong_and_ping_gets_reply` |
心跳超时断链 | 由 `server.rs` 循环实现，**无单测**（见 §五） |
链路断开后在途 `call` 立即失败 | `link::tests::in_flight_call_fails_fast_on_disconnect` |

## 三、`connect-implementation.md`（实现决策 I-001～I-008）

| 决策 | 对应测试 |
|---|---|
I-002 `Transport` 由 `Arc<Mutex>` 独占、方向内保序 | `crypto::tests::handshake_and_bidirectional_traffic`、`link::tests::end_to_end_handshake_event_and_call` |
I-004 `decode_frame` 用 `Option` 表达「未收全」 | 同 §二前三行 |
I-005 `bot_ids()` 用 `try_read` 不阻塞 | **无直接单测**（见 §五）|
I-006 握手失败不泄露 key_id 是否存在 | `link::tests::unknown_key_id_is_rejected_without_leaking` |
I-007 WebUI 只读且脱敏 | ⚠️ 「脱敏」部分**不成立**（详见 §十一 更正行：`GET /api/config` 会回吐明文 `webui.password`）。已断言的部分只有 `webui::tests::escape_handles_dangerous_chars`、`webui::tests::invalid_addr_is_rejected`，两者均为地址/转义校验，不覆盖密钥脱敏 |
I-008 多形态出站优先 HTTP API | `onebot_multi::tests::http_only_is_not_empty`、`onebot_multi::tests::call_without_any_form_fails` |

## 四、`connect-config-guide.md`（配置与配对）

| 契约 | 对应测试 |
|---|---|
`key_id` 为 16 位 hex | `config::tests::key_id_parses_hex`、`config::tests::key_id_wrong_length_is_rejected` |
`key_id` 支持大写 | `config::tests::key_id_accepts_uppercase_hex` |
`key_id` 前后空白被 trim | `config::tests::key_id_with_surrounding_whitespace_is_trimmed` |
非 hex 拒绝 | `config::tests::key_id_non_hex_is_rejected` |
密钥材料 base64 校验 | `config::tests::b64_decodes_and_reports_bad_input` |
配置文件缺失/非法 JSON 报错含路径 | `config::tests::load_missing_file_reports_path`、`config::tests::load_rejects_invalid_json` |
`webui` 段可省略 | `config::tests::webui_section_is_optional` |
只配正向 WS 时多形态字段为空 | `config::tests::onebot_multi_fields_default_to_empty` |
Milky/Satori 端点必须是 `http(s)://` | `milky::tests::ws_url_rejects_non_http_endpoint`、`satori::tests::https_endpoint_rejected`（下行 HTTP 只支持明文） |
WS 地址由 endpoint 派生 | `milky::tests::ws_url_is_derived_from_http_endpoint`、`satori::tests::ws_url_is_derived` |
Satori 的 `user_id` 播种 bot 列表 | `satori::tests::user_id_seeds_bot_ids` |

## 五、`connect-code-review.md`（缺陷回归）

| 已修复项 | 回归测试 |
|---|---|
反向 WS 旧连接误清新会话 | `onebot_multi::tests::old_connection_exit_does_not_clobber_new_session` |
宿主断线不清 `pending` | `link::tests::in_flight_call_fails_fast_on_disconnect` |
不支持 action 的失败语义 | `protocol::unsupported_action_tests::*`（3 个）|
Satori 缺 `real_seq` | `protocol::unsupported_action_tests::adapters_produce_same_plugin_facing_shape` |
超大消息被静默丢弃 | `oversized_event_is_fragmented_across_real_websocket`（宿主集成测试）|
转义不一致（`message` vs `raw_message`） | **仍未处理**，需产品决策（见 `connect-code-review.md` §2.1）|
HTTP `Transfer-Encoding: chunked` | **未处理**（见 §2.2）|

## 六、`onebot-transport.md`（抽象与路由）

| 契约 | 对应测试 |
|---|---|
四种 `TransportKind` 的 `as_str` | `onebot::transport::tests::priority_order_is_explicit`（间接）|
优先级 ReverseWs > ForwardWs > HttpApi > HttpWebhook | `onebot::transport::tests::priority_order_is_explicit`、`priority_prefers_reverse_ws_when_both_serve_same_bot` |
Webhook 仅入站、不能 call | `inbound_only_transport_cannot_call`、`webhook_is_the_only_inbound_only_kind` |
`self_id != 0` 路由到拥有它的传输 | `routes_to_the_transport_that_owns_the_bot` |
多传输 + 未知 bot → 报错 | `unknown_bot_with_multiple_transports_is_an_error` |
单传输 + `self_id == 0` → 允许 | `self_id_zero_with_single_transport_is_allowed` |
多传输 + `self_id == 0` → 报错 | `self_id_zero_with_multiple_transports_is_an_error` |
无传输 → 报错而非静默成功 | `no_transport_is_an_error_not_a_silent_ok` |
`all_bot_ids` 去重升序 | `all_bot_ids_are_deduped_and_sorted` |
`bot_transport` 取最高优先级 | `bot_transport_reports_highest_priority_kind` |

## 七、`onebot-transports-config.md`（四段配置）

| 契约 | 对应测试 |
|---|---|
默认只启用反向 WS | `config::tests::onebot_default_only_enables_reverse_ws` |
四段可并存 | `config::tests::onebot_transports_coexist` |
全空被拒绝 | `config::tests::onebot_all_empty_is_rejected` |
纯正向 WS 合法 | `config::tests::onebot_forward_ws_only_is_valid` |
各段默认值合理 | `config::tests::onebot_transport_defaults_are_sane` |

## 八、`decision-log.md`（加密决策）

| 契约 | 对应测试 |
|---|---|
采用 `KKpsk0`（1 RTT、双向认证、静态公钥不上线） | `crypto::tests::handshake_and_bidirectional_traffic` |
每对连接独立 PSK | `crypto::tests::wrong_psk_fails_handshake` |
重放必须失败 | `crypto::tests::replay_is_rejected` |
密钥轮换（计数器驱动） | `crypto::tests::counter_driven_rekey_keeps_both_sides_in_sync`、`mismatched_rekey_threshold_breaks_decryption`、`zero_threshold_disables_auto_rekey` |

## 九、`responsibility-boundary.md`（职责边界）

| 契约 | 对应测试 |
|---|---|
Connect 只做管道：事件原样包装成 `Message::Event` | `bridge::tests::event_wrapping_preserves_payload` |
下游事件必须已是 OneBot 形状（含 `raw_message` / `real_seq`） | `protocol::unsupported_action_tests::adapters_produce_same_plugin_facing_shape` |
业务失败透传、传输失败才报错 | `bridge::tests::business_failure_is_passed_through_not_treated_as_transport_error`、`bridge::tests::transport_error_becomes_failed_reply` |
`control/hello` 上报下游 bot 列表 | `bridge::tests::hello_lists_downstream_bots` |
宿主侧「插件无感」：跨协议同形 | `adapters_produce_same_plugin_facing_shape`、`get_capabilities_action_returns_registered_adapters` |

## 十、`plan-registry-decoupling.md`（registry 解耦）

| 契约 | 对应测试 |
|---|---|
`ProtocolRegistry` 聚合 `all_bot_ids` | `onebot::transport::tests::all_bot_ids_are_deduped_and_sorted`（传输层等价语义）|
不支持 action 统一失败 | `protocol::unsupported_action_tests::*` |
内建 `get_capabilities` 动作 | `get_capabilities_action_returns_registered_adapters` |

> 注：`lookup_group_name` / `all_bots` 的聚合语义目前**没有独立单测**（见 §十一）。

## 十之二、`e2e-production.md`（黑盒 E2E 场景，数量以该文档与实测为准）

> 本矩阵的场景 → 测试名映射即 `e2e-production.md` §二的「场景矩阵」全部行
> （本节旧版曾写死「25 行」，实际会随补测增长，故不再写数）。
> 每行的场景名就是 `#[tokio::test]` 测试函数名（`scenario_*`）。
> CI 跑法与预热/串行/Connect 缺失降级策略见 `ci-testing.md` §一 3.5 层。

| 契约（e2e-production.md 章节） | 对应测试 |
|---|---|
45 功能点 100% 覆盖 + FakeIM 三形态 | `e2e-production.md` §二 25 行矩阵逐一映射（`--test-threads=1` 串行全跑）|
失败路径必须 stop（§六.1） | `scenario_edge.rs` 4 场景已补 body 抽取 + 无条件 teardown（本轮 review 修复）|
1404 拦截绝不达模拟器 | `scenario_messages` 的 `probe_call` 不支持 action 路径 |
PG 落库优雅跳过 | `scenario_persist` 读 `NYANYABOT_TEST_DATABASE_URI` 不可达时跳过 |
去重语义 | `scenario_dedup`（同 real_seq 两次只处理一次）|
stats 递增 | `scenario_stats_increment`（两次 full_stat recv_count 严格递增）|

## 十一、无法或不适合单测的部分（及原因）

| 条目 | 原因 |
|---|---|
`environment.md` 全文 | 描述工具链与环境约束（`zsh -l`、磁盘），属运行环境契约，无法以单测表达 |
心跳超时断链（`server.rs`） | 需真实 30 秒级定时器与链路中断，单测会拖慢且不稳定；已由 `pong_updates_last_pong_and_ping_gets_reply` 覆盖「时间戳刷新 + Ping 回 Pong」这一半，超时判定留待 e2e |
`bot_ids()` 的 `try_read` 不阻塞 | 需要构造锁竞争时序，测试价值低于成本；行为靠代码审查保证 |
WebUI 字段脱敏 | **本行原断言不成立，已更正**：原写「依赖人工检查输出中不含密钥」，实测为伪——登录后 `GET /api/config` 就是 `Json(store.get())`，而 `WebUIConfig.password` 无任何 serde 跳过，全仓 `web/*.rs` 无 mask/redact 实现，故该端点**确实回吐明文 WebUI 密码**。`escape_handles_dangerous_chars` 只覆盖地址转义，与密钥脱敏无关。已上报待决策（仅锁定 / serde 脱敏 / 新增脱敏端点）；`web/mod.rs` 内有**行为锁定测试**记录现状，将来无论选哪种修法都会让它变红以逼本表更新 |
4 种 OneBot 传输的真实协议端交互 | 需真实 NapCat/LLBot，已由 `onebot_transports_e2e.rs` 的 mock 与 `connect_realnet_e2e.rs` / `connect_ws_e2e.rs` 的真实 socket 覆盖主要路径 |
真实宿主二进制双进程 e2e | 宿主需完整配置 + 数据库，成本过高；现为「Connect 真子进程 + 同协议 mock 宿主」 |
`lookup_group_name` / `all_bots` 聚合 | 现有 e2e 间接覆盖，缺显式断言（记为待补） |

## 十二、维护要求

1. 文档中新增/修改一条**可验证行为** → 必须在本表新增一行并写测试名。
2. 表中出现「无单测」的条目 → 必须在 §十一 说明原因，不得留空。
3. 每次代码变更后跑：
   ```
   zsh -l -c 'cd NyaNyaBotConnect && cargo test && cargo clippy --all-targets'
   zsh -l -c 'cd NyaNyaBot-wt && cargo test -p nyanyabot && cargo clippy -p nyanyabot --all-targets'
   ```
