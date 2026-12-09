//! Satori HTTP API 客户端。
//!
//! 传输约定（`@satorijs/protocol@1.7.0`）：
//!
//! - `POST {http_endpoint}/v1/{method}`，body 即方法参数 JSON，响应体即 `data`
//! - 鉴权头 `Authorization: Bearer {token}`
//! - HTTP 场景额外需要 `X-Platform` 与 `X-Self-ID`
//!
//! 本模块**不支持 TLS**（workspace 的 hyper 只开了 http1 客户端，没有 TLS 连接器）。
//! `https://` / `wss://` 会在建连前被明确拒绝，而不是给出难以定位的握手错误。
//!
//! 错误归一化规则与 [`crate::protocol::ProtocolAdapter::call`] 的约定一致：
//! 网络故障返回 `Err`，HTTP 4xx/5xx 返回 `status="failed"` 的 [`ApiResponse`]。

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;
use tracing::debug;

use crate::onebot::ob11::ApiResponse;

/// HTTP 连接器：`http://` 直连，`https://` 走 rustls（webpki 根证书，无需自备 CA）。
fn build_https_connector() -> HttpsConnector<HttpConnector> {
    HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build()
}

/// Satori HTTP API 客户端。
#[derive(Debug, Clone)]
pub struct SatoriApi {
    /// 配置里的 endpoint，可写 `http://host:port` 或 `ws://host:port`（含 `/v1` 后缀亦可）。
    pub endpoint: String,
    /// 访问令牌，空字符串表示不带 `Authorization`。
    pub token: String,
    /// `X-Platform`，Satori 里通常就是适配器平台名（`qq` / `discord` …）。
    pub platform: String,
    /// `X-Self-ID`，Satori 的 self_id 是字符串。
    pub self_id: String,
}

impl SatoriApi {
    pub fn new(
        endpoint: impl Into<String>,
        token: impl Into<String>,
        platform: impl Into<String>,
        self_id: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            token: token.into(),
            platform: platform.into(),
            self_id: self_id.into(),
        }
    }

    /// 调用一个 Satori API 方法。
    ///
    /// - 2xx：`ApiResponse { status: "ok", retcode: 0, data: <响应体> }`
    /// - 4xx/5xx：`ApiResponse { status: "failed", retcode: <状态码>, msg: <响应体文本> }`
    /// - 连接失败/超时/URL 非法：`Err`
    pub async fn call(&self, method: &str, body: Value) -> Result<ApiResponse> {
        let url = self.method_url(method)?;
        let payload = serde_json::to_vec(&body).context("satori: encode request body")?;

        let mut builder = Request::builder()
            .method(hyper::Method::POST)
            .uri(&url)
            .header(CONTENT_TYPE, "application/json")
            .header("X-Platform", self.platform.as_str())
            .header("X-Self-ID", self.self_id.as_str());
        if !self.token.is_empty() {
            let header = HeaderValue::from_str(&format!("Bearer {}", self.token))
                .context("satori: invalid access_token (not a valid header value)")?;
            builder = builder.header(AUTHORIZATION, header);
        }
        let request = builder
            .body(Full::new(Bytes::from(payload)))
            .context("satori: build request")?;

        let client: Client<HttpsConnector<HttpConnector>, Full<Bytes>> =
            Client::builder(TokioExecutor::new()).build(build_https_connector());
        debug!(method, url = %url, "satori api call");
        let response = client
            .request(request)
            .await
            .with_context(|| format!("satori: POST {url} failed"))?;

        let status = response.status().as_u16();
        let bytes = response
            .into_body()
            .collect()
            .await
            .context("satori: read response body")?
            .to_bytes();
        Ok(normalize_response(status, &bytes))
    }

    /// `POST` 目标 URL：`{http_base}/v1/{method}`。
    pub fn method_url(&self, method: &str) -> Result<String> {
        Ok(format!(
            "{}/v1/{}",
            self.http_base()?,
            method.trim_start_matches('/')
        ))
    }

    /// 事件流 URL：`{ws_base}/v1/events`。
    pub fn events_url(&self) -> Result<String> {
        Ok(format!("{}/v1/events", self.ws_base()?))
    }

    /// 把 endpoint 归一化成纯 http 基址（无尾斜杠、无 `/v1` 后缀）。
    pub fn http_base(&self) -> Result<String> {
        let (scheme, host) = split_endpoint(&self.endpoint)?;
        match scheme.as_str() {
            // ws / http 都表示同一台 HTTP 服务；wss / https 走 TLS。
            "http" | "ws" => Ok(format!("http://{host}")),
            "https" | "wss" => Ok(format!("https://{host}")),
            other => bail!("satori: unsupported endpoint scheme '{other}'"),
        }
    }

    /// 把 endpoint 归一化成纯 ws 基址。
    pub fn ws_base(&self) -> Result<String> {
        let (scheme, host) = split_endpoint(&self.endpoint)?;
        match scheme.as_str() {
            "http" | "ws" => Ok(format!("ws://{host}")),
            "https" | "wss" => Ok(format!("wss://{host}")),
            other => bail!("satori: unsupported endpoint scheme '{other}'"),
        }
    }
}

/// 拆分 `scheme://host[:port][/v1][/]`，返回小写 scheme 与去掉后缀的 host 部分。
fn split_endpoint(endpoint: &str) -> Result<(String, String)> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        bail!("satori: endpoint is empty");
    }
    let (scheme, rest) = endpoint.split_once("://").ok_or_else(|| {
        anyhow!("satori: endpoint must start with a scheme (http:// or ws://), got '{endpoint}'")
    })?;
    let scheme = scheme.trim().to_ascii_lowercase();
    let mut host = rest.trim_end_matches('/');
    if let Some(stripped) = host.strip_suffix("/v1") {
        host = stripped.trim_end_matches('/');
    }
    if host.is_empty() {
        bail!("satori: endpoint '{endpoint}' has no host");
    }
    Ok((scheme, host.to_string()))
}

/// HTTP 响应归一化（纯函数，便于单测）。
fn normalize_response(status: u16, body: &[u8]) -> ApiResponse {
    let text = String::from_utf8_lossy(body).to_string();
    if (200..300).contains(&status) {
        // Satori 的 2xx 响应体直接就是 `data`；空体视为 null。
        let data = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.clone()))
        };
        ApiResponse {
            status: "ok".to_string(),
            retcode: 0,
            data,
            ..Default::default()
        }
    } else {
        ApiResponse {
            status: "failed".to_string(),
            retcode: i64::from(status),
            msg: text,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use serde_json::json;

    fn api(endpoint: &str) -> SatoriApi {
        SatoriApi::new(endpoint, "tok", "qq", "10001")
    }

    #[test]
    fn base_url_normalization() {
        for raw in [
            "http://127.0.0.1:5140",
            "http://127.0.0.1:5140/",
            "http://127.0.0.1:5140/v1",
            "http://127.0.0.1:5140/v1/",
            "ws://127.0.0.1:5140",
        ] {
            assert_eq!(api(raw).http_base().unwrap(), "http://127.0.0.1:5140");
            assert_eq!(api(raw).ws_base().unwrap(), "ws://127.0.0.1:5140");
        }
        assert_eq!(
            api("http://127.0.0.1:5140")
                .method_url("message.create")
                .unwrap(),
            "http://127.0.0.1:5140/v1/message.create"
        );
        assert_eq!(
            api("http://127.0.0.1:5140").events_url().unwrap(),
            "ws://127.0.0.1:5140/v1/events"
        );
    }

    #[test]
    fn tls_endpoints_are_supported() {
        // https / wss 现在都受支持，且会归一化成对应的 TLS 基址。
        assert_eq!(
            api("https://example.com").http_base().unwrap(),
            "https://example.com"
        );
        assert_eq!(
            api("wss://example.com").http_base().unwrap(),
            "https://example.com"
        );
        assert_eq!(
            api("https://example.com").ws_base().unwrap(),
            "wss://example.com"
        );
        assert_eq!(
            api("wss://example.com").ws_base().unwrap(),
            "wss://example.com"
        );

        // 缺 scheme / 空串仍然要报错。
        assert!(api("127.0.0.1:5140").http_base().is_err());
        assert!(api("  ").http_base().is_err());
    }

    #[test]
    fn http_error_normalization() {
        let ok = normalize_response(200, br#"{"id":"abc"}"#);
        assert_eq!(ok.status, "ok");
        assert_eq!(ok.retcode, 0);
        assert_eq!(ok.data["id"], "abc");

        let empty = normalize_response(204, b"");
        assert_eq!(empty.status, "ok");
        assert_eq!(empty.data, Value::Null);

        let bad = normalize_response(400, b"invalid channel");
        assert_eq!(bad.status, "failed");
        assert_eq!(bad.retcode, 400);
        assert_eq!(bad.msg, "invalid channel");
        assert_eq!(bad.data, Value::Null);

        let gated = normalize_response(401, b"unauthorized");
        assert_eq!(gated.retcode, 401);
        let broken = normalize_response(500, b"<html>boom</html>");
        assert_eq!(broken.retcode, 500);
        assert_eq!(broken.status, "failed");
    }

    async fn echo_headers(headers: HeaderMap, body: String) -> impl IntoResponse {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        axum::Json(json!({
            "platform": header("x-platform"),
            "self_id": header("x-self-id"),
            "authorization": header("authorization"),
            "body": parsed,
        }))
    }

    async fn reject() -> impl IntoResponse {
        (axum::http::StatusCode::BAD_REQUEST, "bad method")
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn posts_v1_method_with_satori_headers() {
        let app = Router::new()
            .route("/v1/message.create", post(echo_headers))
            .route("/v1/message.delete", post(reject));
        let base = serve(app).await;
        let client = SatoriApi::new(base, "secret", "qq", "10001");

        let resp = client
            .call("message.create", json!({"channel_id":"9","content":"hi"}))
            .await
            .expect("call");
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.data["platform"], "qq");
        assert_eq!(resp.data["self_id"], "10001");
        assert_eq!(resp.data["authorization"], "Bearer secret");
        assert_eq!(resp.data["body"]["content"], "hi");

        let resp = client
            .call("message.delete", json!({"message_id":"1"}))
            .await
            .expect("call");
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, 400);
        assert_eq!(resp.msg, "bad method");
    }

    #[tokio::test]
    async fn connection_failure_is_err() {
        // 端口 1 上没有服务 → 传输层故障必须返回 Err 而不是 API 失败。
        let client = SatoriApi::new("http://127.0.0.1:1", "", "qq", "1");
        assert!(client.call("login.get", json!({})).await.is_err());
    }

    // ─────────────────────────────────────────────────────────────────────────
    // endpoint 解析：每一种失败模式必须有**自己**的诊断文案
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn a_schemeless_endpoint_names_the_missing_scheme() {
        // 配置里最常犯的错就是漏掉 `http://`。若统一报 "invalid url"，运维会去查
        // 端口、防火墙、路由，而不是回头看自己那一行配置。
        for raw in ["127.0.0.1:5140", "localhost:5140"] {
            let err = api(raw)
                .http_base()
                .expect_err("缺 scheme 必须在解析阶段就拒绝");
            assert_eq!(
                err.to_string(),
                format!(
                    "satori: endpoint must start with a scheme (http:// or ws://), got '{raw}'"
                ),
                "错误里必须回显原值，否则多 bot 配置下不知道改哪一行"
            );
        }
    }

    #[test]
    fn a_blank_endpoint_says_empty_rather_than_missing_scheme() {
        // 空串同样「缺 scheme」，但诊断必须区分开：
        // "endpoint is empty" 指向「这一项根本没填」，是另一种修复动作。
        for raw in ["", "   ", "\t"] {
            let err = api(raw)
                .http_base()
                .expect_err("空 endpoint 必须拒绝，不能拼出相对 URL");
            assert_eq!(err.to_string(), "satori: endpoint is empty");
        }
    }

    #[test]
    fn an_unsupported_scheme_is_quoted_verbatim_after_lowercasing() {
        // 本模块只认 http/ws/https/wss。报 "invalid endpoint" 毫无信息量，
        // 报出 scheme 名才知道要替换协议前缀；大小写折叠后才能匹配分支。
        let err = api("ftp://127.0.0.1:21")
            .http_base()
            .expect_err("ftp 不是受支持的传输");
        assert_eq!(err.to_string(), "satori: unsupported endpoint scheme 'ftp'");
        // ws_base 与 http_base 必须共用同一份判定：否则会出现「能取 ws 基址、
        // 取 http 基址才报错」这种半残状态，事件流连上了而 API 全挂。
        let err = api("FTP://127.0.0.1:21")
            .ws_base()
            .expect_err("大写 FTP 折叠后同样不受支持");
        assert_eq!(err.to_string(), "satori: unsupported endpoint scheme 'ftp'");
    }

    #[test]
    fn a_scheme_with_no_authority_is_rejected_as_missing_host() {
        // `http://` 能通过 scheme 检查，但拼出来是 `http:///v1/x`——
        // 语法合法却无意义，故障会漂到连接层变成「主机名为空」。
        let err = api("http://")
            .http_base()
            .expect_err("只有 scheme 没有 host 必须拒绝");
        assert_eq!(err.to_string(), "satori: endpoint 'http://' has no host");

        let err = api("ws:///").http_base().expect_err("纯斜杠同样没有 host");
        assert_eq!(err.to_string(), "satori: endpoint 'ws:///' has no host");
    }

    #[test]
    fn scheme_case_is_folded_but_the_host_is_left_verbatim() {
        // scheme 必须折叠大小写才能命中 `http | ws` 分支；host 原样保留——
        // 大小写可能在某些网关的虚拟主机名里有意义，这里没权改。
        assert_eq!(
            api("HTTP://NapCat.Local:5140").http_base().unwrap(),
            "http://NapCat.Local:5140"
        );
        assert_eq!(
            api("Wss://NapCat.Local:5140").ws_base().unwrap(),
            "wss://NapCat.Local:5140"
        );
    }

    #[test]
    fn surrounding_whitespace_is_tolerated_because_yaml_values_lie() {
        // `"http://127.0.0.1:5140 "` 这种尾随空格在 yaml 里极常见。若不在
        // split_once 之前 trim，host 会带上空格，最后表现为一次 DNS 解析失败——
        // 一个和真正原因毫无关系的报错。
        assert_eq!(
            api("  http://127.0.0.1:5140  ").http_base().unwrap(),
            "http://127.0.0.1:5140"
        );
        assert_eq!(
            api("\tws://127.0.0.1:5140\n").ws_base().unwrap(),
            "ws://127.0.0.1:5140"
        );
    }

    #[test]
    fn only_one_v1_suffix_is_stripped_from_the_endpoint() {
        // 归一化刻意只做**一次** strip（`if let Some`，不是 while）。
        // `/v1/v1` 多半是误配，静默递归剥到底会拼出指向别处的 URL。
        // 这条按实现锁定：将来若改成循环剥，测试变红代表行为变更，需要评审。
        assert_eq!(
            api("http://h:1/v1/v1").http_base().unwrap(),
            "http://h:1/v1"
        );
        assert_eq!(
            api("http://h:1/v1/v1")
                .method_url("message.create")
                .unwrap(),
            "http://h:1/v1/v1/message.create"
        );
    }

    #[test]
    fn runs_of_trailing_slashes_collapse_to_a_single_base() {
        // 尾斜杠的条数不得影响拼出来的 URL：`http://h//` 若原样保留就会拼成
        // `http://h///v1/x`，而很多实现把多斜杠路径当成另一个路由而 404。
        // `/v1//` 要一起认：先剥斜杠再剥 v1，顺序反了就剥不掉。
        for raw in [
            "http://h:1/",
            "http://h:1///",
            "http://h:1/v1//",
            "http://h:1/v1///",
        ] {
            assert_eq!(api(raw).http_base().unwrap(), "http://h:1", "{raw}");
        }
    }

    #[test]
    fn a_leading_slash_on_the_method_never_doubles_the_separator() {
        // Satori 官方文档把方法写成 `/message.create`，调用方照抄很自然。
        // trim_start_matches 会剥掉**所有**前导斜杠，所以不会拼出 `//v1//x`。
        let plain = api("http://h:1").method_url("message.create").unwrap();
        assert_eq!(plain, "http://h:1/v1/message.create");
        assert_eq!(
            api("http://h:1").method_url("/message.create").unwrap(),
            plain,
            "带一个前导斜杠必须与不带拼出同一个 URL"
        );
        assert_eq!(
            api("http://h:1").method_url("///message.create").unwrap(),
            plain,
            "多个前导斜杠同样只剥不叠"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // normalize_response：2xx 窗口与「body 形状不可信」的现实
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn the_ok_window_is_exactly_2xx_and_no_wider() {
        // `(200..300).contains(&status)` 是半开区间，两端都要钉住。
        // 302 若被判成功，data 会是重定向页的 HTML，插件索引 ["id"] 得到 null，
        // 故障被推到离根因更远的地方才暴露。
        let below = normalize_response(199, b"{}");
        assert_eq!(below.status, "failed");
        assert_eq!(below.retcode, 199);

        let exact = normalize_response(200, b"{}");
        assert_eq!(exact.status, "ok");
        assert_eq!(exact.retcode, 0);

        let last_ok = normalize_response(299, b"{}");
        assert_eq!(last_ok.status, "ok", "299 是 2xx 的最后一格");

        let first_bad = normalize_response(300, b"{}");
        assert_eq!(first_bad.status, "failed", "300 已落在窗口外");
        assert_eq!(first_bad.retcode, 300);
        assert_eq!(normalize_response(302, b"{}").retcode, 302);
    }

    #[test]
    fn satori_keeps_the_http_status_positive_in_retcode() {
        // 与 `onebot/httpapi.rs` 的 `-i64::from(status)` 恰好相反：Satori 直接把
        // HTTP 状态码放进 retcode。两个协议各有一套 retcode 约定，插件若跨协议
        // 用「retcode<0 表示传输故障」来判断就会误判，所以两边分别钉死。
        let resp = normalize_response(503, b"draining");
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, 503, "Satori 侧的 HTTP 失败码是正数");
        assert_eq!(resp.msg, "draining", "响应体必须原样进 msg 供排查");
        assert_eq!(resp.data, Value::Null, "失败响应不得携带 data");
        assert_eq!(resp.echo, "", "失败响应不填 echo");
        assert_eq!(resp.wording, "");
    }

    #[test]
    fn a_non_json_success_body_degrades_to_a_string_not_an_error() {
        // 部分适配器把纯文本当 2xx 正文吐出来。契约：不 panic、也不改判失败，
        // 退化成 Value::String，把「内容对不对」留给调用方判断——
        // 在传输层直接报错会丢掉服务端给的那句话。
        let resp = normalize_response(200, b"hello");
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.data, Value::String("hello".into()));
    }

    #[test]
    fn whitespace_only_success_body_becomes_null_not_an_empty_string() {
        // 空体归一成 Null 才能表达「这个方法就没有返回体」。若退化成 ""，
        // 插件里 `data["id"]` 会去索引一个字符串，得到 Null 而不是明确缺字段。
        assert_eq!(normalize_response(200, b"").data, Value::Null);
        assert_eq!(normalize_response(200, b"   ").data, Value::Null);
        assert_eq!(normalize_response(200, b"\n\t ").data, Value::Null);
    }

    #[test]
    fn a_json_scalar_body_is_kept_as_its_own_type() {
        // Satori 允许 data 是裸标量。三条容易混淆的路径要钉住：
        // JSON 字符串 `"ok"` 与裸文本 `ok` 收敛成同一个值；
        // `42` 必须还是数字（转成字符串会让插件的算术/比较静默失真）；
        // 字面量 `null` 不能被当成「解析失败」。
        assert_eq!(normalize_response(200, br#""ok""#).data, json!("ok"));
        assert_eq!(normalize_response(200, b"ok").data, json!("ok"));
        assert_eq!(normalize_response(200, b"42").data, json!(42));
        assert_eq!(normalize_response(200, b"true").data, json!(true));
        assert_eq!(normalize_response(200, b"null").data, Value::Null);
    }

    #[test]
    fn undecodable_bytes_never_panic_and_never_vanish() {
        // 响应体走 `String::from_utf8_lossy`：非法 UTF-8 变 U+FFFD，绝不 panic。
        // 协议端可能返回 gzip 二进制或 GBK 文本，一个坏响应不能打挂宿主任务。
        let raw = [0xFFu8, 0xFE, 0x41];
        let ok = normalize_response(200, &raw);
        assert_eq!(ok.status, "ok");
        assert_eq!(
            ok.data,
            Value::String("\u{FFFD}\u{FFFD}A".into()),
            "每个非法字节各替换成一个 U+FFFD，可打印部分必须保留"
        );
        let bad = normalize_response(400, &raw);
        assert_eq!(bad.msg, "\u{FFFD}\u{FFFD}A", "失败分支同样不得丢字节");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // call()：请求构造阶段的安全边界
    // ─────────────────────────────────────────────────────────────────────────

    /// Reports whether `Authorization` was **present**, not merely its value:
    /// an absent header and an empty one must not look identical here.
    async fn report_auth_presence(headers: HeaderMap) -> impl IntoResponse {
        axum::Json(json!({ "present": headers.contains_key(AUTHORIZATION) }))
    }

    #[tokio::test]
    async fn an_empty_token_omits_the_authorization_header_entirely() {
        // 发 `Authorization: Bearer `（空值）会被部分 Satori 实现判成「带了个坏
        // token」而回 401，比压根不带更糟。所以空 token 的契约是**不发送该头**。
        let app = Router::new()
            .route("/v1/login.get", post(report_auth_presence))
            .route("/v1/send_message", post(echo_headers));
        let base = serve(app).await;
        let client = SatoriApi::new(base, "", "qq", "10001");

        let resp = client
            .call("login.get", json!({}))
            .await
            .expect("空 token 是合法配置，不应报错");
        assert_eq!(resp.status, "ok");
        assert_eq!(
            resp.data["present"],
            json!(false),
            "空 token 时 Authorization 头必须缺席而不是空值"
        );

        // 另两个标识头不受 token 影响：缺了 Satori 会把请求挂到默认适配器上，
        // 表现为「消息发出去了，但发到了另一个平台/账号」。
        let resp = client
            .call("send_message", json!({"content": "hi"}))
            .await
            .expect("call");
        assert_eq!(resp.data["platform"], "qq");
        assert_eq!(resp.data["self_id"], "10001");
        assert_eq!(resp.data["authorization"], "");
    }

    #[tokio::test]
    async fn a_token_with_a_newline_is_refused_not_turned_into_header_injection() {
        // 最要紧的一条：token 来自配置文件。若里面混进 `\n`，拼出的
        // `Bearer x\nX-Injected: 1` 就成了**额外请求头**（header splitting）。
        // 契约是在建请求阶段就以 invalid header value 失败，请求绝不发出。
        // endpoint 指向无人监听的 127.0.0.1:1 —— 万一实现改成「先发再校验」，
        // 错误会变成连接失败文案，这条会立刻变红而不是静默放行。
        let client = SatoriApi::new("http://127.0.0.1:1", "a\r\nX-Injected: 1", "qq", "1");
        let err = client
            .call("login.get", json!({}))
            .await
            .expect_err("含 CR/LF 的 token 必须被拒");
        assert_eq!(
            err.to_string(),
            "satori: invalid access_token (not a valid header value)"
        );
    }

    #[tokio::test]
    async fn a_malformed_endpoint_fails_before_any_socket_is_opened() {
        // 归一化错误必须在建连之前冒泡，且文案要一眼指向**配置**，
        // 不能是「连接被拒/超时」这种把排查引向网络的措辞。
        let client = SatoriApi::new("127.0.0.1:5140", "tok", "qq", "1");
        let err = client
            .call("login.get", json!({}))
            .await
            .expect_err("非法 endpoint 必须拒绝");
        assert_eq!(
            err.to_string(),
            "satori: endpoint must start with a scheme (http:// or ws://), got '127.0.0.1:5140'"
        );
        // `?` 原样上抛，不带发送阶段的 context；出现 "POST" 就说明已经走到发送。
        assert!(
            !format!("{err:#}").contains("POST"),
            "错误链里不该出现 POST，说明根本没走到发送阶段，实际：{err:#}"
        );
    }
}
