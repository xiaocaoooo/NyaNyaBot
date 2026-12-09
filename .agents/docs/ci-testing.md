# CI 完整测试体系（scripts/ci-test.sh + GitHub Actions）

> 状态：main 分支 CI 全绿（PR #17 + #18 合并后验证，run `0207bd4` success）。
> 本文记录脚本用法、workflow 的三 checkout 设计，以及首跑排错全记录——
> 新增 path 依赖或集成测试时必读。

## 一、scripts/ci-test.sh

**位置**：NyaNyaBot 仓库 `scripts/ci-test.sh`（可执行）。
**定位**：本地 / CI 通用的完整测试入口，五层半门槛（第 0 层静态结构 + 1~4 层，含 3.5 层黑盒 E2E）依次执行，任一失败即退出（`set -euo pipefail`）。

> **本文中的测试数量是「某次实测快照」，会随补测增长而过期。**
> 已知历史：第 3 层曾写 282、第 3.5 层曾写 19 又写 25、第 4 层曾写 169——三次都过期了。
>
> **e2e 场景数的口径已两次变更，现行口径是 `cargo test --test e2e_full -- --list`**，
> 不要再改回 grep。中间那段弯路必须留着，否则下一个人还会这么干：
> ① 只 grep `main.rs` 的 `^async fn scenario_` → 28（**碰巧对**）；
> ② 我“修正”为全目录数函数名 → **30**（多算 `scenario_*.rs` 里两个**无 `#[tokio::test]`
>    的内部 helper**：`scenario_reversews_pump` / `scenario_body`，`main.rs` 不调用它们）；
> ③ 再“修正”为数测试注解 → **29**（多算 `rig.rs:28` **文档注释里**那句
>    「专用于 main.rs 的 `#[tokio::test]` 入口」——而那句话的内容正是在提醒别误判）；
> ④ `--list` → **28**，与 `test result: ok. 28 passed` 逐一对齐。
> 教训：**「看起来在现场计算」的计数最容易骗人**，因为它形式上是对的。凡计数须能被第二个
> 独立口径复现，且以 `cargo test` 的 `test result` 为最终权威。
> 要写死数字就必须同时写清是哪一天、哪个提交。
> 计数快照：2026-12-09，提交 `ae8059a` 之后（宿主 lib 735 / Connect lib 530 /
> ci-test 总结 1430 = 宿主 897 + Connect 533；e2e 场景 28）。

```
[0/4] 孤儿 .rs 检测（scripts/check-orphan-rs.py）      结构门槛
      找出「存在但未被任何 mod 声明引用」的 .rs —— 这类文件**完全不参与编译**：
      其中的 #[test] 永不执行、编译器一行都不检查、cargo test 统计里也看不见。
      本会话已三次踩到（宿主 1892 行 satori 死副本 / Connect downstream/satori_translate.rs
      200 行 / 新建 e2e 夹具 rig.rs 忘加 `mod rig;`），故立此门槛。
      已知死文件用 --allow 显式登记（不是默默放过：给它加声明或删文件都要跟着改这里）。
      按 **crate 根**语义解析：src/lib.rs|main.rs 与 tests/*.rs、tests/*/main.rs、
      benches/、examples/ 都是独立编译入口——后者每个文件都是 cargo 自动发现的
      crate 根，**绝不能**当孤儿（初版就是在这里误报过 36 个集成测试）。
      另有两项第 0 层附加检查（本会话真实踩坑后新增）：
      · scripts/check-bash-multibyte.py —— 拦「shell 变量未加花括号且紧跟全角字符」。
        macOS 自带 bash 3.2 会把该字符首字节吞进变量名，配 `set -u` 直接中断脚本；
        线上症状是 e2e 全绿后脚本静默退出、**第 4 层根本没跑**。实测 ） ， ： 、 」
        全部 rc=127，`${VAR}` 形式正常。**这类写法多发于失败路径的报错语句**——最需要
        它说话时自己先崩，会把真实故障整个盖掉。
      · scripts/check-fmt-only-churn.sh —— 拦「顺手跑 workspace 级 cargo fmt 重排他人代码」。
        仓库本身 fmt-clean，跑过 fmt **不留格式异常**、从状态无法分辨；改用 diff 口径：
        在 `git diff -w --ignore-blank-lines` 下**完全消失**的 .rs 即纯格式化改动。
        **需要基线引用**（`CI_BASE_REF` / `GITHUB_BASE_REF`）；没有时脚本明确 log 跳过，
        不是静默通过。已知盲区：rustfmt 的 item 重排在 `-w` 下仍存在，抓不到。
        退出码语义（接进 `set -euo pipefail` 的脚本时必须区分，否则门禁会变噪声）：
        `0` 通过 / `1` 真发现顺手格式化（fail）/ `2` 基线 ref 解析不了（跳过并提示）。
        ⚠ GitHub 上 `actions/checkout@v4` 默认 `fetch-depth: 1` 是浅克隆，PR 的 base ref
        常常取不到 ⇒ 该检查会以 `2` 跳过。要让它在 CI 真生效，需把 `fetch-depth` 设为 `0`
        （本会话没有擅自改 workflow，留给用户决定）。
        有意的大格式化必须用 `FMT_CHURN_OK="<文件>"` 显式豁免 ⇒ 让顺手格式化留下记录。
[1/4] cargo fmt --check                          格式门槛
[2/4] cargo clippy --workspace --all-targets -- -D warnings   零告警门槛
[3/4] 宿主 cargo test --workspace -- --skip scenario_
      单元 + 13 个集成测试二进制（tests/*.rs 各成一个 bin，排除 e2e_full 的场景）：
      connect_realnet_e2e / connect_ws_e2e / fake_onebot_e2e /
      onebot_transports_e2e / reverse_ws_e2e / plugin_grpc_subprocess（真子进程）/
      host_smoke / host_service_auth / web_rest_api / web_auth_redirect /
      web_plugins_api / config_access / postgres_logs（连不上自动 skip）
      另有协议语义与配置语义的隔离集成测试：protocol_semantics /
      command_reaction_and_template / onebot_wire_shape / config_semantics /
      json_float_gotcha
[3.5/4] 生产环境黑盒 E2E（tests/e2e_full，场景数用 `cargo test --test e2e_full -- --list`
      现场取，唯一权威口径；串行）
      真实进程全链路：宿主+Connect+4 插件二进制+FakeIM 模拟器。
      预热构建 5 个二进制（场景内冷编译会阻塞 runtime）；--test-threads=1 串行
      （并发拉起等量于场景数的宿主+插件进程，2 核 runner 资源耗尽）；Connect 缺失时
      --skip 两个依赖 Connect 二进制的场景（其余照常跑）。详见 e2e-production.md
      计数为 0 时脚本直接 fail：要么测试文件丢失，要么 --list 输出格式变了让计数失效。
      **残留进程门槛**：跑前后各数一次 `ppid==1` 的 nyanyabot 进程，**净增 > 0 即 fail**
      （`E2E_LEAK_GATE=0` 可临时关闭排查）。两条硬口径：只取**差值**（本机有 1800+ 历史
      孤儿，绝对值毫无信号）；只能按 `ppid==1` + comm 数（插件 argv[0] 是相对路径
      `plugins/...`，`grep target/debug/nyanyabot` 会**结构性扫不到插件**，曾因此误报
      「零残留」）。**已知盲区**：仍挂在活父进程下的滞留进程不在口径内（实测本机有 10 个
      存活 5~35 小时的历史遗留），所以「净增 0」不等于「系统里没有滞留进程」。
[4/4] Connect 侧门槛（**已并入脚本**，不再是人工步骤）
      [4a] cargo fmt --check
      [4b] cargo clippy --all-targets -- -D warnings
      [4c] cargo test                      单元 + bins + dual_process_e2e（双真进程握手）
      ⚠ 第 1、2 层**盖不到 Connect**：它不是宿主 workspace 的 member，只是 path 依赖，
      所以 `--workspace` 的 fmt/clippy 都不含它——这就是 [4a]/[4b] 必须存在的原因
      （本会话就是这样才发现并清零了 Connect 的 8 个 clippy error）。
      [4b] 用 `--all-targets` 而非 `--lib --tests`：后者**漏掉 [[bin]]**，会放过
      `src/main.rs`（286 行）的 lint。同理别再说「[[bin]] 结构上盖不到」——实测
      `cargo test --bins` 可跑、`[4c]` 无过滤 `cargo test` 本就跑 bins，那是
      **可达但未测**，不是不可测（我这个错误排除理由错记了两轮）。
      另：宿主把 Connect 当 path 依赖 ⇒ Connect 一个未闭合引号会让**宿主**的
      cargo check 立刻全红。改 Connect 时必须「一个文件一次编辑、写完立刻编译」。
```

### Connect「只加测试、没碰生产码」怎么验证

Connect **不是 git 仓库**，没法用 `git diff` 区分「只加了 `#[cfg(test)]`」和
「顺手改了生产逻辑」。做法是先留一份纯净快照，再用
`/tmp/verify_connect_prod_untouched.py`（逻辑同款：剥离 `#[cfg(test)]` 属性及其后
平衡大括号块，只比剩下的生产区）三级判定：

- 严格逐字节一致 —— 完全没动（理想）
- 仅尾部空白/空行差异 —— 单文件 `rustfmt` 规范 EOF 空行所致，可接受但会显式列出
- 其余任何差异 —— 视为生产改动，打 unified diff 并非零退出

宿主侧对应 `/tmp/verify_prod_untouched.py`（比对 HEAD）。两条脚本都应在收口时 `EXIT=0`。

### 本地用法

```bash
./scripts/ci-test.sh
# 自定义 Connect 位置（默认：宿主仓库的兄弟目录 NyaNyaBotConnect）
CONNECT_DIR=/path/to/NyaNyaBotConnect ./scripts/ci-test.sh
```

- **cargo 探测**：脚本依次找 `CARGO_BIN` 环境变量 → PATH → `/opt/homebrew/bin/cargo` →
  `zsh -l -c 'command -v cargo'`。本地 macOS（cargo 在 homebrew 且需登录 shell）与
  CI ubuntu（cargo 在 PATH）都能直接跑。
- **Connect 缺失时**：找不到会打警告并跳过第 4 层；3.5 层只 `--skip` 依赖 Connect 二进制的
  `scenario_connect_noise_full_chain` / `scenario_lifecycle_heartbeat_timeout` 两个场景，
  其余 23 个黑盒场景照常跑，不阻塞前三层。
- **postgres_logs**：凭 `NYANYABOT_TEST_DATABASE_URI`（缺省
  `postgres://amiabot:amiabot_password@127.0.0.1:5432/amiabot`）；连不上自动 skip，
  CI 起 Postgres 服务后即真跑。

## 二、workflow：三 checkout 设计

**位置**：`.github/workflows/ci.yml`。push / PR 到 main 触发。

### 为什么需要三个 checkout

宿主有两个 path 依赖指向**仓库外**的本地目录（开发目录布局
`amiahana-milky/{NyaNyaBot-wt, NyaNyaBotConnect, nyanyabot-proto}`）：

| 依赖 | 声明处 | 原始路径 | 本地语义 |
|---|---|---|---|
| `nyanyabot-connect` | `crates/nyanyabot/Cargo.toml` | `../../../NyaNyaBotConnect` | crates/nyanyabot 上三级 → 兄弟目录 |
| `nyanyabot-proto` | 根 `Cargo.toml`（workspace deps）| `../nyanyabot-proto` | 仓库根上一级 → 兄弟目录 |

CI 布局下三个仓库都 checkout 到 workspace 内（`./NyaNyaBotConnect`、`./nyanyabot-proto`），
因此需要 sed 重接线：

```bash
sed -i 's|path = "../../../NyaNyaBotConnect"|path = "../../NyaNyaBotConnect"|' crates/nyanyabot/Cargo.toml
sed -i 's|path = "../nyanyabot-proto"|path = "nyanyabot-proto"|' Cargo.toml
```

> ⚠️ **相对路径语义易错**：path 依赖相对**声明它的 Cargo.toml 所在目录**解析。
> `crates/nyanyabot` 到仓库根要上两级（`../../`），不是一级。首跑就栽在这里。

### 其余步骤

- `dtolnay/rust-toolchain@stable`（含 rustfmt + clippy）
- `Swatinem/rust-cache@v2`，`workspaces` 列**三个** workspace：`.` / `NyaNyaBotConnect` / `nyanyabot-proto`
- Postgres 服务（`ikalnycky/action-setup-postgres@v5` + `continue-on-error`）+
  `NYANYABOT_TEST_DATABASE_URI` 环境变量
- 失败时上传 `target/debug/deps/*.log` artifact

## 三、排错记录（2026-12-05，首跑 4 失败 → 修复 → 全绿）

| 轮次 | 失败现象 | 根因 | 修复 |
|---|---|---|---|
| 1 | `cargo metadata` 101：找不到 `crates/nyanyabot` 之外的 Connect | sed 重接线写成根相对 `NyaNyaBotConnect`，从 crates/nyanyabot 解析不存在 | 改 `../../NyaNyaBotConnect`（上两级） |
| 2 | 同样 101，但指向 `/home/runner/work/NyaNyaBot/nyanyabot-proto` | **漏了第二个仓库外依赖** nyanyabot-proto（workspace 根声明） | 加第三个 checkout + 第二条 sed |
| 3 | `cargo fmt --check` 报 Connect `bridge.rs` diff | 宿主侧 fmt 欠账已在 PR #17 清过，但 **Connect 仓库从没跑过 fmt**（历史上只跑 clippy） | Connect `cargo fmt` 后经 /tmp/nnbc_push 中转推送 |
| 4 | fmt 报 `dual_process_e2e.rs` diff | 同上，Connect tests/ 目录同样欠账 | 同上 |

### 沉淀的经验

1. **path 依赖 grep 清单**：改 CI 前先 `grep -rn 'path = "' **/Cargo.toml | grep -v main.rs`
   一次找全，不要靠 CI 报错逐个发现。
2. **Connect 推送中转仓的坑**：本地 `NyaNyaBotConnect` 目录**不是 git 仓**，推送经
   `/tmp/nnbc_push` 克隆中转。`cargo fmt` 改了 `tests/` 后，如果 cp 只带 `src/` 会静默漏掉
   ——本轮靠 md5 对比当场抓回。**每次推送前 `diff -rq` 核对 src/ 与 tests/ 两侧**。
3. **新 workflow 注册延迟**：PR 首次创建后 `on: push`（限 main）不会在 feature 分支触发；
   workflow 注册表也有分钟级延迟。验证 workflow 本身最快路径是合并后看 main 的 run。

## 四、与既有文档的关系

- 测试覆盖明细（每个测试测什么）：见 `doc-test-matrix.md`
- Connect 协议细节：`connect-protocol.md` / `connect-implementation.md`
- 历史决策：`decision-log.md`
