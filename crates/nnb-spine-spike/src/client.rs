//! gRPC 客户端与负载发生器（跑在被测进程**之外**，避免把客户端分配算进被测进程内存）。

use std::time::{Duration, Instant};

use nyanyabot_proto::pb::{
    AttachHostRequest, DescribeRequest, HandleRequest, StatusRequest,
    CommandMatch as PbCommandMatch,
};
use nyanyabot_proto::{PluginServiceClient, TokenInterceptor};
use serde_json::{Value, json};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;

pub type Client = PluginServiceClient<InterceptedService<Channel, TokenInterceptor>>;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// 每次调用都新建 Channel —— 用于观测"panic 打掉了哪一层"时区分
/// 「同一条 HTTP/2 连接」与「新连接」。
pub async fn connect(addr: &str, token: &str) -> Result<Client, BoxError> {
    let channel = Channel::from_shared(format!("http://{addr}"))?
        .connect()
        .await?;
    Ok(PluginServiceClient::with_interceptor(
        channel,
        TokenInterceptor::new(token),
    ))
}

pub fn status_str(e: &tonic::Status) -> String {
    format!("{:?}: {}", e.code(), e.message())
}

pub async fn describe_raw(client: &mut Client) -> Result<Vec<u8>, tonic::Status> {
    Ok(client.describe(DescribeRequest {}).await?.into_inner().descriptor_json)
}

pub async fn describe(client: &mut Client) -> Result<usize, tonic::Status> {
    Ok(describe_raw(client).await?.len())
}

pub async fn attach_host(
    client: &mut Client,
    host_addr: &str,
    host_token: &str,
    plugin_id: &str,
) -> Result<(), tonic::Status> {
    client
        .attach_host(AttachHostRequest {
            host_addr: host_addr.to_string(),
            token: host_token.to_string(),
            plugin_id: plugin_id.to_string(),
        })
        .await?;
    Ok(())
}

/// 构造一次 Handle 请求。
///
/// `payload_bytes` 决定 `content` 的填充长度（对应上一轮的"大报文 Handle"）；
/// `with_match=false` 时**不**带 `match` 字段，强制 handler 走 `regex::Regex::new`
/// 逐次编译的那条分支（与 echo `main.rs:150-155` 的真实开销一致）。
pub fn handle_request(payload_bytes: usize, with_match: bool, trace_id: &str) -> HandleRequest {
    let content = format!("/spike {}", "x".repeat(payload_bytes));
    let event: Value = json!({
        "post_type": "message",
        "message_type": "private",
        "user_id": 10001i64,
        "group_id": Value::Null,
        "self_id": 20001i64,
        "content": content,
        "raw_message": content
    });
    HandleRequest {
        listener_id: "spike.cmd".to_string(),
        event_raw_json: serde_json::to_vec(&event).unwrap_or_default(),
        r#match: if with_match {
            Some(PbCommandMatch {
                full: format!("/spike {}", "y".repeat(payload_bytes)),
                groups: vec![],
            })
        } else {
            None
        },
        trace_id: trace_id.to_string(),
    }
}

pub async fn handle(
    client: &mut Client,
    payload_bytes: usize,
    with_match: bool,
    trace_id: &str,
) -> Result<usize, tonic::Status> {
    let req = handle_request(payload_bytes, with_match, trace_id);
    let resp = client.handle(req).await?.into_inner();
    Ok(resp.result_json.len())
}

pub async fn status(client: &mut Client) -> Result<String, tonic::Status> {
    Ok(client.status(StatusRequest {}).await?.into_inner().status)
}

/// manifest 每行：`<addr> <token>`。对每个目标并发打同样的负载。
pub struct BenchTarget {
    pub index: usize,
    pub addr: String,
    pub token: String,
}

pub fn parse_manifest(text: &str) -> Vec<BenchTarget> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let mut it = line.split_whitespace();
            let addr = it.next()?.to_string();
            let token = it.next()?.to_string();
            let index = it.next().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
            Some(BenchTarget { index, addr, token })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub async fn bench_all(
    targets: Vec<BenchTarget>,
    calls: usize,
    payload_bytes: usize,
    with_match: bool,
    hold: Duration,
    host: Option<(String, String)>,
) -> Result<(), BoxError> {
    let mut tasks = Vec::new();
    for t in targets {
        let host = host.clone();
        tasks.push(tokio::spawn(async move {
            let label = format!("target#{} {}", t.index, t.addr);
            let mut client = match connect(&t.addr, &t.token).await {
                Ok(c) => c,
                Err(e) => {
                    println!("BENCH {label} CONNECT-FAIL {e}");
                    return;
                }
            };
            match describe(&mut client).await {
                Ok(n) => println!("BENCH {label} describe_bytes={n}"),
                Err(e) => println!("BENCH {label} describe-FAIL {}", status_str(&e)),
            }
            if let Some((ha, ht)) = host {
                match attach_host(&mut client, &ha, &ht, "spike").await {
                    Ok(()) => println!("BENCH {label} attach-host=ok"),
                    Err(e) => println!("BENCH {label} attach-host=FAIL {}", status_str(&e)),
                }
            }
            let started = Instant::now();
            let (mut ok, mut ignored_or_err) = (0usize, 0usize);
            let mut first_err = String::new();
            for i in 0..calls {
                let trace = format!("bench-{}-{i}", t.index);
                match handle(&mut client, payload_bytes, with_match, &trace).await {
                    Ok(_) => ok += 1,
                    Err(e) => {
                        ignored_or_err += 1;
                        if first_err.is_empty() {
                            first_err = status_str(&e);
                        }
                    }
                }
            }
            let ms = started.elapsed().as_millis();
            println!(
                "BENCH {label} calls={calls} ok={ok} err={ignored_or_err} ms={ms}{} ",
                if first_err.is_empty() {
                    String::new()
                } else {
                    format!(" first_err=[{first_err}]")
                }
            );
            // 让 HTTP/2 连接保持打开，便于外层脚本在"连接已建立 + 处理过流量"的稳态下采样
            tokio::time::sleep(hold).await;
            println!("BENCH {label} connection-closed");
        }));
    }
    for t in tasks {
        let _ = t.await;
    }
    Ok(())
}
