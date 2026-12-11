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

    // ==================== 解码原语 ====================

    #[test]
    fn hex_decode_boundaries() {
        assert_eq!(hex_decode("").expect("空串合法"), Vec::<u8>::new());
        assert_eq!(hex_decode("00ff").expect("小写"), vec![0x00, 0xFF]);
        assert_eq!(hex_decode("00FF").expect("大写等价"), vec![0x00, 0xFF]);
        // 两侧空白允许（配置文件里常见）
        assert_eq!(hex_decode(" 00ff\n").expect("trim"), vec![0x00, 0xFF]);
        // 奇数长度必须拒绝，而不是把尾巴丢掉（丢掉会得到一个不同的 key_id）
        let err = hex_decode("00f").expect_err("奇数长度应报错");
        assert!(err.to_string().contains("even length"), "{err}");
        // 内部空白与非法字符
        hex_decode("00 ff").expect_err("内部空白应拒绝");
        hex_decode("0x0011").expect_err("0x 前缀不被接受");
        hex_decode("gghh").expect_err("非十六进制字符应拒绝");
        // 解码错误文案不该把整串 key_id 打出来（key_id 虽是明文，但同一函数用于其它材料）
        let err = hex_decode("zzzzzzzzzzzzzzzz").expect_err("应拒绝");
        assert!(
            !err.to_string().contains("zzzzzzzz"),
            "错误文案泄露输入：{err}"
        );
    }

    #[test]
    fn b64_decode_requires_canonical_padding() {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode([1u8; 32]);
        assert_eq!(b64_decode(&encoded).expect("合法 base64").len(), 32);
        // 两侧空白允许
        assert_eq!(
            b64_decode(&format!("  {encoded}\n"))
                .expect("trim 后合法")
                .len(),
            32
        );
        // 空串解出空字节（长度校验留给调用方）
        assert!(b64_decode("").expect("空串合法").is_empty());
        // 内部空白、缺 padding、多余字符都必须失败：
        // 宽容的 base64 解析会让同一份配置解出不同的密钥字节。
        b64_decode(&format!("{} {}", &encoded[..10], &encoded[10..])).expect_err("内部空白应拒绝");
        b64_decode(encoded.trim_end_matches('=')).expect_err("缺 padding 应拒绝");
        let err = b64_decode("*").expect_err("非法字符应拒绝");
        assert!(err.to_string().contains("invalid base64"), "{err}");
    }

    // ==================== 私钥文件读取 ====================

    fn write_identity(dir: &tempfile::TempDir, content: &str) -> String {
        let path = dir.path().join("identity.key");
        std::fs::write(&path, content).expect("写入私钥文件");
        path.display().to_string()
    }

    #[test]
    fn read_identity_accepts_bare_base64_with_comments_and_whitespace() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let key = base64::engine::general_purpose::STANDARD.encode([3u8; 32]);

        // 裸 base64 + 尾随换行
        let path = write_identity(&dir, &format!("{key}\n"));
        assert_eq!(read_identity(&path).expect("裸 base64"), vec![3u8; 32]);

        // keygen 输出的 `private_key = "..."` 形式
        let path = write_identity(
            &dir,
            &format!("# generated by nyanyabot-connect keygen\nprivate_key = \"{key}\"\n"),
        );
        assert_eq!(read_identity(&path).expect("kv 形式"), vec![3u8; 32]);

        // 等号两侧无空格、无引号也要能吃下
        let path = write_identity(&dir, &format!("private_key={key}\n"));
        assert_eq!(read_identity(&path).expect("紧凑 kv"), vec![3u8; 32]);
        let path = write_identity(&dir, &format!("private_key = {key}\n"));
        assert_eq!(read_identity(&path).expect("无引号 kv"), vec![3u8; 32]);
    }

    #[test]
    fn read_identity_ignores_commented_out_keys_and_takes_the_first_real_one() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let good = base64::engine::general_purpose::STANDARD.encode([5u8; 32]);
        let commented = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);

        // `#` 行里带 private_key 必须被跳过：用户注释掉旧密钥时不能误用
        let path = write_identity(
            &dir,
            &format!("# private_key = \"{commented}\"\nprivate_key = \"{good}\"\n"),
        );
        assert_eq!(read_identity(&path).expect("应取未注释那行"), vec![5u8; 32]);

        // 多行都合法时取第一行（行为要可预期，不能随文件写入顺序漂移）
        let second = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let path = write_identity(
            &dir,
            &format!("private_key = \"{good}\"\nprivate_key = \"{second}\"\n"),
        );
        assert_eq!(read_identity(&path).expect("取第一行"), vec![5u8; 32]);
    }

    #[test]
    fn read_identity_fails_loudly_instead_of_guessing() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().expect("tempdir");

        // 未配置路径
        let err = read_identity("").expect_err("空路径必须报错");
        assert!(err.to_string().contains("not configured"), "{err}");

        // 文件不存在：错误里带路径与 io 原因，便于运维定位
        let missing = dir.path().join("nope.key").display().to_string();
        let err = read_identity(&missing).expect_err("缺文件必须报错");
        assert!(err.to_string().contains("nope.key"), "{err}");

        // 长度不对：必须是 32 字节
        let short = base64::engine::general_purpose::STANDARD.encode([1u8; 31]);
        let path = write_identity(&dir, &short);
        let err = read_identity(&path).expect_err("31 字节必须报错");
        assert!(
            err.to_string().contains("must be 32 bytes, got 31"),
            "{err}"
        );
        // 长度错误只能泄露长度，绝不泄露密钥内容
        assert!(
            !err.to_string().contains(&short),
            "错误文案不得回显密钥：{err}"
        );

        // 不是 base64
        let path = write_identity(&dir, "这不是 base64 !!");
        let err = read_identity(&path).expect_err("非法 base64 必须报错");
        assert!(err.to_string().contains("not valid base64"), "{err}");

        // 前缀相似但不是 private_key 的行：不能被当成密钥，必须落到裸 base64 分支后失败
        let path = write_identity(&dir, "private_keyX = \"AAAA\"");
        read_identity(&path).expect_err("近似键名不得被接受");
    }

    // ==================== peers 表 ====================

    #[test]
    fn a_duplicate_key_id_silently_replaces_the_earlier_peer() {
        // 现状（值得警惕）：peer_index 用 collect 建表，同一 key_id 后出现的
        // 条目会**覆盖**先出现的。运维若误加一条 key_id 相同但公钥/PSK 不同的
        // peer，前一个端点会被静顶掉而不是报错。
        let mut settings = ConnectSettings::default();
        let mut first = sample_peer();
        first.public_key = base64::engine::general_purpose::STANDARD.encode([1u8; PUBLIC_KEY_LEN]);
        let mut second = sample_peer();
        second.public_key = base64::engine::general_purpose::STANDARD.encode([2u8; PUBLIC_KEY_LEN]);
        settings.peers.push(first.clone());
        settings.peers.push(second.clone());

        let index = settings.peer_index();
        assert_eq!(index.len(), 1, "同一 key_id 只留一条");
        let kept = index
            .get(&first.key_id_bytes().expect("key_id"))
            .expect("应有条目");
        assert_eq!(
            kept.public_key, second.public_key,
            "覆盖方向必须是后者胜出（可预期，不能随机）"
        );
        // find_peer 是线性查找，取**前者**——与 peer_index 的顺序语义不一致，
        // 调用方必须知道自己用的是哪张表。
        assert_eq!(
            settings
                .find_peer(&first.key_id_bytes().unwrap())
                .unwrap()
                .public_key,
            first.public_key,
            "find_peer 取的是列表里的第一条"
        );
    }

    #[test]
    fn malformed_peers_are_inert_not_fatal() {
        // 一条写坏的 peer 不能把整张表废掉，也不能被匹配上
        let mut settings = ConnectSettings::default();
        settings.peers.push(sample_peer());
        let mut broken = sample_peer();
        broken.key_id = "to-short".to_string();
        settings.peers.push(broken.clone());
        let mut broken_b64 = sample_peer();
        broken_b64.key_id = "aabbccddeeff0011".to_string();
        broken_b64.public_key = "!!!not base64!!!".to_string();
        settings.peers.push(broken_b64.clone());

        let index = settings.peer_index();
        // peer_index 只要求 key_id 能解码；公钥/PSK 写坏的条目**照样进表**。
        // 也就是说白名单阶段不会因为密钥损坏而拒绝，失败被推到握手期的 Noise 阶段；
        // 而 spawn 里给 ServerState 的 peers 表则要求三件材料全部合法。
        // 两张表的判据不同，改动任何一张都必须同步看另一张。
        assert_eq!(index.len(), 2, "只有 key_id 非法的那条被剔除");
        assert!(
            index.contains_key(&broken_b64.key_id_bytes().expect("key_id 本身合法")),
            "公钥损坏但 key_id 合法的条目仍在索引里"
        );

        // find_peer 对畸形 key_id 直接跳过（解码失败按不匹配处理）
        assert!(settings.find_peer(b"to-short").is_none());
        assert!(
            settings
                .find_peer(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x00, 0x11])
                .is_some(),
            "key_id 合法但公钥写坏的条目仍应按 key_id 命中（密钥校验发生在握手期）"
        );

        // spawn 的 peers 表要求三件材料都合法，因此坏条目会被剔除而不是让启动失败
        let adapter = Arc::new(ConnectAdapter::new(&settings));
        let err = adapter
            .spawn(Arc::new(|_event| {}), Arc::new(tokio::sync::Notify::new()))
            .expect_err("未配置私钥文件时必须拒绝启动监听");
        assert!(err.to_string().contains("not configured"), "{err}");
    }

    // ==================== 启动与并发契约 ====================

    #[test]
    fn spawn_refuses_to_start_without_a_usable_identity_key() {
        // 这条锁住 app.rs 里 `connect listener not started` 分支的成因：
        // 私钥缺失/读不出 → 只让 connect 不可用，不 bind 端口、不 panic、不拖垮进程。
        use base64::Engine as _;
        let dir = tempfile::tempdir().expect("tempdir");

        let adapter = Arc::new(ConnectAdapter::new(&ConnectSettings::default()));
        let err = adapter
            .spawn(Arc::new(|_event| {}), Arc::new(tokio::sync::Notify::new()))
            .expect_err("默认配置没有私钥");
        assert!(err.to_string().contains("not configured"), "{err}");

        // 私钥长度不对同样拒绝启动（不能带着一个不合法的密钥去监听）
        let settings = ConnectSettings {
            identity_key_file: write_identity(
                &dir,
                &base64::engine::general_purpose::STANDARD.encode([1u8; 16]),
            ),
            ..Default::default()
        };
        let adapter = Arc::new(ConnectAdapter::new(&settings));
        let err = adapter
            .spawn(Arc::new(|_event| {}), Arc::new(tokio::sync::Notify::new()))
            .expect_err("16 字节私钥必须被拒绝");
        assert!(
            err.to_string().contains("must be 32 bytes, got 16"),
            "{err}"
        );
    }

    #[test]
    fn bot_ids_never_blocks_on_the_link_lock() {
        // bot_ids 是同步契约（自机过滤在热路径上调用）。链路锁被写者占住时
        // 必须返回空名单，宁可漏过滤自己也不能阻塞事件循环。
        let adapter = ConnectAdapter::new(&ConnectSettings::default());
        let handle = adapter.link_handle();
        let writer = handle.blocking_write();
        assert!(
            adapter.bot_ids().is_empty(),
            "持写锁期间 bot_ids 必须走 try_read 的降级分支"
        );
        drop(writer);
        assert!(adapter.bot_ids().is_empty(), "无链路时同样是空名单");
    }

    #[tokio::test]
    async fn link_handle_aliases_the_adapter_state() {
        // link_handle 返回的是同一个 Arc：监听器写进去的链路，适配器必须看得见
        let adapter = ConnectAdapter::new(&ConnectSettings::default());
        let handle = adapter.link_handle();
        assert!(Arc::ptr_eq(&handle, &adapter.link), "必须是同一把锁的克隆");
        assert!(adapter.current_link().await.is_none());
        // 句柄写入后适配器立刻可见（server 写、adapter 读的共享约定）
        *handle.write().await = None;
        assert!(adapter.current_link().await.is_none());
    }

    #[test]
    fn settings_deserialise_from_an_empty_object_with_safe_defaults() {
        // app.rs 的 register_protocol 直接把配置段喂给这里：
        // `"connect": {}` 必须是 enabled:false（不能默认开一个 0.0.0.0 监听器）。
        let parsed = serde_json::from_value::<ConnectSettings>(serde_json::json!({}))
            .expect("空对象必须可解析");
        let want = ConnectSettings::default();
        assert!(!parsed.enabled);
        assert_eq!(parsed.listen_addr, want.listen_addr);
        assert_eq!(parsed.path, want.path);
        assert_eq!(parsed.tls_cert, "");
        assert_eq!(parsed.tls_key, "");
        assert_eq!(parsed.identity_key_file, "");
        assert!(parsed.peers.is_empty());
        assert_eq!(parsed.heartbeat_interval_secs, 30);
        assert_eq!(parsed.heartbeat_timeout_secs, 90);
        assert_eq!(parsed.call_timeout_secs, 30);

        // 未知字段容忍；类型写错则由 app.rs 静默忽略整个协议段
        let parsed = serde_json::from_value::<ConnectSettings>(serde_json::json!({
            "enabled": true,
            "future_option": 1,
        }))
        .expect("未知字段不该让配置失败");
        assert!(parsed.enabled);
        serde_json::from_value::<ConnectSettings>(serde_json::json!({"peers": "none"}))
            .expect_err("peers 类型写错应判为配置错误");
    }

    #[test]
    fn peer_serialisation_roundtrip_keeps_the_text_form() {
        // peers 会被写回 config.json：必须保持 hex/base64 的**文本**形态，
        // 不能被序列化成字节数组（那会让用户的配置文件变成不可编辑的二进制清单）
        let peer = sample_peer();
        let value = serde_json::to_value(&peer).expect("ser");
        assert_eq!(value["key_id"], serde_json::json!(peer.key_id));
        assert_eq!(value["public_key"], serde_json::json!(peer.public_key));
        assert_eq!(value["psk"], serde_json::json!(peer.psk));
        let back: ConnectPeer = serde_json::from_value(value).expect("de");
        assert_eq!(back.key_id_bytes().unwrap(), peer.key_id_bytes().unwrap());
        assert_eq!(back.psk_bytes().unwrap(), peer.psk_bytes().unwrap());
    }
}
