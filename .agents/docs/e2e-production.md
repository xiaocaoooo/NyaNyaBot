# 生产环境 E2E 测试体系（tests/e2e_full/）

> 状态：**25 场景全绿**（约 72s，串行；45 功能点 100% 覆盖 + 协议矩阵 + 压力边界 + 去重统计）。本文是完整交接文档：
> 场景矩阵、生产知识、测试体系自身抓出的缺陷全记录。
> 新增场景/排查失败时**必读**。

## 一、定位与形态

**黑盒验收**：不像单组件 e2e 那样在进程内拼装，而是把系统当成生产部署——
真编译的二进制（宿主/Connect/插件）、真配置文件落盘、真 socket、真崩溃语义。
「模拟生产环境，完整统一测试，模拟实际的行为」（用户原话）。

```text
编排器（main.rs）
  ├─ 端口分配 / 工作区沙盒（每场景独立 tempdir）
  ├─ ManagedProc（spawn → stdout/stderr 落盘 → 失败 dump 尾部 → stop）
  ├─ E2E_SERIAL 全局串行锁（每场景拉真实进程，并行必不稳；速度不敏感）
  └─ Fake IM 模拟器（fake_im.rs）
       ├─ 通用人格：递增 message_id / 查询应答 / Bearer 语义
       ├─ 平台人格面具：set_persona_app_name（NapCat/Lagrange/...）
       ├─ 双形态：正向 WS server + 反向 WS client（rev_ws_pump 共用泵）
       └─ 断言面：ImRecord 留档所有 action 调用（文本/群号可过滤）
```

## 二、场景矩阵（25 个，crates/nyanyabot/tests/e2e_full/）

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
stats 递增 | scenario_edge.rs | full_stat 两次 recv_count 严格递增 |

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
  full_cfg（配置回显）/ full_die（崩溃注入）/ full_stat（get_stats）
- **事件面（exact 选择器 × 5）**：`evf.msg.group` / `evf.msg.private` /
  `evf.metalifecycle` / `notice.notify` / `message_sent`——
  每个订阅是 selector 语义的活文档
- **cron**（每分钟）/ **exports**（double 倍乘，供 call_dependency 断言）/
  **configure 热更回发**（fullreconf|… 到探针群 90001）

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
  `--test-threads=1` 串行（并发拉 25 份进程，2 核 runner 资源耗尽）；
  Connect 缺失时 `--skip` 两个依赖 Connect 二进制的场景，其余 23 个照常跑

## 八、相关文档

- CI 四层门槛与三 checkout：`ci-testing.md`
- 全量测试覆盖明细：`doc-test-matrix.md`
- 协议细节：`connect-protocol.md` / `onebot-transport.md`
