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

/// 各传输的启用形态（None = 生产默认关闭）。
#[derive(Default)]
pub struct TransportConfig {
    pub reverse_ws: Option<ReverseWsOpts>,
    pub forward_ws: Option<ForwardWsOpts>,
    pub http_api: Option<HttpApiOpts>,
    pub http_webhook: Option<HttpWebhookOpts>,
}

pub struct ReverseWsOpts {
    pub listen_addr: String,
}

pub struct ForwardWsOpts {
    pub url: String,
    pub access_token: String,
}

pub struct HttpApiOpts {
    pub base_url: String,
    pub access_token: String,
}

pub struct HttpWebhookOpts {
    pub listen_addr: String,
    pub secret: String,
    pub path: String,
}

/// 生产标准形态：反向 WS + token。
pub fn launch(ws_port: u16, _web_port: u16, access_token: &str, self_id: i64) -> Result<HostProc> {
    let ws = Workspace::new("host")?;
    launch_with(
        ws,
        TransportConfig {
            reverse_ws: Some(ReverseWsOpts {
                listen_addr: format!("127.0.0.1:{ws_port}"),
            }),
            ..Default::default()
        },
        access_token,
        self_id,
    )
}

/// 传输矩阵通用拉起：按传入形态生成配置并 spawn 宿主。
/// 返回的 HostProc.ws_port/web_port 由调用者从 opts 里带入。
pub fn launch_with(
    ws: Workspace,
    transports: TransportConfig,
    access_token: &str,
    self_id: i64,
) -> Result<HostProc> {
    let mut onebot = serde_json::Map::new();
    let mut rev_port = 0u16;
    let web_port = crate::alloc_port();

    match transports.reverse_ws {
        Some(o) => {
            onebot.insert(
                "reverse_ws".into(),
                json!({"listen_addr": o.listen_addr, "access_token": access_token}),
            );
            rev_port = o
                .listen_addr
                .rsplit(':')
                .next()
                .and_then(|p| p.parse().ok())
                .unwrap_or(0);
        }
        None => {
            onebot.insert(
                "reverse_ws".into(),
                json!({"listen_addr": format!("127.0.0.1:{web_port}"), "access_token": access_token}),
            );
        }
    }
    if let Some(o) = transports.forward_ws {
        onebot.insert(
            "forward_ws".into(),
            json!({
                "url": o.url,
                "access_token": o.access_token,
                "reconnect_backoff_start_secs": 1,
                "reconnect_backoff_max_secs": 3,
            }),
        );
    }
    if let Some(o) = transports.http_api {
        onebot.insert(
            "http_api".into(),
            json!({"base_url": o.base_url, "access_token": o.access_token, "timeout_secs": 10}),
        );
    }
    if let Some(o) = transports.http_webhook {
        onebot.insert(
            "http_webhook".into(),
            json!({"listen_addr": o.listen_addr, "secret": o.secret, "path": o.path}),
        );
    }

    let cfg = json!({
        "onebot": onebot,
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
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir).context("mkdir data")?;
    std::fs::write(
        data_dir.join("config.json"),
        serde_json::to_vec_pretty(&cfg)?,
    )
    .context("write host config")?;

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
    let envs = &[("RUST_LOG", "nyanyabot=debug,info")];
    let proc = ManagedProc::spawn(&ws, "nyanyabot", &host_bin, &[], Some(&ws.root), envs)?;

    Ok(HostProc {
        proc,
        ws_port: rev_port,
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
        format!(
            "ws://127.0.0.1:{}/onebot/v11/ws?access_token={}",
            self.ws_port, self.access_token
        )
    }
}
