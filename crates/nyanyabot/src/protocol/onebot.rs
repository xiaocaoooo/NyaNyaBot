//! OneBot v11 适配器。
//!
//! OneBot v11 是内部枢纽 IR 本身，所以这里**不做任何翻译**：`call` 直接透传给反向
//! WS 服务端，`call_native` 与 `call` 等价（区别只是返回 `data` 字段而非整个
//! [`ApiResponse`]）。

use std::sync::Arc;

use crate::onebot::transport::OneBotTransports;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;

use super::{BotView, Capabilities, GroupView, ProtocolAdapter, ProtocolKind};
use crate::onebot::ob11::ApiResponse;
use crate::onebot::reversews::Server as ReverseWsServer;

/// OneBot v11（反向 WebSocket）适配器。
pub struct OneBotAdapter {
    server: Arc<ReverseWsServer>,
    /// 多传输集合。为 `None` 时退化为「只有反向 WS」，与既有行为完全一致。
    ///
    /// 刻意做成可选而不是必填：大量既有测试用 `OneBotAdapter::new(server)`
    /// 构造，强制提供 transports 会让它们全部要改，而收益为零。
    transports: Option<Arc<OneBotTransports>>,
}

impl OneBotAdapter {
    pub fn new(server: Arc<ReverseWsServer>) -> Self {
        Self {
            server,
            transports: None,
        }
    }

    /// 带多传输的构造。`call` 会经 [`OneBotTransports`] 按优先级路由，
    /// 使正向 WS / HTTP API 真正参与出站。
    pub fn with_transports(
        server: Arc<ReverseWsServer>,
        transports: Arc<OneBotTransports>,
    ) -> Self {
        Self {
            server,
            transports: Some(transports),
        }
    }

    /// 暴露底层服务端，供 `App` 里依赖反向 WS 的组件（chatlog 群名补全、WebUI、
    /// Dispatcher 的群名解析）继续使用。
    pub fn server(&self) -> &Arc<ReverseWsServer> {
        &self.server
    }
}

#[async_trait]
impl ProtocolAdapter for OneBotAdapter {
    fn kind(&self) -> ProtocolKind {
        ProtocolKind::OneBot
    }

    fn bot_ids(&self) -> Vec<i64> {
        match &self.transports {
            Some(t) => t.all_bot_ids(),
            None => self.server.get_bot_ids(),
        }
    }

    async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        match &self.transports {
            // 有传输集合时按 self_id 与优先级路由，正向 WS / HTTP API 由此生效
            Some(t) => t.call(self_id, action, params).await,
            None => {
                if self_id != 0 {
                    self.server.call_with_bot(self_id, action, params).await
                } else {
                    self.server.call(action, params).await
                }
            }
        }
    }

    async fn call_native(&self, self_id: i64, action: &str, params: Value) -> Result<Value> {
        let resp = self.call(self_id, action, params).await?;
        Ok(resp.data)
    }

    /// OneBot 反向 WS 握手时会拉一次群列表，这是目前唯一具备群名缓存的协议。
    fn group_name(&self, group_id: i64) -> Option<String> {
        self.server.lookup_group_name(group_id)
    }

    /// OneBot 能提供昵称、对端地址与群列表，覆写默认实现以保留这些信息。
    fn bots(&self) -> Vec<BotView> {
        self.server
            .get_bots()
            .into_iter()
            .map(|info| BotView {
                self_id: info.self_id,
                protocol: ProtocolKind::OneBot,
                nickname: info.nickname,
                remote_addr: info.remote_addr,
                connected_at: Some(info.connected_at.to_rfc3339()),
                online: true,
                group_count: info.group_count,
                groups: info
                    .groups
                    .into_iter()
                    .map(|g| GroupView {
                        group_id: g.group_id,
                        group_name: g.group_name,
                        member_count: g.member_count,
                        max_member_count: g.max_member_count,
                    })
                    .collect(),
            })
            .collect()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::new(
            ProtocolKind::OneBot,
            &[
                "group",
                "private",
                "temp",
                "notice",
                "request",
                "meta_event",
                "forward",
                "reaction",
                "file_upload",
                "native_api",
                "cq_code",
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Store;
    use crate::stats::Stats;

    fn adapter() -> OneBotAdapter {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        OneBotAdapter::new(ReverseWsServer::new(store, Stats::new()))
    }

    #[test]
    fn kind_and_capabilities() {
        let a = adapter();
        assert_eq!(a.kind(), ProtocolKind::OneBot);
        let caps = a.capabilities();
        assert_eq!(caps.protocol, ProtocolKind::OneBot);
        assert!(caps.supports("group"));
        assert!(caps.supports("cq_code"));
    }

    #[test]
    fn no_bots_connected_yet() {
        let a = adapter();
        assert!(a.bot_ids().is_empty());
    }

    #[tokio::test]
    async fn call_fails_without_connection() {
        let a = adapter();
        let err = a
            .call(0, "send_group_msg", serde_json::json!({}))
            .await
            .expect_err("没有协议端连接时必须报错");
        // 消息要能被运维一眼看懂，而不是退化成空错误
        assert!(
            err.to_string().contains("no onebot connection"),
            "unexpected: {err}"
        );
    }

    #[tokio::test]
    async fn call_with_unknown_self_id_fails() {
        let a = adapter();
        // 指定了一个没连上来的账号：必须报错，而不是静默回落到别的 bot
        let err = a
            .call(10001, "send_group_msg", serde_json::json!({}))
            .await
            .expect_err("未知 self_id 必须报错");
        assert!(
            err.to_string().contains("bot not connected"),
            "unexpected: {err}"
        );
    }

    #[tokio::test]
    async fn call_native_propagates_connection_error() {
        let a = adapter();
        // call_native 只是从 call 结果里取 data，无连接时同样要报错，
        // 不能静默返回 Value::Null（那会让插件误以为调用成功）。
        assert!(
            a.call_native(0, "get_group_list", serde_json::json!({}))
                .await
                .is_err()
        );
    }
}
