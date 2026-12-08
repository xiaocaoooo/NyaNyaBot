# CI 完整测试体系（scripts/ci-test.sh + GitHub Actions）

> 状态：main 分支 CI 全绿（PR #17 + #18 合并后验证，run `0207bd4` success）。
> 本文记录脚本用法、workflow 的三 checkout 设计，以及首跑排错全记录——
> 新增 path 依赖或集成测试时必读。

## 一、scripts/ci-test.sh

**位置**：NyaNyaBot 仓库 `scripts/ci-test.sh`（可执行）。
**定位**：本地 / CI 通用的完整测试入口，四层半门槛（含 3.5 层黑盒 E2E）依次执行，任一失败即退出（`set -euo pipefail`）。

```
[1/4] cargo fmt --check                          格式门槛
[2/4] cargo clippy --workspace --all-targets -- -D warnings   零告警门槛
[3/4] 宿主 cargo test --workspace -- --skip scenario_    282 个测试
      单元 + 13 个集成测试二进制（tests/*.rs 各成一个 bin，排除 e2e_full 的 25 场景）：
      connect_realnet_e2e / connect_ws_e2e / fake_onebot_e2e /
      onebot_transports_e2e / reverse_ws_e2e / plugin_grpc_subprocess（真子进程）/
      host_smoke / host_service_auth / web_rest_api / web_auth_redirect /
      web_plugins_api / config_access / postgres_logs（连不上自动 skip）
[3.5/4] 生产环境黑盒 E2E（tests/e2e_full，25 场景串行）
      真实进程全链路：宿主+Connect+4 插件二进制+FakeIM 模拟器。
      预热构建 5 个二进制（场景内冷编译会阻塞 runtime）；--test-threads=1 串行
      （并发拉 25 份进程，2 核 runner 资源耗尽）；Connect 缺失时 --skip 两个
      依赖 Connect 二进制的场景（其余 23 个照常跑）。详见 e2e-production.md
[4/4] Connect cargo test                         169 个测试
      单元 166 + dual_process_e2e（3个，双真进程握手）
```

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
