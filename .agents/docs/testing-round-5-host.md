# 宿主补测第五轮（round 4 收口后的 5 个薄文件）

工作目录：`NyaNyaBot-wt`（worktree，分支 `review-fixes`）
范围：**仅** `crates/nyanyabot/src/` 下 5 个文件的 `#[cfg(test)] mod tests` 追加。
零生产码改动（`verify-prod-untouched.py` 逐字节比对通过）、未改 `Cargo.toml`、
未跑仓库级 `cargo fmt`、未新建任何 `.rs`、未 commit / 未 push。

---

## 1. 测数与逐格锁定的契约

### 1.0 口径（三口径互校，最终数以 `cargo test` 为准）

- 注解口径：`grep -c '#\[test\]\|#\[tokio::test' <文件>`（**不**要求 `tokio::test` 后紧跟 `]`，
  因此 `#[tokio::test(start_paused = true)]` / `(flavor = "multi_thread", ...)` 都被计入）
- 脚本口径：按大括号配平解析测试函数名，与 `git show HEAD:<文件>` 的函数名做差集 → **66 个新增函数**
- 执行口径：`cargo test -p nyanyabot --lib` → **735 → 801（+66）**

三者一致（109 − 43 = 66 = 801 − 735）。属性计数按**注解语法本身**匹配：
`start_paused = true` 共 1 处（`httpapi.rs`），`flavor = "multi_thread", worker_threads = 4` 共 1 处（`plugin/mod.rs`）。

| 文件 | 行数 | 基线测数 | 现在 | 新增 |
|---|---|---|---|---|
| `crates/nyanyabot/src/protocol/satori/api.rs` | 340 → 651 | 5 | **23** | +18 |
| `crates/nyanyabot/src/onebot/httpapi.rs` | 327 → 953 | 8 | **27** | +19 |
| `crates/nyanyabot/src/onebot/httpwebhook.rs` | 249 → 566 | 9 | **21** | +12 |
| `crates/nyanyabot/src/protocol/connect/server.rs` | 491 → 792 | 10 | **20** | +10 |
| `crates/nyanyabot/src/plugin/mod.rs` | 352 → 552 | 11 | **18** | +7 |
| 合计 | | **43** | **109** | **+66** |

断言质量自查（只针对本轮 66 个新增函数）：**0 断言的测试 0 个；`is_ok()/is_err()/is_object()/is_array()` 型弱断言 0 处。**
（全仓扫描命中的 11 处弱断言全部在基线测试里，见 §5-G。）

### 1.1 `protocol/satori/api.rs`（+18）

| 测试 | 锁定的契约 / 危险边界 |
|---|---|
| `a_schemeless_endpoint_names_the_missing_scheme` | 每种失败模式必须有**自己**的诊断。漏写 `http://` 的报错必须回显原值，否则多 bot 配置下不知改哪一行 |
| `a_blank_endpoint_says_empty_rather_than_missing_scheme` | 「根本没填」与「填了但格式错」是两种修复动作，诊断不得合并（`""`/`"   "`/`"\t"` 三态同文案） |
| `an_unsupported_scheme_is_quoted_verbatim_after_lowercasing` | 报出 scheme 名才可修；`http_base` 与 `ws_base` 必须共用同一份判定，否则会出现「事件流连上、API 全挂」的半残态 |
| `a_scheme_with_no_authority_is_rejected_as_missing_host` | `http://` 会拼出语法合法但无意义的 `http:///v1/x`，必须在解析阶段拦住，不让故障漂到连接层 |
| `scheme_case_is_folded_but_the_host_is_left_verbatim` | scheme 必须折叠大小写才能命中分支；host 无权改写 |
| `surrounding_whitespace_is_tolerated_because_yaml_values_lie` | 尾随空格若不 trim，host 会带空格，最终表现为一次**与真因无关**的 DNS 失败 |
| `only_one_v1_suffix_is_stripped_from_the_endpoint` | 归一化只做**一次** strip（`if let`，不是 `while`）。按实现锁定：改成递归剥是行为变更，必须经评审 |
| `runs_of_trailing_slashes_collapse_to_a_single_base` | 尾斜杠条数不得影响 URL（多斜杠会被部分实现当另一个路由而 404）；且「先剥斜杠再剥 `/v1`」的顺序不可颠倒 |
| `a_leading_slash_on_the_method_never_doubles_the_separator` | Satori 文档把方法写成 `/message.create`；照抄不得拼出 `//v1//x` |
| `the_ok_window_is_exactly_2xx_and_no_wider` | 半开区间 `200..300` 两端钉死。302 若判成功，`data` 会是重定向页 HTML，索引 `["id"]` 得 null，故障推到更远 |
| `satori_keeps_the_http_status_positive_in_retcode` | Satori 的 HTTP 失败码是**正数**，与 `httpapi` 的负数约定相反。两边分别钉死，插件不得跨协议用「retcode<0」判传输故障 |
| `a_non_json_success_body_degrades_to_a_string_not_an_error` | 非 JSON 的 2xx 正文退化成 `Value::String`：在传输层直接报错会**丢掉服务端给的那句话** |
| `whitespace_only_success_body_becomes_null_not_an_empty_string` | 空/纯空白体归一成 `Null` 才能表达「这个方法就没有返回体」 |
| `a_json_scalar_body_is_kept_as_its_own_type` | `"ok"` 与裸 `ok` 收敛同值；`42` 必须仍是数字（转字符串会让插件的算术/比较静默失真）；字面量 `null` 不得当解析失败 |
| `undecodable_bytes_never_panic_and_never_vanish` | `from_utf8_lossy`：gzip 二进制/GBK 文本不得打挂宿主任务，可打印部分不得丢失 |
| `an_empty_token_omits_the_authorization_header_entirely` | 用 `contains_key` 哨兵区分「头缺席」与「头为空」——发 `Bearer `（空值）会被部分实现判成坏 token 而 401，比不带更糟。同时锁 `X-Platform`/`X-Self-ID` 与 token 无关必须照发 |
| `a_token_with_a_newline_is_refused_not_turned_into_header_injection` | **安全**：配置里的 token 混进 `\r\n` 会变成额外请求头（header splitting）。必须在建请求阶段失败、请求绝不发出；endpoint 指向无人监听的 `:1`，若改成「先发再校验」错误文案会变，测试立刻红 |
| `a_malformed_endpoint_fails_before_any_socket_is_opened` | 归一化错误必须在建连前冒泡，且错误链里**不得出现 `POST`**——出现就说明走到了发送阶段，诊断会被引向网络 |

### 1.2 `onebot/httpapi.rs`（+19）

| 测试 | 锁定的契约 / 危险边界 |
|---|---|
| `a_whitespace_only_base_url_is_refused_before_the_request` | `base_url: "   "` 等价没填；只判 `is_empty()` 会拼出 `   /send_msg`，报错变成 hyper 的 invalid URI |
| `only_exactly_http_200_counts_as_a_transport_success` | 判定是 `!= 200` 不是 `!(2xx)`。与 Satori 的 2xx 窗口是两套约定，各自钉住，谁「顺手统一」都会红 |
| `an_http_failure_names_the_action_and_the_status_in_the_message` | 几十只 bot 并发时 msg 不带 action 只能靠猜；网关 HTML 不得混进 `data` |
| `an_http_404_and_a_business_retcode_of_minus_404_collapse_to_one_code` | 现状歧义：HTTP 层负码与业务负 retcode 会撞成同一个数、status 也相同，**只有 msg 能区分**。因此插件不能用 `retcode < 0` 判「协议端没起来」 |
| `any_json_document_without_a_retcode_is_read_as_success` | `null`/`[]`/`{}`/`"nope"`/`[1,2,3]`/`123` 全被判成功——反代兜底页长这样 |
| `a_string_typed_retcode_becomes_zero_and_therefore_ok` | TS 侧写成 `"1400"` 是真实事故，`as_i64()` 取不到→0→**失败读成成功** |
| `a_float_or_null_retcode_turns_a_real_failure_into_a_success` | （父代理追加要求）`500.0` / `null` / `1.5` / `true` 四种上游可控形态同样被吞；**对照组**：同一数写成整数 `500` 正常判失败 → 决定命运的是类型不是大小 |
| `msg_wins_over_the_message_alias_when_both_are_present` | 两字段都在时必须优先标准 `msg`，否则同一响应在不同实现下暴露不同文案 |
| `a_non_string_status_or_echo_degrades_to_the_fallback_instead_of_a_string` | `status:123` / `echo:42` 按缺失处理。若把 `"123"` 塞进 String，下游 `match status` 既非 ok 也非 failed，落进无人处理的分支 |
| `wording_survives_because_it_is_the_user_facing_text` | wording 是可直展文案，丢了就等于逼宿主把内部错误甩到群里；msg 与 wording 不得互盖 |
| `the_action_is_appended_with_exactly_one_separator` | `base_url` 以 `/`、`//` 结尾时线上路径必须仍是 `/get_group_list`（多斜杠被部分实现当另一路由） |
| `an_empty_access_token_sends_no_authorization_header_at_all` | 用 `<absent>` 哨兵区分「缺席/空值」；Content-Type 与 token 无关必须照带；非空 token 必须恰好是 `Bearer <tok>` |
| `a_null_param_set_is_posted_as_an_empty_object_not_an_empty_body` | v11 硬约定：无参数传 `{}`（空 body 有实现按 `Content-Length: 0` 拒）；非 null 参数逐字段原样透传 |
| `an_unsupported_action_is_blocked_locally_without_a_second_request` | 差异表命中时**零网络往返**，且返回宿主统一的 `1404` + `action '...' is not supported by PicoOnebot`。**反证段**：同一路径上被允许的动作必须恰好产生 1 次命中，否则「hits 没变」是空断言 |
| `an_unrecognized_provider_is_never_blocked_locally` | 与上一条成对：未识别平台按全能力放行。少了它，「默认拒绝」式反向改动会静默通过 |
| `the_provider_is_probed_exactly_once_across_calls` | 3 次调用共 4 次命中（1 探测 + 3 转发），缓存失效（每个动作多一次往返、延迟翻倍）会红 |
| `a_zero_second_timeout_is_clamped_up_instead_of_being_instant` | `timeout_secs: 0` 直通会让「协议端明明在线却全量失败」；45 与默认值不得被 clamp 改写 |
| `a_silent_peer_times_out_with_the_action_named_in_the_error` | 对端 accept 却永不回字节时不得永挂。用 `start_paused` 虚拟时钟：**零真实 sleep**，运行时无事可做时直接推到 deadline，确定且瞬时 |
| `http_api_rejects_a_204_that_satori_would_accept` | （父代理追加要求）**跨适配器口径不对称**：同一个 204，http_api 判 `failed/-204`（且插件眼里与「协议端挂了」同形）、Satori 判 `ok/0`。201 时 Satori 还保留 `data`、http_api 整段丢弃。按现状锁定，将来统一口径必须连测试带文档一起改 |

### 1.3 `onebot/httpwebhook.rs`（+12）

`receive` 的四个提取器（`State` / `Query` / `HeaderMap` / `Bytes`）全部可手工构造，所以入站逻辑**不起 socket、不选端口、不进调度器**，直接调 handler。

| 测试 | 锁定的契约 / 危险边界 |
|---|---|
| `a_rejected_post_never_reaches_the_event_sink` | **核心安全**：401 不只是状态码，而是「未授权事件绝不进事件管道」。三种缺凭据形态（错头 / 错 query / 无凭据）逐一断言 sink 派发数为 0 |
| `the_token_check_runs_before_the_body_is_parsed` | 顺序即契约：未授权者永远拿不到 400，因此不能用状态码差异把 webhook 当**无需鉴权的 JSON 有效性预言机** |
| `an_authenticated_post_with_an_unparseable_body_is_a_400_undispatched` | 六种非法 body（含空 body、`{`、`[1`、HTML）一律 400 不 500，且 0 派发 |
| `an_authenticated_event_is_dispatched_verbatim_as_204` | 204 而非 200；sink 收到的必须等于对 body 的直接解析结果（webhook 是入站口，这里改一个字段等于改协议） |
| `self_ids_are_sorted_even_though_events_arrive_out_of_order` | 事件到达序由协议端决定；不排序会让同一份配置每次重启后 bot 列表都跳变 |
| `a_repeated_self_id_is_collected_only_once` | 每条消息都带 self_id，不去重则长跑进程会涨到几十万条、路由线性扫、WebUI 不可用 |
| `a_non_numeric_or_absent_self_id_is_dispatched_but_not_collected` | 缺失/字符串/`null`/`1.5` 四种：事件**照常派发**（丢了就是「群里 @ 了机器人没反应」），但绝不登记——字符串 `"12"` 与数字 12 必须区分，否则自机过滤会把别人的消息当自己的 |
| `zero_and_negative_self_ids_are_collected_as_real_ids` | 若实现写成 `if id != 0` 的真值判断，self_id=0 的 bot 永远登记不上 |
| `a_literal_null_body_is_accepted_and_dispatched_as_null` | 现状锁定：`"null"` 是合法 JSON → 204 + 派发 `Value::Null`，下游索引得 Null 而非报错，症状是「事件收到但全空」 |
| `an_empty_secret_accepts_unauthenticated_events_on_purpose` | 显式锁死「空 secret = 不鉴权」是**留给内网的口子不是漏判**；将来改默认拒绝必须连带改这条与部署文档 |
| `a_blank_path_falls_back_to_the_root_route` | 回落目标 `/` 与配置层 `default_webhook_path()` 是两份字面量，钉在一起防漂移；字段级 `#[serde(default=...)]` 使「省略 path」也补成 `/`；纯空白靠 `trim().is_empty()` 一起接住 |
| `a_path_without_a_leading_slash_panics_inside_spawn_rather_than_returning_err` | 现状锁定：`spawn` 返回 `Result` 但缺斜杠会 **panic**（且 panic 点在 `tokio::spawn` 之前，打在启动流程线程上）。断言了 axum 的确切文案，依赖升版换文案也会红 |

### 1.4 `protocol/connect/server.rs`（+10）

`axum::extract::ws::WebSocket` 无公开构造函数，手写假流只能证明「适配器和自己一致」。因此起一个真实 WS 端点（`:0` 内核分配端口），**两端都走完整握手**：服务端 `WebSocket` 经 mpsc 交给测试包成 `WsByteStream`，客户端用 tungstenite 发真帧。所有等待都以「读到数据」为条件，**无任何固定 sleep**。这一段是本轮最大的空白补齐：491 行里前 167 行（整个字节流适配器）此前 0 直接覆盖。

| 测试 | 锁定的契约 / 危险边界 |
|---|---|
| `a_fresh_stream_holds_no_bytes_and_is_not_marked_closed` | `closed` 初值若为 true，每条新连接一建立就被 AsyncRead 当 EOF，握手都进不去 |
| `a_frame_bigger_than_the_read_buffer_is_never_truncated_or_reordered` | `poll_read` 只填 `buf.remaining()`，余下必须留在 `pending`。丢尾巴 = Noise 长度前缀与密文错开，表现为握手随机失败且根因隔了好几层 |
| `frame_boundaries_are_invisible_to_the_reader` | 对上必须是连续字节流：三帧 6 字节跨帧 `read_exact` 得 `aabbcc`，一字节不丢不换位 |
| `empty_and_non_binary_frames_are_never_reported_as_data_or_eof` | **读侧最要紧**：空 Binary 帧不能变成一次 0 字节读——AsyncRead 里那就是 EOF，一条普通 keepalive 就会被 link 判成对端关闭，把稳定连接打成周期性断连风暴。Text/Ping/Pong 同理。`read_exact` 的 `UnexpectedEof` 就是「中途有没有 0 字节读」的机检形式 |
| `buffered_bytes_are_drained_before_a_close_frame_becomes_eof` | 顺序契约：先吐 `pending` 再看 `closed`。反过来写则对端一 Close 就丢掉半帧，症状是「最后一条消息偶发丢失」，只在大帧出现、几乎不可复现。三段式断言：`abc` → `de` → `0` |
| `one_write_becomes_exactly_one_binary_frame` | 模块立论前提：一次 `poll_write` = 一个 Binary 帧，`link` 正按此使用。含 `0xC3` 等非法 UTF-8 必须逐字节原样；两次写必须是两帧（攒批发送会红） |
| `shutdown_ends_the_peer_stream_without_an_error` | `poll_shutdown` 必须走 WS 关闭握手：对端看到 Close 或流自然结束，而不是 I/O 错误——否则重连侧会把正常断开记成异常并退避到更长间隔 |
| `a_blank_connect_path_falls_back_to_the_same_route_the_defaults_use` | 回落值 `/connect` 与 `ConnectSettings::default().path` 是两份字面量，只改一处会让两种配置监听不同路径。并钉清触发条件：容器级 `#[serde(default)]` 使「省略 path」取到 `/connect`，**只有显式 `path=""` 才走回落分支** |
| `a_whitespace_only_connect_path_panics_where_webhook_would_falling_back`* | **跨模块守卫不一致**：本文件 `path.is_empty()` 无 trim，`httpwebhook.rs` 是 `path.trim().is_empty()`。配置里多打一个空格，webhook 安静回落、connect 直接 panic 让整个宿主起不来。断言了走的是「缺前导斜杠」分支（这本身就证明串没被 trim 过） |
| `a_path_without_a_leading_slash_panics_rather_than_returning_err` | 同族：`start` 签名返回 `Result` 却 panic，且 panic 在 `tokio::spawn` **之前** |

\* 实际函数名为 `a_whitespace_only_connect_path_panics_where_webhook_would_fall_back`。

### 1.5 `plugin/mod.rs`（+7）

| 测试 | 锁定的契约 / 危险边界 |
|---|---|
| `entries_also_hands_out_copies_not_the_stored_descriptor` | entries 是 WebUI/状态面板的取数路径，若改成交出 `&Descriptor`，展示层就能改写注册表 |
| `entries_covers_exactly_the_registered_set_though_it_is_unsorted` | entries 是唯一**无排序保证**的视图（直接 `.iter()` HashMap）。只能锁集合相等，并写明「要顺序的调用方必须自己 sort 或用 `list()`」 |
| `eight_concurrent_registrations_of_one_id_yield_exactly_one_entry` | `register` 在**同一次写锁持有期**内完成 `contains_key + insert`。若拆成 `if get(id).await.is_some(){bail}; insert(...)`，两次并发注册都会通过检查，后写的**悄悄替换掉已加载插件的句柄**（插件莫名重启 / 旧实例仍在收事件）。多线程 runtime + 8 任务制造真实交错；断言的是「任何交错下都成立」的后件，不靠时序赌运气。同时用 `version` 当身份标记，交叉校验**留下的 descriptor 与留下的句柄必须来自同一次注册**（撕裂写会红） |
| `update_descriptor_does_not_rekey_the_map_when_the_id_differs` | 现状锁定：`update_descriptor` 不校验新 descriptor 的 `plugin_id` 是否还等于 key，于是产生 `key="u"` / `plugin_id="other"` 的错配条目，**三个视图互相矛盾**：`list()` 显示 `other`、`plugin_ids()` 显示 `u`、`get("other")` 是 None（照 WebUI 显示的名字去调用直接查无此人），而且只有 key 能注销——一条「看得见、调不动、删不掉」的泄漏条目。调用方正是插件自己（configure 后回报新描述符） |
| `unregistering_one_plugin_never_disturbs_the_others` | 爆炸半径：危险重构版会「rebuild 整表再换进去」。锁同表另一只插件的可见性 + 句柄身份（`Arc::ptr_eq`） |
| `a_handle_handed_back_by_unregister_is_still_callable` | 热重载流程是 unregister → `shutdown()` → drop。若交回的是断开的壳，插件永远收不到关停通知，子进程/句柄泄漏在宿主生命周期之外 |
| `two_managers_do_not_share_one_registry` | 隔离靠「表挂实例字段」。若有人为做全局插件表改成 `static`/`OnceLock`，第二个 Manager 会直接看到第一个的插件 |

---

## 2. `test result` 原文

```
$ cargo test -p nyanyabot --lib --quiet          # 第 1 次
running 801 tests
....................................................................................... 783/801
..................
test result: ok. 801 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.08s

$ cargo test -p nyanyabot --lib --quiet          # 第 2 次
test result: ok. 801 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.08s
```

网络相关测试额外做稳定性复跑：

```
$ for i in 1 2 3 4 5; do cargo test -p nyanyabot --lib --quiet protocol::connect::server; done
run1 rc=0 test result: ok. 20 passed; 0 failed; ... finished in 0.01s
run2 rc=0 test result: ok. 20 passed; 0 failed; ... finished in 0.01s
run3 rc=0 test result: ok. 20 passed; 0 failed; ... finished in 0.01s
run4 rc=0 test result: ok. 20 passed; 0 failed; ... finished in 0.01s
run5 rc=0 test result: ok. 20 passed; 0 failed; ... finished in 0.01s

$ for i in 1 2 3; do cargo test -p nyanyabot --lib --quiet onebot::http; done
run1 rc=0 test result: ok. 48 passed; 0 failed; ... finished in 0.02s
run2 rc=0 test result: ok. 48 passed; 0 failed; ... finished in 0.02s
run3 rc=0 test result: ok. 48 passed; 0 failed; ... finished in 0.05s
```

---

## 3. `git diff --numstat` 原文

```
626	0	crates/nyanyabot/src/onebot/httpapi.rs
317	0	crates/nyanyabot/src/onebot/httpwebhook.rs
200	0	crates/nyanyabot/src/plugin/mod.rs
301	0	crates/nyanyabot/src/protocol/connect/server.rs
311	0	crates/nyanyabot/src/protocol/satori/api.rs
161	2	crates/nyanyabot/tests/e2e_full/fake_im.rs
22	0	crates/nyanyabot/tests/e2e_full/main.rs
```

**本轮 5 个文件删除列全为 0。**
最后两行属**并发的另一个 agent**（`tests/e2e_full/**` 明确在我的禁触范围内，我一行都没动）。
`git status --short` 佐证其归属：

```
 M crates/nyanyabot/src/onebot/httpapi.rs            ← 我
 M crates/nyanyabot/src/onebot/httpwebhook.rs        ← 我
 M crates/nyanyabot/src/plugin/mod.rs                ← 我
 M crates/nyanyabot/src/protocol/connect/server.rs   ← 我
 M crates/nyanyabot/src/protocol/satori/api.rs       ← 我
 M crates/nyanyabot/tests/e2e_full/fake_im.rs        ← 并发 agent（含那 2 处删除）
 M crates/nyanyabot/tests/e2e_full/main.rs           ← 并发 agent
?? crates/nyanyabot/tests/e2e_full/scenario_event_routing.rs       ← 并发 agent（未跟踪）
?? crates/nyanyabot/tests/e2e_full/scenario_fault_isolation.rs     ← 并发 agent（未跟踪）
?? crates/nyanyabot/tests/e2e_full/scenario_host_call_surface.rs   ← 并发 agent（未跟踪）
```

`git diff --name-status -- crates/nyanyabot/src` 只有 5 条 `M`，**无 `A`**（本轮零新建文件）。

---

## 4. 门槛命令的实际输出与退出码

退出码一律用 `cmd > /tmp/x.log 2>&1; echo $?` 取，未接到管道后。

### 4.1 `cargo test -p nyanyabot --lib --quiet`

见 §2。`TEST_RC1=0`、`TEST_RC2=0`，801 passed / 0 failed（基线 735，门槛 >735 满足）。

### 4.2 `cargo clippy -p nyanyabot --all-targets -- -D warnings`

```
CLIPPY_RC=0
```
完整日志里只有 4 条 **warning**（无一被 `-D warnings` 拦下，因为它们来自 cargo 的
`cargo::unused_dependencies` 清单级提示，不是 rustc lint）：

```
warning: nyanyabot@0.1.0: webui/out not found; embedding frontend-placeholder (...)
warning: unused dependency `axum-extra`      --> crates/nyanyabot/Cargo.toml:21:1
warning: unused dependency `futures`         --> crates/nyanyabot/Cargo.toml:27:1
warning: unused dependency `tower-http`      --> crates/nyanyabot/Cargo.toml:51:1
```
三条 unused dependency 属**基线既存**（我没碰 `Cargo.toml`）。本轮 5 个文件的命中行数为 **0**。

### 4.3 `python3 scripts/verify-prod-untouched.py "$PWD"`

```
REAL_RC=0
OK: 已核对 5 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与 HEAD 逐字节一致
```

### 4.4 `rustfmt --edition 2024 --check <仅自有 5 文件>`

```
RUSTFMT_CHECK_RC=0        （日志 0 行）
```
**过程说明（重要）**：我一开始用 `--check` 拿到 `RC=1`（28 处差异），
先用 python 核对了**每一处差异的行号都落在各文件 `#[cfg(test)]` 之后**
（api 4 处 ≥352 / cfg@190；httpapi 11 处 ≥355 / cfg@249；httpwebhook 5 处 ≥269 / cfg@154；
server 3 处 ≥503 / cfg@303；plugin 5 处 ≥356 / cfg@108；`TOTAL_FMT_HUNKS_IN_PROD_REGION = 0`），
确认安全后才对这 5 个文件单独跑 `rustfmt --edition 2024 <file>`（**不是** `cargo fmt`）。
格式化后 `git diff --numstat` 删除列仍全为 0，`verify-prod-untouched.py` 仍 `REAL_RC=0`，测试仍 801 全绿。

### 4.5 `python3 scripts/check-orphan-rs.py crates/nyanyabot`

```
ORPHAN_RC=1
ORPHANED .rs（存在但永不参与编译）in crates/nyanyabot:
  - tests/e2e_full/scenario_event_routing.rs
  - tests/e2e_full/scenario_host_call_surface.rs
VERDICT: FAIL —— 2 个 .rs 文件未被任何 mod 声明引用。
```
**不是本轮引入的。** 这两个文件是**并发 agent 刚新建、尚未在 `main.rs` 里补 `mod` 声明**的在途产物
（`git ls-files --error-unmatch` 对两者均返回「未跟踪」；同批第三个文件
`scenario_fault_isolation.rs` 已被 `main.rs` 声明，所以没被点名——正说明对方改到一半）。
我未触碰任何 `tests/e2e_full/**` 文件去「顺手修好」它。佐证我自己的范围干净：

```
$ python3 scripts/check-orphan-rs.py crates/nyanyabot/src
ORPHAN_SRC_RC=0
OK: crates/nyanyabot/src 无孤儿 .rs 文件
VERDICT: OK —— 所有 .rs 文件均在编译单元内
```
→ 见 §7 的协调项。

### 4.6 `bash scripts/check-fmt-only-churn.sh HEAD`

```
CHURN_RC=0
OK: 相对 HEAD 没有「仅格式化」的 .rs 改动（所有改动都含实质内容变化）
```

### 4.7 未跑的门槛：`scripts/ci-test.sh`

**刻意没跑**，理由如实说明：它会跑 `tests/e2e_full/**`，而那些文件此刻正被另一个 agent 编辑
（还带着 §4.5 那两个未声明的孤儿文件）。跑出来的红/绿无法归因到我这一轮，
而我又被禁止去修它们。可归因的证据已经齐了：生产码经逐字节比对与 HEAD 完全一致（§4.3），
`--all-targets` 的 clippy 已把 e2e 目标一并编译过且 `RC=0`（§4.2），
所以本轮改动不具备破坏 e2e 的路径。**建议在两个 agent 的改动都落地后再跑一次 `ci-test.sh`。**

---

## 5. 需改生产码才能测 / 修的问题（只列，不改）

### A. `retcode` 类型宽容把真实业务失败读成成功 —— `onebot/httpapi.rs:212`
```rust
let retcode = parsed.get("retcode").and_then(Value::as_i64).unwrap_or(0);
```
`unwrap_or(0)` 让三种情况都变成「成功」：无 `retcode` 键、`retcode` 是字符串、`retcode` 是
`null`/浮点/布尔。`retcode` 是**上游可控**字段，且 JS/TS 序列化确实会产出 `500.0`。
失败模式：插件 `if resp.retcode != 0 { 重试/上报 }` 分支永不进入，向用户回执「已发送」。
现状可测（已锁 4 条），但**修**需要决定严格解析还是容忍数字字符串——会影响所有下游插件，
不是补测能定的。

### B. 「负 retcode 保留可区分性」这条注释不成立 —— `onebot/httpapi.rs:196`
注释声称「负值保留可区分性，且不与业务 retcode 的正负约定冲突」，但业务 retcode 是
**原样透传**的（`an_http_404_and_a_business_retcode_of_minus_404_collapse_to_one_code` 已证）：
对端回 `{"retcode":-404}` 就与 HTTP 404 编码成**同一个值**、status 同为 `"failed"`；
非 JSON body 用的 `-1` 同理被撞。该注释成立的前提「对端永不回负 retcode」没有任何地方保证。
（按派单/父代理指示：注释属生产码，**未改**。）

### C. 两个 HTTP 适配器对「HTTP 成功」判定口径不一致 —— `httpapi.rs:193` vs `protocol/satori/api.rs:167`
`http_status != 200`（只认 200）vs `(200..300).contains(&status)`（认整个 2xx）。
同一上游回 201/204 时，Satori 侧成功、http_api 侧失败且失败码是 `-201`/`-204`，
在插件眼里与「协议端挂了」同形。已按现状锁定（`http_api_rejects_a_204_that_satori_would_accept`），
**统一与否需产品裁决**（涉及 Satori 与 v11 各自的规范口径）。

### D. `SatoriApi::call` 完全没有超时 —— `protocol/satori/api.rs:93`
```rust
let response = client.request(request).await   // 无 tokio::time::timeout 包裹
```
`httpapi.rs:113` 有 `timeout`（本轮已锁），Satori 侧一个都不接。失败模式：Satori 端 accept 后
不回字节（进程假死 / 上游挂了）时这次 `call` **永久挂起**，插件表现为「发消息毫无反应」，
且没有可观测的错误。现在**测不了**：唯一的「测法」是真造一个永挂的调用，
那本身就是一条会挂死 CI 的测试。需生产码补 timeout 后才能锁。
（顺带：`call` 每次新建 `Client`（`:90-91`），零连接复用，每个 action 一次 TCP 握手。）

### E. 监听器的 `path` 配置错误走 panic 而不是 `Err` —— `httpwebhook.rs:79`、`server.rs:195/201`
`Router::new().route(&path, ...)` 对不以 `/` 开头的路径 panic（axum `validate_path`）。
两处 panic 点都在 `tokio::spawn` **之前**（`httpwebhook.rs:81`、`server.rs:205`），
所以打在启动流程线程上：一路协议的一个斜杠笔误让**整个宿主**起不来。
而且两个守卫本身还不一致：webhook 用 `path.trim().is_empty()`，connect 用 `path.is_empty()`，
于是 `"  "` 一边回落、一边 panic。三条测试已按现状钉住（含 axum 的确切文案）。
修法：两处统一成 `trim().is_empty()`，并把非法 route 预校验成 `Err` 后再交给 axum。

### F. `spawn`/`start` 吞掉 bind 失败、且永不上报实际端口 —— `httpwebhook.rs:82-88`、`server.rs:206-212`
```rust
let listener = match tokio::net::TcpListener::bind(addr).await {
    Ok(l) => l,
    Err(err) => { warn!(...); return; }        // 只写日志
};
```
失败模式：端口被占时调用方拿到 `Ok(handle)`，日志里一条 `warn`，
**外部完全无法区分「在监听」与「已静默退出」**——表现为「配了但连不上」。
同时 `listener`（含内核分配的真实端口）只在任务内部存在，从不回报。
后果（对测试）：`axum::serve` 主干、`self_ids` 在 handler 与 `HttpWebhook` 之间的 Arc 共享链、
以及 `ConnectSettings.listen_addr` 的实际生效性，**在不使用固定端口的前提下全部不可观察**。
我这轮只能手工按 `spawn` 的方式复制一份 `self_ids: t.self_ids.clone()` 来测 handler 语义，
并在此如实标注这一处**不是**对生产接线的直接验证。
修法：`bind` 移到 `spawn` 之前同步做，返回 `bound_addr`，失败返回 `Err`。

### G. 基线遗留的弱断言（我没改，改了会产生删除行）
- `protocol/satori/api.rs:248-249` `tls_endpoints_are_supported` 用 `is_err()` 而不说「错在哪」；
  本轮新增的 `a_schemeless_endpoint_*` / `a_blank_endpoint_*` 已经把这两种情况的具体文案钉住，
  这两行现在是冗余的弱断言，可在允许改动基线测试的轮次里删掉。
- `api.rs:338` `connection_failure_is_err` 的 `is_err()`：三态错误（拒连 / DNS / 超时）不分。
- `httpwebhook.rs` 的 5 处 `check_inbound_token(...).is_err()`：`Err` 携带 `&'static str` 原因，
  `is_err()` 丢掉了它。这些是 `nyanyabot_connect::shared`（不在我的文件范围）的被测面。

### H. `handle_socket` 的链路发布与心跳 —— `server.rs:243`、`249-272`（**本轮没能覆盖**）
```rust
*state.link.write().await = Some(link.clone());     // :243  新连接无条件顶掉旧连接
...
loop { tokio::time::sleep(interval).await; ... let silent_ms = link.ms_since_last_pong(); ... }
```
两条失败模式我都**测不到**：
1. **第二条连接静默孤儿化第一条**：`:243` 直接覆盖链路槽，旧 `ConnectLink` 的收发任务不被停止、
   仍在消费事件，但再没有 `call` 会路由到它。（旧任务退出时用 `Arc::ptr_eq` 只清自己那条，
   这一段本身是对的。）要覆盖就得做**两次完整 Noise 握手**——单测里没有可用的握手夹具，
   属 `tests/e2e_full` 或专用集成测试的活。
2. **心跳老化判定不可达**：`ms_since_last_pong()` 底层是 `link.rs` 的 `now_ms()`（`std::time::SystemTime`），
   `start_paused` 的虚拟时钟管不到它，`interval` 的 `sleep` 又是真实时钟与 SystemTime 混用。
   按派单提示没有硬凑 `start_paused`。修法：把时钟抽成可注入的 `Clock` trait，
   或让 `ConnectLink` 记录「pong 序号」而非 wall-clock 毫秒。

---

## 6. 我自己被推翻的假设（4 条）

1. **`"  "` 在 axum 里会走「空路径」分支** —— 错。我以为 `validate_path` 会先 trim，
   于是给 `a_whitespace_only_connect_path_panics_*` 写了断言文案
   `"Paths must start with a \`/\`. Use \"/\" for root routes"`。实跑失败，
   真实值是 `"Paths must start with a \`/\`"`：axum 判的是 `path.is_empty()`（`"  "` 非空）
   然后 `!starts_with('/')`。**这条推翻反而让发现更值钱**：它恰好证明串没被 trim 过，
   我在注释里把它写成了「走缺斜杠分支本身就说明没 trim」。
   → 校准给你的指引：**断言第三方库的确切文案前，必须实跑一次**，别按源码推断。
   （我确实读了 axum 源码的 `validate_path`，但仍推断错了它的分支归属——读源码不足以替代跑一次。）

2. **`tokio_tungstenite::WebSocketStream::close()` 可以直接用来模拟对端关闭** —— 错，
   而且是个会**死锁**的坑。它会等效 `SinkExt::close`，等服务端回一个 Close 才算完成；
   而此刻服务端 socket 只由测试任务持有、尚未被 poll，于是客户端等回复、服务端等被读。
   而且它还会**遮蔽** `SinkExt::close`（ inherent method 优先，我第一次编译撞的 E0061 就是这个）。
   改成正文里那条注释写的做法：直接发一个 `Message::Close(None)` 裸帧——
   那才是「对端已关闭」的真实形状。
   → 校准：`WsByteStream` 这类「服务端 socket 被测试接管」的模式下，
   **任何等待对端回应的客户端 API 都不能用**。

3. **`#[tokio::test]` 默认能覆盖 `spawn` 里 `bind` 之前 panic 的情况** —— 半错。
   `a_blank_path_falls_back_to_the_root_route` 我最初写成 `#[test]`，
   理由是「只测 `Router::route` 那一行，不需要 runtime」，
   结果 `tokio::spawn`（在 panic 点**之后**）炸在 `there is no reactor running`。
   教训：`catch_unwind` 那两条也一并改成了 `#[tokio::test]`——**不只是为跑通**，
   而是若将来生产码把 panic 修成返回 `Err`，有 runtime 时 `spawn` 会真的返回 `Ok`、
   走进我 `Ok(()) => panic!("... 请同步更新本测试")` 那个显式分支；
   没 runtime 时它会撞上 reactor 缺失的 panic 被 `catch_unwind` 吞掉，
   于是**修复后测试仍以错误的理由通过**。这是一个「测试在代码被修好后反而失去意义」的真实例子。

4. **「webhook 的 path 默认值只有一处定义」** —— 错。`spawn` 里硬编码 `"/".to_string()`，
   配置层另有 `default_webhook_path()`；connect 侧同样硬编码 `"/connect"` 而
   `ConnectSettings::default().path` 也是一份 `/connect`。两处/两处字面量各写一遍，
   只改一处就会让「省略字段」和「显式写空串」监听不同路径。
   顺带澄清了一个我一直含糊的点：`#[serde(default)]`（容器级，connect）
   与 `#[serde(default = "fn")]`（字段级，webhook）行为**不同**——
   前者从 `Default::default()` 取补缺值（所以 connect 省略 `path` 得到 `/connect`、
   根本不会落到空串），后者才走指定函数。
   我为此专门补了两条「回落值 == 配置层默认值」的漂移锁。

---

## 7. 需要父代理处置的两件事

1. **`check-orphan-rs.py` 当前 FAIL（§4.5）**，原因是并发 agent 在 `tests/e2e_full/` 新建的
   `scenario_event_routing.rs`、`scenario_host_call_surface.rs` 尚未在 `main.rs` 补 `mod` 声明。
   这**会拦 CI 第 0 层**，但在我的禁触范围内，我没有「顺手修好」。请转给 e2e 那个 agent 或你自己在收口时补声明。
2. **`ci-test.sh` 建议在两边改动都落地后再跑一次**（§4.7）。我这一轮的证据链已闭合：
   生产码与 HEAD 逐字节一致 + `--all-targets` clippy 干净 + lib 801 全绿两次
   + 网络类测试复跑 5/5 与 3/3 全绿。

---

## 8. 补记：工作期间 HEAD 前移了 9 个提交（不影响本轮结论）

我从 `bc28fdf` 开工，收工时 HEAD 已是 `006d335`（父代理在本 worktree 里连续提交了
CI/脚本/文档 9 个）。已核实**没有一个触及我的 5 个文件**：

```
$ git diff --name-only bc28fdf..HEAD -- <我的 5 个文件> | wc -l
0
```
改动面只有 `.agents/docs/*`、`AGENTS.md`、`scripts/*`。所以 §1.0 的基线测数（43）
在新旧 HEAD 上都成立，`verify-prod-untouched.py` 与 `check-fmt-only-churn.sh HEAD`
是**对着当前 HEAD 复跑**的，结论不变。

## 9. 父代理新增的 `scripts/check-test-discipline.py`：已跑，可疑 0 项

```
$ python3 scripts/check-test-discipline.py
DISCIPLINE_RC=0
    新增测试 72 个，可疑 0 项（启发式：只看测试函数体；命中项须人工回读，不要直接当判决）
```
72 的归属拆分（`git diff HEAD` 按目录切）：

```
我的 src 新增测试注解     = 66
并发 agent 的 e2e_full 新增 = 6
                          ────
                           72
```
四类可疑（零断言 / 仅弱断言 / 断言前固定 sleep / `start_paused` 混用真实时钟）
在这 72 个里**命中 0**。这与我 §1.0 自算的口径互为独立验证（我用 python 大括号配平
+ 与 `git show HEAD:<file>` 的函数名差集，得 66 个新增、0 零断言、0 弱断言）。

**我自己的一个误用（记下来避免别人踩）**：这个脚本的第一个位置参数是 `<ref>`（默认 HEAD），
不是文件列表。我一开始写成 `check-test-discipline.py <5 个文件路径>`，
脚本把第一个文件路径当 ref 去做 `git diff`，于是输出「新增测试 0 个」——
一个**看起来像通过**的空结果。这类「参数误用恰好命中 0，输出与真的干净一模一样」的
工具调用，值得在脚本层面加一道防护（例如拒绝看起来像路径的 ref，或在 `0 个` 时显式提示
「请确认 ref 参数正确」），否则它会给出假绿信号。

## 10. 本轮交付清单

- 代码：`crates/nyanyabot/src/` 下 5 个文件，**只增不改不删**，共 +1755 行、删除 0 行、66 个新测试。
- 文档：`.agents/docs/testing-round-5-host.md`（本文件）。
- **未 commit、未 push**（按用户要求，所有变更先过目）。
