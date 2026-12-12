//! 进程内假宿主：只为让插件的 `handle()` 走完整的 HostService 往返。
//!
//! 真实宿主 `crates/nyanyabot/src/pluginhost/host_service.rs` 会校验 `x-nyanyabot-token`
//! 与 token→plugin_id 绑定；本假宿主**不校验**，因为它只服务于内存/隔离实测，
//! 校验逻辑不是被测对象。这一点必须在报告里作为「实测局限」声明。
//!
//! 有了它，本 spike 的负载态就不止是上一轮记录的「gRPC/h2/prost 下界」
//! （见 design-single-plugin-binary-host.md §1.4 的局限声明），
//! 而是包含 `ReportCommandProgress` + `CallOneBot` 两次真实带内往返。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use nyanyabot_proto::HostService;
use nyanyabot_proto::HostServiceServer;
use nyanyabot_proto::pb::{
    CallDependencyRequest, CallDependencyResponse, CallOneBotRequest, CallOneBotResponse,
    GetStatsRequest, GetStatsResponse, ReportCommandProgressRequest,
    ReportCommandProgressResponse,
};
use tonic::{Request, Response, Status};

#[derive(Default)]
pub struct FakeHost {
    onebot_calls: AtomicU64,
    dependency_calls: AtomicU64,
    progress_calls: AtomicU64,
}

impl FakeHost {
    #[allow(dead_code)]
    pub fn total_calls(&self) -> u64 {
        self.onebot_calls.load(Ordering::SeqCst)
            + self.dependency_calls.load(Ordering::SeqCst)
            + self.progress_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl HostService for FakeHost {
    async fn call_one_bot(
        &self,
        request: Request<CallOneBotRequest>,
    ) -> Result<Response<CallOneBotResponse>, Status> {
        self.onebot_calls.fetch_add(1, Ordering::SeqCst);
        let _ = request.into_inner();
        let body = serde_json::json!({"status": "ok", "retcode": 0, "data": {"message_id": 1}});
        Ok(Response::new(CallOneBotResponse {
            response_json: body.to_string().into_bytes(),
        }))
    }

    async fn call_dependency(
        &self,
        request: Request<CallDependencyRequest>,
    ) -> Result<Response<CallDependencyResponse>, Status> {
        self.dependency_calls.fetch_add(1, Ordering::SeqCst);
        let _ = request.into_inner();
        Ok(Response::new(CallDependencyResponse {
            result_json: serde_json::json!({"ok": true}).to_string().into_bytes(),
            error: None,
        }))
    }

    async fn get_stats(
        &self,
        _request: Request<GetStatsRequest>,
    ) -> Result<Response<GetStatsResponse>, Status> {
        Ok(Response::new(GetStatsResponse {
            recv_count: self.onebot_calls.load(Ordering::SeqCst) as i64,
            sent_count: self.progress_calls.load(Ordering::SeqCst) as i64,
            start_time: String::new(),
            uptime: String::new(),
        }))
    }

    async fn report_command_progress(
        &self,
        request: Request<ReportCommandProgressRequest>,
    ) -> Result<Response<ReportCommandProgressResponse>, Status> {
        self.progress_calls.fetch_add(1, Ordering::SeqCst);
        let _ = request.into_inner();
        Ok(Response::new(ReportCommandProgressResponse {}))
    }
}

/// 起假宿主，返回 (监听地址, 服务端句柄)。token 由调用方生成后写进 readiness。
pub async fn bind_fake_host() -> Result<SocketAddr, Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(HostServiceServer::new(FakeHost::default()))
            .serve_with_incoming(incoming)
            .await;
    });
    Ok(addr)
}
