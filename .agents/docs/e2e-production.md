# 生产环境 E2E 测试体系（tests/e2e_full/）

> 状态：**34 场景全绿**（口径：`cargo test -p nyanyabot --test e2e_full -- --list` 实测得 34，
> 分属 19 个 `scenario_*` 模块；45 功能点覆盖 + 协议矩阵 + 压力边界 + 去重统计 + 命令表情 +
> 宿主内建动作 + `native:` 逃生门）。本文是完整交接文档：
> 场景矩阵、生产知识、测试体系自身抓出的缺陷全记录。
> 注：本文不沿用早期「28 场景 / 串行约 74s」的计时——该数字对应的是旧场景数，
> 本轮未重新测量总耗时，需要时用 `time cargo test -p nyanyabot --test e2e_full` 现测。
> 新增场景/排查失败时**必读**。
>
> 场景数**不要手改本行以下的标题数字**去追平脚本：`scripts/ci-test.sh` 用
> `grep -c '^async fn scenario_' main.rs` 现场计数，文档这两处（状态行 + 第二节
> 标题）是唯一需要人工同步的地方——加/删场景时一起改，别只改一处。

## 一、定位与形态

**黑盒验收**：不像单组件 e2e 那样在进程内拼装，而是把系统当成生产部署——
真编译的二进制（宿主/Connect/插件）、真配置文件落盘、真 socket、真崩溃语义。
「模拟生产环境，完整统一测试，模拟实际的行为」（用户原话）。

```text
编排器（main.rs）
  ├─ 端口分配 / 工作区沙盒（每场景独立 tempdir）
  ├─ ManagedProc（spawn → stdout/stderr 落盘 → 失败 dump 尾部 → stop）
  ├─ E2E_SERIAL 全局串行锁（每场景拉真实进程，并行必不稳；速度不敏感）
  ├─ rig.rs（K/L/M 组共用夹具：run() 把「必须 teardown」收敛到一处）
  └─ Fake IM 模拟器（fake_im.rs）
       ├─ 通用人格：递增 message_id / 查询应答 / Bearer 语义
       ├─ 平台人格面具：set_persona_app_name（NapCat/Lagrange/...）
       ├─ 双形态：正向 WS server + 反向 WS client（rev_ws_pump 共用泵）
       └─ 断言面：ImRecord 留档所有 action 调用（文本/群号可过滤）
```

## 二、场景矩阵（`--list` 实测 34 条测试／19 个 `scenario_*` 模块，crates/nyanyabot/tests/e2e_full/）

| 场景 | 文件 | 验证什么 |
|---|---|---|
反向 WS 全链 | scenario_reversews.rs | FakeIM→宿主→echo 插件→回显（基线） |
正向 WS 全链 | scenario_transports.rs | 宿主作为 client 连模拟器 |
HTTP API+Webhook | scenario_transports.rs | 事件 POST 入站；**双传输路由边界断言** |
Connect Noise 全链 | scenario_connect.rs | FakeIM→Connect(KKpsk0)→宿主→插件；断链重启恢复 |
错误 token | scenario_lifecycle.rs | 拒绝 + 宿主存活 + 正确 token 仍可用 |
断线重连 | scenario_lifecycle.rs | 主动断→重连→前后两轮回显 |
双 bot 共存 | scenario_lifecycle.rs | 两 self_id 各自回显 + 无串扰反断言 |
心跳超时 | scenario_lifecycle.rs | 杀 Connect（无 bye）→ 宿主断链/存活 |
5 平台人格 | scenario_personas.rs | 每平台：回显照常 + 惰性探测触发 + 变体识别 |
CQ 码混合 | scenario_messages.rs | at/文本/回复/图片数组段 → content 提取 |
recall/request | scenario_messages.rs | notice/request 穿透到 e2eprobe（flag/seq 透传） |
**1404 拦截** | scenario_messages.rs | PicoOnebot 人格 + probe_call 调不支持 action → 响应含 1404 **且绝不达模拟器** |
PG 落库 | scenario_persist.rs | 200 条 → 直查 COUNT + 内容抽查（不可达优雅跳过） |
千条吞吐 | scenario_persist.rs | 1000 条连发：宿主存活 + dispatch 全收（数生产日志） |
私聊命令 | scenario_plugin_ecosystem.rs | /full_priv → send_private_msg + user_id 语义 |
插件崩溃恢复 | scenario_plugin_ecosystem.rs | full_die panic → 宿主活 → ensure_awake 拉活再应答 |
命令前缀覆盖 | scenario_plugin_ecosystem.rs | command_prefix 换 ! 前缀：/ 失效 + ! 生效双向 |
WebUI 鉴权链 | scenario_webui_api.rs | 401→cookie→status→logout 失效，9 端点全覆盖 |
message_sent | scenario_events.rs | 到达事件监听 + **不**触发命令（Go 双语义） |
戳一戳 | scenario_events.rs | notice.notify（full key 只两段的知识源） |
黑名单/白名单 | scenario_platform_ops.rs | 黑用户拒 + 白组放行 + 非白组反断言 |
E3 overrides 正则 | scenario_platform_ops.rs | {pattern,replacement} 改写 echo [up] $1 |
双bot人格 | scenario_platform_ops.rs | NapCat+Lagrange 同宿主各自回显+串扰反断言 |
重启持久化 | scenario_platform_ops.rs | 改配置→重启→新前缀 v2 生效 |
Milky 全链 | scenario_protocols.rs | message_scene=friend→private / HTTP API 回显 / get_status |
Satori 全链 | scenario_protocols.rs | /v1/events WS + IDENTIFY 握手 + 通配 API 回显 |
Satori 未知事件兜底 | scenario_protocols.rs | meta_event/unknown 不丢弃（unknown 订阅兜底） |
10KB 长消息 | scenario_edge.rs | 100 段数组混合（at/text/reply）→ content 提取不截断 |
冷启动竞态 | scenario_edge.rs | 端口半就绪即连即发（call_with_bot 2s 窗口兜底） |
real_seq 去重 | scenario_edge.rs | 同 seq 推两次只处理一次 |
stats 递增 | scenario_edge.rs | full_stat 两次 recv_count 严格递增
**命令表情端到端** | scenario_reactions.rs | 宿主真的对 IM 发了 `set_msg_emoji_like`：start/end 各一次且 start 早于 end；重复上报 effective 不重复发 start；无进度上报时宿主收尾补发一次（两条路径时序可区分）；`start_enabled=false` 只发 end；未配置命令与非命令消息零发送；事件不带 `message_id` 时退用 `real_seq`（实测表情记录里出现 `message_id=778001`）；`enabled=false`（默认）零发送但命令照常执行
**get_capabilities 内建动作** | scenario_host_api.rs | 插件 `call_onebot("get_capabilities")` 拿到已注册适配器能力列表（protocol=onebot + group/private/reaction/native_api/cq_code）；**IM 侧看不到该 action**（宿主路由前拦截，非转发）；两次调用结果完全一致
**native: 逃生门** | scenario_host_api.rs | 与 OneBot 语义口径**成对对比**：`native:satori.message.create` → IM 收到 `v1/message.create`（只在第一个点号切分）且 body 原样（未识别键存活）；同动作走语义口径 → 收到翻译产物 `v1/message.get` 且 body 被重建（键被丢、数字字符串化）；OneBot 语义里不存在的 `e2e.native.probe` 只有逃生门能直达（语义口径得 1404 且不出网）；双协议宿主下列出 2 个适配器、features 各表其主 |

## 三、e2eprobe 插件（crates/nyanyabot-plugin-e2eprobe/）

**唯一目的**：打通「任意 action + 任意事件」的断言面。
- `/probe_call <action> <json>`：调任意 call_onebot，响应原样回发来源群
  —— 1404 拦截、失败路径全可断言
- 事件监听 `evt.probe.notice`/`evt.probe.request`：notice/request 类
  （无命令入口）摘要回发探针群 **90001**
- **仅测试环境可用**（依赖全量 call 权限）

## 三之二、e2efull 插件（crates/nyanyabot-plugin-e2efull/）——全功能探针

为功能全覆盖需求（45 功能点）打造，与 e2eprobe 互补：
- **命令面**：full_priv（私聊）/ full_dep（call_dependency 跨插件）/
  full_cfg（配置回显）/ full_die（崩溃注入）/ full_stat（get_stats）/
  **full_react**（连报两次 `report_command_effective`，参数 `silent` 则完全不报，
  用来分别驱动宿主的「进度上报」与「收尾补发」两条表情路径）/
  **full_cap**（调 `get_capabilities` 并原样回显应答 JSON）/
  **full_native `<action> <self_id> <params-json>`**（把任意 action 连同 self_id
  透传给 `call_onebot` 并回显应答——逃生门与语义口径的成对对比靠它，
  不必为每个对比再加一条命令）
- **事件面（exact 选择器 × 5）**：`evf.msg.group` / `evf.msg.private` /
  `evf.metalifecycle` / `notice.notify` / `message_sent`——
  每个订阅是 selector 语义的活文档
- **cron**（每分钟）/ **exports**（double 倍乘，供 call_dependency 断言）/
  **configure 热更回发**（fullreconf|… 到探针群 90001）

## 三之三、FakeIM 的三种协议形态

FakeIM 支持三种协议形态（实现见 `fake_im.rs` 底部）：

| 形态 | 启动 | API 面 | 事件面 |
|---|---|---|---|
| OneBot（默认） | `rev_ws_pump` / `serve_forward_ws` | WS 同通道 | WS 同通道 |
| Milky | `serve_milky` | HTTP `POST /<method>`（同端口） | WS `/event`（同端口） |
| Satori | `serve_satori` | HTTP `POST /{*path}`（通配） | WS `/v1/events`（含 IDENTIFY/READY/PING/PONG 握手） |

事件构造器：Milky 用 `milky_ev::group_message` / `private_message`
（`event_type: message_receive` + `message_scene: group/friend`）；
Satori 用 `satori_ev::group_message` / `unknown_type`（`type: message-created` / 任意未知字符串）。

## 四、测试抓出的生产知识（写进了代码注释，此处索引）

1. **`plugin_controls.<pid>.enabled: true` 是命令分发的前提**——`plugins`
   里有参数 ≠ 启用。默认无 controls 即不启用（骨架期抓出）。
2. **平台探测是惰性的**：首个有效 `call` 才发 `get_version_info`，
   连接即探测不存在——场景断言必须排在回显之后（personas 期抓出）。
3. **双传输路由边界**：webhook(入)+http_api(出) 形态下，两者都不声明
   持有 bot → `pick(self_id)` 拒绝出站调用。多传输部署需要至少一个
   声明持有 bot 的传输（反/正向 WS 握手注册）（传输矩阵期抓出）。
4. **宿主路径解析**：`data_dir = $CWD/data`、插件目录 = `$CWD/plugins`、
   插件识别按文件名前缀 `nyanyabot-plugin-*`。
5. **数组消息与纯文本的 content 注入路径不同**，斜杠前缀可能保留——
   插件解析需容错（e2eprobe 期抓出）。
6. **chatlog 唯一键 `UNIQUE(group_id, real_seq)`**：吞吐测试必须每条
   递增 seq，否则被合并（persist 期抓出）。
7. **tracing 彩色输出把字段与值用 ANSI 码夹开**：纯文本
   `contains("group_id=9528")` 永不成立，先 `strip_ansi`；但 `grep -ac`
   二进制安全不受影响（persist 期抓出——排查时别被它骗）。
8. **自依赖被 Forbidden**：插件 call_dependency 自己是非法的
   （宿主按 descriptor.dependencies 白名单校验——全覆盖期抓出）。
9. **OverrideRule 是 `{pattern, replacement}` 正则对**：非 action/value
   结构——写错了宿主 init 直接 fail（manifest 解析层就拦下）。
10. **message_sent 的 full key 无 message_type 后缀**（就是
    `message_sent`）；**notice 的 full key 只两段**：notice_type 参与、
    sub_type 不参与（`notice.notify` 而非 `notice.notify.poke`）。
11. **命令表情有两条宿主触发路径，用「相对回显的时序」区分**：插件调
    `report_command_effective(trace_id)` → `maybe_send_start` **立刻**发 start
    （早于 handler 自己的回显）；插件不报进度、只在末尾 `handled=true` →
    `finish_reactions` 在 handle 返回**之后**补发 start（晚于回显）。
    `claim_start_send` 用乐观占位保证同一 trace 只发一次，且 `finish_reactions`
    靠 `take()` 摘走上下文、天然幂等。**表情静默不发的常见原因是 message_id 无效**：
    `extract_message_id` 优先取 `message_id`，为 0/空则退 `real_seq`，两者都缺
    就直接跳过（宿主只 warn，不报错）——场景造事件时必须带非零 `message_id`。
12. **`get_capabilities` 与 `native:` 都在 `ProtocolRegistry::call` 里、进入任何
    传输路由之前拦截**（`protocol/mod.rs`）。所以黑盒判据是双向的：插件拿得到
    应答，同时 IM 侧**绝不能**出现 `get_capabilities` 这个 action（出现了就说明
    拦截点被挪到了路由之后）。做成「动作」而不是新 RPC 的代价是零——插件不用
    改 proto 就能查到协议能力。
13. **`native:<proto>.<action>` 只在第一个 `.` 切分**，因为 Satori 的 action 自带
    点号命名空间（`native:satori.message.create` → 协议 `satori` + 动作
    `message.create`）。协议名不可识别时 `parse_native_action` 返回 `None`，请求会
    **静默降级**成普通 action 路由到别的适配器——所以断言必须验「IM 收到的 action
    名字」而不只是「调用成功」。Satori 原生口 = 原样 `POST /v1/<action>`：
    params 逐字节透传（未识别键存活、数字不被字符串化），返回值也不经
    `shape_onebot_data` 造型；语义口径则会重命名方法并**逐字段重建** body
    （未识别键被丢、id 统一字符串化）——这是成对对比能成立的根因。
14. **多协议宿主里 `self_id` 必须分叉**（本项目用 OneBot 10001 / Satori 10002）：
    `resolve(0)` 在「两个适配器都持有 bot」时直接报 `multiple protocols`，
    而 `resolve_kind(_, 0)` 不受限。所以逃生门口径用 `self_id=0`，语义口径必须
    显式带目标协议的 self_id。另外宿主起机阶段探针的 `configure()` 回显会走
    `resolve(0)`，**落到哪个适配器取决于当时谁先 identified**——实测它会经
    `message.create` 落到 Satori（内容 `fullreconf|{}`），所以按 action 名断言
    原生调用时必须再按 params 子串甄别，否则会挑到这条无关记录（M 组首跑就是这么红的）。

15. **Satori 的 action 翻译用 `content` 字段**（不是 OneBot 的 `message`）——写断言时
    必须区分两套字段名（G 组抓出）。
16. **`message_prefix` 的 `^/` 匹配的是 content 拼接后的整个字符串**：命令必须落在
    **首段**。H1 长消息场景抓出：100 段数组里只有末段带命令时**永远不触发**。
17. **axum WS 的 `send`/`recv` 是原生方法**，不需要 `futures_util` 的 `SinkExt`/`StreamExt`
    （G 组 clippy 抓出）。这条与「`axum-extra`/`futures`/`tower-http` 三个依赖因未使用被删除」
    （主干 PR #27）相互印证：删的是**顶层 `futures` 族**，保留 `futures-util`。
18. **`eventually()` 的 `.last()` 单条陷阱**：若事件回调返回 `Option`，`.last()` 在只有
    一条时可能返回旧数据 —— 需等计数到 N 再取第 N 条（J2 stats 场景抓出）。

## 五、测试体系抓出的宿主/Connect 缺陷（已修复）

| 缺陷 | 根因 | 修复 |
|---|---|---|
Connect 下游双实例 | build_downstream 构造 A、main 又 new B 去 spawn；identified 写 B、hello 读 A → bot 表永远空 → 宿主拒发全部出站 call | 构造与 spawn 合并进 build_downstream，全局唯一实例（Connect 6700915） |
identified 晚于 hello 竞态 | 握手瞬间 hello 赶不上异步 identified 且永不重发 | bot watcher 每 2s 快照比对重发（同上） |
宿主 fmt 欠账 / proto unused-dep | 无 CI 时代漏网；三 checkout 后 -D warnings 门槛暴露 | PR #17/#18（另见 ci-testing.md） |

## 六、运维教训（测试基建自身）

1. **失败路径必须 stop**：早期 panic 跳过 stop，一轮失败积累 27 个残留
   宿主进程 + 84 个临时目录——所有场景已改全路径 teardown。
   排障前先 `ps aux | grep target/debug/nyanyabot` 清残留。
2. **外部仓库二进制每次构建**（`ensure_external_bin`）：宿主构建不带动
   Connect 仓库，旧二进制会**静默跑旧逻辑**（排查日志修复不生效时踩过）。
3. 中转仓（/tmp/nnbc_push）推送 Connect 前 `diff -rq` 核对 src/ 与 tests/。
4. 串行锁下的失败定位：`cargo test --test e2e_full scenario_xxx` 单跑。
5. **新场景一律走 `rig::run(...)`，不要自己 spawn**：`Drop::drop` 必须同步，没法
   在里面 `await` 关链路/收进程，所以 RAII 兜底不成立。`rig::run` 把 body 抽取
   模式固化成结构——进程句柄只存在于私有 `Guard`，场景体拿到的是可克隆的 `Rig`
   视图（只有链路 + 观测句柄），body 里随便 `?` 早退都照样回收宿主。
   写法照抄（`rig.rs` 的 `run()` 是入口，三段式在 `run()` 末尾；宿主 spawn 与
   `process_group(0)` 在 `drive_up()` 里。**这里刻意不写行号**——代码一改行号就漂，
   认符号名）：

   ```rust
   pub async fn my_scenario() -> anyhow::Result<()> {
       let ws_port = crate::alloc_port();
       let cfg = rig::host_config(ws_port, crate::alloc_port(), controls, None);
       rig::run("tag", ws_port, cfg, rig::E2EFULL_BINS, body_mine).await
   }
   async fn body_mine(rig: rig::Rig) -> anyhow::Result<()> { /* 这里随便用 ? */ }
   ```

   `run` 内部是 `let result = body(rig).await;` → 无条件 `guard.teardown()` → `result`；
   `teardown` 做四件事：关链路 → `kill -9 -<pgid>`（宿主+插件一锅端）→ 补杀已登记的
   直接子进程 → reap 宿主。`drive_up` 半途失败也会先 `kill_group` 再抛错，不留孤儿。
   2026-12 实测（K/L/M 三组，`Rig` 版）：单场景跑完 `ps` 孤儿数**净增 0**，
   且按沙盒目录归因 `lsof +D <sandbox> -a -d cwd` → 存活进程 0。
   同一套组杀后来也提进了共用的 `ManagedProc`（见 §六.9），**28 个场景全覆盖**。
6. **`scenario_` 前缀是机检口径，不是风格**：`ci-test.sh` 第 3 层用
   `--skip scenario_` 排除黑盒场景、只在 3.5 层跑。场景数**唯一权威口径**是
   `cargo test -p nyanyabot --test e2e_full -- --list | grep -c ': test$'`
   （**不要再用 grep 数函数名**，见下方教训）。因此①测试入口必须以 `scenario_` 开头
   ②**helper 绝不能**以 `scenario_` 开头（`scenario_lifecycle.rs` 的
   `scenario_reversews_pump`、`scenario_reversews.rs` 的 `scenario_body` 已经害
   人误判过「有场景没登记」）。新 helper 用 `drive_*` / `body_*` 命名。

   > **为什么口径换掉了（2026-12-09，提交 `fe754ab`）**：本节原本写「场景数由
   > `grep -c '^async fn scenario_'` 现场算」——上面①②两条禁令就是为它服务的。实际
   > 连续算错两次：按整个目录数函数名得 **30**（正是被那两个 helper 多算），改数测试注解
   > 又得 **29**（多算了 `rig.rs:28` **文档注释里**那句「专用于 main.rs 的
   > `#[tokio::test]` 入口」——而那句注释本身正是在提醒别误判）。真值 **28**，
   > 与 `test result: ok. 28 passed` 对齐。
   > **教训**：①②两条命名纪律依然有效（`--skip` 仍依赖前缀），但**计数不能再交给
   > 正则**——「看起来在现场计算」的计数最容易骗人，因为它形式上是对的。
7. **新建 .rs 必须立刻 `mod` 声明**：没进 mod 的文件一行都不编译、`cargo test`
   统计里也看不见，写多少都是零。每次新建文件跑
   `python3 scripts/check-orphan-rs.py crates/nyanyabot`（已接进 ci-test.sh 第 0 层）。
8. **「存在」用 `eventually`，「不存在」只能给静默窗**：`SETTLE=1.5s` 只允许出现在
   已经等到确定性屏障（该到的都到了）之后的反向断言里。先例：`scenario_edge.rs`
   的 `dedup_body`。别拿它当等待用。
9. **插件子进程泄漏（已闭环）**：`ManagedProc::stop()` 原先只 `child.kill()`，
   不收宿主名下的插件。根因由 pgid 数据钉死：**1801 个孤儿插件只占 30 个 pgid，
   最大一组 105 个** —— 插件继承的是整轮 `cargo test` 的进程组（宿主没有为它们
   新建组），所以只杀宿主就会让插件 reparent 到 launchd 永久驻留；机器实测存量
   **1801 个 / 约 5GB RSS**，而宿主只有 24 个——**只看宿主会以为一切正常**，
   每跑一遍全套再漏约 900MB。
   修法（`main.rs` 的 `ManagedProc`，一处覆盖全部 28 个场景）：`spawn` 加
   `.process_group(0)` 让受管进程自成一组，`stop()` 改成 `kill -9 -<pgid>` 组杀，
   并在杀之前趁宿主还活着用 `child_pids(pid)` 登记直接子进程、组杀后补杀一遍
   （防未来某版宿主自己 setsid 逃出组杀）。`rig.rs` 的 `Guard::teardown()` 复用
   同一套 `kill_group`/`kill_one`/`child_pids`，两处不各自演化。
   实测：全套 28 场景跑完孤儿数 **1825 → 1825，净增 0**；单场景（含会崩溃拉活
   插件的 `plugin_ecosystem`）同样净增 0。
   **判据警告**：查残留必须用
   `ps -Ao pid,ppid,comm | awk '$2==1 && $3 ~ /nyanyabot/' | wc -l`（跑前/跑后对比）。
   **别用 `grep target/debug/nyanyabot`**——插件的 argv[0] 是相对路径
   `plugins/nyanyabot-plugin-*`，那种 grep 结构性地扫不到插件，本仓库就因此
   误报过一次「零残留」。历史积累的 1801 个存量需单独授权批量清理（不在测试内做）。

## 七、运行与 CI 接入（已闭环）

```bash
# 本地全量
zsh -l -c 'cargo test -p nyanyabot --test e2e_full'
# 单场景
zsh -l -c 'cargo test -p nyanyabot --test e2e_full scenario_connect'
# CI 全链门槛（含 e2e_full 3.5 层）
./scripts/ci-test.sh
```

- PG 落库场景读 `NYANYABOT_TEST_DATABASE_URI`（CI workflow 已注入）
- 已接入 `scripts/ci-test.sh` 3.5 层（宿主单测 3 与 Connect 4 之间）：
  预热构建 5 个二进制（宿主+4 插件，场景内冷编译会阻塞 runtime 吃光预算）；
  `--test-threads=1` 串行（并发拉等量于场景数的进程，2 核 runner 资源耗尽）；
  Connect 缺失时 `--skip` 两个依赖 Connect 二进制的场景，其余照常跑
  （计数由脚本现场算，别在文档里补数字）

## 八、相关文档

- CI 四层门槛与三 checkout：`ci-testing.md`
- 全量测试覆盖明细：`doc-test-matrix.md`
- 协议细节：`connect-protocol.md` / `onebot-transport.md`
