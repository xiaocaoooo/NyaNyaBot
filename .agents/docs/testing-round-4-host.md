# 宿主补测第四轮（round 3，进行中）

工作目录：`NyaNyaBot-wt`（worktree，分支 `review-fixes`）
Connect 侧：`../NyanyaBotConnect`（**不是 git 仓库**，靠快照比对）
范围：**只加 `#[cfg(test)]` 测试代码，零生产码改动**；所有变更先过目再 push。

> 本文档是**实时交接**用，收口前状态以本文为准、数字仍在变。
> 上一轮记录见 `testing-round-3.md`（615 那一轮）。

## 1. 当前状态

| 侧 | 基线 | 当前 | 状态 |
| --- | --- | --- | --- |
| 宿主 `nyanyabot --lib` | 615 | **735**（+120） | 8/8 目标文件写完，子代理 `host-tests-r4` 自验中 |
| Connect `--lib` | 455 | **530** | **已完全收口**（fmt/clippy/test/零生产改动/宿主牵连编译 全部复跑过） |

宿主本轮覆盖的 8 个文件（基线 → 现在）：

| 文件 | 基线 | 现在 |
| --- | --- | --- |
| `onebot/reversews/mod.rs` | 10 | 33（另新建 `reversews/socket_tests.rs`，9 测，已 `#[cfg(test)] mod socket_tests;` 登记） |
| `reaction/mod.rs` | 6 | 29 |
| `protocol/milky/response.rs` | 10 | 21 |
| `protocol/satori/response.rs` | 11 | 26 |
| `protocol/milky/mod.rs` | 8 | 17 |
| `onebot/transport.rs` | 11 | 22 |
| `protocol/connect/mod.rs` | 8 | 20 |
| `app.rs` | 10 | 17 |

### ⚠ 计数口径（本轮踩到，务必照抄正确模式）

数测试注解时**千万不要写** `'#\[tokio::test\]'` —— 它要求紧跟 `]`，会**静默漏掉**
`#[tokio::test(start_paused = true)]` 这种带参形式。本轮宿主有 **13** 处带参形式，
导致我一路报出的进度值系统性偏低（曾报 722，真值 735）。

```bash
# 正确：不要求 ]
grep -rc '#\[test\]\|#\[tokio::test' crates/nyanyabot/src --include='*.rs' | awk -F: '{s+=$2} END{print s}'
```

已用**三个独立口径**对齐：`grep`（正确模式）735 = `python` 正则复核 735；
基线 615 在两种模式下**同值**（第二轮收口时宿主 src 尚无带参 `tokio::test`，
`start_paused` 是本轮才引入的），故 615 这个基线本身没问题，错的是「现在」值。
**最终数字以 `cargo test --lib` 输出的 `test result` 为准**，grep 只用于过程中的进度估计。


Connect 本轮覆盖：`config.rs`、`bridge/*`、`downstream/onebot_multi.rs` 等（详见
`NyanyaBotConnect/.agents/docs/testing-round-4-connect.md`）。

## 2. 收口怎么跑（**接手人照这个执行**）

```bash
bash /tmp/converge3.sh          # 9 项判据，每项显式打印退出码
```

若 `/tmp` 已被清，逐项手跑（顺序即判据）：

```bash
cargo fmt --all -- --check
cargo clippy -p nyanyabot --all-targets --quiet     # 必须 --all-targets
cargo test -p nyanyabot --lib --quiet
python3 scripts/verify-prod-untouched.py "$PWD"      # 零生产改动（已落库）
python3 scripts/check-orphan-rs.py crates/nyanyabot crates/nyanyabot-plugin-e2efull ../NyanyaBotConnect \
        --allow src/downstream/satori_translate.rs   # 第 0 层孤儿机检
# Connect 侧（**无需 cd、无参即可**——快照与当前目录的默认路径已写死在脚本里，
# 从宿主工作区直接跑也一样；实测 RC=0）
python3 scripts/verify-snapshot-untouched.py         # 对照 /tmp/nny-connect-pristine 快照
bash scripts/ci-test.sh                              # 全 4 层
# 收口后再清缓存（清早了会逼重编）
cargo clean && rm -rf target
```

## 3. 两个验证器（本轮从 /tmp 落库，防交接丢失）

- `scripts/verify-prod-untouched.py`：对**git 仓库**，剥离 `#[cfg(test)]` 后与 HEAD **逐字节**比对。
  只比 `src/**`（`tests/**` 本身就是测试目标，纳入是范畴错误）。
- `scripts/verify-snapshot-untouched.py`：对**非 git 的 Connect**，对照快照做同样的剥离比对。
  **两个参数都是仓库根**，脚本内部自己拼 `src/`；错误路径是**响亮失败**，不会静默放行。

**已知盲区（必须人工补一步）**：宿主版只比 `git diff`，**看不见新增的未跟踪文件**。
收口前务必跑：

```bash
git ls-files --others --exclude-standard -- 'crates/*/src/*.rs'
```

逐个确认是纯测试文件（判据：顶层 `pub` 条目数为 0）。本轮唯一命中
`onebot/reversews/socket_tests.rs` 已核验：顶层 `pub` 0 个、9 测、仅经 `#[cfg(test)] mod` 挂载。

## 4. 本轮 CI 侧落地

| 提交 | 内容 |
| --- | --- |
| `f1257a2` | 孤儿 `.rs` 机检接为 `ci-test.sh` 第 0 层 |
| `c6cf412` | 3.5 层 **e2e 残留进程净增门禁**：跑前后各数一次 `ppid==1` 的 nyanyabot 进程，净增 > 0 即 fail；`E2E_LEAK_GATE=0` 可临时关闭 |
| `0fe2037` | **修场景计数少算**：旧口径只 grep `main.rs` 得 28，真值 30（场景同时定义在 `scenario_*.rs`）；改为按目录统计 |
| `4dc4803` | `[dev-dependencies] tokio` 补 `features = ["test-util"]`（`full` **不含**它，否则 `start_paused` 编译失败） |

残留计数的两条硬口径：**只取差值**（本机有 1800+ 历史孤儿，绝对值无信号）；
**只能按 `ppid==1` + comm 数**（插件 `argv[0]` 是相对路径 `plugins/...`，
`grep target/debug/nyanyabot` 会**结构性扫不到插件**，本仓库曾因此误报「零残留」）。

## 5. 断言纪律（本轮强化）

- 禁止 `assert!(x.is_ok())` / `is_empty()` 这类弱断言，除非该谓词恰是精确后件。
- `is_err()` 必须回答「**错在哪**」：三态错误（如 `TryRecvError::Empty/Disconnected/Closed`）
  必须写成 `matches!(…, Err(TryRecvError::Closed))`。
- **新建 `.rs` 必须被 `mod` 声明**，否则完全不参与编译（第 0 层已机检）。
- **「禁止固定 sleep」的准确边界**：禁的是「**断言之前** sleep 固定时长然后赌副作用已发生」；
  **允许且推荐**在 `start_paused` 下让**被 spawn 的参与者**按虚拟时间推进、再用条件等待收敛。
  范例见 `reversews/mod.rs` 的
  `call_with_bot_waits_out_the_identify_window_instead_of_failing_fast`（复刻 PR #22 的
  `identified` 竞态事故）。措辞不含这个边界会把好代码一起禁掉。
- 基于 `SystemTime` 的分支**不可**虚拟时间化，别硬凑 `start_paused`。

## 6. 待用户决策（均未擅自修改）

1. 登录后 `GET /api/config` 回显**明文 webui 密码**（已行为锁定 + 更正文档假断言 `37799dc`）
2. Connect `https →` 明文 `ws://` **静默降级**（推荐方案：与同 struct 的 `http_post` 口径一致直接拒绝）
3. 删除 Connect 死文件 `src/downstream/satori_translate.rs`（200 行、不参与编译；删时同步移除 allowlist 条目）
4. `key_id_bytes` 多字节 UTF-8 下 **panic**（`config.rs:82-95`，字节长度闸门 + 字节下标切片）
5. `webui.rs` spawn 在 bind **之前**返回 Ok ⇒ 端口被占仍报「启动成功」
6. 状态行不可解析时合成 `retcode: 0`（fail-open 误判）

## 7. 我这几轮反复踩的坑（元教训）

**报警出现先质疑工具，再质疑人。** 已四次遇到「计数/工具说谎而结论看似合理」：
分块正则双倍误切、管道取错退出码、mtime 字符串排序、把测试模块的 `///` 注释误判成生产码改动。
任何计数在引用前必须能被**另一个独立口径**复现——单一口径自洽不等于正确。

## 8. 收口完成（最终数据）

`bash scripts/ci-test.sh` 端到端 **`REAL_EXIT=0`**（退出码先落盘再看，不用管道）：

```
e2e_full 全部通过：28 个场景
e2e 残留进程检查：跑前 1826 → 跑后 1826（净增 0）
── [4/4] Connect … 全部通过：533 个测试
总结：宿主 897 + Connect 533 = 1430 个测试全部通过
```

口径对照（都对，范围不同，别混用）：

| 数 | 含义 |
| --- | --- |
| **735** | `cargo test -p nyanyabot --lib` |
| **893** | `cargo test -p nyanyabot --tests`（lib + 该包 21 个集成目标，含 e2e 28） |
| **869** | ci 第 3 层 `--workspace` 且 `--skip scenario_`（= 865 + 其它 workspace 成员 4） |
| **897** | 869 + 3.5 层 e2e 28 |
| **533** | Connect：lib 530 + 其余 3 |
| **1430** | 897 + 533 |

`897 − 893 = 4` 已用算术闭环核实来源：**nyanyabot 之外的 workspace 成员**（插件 crate /
xtask 自带测试），**不是** doc-test。我最初想当然说「差的是 4 个 doc-test」，证据不足，
已改为可复现的分解式。

### 收口阶段抓到的最后一个真缺陷（已修，提交 `ab07e5a`）
`ci-test.sh` 在 e2e 全绿之后**中断**，第 4 层 Connect 静默未执行：

```
scripts/ci-test.sh: line 202: ORPHANS_AFTER<乱码>: unbound variable
```

根因是 **macOS 自带 bash 3.2** 解析 `$NAME` 时，若紧跟**多字节字符**（这里是全角「（」）
会把该字符首字节吞进变量名，配合 `set -u` 直接中断。实测 `） ， ： 、 」` 全部 rc=127，
`${NAME}` 形式正常。

已做：① 全量扫描并把 **6 处**隐患改为花括号（其中 5 处是既有代码，且**全部位于失败路径的
报错语句**——最需要它说话时自己先崩，会把真实故障整个盖掉）；② 新增
`scripts/check-bash-multibyte.py` 接入第 0 层，双向金丝雀验证（真实脚本 0 / 注入坏样例 1 /
注释不误报 0）。

**另一条操作教训**：`cmd | tail` 的 `$?` 是 `tail` 的。本会话已两次被它坑，这次正是它把
「脚本中断」显示成「跑完且成功」。取真退出码必须 `cmd > log 2>&1; echo $?` 或用 `PIPESTATUS`。

### 门禁自身的一个已知盲区（不要高估它）
残留进程门禁只统计 `ppid == 1`。实测本机 nyanyabot 相关进程共 **1836** 个，其中
`ppid == 1` 为 **1826**，**另有 10 个仍挂在某个活父进程下**（`plugins/nyanyabot-plugin-e2efull`，
存活 5～35 小时）。这些**门禁看不到**。它们来自历史会话遗留（父进程是长期存活的终端/会话），
不是本轮 e2e 泄漏——本轮判据是**差值**，跑前后都是 1826，净增 0 仍然成立。
若要覆盖这类"未 reparent 的滞留进程"，需要按进程年龄 + 命令行特征另做统计，
见 `scripts/check-orphan-procs.sh`。

### 缓存清理
`cargo clean`：宿主 worktree **5.5 GiB** + Connect **656.9 MiB**，合计回收 **6.15 GiB**
（可用 15 Gi → 21 Gi）。代价是下次构建需全量重编（约 10 分钟），所以只在收口后做。

## 9. 收口之后又落地的两项 CI 门禁（提交 `5d5f682` / `71b4df7`）

**Connect 覆盖死角**：Connect 是宿主 path 依赖但**不是 workspace member**，宿主第 2 层的
`clippy --workspace --all-targets` 与 `cargo fmt --check` 都盖不到它（本轮实测其上有 8 个
clippy error 不会被任何门槛拦下）。已在第 4 层补 `[4a] fmt --check` → `[4b] clippy --lib
--tests -D warnings` → `[4c] test`；`cargo clean` 后冷跑实测 `FMT_EXIT=0` / `CLIPPY_EXIT=0`。
**`.github/workflows/ci.yml` 无需改动**（已 checkout Connect 且带 `CONNECT_DIR` 调本脚本）。

**「禁止 workspace 级 cargo fmt」机检**：判断结论是**从格式状态分辨是死路** —— 仓库本身
`cargo fmt --all --check` 全绿（0 处差异），跑过 fmt 不留任何异常。改用 diff 口径：
`.rs` 文件的改动若在 `git diff -w --ignore-blank-lines` 下**完全消失**，即为纯格式化。
`scripts/check-fmt-only-churn.sh` 按此判定并接入第 0 层；有意的大格式化必须用
`FMT_CHURN_OK="<文件>"` 显式豁免，使「顺手格式化」从此要留记录。

两点不要误解：
- 第 0 层在**没有基线引用**时会 `log` 明确跳过，不是静默通过；PR 场景设 `CI_BASE_REF` 或
  `GITHUB_BASE_REF` 才生效。
- 该机检**有已知盲区**：rustfmt 的 item 重排类改动在 `-w` 下仍存在，抓不到。

四路验证记录：真实工作区 rc=0 / 注入纯缩进 rc=1（抓到）/ 有实质改动 rc=0（不误报）/
第 0 层三条分支（跳过、生效、绿）均符合预期。金丝雀一律建在 `/tmp` 临时仓，未在真实
工作区注入任何假改动。
