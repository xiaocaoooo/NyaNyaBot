# NyaNyaBot

用 Rust 编写的、基于插件的聊天机器人**宿主**：业务逻辑运行在独立的插件进程中，宿主负责
聊天协议连接、配置、调度器与管理控制台。

宿主以 **OneBot 11** 作为枢纽协议，并且可以通过 **Milky**、**Satori**、**NyaNyaBotConnect**
驱动；同一个二进制内嵌 **Next.js** 管理 WebUI；并保持既有的 `data/config.json` 结构与
REST 响应形态。

> 为上一代 Go / HashiCorp go-plugin 宿主构建的插件二进制**不会被加载**。
> 仅支持下文所述的 `nyanyabot.plugin.v1` gRPC 契约。

## 目录

1. [特性概览](#1-特性概览)
2. [架构总览](#2-架构总览)
3. [仓库与 crate 结构](#3-仓库与-crate-结构)
4. [快速开始](#4-快速开始)
5. [配置参考](#5-配置参考)
6. [插件开发](#6-插件开发)
7. [WebUI](#7-webui)
8. [测试](#8-测试)
9. [使用 Docker 部署](#9-使用-docker-部署)
10. [已知限制](#10-已知限制)
11. [相关仓库、许可与贡献](#11-相关仓库许可与贡献)

## 1. 特性概览

运行时与集成（依赖声明见 [`Cargo.toml`](Cargo.toml) 与
[`crates/nyanyabot/Cargo.toml`](crates/nyanyabot/Cargo.toml)）：

- 异步运行时 `tokio`；HTTP/WebSocket 服务 `axum` 0.8（启用 `ws` 特性）；gRPC 使用 `tonic` 0.12。
- OneBot 11 支持四种传输：反向 WebSocket（宿主监听）、正向 WebSocket（宿主外连）、
  HTTP API（宿主主动调用 action）、HTTP Webhook（宿主接收事件）。
- 可选协议适配器，各自独立开关：Milky、Satori、NyaNyaBotConnect。
  任何适配器收到的入站事件在送达插件前都会被归一化为 OneBot 11 形状。
- 插件管理：二进制发现、Descriptor 校验、依赖排序、多实例插件、配置热推送、
  空闲休眠、崩溃监控与自动重启、优雅关闭。
- 全体插件共用一个本机 `HostService`，每条连接使用独立 token。
- 可选 PostgreSQL 持久化：聊天记录（`group_message_logs`）与插件触发记录
  （`plugin_trigger_logs`），使用 `sqlx` 0.8。
- 针对插件 Descriptor 中 `crons` 监听器的 cron 调度器（`cron` 0.15）。
- 基于内存 TTL 缓存的消息去重。
- 命令级消息表情回执（NapCat `set_msg_emoji_like`）。
- 管理 WebUI（Next.js 14，静态导出）通过 `rust-embed` 嵌入二进制。
- 内置示例插件：status、echo、cron/time、configdump，另有两个端到端探针插件。

## 2. 架构总览

```text
                 聊天平台 / 协议端实现
                    ^   （OneBot 11、Milky、Satori、Connect）
                    |
                    v
 +------------------+--------------------------------------------+
 | nyanyabot 宿主（单进程、单二进制）                              |
 |                                                               |
 |  onebot/*    protocol/*      dispatch      cron   reaction    |
 |  四种传输    四种适配器      （前缀 +      （定时）（表情）      |
 |                                开关 +                          |
 |                                扇出）                          |
 |              \                  |                             |
 |               \                 |                             |
 |  config（Store，data/config.json）                             |
 |  stats     dedup     chatlog / triggerlog（PostgreSQL）        |
 |                                                               |
 |  web（axum）  --- 内嵌的 WebUI 静态资源（rust-embed）           |
 |  pluginhost   --- 对插件的 gRPC 客户端 + HostService 服务端     |
 +------------------+--------------------------------------------+
                    |  本机 gRPC，nyanyabot.plugin.v1
        +-----------+-----------+----------------+
        |                       |                |
   插件进程 A               插件进程 B        插件进程 C
   （nyanyabot-plugin-*）   （自有二进制、     （通过 HostService
                            自有 Descriptor）  回调宿主）
```

四个部分协同工作：

1. **宿主**（`crates/nyanyabot`）持有全部入站连接。协议适配器把外部事件转换为 OneBot 11
   形状，随后由唯一的 `Dispatcher` 应用配置（启用开关、访问名单、前缀、override），
   并把消息扇出到匹配的插件监听器。
2. **插件进程**是名为 `nyanyabot-plugin-*` 的普通可执行文件。每个插件在 `127.0.0.1` 的
   随机端口上启动 gRPC 服务端并实现 `PluginService`。宿主负责监督子进程、读取就绪行并
   驱动其生命周期。
3. **协议定义**（`nyanyabot.plugin.v1`，以及宿主对外提供的 `HostService`）**不在本仓库**。
   它们位于 [`nyanyabot-proto`](https://github.com/xiaocaoooo/nyanyabot-proto)，以路径依赖
   方式引入，使宿主与插件编译自同一份契约。
4. **`NyaNyaBotConnect`**（[仓库](https://github.com/xiaocaoooo/NyaNyaBotConnect)）提供
   Connect 协议的消息层与基于 Noise 的加密层，由宿主与 Connect 客户端桥原样共用，同样是
   路径依赖。目录布局要求见 [前置条件](#41-前置条件)。

**WebUI** 是由 `webui/` 构建出的静态站点，在编译期嵌入宿主二进制；同一个 axum 应用既提供
站点也提供 `/api/*` 接口。

## 3. 仓库与 crate 结构

Cargo workspace 成员（取自根 `Cargo.toml`；`default-members` 是宿主，因此裸 `cargo build`
只构建宿主）：

| Crate | 产物 | 职责 |
|-------|------|------|
| `crates/nyanyabot` | `nyanyabot`（lib + bin） | 宿主：配置存储、协议注册表与适配器、OneBot 四种传输、分发器、插件宿主、WebUI 服务、cron、日志、统计 |
| `crates/nyanyabot-plugin-builtin-status` | `nyanyabot-plugin-builtin-status` | 示例插件，id `builtin.status`；上报宿主/插件状态 |
| `crates/nyanyabot-plugin-echo` | `nyanyabot-plugin-echo` | 示例插件，id `external.echo`；`cmd.echo` / `cmd.echo.cfg`；声明对 `external.configdump` 的依赖 |
| `crates/nyanyabot-plugin-cron` | `nyanyabot-plugin-cron` | 示例插件，id `external.cron_time`；演示按调度执行的 `crons` 监听器 |
| `crates/nyanyabot-plugin-configdump` | `nyanyabot-plugin-configdump` | 示例插件，id `external.configdump`；演示 `exports` + `Invoke`（作为 `external.echo` 的依赖目标） |
| `crates/nyanyabot-plugin-e2eprobe` | `nyanyabot-plugin-e2eprobe` | 仅测试用探针，id `external.e2eprobe`；按需回放任意 OneBot action 供黑盒断言 |
| `crates/nyanyabot-plugin-e2efull` | `nyanyabot-plugin-e2efull` | 仅测试用探针，id `external.e2efull`；面向插件生态自身的大面积断言面 |
| `crates/xtask` | `xtask` | `cargo xtask frontend` / `cargo xtask stage` 构建辅助 |

其它目录：

| 路径 | 内容 |
|------|------|
| `webui/` | Next.js 14（App Router）管理控制台，静态导出到 `webui/out` |
| `crates/nyanyabot/tests/` | 集成测试与端到端测试（见[测试](#8-测试)） |
| `scripts/` | `ci-test.sh`（完整测试驱动）与仓库健康检查脚本 |
| `designs/` | 早期设计笔记：`tech_stack.md`、`plugin_interface.md`。其中部分内容已落后于代码，与源码冲突时以源码为准 |
| `.github/workflows/ci.yml` | CI 任务：签出三个仓库、重接线 path 依赖、运行 `scripts/ci-test.sh` |
| `Dockerfile`、`docker-compose.yml`、`DOCKER.md` | 镜像构建，见[部署](#9-使用-docker-部署) |
| `config.example.json` | 最小示例配置；其中**必须修改的两处**见[快速开始](#43-一份能用的配置) |

宿主 crate 内部，`crates/nyanyabot/src/lib.rs` 声明了以下模块：

| 模块 | 职责 |
|------|------|
| `app` | 构造并连线全部组件，决定启动顺序（`App::new`） |
| `config` | `AppConfig` 结构、默认值/规范化、`Store`（`data/config.json` 的原子读写） |
| `configtmpl` | 在插件配置内做 `${global:NAME}` / `${env:NAME}` 替换 |
| `onebot` | OneBot 11 线格式（`ob11`）与四种传输（`reversews`、`forwardws`、`httpapi`、`httpwebhook`、`transport`） |
| `protocol` | 协议注册表、`EventSink`，以及 `milky`、`satori`、`connect` 适配器（Connect 含 frame/link/server 层） |
| `dispatch` | 命令/事件扇出：去重、前缀剥离、override、访问校验、监听器调用、追踪 |
| `plugin` | 插件管理器：已加载插件及其 Descriptor 的注册表 |
| `pluginhost` | 进程监督（`process`）、`HostService` 实现（`host_service`）、空闲休眠包装（`lazy`） |
| `web` | axum 路由、会话鉴权、静态资源服务、`/api/plugins/*` 处理 |
| `cron` | 调度 Descriptor 中声明的 `crons` |
| `chatlog` / `triggerlog` | 可选的 PostgreSQL 持久化 |
| `dedup` | 内存消息去重缓存 |
| `reaction` | 命令级消息表情回执 |
| `stats` | 运行期计数器与快照结构 |
| `util` | 文件系统辅助、`OverrideRule` |

## 4. 快速开始

### 4.1 前置条件

- **Rust 工具链**，需支持 **edition 2024**。workspace 未声明 `rust-version`；
  `Dockerfile` 固定使用 `rust:1.97-bookworm`，CI 安装当前 `stable`。
- **两个同级仓库。** workspace 使用了会跳出本仓库的 path 依赖，因此三份签出必须并列放置：

  ```text
  <父目录>/
    NyaNyaBot/            # 本仓库
    nyanyabot-proto/      # ../nyanyabot-proto            （根 Cargo.toml）
    NyaNyaBotConnect/     # ../../../NyaNyaBotConnect     （crates/nyanyabot/Cargo.toml）
  ```

  `crates/nyanyabot/Cargo.toml` 中的相对路径是相对 `crates/nyanyabot/` 解析的，所以
  `../../../NyaNyaBotConnect` 指的是**本仓库的同级目录**，而不是它的子目录。任一同级签出
  缺失，构建都会在依赖解析阶段失败。

  这也解释了 CI 为什么要改写路径：workflow 把三个仓库都签出到 CI workspace **内部**，
  然后把两个 path 依赖改写成更短的相对路径（`.github/workflows/ci.yml` 的「重接线 path
  依赖」步骤），因为 CI 的目录深度与本地布局不同。

- **Node.js 22 与 pnpm** 仅在需要重建 WebUI 时必备（lockfile、`Dockerfile` 与
  `cargo xtask frontend` 使用的都是 pnpm）。没有它们依然可以编译出二进制，但嵌入的是占位
  前端，见 [WebUI](#7-webui)。
- **PostgreSQL** 仅在启用 `chat_log` 或 `trigger_log` 时需要。
- 插件是本机子进程，因此宿主只能运行在可以 spawn 子进程的平台：Linux、Windows、macOS。

### 4.2 构建与 stage

```bash
# 在 NyaNyaBot 仓库根目录执行
cargo xtask stage
```

`cargo xtask` 是 `.cargo/config.toml` 中定义的别名（`xtask = "run -p xtask --"`）。
`stage` 的行为如下（见 `crates/xtask/src/main.rs`）：

1. 对宿主与四个插件包执行 `cargo build --release`（`nyanyabot`、
   `nyanyabot-plugin-builtin-status`、`-echo`、`-cron`、`-configdump`）。
   两个 `e2e*` 探针插件**不会**被 stage，它们只为测试套件存在。
2. 把宿主二进制复制到仓库根目录，名为 `nyanyabot`（Windows 为 `nyanyabot.exe`）。
3. 把插件二进制复制到 `./plugins/`，并在 Unix 上置为 `0755`。

`cargo xtask frontend`（别名 `prepare-frontend`）在 `webui/` 中执行 `pnpm build` 并校验
`webui/out/index.html`。若希望嵌入真实 WebUI，请在 `stage` **之前**执行它；否则会打印警告
并嵌入占位前端。

### 4.3 一份能用的配置

宿主读取 `./data/config.json`，并从 `./plugins/` 加载插件，两者都是相对**当前工作目录**
解析的 —— 请在仓库根目录启动。

若 `data/config.json` 不存在，宿主会以内置默认值创建它。如果你希望从
`config.example.json` 起步：

```bash
mkdir -p data plugins
cp config.example.json data/config.json
```

首次运行前，这个示例文件里有**两处必须修改**，它们的后果不是宿主起不来，而是命令根本不
响应：

1. **所有插件默认都是关闭的。** 只有当 `plugin_controls.<plugin_id>.enabled` 显式为
   `true` 时插件才会运行；条目缺失或 `enabled` 缺失都意味着**关闭**
   （`is_plugin_enabled`，`crates/nyanyabot/src/config/mod.rs`）。而 `config.example.json`
   里完全没有 `plugin_controls` 段，所以开箱状态下不会有任何回复。请启用你 stage 出来的
   插件：

   ```json
   {
     "plugin_controls": {
       "builtin.status":  { "enabled": true },
       "external.echo":   { "enabled": true },
       "external.cron_time":    { "enabled": true },
       "external.configdump":   { "enabled": true }
     }
   }
   ```

   WebUI 的插件页提供的是同一批开关。

2. **`config.example.json` 把 `message_prefix` 设为 `"^>(?P<content>.+)$"`，即命令以 `>`
   触发。** 而内置默认值是 `"^/(?P<content>.+)$"`（以 `/` 触发），示例插件也是按后一种
   约定写的 —— echo 插件的正则是 `^/?echo\s+(.+)$`。请选定一种约定，并保持
   `message_prefix` 与插件 pattern 一致。

### 4.4 运行

```bash
./nyanyabot
```

默认端口（均可在 `data/config.json` 覆盖）：

| 端口 | 服务 | 默认值来源 |
|------|------|-----------|
| `3000` | WebUI 与 REST API 共用同一个 axum 监听 | `webui.listen_addr` |
| `3001` | OneBot 11 反向 WebSocket | `onebot.reverse_ws.listen_addr` |
| `9443` | Connect 协议监听，**仅当存在 `protocols.connect` 段时** | `ConnectSettings::default()` |

日志使用 `tracing`；支持 `RUST_LOG` 过滤，默认 `info`（`crates/nyanyabot/src/main.rs`）。

**WebUI 密码从哪里来。** 当 `webui.password` 为空时，`ensure_defaults` 会生成一个随机的
24 位密码并回写 `data/config.json`。启动时宿主会同时打印普通 URL 和一个**已带上密码的
自动登录 URL**（`main.rs` 中的 `webui listening` 日志行），因此无需翻文件就能进入控制台。
若希望密码固定，请自行设置 `webui.password`。

### 4.5 日常开发循环

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
./scripts/ci-test.sh          # 完整门禁，见「测试」
```

## 5. 配置参考

配置文件是 `./data/config.json`，反序列化为 `AppConfig`
（`crates/nyanyabot/src/config/mod.rs`）。所有段都是 `#[serde(default)]`，因此极简文件也
合法，且未知字段会被忽略 —— 已删除插件的残留键不会破坏启动。

`Store::ensure_defaults` 在每次加载后、以及每次通过 WebUI/API 写入后都会执行。它会补齐
缺失值，**并且在有任何改动时回写文件**，所以手写成空值的配置再读回来时已经是规范化后的
值。其规范化规则：

| 字段 | 规范化 |
|------|--------|
| `onebot.reverse_ws.listen_addr` | 空 -> `0.0.0.0:3001` |
| `webui.listen_addr` | 空 -> `0.0.0.0:3000` |
| `webui.password` | 空 -> 从 `[A-Za-z0-9]` 生成的随机 24 位 |
| `webui.refresh_interval` | `<= 0` -> `1` |
| `webui.auto_refresh` | 缺失 -> `true` |
| `message_prefix` | 空 -> `^/(?P<content>.+)$` |
| `dedup.ttl_seconds` | `0` -> `3600` |
| `dedup.backend` | 空 -> `memory`；trim 并小写后必须是 `memory` 或 `redis`，否则加载**失败** |
| `global_sleep_timeout` | `<= 0` -> `60` |
| `bot_access.default_policy` | 非 `allow`/`deny` -> `allow` |
| `bot_access.reject_behavior` | 非 `disconnect`/`ignore` -> `disconnect` |
| `trigger_log.queue_size` / `batch_size` | `<= 0` -> `1000` / `100` |
| `trigger_log.batch_interval` | 空 -> `5s` |
| `message_dedup` | 缺失 -> `true` |

### 5.1 顶层字段

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `onebot` | 对象 | 见 5.2 | OneBot 11 的四种传输 |
| `webui` | 对象 | 见 5.3 | 管理控制台监听与鉴权 |
| `message_prefix` | 字符串 | `^/(?P<content>.+)$` | 判定一条消息是否为命令的正则，见 5.7 |
| `globals` | string->string 映射 | `{}` | 供插件配置替换（`${global:NAME}`）并合并进插件环境 |
| `plugins` | plugin_id->任意 JSON | `{}` | 各插件配置，经替换后原样通过 `Configure` 下发 |
| `plugin_controls` | plugin_id->对象 | `{}` | 各插件开关，见 5.8 |
| `global_access` | 对象 | 空 | 实际生效的访问名单，见 5.9 |
| `chat_log` | 对象 | 见 5.4 | 可选的聊天持久化 |
| `trigger_log` | 对象 | 见 5.4 | 可选的触发记录 |
| `message_dedup` | bool | `true` | 是否执行去重检查 |
| `dedup` | 对象 | 见 5.5 | 去重缓存设置 |
| `global_sleep_timeout` | int（秒） | `60` | 插件进程空闲多久后被停止，见 5.10 |
| `bot_access` | 对象 | 见 5.6 | 允许哪些 bot 账号接入 |
| `plugin_env` | string->string 映射 | `{}` | 注入到所有插件进程的环境变量 |
| `protocols` | 对象 | `{}` | 非 OneBot 协议适配器，见 5.11 |

### 5.2 `onebot`

OneBot 11 是枢纽协议，始终注册。`OneBotConfig::validate` 要求至少有一个活跃传输；由于
`reverse_ws.listen_addr` 有默认值，空配置段仍算「启用了反向 WebSocket」。这条校验真正
拦截的是相反情形：显式清空了 `listen_addr` 又没有其它传输。

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `reverse_ws.listen_addr` | 字符串 | `0.0.0.0:3001` | 宿主监听，协议端连入 |
| `reverse_ws.access_token` | 字符串 | `""`（不校验） | 接受 `Authorization: Bearer <t>` 或 `?access_token=<t>` |
| `forward_ws` | 对象或不填 | 不填 | 宿主外连协议端 |
| `forward_ws.url` | 字符串 | - | 例如 `ws://127.0.0.1:6700` |
| `forward_ws.access_token` | 字符串 | `""` | 以 `Authorization: Bearer` 发送 |
| `forward_ws.reconnect_backoff_start_secs` | int | `1` | 首次重连间隔 |
| `forward_ws.reconnect_backoff_max_secs` | int | `60` | 退避上限 |
| `http_api` | 对象或不填 | 不填 | 宿主主动向协议端提交 action |
| `http_api.base_url` | 字符串 | - | 例如 `http://127.0.0.1:5700` |
| `http_api.access_token` | 字符串 | `""` | 为空则不带头 |
| `http_api.timeout_secs` | int | `30` | 单次请求超时 |
| `http_webhook` | 对象或不填 | 不填 | 协议端把事件 POST 给宿主，**仅入站**，不能主动调用 |
| `http_webhook.listen_addr` | 字符串 | - | 例如 `0.0.0.0:5701` |
| `http_webhook.secret` | 字符串 | `""`（不校验） | 校验 token |
| `http_webhook.path` | 字符串 | `/` | 事件接收路径 |

### 5.3 `webui`

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `listen_addr` | 字符串 | `0.0.0.0:3000` | 同一端口同时提供静态站点与 `/api/*` |
| `password` | 字符串 | 为空则自动生成 | 单一管理密码 |
| `auto_refresh` | bool 或 null | `true` | 面板自动刷新偏好，由前端消费 |
| `refresh_interval` | int（秒） | `1` | 刷新间隔，强制不小于 `1` |

会话使用 `nyanyabot_session` Cookie，max-age 为 30 天
（`crates/nyanyabot/src/web/mod.rs`）。

### 5.4 `chat_log` 与 `trigger_log`

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `chat_log.database_uri` | 字符串 | `""`（关闭） | PostgreSQL DSN；设置后消息写入 `group_message_logs` |
| `chat_log.queue.size` | int | `1000` | 内存写队列长度 |
| `trigger_log.enabled` | bool | `false` | 触发记录总开关 |
| `trigger_log.database_uri` | 字符串 | `""` | PostgreSQL DSN；写入 `plugin_trigger_logs` |
| `trigger_log.queue_size` | int | `1000` | 队列长度 |
| `trigger_log.batch_size` | int | `100` | 每批插入行数 |
| `trigger_log.batch_interval` | 字符串 | `5s` | 刷新间隔 |

两张表都在启动时以 `CREATE TABLE IF NOT EXISTS` 创建。

### 5.5 `dedup` 与 `message_dedup`

两个开关联动，与历史行为保持一致：

- `message_dedup`（默认 `true`）在分发器中门控去重检查。
- `dedup.enabled`（默认 `true`）决定是否构造去重器。

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `dedup.enabled` | bool | `true` | 是否构造去重器 |
| `dedup.backend` | 字符串 | `memory` | `memory` 或 `redis`（会校验；`redis` 由配置层接受） |
| `dedup.ttl_seconds` | int | `3600` | 已见消息的遗忘时间 |

运行期检查只作用于群消息，键为 `(group_id, real_seq)`。

### 5.6 `bot_access`

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `whitelist_bots` | int 数组 | `[]` | 始终放行的 bot id |
| `blacklist_bots` | int 数组 | `[]` | 始终拒绝的 bot id |
| `default_policy` | 字符串 | `allow` | 其余账号的策略：`allow` 或 `deny` |
| `reject_behavior` | 字符串 | `disconnect` | `disconnect` 或 `ignore` |

### 5.7 `message_prefix`

前缀决定一条消息是否为命令，以及插件命令正则在什么文本上匹配。
`strip_message_prefix`（`crates/nyanyabot/src/dispatch/mod.rs`）的规则：

- 空模式直接透传全文。
- 正则必须**从下标 0 开始**匹配；匹配出现在字符串中间会被视为「不是命令」并跳过该消息。
- 若模式定义了命名捕获组 `content` 且非空，则以该组作为命令输入；否则取整体匹配之后的
  剩余部分。
- `plugin_controls.<id>.command_prefix` 可按插件覆盖此值。

因此 `"^/(?P<content>.+)$"` 会把 `/echo hi` 变成 `echo hi`。

### 5.8 `plugin_controls.<plugin_id>`

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `enabled` | bool 或 null | null = **关闭** | 整个插件的总开关 |
| `disabled_commands` | 监听器 id 数组 | `[]` | 屏蔽单个命令监听器 |
| `disabled_events` | 监听器 id 数组 | `[]` | 屏蔽单个事件监听器 |
| `disabled_crons` | 监听器 id 数组 | `[]` | 屏蔽单个定时监听器 |
| `access` | 对象 | 空 | 存储并在 WebUI 展示，运行期不生效（见 5.9） |
| `command_access` | 监听器 id->对象 | `{}` | 同上：存储但不生效 |
| `event_access` | 监听器 id->对象 | `{}` | 同上：存储但不生效 |
| `command_overrides` | 监听器 id 或 `"global"` -> 数组 | `{}` | 在命令正则之前应用的输入改写；`"global"` 规则对所有监听器生效且先执行 |
| `command_prefix` | 字符串 | `""` | 非空时按插件替换 `message_prefix` |
| `enable_sleep` | bool 或 null | null = `true` | 该插件是否允许空闲休眠 |
| `sleep_timeout` | int 或 null | null | 该插件的空闲阈值（秒）；`null` 或 `0` 回落到 `global_sleep_timeout` |
| `env` | string->string 映射 | `{}` | 该插件进程的额外环境变量 |
| `command_reactions` | 监听器 id->对象 | `{}` | 命令级表情回执 |

`command_reactions.<listener_id>`：

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `enabled` | bool | `false` | 该命令回执的总开关 |
| `start_enabled` / `end_enabled` | bool | `true` | 子开关，在 `enabled` 为真时生效 |
| `start_emoji_id` / `end_emoji_id` | 字符串 | `""` | 传给协议端的表情 id |

### 5.9 访问控制

`global_access` 含 `whitelist_users`、`blacklist_users`、`whitelist_groups`、
`blacklist_groups`（均为 id 数组，默认全空）。`AccessControl::allowed` 的判定顺序：命中
用户白名单放行，命中用户黑名单拒绝，命中群白名单放行（仅当 `group_id > 0`），命中群黑
名单拒绝；若任一白名单非空而前面都没命中，则拒绝；否则放行。

分发时**只有 `global_access` 生效**。按插件、按监听器的访问映射会被持久化并由 API 返回
给 WebUI 使用，但 `AppConfig::is_allowed` 只查询全局名单。

### 5.10 插件环境变量与空闲休眠

`globals`、`plugin_env`、`plugin_controls.<id>.env` 以两条不同路径到达插件：

- **配置模板替换。** 在 `Configure` 发出前，`plugins.<id>` 的 JSON 中的
  `${global:NAME}` 与 `${env:NAME}` 占位符会被替换
  （`crates/nyanyabot/src/configtmpl/mod.rs`）；反斜杠转义的 `\${...}` 保持字面量。
- **进程环境。** 子进程以清空的环境启动（`env_clear`），随后依次注入宿主自身环境、
  `plugin_env`、`plugin_controls.<id>.env`，后者覆盖前者。

空闲休眠由 `sleep_timeout_for` 决定：`enable_sleep: false` 时该插件不休眠；否则正的
`sleep_timeout` 优先，其次 `global_sleep_timeout`，最后 `60`。只有当插件没有进行中的调用
时才会被休眠；下一次有匹配的命令或事件时，宿主会先把它拉起来再调用。

### 5.11 `protocols`

各子段（`milky`、`satori`、`connect`）默认关闭，**段存在**即视为启用，也可以写
`"enabled": false` 而不删除该段。某一段类型写错只会禁用该协议，其余照常启动。

`protocols.milky` —— 所有字段可省略：

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `enabled` | bool | `false` | 显式开关 |
| `endpoint` | 字符串 | `""` | 例如 `http://127.0.0.1:8080`；不支持 `https://` |
| `access_token` | 字符串 | `""` | 协议端未开鉴权时留空 |
| `self_id` | int | `0` | 机器人账号，`0` 表示未知 |

`protocols.satori` —— 所有字段可省略：

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `enabled` | bool | `false` | 显式开关 |
| `endpoint` | 字符串 | `http://127.0.0.1:5140` | `http://` 或 `ws://`，可带 `/v1` 后缀 |
| `access_token` | 字符串 | `""` | Bearer token |
| `platform` | 字符串 | `qq` | 作为 `X-Platform` 头发送 |
| `self_id` | 字符串 | `""` | Satori 的 id 是字符串；非数字值会被哈希成内部数值 id |

`protocols.connect` —— 所有字段可省略：

| 字段 | 类型 | 默认值 | 含义 |
|------|------|--------|------|
| `enabled` | bool | `false` | 显式开关 |
| `listen_addr` | 字符串 | `0.0.0.0:9443` | WebSocket 监听 |
| `path` | 字符串 | `/connect` | 端点路径 |
| `tls_cert` / `tls_key` | 字符串 | `""` | PEM 文件路径；为空表示**不启用 TLS**（仅限可信内网或测试） |
| `identity_key_file` | 字符串 | `""` | 己方静态私钥文件路径（base64，权限 `0600`）。刻意不放进配置文件 |
| `peers` | 数组 | `[]` | 已配对端点；未知 `key_id` 一律拒绝 |
| `peers[].key_id` | 字符串 | - | 8 字节的 hex 表示（16 字符） |
| `peers[].public_key` | 字符串 | - | 对端静态公钥，base64 |
| `peers[].psk` | 字符串 | - | 该连接专属预共享密钥，base64，须解码为 32 字节 |
| `heartbeat_interval_secs` | int | `30` | 心跳间隔 |
| `heartbeat_timeout_secs` | int | `90` | 超过即判定断链 |
| `call_timeout_secs` | int | `30` | 单次调用超时 |

## 6. 插件开发

插件是独立可执行文件。线协议、插件侧运行时与宿主客户端全部来自
[`nyanyabot-proto`](https://github.com/xiaocaoooo/nyanyabot-proto) —— 写插件前请先读它的
README 与 `proto/nyanyabot/plugin/v1/plugin.proto`；本节只总结宿主实际做了什么。

### 6.1 两个服务

`PluginService`，由每个插件进程实现：
`Describe`、`Configure`、`Invoke`、`Handle`、`Status`、`AttachHost`、`Shutdown`。

`HostService`，由宿主实现一次、全体插件共用：
`CallOneBot`、`CallDependency`、`GetStats`、`ReportCommandProgress`。

多数消息负载使用 `bytes` 字段承载 UTF-8 JSON，插件无需为结构体变化重新生成类型。

### 6.2 插件需要实现什么

proto crate 提供 `Plugin` trait，含 `descriptor`、`configure`、`invoke`、`handle`、
`status`、`shutdown`，以及入口 `run_plugin(Arc<dyn Plugin>)`，它会替你完成整套握手。
最短的完整示例是 `crates/nyanyabot-plugin-echo/src/main.rs`。

`descriptor()` 返回插件自述（JSON，字段名取自 proto crate 的 `Descriptor`）：

| 字段 | 说明 |
|------|------|
| `name`、`plugin_id`、`version`、`author`、`description` | 标识信息；`plugin_id` 是配置中使用的键 |
| `dependencies` | 该插件通过 `CallDependency` 调用的插件 id；排序与多实例规则依赖它 |
| `exports` | 允许其他插件调用的方法：`name`、`description`、`params_schema`、`result_schema` |
| `config` | `version`、`description`、`schema`（JSON Schema）、`default`；驱动 WebUI 的配置表单 |
| `commands` | 命令监听器：`name`、`id`、`description`、`pattern`（正则）、`match_raw`、`handler` |
| `events` | 事件监听器：`name`、`id`、`description`、`event`、`handler` |
| `crons` | 定时监听器：`name`、`id`、`description`、`schedule`、`handler` |

命令、事件与定时触发都通过 `handle(listener_id, event_json, match, trace_id)` 调用；事件
负载是 OneBot 形状的 JSON，宿主会额外注入一个 `content` 字段承载消息正文。命令监听器的
`match` 携带 `full` 与各捕获组 `groups`。

### 6.3 启动握手

1. 宿主 spawn 二进制：关闭 stdin、管道接走 stdout 与 stderr、设置 `kill_on_drop`，并注入
   [5.10](#510-插件环境变量与空闲休眠) 所述合并后的环境。
2. 插件绑定 `127.0.0.1:0`，生成随机 token，并在 **stdout** 上打印**恰好一行**就绪 JSON；
   所有日志必须走 **stderr**（宿主会加上 `[plugin] ` 前缀转发到自己的输出）。
3. 就绪行会被严格校验：

   ```json
   {"protocol_version":"nyanyabot.plugin.v1","addr":"127.0.0.1:41234","token":"<64 位 hex>"}
   ```

   `protocol_version` 必须等于 `nyanyabot.plugin.v1`，`addr` 必须非空，`token` 必须是 64
   位 hex。整个握手必须在 `START_TIMEOUT` 即 10 秒内完成。
4. 宿主连接 `addr` 并调用 `Describe`。
5. 宿主调用 `AttachHost`，带上自己的监听地址、自己新生成的 token 以及插件 id。
6. 宿主调用 `Configure`，下发 `plugins.<plugin_id>` 的 JSON（已完成占位符替换）。
7. 插件完成注册，开始接收 `Handle` 调用。

### 6.4 鉴权

两个互相独立的 token，都是 32 随机字节的 hex 编码：

- **插件 token**：由插件生成，并在就绪行中上报。宿主调用 `PluginService` 时出示它。
- **宿主 token**：由宿主生成，通过 `AttachHost` 下发。插件每次调用 `HostService` 时通过
  gRPC metadata 头 `x-nyanyabot-token` 出示它。缺失或不匹配返回 `UNAUTHENTICATED`。

### 6.5 发现、排序与监控

- 发现扫描 `plugins` 目录，该目录相对**当前工作目录**解析；候选文件必须以
  `nyanyabot-plugin-` 开头且具备可执行位（Windows 为 `.exe`）。
- 宿主先探测各插件 Descriptor，再用 `resolve_dependency_order` 排序，使依赖先于依赖者
  加载。若某插件的依赖加载失败或未被加载，该插件会被**跳过**并给出明确错误
  （`dependency not ready`、`dependency failed during registration`）。
- 作为依赖的插件永不多实例；功能性插件可以运行多个实例（`base@name`），这也是
  `plugin_id` 与实例 id 存在区别的原因。
- 若被监控的进程在插件未被标记为休眠的情况下退出，宿主会将其标记为崩溃，并把重启任务
  投递给单一后台重启 worker；成功与失败分别记录为 `plugin auto-restarted` /
  `plugin auto-restart failed`。
- 关闭时宿主依次停止 cron、web 与 OneBot 监听、日志写入器，最后停止插件宿主。

### 6.6 本仓库的示例插件

| 插件 id | 二进制 | 演示内容 |
|---------|--------|----------|
| `builtin.status` | `nyanyabot-plugin-builtin-status` | 最小状态命令 |
| `external.echo` | `nyanyabot-plugin-echo` | 命令正则、配置 schema、对 `external.configdump` 的 `dependencies` |
| `external.cron_time` | `nyanyabot-plugin-cron` | 按调度执行的 `crons` 监听器 |
| `external.configdump` | `nyanyabot-plugin-configdump` | `exports` + `Invoke`，即作为依赖目标 |
| `external.e2eprobe` | `nyanyabot-plugin-e2eprobe` | 仅测试：回放任意 OneBot action |
| `external.e2efull` | `nyanyabot-plugin-e2efull` | 仅测试：插件生态的大面积断言面 |

`cargo xtask stage` 只 stage 前四个；Docker 镜像只打包 `builtin.status` 与
`external.echo`。

### 6.7 外部插件集

来自其它仓库的插件同理：构建之后，把它们的 `nyanyabot-plugin-*` 二进制放到宿主查找的位置
（当前工作目录下的 `plugins` 目录）即可。宿主不关心二进制来自哪个仓库，只要求满足上述
契约。

## 7. WebUI

`webui/` 是一个 Next.js 14 App Router 应用（TypeScript、Tailwind CSS、HeroUI），以完全
静态站点方式导出：`output: "export"`、`trailingSlash: true`、关闭图片优化。页面包括面板
首页、`/plugins`、`/config`、`/trigger-logs`、`/login`。

用 pnpm 构建（仓库内是 `pnpm-lock.yaml`，`Dockerfile` 与 `cargo xtask frontend` 也都使用
pnpm）：

```bash
cd webui
pnpm install
pnpm build          # 生成 webui/out
pnpm dev            # 开发服务器，端口 3100
```

开发模式下 Next 配置会把 `/api/*` 与 `/assets/*` 代理到 `NEXT_PUBLIC_BACKEND_ORIGIN`
（默认 `http://127.0.0.1:3000`），使控制台可以连到运行中的宿主。

**嵌入机制。** `crates/nyanyabot/build.rs` 把 `webui/out` 拷贝进被 gitignore 的
`crates/nyanyabot/generated/frontend`，`web/mod.rs` 再用 `rust-embed` 嵌入该目录。若
`webui/out/index.html` 不存在，构建脚本改为嵌入 `crates/nyanyabot/frontend-placeholder`
并发出 cargo warning —— 这足够支撑测试与 API，但不是真正的控制台。无论嵌入哪一份，构建
脚本都会保证 `index.html`、`login/index.html`、`plugins/index.html`、`404.html` 存在，
因此路由不会落到空白。改动前端后需要重新编译 Rust 二进制；生产构建请先执行
`cargo xtask frontend`。

同一个 axum 应用在一个端口上同时提供内嵌资源与 API，并由一个中间件保护：未认证的
`/api/*` 请求返回 `401` JSON，未认证的页面请求带返回路径重定向到 `/login`。

HTTP 接口（取自 `crates/nyanyabot/src/web/mod.rs` 与 `web/plugins_api.rs`）：

| 路径 | 方法 | 用途 |
|------|------|------|
| `/api/auth/login`、`/api/auth/logout`、`/api/auth/status` | POST/POST/GET | 密码会话 |
| `/api/config` | GET、PUT | 完整配置 |
| `/api/globals` | GET、PUT | `globals` 映射 |
| `/api/plugin-env` | GET、PUT | `plugin_env` 映射 |
| `/api/stats` | GET | 运行期计数 |
| `/api/bots` | GET | 已连接的 bot 账号 |
| `/api/plugins` | GET | 已加载插件 |
| `/api/plugins/<id>` | GET | Descriptor |
| `/api/plugins/<id>/config` | GET、PUT | `plugins.<id>` |
| `/api/plugins/<id>/control` | GET、PUT | `plugin_controls.<id>` |
| `/api/plugins/<id>/switches` | PUT | 仅改启用开关 |
| `/api/plugins/<id>/test-override` | POST | 命令 override 匹配试算 |
| `/api/trigger-logs`、`/api/trigger-logs/stats` | GET | 触发记录查询 |
| `/api/info` | GET | 构建与运行信息 |

## 8. 测试

### 8.1 驱动脚本

`scripts/ci-test.sh` 是本地与 CI 共用的唯一入口。脚本为 `set -euo pipefail`：**任一层失败
即终止**。它打印六个顶层标签，从 `[0/4]` 到 `[4/4]`，其中在 3 与 4 之间插入了 `[3.5/4]`
（脚本头注释自称「五个层级」，而标签实际编号为六步，且第 4 层内部还有 `[4a] [4b] [4c]`
子步骤）：

| 标签 | 执行内容 | 说明 |
|------|----------|------|
| `[0/4]` | 对宿主与探针插件 crate 执行 `scripts/check-orphan-rs.py` | 找出没有被任何 `mod` 声明引用的 `.rs` 文件：它们根本不参与编译，其中的 `#[test]` 会静默不执行 |
| `[0/4]`（续） | `scripts/check-bash-multibyte.py scripts/*.sh`、`scripts/check-fmt-only-churn.sh <base-ref>` | shell 多字节安全；「仅格式化改动」检测（无基线引用时跳过） |
| `[1/4]` | `cargo fmt --check` | |
| `[2/4]` | `cargo clippy --workspace --all-targets -- -D warnings` | 零告警门禁 |
| `[3/4]` | `cargo test --workspace -- --skip scenario_` | 单元测试 + 集成测试二进制；此处刻意排除 `e2e_full` 场景 |
| `[3.5/4]` | `cargo test -p nyanyabot --test e2e_full -- --test-threads=1` | 独立进程的黑盒场景，随后比对残留进程差值 |
| `[4/4]` | 在 `$CONNECT_DIR` 内执行 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test` | 单独一层是因为 `NyaNyaBotConnect` 不是本 workspace 成员，`[1/4]`、`[2/4]` 覆盖不到它 |

当找不到 `NyaNyaBotConnect` 签出时，脚本打印警告、清空内部的 `CONNECT_DIR`、
**整层跳过 `[4/4]`**，并在 `[3.5/4]` 追加
`--skip scenario_connect_noise_full_chain --skip scenario_lifecycle_heartbeat_timeout`。
其余部分照常执行。

```bash
./scripts/ci-test.sh                                     # 全部
CONNECT_DIR=/path/to/NyaNyaBotConnect ./scripts/ci-test.sh
```

脚本**不接受任何命令行参数**，可调项只有环境变量：

| 变量 | 默认值 | 作用 |
|------|--------|------|
| `CONNECT_DIR` | 同级的 `../NyaNyaBotConnect` | Connect 仓库位置；不存在则跳过 `[4/4]` |
| `CARGO_BIN` | 自动探测（`PATH`、`/opt/homebrew/bin/cargo`、登录 shell） | 指定 cargo 可执行文件 |
| `PYTHON_BIN` | `python3` | `[0/4]` 各校验器的解释器 |
| `CI_BASE_REF`、`GITHUB_BASE_REF` | 空 | 格式化改动检测的基线引用 |
| `E2E_LEAK_GATE` | `1` | 设为 `0` 可关闭 `[3.5/4]` 的残留进程门禁 |

`NYANYABOT_TEST_DATABASE_URI` **不是脚本读取的**，它由测试自身读取
（`crates/nyanyabot/tests/postgres_logs.rs`、`tests/e2e_full/scenario_persist.rs`），缺省
回落到 `postgres://amiabot:amiabot_password@127.0.0.1:5432/amiabot`。

脚本没有内建「只跑某一层」的开关，因此直接执行各层门禁（下列每条都对应脚本自身执行的命令；
孤儿检查还可再接收一个可选的 Connect 目录作为第三个参数）：

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --skip scenario_                   # [3/4]
cargo test -p nyanyabot --test e2e_full -- --test-threads=1  # [3.5/4]
cargo test -p nyanyabot --test reverse_ws_e2e                # 单个集成测试二进制
python3 scripts/check-orphan-rs.py crates/nyanyabot crates/nyanyabot-plugin-e2efull \
  --allow "src/downstream/satori_translate.rs"
```

集成测试二进制会自行构建所需产物：`ensure_plugin_bin` 之类的辅助函数在 `target/debug`
中缺少二进制时执行 `cargo build -p <name>`，因此全新签出无需先跑 `cargo xtask stage`。
`crates/nyanyabot` 中没有任何测试被标记为 `#[ignore]`。

### 8.2 集成测试

`crates/nyanyabot/tests/` 下有 18 个顶层测试文件加上 `e2e_full/` 目录，共 19 个测试目标。
各文件的自述注释描述了它们的范围，简列如下：

| 文件 | 覆盖范围 |
|------|----------|
| `plugin_grpc_subprocess.rs` | 真实子进程握手、`Describe`/`Configure`/`Handle`、错误 token 拒绝、优雅关闭 |
| `host_service_auth.rs` | `HostService` 的 token 鉴权与调用转发 |
| `reverse_ws_e2e.rs` | 反向 WS 登录、事件分发、热更新、注册后的 `CallOneBot` |
| `fake_onebot_e2e.rs` | 假 OneBot 端驱动插件事件路径 |
| `onebot_transports_e2e.rs` | `forward_ws`、`http_api`、`http_webhook` 对真实 mock 协议端 |
| `onebot_wire_shape.rs` | OneBot v11 线格式/响应形态与 `util::fs` 基础件 |
| `connect_realnet_e2e.rs`、`connect_ws_e2e.rs` | Connect 走真实 TCP 与真实 axum WebSocket，在进程内针对已链接的 crate 运行（无需外部仓库签出） |
| `protocol_semantics.rs` | 协议层公开 API 语义 |
| `web_rest_api.rs`、`web_plugins_api.rs`、`web_auth_redirect.rs` | REST 形态、插件端点、鉴权重定向/401 行为（对活服务发裸 HTTP） |
| `config_semantics.rs`、`config_access.rs` | 访问控制与开关语义、`Store` |
| `command_reaction_and_template.rs` | 表情回执与配置模板替换契约 |
| `json_float_gotcha.rs` | 非有限浮点在 `serde_json` 下的实测行为 |
| `host_smoke.rs` | 真实宿主进程 + `configdump`/`echo`/`builtin-status` + Web 服务 |
| `postgres_logs.rs` | 聊天与触发记录落 PostgreSQL；**连不上数据库时按通过上报** |
| `e2e_full/` | 启动真实宿主与插件进程的多文件黑盒套件 |

### 8.3 如何统计端到端场景数

黑盒套件把每个场景写成一个 `#[tokio::test]`，**全部声明在
`crates/nyanyabot/tests/e2e_full/main.rs`**，实现体分布在 19 个 `scenario_*.rs` 模块中
（`fake_im.rs`、`host.rs`、`rig.rs` 是夹具）。场景数量会持续增长，仓库刻意不在任何文档
里写死它 —— `ci-test.sh` 每次运行都重新统计。请用同样的方式统计：

```bash
cargo test -p nyanyabot --test e2e_full -- --list | grep -c ': test$'
```

本文档撰写时该计数为 `34`（`ci-test.sh` 中的注释仍写着 `28`，这恰好说明为什么不能写死
数字）。场景模块：`concurrent_fanout`、`connect`、`edge`、`event_routing`、`events`、
`fault_isolation`、`host_api`、`host_call_surface`、`lifecycle`、`messages`、`persist`、
`personas`、`platform_ops`、`plugin_ecosystem`、`protocols`、`reactions`、`reversews`、
`transports`、`webui_api`。

`[3.5/4]` 用 `--test-threads=1` 运行场景，因为每个场景都会拉起自己的宿主与插件进程；
若本次运行新增了残留的 `nyanyabot*` 进程，该层会失败（可用 `E2E_LEAK_GATE=0` 关闭）。

### 8.4 规模：用可复现的统计代替引用数字

测试规模较大，请自行测量而不是相信引用值：

```bash
grep -rn '^[[:space:]]*#\[test\]'     crates/nyanyabot/src --include='*.rs' | wc -l   # 557
grep -rn '#\[tokio::test'             crates/nyanyabot/src --include='*.rs' | wc -l   # 384
```

宿主 crate 除上述单元测试外，还带有前面列出的集成测试目标与 `e2e_full` 场景。项目不使用
文档测试。

### 8.5 CI

`.github/workflows/ci.yml` 在向 `main` 推送与提交 PR 时触发：签出本仓库、
`xiaocaoooo/NyaNyaBotConnect`、`xiaocaoooo/nyanyabot-proto`，按 CI 目录布局改写两个 path
依赖，安装带 `rustfmt` 与 `clippy` 的 `stable`，启动一个 PostgreSQL 服务（可选；无数据库
时日志测试自行跳过），然后运行 `scripts/ci-test.sh`，失败时上传
`target/debug/deps/*.log`。**CI 不构建也不推送容器镜像。**

## 9. 使用 Docker 部署

### 9.1 构建镜像

本项目**没有公开发布的镜像**，请使用仓库根的 `Dockerfile` 自行构建 —— 但请先注意：当前
提交的 `Dockerfile` 尚未考虑 `NyaNyaBotConnect` 依赖，见[下文](#92-dockerfile-没有复制-nyanyabotconnect)。

**构建上下文是父目录，而不是本仓库。** `Dockerfile` 在上下文内以 `NyaNyaBot/...` 与
`nyanyabot-proto` 引用路径，因此 [前置条件](#41-前置条件) 中描述的同级签出必须并列存在，
并从它们的公共父目录发起构建：

```bash
cd <父目录>          # 内含 NyaNyaBot/、nyanyabot-proto/、NyaNyaBotConnect/
docker build -f NyaNyaBot/Dockerfile -t nyanyabot .
```

必须启用 BuildKit（镜像使用了 `--mount=type=cache`）。各阶段：

1. `node:22-bookworm` —— 用 `pnpm build` 构建 WebUI，并断言 `out/index.html` 与
   `out/plugins/index.html`。需要访问 npm registry 与 Google Fonts
   （`next/font/google`）。
2. 带 `cargo-chef` 的 `rust:1.97-bookworm` —— 先 `prepare`，再 `cook` 依赖层，最后
   `cargo build --release` 构建宿主以及 `builtin-status`、`echo`。`webui/out` 会被拷入，
   并 `touch crates/nyanyabot/build.rs`，确保在 `target/` 缓存挂载下也会重新生成嵌入资源。
3. `debian:bookworm-slim` 运行层，含 `ca-certificates` 与 `tzdata`，以 uid/gid `10001`
   运行，`WORKDIR /app`，`EXPOSE 3000 3001`，`ENTRYPOINT ["./nyanyabot"]`。

Compose 文件（`docker-compose.yml`）已设置 `context: ..` 与
`dockerfile: NyaNyaBot/Dockerfile`，因此从仓库目录执行：

```bash
docker compose build && docker compose up -d
```

手工运行：容器监听 `3000` 与 `3001`，读取 `/app` 下的 `./data` 与 `./plugins`；镜像以
uid/gid `10001` 运行，因此挂载目录必须对该 uid 可写：

```bash
docker run --rm -p 3000:3000 -p 3001:3001 \
  -v "$PWD/NyaNyaBot/data:/app/data" \
  -v "$PWD/NyaNyaBot/plugins:/app/plugins" \
  nyanyabot
```

`DOCKER.md` 补充了缓存分层以及构建上下文应排除哪些文件的说明；在优化构建缓存前请先读它。

### 9.2 `Dockerfile` 没有复制 `NyaNyaBotConnect`

`Dockerfile` 只把两个仓库复制进构建树：

```dockerfile
COPY nyanyabot-proto /src/nyanyabot-proto
COPY NyaNyaBot      /src/NyaNyaBot
```

但宿主 crate 声明了 `nyanyabot-connect = { path = "../../../NyaNyaBotConnect" }`，在
`/src/NyaNyaBot/crates/nyanyabot` 中该路径解析到 `/src/NyaNyaBotConnect` —— 没有任何
`COPY` 会创建这个目录。**因此按现状执行的 `docker build` 会失败**，失败点在 Cargo 解析
依赖图时（`planner` 阶段的 `cargo chef prepare`，发生在任何编译之前）。

请精确理解这一结论的适用范围：它来自在**同层级目录布局**上用 `cargo metadata` 做的复现
—— 不含 `NyaNyaBotConnect` 的布局会报
`failed to load manifest for dependency 'nyanyabot-connect'` / `No such file or directory`，
而在 `/src` 层级补上该目录后同样的布局可以成功。**未执行过完整的 `docker build`。**

同一组实验也支持显而易见的修法，但该修法**同样没有经过真实镜像构建验证**：把
`NyaNyaBotConnect` 一并纳入构建上下文并复制到另外两个仓库旁边，例如在 `planner` 与
`builder` 两个阶段都加入

```dockerfile
COPY NyaNyaBotConnect /src/NyaNyaBotConnect
```

（这相当于 CI 通过签出该仓库并改写路径所达到的效果）。另一种做法是像
`.github/workflows/ci.yml` 为 CI 所做的那样，为容器构建改写该 path。

另需注意 `DOCKER.md` 仍把这次构建成描述为只需要同级 `nyanyabot-proto`，两份文件互相矛盾；
请以 `crates/nyanyabot/Cargo.toml` 为准。

## 10. 已知限制

以下是关于「如何使用本项目」的外部事实，不是内部缺陷清单：

- **必须要有一份同级三仓库。** 只签出本仓库无法构建：workspace 需要 `../nyanyabot-proto`，
  宿主 crate 还需要 `../../../NyaNyaBotConnect`，它是本仓库的同级目录。CI 能过是因为它
  签出了全部三份并改写了两个路径。
- **按当前提交的 `Dockerfile`，`docker build` 会失败**，原因是它只把 `nyanyabot-proto` 与
  `NyaNyaBot` 复制进构建树，而宿主 crate 仍需要位于 `/src/NyaNyaBotConnect` 的
  `NyaNyaBotConnect`。细节、证据的确切范围（同层级目录布局下的 `cargo metadata` 复现，
  **未跑完整 `docker build`**）以及建议新增的 `COPY` 行（也未经真实镜像构建验证），
  见 [9.2](#92-dockerfile-没有复制-nyanyabotconnect)。
- **`DOCKER.md` 与 `Dockerfile`、`Cargo.toml` 互相矛盾。** `DOCKER.md` 仍称该构建只需要
  同级 `nyanyabot-proto`，并且描述了一个 monorepo 根 `.dockerignore`。当构建上下文为父目录
  时，Docker 只读取 `<上下文>/.dockerignore`，若该文件不存在，文档中所列的排除项（包括构建
  产物）都不会生效，上下文可能非常庞大。
- **镜像只打包两个插件**（`builtin.status`、`external.echo`）；`cron` 与 `configdump` 会被
  `cargo xtask stage` stage 出来，但不进镜像，两个 `e2e*` 探针插件两者都不包含。
- **示例插件之间存在依赖**：`external.echo` 声明依赖 `external.configdump`，依赖缺失时
  依赖方会被整体跳过，而不是部分加载。
- **OneBot 11 之外的协议不会端到端保留原生负载。** 入站事件在送达插件前已被归一化为
  OneBot 11 形状，因此插件代码只看到一种统一形状；某个平台缺失的能力就是没有。
- **`dedup.redis` 能被配置层接受**，但宿主实际构造的去重器是内存实现。
- **`milky.endpoint` 不支持 `https://`**；**`connect` 在未配置 `tls_cert`/`tls_key` 时不启用
  TLS**，请置于可信网络或 TLS 终结代理之后。

## 11. 相关仓库、许可与贡献

- [`nyanyabot-proto`](https://github.com/xiaocaoooo/nyanyabot-proto) ——
  `nyanyabot.plugin.v1` 协议、插件侧运行时（`Plugin`、`run_plugin`）与宿主客户端。
  **写插件请先看它。**
- [`NyaNyaBotConnect`](https://github.com/xiaocaoooo/NyaNyaBotConnect) —— Connect 协议：
  共用的消息层、Noise 风格加密，以及客户端桥。
- [`AmiaBot`](https://github.com/xiaocaoooo/AmiaBot) —— 上一代 Go 宿主所引用的外部插件集。

### 许可

workspace 在 `[workspace.package]` 中声明了 `license = "MIT"`
（[`Cargo.toml`](Cargo.toml)）以及 `publish = false`。**仓库中并没有 `LICENSE` 文件**，
因此该元数据是目前唯一的许可声明。

### 贡献

- 提 PR 前先运行 `./scripts/ci-test.sh`；CI 跑的就是这个脚本，因此格式化、
  `clippy -D warnings` 与每一层测试都必须通过。
- 保持行为兼容历史形态：`data/config.json` 的键集合与 REST 响应形态被视为兼容性承诺，
  未知键会被刻意忽略，好让已删除插件的残留不会破坏升级。
- 对插件契约的改动属于 `nyanyabot-proto`，不属于本仓库。
