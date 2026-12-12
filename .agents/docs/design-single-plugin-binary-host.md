# 单二进制插件宿主（一进程多插件）可行性评估

- 调研日期：2026-12-12
- 仓库：`/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt`
- 分支 / HEAD：`review-fixes` / `bfde113`
- 协议仓库：`/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/nyanyabot-proto`（**同级独立 git 仓库**，HEAD `5c4b8d6`）
- 范围：仅设计评估，本轮未修改任何生产码。本文档是本任务的唯一产出文件。
- 平台：macOS arm64（Mach-O），默认 shell zsh 5.9

---

## ⚠ 更正说明（2026-12-12，由后续 spike 实测得出；协调者独立复跑确认）

**本文以下四处结论已被实测推翻，请以本节为准。保留原文是为了留下"我们曾这样判断"的痕迹，
不是为了让它继续被引用：** 涉及行号为原文位置 —— 第 34 行「收益天花板 = 4 × 2.2 ≈ 8.8 MB」、
第 35 行「实际收益必然更低」、第 294 行表格「内存节省 ≤8.8 MB @5 插件」、
第 346 行「这个实验几乎注定失败」、第 381 行总结句。

**实测结论（spike 分支 `spike/single-binary-plugin-host` @ `6b00ab4`，
报告 `.agents/docs/spike-single-binary-plugin-measure.md`）**：

| 5 个插件（footprint，KB） | 多进程 | 单进程 | 节省 |
|---|---|---|---|
| 负载下（本文口径错误的地方） | 25552（协调者复跑） | 8608 | **16.5 MiB（66.3%）** |
| 空载 | 11504 | 2496 | 8.8 MiB |

8 个插件负载下：多进程 41264 → 单进程 9712，**省 30.8 MiB（76.5%）**。
单进程边际成本 **+29.7 KB/插件（空载）、+656 KB（负载）**；多进程为
**+2329 KB（空载）、+5237 KB（负载）**。

**错因（重要，这是方法论教训）**：本文的负载基线**没有做 `AttachHost`**。插件 `handle()`
在拿不到宿主句柄时会**早退**，于是"负载"实际测的是**没有真正干活的插件**，负载基线被
系统性低估，进而把"合并的收益天花板"算小了约一倍。

**仍然成立的部分**：`__TEXT` 段 `dirty=0K`、代码页是干净共享页、RSS 不可求和、
`nyanyabot-proto` 被两个工作树共享因此改动无原子回滚 —— 这些都没被推翻。

**修正后的最终判断不变，但理由换了**：**仍然不建议为降内存做合并** —— 不是"省不到"，
而是"16-31 MiB 在整机上属 0.03% 量级，而代价是必须改跨仓共享的 `nyanyabot-proto`"。
**同样的收益里有 31.8% 来自一个 1-2 行的浪费**：`crates/nyanyabot-plugin-echo/src/main.rs:150`
在 `handle()` 内每次消息重新 `Regex::new`，改 `LazyLock` 实测每插件进程省 1894 KB，
不碰进程模型、不碰 proto、不碰宿主。

**另一处需同时更正**：本文 §2.2「panic 的副作用随进程一起消失」与 §1.3「`try_wait()`
能观测到 `Crashed`」在 `handle()` 路径上**都不成立** —— spike 对照组证明今天的单插件进程里
`handle()` panic **同样不会让进程退出**，半更新状态同样驻留。因此合并的增量风险是
**可见范围扩大**，而不是副作用开始出现（副作用现在就有，只是无人观测）。


---

## 0. 结论先行

### 0.1 能不能：技术上能，但"功能不变"这一条做不到逐字成立

**能做到**的部分：一个 runner 进程静态链接 N 个插件 crate、共用一个 tokio runtime、单端口服务 N 个插件，并且**不需要修改 `.proto`**。理由是本协议的身份识别本来就带内在带：宿主侧客户端通过 `x-nyanyabot-token` metadata 携带 per-plugin token（`nyanyabot-proto/src/auth.rs:5` 定义键，`:28` 客户端注入，`:42` 服务端校验），而 `PluginServerState` 本身只是「一个 `Arc<dyn Plugin>` + 一个 token + 一个 host 槽 + 一个 plugin_id」四元组（`nyanyabot-proto/src/plugin_runtime.rs:47-52`）。把四元组换成「token → 四元组」的 map，就是在同一个 tonic `Server` 内做分发，与 gRPC 方法签名无关。

**做不到**的部分（这是"有条件能"的那个条件）：以下两条语义直接来自「一个 OS 进程」这个事实，同进程下无法等价保留，只能**重新定义**：

| 语义 | 现在的实现 | 同进程后的事实 |
| --- | --- | --- |
| `plugin_os_pid` | `crates/nyanyabot/src/pluginhost/process.rs:720-723` 返回 `p.child.id()` | N 个插件返回同一个 pid |
| `force_kill_plugin_process` | 同文件 `:727-734` 调 `p.child.kill()` | 杀一个 = 杀全部 |
| `Crashed` 状态 | `process.rs:684` 在 `watch_plugin` 观测到进程非预期退出时 `mark_crashed()` | 没有"进程退出"这个事件可观测，必须由"任务死亡"替代 |

好消息（也是本调研最重要的减阻发现）：这**四个进程级 API 在生产代码里消费者为零**，唯一调用方是集成测试 `crates/nyanyabot/tests/plugin_grpc_subprocess.rs:259`（`force_kill_plugin_process`）、`:294`（`set_plugin_sleep_timeout`）、`:298/:312/:401/:426`（`plugin_os_pid`）、`:307/:319/:397/:422`（`plugin_is_sleeping`）。WebUI 拿不到 pid，也发不出强杀。所以改动面比直觉小得多 —— 但**这些测试必须重写**，不能算在"功能不变"里白拿。

### 0.2 值不值：以「降低内存占用」为动机 —— 不值

这是实测给出的明确答案，不是权衡偏好。

- 单个插件进程空载 phys_footprint 仅 **2.05–2.22 MB**；处理真实 gRPC 流量进入稳态后 **2.69–2.94 MB**（详见 §1.4）。
- 五个插件全开的 footprint 之和 = **10,736 KB ≈ 10.5 MB**。
- 因此「合并成一个进程」在内存上的**收益天花板 = 4 × 2.2 ≈ 8.8 MB**，而且这是把「合并后进程里公共层的开销刚好等于一整个进程的固定开销、且插件自身状态零开销」当作前提的理想值。实际收益必然更低。
- 作为对照，宿主二进制 `target/debug/nyanyabot` 单体就有 66.8 MB（`du`），宿主进程自身的 RSS **未测量**（原因见 §1.5）。8.8 MB 相对宿主进程是零头。

**并且有一条必须写清楚、否则整个评估会被误读的技术前提**：macOS 上相同二进制的 file-backed 代码页是共享的，所以**进程数减少带来的真实内存收益远小于 RSS 之和**。实测直接证实了这点 —— `vmmap` 对一个插件进程的 `__TEXT` 段报告 `size=9920K resident=3808K dirty=0K swapped=0K`，即代码页**零脏页**，完全不计入 phys_footprint，且可随时回收。这解释了为什么"同二进制起 5 个进程"时 footprint 的边际成本**完全不下降**（§1.4 实测每多一个进程 +2,216 KB，与第一个进程几乎相同）：footprint 里根本没有可共享的部分，全是 private dirty。

推论：**任何用 "N 个插件 RSS 之和" 来论证节省额的算法都是错的**，它把共享的 clean 页按进程各计了一次。本文不使用该算法。

### 0.3 推荐路线

**放弃 B1（一进程多插件）作为「降内存」手段。真正值得做的是三件与合并无关的事：**

1. **阶段 1（独立收益，建议做）**：把 6 个插件 `main()` 里逐字重复的公共层收敛到 `nyanyabot-proto`。实测 6 个插件的 `main()` 结构完全同构（`echo/src/main.rs:251-266`、`builtin-status:122-134`、`configdump:173-190`、`cron:173-187`、`e2eprobe:232-246`、`e2efull:527-542`），这是插件作者的样板负担，与内存无关，与可维护性有关。
2. **阶段 2（风险治理，无论做不做合并都必须做）**：修 `end_trace` 的 `traces` 写锁中毒缺陷（D-2），并给 `handle()` 调用路径加超时（实测该路径**当前无任何超时，是无界的**）。
3. **阶段 0 补测 → 再决定是否碰 B1**：如果仍有兴趣，先跑一票否决实验（§3.3），失败就永久放弃。

推荐阶段数：**若采纳推荐路线 = 2 个阶段（阶段 1 + 阶段 2）；若坚持评估 B1 = 阶段 0 → 一票否决 PoC → 阶段 3，共 3 步且第 2 步可终止全部。**

---

## 1. 现状取证

### 1.1 一个插件进程是怎么起来的

调用链（全部为 `crates/nyanyabot/src/pluginhost/process.rs`，除注明外）：

1. **入口**：`main.rs:21` → `app.plugin_host.load_dir("plugins")`。目录不存在则跳过（`process.rs:252-255`）。
2. **枚举**：`list_plugin_executables()` `:994-1028` —— 规则是文件名以 `nyanyabot-plugin-` 开头（`:1007`）、是普通文件（`:999`）、非 Windows 下要求可执行位 `mode & 0o111 != 0`（`:1020-1023`）。**这就是"一插件一二进制"的物理定义。**
3. **两阶段启动，每插件 spawn 两次**：
   - Phase 1 探针（`:265-291`）：对每个 path 调 `start_plugin_process(&path, "")` 起一个**真进程**，只为读 `descriptor.plugin_id` 与 `dependencies`，然后 `discard_unregistered(probe)` **把它杀掉**（`:289`，实现见 `:457-466`：unbind_token → Shutdown RPC → `child.kill()` → `child.wait()`）。
   - Phase 2 真启（`:305-332`）：对 `instance_ids_for()` 展开出的每个实例 id 再调一次 `start_plugin_process`。
   - 也就是说 **N 个插件 = 2N 次 spawn**。
4. **spawn 细节**（`start_plugin_process` `:542-649`）：
   - `Command::new(exe_path)`，**不传任何命令行参数**（`:548`）。身份信息全部通过环境变量与 gRPC 传递。
   - stdin 置 null、stdout/stderr 置 pipe、`kill_on_drop(true)`（`:549-552`）。
   - 环境变量：`cmd.env_clear()`（`:568`）后按 `merge_process_env(std::env::vars(), &cfg.plugin_env, &plugin_env)` 的结果逐条注入（`:563-573`）。per-plugin env 来自 `cfg.plugin_controls[plugin_id].env`（`:555-562`）。
   - stderr 由宿主逐行加 `[plugin] ` 前缀转发到宿主 stderr（`:583-590`）。
5. **端口分配（核实结论：宿主用 `127.0.0.1:0`，插件侧也用 `127.0.0.1:0`）**：
   - 宿主自己的 HostService 监听 `127.0.0.1:0` 取临时端口，格式化成 `127.0.0.1:{port}` 存入 `host_addr`（`:97-100`），再 `Server::builder().add_service(HostServiceServer::new(...)).serve_with_incoming(...)` 跑在 `tokio::spawn` 里（`:101-112`）。
   - **插件侧同样自己 bind `127.0.0.1:0`** —— 见 `nyanyabot-proto/src/plugin_runtime.rs:261`，宿主**不**为插件分配端口，也**不**通过参数告知端口。宿主是从 stdout 的 readiness 行里**读到**插件自选的地址。
6. **握手（readiness）**：
   - 插件 `generate_token()` 生成 32 字节随机 hex token（`plugin_runtime.rs:258`；实现 `readiness.rs:53-57`），bind 完立刻把 addr+token 组成 JSON 写 stdout 一行（`plugin_runtime.rs:263-264` → `readiness.rs:60-68`）。**约定：stdout 只准有这一行，其它日志必须走 stderr**（`readiness.rs:59` 注释）。
   - 宿主 `tokio::time::timeout(START_TIMEOUT, read_readiness(stdout))`，`START_TIMEOUT = 10s`（`:35`、`:592-595`）；校验 `readiness.validate()`（token 必须 64 位 hex，`readiness.rs:45-47`）与 `protocol_version == PROTOCOL_VERSION`（`"nyanyabot.plugin.v1"`，`readiness.rs:7`；比对在 `:599-605`）。
   - 实测该握手延迟中位数 **6.1 ms**（见 §1.4）。
7. **注册与 descriptor 来源**：
   - 宿主用 readiness 里的 addr+token 建 `PluginServiceClient::with_interceptor`（`:607-612`）。
   - 调 `Describe` RPC 拿 `descriptor_json`，反序列化为 `Descriptor` 并 `ensure_descriptor_arrays`（`:614-621`）。
   - **descriptor 由插件自己提供**，不是 manifest 文件；宿主只做非空校验（`:622-624`）。
   - 实例身份覆盖：若 `known_plugin_id` 非空，**强制改写** `descriptor.plugin_id = known_plugin_id`（`:625-627`）。同样的强制覆盖在 `:319-326`（load_dir Phase 2）和 `:514-521`（`restart_plugin_at`）又各写了一遍 —— **三处冗余**，是改进程模型时最容易漏改的点。
   - 宿主为该插件生成一个**独立的** `host_token`（`:547`），并 `host_state.bind_token(&plugin_id, &host_token)`（`:631`）建立 `token → plugin_id` 映射（`host_service.rs:56-61`）。
8. **AttachHost**：`finish_load` 里把宿主地址 + host_token + plugin_id 推给插件（`:468-478` → `plugin_runtime.rs:178-196`，插件用它建 `HostClient` 并写入 `self.host` 槽）。随后 `push_config`（`:480`，实现 `:525-540`，配置模板替换后作为 `Configure` RPC 的 `config_json` 字节推下去）、`pm.register`（`:487`），并 spawn 一个 `watch_plugin` 任务（`:496-500`）。

依赖顺序与拒绝：`resolve_dependency_order`（`:338`，实现 `:1092-1194`）做拓扑排序，`deps_ready`（`:351`，实现 `:1081-1090`）在注册前二次确认；被拒绝/未就绪的插件走 `discard_unregistered` 杀掉。OneBot-only 插件在启用非 OneBot 协议时被整体跳过（`:280-288`，名单 `ONE_BOT_ONLY_PLUGINS` `:980-988`）。

### 1.2 一个插件进程内部实际承担什么（每插件重复一遍的东西）

以下每一项都在**每个插件进程里各存在一份**。这就是理论上的可合并成本来源：

| # | 重复项 | 证据 | 实测单价 |
| --- | --- | --- | --- |
| 1 | 一个完整 OS 进程镜像（dyld、进程表项、页表） | 各 crate 独立 `[[bin]]`（如 `crates/nyanyabot-plugin-echo/Cargo.toml` `[[bin]]`） | footprint 中 page table 304 KB + Malloc Metadata 464 KB |
| 2 | 一个多线程 tokio runtime | 每个 `main()` 都标 `#[tokio::main]`（echo `:251`、builtin-status `:122`、configdump `:173`、cron `:173`、e2eprobe `:232`、e2efull `:527`） | footprint 中 Stack 288 KB / 26 regions |
| 3 | 一个 tonic/tonic-h2 gRPC 服务端 + 一个监听 socket | `plugin_runtime.rs:261` bind + `:271-274` serve | 计入 Malloc Small/Tiny |
| 4 | 一个 `tracing_subscriber` registry（含 EnvFilter） | 6 个 `main()` 各自 `.with_env_filter(...).with_writer(stderr).init()` | 未单独隔离测量 |
| 5 | 一个 per-process 随机 token 与鉴权路径 | `plugin_runtime.rs:258`，`auth.rs:39-47` | 可忽略 |
| 6 | 一条 stdout readiness 管道 + 一条 stderr 转发任务 | 宿主侧 `:578-590` | 宿主侧每插件 1 个 tokio 任务 |
| 7 | 一个 `watch_plugin` 轮询任务（1 秒一次 `try_wait`） | `:496-500`、`:651-717` | 宿主侧每插件 1 个常驻任务 |
| 8 | 一份 `LazyPlugin` 包装 + 一份 `RpcPlugin` gRPC 客户端 | `:634-637`、`:863-865` | 宿主侧每插件 |
| 9 | 插件自身业务状态（config、正则、RwLock） | 例 echo `:33-36`、configdump `:184-187` | **这部分合并不掉** |

**插件不各自承担的东西（重要，避免高估收益）**：插件**不**连 Postgres、**不**加载宿主配置文件、**不**起 HTTP 服务。配置是宿主通过 `Configure` RPC 推进来的（`push_config` `:525-540`），持久化和 OneBot 全在宿主侧。插件唯一的反向依赖是一条到宿主 HostService 的 gRPC channel（`HostClient`）。所以可合并项集中在 1–5 这一组「进程/runtime/服务端」样板，而不是「一整套基础设施」。

### 1.3 宿主对「每插件一进程」依赖的语义，及合并后如何保

| 语义 | 现实现锚点 | 合并后怎么保 | 判定 |
| --- | --- | --- | --- |
| 崩溃检测 → `Crashed` | `watch_plugin` `:651-699` 用 `child.try_wait()`；退出则 `mark_crashed()` `:684`、`unregister` `:688`、`restart_tx.send` `:696`。`LazyPlugin` 的 `crashed` 位 `lazy.rs:23,50-56`；`status()` 里 `Crashed` 分支 `lazy.rs:157-159` | 改为**任务级监督**：每个插件服务任务用 `tokio::spawn` + `JoinHandle`，`is_finished()`/`is_panicked()` 轮询替代 `try_wait`；panic 时同样 `mark_crashed()`，走同一个 `restart_tx` 但重启单位从「进程」变「任务」 | **可保**，但必须重写；这是最大工作量 |
| `ensure_awake` / 重启 | `:771-787` 判据是 `p.lazy.is_sleeping() \|\| p.child.id().is_some()`；`restart_plugin_at` `:511-523` 重起进程并换 Manager 里的 Arc。消费者：`dispatch/mod.rs:144`、`dispatch/mod.rs:297`、`cron/mod.rs:154`、`host_service.rs:212` | 同进程下"唤醒"不再是起进程，而是「确保该插件的服务任务在跑」。`child.id()` 这一判据必须删除或替换为任务存活判据。`ensure_awake_plugin` `:793-800` 的「唤醒后重新取句柄」语义要保留 —— 因为任务重启同样会换 Arc | **可保**，但 `dispatch/mod.rs:142`、`:295`、`cron/mod.rs:153` 三处"重启换 Arc 必须 re-fetch"的注释需要按新语义重写 |
| `plugin_id` 归因 | `Manager` 是扁平 `RwLock<HashMap<String, Entry>>`，键 = `descriptor.plugin_id`（`plugin/mod.rs:38-41,50-60`）。身份强制覆盖 3 处（`:319-326`、`:514-521`、`:625-627`） | 归因完全在宿主侧 map 键上，与进程数无关。**不受影响** | **逐字不变** |
| `begin_trace` / `end_trace` | `:184-203` / `:205-248`；`TraceRecord.plugin_id` `:72` | 完全在宿主侧，与进程模型无关。**但见 §3.4：影响面会放大** | **逐字不变**（功能），风险见 §3.4 |
| 健康检查 | **不存在周期健康检查**。`Status()` 只由 WebUI 触发（`web/plugins_api.rs:147`）或测试触发；宿主不 ping 插件保活 | 无可保留之物 | 不适用 |
| 资源上限 / 超时 | 只有启动超时 `START_TIMEOUT=10s`（`:35,:592`）。**`handle()` 路径上没有任何超时** —— `plugin_runtime.rs:148-167` 直接 await 插件实现，`dispatch/mod.rs:145/299` 与 `lazy.rs:133-150` 都不包 `tokio::time::timeout`。挂死的插件调用是**无界**的 | 现状本就没有 per-plugin 资源上限。合并后必须**新增** per-plugin 超时与并发闸，否则一个挂死插件在共享 runtime 上占用的槽位会挤压其他插件 | **退化风险**：现在挂死只毁一个进程；合并后挂死会占用共享 worker |
| 多实例 `instance_ids_for` | `:1052-1079`；依赖型插件永不多实例（`:1059,:1066`）；每实例一次独立 `start_plugin_process`（`:317`）→ N 进程 N 端口 | 同进程下每实例变成一个独立任务 + 独立 token + 独立 `PluginServerState`。`by_path: HashMap<PathBuf, Vec<String>>`（`:60`）已经支持「一个二进制背多个 plugin_id」，语义上不需要改 | **可保** |
| 空闲休眠（sleep） | `maybe_sleep()` 边沿信号 `lazy.rs:58-80`；宿主据此 `client.shutdown()` + `child.kill()`（`:707-714`） | kill 改为「abort 任务 + drop 插件状态」。但**内存回收效果会显著变差**：进程死了 OS 一定回收，任务 abort 后 glibc/pagalloc 的 arena 通常不还给系统（§1.4 实测连接关闭后 RSS 不降） | **功能可保，收益打折** |

### 1.4 实测基线

**测量方法**：直接执行 `target/debug/` 下已编译产物（不经 cargo）。RSS 取 `ps -o rss=`，phys_footprint 取 `footprint -p <pid>`。负载数据由一个临时编写的纯 stdlib HTTP/2 gRPC 客户端（`/tmp/nnb-meas/m.py`，不在仓库内）产生：真实 `Handle`/`Describe` 请求经 `x-nyanyabot-token` 鉴权，服务端返回真实 protobuf 响应（Describe 实测返回 783 字节，内含 `{"name":"Echo","plugin_id":"external.echo",...}`）。

**负载测量的已知局限（必须声明）**：客户端**未执行 `AttachHost`**，因此 echo 的 `handle_echo` 在 `self.host` 为 `None` 时提前返回（`crates/nyanyabot-plugin-echo/src/main.rs:161`），不含 HostService 往返。所以下表的"负载态"是 **gRPC/h2/prost/serde_json/regex + 插件自身分配的下界**，不是完整业务路径。

#### 空载与负载（单位 KB）

| 二进制 | 空载 RSS | 空载 footprint | 负载 RSS | 负载 footprint | 负载调用数 |
| --- | --- | --- | --- | --- | --- |
| `nyanyabot-plugin-echo` | 6,528 | 2,224 | 8,736 | 2,944 | 50 Handle + 200 大报文 Handle |
| `nyanyabot-plugin-builtin-status` | 6,272 | 2,080 | 7,936 | 2,688 | 20 + 100 Handle |
| `nyanyabot-plugin-configdump` | 6,416 | 2,192 | 8,624 | 2,912 | 20 + 100 Handle |
| `nyanyabot-plugin-e2eprobe` | 6,320 | 2,160 | 8,512 | 2,832 | 20 + 100 Handle |
| `nyanyabot-plugin-e2efull` | 6,464 | 2,144 | 8,736 | 2,880 | 20 + 100 Handle |

echo 的完整采样曲线（`Describe×1 + 200 大报文 Handle`，同一持久连接）：`spawn+ready 6496/2192` → `after 50 Describe 8336/2560` → `after burst 200 large Handles 8768/2960` → `connection closed 8768/2960`。**最后一步 RSS 不降**，说明分配器不把空闲 arena 还给系统 —— 这条对「合并后靠 drop 回收内存」的设想是直接的负面证据。

#### 同二进制多进程的边际成本（共享页验证）

| 进程数 | sum RSS | sum footprint | 相对上一档的边际 |
| --- | --- | --- | --- |
| 1（echo） | 6,512 | 2,208 | — |
| 2（echo） | 13,024 | 4,416 | +6,512 RSS / +2,208 fp 每进程 |
| 3（echo） | 19,616 | 6,704 | +6,592 RSS / +2,288 fp 每进程 |
| 5（echo） | 32,656 | 11,136 | +6,520 RSS / +2,216 fp 每进程 |
| 5（5 个**不同**二进制） | 31,920 | 10,736 | — |

**读数**：同二进制第 2..5 个进程的 footprint 边际成本 ≈ 第一个进程，**没有共享红利**。原因见下面的 vmmap 原文 —— footprint 里没有任何 clean/shared 成分，全是 private dirty；共享的代码页根本不计入 footprint。同时"5 个同二进制"与"5 个不同二进制"的总量几乎相同（11,136 vs 10,736），说明**链接重复与否不影响运行时内存账**，只影响磁盘。

#### 共享页直接证据（`vmmap <pid>` 原文，节选）

```
Physical footprint:         2224K
Physical footprint (peak):  2224K
__TEXT      [ 9920K  3808K     0K     0K] r-x/r-x SM=COW  .../target/debug/nyanyabot-plugin-echo
__DATA_CONST[  448K     0K     0K   448K] r--/rw- SM=COW  .../target/debug/nyanyabot-plugin-echo
```
（`vmmap` 列为 size / resident / dirty / swapped。）插件自身代码段 **3,808 KB resident、0 KB dirty** —— 干净、可回收、不计 footprint。

`footprint` 分类明细（echo 空载，Footprint 2208 KB）：`Malloc Metadata 464K`、`__DATA_CONST 448K`、`page table 304K`、`Stack 288K`、`Malloc Small 256K`、`__DATA_DIRTY 117K`、`Malloc Tiny 80K`、`unused dyld shared cache area 63K`、`__DATA 41K`、`Untagged 32K`、`__TPRO_CONST 32K`、`__OBJC_RW 20K`、`Deferred Reclaim 16K`、`OS Alloc Once 16K`；`__TEXT 0K dirty / 3808K clean`；合计 `2208K dirty / 3824K clean`。

#### 磁盘侧（`du` / `ls -l`）

| 产物 | `du` KB | 表观字节 |
| --- | --- | --- |
| `nyanyabot`（宿主） | 66,772 | 68,373,976 |
| `nyanyabot-plugin-echo` | 24,408 | 24,992,920 |
| `nyanyabot-plugin-e2efull` | 21,960 | 22,484,344 |
| `nyanyabot-plugin-configdump` | 21,340 | 21,851,912 |
| `nyanyabot-plugin-e2eprobe` | 21,236 | 21,743,832 |
| `nyanyabot-plugin-builtin-status` | 20,212 | 20,694,464 |
| `nyanyabot-plugin-cron` | **产物不存在** | 未构建 |

`target/debug` 合计 **11 GB**（`du -sh`）。5 个已构建插件二进制合计 **109,156 KB ≈ 107 MB**，占 `target/debug` 的 ~1%。文件类型 `Mach-O 64-bit executable arm64`。`target/release` **不存在**，release 侧全部指标未测量。

**磁盘收益估算**：若合并为单个 runner，磁盘上从 5 份变成 1 份，量级约省 85–90 MB。但相对 11 GB 的 debug 目录与 66.8 MB 的宿主本体，收益微不足道；且 debug 产物体积主要由未剥离符号/调试信息主导，release 下差距会显著缩小（**未测量**）。

#### 启动延迟（`exec` → stdout readiness 行）

| 二进制 | min | median | max |
| --- | --- | --- | --- |
| echo | 4.4 ms | 6.6 ms | 35.7 ms |
| builtin-status | 5.3 ms | 6.3 ms | 72.5 ms |
| configdump | 4.5 ms | 7.4 ms | 75.7 ms |
| e2eprobe | 3.7 ms | 4.5 ms | 44.8 ms |
| e2efull | 5.9 ms | 6.6 ms | 45.3 ms |
| **合计 n=30** | **3.7** | **6.1** | **75.7**（mean 14.1） |

5 个插件并发启动 → 全部就绪 **18.4 ms wall**。按 `load_dir` 的 2N spawn 行为外推：6 插件约 73 ms、20 插件约 244 ms 的纯 spawn+握手开销。

**读数**：启动也**不是**问题。合并最多省几十毫秒，且在宿主整体初始化（PG 连接、WebUI 嵌入资源、OneBot 监听）面前不可见。

### 1.5 未测量清单（原因 + 可复现命令）

| # | 未测项 | 原因 | 后续可复现命令 |
| --- | --- | --- | --- |
| U1 | 宿主 `nyanyabot` 进程 RSS / footprint | 需要可运行配置（sqlx/Postgres、`0.0.0.0:3000/3001` 监听），本机无 Postgres 进程在跑（`ps aux \| grep postgres` 为空），且起监听会与并行 CI 抢端口 | 在隔离机上：`plugins/` 就位后 `./target/debug/nyanyabot &`，再 `footprint -p $(pgrep -n nyanyabot)`；`vmmap $(pgrep -n nyanyabot) \| grep -A2 'Physical footprint'` |
| U2 | **单进程 N 插件的 RSS/footprint 曲线** | 该产物不存在且本轮禁止构建 | 需先构建 PoC（见 §3.3），然后 `/tmp/nnb-meas/nproc.py` 的表驱动改测单进程 |
| U3 | 两插件同进程时一个 panic 是否影响另一个 | 同上 | 见 §3.3 实验 1 |
| U4 | `nyanyabot-plugin-cron` 全部指标 | `target/debug/nyanyabot-plugin-cron` 不存在 | `cargo build -p nyanyabot-plugin-cron` 后重跑 `m.py` |
| U5 | 合并后**真实**节省额 | 依赖 U2 | — |
| U6 | release 构建下的体积与 RSS | `target/release` 不存在且禁止构建 | `cargo build --release` 后 `strip`，重跑 `m.py` / `du` |
| U7 | lib 测试 941 条 / e2e 34 条的当场复跑 | 本轮禁止 `cargo test`（与并行 CI 抢 build 目录锁、污染计时、端口冲突） | `cargo test --lib -p nyanyabot`；`cargo test --test e2e_full` |
| U8 | 完整业务路径下的负载内存（含 HostService 往返、`CallOneBot` 发消息） | 我的客户端未 `AttachHost`，插件 handle 早退 | 需要真宿主或一个 Fake HostService；可用 `plugin_runtime.rs:280-302` 的 `serve_plugin_for_test` 思路搭 in-process 双端 |
| U9 | 6 个插件同时**已加载并服务过流量**后的合计 footprint | 只测了空载并发启动 | `m.py` 扩展为多进程同时打流量 |
| U10 | `target/debug` 中「若合并可消除的重复链接量」 | 需要构建产物对比 | `cargo bloat -p nyanyabot-plugin-echo`（需安装 cargo-bloat，本机未装） |

### 1.6 测试基线（引用既有记录，非本轮实测）

- lib 测试 **941 passed; 0 failed**：见 `.agents/docs/testing-round-11-response-pair.md:166-168, 349`。
- e2e 黑盒 **34 条测试 / 19 个 `scenario_*` 模块**，位于 `crates/nyanyabot/tests/e2e_full/`：见 `.agents/docs/e2e-production.md:34`。
- 本轮以只读方式统计 `#[test]` + `#[tokio::test]` 文本出现次数：`crates/nyanyabot/src/` 下 901 处、`crates/nyanyabot/tests/` 下 115 处。**这两个数字不等于上面两个基线**（口径不同：文本计数 vs 实际执行；范围不同：`tests/` 全部 vs 仅 `e2e_full/`），仅作为量级旁证，不可作为验收门槛引用。

---

## 2. 方案空间

### 2.1 「功能不变」的判定口径

必须**逐字不变**的对外契约：

| 契约 | 锚点 |
| --- | --- |
| gRPC 服务与方法集：`PluginService{Describe,Configure,Invoke,Handle,Status,AttachHost,Shutdown}`、`HostService{CallOneBot,CallDependency,GetStats,ReportCommandProgress}`，package `nyanyabot.plugin.v1` | `plugin.proto:6-23` |
| 鉴权 metadata 键 `x-nyanyabot-token`；1 token ↔ 1 plugin_id | `auth.rs:5`；`host_service.rs:48,56-61,67-69` |
| `Readiness.protocol_version == "nyanyabot.plugin.v1"`；token 64 位 hex | `readiness.rs:7,35-49` |
| WebUI 可见状态集合 `"Running"\|"Idle"\|"Sleeping"\|"Crashed"\|"Unknown"`（**字符串值本身**） | 后端产生：`web/plugins_api.rs:145`（默认 `"Unknown"`）与 `:149`（`Err(_) => "Crashed"`）；前端类型：`webui/lib/api/types.ts:131,142,187` |
| `GET /api/plugins` 响应体形状 `PluginStateView`（含 `status: String`、`enable_sleep`、`sleep_timeout`；**无 pid**） | `plugins_api.rs:18-34` |
| Descriptor JSON 形状（有快照测试锁定） | `echo/src/main.rs:279-290` 等 `descriptor_snapshot_tests` |
| 配置文件格式与 per-plugin env | `push_config` `:525-540`、`merge_process_env` `:563-573` |
| `plugins/` 目录发现规则：前缀 `nyanyabot-plugin-` + 可执行位 | `:1007,1020-1023` |

**可以变**的：`plugin_os_pid` / `force_kill_plugin_process` / `plugin_is_sleeping` / `set_plugin_sleep_timeout` 四个宿主内部 API 的语义（生产零消费者，仅 `tests/plugin_grpc_subprocess.rs` 消费）；插件作者 `main()` 的写法（样板收敛）；`Readiness` JSON 的**字段集合**（在保持 `protocol_version` 与既有字段兼容的前提下扩展）。

**必须重新定义而非保留**的：`Crashed` 的产生条件（进程退出 → 任务死亡）。注意 `LazyPlugin.handle/invoke` **当前完全不检查 `crashed` 位**（`lazy.rs:118-131,133-150`），对已死插件的调用原样穿透到 gRPC，由 `RpcPlugin` 转成 `StructuredError::internal(tonic 传输错误字符串)`（`:874,887,907,941,955`），**没有专门的 crash 错误码**。`Crashed` 只在 `status()` 里以字符串出现（`lazy.rs:157-159,167`）。这条现状是合并方案的便利（无需保留 crash-as-error 语义），也是隐患（崩溃不可归因）。

### 2.2 方案 B1：单二进制多插件（一个 runner 静态链接 N 个插件 crate）

**gRPC 服务如何复用 —— 三档，按改动量排序**

1. **单端口 + 按 token 路由（推荐的最小改动）**：runner bind 一个 `127.0.0.1:0`，为每个插件生成独立 token，服务端在 `require_token` 之前先按 `x-nyanyabot-token` 把请求分派到对应 `PluginServerState`。
   - **不改 `.proto`，不改宿主 gRPC 客户端**（宿主仍是 `PluginServiceClient::with_interceptor(channel, TokenInterceptor::new(token))`，`:611-612`）。
   - 改 `Readiness`：从 `{addr, token}` 扩展为携带 N 个 plugin→token 映射，或每个插件一条 readiness 行（后者会破坏「stdout 只有一行」的既有约定 `readiness.rs:59`，前者是 JSON 加字段，兼容压力小）。
   - 改 `plugin_runtime.rs`：`PluginServerState`（`:47-52`）从四元组变 `HashMap<token, 四元组>`；7 个 RPC 方法（`:83-208`）每个开头多一次查表。**关键正确性点**：`describe` 会把 `desc.plugin_id` 写进 `self.plugin_id`（`:94-97`）、`attach_host` 会写 `self.host`（`:191-194`）—— 这两个写入必须是 per-plugin 的，绝不能共用，否则 A 插件的 host 槽会被 B 覆盖。
2. **单端口 + 每插件一个 tonic `Server` 服务共用 incoming**（tonic 支持 `add_service` 多个不同 service，但同名 service 不能靠 `add_service` 注册两次，所以此路需 Router 层手写 `/PluginService/{Method}` 前缀分派）—— 需要引入 path 前缀，等于在 HTTP 层做路由，比 (1) 复杂且仍不改 `.proto`。**不推荐**。
3. **每插件仍独立监听端口，但同进程**：改动最小（`plugin_runtime.rs` 几乎不动，只把 N 次 `run_plugin_with_host` 跑在同一 runtime 上），但**收益也最小**：省掉 2–5 项（runtime/tracing/进程样板），省不掉 N 个监听 socket 和 N 份 tonic 服务端。**这是 B1 的"半吊子"形态，见 §2.4。**

**一个插件 panic 会不会带走其他插件**

- 只要每个插件跑在自己的 `tokio::spawn` 任务里，**panic 不会终止进程** —— tokio 把 panic 收敛在任务边界，`JoinHandle` 以 `JoinError::is_panic()` 暴露。（同仓文档 `testing-round-9-trace.md` §5 D-1 的取证 #9 已经实测过"panic 被任务边界吞掉"这一机制。）
- 但 `catch_unwind` **不能直接用在 async 上**：Future 的实际代码在 `poll` 时才执行，必须在任务边界捕获（`tokio::spawn` 返回的 `JoinHandle.await`）或对整块用 `AssertUnwindSafe(catch_unwind(...))`。
- **真正的隐患是 panic 后的状态一致性**：本仓并发原语是 `parking_lot::RwLock`（例 `echo/src/main.rs:8,35`）与 `tokio::sync::RwLock`（`plugin_runtime.rs:7`、宿主 `process.rs:20` 用 `std::sync::RwLock`）。前两者**不中毒**，panic 后其它任务会静默读到半更新状态；第三者中毒 —— 而 `std::sync::RwLock` 中毒正是 D-2 的成因（见 §3.4）。进程模型下 panic 的副作用随进程一起消失，同进程模型下**副作用留下**。这是"崩溃隔离"从进程语义降级到任务语义时最容易被低估的一条。

**崩溃语义降级后如何让 WebUI 仍可区分**

- WebUI 只读一个字符串（`plugins_api.rs:145-151` → `PluginStateView.status`）。因此**只要 `LazyPlugin::status()` 仍能返回 `"Crashed"`，WebUI 零改动**（列表状态灯链 `webui/components/screens/plugins-screen.tsx:876-883`，其中 `Sleeping → bg-warning`、else 分支（含 `Crashed`/`Unknown`）`→ bg-danger + animation-pulse`；详情面板同构链 `:938-943`；四语言文案 `webui/lib/i18n/messages.ts:324-327,329`（zh）、`:717-720,722`、`:1114-1117,1119`（繁）、`:1507-1510,1512`（ja）全部不动）。
- 需要新增的是**宿主侧的检测源**：用 `JoinHandle::is_finished()` + `Arc<AtomicBool> panicked` 标志替代 `child.try_wait()`，在同一处（`:667-699`）置 `mark_crashed()` 并投递 `restart_tx`。
- **绝对不要新增状态字符串**：`:886` 用状态值直接拼 i18n key（`t(\`plugins.status${plugin.state.status ?? "Unknown"}\`)`），新值会静默丢翻译、渲染出裸 key；前端类型也会与后端漂移。**此处另有一处已存在的裂缝**：`webui/lib/api/types.ts:131` 的联合类型是 `"Running" | "Idle" | "Sleeping" | "Crashed"`（可选字段），**缺少 `"Unknown"`**，而同文件 `:142`、`:187` 两处均包含 `"Unknown"`；后端 `plugins_api.rs:145` 恰恰以 `"Unknown"` 作为默认值。即状态取值域在前端已三处不一致，任何触碰 `status` 取值域的方案都会踩到它。要区分"任务崩了"和"进程崩了"，请放到 `PluginStateView` 的**新字段**里，不要放进 `status` 枚举。

**改动量级（B1，按 (1) 方案）**

- `nyanyabot-proto`（**独立仓库，两个 worktree 共享**）：`plugin_runtime.rs` 重构为多路复用 + `readiness.rs` 扩展 + 新增 runner 入口。约 300–500 行。
- `crates/nyanyabot/src/pluginhost/process.rs`：`start_plugin_process` 拆成"启动 runner（每进程一次）"+"在该 runner 上注册插件（每插件一次）"；`RunningPlugin` 的 `child` 字段改为 `Option<Child>` 或 runner 句柄；`watch_plugin` 改任务监督。约 400–700 行。
- 测试重写：`tests/plugin_grpc_subprocess.rs` 的 9 处进程级断言。
- 新增 runner 的插件注册表（谁链接谁）—— 这是**新的运维耦合**：加一个插件要改 runner 并重新构建 runner。

### 2.3 方案 B2：单二进制多子命令（`plugin-runner run <id>`，仍一插件一进程）

**能做到**：磁盘上 N 份产物 → 1 份；CI 少 N-1 次 link；分发只拷一个文件。
**做不到**：**省不了内存，几乎省不了启动时间**。原因已由实测定量说明：
- 每个进程仍需完整地址空间、自己的 dyld 映射、自己的 runtime、自己的 tonic 服务端 —— 即 §1.2 的 1–5 项全在。
- footprint 边际成本不随同二进制而下降（实测 +2,216 KB/进程，§1.4），因为 footprint 里没有共享成分。
- 共享的 `__TEXT` 是 clean 页（实测 `dirty=0K`），本来就几乎"免费"，少映射几份对内存账没有可见影响。
- 反而**新增成本**：runner 要在运行时用 `run <id>` 选中插件（argv 分支），而当前 spawn **不传任何参数**（`:548`）。宿主 `list_plugin_executables` 的前缀发现规则（`:1007`）与 `by_path`（`:60`）也要重新设计 —— 目录里只剩一个文件，"扫目录得到 N 个插件"这条链就断了，必须换成读一份插件清单。这是把可发现性从"文件系统"搬到"配置"，属于**语义变更**。

**是否仍值得做**：作为**内存方案，不值得**。作为**发布产物收敛 / Docker 镜像层收敛**（`Dockerfile` 里有插件拷贝阶段）有一点价值，但它会破坏 `plugins/` 目录插件热插拔这一既有能力（第三方可往目录丢二进制），代价大于收益。**不推荐。**

### 2.4 方案 B3：同进程内抽公共层（不动进程模型）

把 §1.2 的 4–5 项（tracing 初始化、`run_plugin_with_host` 调用样板）收敛为 `nyanyabot-proto` 里的一个入口函数，6 份同构 `main()` 变 6 行注册。可顺带统一：EnvFilter 默认级别（现在 6 处都是硬编码 `"info"` fallback）、stderr writer、错误退出码。

**不动进程模型能拿到多少收益**：内存收益**接近零** —— 因为 `tracing_subscriber::registry` 在空载 footprint 里只占很小一部分，且各插件的 runtime 与 tonic 服务端仍在（§1.2 项 1–3）。实测上限可参照"空载 2.2 MB 减去 runtime+服务端"，但**未测量**。
**真正的收益**：删掉 6 份样板（约 6 × 15 行）、消除"某插件忘了 `with_writer(stderr)` 导致污染 stdout readiness 通道"这类事故面 —— stdout 只准有一行 JSON 是硬约定（`readiness.rs:59`），任何一次 `println!` 误用都会让 `read_readiness` 拿到非法 JSON 而启动失败（`:592-598` + `:970-978` 的首行解析测试 `readiness_rejects_partial_json_first_line`）。这是**可靠性收益，不是内存收益**。

**改动量级**：小。`nyanyabot-proto` 加一个 `pub fn plugin_main(...)`（约 40–80 行），6 个插件 `main()` 各缩到 3–6 行。风险：同样落在**共享的同级仓库**上（见 §3.1）。

### 2.5 方案 B4：进程内加载（dlopen / WASM / 其它）

- **dlopen（dylib + 插件导出符号）**：内存上最省（真正的单进程、单 runtime、单服务端，公共层物理唯一）。但与当前 gRPC 契约**冲突极大**：dlopen 进来的插件不再是 gRPC 服务端，`PluginService` 的 7 个 RPC 全部失去对象；`Readiness` 握手、`x-nyanyabot-token` 鉴权、`AttachHost`、`HostClient` 反向通道全部作废，宿主侧 `RpcPlugin`/`LazyPlugin`/`start_plugin_process` 全部推倒。等价于**换掉整个插件 ABI**。另外还有 Rust dylib 的稳定 ABI 问题（必须同编译器同版本、`crate-type=cdylib`、跨 dylib 的 `tokio` runtime 必须单一，否则出现两份 TLS/registry）。**结论：这不是"合并二进制"，是"重写插件系统"。排除。**
- **WASM（wit/wasmp3/wasmtime）**：内存上单进程、实例轻量、天然沙箱、崩溃隔离可用 per-instance panic→trap 表达。但同样是**换 ABI**：现有 `.proto`、Descriptor JSON、gRPC 全部不适用；且现有 6 个插件依赖 `regex`、`cron`、`hyper-rustls` 等，`regex` 在 wasm32 可用但 `tokio` 多线程 runtime 不可用（需 `wasi-preview2` + 单线程 executor 重写）。插件作者写法彻底改变 —— 违反 §2.1 的"插件作者写法不变"。**结论：作为远期插件沙箱化方向可另立课题，作为"降内存"手段成本收益极差。排除。**

### 2.6 方案对比

| 维度 | B1 单进程多插件 | B2 单二进制多子命令 | B3 抽公共层 | B4 dlopen/WASM |
| --- | --- | --- | --- | --- |
| 内存节省（实测口径上限） | ≤8.8 MB @5 插件 | ≈0 | ≈0（未测量） | 最大，但需重写 |
| 磁盘节省 | 中（~90 MB debug） | 中（~90 MB debug） | 0 | 0（仍需每插件模块） |
| 启动时间 | −几十 ms | ≈0（仍 N 进程） | 0 | 最好 |
| `.proto` 改动 | **不需要** | 不需要 | 不需要 | **需要，全废** |
| 宿主插件写法改动 | 小（注册到 runner） | 中 | 小 | 全废 |
| 崩溃隔离 | **降级**（任务级 + 状态残留） | 保留 | 保留 | 取决于实现 |
| 生产码改动量 | 700–1200 行 + 测试重写 | 200–400 行 + 发现机制重设计 | 60–150 行 | 数千行，新系统 |
| 判定 | **动机若为内存：不做** | **不做** | **可做（但不是为内存）** | **排除** |

---

## 3. 落地方案（推荐路线）

### 3.1 首要风险：`nyanyabot-proto` 是两个工作树共享的同级独立仓库

`Cargo.toml:20`（工作树）与 `../NyaNyaBot/Cargo.toml:20`（主检出）都写 `nyanyabot-proto = { path = "../nyanyabot-proto" }` —— **两者指向磁盘上同一个目录**，且它自己是一个独立 git 仓库（`git -C ../nyanyabot-proto rev-parse --show-toplevel` 返回其自身路径，HEAD `5c4b8d6`）。

后果：**任何对插件运行时的改动（B1/B3 都要改它）会同时改变主检出与 `review-fixes` 工作树的依赖源码**，正在其上运行 `cargo test` 的任务会立刻看到，而 CI 的 `-D warnings` 门槛（见该仓库历史提交 `a8ca4a3`）会让任何新增 dead_code/unused import 直接变红。

约束：B1/B3 若实施，必须安排为**串行、独占构建窗口**的动作，且 `nyanyabot-proto` 与主仓需**成对提交、成对回滚**（跨两个 git 仓库的回滚没有原子性，这是真实的运维风险）。

**本调研期间观察到的实证**：本轮全程未使用任何写工具触碰 `crates/**`，但 `git status` 在本轮结束时显示 `M crates/nyanyabot/src/reaction/mod.rs`（+249 行，文件 mtime 02:20:30，本轮内）。这是并行任务在同一工作树上写入的结果（`../nyanyabot-proto` 侧则保持干净）。它直接证实了上面的约束不是理论风险：**在 `review-fixes` 工作树上，插件宿主与业务模块正在被多个任务同时改动**，任何跨仓库的插件运行时改造若不与这些任务串行化，就会与之产生不可归因的交叉失败。

### 3.2 推荐阶段（若采纳 §0.3 路线）

**阶段 1：公共层收敛（B3）**
- 改动模块：`nyanyabot-proto`（新增 `plugin_main`）、6 个 `crates/nyanyabot-plugin-*/src/main.rs`。
- 生产码量级：~60–150 行净变化，其中 6 个 `main()` 是纯删除。
- 风险：中低，但受 §3.1 约束；`descriptor_snapshot_tests`（`echo:270-291` 等）会立刻暴露 descriptor 漂移。
- 验证：**不构建**的前提下即可评审；构建窗口内跑 `cargo test --lib -p nyanyabot`（基线 941 passed）、6 个 `descriptor_snapshot_tests`、`cargo test --test plugin_grpc_subprocess`。此阶段**不改**进程模型，所以 34 条 `e2e_full` 与 115 处 `tests/` 断言应全绿且**无需修改任何测试** —— 这是"行为不变"最硬的证据。
- 回退：单提交 revert，跨两仓同步 revert。
- 预期收益：**可靠性与可维护性**，不是内存。必须在 PR 描述里这样定位，否则会被误当作内存优化验收。

**阶段 2：宿主侧两项真缺陷治理（与合并无关，收益/风险比最高）**
- 2a. **修 D-2**：`end_trace`（`:205-248`）的 `traces.write()` 守卫在 edition 2024 下活到整条 `if let` 语句结束（let-chain 不享受临时量缩短），因此**跨越 `:228` 的 `tokio::spawn` 被持有**；该处 panic ⇒ `std::sync::RwLock` 中毒 ⇒ 此后每次 `begin_trace`（`:192` 的 `write().unwrap()`）都恐慌。全仓 `clear_poison` 命中 0（`testing-round-9-trace.md` §5 D-2 取证基数）。修法是把 `remove` 与 `spawn` 之间的守卫显式释放（`{ let record = { let mut g = self.traces.write()...; g.remove(id) }; ... spawn }`），并考虑改用不中毒的 `parking_lot::RwLock`（本仓已是 workspace 依赖）。
- 2b. **给 `handle()` 加超时**：当前无界（`plugin_runtime.rs:148-167`、`dispatch/mod.rs:145/299`、`lazy.rs:133-150` 三处都不包 timeout）。建议加在宿主分派侧（`LazyPlugin::handle`）而非插件侧，这样对插件作者写法零改动，且能真正释放分派槽位。
- 改动模块：`crates/nyanyabot/src/pluginhost/{process.rs,lazy.rs}`。量级：~80–200 行。
- 风险：中。超时值变成新的行为契约，会让原本"永不返回"的插件调用变成 `StructuredError::internal`，可能改变 `handled` 上报与 triggerlog 的 `success` 字段。
- 验证：现有 `tests_trace` 模块 15 条测试（`:1920-2408`，含 #11 `end_trace_holds_the_traces_lock_across_the_spawn_and_poisons_it_when_that_panics`、#13 `end_trace_without_a_recorder_needs_no_runtime_at_all`）钉住了现状；**#11 在修复后必须改绿而不是删掉** —— 它是"证明是生产缺陷"的红测试，修法应是把断言从"必须中毒"翻转为"必须不中毒且后续 `begin_trace` 正常"。另加 per-plugin 超时回归。

**阶段 3：仅在阶段 0 数据支持时才考虑 B1**
见 §3.3 的一票否决实验。

### 3.3 一票否决的早期实验（做 B1 之前必须跑）

**目标**：用最小 PoC 在**不碰任何生产码**的前提下，证明或否证 B1 的两条立命假设。PoC 放独立目录/独立仓，不进 `crates/`、不进 `plugins/`。

- **实验 1（隔离性，否决性最强）**：一个 bin，静态链接 echo + configdump 两个 `Arc<dyn Plugin>`，共用 1 个 runtime + 1 个 tonic Server（单端口，按 `x-nyanyabot-token` 路由）。让 echo 的 `handle()` 对特定 `trace_id` 主动 `panic!`，随后立即对 configdump 发 `Handle`。
  - **要证明**：configdump 的请求仍返回正常响应，且其 `PluginServerState.host` / `plugin_id` 槽未被 echo 污染（`plugin_runtime.rs:94-97,191-194` 是共享写入点，必须逐个验证为 per-plugin）。
  - **失败即放弃整件事**：若 A 的 panic 让 B 不可用、或让 B 的状态被改写，则崩溃隔离无法在任务级达到进程级同等强度，B1 直接出局。
- **实验 2（收益存在性，否决性第二）**：同一 PoC 下测 1/2/5/10 插件同进程的 footprint 曲线，并与"1 进程 + N 个独立进程"对照。
  - **要证明**：合并后的 footprint 显著低于 §1.4 的独立进程之和（10,736 KB @5），差额需 > 一个可论证的门槛。
  - **失败即放弃**：按 §1.4 实测，**这个实验几乎注定失败**（独立进程之和只有 10.5 MB，天花板 8.8 MB）。所以它不是"要不要放弃"的问题，而是先用纸面算术就能否掉的问题 —— 实验只是把纸面结论变成可引用的实测。
- **实验 3（挂死传播）**：让一个插件的 `shutdown()` 永不返回，观察同进程另一插件是否受影响。
  - 现状进程模型下挂死插件只毁自己（`discard_unregistered` 的 `Shutdown` 失败被 `let _ =` 忽略，`:459-462`）；同进程下若无 per-plugin 超时（阶段 2b 未做时），挂死会占用共享 runtime。
  - **要证明**：阶段 2b 的超时足以兜住。

**放弃条件总结**：实验 1 失败 ⇒ 永久放弃 B1；实验 2 节省额低于门槛 ⇒ 放弃 B1 并转入 §0.3 推荐路线。两者都不足以支撑"B3 抽公共层 + 阶段 2 缺陷治理"，那两项独立成立。

### 3.4 与本仓已知缺陷的关系：D-2 在「同进程多插件」下影响面**放大**（必须进风险清单）

已知缺陷 D-2（`.agents/docs/testing-round-9-trace.md` §5 D-2，实测取证测试 `process.rs:2227` `end_trace_holds_the_traces_lock_across_the_spawn_and_poisons_it_when_that_panics`）：

> `end_trace` 的 `traces` 写锁跨越 `tokio::spawn` 一直被持有；那一句 panic 时锁被中毒，而全仓没有任何中毒恢复手段 ⇒ 此后每一次 `begin_trace` 都恐慌 ⇒ 插件静默永久停止接收触发。

放大机制，按后果链说明：

1. `traces` 是**宿主进程级共享状态**（`process.rs:62`，`PluginHost` 的单一 `RwLock<HashMap<String, TraceRecord>>`），**不是 per-plugin 的**。全仓仅 4 处用法（`:62/:124/:192/:207`），无 TTL、无容量上限、无清扫（`testing-round-9-trace.md` D-1）。
2. `begin_trace` 住在 dispatch 任务里（`dispatch/mod.rs:125/263`）。它一旦恐慌，tokio 在任务边界吞掉 ⇒ **该插件从此静默不再收到任何事件/命令**，而宿主进程照常活着、`/health` 照常绿，日志里那条 panic **不带 plugin_id / trace_id，无法归因**。
3. **当前进程模型下这已经是全插件故障**（因为 `traces` 本就是共享的）。但进程模型还留了一道未被 `traces` 故障波及的边界：**插件自身状态与 tonic 服务端在另一个进程里**，即使宿主侧 dispatch 全废，插件进程仍然健康，`restart_plugin`（`:755-763`）/ 重启宿主即可整体恢复；且单个插件进程的 OOM/段错误被 OS 硬隔离在进程内。
4. **同进程多插件后，这道边界消失**。原本"宿主侧全插件故障"会升级为"宿主侧 + 全部插件状态同归于尽"：
   - 一个插件的 panic 若同时打挂 `traces`，其余插件的 dispatch 全部停止 —— **一崩全崩**，且不再有"重启某插件进程"这个中间恢复手段，只能重启整个 runner（连带重启所有插件）。
   - 一个插件的内存失控（例如 §1.4 观察到的"连接关闭后 RSS 不降"式泄漏）会直接消耗其它插件的地址空间；进程模型下 OOM killer 只收走一个插件，同进程下收走全部。
   - D-1 的 `traces` 无兜底滞留（`testing-round-9-trace.md` D-1）会随插件数线性加速。
5. 因此对 B1 的硬性前置要求：**D-2 必须先修（阶段 2a），并且 `traces` 的中毒恢复（`PoisonError::into_inner`）或改用不中毒锁必须落地**，否则 B1 把一个"已有但可外部恢复"的缺陷改造成"无恢复手段的全插件故障"。这一条应当作为阶段 3 的进入门槛，而不是"实现时注意一下"。

### 3.5 验收口径（若继续推进任何阶段）

- 行为不变的守门测试：`cargo test --lib -p nyanyabot`（基线 941 passed，`testing-round-11-response-pair.md:166`）、`cargo test --test e2e_full`（34 条 / 19 个 `scenario_*` 模块，`e2e-production.md:34`）。这两个数字**本轮未复跑**（U7），执行前需重新取基线。
- 状态字符串集合不变：断言 `GET /api/plugins` 的 `status` 只出现 §2.1 所列 5 个值之一；`types.ts:131,142,187` 与 `messages.ts` 四语言文案零 diff。**注意**：`types.ts:131` 当前已缺 `"Unknown"`（详见 §2.2 末尾），若某阶段顺带补齐这三处漂移，本条"零 diff"验收要相应变为"仅允许补齐 `"Unknown"` 这一处有意变更"，否则会把修复本身误判为回归。
- descriptor 快照不变：6 个 `descriptor_snapshot_tests` 不带 `UPDATE_SNAPSHOTS=1` 全绿。
- 崩溃可观测性：阶段 3 若实施，必须新增测试断言"插件 A 任务 panic 后 `status(A)=="Crashed"` 且 `status(B)!="Crashed"`、B 的 `handle` 仍成功" —— 这是 `tests/plugin_grpc_subprocess.rs:259`（`force_kill_plugin_process`）在新模型下的等价替身。

---

## 4. 一句话总结

**能合并（且不必改 `.proto`，因为身份已在 `x-nyanyabot-token` 带内），但以实测数据看，为降内存而合并不值：单插件稳态 footprint 只有 2.7–2.9 MB，五插件全开合计仅 10.5 MB，合并的内存收益天花板约 8.8 MB，而代码页实测 0 脏页、进程数减少在 macOS footprint 口径下不产生共享红利；真正该做的是把 6 份同构 `main()` 收敛到 `nyanyabot-proto`，以及修掉 `end_trace` 写锁中毒（D-2，一崩即全插件永久静默）和 `handle()` 无超时这两项与合并无关的既有缺陷。**

---

## 附：本文档引用的实测原文索引

| 数据 | 采集方式 |
| --- | --- |
| 单进程空载 RSS/footprint | `ps -o rss= -p <pid>` / `footprint -p <pid>`，直接执行 `target/debug/nyanyabot-plugin-*` |
| readiness JSON 样例 | `{"protocol_version":"nyanyabot.plugin.v1","addr":"127.0.0.1:<port>","token":"<64 hex>"}` |
| 负载态 RSS/footprint | `/tmp/nnb-meas/m.py`（纯 stdlib HTTP/2 gRPC 客户端，真实 Handle/Describe 请求，持久连接，多路 stream id） |
| 多进程边际成本 | `/tmp/nnb-meas/nproc.py` |
| `__TEXT` 0 脏页 | `vmmap <pid>` |
| 磁盘体积 | `ls -l` / `du -k` / `du -sh target/*` / `file` |
| 启动延迟 | `/tmp/nnb-meas/lat.py`，n=30 |
| 客户端调试证据 | 首轮帧头打包错误导致服务端 `PROTOCOL_ERROR -- recv_data: stream not found; id=StreamId(1024)`；修正为 9 字节帧头后 Describe 返回 783 字节真实 descriptor JSON |
