# 第八轮铺量：`crates/nyanyabot/src/pluginhost/process.rs`

工作目录：`/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt`（分支 `review-fixes`，HEAD `f68c32e`）
执行者：worker 子代理（受派单方「只加测试，生产码一行不许改」约束）

---

## 0. 一句话结论

给 `process.rs` 追加了 **28 个单测**（新 `#[cfg(test)] mod tests_gaps`，纯追加），
锁定 **6 个此前完全无人看守 / 只有部分分支被看守的私有纯函数**。
生产码逐字节未变（`cmp` + `verify-prod-untouched.py` 双重取证），`Cargo.toml` 零改动。

**目标选择基于我自己的实测，不基于派单方给的任何一版数字。** 派单方这轮给了三版互相矛盾的依据，
我的复核结果见 §2 与 §7。

---

## 1. 交付物清单

| 文件 | 改动 | 性质 |
| --- | --- | --- |
| `crates/nyanyabot/src/pluginhost/process.rs` | +477 / -0 | 仅在文件末尾追加 `#[cfg(test)] mod tests_gaps` |
| `.agents/docs/testing-round-8-pluginhost-process.md` | 新建 | 本报告 |

**没有第三个文件被改动。** 未新建任何 `.rs`。未 commit、未 push、未跑 `./scripts/ci-test.sh`、
未跑 workspace 级 `cargo fmt`、未碰 `scripts/*.py`、未碰 `crates/xtask`、未碰六个插件 crate、
未碰 `crates/nyanyabot/tests/e2e_full/**`。

### `Cargo.toml` 自报（`verify-prod-untouched.py` 看不见 manifest，此项必须自报）

**零 manifest 改动。** 未新增/修改/删除任何依赖或 feature。取证（两条独立口径，基数都给了）：

```
$ git status --porcelain -- '*Cargo.toml' | wc -l
0
$ git diff --numstat -- crates/nyanyabot/Cargo.toml | wc -l
0
```

因此不需要跑 `cargo tree -e features -p nyanyabot | grep -c test-util` 的事前/事后对照
——派单条款 6 的该要求以「确实需要 test-util 时才可动 manifest」为前提，我没有动它。
宿主 `[dev-dependencies]` 本来就已经带了 `tokio = { workspace = true, features = ["test-util"] }`
（提交 `4dc4803` 补的），我的 3 个 `#[tokio::test]` 直接可用；
且这 3 个都不需要虚拟时钟（见 §6 的说明）。

---

## 2. 覆盖归属：我是怎么判的（供复现），以及派单方三版依据的实测结果

派单方要求「打开测试文件读它们断言了什么」，并明确说**判断权交给我**。我的判定链：

### 2.1 先推翻「grep 字面模块路径」这个判法本身

```
$ grep -rl "pluginhost::process" crates/nyanyabot/tests/ ; echo RC=$?
RC=1                       # 0 个文件
```

我一度把这读成「零集成覆盖」。**这是错的**，原因和派单方第二次纠正的理由不同：

`crates/nyanyabot/src/pluginhost/mod.rs:3` 是 `mod process;`（**私有模块**），
`:6` 是 `pub use process::PluginHost;`。
集成测试只能写 `nyanyabot::pluginhost::PluginHost`，
**`pluginhost::process` 这个字面串在测试里永远不可能出现**，无论覆盖多充分。
所以「严格引用=0」是可见性造成的，不是覆盖造成的。

### 2.2 真正有判别力的是可见性，不是 grep

我改用两个能证明问题的口径：

```
# 谁在用重导出的 PluginHost（基数：整个 tests/ 树共 41 个 .rs）
$ grep -rl "PluginHost" crates/nyanyabot/tests/ | wc -l
7

# 集成测试实际调用了 PluginHost 的哪些方法
$ grep -rhoE 'host\.(load_exec|load_dir|ensure_awake[a-z_]*|plugin_os_pid|...)' crates/nyanyabot/tests/ | sort | uniq -c
  20 host.load_exec
  12 host.stop
  11 host.close
   5 host.reconfigure_plugin
   5 host.plugin_os_pid
   4 host.plugin_is_sleeping
   2 host.set_plugin_sleep_timeout
   1 host.force_kill_plugin_process
   1 host.ensure_awake
   1 .ensure_awake_plugin
   # 注意：host.load_dir —— 0 次
```

**结论（这才是判据，不是 grep 计数）：**

1. 集成测试**在语言层面就调不到** `mod process` 的私有纯函数 —— 它们一律没有 `pub`：
   `read_readiness`(L970) `is_onebot_only_plugin`(L990) `list_plugin_executables`(L994)
   `sleep_timeout_for`(L1030) `instance_ids_for`(L1057) `deps_ready`(L1081)
   `resolve_dependency_order`(L1092) `json_i64`(L1196) `json_stringish`(L1200)
   `value_as_i64`(L1217) `resolve_message_fields`(L1226)。
   → 这些函数**只可能**由文件内的 `#[cfg(test)] mod` 覆盖，`tests/` 无论怎么写都碰不到。
2. `list_plugin_executables` 的唯一生产调用方是 `load_dir`（L256），
   而 `load_dir` 在 `crates/nyanyabot/tests/` 的 41 个 `.rs` 里**出现 0 次**
   （它唯一的真实调用点是 `src/main.rs:21`）。
   → 这个函数此前**完全无人看守**，且不是「被 e2e 间接压到」，是**根本到不了**。
3. `tests/plugin_grpc_subprocess.rs`（471 行 / 9 个 `#[tokio::test]`）确实是
   `process.rs` 最重的真实覆盖源，但它只能造**两种**异常子进程 ——
   「立刻退出」（`/bin/true`，L354-362）和「永不输出 readiness」（`/bin/sleep`，L339）。
   → `read_readiness` 的「首行是合法 JSON 但缺字段」「首行之后还有 stdout 噪声」
   这两类现实里最常见的插件 bug **无法从那里到达**。

**所以：不是「已被系统性覆盖，别凑数」的情形，可以继续做。**
但我也确实**删掉了一个原本想写的测试**，因为发现别处已有：见 §7-A3。

### 2.3 对派单方三版依据的独立实测

| 派单方的说法 | 我的实测 | 判定 |
| --- | --- | --- |
| 首单：`translate.rs` 1426 行 / 13 测（0.9） | 1540 行 / 24 测（1.6/百行） | **数字不符**，且 `translate.rs` 不是最薄 |
| 二单：`process.rs` 1425 行 / 13 测 | 1540→1425 行确认；13 测确认 | **符合** |
| 二单：`grep -rl "pluginhost::process" tests/` = 0，故无人引用 | 0 确认，但**这个 0 无意义**（私有模块+重导出，见 §2.1） | **数字对、推论错** |
| 三单：结构匹配 = 6 个严格引用 | 我按 `PluginHost` 符号查得 **7** 个文件 | **口径不同，数量也不同**；两者都不能替代 §2.2 的可见性判据 |

---

## 3. 验收命令原文

### 3.1 `cargo test -p nyanyabot --lib pluginhost::process`（跑两次）

```
test result: ok. 41 passed; 0 failed; 0 ignored; 0 measured; 826 filtered out; finished in 0.01s
test result: ok. 41 passed; 0 failed; 0 ignored; 0 measured; 826 filtered out; finished in 0.01s
```

基数对账：41 = 既有 `mod tests` 13 + 我的 `mod tests_gaps` 28。
`-- --list | grep -c tests_gaps` = **28**。全 lib 总数 = 41 + 826 = **867**。

### 3.2 `cargo clippy -p nyanyabot --all-targets -- -D warnings`

```
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 14.14s
CLIPPY_RC=0
```

同一次输出里有 3 条 **cargo manifest 警告**（`unused dependency axum-extra / futures / tower-http`，
`crates/nyanyabot/Cargo.toml:27,51` 等）。它们是既有状态、来自 cargo 而非 clippy lint，
不受 `-D warnings` 影响（故 RC=0），**不是我引入的**，我也没去动 manifest「顺手修掉」。

### 3.3 `python3 scripts/verify-prod-untouched.py "$PWD"`

```
OK: 已核对 1 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与 HEAD 逐字节一致
RC=0
```

基数：**1** 个改动文件（就是 `process.rs`）。

### 3.4 `git diff --numstat`

```
477	0	crates/nyanyabot/src/pluginhost/process.rs
```

删除列 **0**（基数：1 个文件 / 477 行新增）。

另有比 numstat 更强的直接取证 —— 原文件共 1425 行，逐字节比对：

```
$ git show "HEAD:crates/nyanyabot/src/pluginhost/process.rs" | head -1425 > /tmp/head_first1425.txt
$ head -1425 crates/nyanyabot/src/pluginhost/process.rs > /tmp/mine_first1425.txt
$ cmp /tmp/head_first1425.txt /tmp/mine_first1425.txt
PROVEN: 原 1425 行逐字节一致（生产码 + 既有测试均未被动过）
```

（我先确认过原文件末字节是 `0x0a`（`tail -c 1 | xxd`），所以「追加」不会像无尾换行的文件
那样把最后一行变成 `-旧/+旧`，从而污染删除列。）

### 3.5 `python3 scripts/check-test-discipline.py`

```
新增测试 28 个，可疑 0 项（启发式：只看测试函数体；命中项须人工回读，不要直接当判决）
DISCIPLINE_RC=0
```

基数：**28** 个新增测试。0 项可疑的含义见脚本自己的文档 —— 它是启发式，
「没报」不等于「没问题」，所以下面 §4 仍逐条写了每条断言锁的故障。

---

## 4. 28 个测试各自锁住什么真实故障（按用户可见症状写）

### `sleep_timeout_for`（L1030-1050）—— 既有 1 测只覆盖 `enable_sleep=false` 一条分支

| 测试 | 用户会看见的故障 |
| --- | --- |
| `sleep_timeout_per_plugin_override_beats_global` | 给某个插件单独写了 `sleep_timeout: 5`，实际仍是全局 30 秒 → 配置静默失效（回归形状：先判 global） |
| `sleep_timeout_global_used_for_plugin_without_control` | 只给 q 配了值，p 完全没配 → p 吃不到全局值，退化成兜底 60 |
| `sleep_timeout_defaults_to_60_when_global_is_zero` | 兜底常量 60 被改动 → **所有没配 sleep 的部署**行为一起漂移（内存/CPU 长期占用，或插件睡得太早） |
| `sleep_timeout_per_plugin_zero_falls_back_to_global` | 用户填 `0` 想表达「立刻睡」→ 若 `v > 0` 写成 `v >= 0`，0 被当合法值，插件在第一条消息到达前就睡掉 |
| `sleep_timeout_per_plugin_negative_falls_back_to_default` | 脏配置 `-1` 若原样透传 → timeout 立即到期，插件被反复唤醒/杀死，日志刷屏 |
| `sleep_timeout_enable_sleep_true_still_resolves_value` | `enable_sleep: true` 被 `.unwrap_or(false)` 之类误伤 → 用户显式打开的功能反而变成 0 |

### `deps_ready`（L1081-1090）—— 此前 0 测

| 测试 | 用户会看见的故障 |
| --- | --- |
| `deps_ready_accepts_multi_instance_provider` | 依赖按 base id 声明、实际加载的是 `base@cdn` → 误判「依赖未就绪」，插件在列表里显示加载失败，但配置看起来完全正确（L351/L435 直接拒绝注册） |
| `deps_ready_does_not_match_bare_prefix_without_at` | 去掉 `format!("{d}@")` 的 `@` 后，`external.screenshotter` 会被当成 `external.screenshot` 的 provider → 缺依赖的插件被放行，运行期 invoke 才报「插件不存在」 |
| `deps_ready_requires_every_declared_dep` | `all()` 被写成 `any()` → 只满足一半依赖就放行，用户看到它「有时能跑有时报错」 |

### `resolve_dependency_order`（L1092-1194）—— 既有 2 测只覆盖正常拓扑 + 直接缺依赖

| 测试 | 用户会看见的故障 |
| --- | --- |
| `dependency_cycle_rejects_every_participant` | 环依赖里谁都排不出来 → 若末尾 `order.len() != active.len()` 的护栏（L1186）被删，这两个插件**既不加载也不报错，凭空消失** |
| `dependency_self_reference_is_not_a_cycle` | 自依赖被当环 → 正常插件被误拒；锁的是 L1151 `if p == *id { continue }` |
| `dependency_unavailable_cascades_to_dependents` | 只拒了 a、b/c 仍启动 → b/c 运行期找不到依赖；同时锁 `while changed` 收敛（不死循环，基数：3 个 key 全部被拒且理由各不相同） |
| `dependency_multi_instance_provider_sorts_before_dependent` | provider 是多实例时没被认成依赖节点 → 加载顺序错，依赖还没起来就被 `handle()` |
| `dependency_satisfied_by_already_loaded_instance` | 分两轮加载时 `already_loaded`（L1123-1124）没被匹配 → 本轮 consumer 被误拒。**该分支此前完全未测**（既有 2 测都传 `&Default::default()`） |
| `dependency_order_rejects_nothing_for_empty_batch` | 空批次早退（L1097）被删 → 后续处理 panic |

### `json_i64` / `json_stringish` / `resolve_message_fields`（L1196-1244）

| 测试 | 用户会看见的故障 |
| --- | --- |
| `json_i64_missing_and_uncoercible_keys_are_zero` | 触发日志里消息 ID 恒为 0 或点日志跳不到原消息。含超 i64 的 u64 绕回 `-1` 的既有语义（钉住，避免「顺手修成 0」改变 id 对齐关系） |
| `json_stringish_stringifies_every_scalar_shape` | 数字型 `message_seq` 拿不到字符串 → 日志里 seq 空白；`u64::MAX` 走 `as_u64` 分支才能拿到完整值，被 `as_i64` 吞掉会变 None；f64 必须截断成 `"12"` 而非 `"12.9"`（seq 带小数点会让下游字符串比较匹配不上） |
| `json_stringish_rejects_non_scalar_values` | `{"k":1}` / `[1]` / `true` / `null` 必须 `None`，否则 message_seq 变成一段 JSON 文本，日志里出现看不懂的长串 |
| `resolve_message_fields_zero_message_id_falls_back_to_seq` | OneBot 某些事件就是回 `message_id: 0` → 不走 `direct != 0` 的 else 就拿不到可用坐标。**既有 3 测全用非 0 值，从没进过这条分支** |
| `resolve_message_fields_uses_message_seq_before_seq` | 两键都在时优先级颠倒 → `seq` 与 `message_seq` 不一致的机器人会串号 |
| `resolve_message_fields_empty_payload_is_zeroed` | 空 payload 必须得 `(0, "")`，不能 panic、不能是 `(0, "0")` |

### `read_readiness`（L970-978）—— 此前 0 测；子进程 e2e 只能造「立刻退出」和「挂住」

| 测试 | 用户会看见的故障 |
| --- | --- |
| `readiness_empty_stdout_reports_closed_stream` | 插件一闪就没。逐字锁死 `"plugin closed stdout before readiness"` —— 这是用户唯一的线索，改文案=改故障可诊断性 |
| `readiness_consumes_only_first_stdout_line` | 插件在 readiness **之后**继续往 stdout 打日志（依赖库直接 `println`，很常见）→ 若读多行就会把日志当 JSON 解析，**插件永远起不来** |
| `readiness_rejects_partial_json_first_line` | 首行是合法 JSON 但缺 `token` → 必须报错；若给了 `token=""` 的客户端，症状是**卡在第一次 gRPC 调用**上，根因完全看不出来 |

### `list_plugin_executables`（L994-1028）—— 此前 0 测，且 §2.2 已证明 e2e 到不了

| 测试 | 用户会看见的故障 |
| --- | --- |
| `plugin_executables_requires_prefix_and_exec_bit` | 精确集合断言。两个近似名负例：`helper`（无前缀）、`nyanyabot-plugins-stray`（**少一个连字符**）—— 若前缀判断放松，名字相近的二进制会被当插件 spawn。`nyanyabot-plugin-notexec`(0o644) 被跳过 → 见缺陷 D1 |
| `plugin_executables_prefix_match_is_not_anchored_at_the_end` | **表征测试**，锁当前真实行为：`.bak` 副本、`nyanyabot-plugin-notes.txt`（带执行位的纯文本）、裸前缀 `nyanyabot-plugin-` **都会**被返回，宿主随后真的去 spawn → 用户见 `Exec format error`。将来收紧匹配这条会红，那正是提醒 |
| `plugin_executables_skips_directories_with_the_same_name` | 目录自带 x 位（0o755），只有 `is_file()` 挡得住。删掉这个 guard → 宿主 spawn 一个目录，报 `Permission denied`，完全看不出根因 |
| `plugin_executables_missing_dir_reports_the_path` | 报错必须带是哪个目录（`read_dir <path>`），否则用户在多个 plugins_dir 里无从定位。见缺陷 D3 |

---

## 5. 变异自检（6 个，逐个 `cmp` 取证）

**只测会通过的分支等于没测。** 每个变异：改生产码常量/边界 → 跑测试 → 确认变红 → `cp` 还原 → `cmp` 证明逐字节一致。

| # | 变异（生产码，已还原） | 预期被杀 | 实跑结果 |
| --- | --- | --- | --- |
| M1 | L1048 兜底 `60` → `30` | sleep_timeout 兜底族 | `FAILED. 38 passed; 3 failed` → 杀红 `defaults_to_60_when_global_is_zero`、`enable_sleep_true_still_resolves_value`、`per_plugin_negative_falls_back_to_default` |
| M2 | L1087 `format!("{d}@")` → `format!("{d}")` | deps_ready 边界 | `FAILED. 40 passed; 1 failed` → 杀红 `deps_ready_does_not_match_bare_prefix_without_at` |
| M3 | L999 `if !path.is_file()` → `if false` | 目录跳过 | `FAILED. 40 passed; 1 failed` → 杀红 `plugin_executables_skips_directories_with_the_same_name` |
| M4 | L1151 `if p == *id` → `if false` | 自依赖 guard | `FAILED. 40 passed; 1 failed` → 杀红 `dependency_self_reference_is_not_a_cycle` |
| M5 | L975 错误文案改写 | 握手错误消息 | `FAILED. 40 passed; 1 failed` → 杀红 `readiness_empty_stdout_reports_closed_stream` |
| M6 | L1042 `v > 0` → `v >= 0` | 0 值语义 | `FAILED. 40 passed; 1 failed` → 杀红 `sleep_timeout_per_plugin_zero_falls_back_to_global` |

**6 个变异全部杀红了预期测试，无一空转。**

### 还原取证（原文）

变异 1 单独执行（跨工具调用），还原后：

```
--- cmp after mutation 1 ---
cmp: IDENTICAL (exit 0)
```

变异 2 因协调者告警单独还原并取证：

```
=== 当前被变异的那一行 ===
        let prefix = format!("{d}");
=== 还原 ===
        let prefix = format!("{d}@");
=== cmp vs pristine ===
cmp(pristine, current): identical, exit=0
```

变异 3-6 改在**单条命令内**完成 apply → test → restore → cmp，把可变窗口压到毫秒，
且脚本对每个锚点断言 `count == 1`（锚点不唯一就拒绝改写并立即还原）：

```
restore: cmp IDENTICAL     # M3
restore: cmp IDENTICAL     # M4
restore: cmp IDENTICAL     # M5
restore: cmp IDENTICAL     # M6
=== FINAL STATE ===
cmp(pristine, final): identical
```

最终 pristine 指纹（变异前建立、全流程唯一还原源）：

```
06c7d4bd013d1bc3575a7605ea20458975718a670a833ab2c84b0b3e7a6ba9cc  /tmp/process.rs.pristine
```

 pristine 与 HEAD 生产码的一致性另有 §3.4 的 `cmp /tmp/head_first1425.txt` 与
`verify-prod-untouched.py` RC=0 双重背书。

---

## 6. 结构缺陷：测不到的分支（附行号 / 为何不可测 / 建议的可测性缝）

我没有用假断言或弱断言填这些坑，一律如实列出。

**D1 `list_plugin_executables` 静默丢弃缺执行位的插件（L1016-1024）**
`mode() & 0o111 == 0` → `continue`，**不 warn、不进 errors、不影响返回码**。
症状：部署脚本漏了 `chmod +x`，插件在 WebUI 里凭空消失且日志零线索。
我的测试只能锁「当前会跳过」，**无法锁「用户得不到任何提示」**。
缝：返回 `Vec<(PathBuf, SkipReason)>` 或在此处 `warn!(path, "missing exec bit")`；
改成返回 reason 后本文件可直接断言 reason，无需真起进程。

**D2 前缀匹配不锚定结尾（L1007）**
`name.starts_with("nyanyabot-plugin-")` 无后缀/全名约束 → `.bak`、`.txt`、
裸前缀名都会被当插件返回并 spawn。已用表征测试钉住当前行为。
缝：白名单（`Descriptor.plugin_id` ↔ 文件名映射）或至少要求文件是 ELF/Mach-O。

**D3 `load_dir` 吞掉了 `list_plugin_executables` 的错误路径（L252-254）**
`if !dir.exists() { info!("...skip"); return Ok(()) }` 在 `read_dir` 之前早退，
所以 L996 的 `with_context("read_dir {}")` 错误分支**在生产里只能由 TOCTOU 竞态到达**。
我的 `plugin_executables_missing_dir_reports_the_path` 是直接调函数测到的，
但**生产路径上这条错误实际永远不会浮现** —— 这本身值得记一笔。

**D4 `impl PluginHost` L79-861 = 全文件 55%，无单测缝**
每个方法都要一个已构造的 `PluginHost`，而 `new()`(L80-158) 会 bind gRPC server 端口；
更关键的是绝大部分逻辑的真实语义需要一个**真实子进程**才能观察。
完全无测的具体分支：`discard_unregistered`(L457-466)、`load_dir` 的错误聚合(L374)、
`watch_plugin` 的重启循环(L651-717)、`ensure_awake`(L766-787) 的睡眠-唤醒竞态。
缝：把「**决定加载哪些实例、什么顺序、用什么 sleep 配置**」从 `load_dir`/`load_exec`
里抽成纯函数 `plan_load() -> LoadPlan`（只吃 `&AppConfig` + descs），
执行部分才需要进程。抽出来之后这一大块就能在本文件里表驱动测试。

**D5 `begin_trace` / `end_trace` L184-248 —— 本轮点名的「该做但没做完」**
两者都是 `pub`（可被集成测试触达），但**目前无人断言过它们的 trace 记录/关闭语义**。
证据是 §2.2 那条方法调用统计：我的 `-oE` 模式里明确包含了 `\.begin_trace|\.end_trace`，
而输出中**两者各出现 0 次**（基数：`crates/nyanyabot/tests/` 全部 41 个 `.rs`）。
另有 `StructView refs` 显示两者在**定义文件内**引用数均为 1（=只有定义处，连本文件都没自用）。

**而这不是死代码 —— 恰恰相反，它在生产里被 6 处调用：**

```
crates/nyanyabot/src/dispatch/mod.rs:125  self.host.begin_trace(
crates/nyanyabot/src/dispatch/mod.rs:158  self.host.end_trace(&trace_id, ok, err_msg);
crates/nyanyabot/src/dispatch/mod.rs:263  self.host.begin_trace(
crates/nyanyabot/src/dispatch/mod.rs:323  self.host.end_trace(&trace_id, ok, err_msg);
crates/nyanyabot/src/cron/mod.rs:142      host.begin_trace(
crates/nyanyabot/src/cron/mod.rs:180      host.end_trace(&trace_id, ok, err_msg);
```

即「每一次消息触发和每一次 cron 触发都会写 trace」这条**用户可见行为**
（WebUI 的触发日志页就是它喂出来的）目前**完全靠 e2e 顺路路过，没有任何针对性断言**。
这让 D5 的优先级高于我原先的判断。
我判断它们只需要 `Store`/`Stats`/`TriggerRecorder`，**不需要 gRPC server**，
所以理论上是本文件内可测的 —— 但构造 `PluginHost` 就会 bind 端口，
把它写成 `#[tokio::test]` 需要 `Store::new(tempdir)` + 端口占用，与
`tests/plugin_grpc_subprocess.rs` 的做法重叠。
**我没有做，也没有假装做了。** 缝：让 trace 逻辑退化成自由函数
`record_trigger(&Store, &Stats, Option<&TriggerRecorder>, &TraceRecord)`，
即可纯单测。建议列为第九轮目标。

**D6 `START_TIMEOUT` 硬编码 10s（L35，用于 L592）**
超时分支只能靠**真实等 10 秒**测到 —— `tests/plugin_grpc_subprocess.rs:348` 的注释
自己承认了这点（「temporarily we can't change START_TIMEOUT (10s)」）。
缝：把 duration 变成参数或 cfg 字段。**这里 `#[tokio::test(start_paused = true)]`
+ `tokio::time::advance()` 确实有效**（`tokio::time::timeout` 走的是 tokio 自己的时钟）；
但派单方提醒的 `chrono`/`SystemTime` 不受 `start_paused` 控制这一条我信其成立并
**主动回避了**：我的 3 个 `#[tokio::test]` 全部只喂内存里的 `&[u8]`，
不含任何计时器、sleep 或时钟读取，因此不需要 `start_paused`，也不可能受时钟口径影响。

---

## 7. 我被实跑推翻的假设

派单方要求写这一节。以下每一条都是**我自己的**判断被证据推翻，不是转述协调者的错误。

**A1（推翻得最彻底）我以为 `nyanyabot-plugin-notes.txt` 会被 `list_plugin_executables` 过滤掉。**
我按「它明显不是插件二进制」写上了 `assert_eq!(names_of(&found), vec!["nyanyabot-plugin-echo"])`。
实跑：

```
test pluginhost::process::tests_gaps::plugin_executables_requires_prefix_and_exec_bit ... FAILED
assertion `left == right` failed
  left: ["nyanyabot-plugin-echo", "nyanyabot-plugin-notes.txt"]
 right: ["nyanyabot-plugin-echo"]
```

根因：我把「名字看起来像插件」和实现的真实规则混为一谈了 —— 实现只做
`starts_with("nyanyabot-plugin-")` + 执行位，**没有任何后缀概念**。
我给它 chmod 了 0o755，它就必须被返回。
处理方式：**没有削弱断言**（没有改成 `contains` 或 `!is_empty()`），
而是把这个用例移进 `plugin_executables_prefix_match_is_not_anchored_at_the_end`，
按真实行为断言它**在结果里**，并在注释和 §6-D2 里把它标成缺陷。
讽刺的是我当时已经写了那条表征测试（`.bak` 非锚定），**却在另一个测试里犯了同一类的错** ——
说明「知道规则」和「在每个用例里套用规则」是两件事。

**A2 我以为 `grep -rl "pluginhost::process" tests/` 返回 0 就意味着没有集成覆盖。**
我差点把这条写成交付依据。推翻它的不是数字，是 `pluginhost/mod.rs:3` 的
`mod process;`（私有）+ `:6` 的 `pub use process::PluginHost;`：
测试代码**在语法上不可能**出现那个字面串。
这个 0 是可见性 artifacts，不是覆盖证据。
教训：**Rust 仓库里判断跨文件覆盖，要查「重导出后的名字 + 实际调用的方法」，
并且先看可见性；字面模块路径 grep 的 0 既不能证明有、也不能证明无。**
（协调者三次结论都栽在随手 grep 上，我自己差一点成为第四次。）

**A3 我以为 `value_as_i64` 在仓库里无人测试，正准备给它写一份完整容错矩阵。**
全仓 Grep 推翻：`process.rs:1217`、`onebot/reversews/mod.rs:553`、`dispatch/mod.rs:344`
**存在三份同名实现**，且 `reversews/mod.rs:1216` 已经有一份
`value_as_i64_coercion_matrix`。我把三份实现逐行对比后确认
`process.rs` 与 `reversews` 那份**逐字符相同**（`dispatch` 那份用 `parse_i64_loose`，语义等价）。
结果：**我删掉了这个计划中的测试** —— 在 `process.rs` 里重抄一份容错矩阵就是凑数。
改为只测确实无人看守的 `json_i64`/`json_stringish`（键查找层，语义各自唯一）。
结构问题如实上报：**同一条容错规则有三份副本，只有其中一份有测试**，
任何一份被单独改动都不会被 CI 发现。这是复制粘贴的真实代价，该合并成一个
`pub(crate) fn`，但那是**生产码改动**，超出本轮授权，我没动。

**A4 我自己的工具调用产出了三个假零。**
```
$ grep -rl "$f" crates/nyanyabot/ --include=*.rs | wc -l
zsh:1: no matches found: --include=*.rs
list_plugin_executables -> files=0
```
`files=0` 完全不是「没有引用」—— zsh 把未加引号的 `--include=*.rs` 当 glob 展开，
**no matches 直接失败，grep 根本没运行**。这正是派单条款 8 警告的那类静默失败，
而我是**自己撞上去才发现的**。改用 Grep 工具重做后才拿到真实数字。
同一轮里 `git show $c:crates/...` 在 for 循环里返回 0 行也是同一族问题
（zsh 把 `$c:c...` 当修饰符解析），加引号后 `git show "HEAD:path"` 正常返回 1540 行。
**凡是给出 0 的门槛必须同时给基数** —— 这条我自己先违反了，先记下。

**A5 我以为「追加测试」不会影响删除列。**
事实上有前提：原文件末尾**必须有换行**。若末行无 `\n`，git 会把最后一行记成
`-旧行` / `+旧行`（因为多了一个 `\n`），删除列就不是 0 了。
我先用 `tail -c 1 | xxd` 确认末字节是 `0a` 才敢追加，并把这一步写进 §3.4。
这不是被推翻的假设，是我原本含糊、被这次核对逼成明确的一条。

**A6 关于协调者的告警：变异自检本质上会临时修改生产码。**
我在收到「改完最后一行后不再动 `.rs`」的同时，还要完成派单验收里明文要求的
「临时改生产码常量/边界 + `cmp` 还原」。这两个要求在时间轴上**天然冲突**：
协调者采到的 `format!("{d}")` + 3 条红测试 + `RC=1`，就是 M2/M1 的授权窗口，
不是「改代码迁就测试」—— 原文一直是 `format!("{d}@")`，且 M2 的**预期效果就是让
`deps_ready_does_not_match_bare_prefix_without_at` 变红**（它确实红了，然后我还原了）。
我做的调整：M3-M6 全部改在**单条命令内** apply→test→restore→cmp，
窗口从「跨若干次工具调用」压到毫秒级，且命令**必定以 pristine 退出**。
**建议协调者：只在收到停手信号之后再采样**；否则变异自检无法在被监督的状态下完成。
更彻底的做法是在**独立 worktree** 里跑变异，主 worktree 全程只读 —— 本轮我没这么做，
因为我只有这一个 worktree 的授权。

---

## 8. 我明确没做的事（空手也喊出来）

1. **没 commit、没 push、没建 PR。** 工作树保持脏状态等协调者复跑。
2. **没动 `Cargo.toml`**（§1 有两条口径的取证）。没新增依赖、没动 feature。
3. **没跑 `./scripts/ci-test.sh`**、没跑 workspace 级 `cargo fmt`。
   格式化我用的是 `cargo test` / `cargo clippy` 编译期检查；
   我写的代码遵循 rustfmt 风格但**没有实际跑 rustfmt**（怕顺手改到别人代码），
   协调者若在 CI 里跑 `cargo fmt --check`，本文件的格式问题由我负责修（但需要授权）。
4. **没新建 `.rs`**、没碰 `tests/**`、没碰 `scripts/*.py`、没碰 `crates/xtask`、没碰六个插件 crate。
5. **没改任何可见性、没抽函数、没加 `pub`**（哪怕 D4/D5 的缝明显值得这么做）。
6. **未完成项（真实缺口，不是已做完）：**
   - **D5 `begin_trace`/`end_trace` 的 trace 语义零断言** —— 本轮最有价值的下一块，我判断
     在本文件内可测（不需要子进程），但需要先确认能否避开 `PluginHost::new` 的端口 bind。
     我**没有尝试**，因为我判断它会引入需要 bind 端口/需要 tokio runtime 的不确定性，
     而当时协调者正在采样等停手信号 —— **这是我主动收的口，不是技术不可行**。
   - `instance_ids_for` 仍有未测分支：`seen` 去重在 `plugins` 与 `plugin_controls`
     **同时**含同一个 `base@x` 键时的行为（既有测 `instance_ids_multi_from_controls` 恰好
     只让 `@a` 出现在 controls、`@b` 出现在 plugins，**没有构造重复键**）。这条我**没写**。
   - `is_onebot_only_plugin` 的名单只有一项，名单语义（何时该新增条目）无法用断言表达。
   - D1 的「静默无提示」只能等生产码加 `warn!` 后才能测。

---

## 9. 停手信号

本节写完后我不再改动任何 `.rs`。最终指纹与 numstat 由单独的消息给出，
以便协调者据此重新独立复跑 `cargo test -p nyanyabot --lib` /
`clippy --all-targets -D warnings` / `verify-prod-untouched.py` / `git diff --numstat`。

**注意：本报告是 `.md`，写完它不会改变 `process.rs` 的指纹。**

---

## 10. 追加：协调者在我收尾期间提交了，导致 `verify-prod-untouched.py` 变成**假绿**

我在给出停手指纹后跑最后一轮确认时，`verify-prod-untouched.py` 的输出从

```
OK: 已核对 1 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与 HEAD 逐字节一致
```

变成了

```
OK: 已核对 0 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与 HEAD 逐字节一致
```

**RC 仍是 0，但基数从 1 掉到 0 —— 这是一个无意义的绿灯。**

### 原因（不是我 commit 的）

`reflog` 与 `git log` 显示协调者在此期间提交了本次交付：

```
792bd53 HEAD@{0}: commit: test(host): pluginhost/process.rs 补 28 个测试，锁住私有 helper 的真实故障
f68c32e HEAD@{1}: commit: test(plugins): 六个插件 crate 补 96 个测试 …
```

`scripts/verify-prod-untouched.py:22` 的取文件方式是

```python
["git", "-C", REPO, "diff", "--name-only", "--", "*/src/*", "src/*"]
```

即 **工作树 vs 索引/HEAD** 的差异。提交之后工作树干净 → 匹配 0 个文件 →
脚本一个都没比对就报了 OK。

**我全程没有执行任何 git 写操作**（不 commit / 不 add / 不 stash），
这条约束我遵守了；提交是协调者的动作，不是我的越界。

### 复跑时必须用的正确基线

提交之后，任何「和 HEAD 比」的口径都会退化成自我比对。必须显式用**提交前的基线 `f68c32e`**：

```
$ git diff --numstat f68c32e 792bd53 -- crates/nyanyabot/src/pluginhost/process.rs
477	0	crates/nyanyabot/src/pluginhost/process.rs

$ git show --stat 792bd53
 .agents/docs/testing-round-8-pluginhost-process.md | 484 +++++++++++++++++++++
 crates/nyanyabot/src/pluginhost/process.rs         | 477 ++++++++++++++++++++
 2 files changed, 961 insertions(+)        ← 961 insertions，0 deletions

$ git show "f68c32e:crates/nyanyabot/src/pluginhost/process.rs" | head -1425 > /tmp/base1425.txt
$ head -1425 crates/nyanyabot/src/pluginhost/process.rs > /tmp/now1425.txt
$ cmp /tmp/base1425.txt /tmp/now1425.txt
OK: 相对 f68c32e，原 1425 行仍逐字节一致
```

`792bd53` 的 commit 本身也印证了删除列为 0：**`2 files changed, 961 insertions(+)`，
没有一个 `deletions` 字样**。

### 给工具的一条建议（我**没有**改脚本，只是提出）

`verify-prod-untouched.py` 在「匹配到 0 个改动 src 文件」时应该**显式区分两种情况**：
真的没改动，还是改动已经被提交进 HEAD 了。后者应报 `SKIP/NA` 而不是 `OK`，
否则「已经提交」会让这道门槛静默失效 —— 和本仓库已经修过的
`9f61878`（孤儿检查器被传非 crate 根时不再判 OK）是**同一类假绿**。
这条值得进协调者那份「门槛必须带基数」的清单。

### 本次追加的影响范围

本节只改了 **`.md`**（本报告）。`process.rs` 未被触碰，指纹仍是

```
06c7d4bd013d1bc3575a7605ea20458975718a670a833ab2c84b0b3e7a6ba9cc
```

与变异前的 pristine 备份逐字节相同（`cmp` 见 §5），也与协调者提交进 `792bd53` 的版本相同。
