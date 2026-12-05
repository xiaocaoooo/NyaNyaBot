//! NyaNyaBotConnect 适配器。
//!
//! # 角色
//!
//! 在 NyaNyaBot 这一侧，`connect` 是**服务端**：它监听 WSS，等 Connect 连进来
//! （Connect 在 NAT 后只能出连，所以由它做 Noise initiator）。
//!
//! 因此本适配器扮演 Noise **responder**。
//!
//! # 纯管道
//!
//! 与 Milky / Satori 不同，这里**不做协议翻译**：
//! Connect 侧已经把 IM 原生事件翻译成 OneBot 形状（见职责边界文档 §4），
//! 所以本适配器收到什么就往下游递什么。
//!
//! 好处：新增 IM 协议只需改 Connect；NyaNyaBot 不需要发版。
//!
//! # 安全红线
//!
//! **绝不在断链后自动重放 `call`。** `send_group_msg` 超时时消息可能已经发出去了，
//! 重放会导致重复发消息。重连后所有在途 `call` 一律以「连接中断」错误返回。
//!
//! # 当前实现状态
//!
//! 本模块目前只包含：
//! - 配置结构 [`ConnectSettings`] / [`ConnectPeer`]
//! - peer 查找（按 `key_id`）
//! - 适配器骨架与 `ProtocolAdapter` 实现（`call` 会转发到已建立的连接）
//!
//! **尚未实现**：WSS 监听、Noise 握手、帧收发、心跳、重连。

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Capabilities, ProtocolAdapter, ProtocolKind};
use crate::onebot::ob11::ApiResponse;

pub mod frame;
pub mod link;
pub mod server;

/// key_id 的字节长度。
pub const KEY_ID_LEN: usize = 8;

/// 静态公钥的字节长度（Curve25519）。
pub const PUBLIC_KEY_LEN: usize = 32;

/// 预共享密钥的字节长度。
pub const PSK_LEN: usize = 32;

/// 一个已配对的 Connect 端点。
///
/// 配对流程：双方互换静态公钥、协商一个 32 字节 PSK，并约定同一个 `key_id`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectPeer {
    /// 8 字节 key_id 的 hex 表示（16 个字符）。
    ///
    /// 握手前由 Connect 以**明文**发送，宿主据此在 `peers` 表中查出对应的
    /// 静态公钥与 PSK。
    pub key_id: String,
    /// 对端（Connect）的静态公钥，base64。
    pub public_key: String,
    /// 这一对连接专属的预共享密钥，base64（32 字节）。
    pub psk: String,
}

impl ConnectPeer {
    /// 解析 key_id 为 8 字节。
    pub fn key_id_bytes(&self) -> Result<[u8; KEY_ID_LEN]> {
        let raw = hex_decode(&self.key_id)?;
        raw.try_into()
            .map_err(|_| anyhow::anyhow!("key_id must be {KEY_ID_LEN} bytes"))
    }

    /// 解析对端公钥为 32 字节。
    pub fn public_key_bytes(&self) -> Result<[u8; PUBLIC_KEY_LEN]> {
        let raw = b64_decode(&self.public_key)?;
        raw.try_into()
            .map_err(|_| anyhow::anyhow!("public_key must be {PUBLIC_KEY_LEN} bytes"))
    }

    /// 解析 PSK 为 32 字节。
    pub fn psk_bytes(&self) -> Result<[u8; PSK_LEN]> {
        let raw = b64_decode(&self.psk)?;
        raw.try_into()
            .map_err(|_| anyhow::anyhow!("psk must be {PSK_LEN} bytes"))
    }
}

/// `connect` 协议的配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectSettings {
    pub enabled: bool,
    /// WSS 监听地址，如 `0.0.0.0:9443`。
    pub listen_addr: String,
    /// WebSocket 路径，如 `/connect`。
    pub path: String,
    /// TLS 证书链（PEM 路径）。为空表示**不启用 TLS**（仅供内网/测试）。
    pub tls_cert: String,
    /// TLS 私钥（PEM 路径）。
    pub tls_key: String,
    /// 己方静态私钥文件的路径（base64 内容，权限应为 0600）。
    ///
    /// 刻意不放在 `config.json` 里：配置文件经常被复制、备份、贴进聊天窗口。
    pub identity_key_file: String,
    /// 已配对的端点白名单。不在表里的 `key_id` 一律拒绝。
    pub peers: Vec<ConnectPeer>,
    /// 心跳间隔（秒）。
    pub heartbeat_interval_secs: u64,
    /// 心跳超时（秒）；连续超过判定断链。
    pub heartbeat_timeout_secs: u64,
    /// 单个 `call` 的超时（秒）。
    pub call_timeout_secs: u64,
}

impl Default for ConnectSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_addr: "0.0.0.0:9443".to_string(),
            path: "/connect".to_string(),
            tls_cert: String::new(),
            tls_key: String::new(),
            identity_key_file: String::new(),
            peers: Vec::new(),
            heartbeat_interval_secs: 30,
            heartbeat_timeout_secs: 90,
            call_timeout_secs: 30,
        }
    }
}

impl ConnectSettings {
    /// 按 `key_id` 查找已配对的端点。
    ///
    /// 比对的是**解码后的字节**而不是字符串，避免用户写成大写 hex 时匹配不上。
    pub fn find_peer(&self, key_id: &[u8]) -> Option<&ConnectPeer> {
        self.peers
            .iter()
            .find(|peer| peer.key_id_bytes().map(|b| b == key_id).unwrap_or(false))
    }

    /// 建立 key_id 到 peer 的索引，供握手时快速查找。
    pub fn peer_index(&self) -> HashMap<[u8; KEY_ID_LEN], &ConnectPeer> {
        self.peers
            .iter()
            .filter_map(|peer| peer.key_id_bytes().ok().map(|id| (id, peer)))
            .collect()
    }
}

/// `connect` 适配器。
///
/// 持有当前已连上的 Connect 端的 `self_id` 集合。真正的连接建立与帧收发
/// 在后续实现中补上；这里先保证 `ProtocolAdapter` 契约完整。
pub struct ConnectAdapter {
    settings: ConnectSettings,
    caps: Capabilities,
    /// 当前链路。由监听到的连接在握手完成后填入。
    ///
    /// 刻意用 `RwLock` 而不是 `Mutex`：`bot_ids()` 是只读热路径且不 await 其他锁，
    /// 多读者并发没有意义但能避免与 `call` 抢锁。
    link: Arc<tokio::sync::RwLock<Option<Arc<link::ConnectLink>>>>,
}

impl ConnectAdapter {
    pub fn new(settings: &ConnectSettings) -> Self {
        Self {
            settings: settings.clone(),
            caps: Capabilities::new(
                ProtocolKind::Connect,
                &[
                    // Connect 的能力取决于它背后接的 IM 协议，
                    // 因此这里只声明「结构上支持」，具体以 Connect 的 hello 为准。
                    "group",
                    "private",
                    "notice",
                    "request",
                    "native_api",
                ],
            ),
            link: Arc::new(tokio::sync::RwLock::new(None)),
        }
    }

    pub fn settings(&self) -> &ConnectSettings {
        &self.settings
    }

    /// 取得链路句柄（已握手时）。
    pub fn link_handle(&self) -> Arc<tokio::sync::RwLock<Option<Arc<link::ConnectLink>>>> {
        self.link.clone()
    }

    async fn current_link(&self) -> Option<Arc<link::ConnectLink>> {
        self.link.read().await.clone()
    }

    /// 启动 WSS 监听。
    ///
    /// 与 Milky/Satori 的 `spawn(sink, shutdown)` 保持同一形态：
    /// 句柄不 await，监听在内部持续运行。
    ///
    /// 私钥在**启动时**从 `identity_key_file` 读取一次并校验长度；
    /// 读不到直接报错而不降级 —— 没有私钥就无法完成任何握手。
    pub fn spawn(
        self: Arc<Self>,
        sink: crate::protocol::EventSink,
        _shutdown: Arc<tokio::sync::Notify>,
    ) -> Result<tokio::task::JoinHandle<()>> {
        let local_private = read_identity(&self.settings.identity_key_file)?;

        let peers: HashMap<[u8; KEY_ID_LEN], (Vec<u8>, Vec<u8>)> = self
            .settings
            .peers
            .iter()
            .filter_map(|p| {
                let id = p.key_id_bytes().ok()?;
                let pub_key = p.public_key_bytes().ok()?;
                let psk = p.psk_bytes().ok()?;
                Some((id, (pub_key.to_vec(), psk.to_vec())))
            })
            .collect();

        if peers.is_empty() {
            tracing::warn!("connect: no valid peers configured; every handshake will be rejected");
        }

        let state = Arc::new(server::ServerState {
            settings: self.settings.clone(),
            local_private,
            peers,
            sink,
            // 与适配器共享同一把锁：监听器写入链路，适配器读出来发 call
            link: self.link.clone(),
        });

        server::start(state)
    }
}

#[async_trait]
impl ProtocolAdapter for ConnectAdapter {
    fn kind(&self) -> ProtocolKind {
        ProtocolKind::Connect
    }

    fn bot_ids(&self) -> Vec<i64> {
        // `bot_ids()` 是同步契约，但链路里的列表是异步锁。
        // 用 `try_read`：拿不到锁时返回空，而不是阻塞 —— 调用方（自机过滤）
        // 宁可漏过滤自己也不该阻塞事件循环。真实名单在下一轮会补上。
        match self.link.try_read() {
            Ok(guard) => match guard.as_ref() {
                Some(link) => link.bot_ids_try(),
                None => Vec::new(),
            },
            Err(_) => Vec::new(),
        }
    }

    async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        let Some(link) = self.current_link().await else {
            // 未建立链路时明确报错 —— 静默返回成功会让插件误以为消息已发出。
            bail!("connect: no active link");
        };
        link.call(
            self_id,
            action,
            params,
            std::time::Duration::from_secs(self.settings.call_timeout_secs),
        )
        .await
    }

    async fn call_native(&self, self_id: i64, action: &str, params: Value) -> Result<Value> {
        let resp = self.call(self_id, action, params).await?;
        Ok(resp.data)
    }

    fn capabilities(&self) -> Capabilities {
        self.caps.clone()
    }
}

/// 读取己方静态私钥。
///
/// 文件内容应为 base64 的 32 字节私钥；允许前导/尾随空白与注释行（`#` 开头），
/// 方便用户直接使用 `nyanyabot-connect keygen` 的输出。
fn read_identity(path: &str) -> Result<Vec<u8>> {
    if path.is_empty() {
        bail!("connect: identity_key_file is not configured");
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("connect: cannot read identity key '{path}': {e}"))?;

    // 优先认 `private_key = "..."` 形式（keygen 的输出可直接用），否则当作裸 base64
    let b64 = raw
        .lines()
        .find_map(|line| {
            let line = line.trim();
            if line.starts_with('#') {
                return None;
            }
            line.strip_prefix("private_key")
                .map(|rest| rest.trim_start_matches([' ', '=']).trim().trim_matches('"'))
        })
        .unwrap_or_else(|| raw.trim());

    let bytes = b64_decode(b64)
        .map_err(|e| anyhow::anyhow!("connect: identity key is not valid base64: {e}"))?;
    if bytes.len() != 32 {
        // 32 字节 Curve25519 私钥
        bail!(
            "connect: identity key must be 32 bytes, got {}",
            bytes.len()
        );
    }
    Ok(bytes)
}

fn b64_decode(s: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s.trim())
        .map_err(|e| anyhow::anyhow!("invalid base64: {e}"))
}

fn hex_decode(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        bail!("hex string must have even length");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| anyhow::anyhow!("invalid hex: {e}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_peer() -> ConnectPeer {
        ConnectPeer {
            key_id: "0011223344556677".to_string(),
            public_key: base64::engine::general_purpose::STANDARD.encode([9u8; PUBLIC_KEY_LEN]),
            psk: base64::engine::general_purpose::STANDARD.encode([7u8; PSK_LEN]),
        }
    }

    #[test]
    fn settings_defaults_are_sane() {
        let s = ConnectSettings::default();
        assert!(!s.enabled);
        assert_eq!(s.path, "/connect");
        assert_eq!(s.heartbeat_interval_secs, 30);
        assert_eq!(s.heartbeat_timeout_secs, 90);
        assert_eq!(s.call_timeout_secs, 30);
        assert!(s.peers.is_empty());
    }

    #[test]
    fn peer_parses_key_material() {
        let peer = sample_peer();
        assert_eq!(peer.key_id_bytes().expect("key_id").len(), KEY_ID_LEN);
        assert_eq!(peer.public_key_bytes().expect("pub").len(), PUBLIC_KEY_LEN);
        assert_eq!(peer.psk_bytes().expect("psk").len(), PSK_LEN);
    }

    #[test]
    fn find_peer_matches_by_decoded_bytes() {
        let mut settings = ConnectSettings::default();
        settings.peers.push(sample_peer());

        let hit = settings.find_peer(&[0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]);
        assert!(hit.is_some(), "exact bytes should match");

        let miss = settings.find_peer(&[0xFF; KEY_ID_LEN]);
        assert!(miss.is_none(), "unknown key_id must not match");
    }

    #[test]
    fn peer_index_skips_malformed_entries() {
        let mut settings = ConnectSettings::default();
        settings.peers.push(sample_peer());
        // 坏条目：key_id 长度不对
        settings.peers.push(ConnectPeer {
            key_id: "aabb".to_string(),
            public_key: String::new(),
            psk: String::new(),
        });

        let index = settings.peer_index();
        // 只有合法的那条进索引，坏条目被静默跳过（不让一个手误拖垮整个配置）
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn malformed_key_material_is_rejected() {
        let bad_len = ConnectPeer {
            key_id: "aabb".to_string(),
            ..sample_peer()
        };
        assert!(bad_len.key_id_bytes().is_err());

        let bad_b64 = ConnectPeer {
            public_key: "not base64!!".to_string(),
            ..sample_peer()
        };
        assert!(bad_b64.public_key_bytes().is_err());

        let bad_psk_len = ConnectPeer {
            psk: base64::engine::general_purpose::STANDARD.encode([1u8; 16]),
            ..sample_peer()
        };
        assert!(bad_psk_len.psk_bytes().is_err());
    }

    #[test]
    fn adapter_reports_connect_kind_and_caps() {
        let adapter = ConnectAdapter::new(&ConnectSettings::default());
        assert_eq!(adapter.kind(), ProtocolKind::Connect);
        let caps = adapter.capabilities();
        assert_eq!(caps.protocol, ProtocolKind::Connect);
        assert!(caps.supports("group"));
    }

    #[test]
    fn adapter_starts_with_no_bots() {
        let adapter = ConnectAdapter::new(&ConnectSettings::default());
        assert!(adapter.bot_ids().is_empty());
    }

    #[tokio::test]
    async fn call_without_link_errors_instead_of_faking_success() {
        let adapter = ConnectAdapter::new(&ConnectSettings::default());
        // 关键行为：没有链路时必须报错，不能返回 ok —— 否则插件会误判消息已发出
        assert!(
            adapter
                .call(10001, "send_group_msg", serde_json::json!({}))
                .await
                .is_err()
        );
        assert!(
            adapter
                .call_native(10001, "ping", serde_json::json!({}))
                .await
                .is_err()
        );
    }
}
