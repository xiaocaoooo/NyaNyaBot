# 第五轮（宿主侧称 round-5）铺量收口状态

工作目录 `NyaNyaBot-wt`（分支 `review-fixes`）＋ `../NyanyaBotConnect`（**非 git 仓库**，靠快照校验）。
约束：**零生产码改动**、**不 commit 前须用户过目**、**不 push**。

> 本文只记**我已独立复核过**的事实；两路未交卷的部分明确标「未收口」，不填估计值。
> 上一轮记录见 `testing-round-4-host.md`（宿主 lib 615→735 那一轮）。

## 1. 基线与当前实测

| 侧 | 基线 | 当前实测 | 状态 |
| --- | --- | --- | --- |
| 宿主 `--lib` | 735 | **801** | `host-tests-r5` 收尾中 |
| 宿主 e2e 场景 | 28 | **34 入口** | `e2e-tests-r5` 收尾中 |
| Connect `--lib` / `--bins` | 530 / 0 | **530 / 21** | **已闭环并经我复核** |

计数纪律：**唯一权威是 `cargo test` 的 `test result`**；场景数用
`cargo test -p nyanyabot --test e2e_full -- --list | grep -c ': test$'`。
`grep` 只用于过程估计（本轮之前我因 grep 连错 6 次，见 `testing-round-4-host.md`）。

## 2. Connect 一路（已闭环）

- 交付：`src/main.rs` 286 → 848 行，新增 `#[cfg(test)] mod tests`（起 L289），**21 条测试**
  全部围绕 `build_downstream`；四口径一致（`test result` / `--list` / `grep` / 快照差值）
- 我的复核：用**修好正则后**的 `scripts/verify-snapshot-untouched.py` 实跑得 `530 → 551`、
  `VERDICT: OK`（RC=0）；并读码确认其最强断言的承重前提 —— `strip_prefix` 在
  `downstream/onebot_multi.rs:232-233`、`TcpStream::connect` 在 `:250`，
  故 `https` 基址调用是**零 socket 的纯字符串失败**，该断言成立
- 证据强度：本轮首次出现**变异验证** —— 16 个回归逐个注入→跑→还原（sha256 复核），
  **16/16 命中**，21 条测试每条都有属它的红；重现原缺陷的那个变异**只打红一条**
- 报告：`NyanyaBotConnect/.agents/docs/testing-round-5-main.md`
- 纪律：未 commit / 未 push / 未加依赖 / 未跑 workspace `cargo fmt` / 未碰孤儿死文件

## 3. 本轮新增或修正的工程约束

| 提交 | 内容 |
| --- | --- |
| `ae8059a` | CI `[4b]` 从 `clippy --lib --tests` 收紧到 `--all-targets`（原口径漏 `[[bin]]`） |
| `b9e1ba0` | 新增 `scripts/check-test-discipline.py`（断言强度与时序反模式，**报告项非硬门槛**） |
| `da6c1b8` | 同上：认 `ensure!` 为断言（否则把含 25 条 `ensure!` 的场景误报成「零断言」） |
| `bcf0bd5` | 修 `verify-snapshot-untouched.py` 计数正则漏算带参 `#[tokio::test(...)]` |
| `6fb197a` | `AGENTS.md` 诚实标注纯格式化检查目前只是本地/pre-push 门槛（CI 浅克隆下会跳过） |

**纪律扫描现状**（`python3 scripts/check-test-discipline.py HEAD`）：新增测试可疑 **0 项**。
它的已知盲区已写进脚本：只扫带测试注解的函数体，**e2e 那种「main.rs 入口 + 无注解场景体」
的结构扫不到**；`#[rstest]` / `#[test_case]` 匹配不到。

**计数对账不变式**（由 `connect-main-r5` 提出，已固化为收口脚本第 ⑫ 步）：
静态 `grep` 注解总数 必须等于 `cargo test` 实跑通过数 —— 两个口径彼此独立，
任何孤儿文件、未参与编译的 `cfg` 门控或谎报漏报都会让两边错开。
我已单独验证该逻辑可用：`src(除 main.rs)=530 == --lib=530`、`main.rs=21 == --bins=21`。

## 4. 未收口（等两路交卷后由我复跑）

`bash /tmp/converge4.sh` 共 12 步，判据：

- 宿主 fmt / `clippy --all-targets -D warnings` / `--lib` / `--tests`
- `scripts/verify-prod-untouched.py` 与 `verify-snapshot-untouched.py` 均 RC=0
- `check-fmt-only-churn.sh HEAD` RC=0、`check-orphan-rs.py` OK、`check-bash-multibyte.py` OK
- e2e 场景数 `--list` **必须等于** `test result` 通过数（把我这几轮的计数错误固化成断言）
- e2e **连跑 2 次** 0 失败、残留进程**净增 0**
- `git diff --numstat` 删除列全为 0
- 收口通过后 commit（**不 push**），再清两侧 `target/`（当前外置盘约 16 Gi 可用）

## 5. 待用户决策（本轮新增部分）

- `protocol/connect/server.rs:195-202`：`connect.path` 非空但非法（漏前导斜杠 / 纯空白）
  会让宿主**启动 panic**，且报 axum 路由消息而非「connect.path 写错」；同函数内
  `addr` 却有 `map_err` 可读错误 ⇒ 双重标准。建议按 addr 同风格加校验
- httpwebhook 空 `secret` 不校验**是文档明示的设计**（且用恒定时间比较防时序侧信道），
  **不是缺陷**；只建议留空时启动打 `warn`
- Connect 装配层三条：`bail!` 判据两处实现致其一不可达（`is_empty()` 已存在却没被用）、
  `build_downstream` 早于密钥校验致日志顺序误导排障、建议抽 `resolve_self_id` 使
  `self_id` 兜底链可零 I/O 测试
- 既有测试瑕疵（缓一轮）：Connect `config.rs` / `onebot.rs` 多处
  `expect_err("…{id}…")` **不做插值**，花括号是字面量。可机检（`expect_err`/`panic!`
  里出现 `{`）

## 6. 本轮方法论（写给别人看的）

- **「不可测」是待证伪的假设**：Connect `main.rs` 被我以「`[[bin]]` 盖不到」错排两轮，
  实测 `cargo test --bins` 可跑，该文件因此才有 0→21。写「不可测」必须附一条能证伪它的命令
- **文档写了 ≠ 会被读到**：`rig.rs` 早就警告过 helper 别用 `scenario_` 前缀，我照样数错两次；
  只有机检有效（现已把 `--list == test result` 做成断言）
- **引用了别人的产物，产物变更时引用方有责任重验**：`connect-main-r5` 在我改完脚本后主动重跑并
  确认结论未变
- **提交信息含代码引用时一律用 `git commit -F - <<'MSG'`**：我在同一会话 4 次把反引号写进
  双引号消息被 shell 执行掉，提醒式规矩没用，只有换写法有用
