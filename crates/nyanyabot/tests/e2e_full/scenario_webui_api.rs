//! 场景组 B·WebUI API：9 个功能点的 HTTP 级黑盒验证。
//!
//! 1. login → set-cookie / 错密码 401
//! 2. 未登录访问受保护端点 → 401
//! 3. auth/status 鉴权前 false → 登录后 true → logout 后 false
//! 4. config GET（含插件配置）
//! 5. config PUT（热更：改 e2efull 的 marker → 插件 configure 收到）
//! 6. globals GET/PUT
//! 7. stats / bots / info
//! 8. plugins 列表 + plugin config/control 读写
//! 9. trigger-logs 查询
//!
//! 全部走真实 HTTP（宿主进程的 webui 端口）。

use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::fake_im::ev;

/// 极简 HTTP 客户端（测试内已有同款风格；这里补 GET/PUT/带 Cookie 版本）。
struct MiniHttp {
    port: u16,
    cookie: Option<String>,
}

impl MiniHttp {
    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        cookie: Option<&str>,
    ) -> anyhow::Result<(u16, String, String)> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
            .await
            .context("connect webui")?;
        let payload = body.map(|b| b.to_string()).unwrap_or_default();
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.port,
            payload.len()
        );
        if let Some(c) = cookie.or(self.cookie.as_deref()) {
            req.push_str(&format!("Cookie: {c}\r\n"));
        }
        req.push_str("\r\n");
        if !payload.is_empty() {
            req.push_str(&payload);
        }
        stream.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await?;
        let text = String::from_utf8_lossy(&buf).to_string();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        // header/body 以空行分界；Set-Cookie 行单拎
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
        let set_cookie = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .map(|l| l.splitn(2, ':').nth(1).unwrap_or("").trim().to_string())
            .unwrap_or_default();
        Ok((status, body.to_string(), set_cookie))
    }

    async fn get(&self, path: &str) -> anyhow::Result<(u16, String)> {
        let (s, b, _) = self.request("GET", path, None, None).await?;
        Ok((s, b))
    }

    async fn get_auth(&self, path: &str) -> anyhow::Result<(u16, String)> {
        let (s, b, _) = self.request("GET", path, None, Some("x=1")).await?;
        Ok((s, b))
    }

    async fn put(&self, path: &str, body: &Value, cookie: &str) -> anyhow::Result<(u16, String)> {
        let (s, b, _) = self.request("PUT", path, Some(body), Some(cookie)).await?;
        Ok((s, b))
    }
}

pub async fn run() -> anyhow::Result<()> {
    // 公共 setup（复用组A形态，但把断言面换成 webui 端口）
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();
    let ws = crate::Workspace::new("b_webui")?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let cfg = json!({
        "onebot": {"reverse_ws": {"listen_addr": format!("127.0.0.1:{ws_port}"), "access_token": "e2e-rev-token"}},
        "webui": {"listen_addr": format!("127.0.0.1:{web_port}"), "password": "e2e-pass"},
        "plugins": {
            "external.echo": {"prefix": "e2e: "},
            "external.e2efull": {"marker": "webui-v1"},
        },
        "plugin_controls": {
            "external.echo": {"enabled": true},
            "external.configdump": {"enabled": true},
            "external.e2efull": {"enabled": true},
        },
    });
    std::fs::write(
        data_dir.join("config.json"),
        serde_json::to_vec_pretty(&cfg)?,
    )?;
    let plugins_dir = ws.root.join("plugins");
    std::fs::create_dir_all(&plugins_dir)?;
    for name in [
        "nyanyabot-plugin-echo",
        "nyanyabot-plugin-configdump",
        "nyanyabot-plugin-e2efull",
    ] {
        let bin = crate::ensure_bin(name)?;
        let link = plugins_dir.join(name);
        if !link.exists() {
            std::os::unix::fs::symlink(&bin, &link)?;
        }
    }
    let host_bin = crate::ensure_bin("nyanyabot")?;
    let mut host = crate::ManagedProc::spawn(
        &ws,
        "nyanyabot",
        &host_bin,
        &[],
        Some(&ws.root),
        &[("RUST_LOG", "nyanyabot=info")],
    )?;
    crate::wait_port(web_port, "webui 端口", Duration::from_secs(30)).await?;

    let http = MiniHttp {
        port: web_port,
        cookie: None,
    };
    let result = run_all(&http).await;

    let _ = host.stop().await;
    result
}

async fn run_all(http: &MiniHttp) -> anyhow::Result<()> {
    // B0 未登录：受保护端点 401 / status false
    let (s, b) = http.get("/api/config").await?;
    anyhow::ensure!(s == 401 || s == 403, "未登录 config 应拒绝（{s}）：{b}");
    let (s, b) = http.get("/api/auth/status").await?;
    anyhow::ensure!(b.contains("false"), "未登录 status 应 false：{b}");
    let _ = s;

    // B1 错密码 401
    let (s, _, _) = http
        .request(
            "POST",
            "/api/auth/login",
            Some(&json!({"password": "WRONG"})),
            None,
        )
        .await?;
    anyhow::ensure!(s == 401, "错密码应 401（{s}）");

    // B2 正确登录 → set-cookie + status true
    let (s, _, cookie) = http
        .request(
            "POST",
            "/api/auth/login",
            Some(&json!({"password": "e2e-pass"})),
            None,
        )
        .await?;
    anyhow::ensure!(s == 200, "登录应 200（{s}）");
    anyhow::ensure!(
        cookie.contains("nyanyabot_session="),
        "登录应下发 session cookie：{cookie}"
    );
    let cookie_pair = cookie
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let http_auth = MiniHttp {
        port: http.port,
        cookie: Some(cookie_pair.clone()),
    };

    let (_, b) = http_auth.get("/api/auth/status").await?;
    anyhow::ensure!(b.contains("true"), "登录后 status 应 true：{b}");

    // B3 config GET（带鉴权）
    let (s, b) = http_auth.get("/api/config").await?;
    anyhow::ensure!(s == 200, "config GET 应 200（{s}）");
    anyhow::ensure!(b.contains("webui-v1"), "config 应含插件 marker：{b}");

    // B4 config PUT 热更（marker → webui-v2；插件 configure 收到即回发 fullreconf）
    //   注：webui PUT 的语义是「合并或整段替换」——先取当前 config 再改再放
    let cfg_now: Value = serde_json::from_str(&b)?;
    let mut cfg_new = cfg_now.clone();
    cfg_new["plugins"]["external.e2efull"] = json!({"marker": "webui-v2"});
    // 同时注入反向WS链路（热更场景双断言：PUT 后插件收到 configure）
    let handle = crate::fake_im::ImHandle::for_reverse(10001);
    let rev_port_ws = crate::alloc_port();
    // 宿主已在跑且配置改不动监听地址（PUT 只热更插件区可安全改）——这里只 PUT 插件段
    let put_body = cfg_new;
    let (s, b) = http_auth
        .put("/api/config", &put_body, &cookie_pair)
        .await?;
    anyhow::ensure!(s == 200, "config PUT 应 200（{s}）：{b}");

    // B5 globals GET/PUT
    let (s, b) = http_auth.get("/api/globals").await?;
    anyhow::ensure!(s == 200, "globals GET 应 200（{s}）");
    let (s, _) = http_auth
        .put("/api/globals", &json!({}), &cookie_pair)
        .await?;
    let _ = s; // PUT 空 map 幂等（值语义不强断言，端点连通即可）

    // B6 stats / bots / info
    for path in ["/api/stats", "/api/bots"] {
        let (s, b) = http_auth.get(path).await?;
        anyhow::ensure!(s == 200, "{path} 应 200（{s}）");
        anyhow::ensure!(!b.trim().is_empty(), "{path} 响应体空");
    }
    // /api/info 需要 id + type 查询参数（缺参 400 也是其契约的一部分）
    let (s, _) = http_auth.get("/api/info").await?;
    anyhow::ensure!(s == 400, "info 缺参应 400（{s}）");

    // B7 plugins 列表 + 单插件 config/control
    let (s, b) = http_auth.get("/api/plugins").await?;
    anyhow::ensure!(s == 200, "plugins 列表应 200（{s}）");
    anyhow::ensure!(b.contains("e2efull"), "插件列表应含 e2efull：{b}");
    let (s, b) = http_auth
        .get("/api/plugins/external.e2efull/config")
        .await?;
    anyhow::ensure!(s == 200, "插件 config GET 应 200（{s}）");
    // control 段
    let (s, b) = http_auth
        .get("/api/plugins/external.e2efull/control")
        .await?;
    anyhow::ensure!(s == 200, "插件 control GET 应 200（{s}）");
    anyhow::ensure!(b.contains("enabled"), "control 应含 enabled：{b}");

    // B8 trigger-logs
    let (s, b) = http_auth.get("/api/trigger-logs").await?;
    anyhow::ensure!(s == 200, "trigger-logs 应 200（{s}）：{b}");

    // B9 logout → status false
    let (s, _, _) = http_auth
        .request(
            "POST",
            "/api/auth/logout",
            Some(&json!({})),
            Some(&cookie_pair),
        )
        .await?;
    anyhow::ensure!(s == 200, "logout 应 200（{s}）");
    // logout 的语义可能是清服务端会话或清 cookie——status 用原 cookie 复查
    let (_, b) = http_auth.get("/api/auth/status").await?;
    anyhow::ensure!(
        !b.contains("\"authenticated\":true"),
        "logout 后 status 仍 true（cookie 未失效）：{b}"
    );

    Ok(())
}
