//! OneBot v11 适配器。
//!
//! OneBot v11 是内部枢纽 IR 本身，所以这里**不做任何翻译**：`call` 直接透传给反向
//! WS 服务端，`call_native` 与 `call` 等价（区别只是返回 `data` 字段而非整个
//! [`ApiResponse`]）。

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;

use super::{Capabilities, ProtocolAdapter, ProtocolKind};
use crate::onebot::ob11::ApiResponse;
use crate::onebot::reversews::Server as ReverseWsServer;

/// OneBot v11（反向 WebSocket）适配器。
pub struct OneBotAdapter {
    server: Arc<ReverseWsServer>,
}

impl OneBotAdapter {
    pub fn new(server: Arc<ReverseWsServer>) -> Self {
        Self { server }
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
        self.server.get_bot_ids()
    }

    async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        if self_id != 0 {
            self.server.call_with_bot(self_id, action, params).await
        } else {
            self.server.call(action, params).await
        }
    }

    async fn call_native(&self, self_id: i64, action: &str, params: Value) -> Result<Value> {
        let resp = self.call(self_id, action, params).await?;
        Ok(resp.data)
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
}
