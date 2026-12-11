use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use parking_lot::RwLock as SyncRwLock;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::{RwLock, mpsc};
use tracing::{error, info, warn};

use crate::config::ChatLogConfig;
use crate::onebot::ob11::ApiResponse;

/// Resolve group name via OneBot when missing from the event.
pub type FetchGroupNameFn = Arc<
    dyn Fn(
            i64,
            i64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<String, anyhow::Error>> + Send>,
        > + Send
        + Sync,
>;

#[derive(Clone, Debug)]
pub struct GroupMessage {
    pub group_id: i64,
    pub real_seq: String,
    pub group_name: String,
    pub user_id: i64,
    pub user_display_name: String,
    pub raw_message: String,
    pub message_segments: Value,
    pub recorded_at: chrono::DateTime<Utc>,
    pub self_id: i64,
}

struct CacheEntry {
    name: String,
    expires_at: Instant,
}

/// group_id -> group_name TTL cache (Go GroupCache parity).
pub struct GroupCache {
    entries: SyncRwLock<HashMap<i64, CacheEntry>>,
    ttl: Duration,
}

impl GroupCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            entries: SyncRwLock::new(HashMap::new()),
            ttl,
        }
    }

    pub fn get(&self, group_id: i64) -> Option<String> {
        let guard = self.entries.read();
        let entry = guard.get(&group_id)?;
        if Instant::now() > entry.expires_at {
            return None;
        }
        Some(entry.name.clone())
    }

    pub fn set(&self, group_id: i64, name: &str) {
        if name.trim().is_empty() {
            return;
        }
        self.entries.write().insert(
            group_id,
            CacheEntry {
                name: name.to_string(),
                expires_at: Instant::now() + self.ttl,
            },
        );
    }

    pub fn clear(&self) {
        self.entries.write().clear();
    }

    pub fn clean_expired(&self) {
        let now = Instant::now();
        self.entries.write().retain(|_, e| now <= e.expires_at);
    }
}

pub struct Recorder {
    database_uri: RwLock<String>,
    queue_size: i64,
    tx: RwLock<Option<mpsc::Sender<GroupMessage>>>,
    worker: RwLock<Option<tokio::task::JoinHandle<()>>>,
    pool: RwLock<Option<PgPool>>,
    cache: Arc<GroupCache>,
    fetch_group_name: RwLock<Option<FetchGroupNameFn>>,
}

impl Recorder {
    pub fn new(cfg: &ChatLogConfig) -> Arc<Self> {
        Arc::new(Self {
            database_uri: RwLock::new(cfg.database_uri.clone()),
            queue_size: if cfg.queue.size > 0 {
                cfg.queue.size
            } else {
                1000
            },
            tx: RwLock::new(None),
            worker: RwLock::new(None),
            pool: RwLock::new(None),
            // Go default was typically hours; use 1h TTL.
            cache: Arc::new(GroupCache::new(Duration::from_secs(3600))),
            fetch_group_name: RwLock::new(None),
        })
    }

    pub async fn set_group_name_fetcher(&self, f: FetchGroupNameFn) {
        *self.fetch_group_name.write().await = Some(f);
    }

    pub async fn start(self: &Arc<Self>) {
        let uri = self.database_uri.read().await.clone();
        if uri.trim().is_empty() {
            info!("chatlog disabled (empty database_uri)");
            return;
        }
        match self.connect(&uri).await {
            Ok(pool) => {
                if let Err(err) = ensure_schema(&pool).await {
                    error!(error = %err, "chatlog schema init failed");
                    return;
                }
                *self.pool.write().await = Some(pool.clone());
                let (tx, mut rx) = mpsc::channel::<GroupMessage>(self.queue_size as usize);
                *self.tx.write().await = Some(tx);
                let this = Arc::clone(self);
                let handle = tokio::spawn(async move {
                    let mut n = 0u64;
                    while let Some(mut ev) = rx.recv().await {
                        if ev.group_name.trim().is_empty() {
                            if let Some(cached) = this.cache.get(ev.group_id) {
                                ev.group_name = cached;
                            } else if let Some(fetch) = this.fetch_group_name.read().await.clone() {
                                match fetch(ev.group_id, ev.self_id).await {
                                    Ok(name) if !name.trim().is_empty() => {
                                        this.cache.set(ev.group_id, &name);
                                        ev.group_name = name;
                                    }
                                    Ok(_) => {}
                                    Err(err) => {
                                        warn!(
                                            group_id = ev.group_id,
                                            error = %err,
                                            "chatlog fetch group_name failed"
                                        );
                                    }
                                }
                            }
                        } else {
                            this.cache.set(ev.group_id, &ev.group_name);
                        }
                        if let Err(err) = insert_event(&pool, &ev).await {
                            warn!(error = %err, "chatlog insert failed");
                        }
                        n += 1;
                        if n.is_multiple_of(256) {
                            this.cache.clean_expired();
                        }
                    }
                });
                *self.worker.write().await = Some(handle);
                info!("chatlog recorder started");
            }
            Err(err) => error!(error = %err, "chatlog connect failed"),
        }
    }

    pub async fn stop(&self) -> Result<()> {
        *self.tx.write().await = None;
        if let Some(handle) = self.worker.write().await.take() {
            let _ = handle.await;
        }
        *self.pool.write().await = None;
        Ok(())
    }

    pub async fn reconnect(self: &Arc<Self>, database_uri: String) -> Result<()> {
        self.stop().await?;
        *self.database_uri.write().await = database_uri;
        self.start().await;
        Ok(())
    }

    pub fn handle_event(&self, event: &Value) {
        let Some(msg) = parse_group_message(event) else {
            return;
        };
        let tx_opt = self.tx.try_read().ok().and_then(|g| g.clone());
        if let Some(tx) = tx_opt {
            let _ = tx.try_send(msg);
        }
    }

    async fn connect(&self, uri: &str) -> Result<PgPool> {
        PgPoolOptions::new()
            .max_connections(5)
            .connect(uri)
            .await
            .context("connect postgres for chatlog")
    }
}

/// Parse OneBot group message into a chat log row. Non-group / invalid real_seq => None.
pub fn parse_group_message(event: &Value) -> Option<GroupMessage> {
    if event.get("post_type").and_then(|v| v.as_str()) != Some("message") {
        return None;
    }
    if event.get("message_type").and_then(|v| v.as_str()) != Some("group") {
        return None;
    }

    let real_seq = parse_real_seq(event.get("real_seq"))?;
    let group_id = event.get("group_id").and_then(as_i64)?;
    let user_id = event.get("user_id").and_then(as_i64)?;
    let self_id = event.get("self_id").and_then(as_i64).unwrap_or(0);
    let raw_message = event
        .get("raw_message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let mut group_name = String::new();
    if let Some(name) = event.get("group_name").and_then(|v| v.as_str()) {
        group_name = name.to_string();
    }

    let mut user_display_name = String::new();
    if let Some(sender) = event.get("sender").and_then(|v| v.as_object()) {
        if let Some(card) = sender.get("card").and_then(|v| v.as_str())
            && !card.is_empty()
        {
            user_display_name = card.to_string();
        } else if let Some(nickname) = sender.get("nickname").and_then(|v| v.as_str()) {
            user_display_name = nickname.to_string();
        }
    }

    let message_segments = event.get("message").cloned().unwrap_or_else(|| json!([]));
    if !message_segments.is_array() {
        return Some(GroupMessage {
            group_id,
            real_seq,
            group_name,
            user_id,
            user_display_name,
            raw_message,
            message_segments: json!([]),
            recorded_at: Utc::now(),
            self_id,
        });
    }

    Some(GroupMessage {
        group_id,
        real_seq,
        group_name,
        user_id,
        user_display_name,
        raw_message,
        message_segments,
        recorded_at: Utc::now(),
        self_id,
    })
}

fn parse_real_seq(v: Option<&Value>) -> Option<String> {
    let v = v?;
    if let Some(s) = v.as_str() {
        let s = s.trim();
        if s.is_empty() || s == "0" {
            return None;
        }
        return Some(s.to_string());
    }
    if let Some(n) = v.as_i64() {
        if n <= 0 {
            return None;
        }
        return Some(n.to_string());
    }
    if let Some(n) = v.as_u64() {
        if n == 0 {
            return None;
        }
        return Some(n.to_string());
    }
    None
}

fn as_i64(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(n) = v.as_u64() {
        return i64::try_from(n).ok();
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse().ok();
    }
    None
}

async fn ensure_schema(pool: &PgPool) -> Result<()> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS group_message_logs (
            id BIGSERIAL PRIMARY KEY,
            group_id BIGINT NOT NULL,
            real_seq TEXT NOT NULL,
            group_name TEXT NOT NULL DEFAULT '',
            user_id BIGINT NOT NULL,
            user_display_name TEXT NOT NULL DEFAULT '',
            raw_message TEXT NOT NULL DEFAULT '',
            message_segments JSONB NOT NULL DEFAULT '[]'::jsonb,
            recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            self_id BIGINT NOT NULL DEFAULT 0,
            UNIQUE (group_id, real_seq)
        );
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        CREATE INDEX IF NOT EXISTS idx_group_message_logs_group_time
            ON group_message_logs (group_id, recorded_at DESC);
        "#,
    )
    .execute(pool)
    .await?;
    // Compatibility: older DBs may miss self_id.
    let _ = sqlx::query(
        r#"ALTER TABLE group_message_logs ADD COLUMN IF NOT EXISTS self_id BIGINT NOT NULL DEFAULT 0"#,
    )
    .execute(pool)
    .await;
    Ok(())
}

async fn insert_event(pool: &PgPool, ev: &GroupMessage) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO group_message_logs
            (group_id, real_seq, group_name, user_id, user_display_name, raw_message,
             message_segments, recorded_at, self_id)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
        ON CONFLICT (group_id, real_seq) DO NOTHING
        "#,
    )
    .bind(ev.group_id)
    .bind(&ev.real_seq)
    .bind(&ev.group_name)
    .bind(ev.user_id)
    .bind(&ev.user_display_name)
    .bind(&ev.raw_message)
    .bind(&ev.message_segments)
    .bind(ev.recorded_at)
    .bind(ev.self_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Helper used by app wiring: parse get_group_info API response.
pub fn group_name_from_api(resp: &ApiResponse) -> String {
    resp.data
        .get("group_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_group_message_with_real_seq() {
        let msg = parse_group_message(&json!({
            "post_type":"message",
            "message_type":"group",
            "group_id": 10,
            "user_id": 20,
            "self_id": 1,
            "real_seq": "99",
            "raw_message": "hi",
            "message": [{"type":"text","data":{"text":"hi"}}],
            "sender": {"card":"Card","nickname":"Nick"}
        }))
        .unwrap();
        assert_eq!(msg.group_id, 10);
        assert_eq!(msg.real_seq, "99");
        assert_eq!(msg.user_display_name, "Card");
    }

    #[test]
    fn skips_private_and_missing_seq() {
        assert!(
            parse_group_message(&json!({
                "post_type":"message","message_type":"private","user_id":1,"real_seq":"1"
            }))
            .is_none()
        );
        assert!(
            parse_group_message(&json!({
                "post_type":"message","message_type":"group","group_id":1,"user_id":2
            }))
            .is_none()
        );
        assert!(
            parse_group_message(&json!({
                "post_type":"message","message_type":"group","group_id":1,"user_id":2,"real_seq":"0"
            }))
            .is_none()
        );
    }

    #[test]
    fn group_cache_ttl_and_set() {
        let cache = GroupCache::new(Duration::from_secs(60));
        assert!(cache.get(1).is_none());
        cache.set(1, "G1");
        assert_eq!(cache.get(1).as_deref(), Some("G1"));
        cache.clear();
        assert!(cache.get(1).is_none());
    }

    // ---- parse_real_seq ----

    #[test]
    fn real_seq_string_form_is_trimmed_and_zero_rejected() {
        // 字符串形式：两侧空白被裁掉，空串与 "0" 都视为「没有 seq」
        assert_eq!(parse_real_seq(Some(&json!(" 42 "))).as_deref(), Some("42"));
        assert_eq!(parse_real_seq(Some(&json!(""))), None);
        assert_eq!(parse_real_seq(Some(&json!("   "))), None);
        assert_eq!(parse_real_seq(Some(&json!("0"))), None);
        // 契约（按实现锁定）：字符串分支**不做数值校验**，只排除空串与 "0"。
        // real_seq 在库里是 TEXT 且参与 UNIQUE(group_id, real_seq)，
        // 非数字 seq 也允许原样透传，代价是它按字符串比较而非数值比较排序。
        assert_eq!(parse_real_seq(Some(&json!("abc"))).as_deref(), Some("abc"));
        assert_eq!(
            parse_real_seq(Some(&json!(" 0 "))).as_deref(),
            None,
            "trim 之后才与零比较，所以带空白的零同样被拒"
        );
    }

    #[test]
    fn real_seq_numeric_form_is_normalized_to_string() {
        assert_eq!(parse_real_seq(Some(&json!(7))).as_deref(), Some("7"));
        assert_eq!(
            parse_real_seq(Some(&json!(18_446_744_073_709_551_615u64))).as_deref(),
            Some("18446744073709551615"),
            "u64 上界仍应走 as_u64 分支"
        );
        assert_eq!(parse_real_seq(Some(&json!(0))), None);
        assert_eq!(parse_real_seq(Some(&json!(-1))), None);
        // 浮点不是合法 seq：as_i64/as_u64 都不接受浮点，宁可不记录也不写入 "1.0"
        assert_eq!(parse_real_seq(Some(&json!(1.5))), None);
    }

    #[test]
    fn real_seq_missing_or_non_scalar_is_none() {
        assert_eq!(parse_real_seq(None), None);
        assert_eq!(parse_real_seq(Some(&json!(null))), None);
        assert_eq!(parse_real_seq(Some(&json!(true))), None);
        assert_eq!(parse_real_seq(Some(&json!({"n": 1}))), None);
        assert_eq!(parse_real_seq(Some(&json!([1]))), None);
    }

    // ---- as_i64 ----

    #[test]
    fn as_i64_accepts_int_and_numeric_string_but_not_float() {
        assert_eq!(as_i64(&json!(10)), Some(10));
        assert_eq!(as_i64(&json!(-3)), Some(-3));
        assert_eq!(as_i64(&json!("10")), Some(10));
        assert_eq!(as_i64(&json!(" -42 ")), Some(-42), "字符串需先 trim");
        assert_eq!(as_i64(&json!("")), None);
        assert_eq!(as_i64(&json!("abc")), None);
        // 浮点 id 一律拒绝：走 as_f64 会在大数上丢精度，这里刻意不支持
        assert_eq!(as_i64(&json!(1.0)), None);
        assert_eq!(as_i64(&json!(null)), None);
        assert_eq!(as_i64(&json!(true)), None);
    }

    #[test]
    fn as_i64_rejects_u64_beyond_i64_range() {
        // i64::try_from 失败时返回 None，而不是静默截断成负数
        assert_eq!(as_i64(&json!(u64::MAX)), None);
        assert_eq!(as_i64(&json!(i64::MAX)), Some(i64::MAX));
    }

    // ---- parse_group_message ----

    #[test]
    fn parses_string_ids_and_falls_back_to_defaults() {
        let msg = parse_group_message(&json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": "77",
            "user_id": "88",
            "real_seq": 5
        }))
        .expect("字符串形式的 id 也必须能解析");
        assert_eq!(msg.group_id, 77);
        assert_eq!(msg.user_id, 88);
        assert_eq!(msg.real_seq, "5", "数字 seq 需规范化成字符串");
        assert_eq!(msg.self_id, 0, "缺 self_id 时兜底 0，不能丢整条消息");
        assert_eq!(msg.raw_message, "");
        assert_eq!(msg.group_name, "");
        assert_eq!(msg.user_display_name, "");
        assert_eq!(msg.message_segments, json!([]), "缺 message 时空数组");
    }

    #[test]
    fn non_array_message_is_replaced_by_empty_array() {
        // 契约：message 不是数组时**丢弃原值**换成 []，
        // 因为 message_segments 列是 JSONB，下游按数组遍历。
        let msg = parse_group_message(&json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 1,
            "user_id": 2,
            "real_seq": "9",
            "message": "plain text"
        }))
        .expect("非数组 message 不应让整条消息被丢弃");
        assert_eq!(msg.message_segments, json!([]));
        assert_eq!(
            msg.raw_message, "",
            "raw_message 只取字符串字段，不从 message 推断"
        );
    }

    #[test]
    fn array_message_is_preserved_verbatim() {
        let segs = json!([
            {"type": "text", "data": { "text": "hi" }},
            {"type": "at", "data": { "qq": "1" }}
        ]);
        let msg = parse_group_message(&json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 1,
            "user_id": 2,
            "real_seq": "9",
            "message": segs.clone(),
            "group_name": "喵群",
            "raw_message": "[CQ:at,qq=1] hi",
            "self_id": 10001
        }))
        .expect("合法群消息");
        assert_eq!(msg.message_segments, segs, "数组必须原样保留，不重排元素");
        assert_eq!(msg.group_name, "喵群");
        assert_eq!(msg.raw_message, "[CQ:at,qq=1] hi");
        assert_eq!(msg.self_id, 10001);
    }

    #[test]
    fn display_name_prefers_card_then_nickname() {
        let parse = |sender: Value| {
            parse_group_message(&json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 1,
                "user_id": 2,
                "real_seq": "9",
                "sender": sender
            }))
            .map(|m| m.user_display_name)
        };
        assert_eq!(
            parse(json!({"card": "卡片", "nickname": "昵称"})).as_deref(),
            Some("卡片")
        );
        assert_eq!(
            parse(json!({"card": "", "nickname": "昵称"})).as_deref(),
            Some("昵称")
        );
        assert_eq!(parse(json!({"nickname": "昵称"})).as_deref(), Some("昵称"));
        assert_eq!(parse(json!({"card": ""})).as_deref(), Some(""));
        assert_eq!(parse(json!({})).as_deref(), Some(""));
        // 实现只判 `!card.is_empty()`，纯空白 card 会赢过 nickname
        assert_eq!(
            parse(json!({"card": " ", "nickname": "昵称"})).as_deref(),
            Some(" "),
            "当前实现不做 trim；改动这里会破坏显示名一致性"
        );
    }

    #[test]
    fn non_object_sender_and_wrong_post_type_are_handled() {
        // sender 不是对象：当作没有显示名，但不能崩
        let msg = parse_group_message(&json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 1,
            "user_id": 2,
            "real_seq": "9",
            "sender": "昵称"
        }))
        .expect("sender 形状异常时仍应记录消息本体");
        assert_eq!(msg.user_display_name, "");

        // 其它 post_type 与缺字段：一律 None（不入库）
        assert!(
            parse_group_message(&json!({"post_type": "notice", "message_type": "group"})).is_none()
        );
        assert!(
            parse_group_message(
                &json!({"message_type": "group", "group_id": 1, "user_id": 2, "real_seq": "1"})
            )
            .is_none()
        );
        assert!(parse_group_message(&json!({})).is_none());
        assert!(parse_group_message(&Value::Null).is_none());
        // 缺 group_id / user_id 也是 None：两者都是 NOT NULL 列
        assert!(
            parse_group_message(
                &json!({"post_type": "message", "message_type": "group", "user_id": 2, "real_seq": "1"})
            )
            .is_none()
        );
        assert!(
            parse_group_message(
                &json!({"post_type": "message", "message_type": "group", "group_id": 1, "real_seq": "1"})
            )
            .is_none()
        );
    }

    #[test]
    fn recorded_at_is_now_not_epoch() {
        let msg = parse_group_message(&json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 1,
            "user_id": 2,
            "real_seq": "9"
        }))
        .expect("合法群消息");
        // 按 (group_id, recorded_at DESC) 建了索引，recorded_at 落成 epoch 会让时间排序全错
        let delta = (Utc::now() - msg.recorded_at).num_seconds().abs();
        assert!(delta < 60, "recorded_at 应贴近当前时刻，实际差 {delta}s");
    }

    /// 去重键就是 `(group_id, real_seq)`：`insert_event` 用
    /// `ON CONFLICT (group_id, real_seq) DO NOTHING`，因此**同一群里第二条带相同 seq
    /// 的消息会被静默丢弃**。
    ///
    /// 这是 seq 去重的固有取舍，本测试只锁定「现行行为」不做对错评判：
    /// - 好处：上游（Connect / OneBot 重推）对同一条消息重复投递时不会写出重复行；
    /// - 代价：`real_seq` 不做数值校验，所以 `"abc"` 这类垃圾 seq 一旦相同，
    ///   第二条**内容完全不同**的消息也会被当成重复丢掉。
    ///
    /// 真正的 `ON CONFLICT` 生效需要 Postgres，这里能锁住的是键的**推导规则**：
    /// 只要两条事件解析出的 (group_id, real_seq) 相同，库里就只剩第一条。
    #[test]
    fn dedup_key_is_group_and_seq_after_normalization() {
        let ev = |group_id: i64, seq: Value, text: &str| {
            json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": group_id,
                "user_id": 1,
                "real_seq": seq,
                "raw_message": text
            })
        };

        // ① 同群 + 同垃圾 seq：内容不同也必然撞键 → 第二条不入库
        let a = parse_group_message(&ev(7, json!("abc"), "第一条")).expect("解析");
        let b = parse_group_message(&ev(7, json!("abc"), "第二条")).expect("解析");
        assert_eq!(
            (a.group_id, a.real_seq.as_str()),
            (b.group_id, b.real_seq.as_str()),
            "两条事件的去重键必须相同"
        );
        assert_ne!(a.raw_message, b.raw_message, "内容其实不同，只靠 seq 判重");

        // ② 数字 seq 先规范化成字符串再比较：5 / "5" / " 5 " 三种写法撞同一个键
        let forms = [json!(5), json!("5"), json!(" 5 ")];
        let keys: Vec<(i64, String)> = forms
            .iter()
            .map(|s| {
                let m = parse_group_message(&ev(7, s.clone(), "同一条")).expect("解析");
                (m.group_id, m.real_seq)
            })
            .collect();
        assert!(
            keys.windows(2).all(|w| w[0] == w[1]),
            "seq 的等价写法必须收敛成同一个键，实际：{keys:?}"
        );

        // ③ 同 seq 但不同群：不撞键（键含 group_id），两条都要能入库
        let g1 = parse_group_message(&ev(7, json!("9"), "群7")).expect("解析");
        let g2 = parse_group_message(&ev(8, json!("9"), "群8")).expect("解析");
        assert_ne!(
            (g1.group_id, g1.real_seq.as_str()),
            (g2.group_id, g2.real_seq.as_str()),
            "不同群的同 seq 不得互相去重"
        );

        // ④ 无 seq 的事件压根不入库，因此不占用去重键
        for seq in [json!(0), json!(-1), json!(""), json!("0"), json!(null)] {
            assert!(
                parse_group_message(&ev(7, seq.clone(), "无 seq")).is_none(),
                "seq={seq} 应被丢弃，不能进库占用 (group_id, real_seq) 键"
            );
        }
    }

    // ---- GroupCache ----

    #[test]
    fn group_cache_ignores_blank_names() {
        // 空/纯空白名字不写缓存：否则一次失败的取名会把正解钉死一个 TTL 周期
        let cache = GroupCache::new(Duration::from_secs(60));
        cache.set(1, "");
        assert!(cache.get(1).is_none());
        cache.set(1, "   ");
        assert!(cache.get(1).is_none(), "纯空白名字不得进缓存");
        cache.set(2, "\t\n");
        assert!(cache.get(2).is_none());
        // 同一 key 用正解覆盖仍然有效
        cache.set(1, "G1");
        assert_eq!(cache.get(1).as_deref(), Some("G1"));
    }

    #[test]
    fn group_cache_entries_expire_after_ttl() {
        let cache = GroupCache::new(Duration::from_millis(20));
        cache.set(1, "G1");
        assert_eq!(cache.get(1).as_deref(), Some("G1"), "TTL 内必须命中");
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            cache.get(1).is_none(),
            "超过 TTL 必须失效，群名改了要能刷新"
        );
    }

    #[test]
    fn clean_expired_keeps_live_entries() {
        // 回归：retain 条件写反会把整张缓存清空，导致每轮都要重新取群名
        let cache = GroupCache::new(Duration::from_secs(3600));
        cache.set(1, "G1");
        cache.set(2, "G2");
        cache.clean_expired();
        assert_eq!(cache.get(1).as_deref(), Some("G1"));
        assert_eq!(cache.get(2).as_deref(), Some("G2"));

        // 已过期的 key 在 get 上同样不可见
        let short = GroupCache::new(Duration::from_millis(10));
        short.set(3, "G3");
        std::thread::sleep(Duration::from_millis(40));
        short.clean_expired();
        assert!(short.get(3).is_none());
    }

    #[test]
    fn group_cache_is_keyed_per_group() {
        let cache = GroupCache::new(Duration::from_secs(60));
        cache.set(1, "G1");
        cache.set(2, "G2");
        assert_eq!(cache.get(1).as_deref(), Some("G1"), "不同群不能串名");
        assert_eq!(cache.get(2).as_deref(), Some("G2"));
        cache.set(1, "G1renamed");
        assert_eq!(cache.get(1).as_deref(), Some("G1renamed"), "覆盖需立刻生效");
        assert_eq!(cache.get(2).as_deref(), Some("G2"), "覆盖不能波及他群");
        cache.clear();
        assert!(cache.get(2).is_none());
    }

    // ---- group_name_from_api ----

    #[test]
    fn group_name_from_api_only_reads_string_group_name() {
        let ok = ApiResponse {
            data: json!({ "group_name": "喵群", "group_id": 1 }),
            ..Default::default()
        };
        assert_eq!(group_name_from_api(&ok), "喵群");

        let missing = ApiResponse {
            data: json!({ "group_id": 1 }),
            ..Default::default()
        };
        assert_eq!(
            group_name_from_api(&missing),
            "",
            "缺字段返回空串而不是 panic"
        );

        let numeric = ApiResponse {
            data: json!({ "group_name": 123 }),
            ..Default::default()
        };
        assert_eq!(
            group_name_from_api(&numeric),
            "",
            "非字符串 group_name 视为无名"
        );

        let null_data = ApiResponse::default();
        assert_eq!(group_name_from_api(&null_data), "");
    }

    // ---- Recorder ----

    #[tokio::test]
    async fn recorder_is_inert_before_start() {
        // 契约：未 start()（无 DB、无 worker）时 handle_event 只丢消息，不得 panic；
        // stop() 也必须幂等成功，否则宿主在没开 chatlog 时关机会报错。
        let rec = Recorder::new(&ChatLogConfig::default());
        rec.handle_event(&json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 1,
            "user_id": 2,
            "real_seq": "9"
        }));
        rec.handle_event(&json!({ "post_type": "message", "message_type": "private" }));
        rec.handle_event(&Value::Null);
        rec.stop().await.expect("未启动也应能 stop");
        rec.stop().await.expect("重复 stop 应幂等");
    }

    #[tokio::test]
    async fn empty_database_uri_disables_recorder() {
        // database_uri 为空 ⇒ start() 直接返回，不建连接池、不 spawn worker。
        // 用「reconnect 到空 uri 仍然 Ok」覆盖 stop→改 uri→start 的接线：
        // 若 start() 在没有池子时 panic，或 stop() 在 worker 为 None 时报错，都会在这里炸。
        let rec = Recorder::new(&ChatLogConfig::default());
        rec.reconnect(String::new())
            .await
            .expect("空 uri 的 reconnect 应成功");
        rec.handle_event(&json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 1,
            "user_id": 2,
            "real_seq": "9"
        }));
        rec.stop().await.expect("stop");
    }
}
