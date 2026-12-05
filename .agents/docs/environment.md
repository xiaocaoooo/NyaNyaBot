# 环境事实与阻塞记录

## 工作区

| 项 | 值 |
|---|---|
主项目 | `/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt` |
分支 | `feature/milky-satori` |
基线提交 | `09c9b34` |
本地提交 | `52b232e`（功能）、`670c1de`（e2e 修复）、`7bf3777`（测试补全） |
远端状态 | **未推送**（用户规则：未明确说明不得 Push、不得对 GitHub 写操作） |

## ✅ 工具链位置（已解决）

**`cargo` 与 `rustc` 位于 `/opt/homebrew/bin`，但必须用 zsh login shell 才会出现在 PATH 中。**

```bash
zsh -l -c 'cargo test -p nyanyabot'
```

- `cargo 1.100.0 (3acc79c0c 2026-11-05) (Homebrew)`
- `rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew)`
- `docker` 位于 `/usr/local/bin/docker`

> ⚠️ 直接用 `Bash` 工具运行 `cargo` 会得到 `command not found` ——
> 因为工具启动的是非 login shell，未加载 `/opt/homebrew/bin`。
> **所有 cargo 命令都必须包在 `zsh -l -c '...'` 里。**

---

## 历史记录：曾经的排查过程（已作废，留作教训）

> 下面是工具链「找不到」时的排查记录。结论是错误的——
> 当时的 `find /opt/homebrew -maxdepth 4 -name cargo` 之所以失败，
> 是因为权限或链接问题，而真正原因只是 **shell 未加载 login 环境**。

**现象**：`cargo` / `rustc` 在本机任何常规位置都找不到。

已排查的位置与结果：

| 检查项 | 结果 |
|---|---|
`~/.cargo/bin/cargo` | 不存在（`~/.cargo` 目录本身不存在） |
`~/.rustup` | 不存在 |
`rustc`（`which -a`） | 未找到 |
`env \| grep -i "rust\|cargo"` | 无输出 |
`/opt/homebrew/bin`（brew prefix） | 有 brew，但 `brew list` 中无 rust/cargo |
`/usr/local/bin`、`/opt` | 未找到 cargo |
`/Volumes/xiaocaooooDisk`（maxdepth 4） | 未找到 cargo |
`/pkg/env/global/bin`（在 PATH 中） | 目录为空 |

**但它确实曾在这台机器上工作过**：
`target/debug/deps` 最后一次构建时间是 **11月24日 22:07**，
且本次会话早前多次成功运行 `cargo check` / `cargo test` / `cargo clippy` / `cargo build`。

**结论**：工具链在会话中途从环境中消失（可能是 PATH 重置、工具链被移动或卸载）。

**影响**：无法编译验证、无法跑测试。**严格按用户规则「不能安装软件」，不得自行安装 Rust。**

**待用户提供**：工具链的实际位置，或确认允许安装。

## 上次验证通过的状态（工具链可用时）

```
cargo check --workspace --all-targets   → 0 error
cargo test -p nyanyabot                 → 201 lib + 全部集成测试通过
cargo clippy -p nyanyabot --all-targets → 零告警
```

## 未验证的改动（在工具链消失后编写）

文件：`crates/nyanyabot/src/protocol/mod.rs`、`crates/nyanyabot/src/config/mod.rs`

1. `ProtocolKind` 增加 `Connect` 变体
2. `ProtocolKind::as_str()` 返回 `"connect"`
3. `ProtocolKind::parse()` 接受 `connect` / `nyanyabotconnect` / `nyanyabot_connect`
4. `ProtocolsConfig` 增加 `connect: Option<Value>` 字段
5. `is_empty()` / `has_non_onebot()` / `active_protocol_names()` 覆盖 connect
6. 补齐 8 处测试字面量的 `connect: None`
7. 新增测试：`protocols_config_connect_is_recognized`、
   `protocols_config_connect_participates_in_ordering`、
   `every_protocol_kind_is_native_addressable`
8. `native_action_parsing` 增加 connect 断言

**静态自查已通过**（变体、as_str、parse、配置字段、三个方法、字面量计数均正确），
但**未经编译器验证**。工具链恢复后第一件事应当是跑全量 `cargo test`。

## 其他环境事实

- 密码学基线：`rustls 0.23.43` + `ring 0.17.14`，**零 openssl**
- 可用传递依赖：`sha2`、`subtle`、`zeroize`、`getrandom`、`base64`、`hex`
- 依赖总数：339
- 包管理器：`brew` 位于 `/opt/homebrew/bin/brew`，**未安装 rust**
- 用户偏好：`pnpm` / `uv`
- 端口占用注意：`18080` 被 OrbStack 占用，e2e mock 使用 `18181` / `18182`