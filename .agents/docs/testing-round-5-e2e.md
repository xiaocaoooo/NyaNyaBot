# 第四轮黑盒 e2e 扩充（e2e_full 28 → 34）

工作树 `/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt`，分支 `review-fixes`。
时间窗：2026-12-09 15:0x ～ 19:3x CST。零生产码改动。不 commit、不 push。

## 0. 结论摘要

| 项 | 结果 |
| --- | --- |
| `cargo test -p nyanyabot --test e2e_full` | **34 passed / 0 failed**，连跑 2 次均绿（127.81s / 110.74s） |
| `--list` 口径场景数 | **34**（与 passed 相等，收口等式成立） |
| 残留进程净增 | **0**（跑前 0 / 跑后 0，`check-orphan-procs.sh` VERDICT OK） |
| `cargo test -p nyanyabot --lib` | **839 passed / 0 failed**（不是基线 735，见 §7 漂移说明） |
| `cargo clippy -p nyanyabot --test e2e_full -- -D warnings`（我的范围） | RC=**0**，0 error |
| `cargo clippy -p nyanyabot --all-targets -- -D warnings` | 最终 RC=**0**（20:0x 复跑）。中途曾是 RC=101，4 处 error 全在 `src/**` 别人新写的单测里，已转给 src 所有者并修好，见 §6.1 |
| `verify-prod-untouched.py` | RC=**0**（剥离 `#[cfg(test)]` 后生产码与 HEAD 逐字节一致） |
| `check-orphan-rs.py` | RC=**0** |
| `check-fmt-only-churn.sh HEAD` | RC=**0** |
| 我范围内的删除行 | **2 行**（`fake_im.rs` 两个 handler 的返回表达式，理由见 §2） |

新增 4 个文件 / 6 个场景入口，全部在 `crates/nyanyabot/tests/e2e_full/` 内。

---

## 1. 新增场景清单（跨组件契约 + 能抓的真回归）

命名口径：入口在 `main.rs` 且带 `#[tokio::test]`；helper 一律 `drive_* / wait_* / count_* / assert_*`，不占 `scenario_` 前缀。

### 文件 `scenario_fault_isolation.rs`（695 行，2 场景）

#### `scenario_satori_fault_isolated_from_onebot`
锁住的契约：**跑着跑着协议端开始答 5xx 时，宿主必须退化而不是扩散**。
- 基线：Satori 语义口径 `get_msg` → `status=ok`（证明后面红的是回归而不是夹具没起来）。
- 畸形入站帧 5 条（裸字符串 / 数组 / 缺 user+channel+content / 字段类型全错 / **缺字段但带命令**），后面紧跟一条合法事件当**确定性屏障**：屏障回显到达即证明泵已把前面所有坏帧消费过。断言 `count(屏障回显)==1`、`count(带命令那条坏帧的正文)==0`、回显 action 恰为 `v1/message.create`。
  注意断言口径是「**不得产生外发**」而不是「必须被丢弃」：实测其中两条坏帧仍以 `group_id=0 / user_id=0 / real_seq=0` 进到 dispatch（只是正文为空所以没匹配命令），见 §8-F1。
- 注入 HTTP 500 + 非 JSON 正文 → 插件必须拿到 `{"status":"failed","retcode":500,"msg":"E2E-CHAOS-500…"}`，且 `data` 必须是 `null`（失败响应不许被 `shape_onebot_data` 造成 0 值）；`v1/message.get` 只能多 1 次（不许就地重试放大）。
- 爆炸半径三面：内建动作 `get_capabilities` 仍列 2 个适配器；`self_id=10001` 的语义调用仍直达 OneBot 且 `get_login_info` 恰好 +1；入站 `/echo` 仍走到插件并回到 IM。
- 恢复：关掉注入后同一条调用重新 `ok`（适配器不许把"上游坏了"记成永久状态）。

抓得住的真回归：把业务失败改成 `Err`（插件就会感知底层协议）、失败响应被造型成都成功的 0 值、5xx 触发重试风暴、故障污染共享 registry/HTTP client 把另一条链路一起带走、事件泵遇畸形帧被打死（进程还活着、其他断言全绿，只有这一条会红）。

#### `scenario_milky_upstream_fault_degrades`
同一套形态压在 Milky 上，锁的是**Milky 自己的 retcode 约定**（与 Satori 刻意不同）：
- 200 + 非 JSON → `status=failed / retcode=-1 / msg 含 "non-JSON body"`。
- HTTP 401 → `retcode=-401`、`msg` 含 `returned HTTP 401`、`wording` 以 `unauthorized` 开头（运维只看 wording）。
- 畸形入站帧后事件泵仍活着；一条坏帧最多引发 1 次外发（不许风暴）。
- Milky 坏、OneBot 照常；关注入后恢复 `ok`。

抓得住的真回归：负数 retcode 约定被"统一成正数"、wording 提示表被动、`normalize_response` 的非 JSON 分支退化、故障外溢。

### 文件 `scenario_host_call_surface.rs`（320 行，2 场景）

#### `scenario_host_call_errors_reach_plugin_verbatim`
锁：**宿主调用面的失败与保真，以一个插件实际看到的形状为准**。
- 未连上的 `self_id=99999` → 必须报 `bot not connected`，且 IM 侧 `get_login_info` 计数**一次都不许多**（否则就是"在线的那个 bot 代答"，跨账号泄漏）。
- 同 self_id 的 `send_group_msg` → 失败，且 IM 永远收不到那条消息体（副作用不外发）。
- `native:milky.get_login_info`（本机没配 milky）→ 报 `not configured`，且 IM **从没见过** `native:milky.*` 这个动作名（`ProtocolKind::parse` 漏一项就会让逃生门名字原样发给 IM）。
- 同一命令 3 次调用 → 上游恰好 3 次、参数逐字段等于插件给的（不许合并/缓存/串号）、3 次应答除宿主自己注入的 `echo` 关联号外完全一致、且 3 个 echo **互不相同**（不相同才证明是 3 次真实往返）。
- 上游业务失败（transport 正常、`retcode=1400`）→ 原样透出 `status/retcode/msg`，**且下一次同样的调用重新成功**（失败结果不许被缓存）。

#### `scenario_ambiguous_self_id_is_refused_not_guessed`
双协议（OneBot + Satori 都在线）宿主下：
- `self_id=0` 与 `self_id=99999` 都必须被拒（`multiple protocols configured`），并且**两台协议端一次调用都不许多**——拒绝必须是真的拒绝，不是"随手挑一条链路答了"。
- 显式 `self_id=10002` 的同样调用必须成功（正例，保证两条拒绝断言红的时候只能是路由原因）。

### 文件 `scenario_event_routing.rs`（467 行，1 场景）

#### `scenario_inbound_event_routing_keys_and_self_id`
锁的是**「哪些入站包允许被插件看到」这份 IM↔插件生态的接口契约**（此前只有纯函数单测，从未穿过真宿主 + 真插件）：
- `notice.notify`（poke）命中订阅、回文形态 `fullev|poke|poke|` 正确；同 `post_type` 的 `notice.group_recall`（没人订阅）**不外发** → 证明路由按 key 而非"凡是 notice 都发"。
- `request.friend` 完全不外发。
- `post_type` 是数字 5 → 不外发；**同一条包只把类型换成字符串就必须被处理**（正例配对）。这条如果退化，异构 IM 的畸形包会变成插件可见内容（注入面），而不只是丢一个事件。
- 自机回环守卫：发送者 `user_id` 属于宿主已知 bot id 的消息不得进命令监听（否则机器人自问自答），但必须**仍然进事件监听**（`fullev|msggroup|normal|10001` 必须出现，守卫不得顺手把事件监听一起屏蔽，审计类插件全靠 `message.group`），并且必须**被计数**：`recv_count +1`、`filtered_self_count +1`，两个计数器都通过**真实 HTTP 从 `/api/stats`** 读取（原因见 §8-F3：插件侧的 `get_stats` 根本没这个字段）。
- 归属面两条对照（F4 的证据，都是断言而不是观察）：
  * `self_id=88888`（本机不拥有的账号）+ 真人发送者 → 命令链照常跑，**且回信真的从这条连接发出去**
    （断言捕获到的外发 `send_group_msg` 带 `group_id=20001`）；
  * `user_id=88888`（另一个 bot 账号发的消息）→ 同样被当普通用户回答，且 `filtered_self_count` **不动**
    （证明守卫只认注册表聚合集合里的 id，聚合集合里没有它）。
- `meta_event` 的 `meta_event_type` 为数字 → 静默且**不投递**；为字符串 `lifecycle` → 命中 `meta_event.lifecycle` 且全场景恰好只投递 1 次（此前没有任何场景断言过插件能收到 lifecycle）。

### 文件 `scenario_concurrent_fanout.rs`（188 行，1 场景）

#### `scenario_concurrent_events_and_reaction_fanout`
- 24 条命令一次性压进同一群（不同发送者）：每条标记的回显**恰好 1 次**，且回显的 `group_id` 必须还是原群（跨 handler 共享会话状态就会红在这里）。
- 事件洪峰中插入的内建动作 `get_capabilities` 必须被应答且只 1 次（出站动作面不得排在入站事件后面被饿死）。
- 8 条带表情的命令同时在飞：总表情恰好 16 次；**每条触发消息各自** start==1、end==1、start 序号 < end 序号。表情模块的单测全是单条在飞，这条是唯一能看出"去重键从每条消息漂成全局/每插件"的黑盒视角——真发生时表现为"群里一忙，别人的进度表情就再也不出现"。

---

## 2. 夹具改动与「删除行」书面理由

`fake_im.rs` 是共用夹具，我只做**加法**，唯一的两处删除是同一件事：

```
- axum::response::Json(reply)        （serve_milky 的 /{*method} 处理器，hunk @@ -669,5）
+ axum::response::Json(reply).into_response()
- axum::response::Json(reply)        （serve_satori 的 /{*full_path} 处理器，hunk @@ -851,5）
+ axum::response::Json(reply).into_response()
```

理由：同一闭包里新增了故障注入分支 `return (status, text).into_response();`，两个分支返回类型不同，只能统一到 `Response`。`Json(x).into_response()` 与裸 `Json(x)` 对客户端逐字节等价（同 200 / 同 `application/json` / 同 body），不是行为变更。**等价性推理不算证据**，真正的证据是 §3 的全量 2 次绿：夹具是 34 个场景共用的，全量绿才证明这 2 处删除没有静默降低任何既有场景的覆盖面。

新增的夹具能力（都是加法，签名未动）：
1. `Chaos`（`pub`，实例级，`Chaos::{OFF, SERVER_ERROR, NOT_JSON, UNAUTHORIZED}`）+ `chaos_answer()`：协议端 HTTP 面的**中途**故障注入。刻意让 Satori 与 Milky 共用同一张故障表，这样两者归一化结果的差异（`500` vs `-401`）可证明是宿主契约差异，而非模拟器实现差异。注入时仍**先记账再答**，"上游确实被联系过、只是答得烂"才有依据。
2. `ImHandle::fail_next_actions(action, retcode, msg, times)`：上游**业务失败**注入（transport 健康、单 action `retcode!=0`），按 action 名精确命中，避免误伤无关断言。
3. `scenario_fault_isolation.rs` 内的通用观测 helper（`count_action` / `count_matching` / `wait_call_with` / `nth_reply` / `native_payload` / `native_err_tail` / `milky_group` / `drive_cfg*` 家族）供本轮 4 个文件共用，避免复制 4 份。
   `drive_cfg` 没有改 `rig::host_config`：后者只装 e2efull，而本轮需要 echo（把"入站事件真的走到 dispatch"显性化成协议端收到的一次调用），改它会同时动 3 条已绿场景的配置形状。

`main.rs`：+76 行，0 删除（4 条 `mod` + 6 个入口 + 两段分组注释）。

---

## 3. 全量连跑 2 次的 `test result` 原文

```
$ cargo test -p nyanyabot --test e2e_full > /tmp/e2e1.log 2>&1; echo "RC1=$?"
RC1=0
test result: ok. 34 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 127.81s

$ cargo test -p nyanyabot --test e2e_full > /tmp/e2e2.log 2>&1; echo "RC2=$?"
RC2=0
test result: ok. 34 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 110.74s
```

`--list` 交叉口径（必须等于 passed）：

```
$ cargo test -p nyanyabot --test e2e_full -- --list | grep -c ': test$'
34
```

本轮 6 个新场景在第 2 次全量里的原文：

```
test scenario_host_call_errors_reach_plugin_verbatim ... ok
test scenario_ambiguous_self_id_is_refused_not_guessed ... ok
test scenario_concurrent_events_and_reaction_fanout ... ok
test scenario_inbound_event_routing_keys_and_self_id ... ok
test scenario_milky_upstream_fault_degrades ... ok
test scenario_satori_fault_isolated_from_onebot ... ok
```


全套耗时 85s → 111～128s（+6 场景 / +6 台宿主）。两次全量之间我按 parent 的打回改过 F4 的证据断言，改完**重新连跑 2 次**：上面原文对应最终代码（文件 mtime 19:53:59 < 跑测 20:01:04 / 20:03:25）。

---

## 4. 残留进程净增

```
$ bash scripts/check-orphan-procs.sh          # 全量跑之前
  本次新泄漏(ppid=1 且 <=15min): 0
$ bash scripts/check-orphan-procs.sh          # 第 1 次全量之后
  本次新泄漏(ppid=1 且 <=15min): 0
$ bash scripts/check-orphan-procs.sh          # 第 2 次全量之后
  总数                 : 1834
  本次新泄漏(ppid=1 且 <=15min): 0   ← 收口判定看这个
  VERDICT: OK —— 本次运行无新孤儿（历史存量 1826 个属机器积压，需人工决定是否清理）
```

**净增 = 0 − 0 = 0。** 新场景全部走 `rig::run`（宿主 `process_group(0)` + 组杀 + 宿主直接子进程补杀 + 半途失败也回收），没有一处自己 `spawn` 进程。机器上 1826 个历史孤儿是本轮之前的积压，我没动（清理属破坏性操作，需你决定）。

---

## 5. `git diff --numstat` 原文

```
$ git diff --numstat
626	0	crates/nyanyabot/src/onebot/httpapi.rs
317	0	crates/nyanyabot/src/onebot/httpwebhook.rs
200	0	crates/nyanyabot/src/plugin/mod.rs
186	0	crates/nyanyabot/src/protocol/connect/frame.rs
301	0	crates/nyanyabot/src/protocol/connect/server.rs
311	0	crates/nyanyabot/src/protocol/satori/api.rs
272	0	crates/nyanyabot/src/stats/mod.rs
163	2	crates/nyanyabot/tests/e2e_full/fake_im.rs
76	0	crates/nyanyabot/tests/e2e_full/main.rs
```

**前 7 行不是我改的**：另一路 agent 正在同一工作树给 `src/**` 的 `#[cfg(test)] mod tests` 加单测
（`stat` 显示 17:52 / 19:1x 陆续落盘；本轮内我从 5 个文件看到 7 个文件，删除列全为 0）。
`verify-prod-untouched.py` 剥离 `#[cfg(test)]` 后判定生产码逐字节一致（§6），所以它们不算生产改动，
但会让 `--lib` 计数漂移（§7）并让 `clippy --all-targets` 变红（§6.1）。

我自己的范围：

```
$ git diff --numstat -- crates/nyanyabot/tests/e2e_full/
163	2	crates/nyanyabot/tests/e2e_full/fake_im.rs
76	0	crates/nyanyabot/tests/e2e_full/main.rs
```

4 个新文件是 untracked，因此不出现在 `git diff --numstat` 里（不是"没改动"）：

```
$ git status --short -- crates/nyanyabot/tests/e2e_full/
 M crates/nyanyabot/tests/e2e_full/fake_im.rs
 M crates/nyanyabot/tests/e2e_full/main.rs
?? crates/nyanyabot/tests/e2e_full/scenario_concurrent_fanout.rs
?? crates/nyanyabot/tests/e2e_full/scenario_event_routing.rs
?? crates/nyanyabot/tests/e2e_full/scenario_fault_isolation.rs
?? crates/nyanyabot/tests/e2e_full/scenario_host_call_surface.rs

$ wc -l crates/nyanyabot/tests/e2e_full/scenario_{fault_isolation,host_call_surface,event_routing,concurrent_fanout}.rs
695 / 320 / 467 / 188 = 1670 行新增，0 删除
```

**我范围内的删除行合计：2 行**，全部是 §2 说的那一对 `Json(reply)` → `Json(reply).into_response()`；
`main.rs` 与新文件 0 删除。

---

## 6. 门槛命令原文与退出码

取退出码一律 `> file 2>&1; echo $?`，不走管道。

```
cargo test -p nyanyabot --test e2e_full              RC1=0   34 passed; 0 failed（第 1 次）
cargo test -p nyanyabot --test e2e_full              RC2=0   34 passed; 0 failed（第 2 次）
cargo test -p nyanyabot --test e2e_full -- --list | grep -c ': test$'   → 34（与 passed 相等）
cargo test -p nyanyabot --lib --quiet                LIB_RC=0     839 passed; 0 failed（见 §7）
cargo clippy -p nyanyabot --test e2e_full -- -D warnings  CLIPPY_E2E_RC=0   0 error（我的范围）
cargo clippy -p nyanyabot --all-targets -- -D warnings    CLIPPY_ALL_RC=0   （19:2x 曾为 101，见 §6.1）
python3 scripts/verify-prod-untouched.py "$PWD"      PROD_RC=0
    OK: 已核对 8 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与 HEAD 逐字节一致
python3 scripts/check-orphan-rs.py crates/nyanyabot  ORPHANRS_RC=0
    OK: crates/nyanyabot 无孤儿 .rs 文件 / VERDICT: OK —— 所有 .rs 文件均在编译单元内
bash scripts/check-fmt-only-churn.sh HEAD            CHURN_RC=0
    OK: 相对 HEAD 没有「仅格式化」的 .rs 改动（所有改动都含实质内容变化）
bash scripts/check-orphan-procs.sh                   ORPHAN_RC=0  本次新泄漏 0
rustfmt --edition 2024 --check crates/nyanyabot/tests/e2e_full/main.rs   FMT_RC=0
```

`rustfmt --check main.rs` 会顺带检查它 `mod` 进来的整棵测试模块树，RC=0 说明本轮 6 个文件都符合 fmt。
**全程没有跑过 `cargo fmt`**。

我范围内的 clippy（`--test e2e_full`，RC=0）输出里另有 3 条 cargo 层 manifest 警告（`unused dependency axum-extra / futures / tower-http`）
与 1 条 build script 提示（`webui/out not found`）——都是既有状态，我没加任何依赖。

### 6.1 一条已经关掉的过程记录：`clippy --all-targets` 曾变红 30 分钟

19:2x 我实跑时是 RC=101，4 处 error 全在 `src/**` 的 `#[cfg(test)]` 单测里
（`src/stats/mod.rs:388` redundant_pattern_matching；`src/protocol/connect/frame.rs:204/225/298` useless_vec），
不是我改的，我也没去替他们改；已转给 src 所有者。20:0x 我复跑 `--all-targets` → **RC=0**，已关闭。
（顺带记一笔：parent 提醒了对方「别为了消 `redundant_pattern_matching` 把 `matches!` 降级成 `is_ok()`」——
那是拿断言强度换 lint，方向正确。）

## 7. `--lib` 计数漂移说明

基线 735。本轮实测 **839 passed / 0 failed**（时间戳 `2026-12-09 20:05:26 CST`，2.06s）。
同一次会话里我先后量到 801（19:01）→ 822（19:29）→ 839（20:05），差值全部来自另一路 agent 持续往
`src/**` 的 `mod tests` 加单测（§5 那批 src 文件）。`tests/e2e_full/**` 是独立编译单元，不参与 `--lib`，
所以这条只用来证明"我没改坏 lib 侧"：**0 失败**成立。

---

## 8. 黑盒跑出来的可疑行为（**只列不改**，都需要动生产码）

### F1 两个协议适配器都把缺字段的入站事件补成 0 值消息交给 dispatch；Milky 那条还会真的执行命令
- Milky 位置：`crates/nyanyabot/src/protocol/milky/translate.rs:257-260`（`i64_field(data,"peer_id"/"sender_id"/"message_seq")`）+ `:1047-1049`（`i64_field` 缺字段 → `unwrap_or(0)`）。
- 现象（宿主日志实证，取自本轮真实运行目录）：
  `message received group_name= group_id=0 user_name= user_id=0 /echo E2E-MILKY-GARBAGE-NOSEQ real_seq=0`
  紧接 `command matched plugin_id=external.echo` —— **一条没有群、没有发送者、没有序号的帧驱动了一次真实外发**。
- 为什么去重救不了：`crates/nyanyabot/src/dispatch/mod.rs:68-73` 的前置条件是
  `is_message_dedup_enabled() && message_type=="group" && group_id > 0 && message_seq > 0`，
  0 值直接被跳过 —— 上游重发同一条坏帧会被**反复应答**。
- Satori 并非更严格，只是**丢的是正文字段**：同一批畸形帧里两条也进了 dispatch
  （`message received group_name= group_id=0 user_name= user_id=0  real_seq=0`，正文为空），
  因为正文空所以没匹配上命令，才显得"被丢了"。缺 `channel` 的那条（带命令的）才真的没产生外发
  （`NyaNyaBotConnect/src/downstream/satori_translate.rs:44` `ev.get("channel")?` → 整条返回 None）。
- 结论：畸形帧在**两个**协议适配器边界上都不被拒收，只是可执行性不同。这条与
  `crates/nyanyabot/src/protocol/mod.rs` 开头「插件对底层协议无感」的设计约束冲突，
  需要生产码决策（适配器边界就拒收，还是 dispatch 拒 `group_id==0` 的群消息）。
- 场景里的处理：Milky 侧**不写**"畸形帧不得外发"的断言（当前为假），也不写"确实外发"（会把疑似缺陷焊死）；
  只断言"事件泵存活 + 一条坏帧最多引发 1 次外发（无风暴）"。Satori 侧断言的是可执行事实：
  带命令的那条畸形帧**没有产生任何外发**。

### F2 `native:milky.*` 逃生门把上游失败吞成都成功
- 位置：`crates/nyanyabot/src/protocol/milky/mod.rs:138-141`（`call_native` 只 `Ok(response.data)`，丢弃 `status`/`retcode`）→ `crates/nyanyabot/src/protocol/mod.rs:377-386`（拿到 `data` 后一律包成 `status:"ok", retcode:0`）。
- 现象：把 Milky 上游打成 500 / 非 JSON 后，`native:milky.x` 的应答仍是 `{"status":"ok","retcode":0,"data":null}`，插件无法区分"调用失败"和"调用成功但没数据"。
- 对照：`crates/nyanyabot/src/protocol/satori/mod.rs:347-366` 至少 `warn!` 留痕（但同样返回 `data`，形状问题一致）。
- 修法需要动生产码（例如失败时让 `call_native` 返回 `Err`，或让 registry 在 `status!="ok"` 时透传归一化响应）。我的两个故障场景因此**只走语义口径**，不走逃生门口径。

### F3 自机过滤计数对插件完全不可见
- 位置：`crates/nyanyabot/src/pluginhost/host_service.rs:267-272`，`GetStatsResponse` 只有 `recv_count/sent_count/start_time/uptime`；`filtered_self_count`、`dedup_count` 只在 `crates/nyanyabot/src/web/mod.rs:445-455` 的 `/api/stats` 暴露。
- 现象：`/full_stat` 回显是 `Ok(GetStatsResponse { recv_count: 2, sent_count: 11, … })`，没有过滤计数。插件侧写"被过滤"和"被丢弃"是同一个样子。
- 我的场景绕道 `/api/stats`（真 HTTP + 真登录）读这两个计数器；建议后续在 proto 里补字段，让插件/探针也能看。

### F4（已按你的打回**重写**）反向 WS 的账号归属：一条连接只认一个 bot id
**先认错**：我原来的写法「守卫只看 user_id 不看 self_id ⇒ 别人账号自己发的消息照跑命令链」
是**错的**——你对 `dispatch/mod.rs:190` 的读法正确，`all_bot_ids()` 是聚合集合，
已识别/已配置的 bot 自己发的消息确实会命中并 `return`（我的 Q4 断言也证明了这点：
`user_id=10001` 的那条只留下 `message received`，**没有** `command matched`，且 `filtered_self_count` +1）。

真实机制有两条，都在**归属**这一层，不在回环守卫那一层：

1. **入站 `self_id` 被无条件覆写。** `reversews/mod.rs:569-576` 的 `ensure_self_id`
   （入站路径 `:371` 调用，注释原文 "Apply Go ensureSelfID: when connection is identified,
   **always overwrite** self_id"）把事件的 `self_id` 改写成**这条连接自己识别出的** bot id。
   所以 dispatch 根本看不到我推的 88888。
2. **registry 只认它识别过的 id。** 一条连接只做过一次 `get_login_info` →
   `all_bot_ids() = {10001}`；同一条 WS 上的第二个账号既不被 1 区分，也不在这个集合里。

**可复现构造（黑盒，宿主只连了 self_id=10001 的 FakeIM）**

| 推的事件 | 结果（宿主日志 + 捕获到的外发） |
| --- | --- |
| `self_id=88888`, `user_id=777010`（真人）, `/echo E2E-SELFID-NOT-OWNER` | `command matched plugin_id=external.echo`（11:48:02.926）→ 外发 `send_group_msg {"group_id":20001,"message":"e2e: E2E-SELFID-NOT-OWNER"}` **真的到达 IM** |
| `self_id=任意`, `user_id=88888`（**另一个 bot 账号**发的消息）, `/echo E2E-FOREIGN-BOT-SENDER` | 同样被当普通用户消息执行并回答，且 `filtered_self_count` **不动**（守卫没见过 88888） |

第一条的反证时间也取自日志：从 `message received`(11:48:02.911) 到 `command matched`(.926) 只有 **15ms**
⇒ 说明回信时用的 self_id 已经是 10001，而不是 88888（否则会卡在 `reversews::call_with_bot`
`mod.rs:166` 那个 2s 识别等待里然后报 `bot not connected: 88888`）。

**后果（多账号共用一条反向 WS，例如 NapCat 双号）**
① 账号 B 收到的消息被 A 认领并回答：用户看到的是 A 插话回答本该 B 回答的问题；
② 账号 B **自己发的**消息（例如 B 上别的机器人在群里说话）不被自机守卫拦下 → 真正的跨 bot 回环风险仍然在，
但根因是"registry 不知道 B"，不是"守卫读错字段"。
③ 单传输部署还会掩盖它：`transport.rs::pick` 在 `transports.len()==1` 时把不属于自己的 self_id
**也交给这条唯一传输**（`:169-173` 的注释写明了这个取舍），所以连"路由失败"这个信号都没有。

**场景里的处理**：两条都写成断言并加注释（Q4 的 `E2E-SELFID-NOT-OWNER` 与 `E2E-FOREIGN-BOT-SENDER`），
把"现状是被回答而不是被拒"钉住；将来若按 Go 的多 session 语义改成**一条连接识别多个 self_id**，
这两条会红，改动者必须显式确认新归属语义。修它需要动生产码（识别阶段收集全部 self_id、
或按 `self_id` 分片 session 与 `all_bot_ids()`），我没碰。

### F5 数字类型判别字段的包**完全静默**：不日志、不计数、不投递
- 现象（最新一次 `q_routing` 运行的宿主日志实证）：`post_type: 5` 与 `meta_event_type: 3` 的包
  在日志里**一个字都没出现**（该日志里只有 3 条 `message received`，都是合法消息），也没有任何 warn。
- 比"只缺一个 warn"更严重一点：`post_type` 是用 `get_string` 读的，数字值读成空串，
  于是在 `dispatch/mod.rs:183-185` 的 `if post_type != "message" { return; }` 处直接返回，
  **连 `inc_recv()` 都没走到**——所以 `/api/stats` 的 `recv_count`、`dedup_count`、`filtered_*`
  任何一个计数器都不会动。异构 IM（不少实现把 `post_type` 发成数字）大量存在这种写法，
  现在的表现是"机器人就是不回，且所有指标看起来一条都没收到"。
- 建议：`compute_event_keys` 的失配路径补一个 debug 计数 + 一次性 warn（别每帧刷）。

### F6（夹具自身局限，非生产问题）
`fake_im.rs` 的 `serve_milky` / `serve_satori` 把 `/event` 的唯一 receiver `rx_holder.take()` 走后**不归还**：宿主一旦重连，该协议在测试里永久变聋。我在追 F1 时因此无法区分"事件泵被打死"和"泵重连成功但夹具喂不到新连接"。建议后续改成 per-connection sender 列表（本轮按要求没做结构性重构）。

---

## 9. 我自己被推翻的假设（按代价排序）

1. **"两个 fixture 事件互不影响"——错，代价最大（而且我第一次改对了地方、第二次才改对）。**
   `milky_ev::group_message` 硬编码 `data.message_seq:45001`，去重键是 `(group_id, real_seq)`
   → 我第二条合法 Milky 事件被**自己的夹具**当成重投丢弃，于是判定"Milky 事件泵被畸形帧打死"。
   真因是 seq 撞车；改法是把 `message_seq` 显式改掉（`milky_group()` 助手）。代价：一次 45s 超时 +
   一个差点写进报告的假缺陷结论 + 一次日志取证才翻案。
   接着我在 Satori 侧**先猜错了去重键**：我先覆盖了 `sn`（以为那是序号），后来从日志
   `real_seq=638279801842109594` 反推，才对上 `satori_translate.rs:13/79` 的事实——
   Satori 的 `real_seq` 来自 **`message.id` 的稳定哈希**（夹具硬编码 `"m-1"`），`sn` 根本不是去重键。
   最终场景覆盖的是 `message.id`。教训：**"覆盖了某个看起来像序号的字段"不等于"覆盖了去重键"**，
   去重类陷阱要用日志里真正出现的那个值反推，而不是看字段名。
2. **"dispatch 会按 `self_id` 过滤掉别的账号"——错。** 我第一版 Q4 就是照这个预期写的（"地址指向别的机器人的消息必须被丢弃"），实测**被回应了**。源码事实：守卫比的是发送者 `user_id`（`dispatch/mod.rs:190`），`self_id` 只用于回信路由与表情上下文。教训：我写断言之前只扫了 `compute_event_keys` / `match_event` 附近，没读到守卫那一段——**"读了相关代码"不等于"读了被断言的那一行"**；现在我的做法是先把要断言的那个判断语句连行号抄进注释，再写断言。
3. **"插件能从 `get_stats` 看到 `filtered_self_count`"——错。** 断言直接暴露成 `GetStatsResponse` 里没有该字段（F3）。改走 `/api/stats` 反而得到一条更强的跨进程断言。
4. **"`/api/stats` 把计数器嵌在 `stats` 下"——错。** 我照抄了某条在进程内测试里看到的 `bj["stats"][…]`，那是另一个端点的形状；`/api/stats` 是扁平键。
5. **"同一命令 3 次调用应答逐字节一致"——错，而且是我的断言写坏了。** 宿主给每次出站调用注入新的 `echo` 关联号。正确契约是"去掉 `echo` 后完全一致 + 三个 `echo` 互不相同"，后者还额外证明了"3 次是 3 次真实往返"。（父代理确认：这是修断言，不是放宽。）
6. **"数夹具的总新增调用数就能证明畸形帧什么都没制造"——错。** 同一宿主上还挂着 e2efull 的 `message.group` 监听，它会为同一条事件合法地再外发一条。所有"没有发生"的断言必须按**标记**计数，不能按总数。
7. **"上游业务失败可能被宿主转成 gRPC `Err`"——被证伪（正向）。** 实测 `retcode=1400` 原样透出。我原本准备了两套断言，最后只留了正例。
8. **"扩展 `rig::host_config` 加 echo 更省事"——不做。** 它会同时改变 3 条已绿场景的配置形状；本轮另有"删除行为 0"的纪律，改成本文件内的 `drive_cfg / drive_cfg_web / drive_cfg_controls` 家族。
9. **过程性错误（必须记下来，因为它伪装成产品缺陷）**：我在重写 Q4 时**误删了两次 `/full_stat` 推送**，只留下"等回显"，于是场景表现为"宿主 60s 不应答"。这看起来完全像产品 bug，实际是我自己删掉了触发。修法不是加超时，而是把"删除行必须为 0"变成机器口径（父代理的 numstat 机检正是为此）。今后我改共用夹具后会立刻 `git diff` 通读，而不是先怀疑被测系统。
10. **F4 的机制我说错了，被 parent 打回后才发现自己停在半路。** 我看到"self_id=88888 的消息被回答了"就直接写成「守卫只看 user_id 不看 self_id ⇒ 别人账号的消息照跑命令链」。实际再往前追一跳就知道：`reversews::ensure_self_id`（`mod.rs:569`，入站 `:371` 调用）会**无条件把入站 self_id 覆写成本连接识别出的 bot id**，dispatch 从来没见过 88888；而守卫按 `user_id` 查聚合集合这件事本身是对的（parent 的读法正确）。真正的缺陷是**归属**：一条连接只认一个 bot id，所以第二个账号既不被区分也不在 `all_bot_ids()` 里。教训：**跨进程边界上"我推的字段值"不等于"被测代码看到的字段值"**，中间层可能改写它；断言观察到现象之后，还要用「时间差」这类反证（本次是 15ms ≪ 2s 识别等待）确认它走的是哪条路径，才配写"机制"。

---

## 10. 本轮没做、建议下轮做

1. **正向 WS 的凭据与自愈面**（本轮**未验证**，只是候选方向 + 我读到的线索）：`host.rs` 把 `access_token` 写进 `onebot.forward_ws` 配置，`forwardws.rs` 的测试注释里提到「必须在查连接之前就返回 1404」「断链时该报传输错误而不是 1404」，说明这条链路有自己的失败归一化策略；但 **token 到底在 URL query 还是 Authorization 头、错 token 时握手返回什么、宿主是否按 backoff 持续重试**，我都没有实测。要写成场景需要给 `serve_forward_ws` 增加：token 校验、原始帧记录（畸形帧不进 `calls` 就无从断言）、以及**可重连**的事件通道（同 F6，现在第二个连接拿不到 receiver）。改动面大于剩余预算，故搁置，**下一轮请先取证再写断言**。
2. **默认落库（sqlite）**：`chatlog` 默认关闭、`database_uri` 默认空（宿主日志 `chatlog disabled (empty database_uri)`），当前落库覆盖只有 docker 版 PG。建议配 `database.uri = sqlite://…` 后从测试进程直读库文件断言行数/列值，并把"同 real_seq 重投不产生第二行"钉在存储层。
3. **配置面**：`PUT /api/config` 是否落盘（重启后仍生效）、非法 PUT 是否**不改磁盘**（原子性）、`config.json` 语法坏时宿主是否拒绝启动且不覆写用户文件。三条都能纯黑盒断言。
4. `fake_im.rs` 的 `/event` 单连接局限（F6）修掉之后，F1 的"泵死 vs 重连"才能被场景本身区分；现在只能靠日志取证。
5. 机器上 1826 个历史孤儿进程（约 4.6GB RSS）需要人工决定是否清理——它会把任何"宿主起不来 / 插件注册超时"表现放大成看似随机的失败。本轮我还遇到过一次外因抖动：同一场景在 load average 27 时宿主 30s 没起监听，第二次重跑即通过；`rig` 的 30s 端口上限在这种机器上偏紧，可考虑放宽到 60s（属夹具改动，未动）。
