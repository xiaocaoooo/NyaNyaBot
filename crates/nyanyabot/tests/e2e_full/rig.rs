//! 缺口补齐场景（K/L/M 三组）共用的宿主夹具。
//!
//! 为什么单独一个文件：新增的三个场景都要「宿主 + 反向 WS 泵 + 指定插件集 +
//! 可选 protocols」这套完全一样的拉起步骤，而既有 25 个场景是各自内联的。
//! 这里**只做新增**，不改 `host.rs` / `fake_im.rs` 的任何既有函数与断言，
//! 避免碰坏已经全绿的场景。
//!
//! ## 回收策略：为什么是 `run()` 包装而不是 RAII
//!
//! 项目硬规矩是「失败路径也必须 stop 宿主」（`e2e-production.md` §六.1）。
//! `Drop::drop` 必须是同步函数，没法在里面 `await` 关链路 / 收进程，所以 RAII
//! 兜底要么退化成 `std::process::exit` 这种核弹，要么得自己养一个后台回收任务。
//! 因此这里选**结构化收敛**：进程句柄只存在于私有的 `Guard` 里，唯一入口是
//! [`run`]，它内部等价于 body 抽取模式
//!
//! ```text
//! let r = body(...).await;   // 场景体里随便用 ?，早退的只是 body
//! guard.teardown().await;    // 无条件执行
//! r
//! ```
//!
//! 「必须 teardown」这件事因此只剩一处可能被写坏，而不是每个场景各赌一次人自觉。
//! 场景体拿到的是可克隆的 [`Rig`] 视图（只有链路 + 观测句柄），拿不到进程句柄。
//!
//! ## 命名约定
//!
//! `ci-test.sh` 第 3 层用 `--skip scenario_` 排除黑盒场景，所以 `scenario_` 前缀
//! 在本仓库**专用于 `main.rs` 里的 `#[tokio::test]` 入口**。本文件的 helper 一律
//! 不用该前缀（沿用 `drive_*` / `body_*` 风格），避免下一个人在场景清单里误判。

use std::future::Future;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::fake_im::{ImHandle, RevWsLink};

pub const TOKEN: &str = "e2e-rev-token";
pub const SELF_ID: i64 = 10001;
pub const GROUP: i64 = 20001;

/// 「存在性」等待一律走 `eventually`；「不存在」断言无法用探针轮询，
/// 只能在观测到确定性屏障后再给一小段静默窗（先例：`scenario_edge.rs` 的
/// `dedup_body`）。窗长远小于各等待上限，只用于「本该没有的不会再出现」。
pub const SETTLE: Duration = Duration::from_millis(1500);

/// e2efull 探针（含其声明依赖 configdump）的二进制名。
pub const E2EFULL_BINS: &[&str] = &["nyanyabot-plugin-configdump", "nyanyabot-plugin-e2efull"];

/// 场景体看到的夹具视图：驱动链路 + 黑盒观测面。可克隆，不含进程句柄。
#[derive(Clone)]
pub struct Rig {
    pub link: RevWsLink,
    pub handle: ImHandle,
}

/// 进程持有者；只在本模块内可见，只有 [`run`] 会构造它。
///
/// **为什么自己 spawn 而不复用 `crate::ManagedProc::spawn`**（这是本文件唯一的
/// 「重复劳动」，理由是结构性的）：
///
/// 宿主的插件子进程**继承宿主所在进程组**，而宿主是由测试二进制拉起的，于是
/// 一整轮 `cargo test` 的所有插件都挤在同一个 pgid 里（实测：某个 pgid 下挂了
/// 105 个 `plugins/nyanyabot-plugin-*`）。`ManagedProc::stop()` 走
/// `child.kill()`，**只杀宿主本身**，插件被 reparent 到 launchd 永久驻留——
/// 机器上已积累 1800+ 个孤儿插件 / 约 5GB RSS，且每跑一遍全套再加几百个。
///
/// 所以这里在 spawn 时给宿主 `process_group(0)`：宿主自成一个进程组，它的插件
/// 全部落进这个组，teardown 用 `kill -9 -<pgid>` 一次收干净（负数 pid＝进程组，
/// 走 `/bin/kill`，不引 libc 依赖）。**谁启动谁回收**写进结构里，而不是靠场景
/// 自觉。杀组之外再按「宿主存活期间采到的直接子进程」补一刀，防未来某版宿主
/// 自己 setsid 逃出组杀。
struct Guard {
    child: std::process::Child,
    /// 宿主所在进程组 id；因为 spawn 时 `process_group(0)`，它等于宿主 pid。
    pgid: u32,
    /// 宿主存活期间观测到过的直接子进程（组杀的兜底名单）。
    plugin_pids: Vec<u32>,
    link: RevWsLink,
    /// 沙盒目录（日志与配置所在地），随 Guard 一起活到场景结束。
    _ws: crate::Workspace,
}

impl Guard {
    /// 无条件回收：关链路 → 杀进程组 → 补杀已知子进程 → reap 宿主。
    ///
    /// `kill_group` / `kill_one` / `child_pids` 用 `main.rs` 里的共用实现——
    /// `ManagedProc::stop()` 走的是同一套语义，两处绝不能各自演化。
    async fn teardown(mut self) {
        let _ = self.link.close().await;
        crate::kill_group(self.pgid);
        for pid in &self.plugin_pids {
            crate::kill_one(*pid);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 生成宿主配置：反向 WS 常开，其余按参数追加。
pub fn host_config(
    ws_port: u16,
    web_port: u16,
    plugin_controls: Value,
    protocols: Option<Value>,
) -> Value {
    let mut cfg = json!({
        "onebot": {
            "reverse_ws": {
                "listen_addr": format!("127.0.0.1:{ws_port}"),
                "access_token": TOKEN,
            }
        },
        "webui": {"listen_addr": format!("127.0.0.1:{web_port}"), "password": "p"},
        "plugins": {"external.e2efull": {}},
        "plugin_controls": plugin_controls,
    });
    if let Some(p) = protocols {
        cfg["protocols"] = p;
    }
    cfg
}

/// 拉起夹具、跑场景体、无条件回收。场景侧唯一入口。
///
/// `body` 里可以放心用 `?`：早退只结束 body，`Guard` 的回收照样执行。
pub async fn run<T, F, Fut>(
    tag: &str,
    ws_port: u16,
    cfg: Value,
    plugin_bins: &[&str],
    body: F,
) -> Result<T>
where
    F: FnOnce(Rig) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let (guard, rig) = drive_up(tag, ws_port, cfg, plugin_bins).await?;
    let result = body(rig).await;
    // 无条件回收（宿主 + 它的插件进程组）：body 里 `?` 早退也照样走到这里
    guard.teardown().await;
    result
}

/// 写配置 → 链插件 → spawn 宿主 → 等端口 → 连反向 WS → 等 identified。
///
/// spawn 之后的任何一步失败都会先 `stop()` 再抛错，不留孤儿进程。
async fn drive_up(
    tag: &str,
    ws_port: u16,
    cfg: Value,
    plugin_bins: &[&str],
) -> Result<(Guard, Rig)> {
    let ws = crate::Workspace::new(tag)?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir).context("mkdir data")?;
    std::fs::write(
        data_dir.join("config.json"),
        serde_json::to_vec_pretty(&cfg)?,
    )
    .context("write host config")?;

    let plugins_dir = ws.root.join("plugins");
    std::fs::create_dir_all(&plugins_dir)?;
    for name in plugin_bins {
        let bin = crate::ensure_bin(name)?;
        let link = plugins_dir.join(name);
        if !link.exists() {
            std::os::unix::fs::symlink(&bin, &link)?;
        }
    }

    let host_bin = crate::ensure_bin("nyanyabot")?;
    let stdout = std::fs::File::create(ws.root.join("nyanyabot.stdout.log"))?;
    let stderr = std::fs::File::create(ws.root.join("nyanyabot.stderr.log"))?;
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(&host_bin);
    cmd.current_dir(&ws.root)
        .env("RUST_LOG", "nyanyabot=info")
        .stdout(std::process::Stdio::from(stdout))
        .stderr(std::process::Stdio::from(stderr))
        // 关键：宿主自成一个进程组，它的插件子进程全部落进这个组，
        // teardown 才能把「宿主 + 插件」一起收掉（见 Guard 的注释）
        .process_group(0);
    let host = cmd.spawn().context("spawn 宿主")?;
    let pgid = host.id();

    match drive_connect(ws_port).await {
        Ok((link, handle)) => Ok((
            Guard {
                child: host,
                pgid,
                // 此刻插件已由宿主拉起；采一份直接子进程名单当组杀的兜底
                plugin_pids: crate::child_pids(pgid),
                link: link.clone(),
                _ws: ws,
            },
            Rig { link, handle },
        )),
        Err(err) => {
            // 关键：半途失败绝不能把宿主或它的插件留在机器上
            crate::kill_group(pgid);
            Err(err.context(format!("夹具启动失败（沙盒 {}）", ws.root.display())))
        }
    }
}

async fn drive_connect(ws_port: u16) -> Result<(RevWsLink, ImHandle)> {
    crate::wait_port(ws_port, "夹具宿主反向WS端口", Duration::from_secs(30)).await?;
    let handle = ImHandle::for_reverse(SELF_ID);
    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token={TOKEN}");
    let link = crate::fake_im::rev_ws_pump(&url, handle.clone())
        .await
        .context("连宿主反向WS")?;
    // identified 之前宿主的出站 call 会被静默丢弃（见 fake_im.rs 同名方法注释）
    link.wait_identified().await?;
    Ok((link, handle))
}

impl Rig {
    /// 推一条群消息，返回它的 message_id（表情按 message_id 归组断言）。
    pub async fn push_group(&self, user_id: i64, text: &str) -> Result<i64> {
        let event = crate::fake_im::ev::group_message(SELF_ID, GROUP, user_id, text);
        let mid = event["message_id"]
            .as_i64()
            .context("构造的事件缺少数值 message_id")?;
        self.link.push(event).await?;
        Ok(mid)
    }

    /// 等插件回显（handler 内部的 send_group_msg）——命令「已被处理」的确定性屏障。
    pub async fn wait_reply(&self, needle: &str) -> Result<String> {
        let h = self.handle.clone();
        let want = needle.to_string();
        crate::eventually(
            &format!("回显包含 {want}"),
            Duration::from_secs(45),
            Duration::from_millis(300),
            move || {
                h.record_snapshot().calls.iter().find_map(|c| {
                    let m = c.params.get("message").and_then(Value::as_str)?;
                    m.contains(&want).then(|| m.to_string())
                })
            },
        )
        .await
        .with_context(|| format!("等回显 {needle:?} 超时"))
    }

    /// 取全部包含 needle 的回显文本（按到达顺序）。
    /// 同一条命令重复触发时用它做「次数」与「结果一致」的断言。
    pub fn replies_containing(&self, needle: &str) -> Vec<String> {
        self.handle
            .record_snapshot()
            .calls
            .iter()
            .filter_map(|c| {
                c.params
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .filter(|m| m.contains(needle))
            .collect()
    }

    /// 等某个 message_id 上出现指定表情，返回它在 IM 记录里的序号（用于断言先后）。
    pub async fn wait_emoji(&self, message_id: i64, emoji_id: &str) -> Result<usize> {
        let h = self.handle.clone();
        let emoji = emoji_id.to_string();
        crate::eventually(
            &format!("message_id={message_id} 上的表情 {emoji}"),
            Duration::from_secs(45),
            Duration::from_millis(300),
            move || {
                emoji_calls(&h)
                    .into_iter()
                    .find(|c| c.message_id == json!(message_id) && c.emoji_id == emoji)
                    .map(|c| c.index)
            },
        )
        .await
        .with_context(|| format!("未观察到 message_id={message_id} 的 {emoji_id} 表情"))
    }

    /// 某条消息上某个表情出现的次数（去重断言的核心度量）。
    pub fn count_emoji(&self, message_id: i64, emoji_id: &str) -> usize {
        emoji_calls(&self.handle)
            .iter()
            .filter(|c| c.message_id == json!(message_id) && c.emoji_id == emoji_id)
            .count()
    }

    /// IM 侧全部表情调用（按到达顺序）。
    pub fn emoji_calls(&self) -> Vec<EmojiCall> {
        emoji_calls(&self.handle)
    }

    /// 某条回显在 IM 全部 action 记录里的序号（与 [`EmojiCall::index`] 同序号空间）。
    /// 用它断言「表情是进度上报触发的还是收尾补发的」——两者相对回显的先后不同。
    pub fn reply_index(&self, needle: &str) -> Option<usize> {
        self.handle
            .record_snapshot()
            .calls
            .iter()
            .enumerate()
            .find(|(_, c)| {
                c.action == "send_group_msg"
                    && c.params
                        .get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|m| m.contains(needle))
            })
            .map(|(index, _)| index)
    }

    /// IM 侧是否收到过某个 action 的调用（内建动作「不该外发」的断言）。
    pub fn saw_action(&self, action: &str) -> bool {
        self.handle
            .record_snapshot()
            .calls
            .iter()
            .any(|c| c.action == action)
    }

    /// 静默窗：只服务于「断言某事没有发生」。
    pub async fn settle(&self) {
        tokio::time::sleep(SETTLE).await;
    }
}

/// IM 侧记录到的一次 `set_msg_emoji_like`（宿主→IM 的表情落点）。
///
/// `index` 的口径见 [`EmojiCall::index`]：FakeIM 调用记录向量的下标，
/// **不是时间戳**——与 [`Rig::reply_index`] 同一序号空间，可直接比大小。
#[derive(Debug, Clone)]
pub struct EmojiCall {
    /// 在 IM 全部 action 记录里的序号，用于断言 start 早于 end。
    ///
    /// 时序断言一律用**序号**而不是 wall-clock：两个序号都来自
    /// `ImHandle::record_snapshot().calls` 这条 **append-only** Vec 的下标
    /// （`fake_im.rs` 里只有 `push`，从不重排/删除），代表 FakeIM 收到帧的先后
    /// ——也就是 WS 的投递顺序。宿主与 FakeIM 在不同线程，用 `SystemTime` 比
    /// 毫秒会 flaky（2 核 runner 上同一毫秒内无法定序）；序号没有这个问题。
    pub index: usize,
    pub emoji_id: String,
    pub message_id: Value,
    pub set: Value,
}

/// 按到达顺序取出全部表情调用（黑盒观测面：宿主真的对 IM 发了什么）。
pub fn emoji_calls(handle: &ImHandle) -> Vec<EmojiCall> {
    handle
        .record_snapshot()
        .calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.action == "set_msg_emoji_like")
        .map(|(index, c)| EmojiCall {
            index,
            emoji_id: c
                .params
                .get("emoji_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            message_id: c.params.get("message_id").cloned().unwrap_or(Value::Null),
            set: c.params.get("set").cloned().unwrap_or(Value::Null),
        })
        .collect()
}
