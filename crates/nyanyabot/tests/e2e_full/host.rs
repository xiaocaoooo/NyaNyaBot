//! 宿主进程拉起：真实 `nyanyabot` 二进制 + 真实配置文件 + 真实插件目录。

use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;

use super::{ManagedProc, Workspace, ensure_bin};

pub struct HostProc {
    pub proc: ManagedProc,
    pub ws_port: u16,
    pub web_port: u16,
    pub access_token: String,
    pub self_id: i64,
}

/// 组装宿主配置并拉起真实 nyanyabot 进程。
///
/// 生产形态细节（与 main.rs 的启动语义一致）：
/// - 宿主 data_dir = `$CWD/data`，配置文件即 `data/config.json`
/// - 插件目录 = `$CWD/plugins`（`load_dir("plugins")` 相对 CWD）
/// - 未启用的传输保持 `None`，与生产默认一致；各场景按需开。
pub fn launch(ws_port: u16, web_port: u16, access_token: &str, self_id: i64) -> Result<HostProc> {
    let ws = Workspace::new("host")?;
    launch_in(ws, ws_port, web_port, access_token, self_id)
}

pub fn launch_in(
    ws: Workspace,
    ws_port: u16,
    web_port: u16,
    access_token: &str,
    self_id: i64,
) -> Result<HostProc> {
    let cfg = json!({
        "onebot": {
            "reverse_ws": {
                "listen_addr": format!("127.0.0.1:{ws_port}"),
                "access_token": access_token,
            },
        },
        "webui": {
            "listen_addr": format!("127.0.0.1:{web_port}"),
            "password": "e2e-test-pass",
        },
        "plugins": {
            "external.echo": {"prefix": "e2e: "},
        },
        "plugin_controls": {
            "external.echo": {"enabled": true},
            "external.configdump": {"enabled": true},
        },
    });
    // data_dir = $CWD/data → CWD 是 ws.root
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir).context("mkdir data")?;
    std::fs::write(
        data_dir.join("config.json"),
        serde_json::to_vec_pretty(&cfg)?,
    )
    .context("write host config")?;

    // 插件目录：符号链接真实二进制（load_dir 只认 nyanyabot-plugin-* 文件名）
    let plugins_dir = ws.root.join("plugins");
    std::fs::create_dir_all(&plugins_dir)?;
    for name in ["nyanyabot-plugin-echo", "nyanyabot-plugin-configdump"] {
        let bin = ensure_bin(name)?;
        let link = plugins_dir.join(name);
        if !link.exists() {
            std::os::unix::fs::symlink(&bin, &link)?;
        }
    }

    let host_bin = ensure_bin("nyanyabot")?;
    let envs = &[(
        "RUST_LOG",
        "nyanyabot=debug,nyanyabot_plugin_echo=debug,info",
    )];
    let proc = ManagedProc::spawn(&ws, "nyanyabot", &host_bin, &[], Some(&ws.root), envs)?;

    Ok(HostProc {
        proc,
        ws_port,
        web_port,
        access_token: access_token.into(),
        self_id,
    })
}

impl HostProc {
    /// 等宿主反向 WS 端口监听（进程就绪探针）。
    pub async fn wait_ready(&self) -> Result<()> {
        super::wait_port(self.ws_port, "宿主反向WS端口", Duration::from_secs(30)).await
    }

    pub fn rev_ws_url(&self) -> String {
        // token 是 e2e 里固定的 [A-Za-z0-9-] 串，无需百分号编码
        format!(
            "ws://127.0.0.1:{}/onebot/v11/ws?access_token={}",
            self.ws_port, self.access_token
        )
    }
}
