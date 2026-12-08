use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use tokio::sync::{RwLock, mpsc};
use tracing::{error, info, warn};

use crate::config::TriggerLogConfig;

#[derive(Debug, Clone, Serialize, Default)]
pub struct PluginTriggerLogStatistics {
    pub total_count: i64,
    pub success_count: i64,
    pub failed_count: i64,
    pub avg_duration_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginTriggerLogDto {
    pub trace_id: String,
    pub plugin_id: String,
    pub listener_id: String,
    pub listener_type: String,
    pub group_id: i64,
    pub user_id: i64,
    pub self_id: i64,
    pub message_id: i64,
    pub message_seq: String,
    pub trigger_data: Value,
    pub success: bool,
    pub duration_ms: i64,
    pub error_message: String,
    pub triggered_at: String,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct PluginTriggerLogQuery {
    pub group_id: Option<i64>,
    pub user_id: Option<i64>,
    pub plugin_id: Option<String>,
    pub listener_id: Option<String>,
    pub listener_type: Option<String>,
    pub trace_id: Option<String>,
    pub message_seq: Option<String>,
    pub success: Option<bool>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub sort_by: String,
    pub sort_desc: bool,
    pub page: i64,
    pub page_size: i64,
}

impl PluginTriggerLogQuery {
    pub fn normalize(mut self) -> Self {
        if self.page <= 0 {
            self.page = 1;
        }
        if self.page_size <= 0 {
            self.page_size = 20;
        }
        if self.page_size > 200 {
            self.page_size = 200;
        }
        match self.sort_by.as_str() {
            "duration_ms" | "triggered_at" => {}
            _ => self.sort_by = "triggered_at".into(),
        }
        self
    }
}

#[derive(Clone, Debug)]
pub struct TriggerRecord {
    pub trace_id: String,
    pub plugin_id: String,
    pub listener_id: String,
    pub listener_type: String,
    pub self_id: i64,
    pub user_id: i64,
    pub group_id: i64,
    pub message_id: i64,
    pub message_seq: String,
    pub success: bool,
    pub error_message: String,
    pub duration_ms: i64,
    pub trigger_data: Value,
    pub triggered_at: DateTime<Utc>,
}

pub struct Recorder {
    enabled: AtomicBool,
    database_uri: RwLock<String>,
    queue_size: i64,
    batch_size: i64,
    batch_interval: String,
    tx: RwLock<Option<mpsc::Sender<TriggerRecord>>>,
    worker: RwLock<Option<tokio::task::JoinHandle<()>>>,
    pool: RwLock<Option<PgPool>>,
    total: AtomicI64,
}

impl Recorder {
    pub fn new(cfg: &TriggerLogConfig) -> Arc<Self> {
        Arc::new(Self {
            enabled: AtomicBool::new(cfg.enabled),
            database_uri: RwLock::new(cfg.database_uri.clone()),
            queue_size: if cfg.queue_size > 0 {
                cfg.queue_size
            } else {
                1000
            },
            batch_size: if cfg.batch_size > 0 {
                cfg.batch_size
            } else {
                100
            },
            batch_interval: if cfg.batch_interval.trim().is_empty() {
                "5s".into()
            } else {
                cfg.batch_interval.clone()
            },
            tx: RwLock::new(None),
            worker: RwLock::new(None),
            pool: RwLock::new(None),
            total: AtomicI64::new(0),
        })
    }

    pub fn start(&self) {
        // compatibility shim; real boot is start_async
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub async fn start_async(&self) {
        if !self.enabled.load(Ordering::Relaxed) {
            info!("triggerlog disabled");
            return;
        }
        let uri = self.database_uri.read().await.clone();
        if uri.trim().is_empty() {
            info!("triggerlog disabled (empty database_uri)");
            return;
        }
        match self.connect(&uri).await {
            Ok(pool) => {
                if let Err(err) = ensure_schema(&pool).await {
                    error!(error = %err, "triggerlog schema init failed");
                    return;
                }
                *self.pool.write().await = Some(pool.clone());
                let (tx, mut rx) = mpsc::channel::<TriggerRecord>(self.queue_size.max(1) as usize);
                *self.tx.write().await = Some(tx);
                let batch_size = self.batch_size.max(1) as usize;
                let interval = parse_duration(&self.batch_interval);
                let handle = tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(batch_size);
                    let mut ticker = tokio::time::interval(interval);
                    loop {
                        tokio::select! {
                            maybe = rx.recv() => {
                                match maybe {
                                    Some(rec) => {
                                        buf.push(rec);
                                        if buf.len() >= batch_size {
                                            flush_batch(&pool, &mut buf).await;
                                        }
                                    }
                                    None => {
                                        if !buf.is_empty() {
                                            flush_batch(&pool, &mut buf).await;
                                        }
                                        break;
                                    }
                                }
                            }
                            _ = ticker.tick() => {
                                if !buf.is_empty() {
                                    flush_batch(&pool, &mut buf).await;
                                }
                            }
                        }
                    }
                });
                *self.worker.write().await = Some(handle);
                info!("triggerlog recorder started");
            }
            Err(err) => error!(error = %err, "triggerlog connect failed"),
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

    pub async fn reconnect(&self, database_uri: String, enabled: bool) -> Result<()> {
        self.stop().await?;
        *self.database_uri.write().await = database_uri;
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            self.start_async().await;
        }
        Ok(())
    }

    pub async fn record_async(&self, rec: TriggerRecord) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        self.total.fetch_add(1, Ordering::Relaxed);
        if let Some(tx) = self.tx.read().await.as_ref() {
            let _ = tx.try_send(rec);
        }
    }

    pub async fn stats(&self) -> PluginTriggerLogStatistics {
        self.query_stats(&PluginTriggerLogQuery::default().normalize())
            .await
    }

    pub async fn query_logs(
        &self,
        query: &PluginTriggerLogQuery,
    ) -> (Vec<PluginTriggerLogDto>, i64) {
        let q = query.clone().normalize();
        let Some(pool) = self.pool.read().await.clone() else {
            return (vec![], 0);
        };

        let total = match count_logs(&pool, &q).await {
            Ok(n) => n,
            Err(err) => {
                warn!(error = %err, "triggerlog count failed");
                return (vec![], 0);
            }
        };

        match fetch_logs(&pool, &q).await {
            Ok(rows) => (rows, total),
            Err(err) => {
                warn!(error = %err, "triggerlog query failed");
                (vec![], total)
            }
        }
    }

    pub async fn query_stats(&self, query: &PluginTriggerLogQuery) -> PluginTriggerLogStatistics {
        let q = query.clone().normalize();
        let Some(pool) = self.pool.read().await.clone() else {
            return PluginTriggerLogStatistics::default();
        };
        match fetch_stats(&pool, &q).await {
            Ok(stats) => stats,
            Err(err) => {
                warn!(error = %err, "triggerlog stats failed");
                PluginTriggerLogStatistics::default()
            }
        }
    }

    async fn connect(&self, uri: &str) -> Result<PgPool> {
        PgPoolOptions::new()
            .max_connections(5)
            .connect(uri)
            .await
            .context("connect postgres for triggerlog")
    }
}

fn parse_duration(s: &str) -> std::time::Duration {
    let s = s.trim();
    if let Some(num) = s.strip_suffix('s')
        && let Ok(v) = num.parse::<u64>()
    {
        return std::time::Duration::from_secs(v.max(1));
    }
    if let Some(num) = s.strip_suffix('m')
        && let Ok(v) = num.parse::<u64>()
    {
        return std::time::Duration::from_secs(v.max(1) * 60);
    }
    std::time::Duration::from_secs(5)
}

async fn ensure_schema(pool: &PgPool) -> Result<()> {
    let stmts = [
        r#"
        CREATE TABLE IF NOT EXISTS plugin_trigger_logs (
            id BIGSERIAL PRIMARY KEY,
            trace_id TEXT NOT NULL UNIQUE,
            plugin_id TEXT NOT NULL,
            listener_id TEXT NOT NULL,
            listener_type TEXT NOT NULL,
            group_id BIGINT NOT NULL DEFAULT 0,
            user_id BIGINT NOT NULL DEFAULT 0,
            self_id BIGINT NOT NULL DEFAULT 0,
            message_id BIGINT NOT NULL DEFAULT 0,
            message_seq TEXT NOT NULL DEFAULT '',
            trigger_data JSONB NOT NULL DEFAULT '{}'::jsonb,
            success BOOLEAN NOT NULL DEFAULT false,
            duration_ms INTEGER NOT NULL DEFAULT 0,
            error_message TEXT NOT NULL DEFAULT '',
            triggered_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
        "#,
        r#"CREATE INDEX IF NOT EXISTS idx_plugin_trigger_logs_trace_id ON plugin_trigger_logs (trace_id)"#,
        r#"CREATE INDEX IF NOT EXISTS idx_plugin_trigger_logs_plugin_id ON plugin_trigger_logs (plugin_id)"#,
        r#"CREATE INDEX IF NOT EXISTS idx_plugin_trigger_logs_listener_id ON plugin_trigger_logs (listener_id)"#,
        r#"CREATE INDEX IF NOT EXISTS idx_plugin_trigger_logs_listener_type ON plugin_trigger_logs (listener_type)"#,
        r#"CREATE INDEX IF NOT EXISTS idx_plugin_trigger_logs_group_id ON plugin_trigger_logs (group_id)"#,
        r#"CREATE INDEX IF NOT EXISTS idx_plugin_trigger_logs_user_id ON plugin_trigger_logs (user_id)"#,
        r#"CREATE INDEX IF NOT EXISTS idx_plugin_trigger_logs_self_id ON plugin_trigger_logs (self_id)"#,
        r#"CREATE INDEX IF NOT EXISTS idx_plugin_trigger_logs_triggered_at ON plugin_trigger_logs (triggered_at)"#,
        r#"CREATE INDEX IF NOT EXISTS idx_plugin_trigger_logs_success ON plugin_trigger_logs (success)"#,
    ];
    for stmt in stmts {
        sqlx::query(stmt)
            .execute(pool)
            .await
            .context("create plugin_trigger_logs")?;
    }
    Ok(())
}

async fn flush_batch(pool: &PgPool, buf: &mut Vec<TriggerRecord>) {
    for rec in buf.drain(..) {
        if let Err(err) = sqlx::query(
            r#"
            INSERT INTO plugin_trigger_logs
                (trace_id, plugin_id, listener_id, listener_type, group_id, user_id,
                 self_id, message_id, message_seq, trigger_data, success, duration_ms,
                 error_message, triggered_at, recorded_at)
            VALUES
                ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,NOW())
            ON CONFLICT (trace_id) DO UPDATE SET
                success = EXCLUDED.success,
                duration_ms = EXCLUDED.duration_ms,
                error_message = EXCLUDED.error_message,
                recorded_at = EXCLUDED.recorded_at
            "#,
        )
        .bind(&rec.trace_id)
        .bind(&rec.plugin_id)
        .bind(&rec.listener_id)
        .bind(&rec.listener_type)
        .bind(rec.group_id)
        .bind(rec.user_id)
        .bind(rec.self_id)
        .bind(rec.message_id)
        .bind(&rec.message_seq)
        .bind(&rec.trigger_data)
        .bind(rec.success)
        .bind(rec.duration_ms as i32)
        .bind(&rec.error_message)
        .bind(rec.triggered_at)
        .execute(pool)
        .await
        {
            warn!(error = %err, trace_id = %rec.trace_id, "triggerlog insert failed");
        }
    }
}

fn push_filters<'a>(qb: &mut QueryBuilder<'a, Postgres>, q: &'a PluginTriggerLogQuery) {
    let mut first = true;
    let mut push = |qb: &mut QueryBuilder<'a, Postgres>, sql: &str| {
        if first {
            qb.push(" WHERE ");
            first = false;
        } else {
            qb.push(" AND ");
        }
        qb.push(sql);
    };

    if let Some(v) = q.group_id {
        push(qb, "group_id = ");
        qb.push_bind(v);
    }
    if let Some(v) = q.user_id {
        push(qb, "user_id = ");
        qb.push_bind(v);
    }
    if let Some(ref v) = q.plugin_id {
        push(qb, "plugin_id = ");
        qb.push_bind(v);
    }
    if let Some(ref v) = q.listener_id {
        push(qb, "listener_id = ");
        qb.push_bind(v);
    }
    if let Some(ref v) = q.listener_type {
        push(qb, "listener_type = ");
        qb.push_bind(v);
    }
    if let Some(ref v) = q.trace_id {
        push(qb, "trace_id = ");
        qb.push_bind(v);
    }
    if let Some(ref v) = q.message_seq {
        push(qb, "message_seq = ");
        qb.push_bind(v);
    }
    if let Some(v) = q.success {
        push(qb, "success = ");
        qb.push_bind(v);
    }
    if let Some(v) = q.start_time {
        push(qb, "triggered_at >= ");
        qb.push_bind(v);
    }
    if let Some(v) = q.end_time {
        push(qb, "triggered_at <= ");
        qb.push_bind(v);
    }
}

async fn count_logs(pool: &PgPool, q: &PluginTriggerLogQuery) -> Result<i64> {
    let mut qb = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM plugin_trigger_logs");
    push_filters(&mut qb, q);
    let row = qb.build().fetch_one(pool).await?;
    Ok(row.try_get::<i64, _>(0).unwrap_or(0))
}

async fn fetch_logs(pool: &PgPool, q: &PluginTriggerLogQuery) -> Result<Vec<PluginTriggerLogDto>> {
    let mut qb = QueryBuilder::<Postgres>::new(
        r#"
        SELECT trace_id, plugin_id, listener_id, listener_type, group_id, user_id, self_id,
               message_id, message_seq, trigger_data, success, duration_ms, error_message,
               triggered_at, recorded_at
        FROM plugin_trigger_logs
        "#,
    );
    push_filters(&mut qb, q);
    let order_col = if q.sort_by == "duration_ms" {
        "duration_ms"
    } else {
        "triggered_at"
    };
    qb.push(" ORDER BY ");
    qb.push(order_col);
    if q.sort_desc {
        qb.push(" DESC");
    } else {
        qb.push(" ASC");
    }
    let offset = (q.page - 1) * q.page_size;
    qb.push(" LIMIT ");
    qb.push_bind(q.page_size);
    qb.push(" OFFSET ");
    qb.push_bind(offset);

    let rows = qb.build().fetch_all(pool).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let triggered_at: DateTime<Utc> = row.try_get("triggered_at")?;
        let recorded_at: DateTime<Utc> = row.try_get("recorded_at")?;
        out.push(PluginTriggerLogDto {
            trace_id: row.try_get("trace_id")?,
            plugin_id: row.try_get("plugin_id")?,
            listener_id: row.try_get("listener_id")?,
            listener_type: row.try_get("listener_type")?,
            group_id: row.try_get("group_id")?,
            user_id: row.try_get("user_id")?,
            self_id: row.try_get("self_id")?,
            message_id: row.try_get("message_id")?,
            message_seq: row.try_get("message_seq")?,
            trigger_data: row.try_get("trigger_data")?,
            success: row.try_get("success")?,
            duration_ms: i64::from(row.try_get::<i32, _>("duration_ms").unwrap_or(0)),
            error_message: row.try_get("error_message")?,
            triggered_at: triggered_at.to_rfc3339(),
            recorded_at: recorded_at.to_rfc3339(),
        });
    }
    Ok(out)
}

async fn fetch_stats(
    pool: &PgPool,
    q: &PluginTriggerLogQuery,
) -> Result<PluginTriggerLogStatistics> {
    let mut qb = QueryBuilder::<Postgres>::new(
        r#"
        SELECT
            COUNT(*)::bigint AS total_count,
            COUNT(*) FILTER (WHERE success)::bigint AS success_count,
            COUNT(*) FILTER (WHERE NOT success)::bigint AS failed_count,
            COALESCE(AVG(duration_ms), 0)::float8 AS avg_duration_ms
        FROM plugin_trigger_logs
        "#,
    );
    push_filters(&mut qb, q);
    let row = qb.build().fetch_one(pool).await?;
    Ok(PluginTriggerLogStatistics {
        total_count: row.try_get("total_count").unwrap_or(0),
        success_count: row.try_get("success_count").unwrap_or(0),
        failed_count: row.try_get("failed_count").unwrap_or(0),
        avg_duration_ms: row.try_get("avg_duration_ms").unwrap_or(0.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg_with(enabled: bool, database_uri: &str) -> TriggerLogConfig {
        TriggerLogConfig {
            enabled,
            database_uri: database_uri.to_string(),
            ..TriggerLogConfig::default()
        }
    }

    fn sample_record(trace_id: &str) -> TriggerRecord {
        TriggerRecord {
            trace_id: trace_id.to_string(),
            plugin_id: "test.plugin".into(),
            listener_id: "listener-1".into(),
            listener_type: "command".into(),
            self_id: 1,
            user_id: 2,
            group_id: 3,
            message_id: 4,
            message_seq: "5".into(),
            success: true,
            error_message: String::new(),
            duration_ms: 42,
            trigger_data: json!({"cmd": "hi"}),
            triggered_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        }
    }

    // ---------- PluginTriggerLogQuery::normalize ----------

    #[test]
    fn query_normalize_defaults() {
        let q = PluginTriggerLogQuery::default().normalize();
        assert_eq!(q.page, 1);
        assert_eq!(q.page_size, 20);
        assert_eq!(q.sort_by, "triggered_at");
    }

    #[test]
    fn query_normalize_page_zero_or_negative_becomes_one() {
        // 页码非法必须回落成第 1 页，否则 OFFSET 变负数会让 SQL 直接报错。
        for page in [0, -1, i64::MIN] {
            let q = PluginTriggerLogQuery {
                page,
                ..Default::default()
            }
            .normalize();
            assert_eq!(q.page, 1, "page={page} 应回落为 1");
        }
    }

    #[test]
    fn query_normalize_page_size_zero_or_negative_becomes_twenty() {
        for page_size in [0, -7] {
            let q = PluginTriggerLogQuery {
                page_size,
                ..Default::default()
            }
            .normalize();
            assert_eq!(q.page_size, 20, "page_size={page_size} 应回落为 20");
        }
    }

    #[test]
    fn query_normalize_page_size_over_cap_is_clamped_to_200() {
        // 上限 200 是防止单次查询把整张表拉进内存。
        let q = PluginTriggerLogQuery {
            page_size: 5000,
            ..Default::default()
        }
        .normalize();
        assert_eq!(q.page_size, 200);
    }

    #[test]
    fn query_normalize_page_size_boundary_values_untouched() {
        // 200 是闭区间上界：正好 200 不该被改写，201 才会被夹。
        assert_eq!(
            PluginTriggerLogQuery {
                page_size: 200,
                ..Default::default()
            }
            .normalize()
            .page_size,
            200
        );
        assert_eq!(
            PluginTriggerLogQuery {
                page_size: 201,
                ..Default::default()
            }
            .normalize()
            .page_size,
            200
        );
    }

    #[test]
    fn query_normalize_sort_by_whitelist_keeps_only_known_columns() {
        // sort_by 会被直接拼进 ORDER BY，白名单是唯一防注入的关口：
        // 只有 duration_ms / triggered_at 允许原样通过。
        for allowed in ["duration_ms", "triggered_at"] {
            let q = PluginTriggerLogQuery {
                sort_by: allowed.into(),
                ..Default::default()
            }
            .normalize();
            assert_eq!(q.sort_by, allowed);
        }
    }

    #[test]
    fn query_normalize_sort_by_unknown_or_empty_falls_back_to_triggered_at() {
        for bogus in ["", "id", "DROP TABLE", "duration_ms DESC", "TRIGGERED_AT"] {
            let q = PluginTriggerLogQuery {
                sort_by: bogus.into(),
                ..Default::default()
            }
            .normalize();
            assert_eq!(q.sort_by, "triggered_at", "sort_by={bogus:?} 必须被替换");
        }
    }

    #[test]
    fn query_normalize_keeps_other_filters_untouched() {
        // normalize 只动分页与排序，过滤条件必须原样保留。
        let q = PluginTriggerLogQuery {
            group_id: Some(11),
            user_id: Some(22),
            plugin_id: Some("p".into()),
            listener_id: Some("l".into()),
            listener_type: Some("command".into()),
            trace_id: Some("t".into()),
            message_seq: Some("9".into()),
            success: Some(false),
            sort_desc: true,
            ..Default::default()
        }
        .normalize();
        assert_eq!(q.group_id, Some(11));
        assert_eq!(q.user_id, Some(22));
        assert_eq!(q.plugin_id.as_deref(), Some("p"));
        assert_eq!(q.listener_id.as_deref(), Some("l"));
        assert_eq!(q.listener_type.as_deref(), Some("command"));
        assert_eq!(q.trace_id.as_deref(), Some("t"));
        assert_eq!(q.message_seq.as_deref(), Some("9"));
        assert_eq!(q.success, Some(false));
        assert!(q.sort_desc);
    }

    // ---------- Recorder::new 配置兜底 ----------

    #[test]
    fn recorder_new_keeps_positive_queue_and_batch_values() {
        let cfg = TriggerLogConfig {
            enabled: true,
            database_uri: "postgres://x/y".into(),
            queue_size: 77,
            batch_size: 9,
            batch_interval: "30s".into(),
        };
        let rec = Recorder::new(&cfg);
        assert!(rec.is_enabled());
        assert_eq!(rec.queue_size, 77);
        assert_eq!(rec.batch_size, 9);
        assert_eq!(rec.batch_interval, "30s");
        assert_eq!(rec.total.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn recorder_new_replaces_non_positive_sizes_with_defaults() {
        // 0 或负数会让 mpsc::channel(0) panic、让批次永远不落盘，必须兜底。
        let cfg = TriggerLogConfig {
            enabled: false,
            database_uri: String::new(),
            queue_size: 0,
            batch_size: 0,
            batch_interval: String::new(),
        };
        let rec = Recorder::new(&cfg);
        assert_eq!(rec.queue_size, 1000);
        assert_eq!(rec.batch_size, 100);
        assert_eq!(rec.batch_interval, "5s");
        assert!(!rec.is_enabled());
    }

    #[test]
    fn recorder_new_treats_blank_batch_interval_as_unset() {
        // 只填空白符也要回落成显式默认值，避免配置里显示空白却暗地跑 5s。
        let cfg = TriggerLogConfig {
            batch_interval: "   ".into(),
            ..Default::default()
        };
        let rec = Recorder::new(&cfg);
        assert_eq!(rec.batch_interval, "5s");
    }

    #[test]
    fn recorder_new_keeps_unparsable_batch_interval_as_is() {
        // 反直觉但真实的行为：只有「trim 后为空」才兜底，
        // 形如 "-3s" 的值原样保留，由 parse_duration 负责兜底。
        let cfg = TriggerLogConfig {
            batch_interval: "-3s".into(),
            ..Default::default()
        };
        let rec = Recorder::new(&cfg);
        assert_eq!(rec.batch_interval, "-3s");
    }

    // ---------- 开关行为 ----------

    #[test]
    fn set_enabled_flips_is_enabled_both_ways() {
        let rec = Recorder::new(&cfg_with(true, ""));
        assert!(rec.is_enabled());
        rec.set_enabled(false);
        assert!(!rec.is_enabled());
        rec.set_enabled(true);
        assert!(rec.is_enabled());
    }

    #[tokio::test]
    async fn record_async_disabled_does_not_count_or_send() {
        let rec = Recorder::new(&cfg_with(false, ""));
        // 关掉开关时连计数都不该涨：统计语义是「已启用的记录请求数」。
        rec.record_async(sample_record("trace-off")).await;
        assert_eq!(rec.total.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn record_async_enabled_without_worker_counts_but_drops() {
        let rec = Recorder::new(&cfg_with(true, ""));
        // enabled 但尚未 start_async（无 tx）：计数仍涨、记录静默丢弃、不 panic。
        rec.record_async(sample_record("trace-no-tx")).await;
        rec.record_async(sample_record("trace-no-tx-2")).await;
        assert_eq!(rec.total.load(Ordering::Relaxed), 2);
        assert!(rec.tx.read().await.is_none());
    }

    #[tokio::test]
    async fn record_async_sends_to_installed_channel() {
        // 手工装上发送端，验证记录确实进入缓冲通道而不是被丢掉。
        let rec = Recorder::new(&cfg_with(true, ""));
        let (tx, mut rx) = mpsc::channel::<TriggerRecord>(4);
        *rec.tx.write().await = Some(tx);

        rec.record_async(sample_record("trace-buffered")).await;

        let got = rx.recv().await.expect("缓冲里应有一条记录");
        assert_eq!(got.trace_id, "trace-buffered");
        assert_eq!(got.plugin_id, "test.plugin");
        assert_eq!(got.duration_ms, 42);
        assert_eq!(rec.total.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn record_async_full_channel_is_dropped_not_blocked() {
        // 通道容量 1 且无人消费：try_send 必须立刻失败返回，
        // 绝不能阻塞宿主的事件分发链路。
        let rec = Recorder::new(&cfg_with(true, ""));
        let (tx, _rx) = mpsc::channel::<TriggerRecord>(1);
        *rec.tx.write().await = Some(tx);

        rec.record_async(sample_record("first")).await;
        rec.record_async(sample_record("overflow")).await;

        // 计数统计的是「尝试记录」，溢出丢弃不减少计数。
        assert_eq!(rec.total.load(Ordering::Relaxed), 2);
    }

    // ---------- start / stop / reconnect ----------

    #[tokio::test]
    async fn start_async_disabled_leaves_no_pool_and_no_worker() {
        let rec = Recorder::new(&cfg_with(false, "postgres://u:p@127.0.0.1:1/db"));
        rec.start_async().await;
        assert!(rec.pool.read().await.is_none());
        assert!(rec.worker.read().await.is_none());
        assert!(rec.tx.read().await.is_none());
    }

    #[tokio::test]
    async fn start_async_with_blank_database_uri_disables_itself() {
        // enabled=true 但 uri 全是空白：视为未配置，绝不能尝试连接。
        let rec = Recorder::new(&cfg_with(true, "   "));
        rec.start_async().await;
        assert!(rec.pool.read().await.is_none());
        assert!(rec.worker.read().await.is_none());
    }

    #[tokio::test]
    async fn start_async_with_unparsable_uri_fails_without_panic() {
        // scheme 不合法 → sqlx 立刻返回 Configuration 错误（无 I/O）。
        // 记录器必须停在「未启动」状态而不是让宿主崩掉。
        let rec = Recorder::new(&cfg_with(true, "not-a-postgres-uri"));
        rec.start_async().await;
        assert!(rec.pool.read().await.is_none());
        assert!(rec.worker.read().await.is_none());
        assert!(rec.tx.read().await.is_none());
        // 开关本身不因连接失败被关掉，后续 reconnect 仍可挽救。
        assert!(rec.is_enabled());
    }

    #[tokio::test]
    async fn start_is_a_noop_compatibility_shim() {
        // 同步版 start 只保留兼容签名，真正的启动在 start_async。
        let rec = Recorder::new(&cfg_with(true, "not-a-postgres-uri"));
        rec.start();
        assert!(rec.pool.try_read().unwrap().is_none());
        assert!(rec.worker.try_read().unwrap().is_none());
    }

    #[tokio::test]
    async fn stop_without_worker_is_ok_and_idempotent() {
        let rec = Recorder::new(&cfg_with(false, ""));
        rec.stop().await.expect("未启动也应返回 Ok");
        rec.stop().await.expect("重复 stop 也应返回 Ok");
        assert!(rec.pool.read().await.is_none());
        assert!(rec.tx.read().await.is_none());
    }

    #[tokio::test]
    async fn stop_drops_channel_so_later_records_have_no_sink() {
        let rec = Recorder::new(&cfg_with(true, ""));
        let (tx, _rx) = mpsc::channel::<TriggerRecord>(2);
        *rec.tx.write().await = Some(tx);
        rec.stop().await.unwrap();
        assert!(rec.tx.read().await.is_none());
    }

    #[tokio::test]
    async fn reconnect_with_enabled_false_updates_uri_and_stays_off() {
        let rec = Recorder::new(&cfg_with(true, "postgres://old/db"));
        rec.reconnect("postgres://new/db".into(), false)
            .await
            .unwrap();
        assert!(!rec.is_enabled());
        assert_eq!(*rec.database_uri.read().await, "postgres://new/db");
        assert!(rec.pool.read().await.is_none());
    }

    #[tokio::test]
    async fn reconnect_with_enabled_true_and_bad_uri_leaves_pool_empty_but_uri_set() {
        let rec = Recorder::new(&cfg_with(false, ""));
        rec.reconnect("bogus-scheme://x".into(), true)
            .await
            .unwrap();
        assert!(rec.is_enabled());
        assert_eq!(*rec.database_uri.read().await, "bogus-scheme://x");
        assert!(rec.pool.read().await.is_none());
    }

    #[tokio::test]
    async fn reconnect_with_empty_uri_keeps_switch_on_but_starts_nothing() {
        // enabled=true + 空 uri：reconnect 会调 start_async，由它自己判定不落库。
        let rec = Recorder::new(&cfg_with(true, "postgres://old/db"));
        rec.reconnect(String::new(), true).await.unwrap();
        assert!(rec.is_enabled());
        assert!(rec.pool.read().await.is_none());
        assert!(rec.worker.read().await.is_none());
    }

    // ---------- 查询在「无连接池」时的降级 ----------

    #[tokio::test]
    async fn query_logs_without_pool_returns_empty_and_zero_total() {
        let rec = Recorder::new(&cfg_with(false, ""));
        let (rows, total) = rec
            .query_logs(&PluginTriggerLogQuery::default().normalize())
            .await;
        assert!(rows.is_empty());
        assert_eq!(total, 0);
    }

    #[tokio::test]
    async fn query_stats_without_pool_returns_zeroed_statistics() {
        let rec = Recorder::new(&cfg_with(true, ""));
        let stats = rec
            .query_stats(&PluginTriggerLogQuery::default().normalize())
            .await;
        assert_eq!(stats.total_count, 0);
        assert_eq!(stats.success_count, 0);
        assert_eq!(stats.failed_count, 0);
        assert_eq!(stats.avg_duration_ms, 0.0);
    }

    #[tokio::test]
    async fn stats_without_pool_equals_default_statistics() {
        // stats() 只是 query_stats(default query) 的语法糖，降级值必须一致。
        let rec = Recorder::new(&cfg_with(false, ""));
        let s = rec.stats().await;
        let d = PluginTriggerLogStatistics::default();
        assert_eq!(s.total_count, d.total_count);
        assert_eq!(s.success_count, d.success_count);
        assert_eq!(s.failed_count, d.failed_count);
        assert_eq!(s.avg_duration_ms, d.avg_duration_ms);
    }

    // ---------- parse_duration ----------

    #[test]
    fn parse_duration_seconds_and_minutes() {
        assert_eq!(parse_duration("5s"), std::time::Duration::from_secs(5));
        assert_eq!(parse_duration("10s"), std::time::Duration::from_secs(10));
        assert_eq!(parse_duration("2m"), std::time::Duration::from_secs(120));
        assert_eq!(parse_duration(" 7s "), std::time::Duration::from_secs(7));
    }

    #[test]
    fn parse_duration_zero_is_clamped_to_one_unit() {
        // 0s/0m 会让 interval 归零，ticker 每轮都空转刷库，必须抬到 1 个单位。
        assert_eq!(parse_duration("0s"), std::time::Duration::from_secs(1));
        assert_eq!(parse_duration("0m"), std::time::Duration::from_secs(60));
    }

    #[test]
    fn parse_duration_falls_back_to_five_seconds() {
        // 无法识别的写法统一退化成 5s，保证批处理仍在推进。
        for bogus in ["", "abc", "5", "5x", "s", "m", "-3s", "1h", "1.5s"] {
            assert_eq!(
                parse_duration(bogus),
                std::time::Duration::from_secs(5),
                "{bogus:?} 应退化为 5s"
            );
        }
    }

    #[test]
    fn parse_duration_accepts_large_values() {
        assert_eq!(
            parse_duration("3600s"),
            std::time::Duration::from_secs(3600)
        );
        assert_eq!(parse_duration("10m"), std::time::Duration::from_secs(600));
    }

    // ---------- push_filters：SQL 结构 ----------

    fn sql_for(q: &PluginTriggerLogQuery) -> String {
        let mut qb = QueryBuilder::<Postgres>::new("SELECT 1 FROM plugin_trigger_logs");
        push_filters(&mut qb, q);
        qb.sql().to_string()
    }

    #[test]
    fn push_filters_empty_query_adds_no_where_clause() {
        // 全空过滤时必须一个条件都不加，否则多余的 WHERE 会改变统计基数。
        assert_eq!(
            sql_for(&PluginTriggerLogQuery::default()),
            "SELECT 1 FROM plugin_trigger_logs"
        );
    }

    #[test]
    fn push_filters_single_condition_uses_where() {
        let q = PluginTriggerLogQuery {
            group_id: Some(42),
            ..Default::default()
        };
        assert_eq!(
            sql_for(&q),
            "SELECT 1 FROM plugin_trigger_logs WHERE group_id = $1"
        );
    }

    #[test]
    fn push_filters_second_condition_switches_to_and() {
        let q = PluginTriggerLogQuery {
            group_id: Some(42),
            success: Some(true),
            ..Default::default()
        };
        assert_eq!(
            sql_for(&q),
            "SELECT 1 FROM plugin_trigger_logs WHERE group_id = $1 AND success = $2"
        );
    }

    #[test]
    fn push_filters_emits_all_ten_columns_in_stable_order() {
        // 顺序是固定契约：每列各绑定一个占位符，共 10 个参数。
        let start = DateTime::from_timestamp(1, 0).unwrap();
        let end = DateTime::from_timestamp(2, 0).unwrap();
        let q = PluginTriggerLogQuery {
            group_id: Some(1),
            user_id: Some(2),
            plugin_id: Some("p".into()),
            listener_id: Some("l".into()),
            listener_type: Some("t".into()),
            trace_id: Some("tr".into()),
            message_seq: Some("7".into()),
            success: Some(false),
            start_time: Some(start),
            end_time: Some(end),
            sort_by: "duration_ms".into(),
            sort_desc: true,
            page: 1,
            page_size: 20,
        };
        let sql = sql_for(&q);
        let expected = "SELECT 1 FROM plugin_trigger_logs \
WHERE group_id = $1 AND user_id = $2 AND plugin_id = $3 AND listener_id = $4 \
AND listener_type = $5 AND trace_id = $6 AND message_seq = $7 AND success = $8 \
AND triggered_at >= $9 AND triggered_at <= $10";
        assert_eq!(sql, expected);
    }

    #[test]
    fn push_filters_skips_none_columns_without_consuming_placeholders() {
        // 关键回归点：只填 plugin_id 时占位符必须是 $1 而不是 $3，
        // 否则 None 分支误 push 会让后续参数全部错位。
        let q = PluginTriggerLogQuery {
            plugin_id: Some("only".into()),
            ..Default::default()
        };
        assert_eq!(
            sql_for(&q),
            "SELECT 1 FROM plugin_trigger_logs WHERE plugin_id = $1"
        );
    }

    #[test]
    fn push_filters_keeps_some_false_and_some_empty_string_as_conditions() {
        // success=Some(false) 与 plugin_id=Some("") 都是「有值」，不能当 None 跳过。
        let q = PluginTriggerLogQuery {
            success: Some(false),
            plugin_id: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(
            sql_for(&q),
            "SELECT 1 FROM plugin_trigger_logs WHERE plugin_id = $1 AND success = $2"
        );
    }

    #[test]
    fn push_filters_time_range_is_inclusive_on_both_ends() {
        let q = PluginTriggerLogQuery {
            start_time: Some(DateTime::from_timestamp(1, 0).unwrap()),
            ..Default::default()
        };
        assert!(sql_for(&q).contains("triggered_at >= $1"));
        let q2 = PluginTriggerLogQuery {
            end_time: Some(DateTime::from_timestamp(2, 0).unwrap()),
            ..Default::default()
        };
        // 前端常把起止传成同一时刻，双闭区间才能命中单点。
        assert!(sql_for(&q2).contains("triggered_at <= $1"));
    }

    // ---------- DTO / 统计的形状契约 ----------

    #[test]
    fn statistics_default_is_all_zero() {
        let s = PluginTriggerLogStatistics::default();
        assert_eq!((s.total_count, s.success_count, s.failed_count), (0, 0, 0));
        assert_eq!(s.avg_duration_ms, 0.0);
    }

    #[test]
    fn statistics_serializes_with_web_field_names() {
        let v = serde_json::to_value(PluginTriggerLogStatistics {
            total_count: 10,
            success_count: 7,
            failed_count: 3,
            avg_duration_ms: 12.5,
        })
        .unwrap();
        assert_eq!(
            v,
            json!({
                "total_count": 10,
                "success_count": 7,
                "failed_count": 3,
                "avg_duration_ms": 12.5
            })
        );
    }

    #[test]
    fn dto_serializes_with_web_field_names() {
        // WebUI 直接吃这些键名，任何改名都是破坏性变更，故在此钉住形状。
        let dto = PluginTriggerLogDto {
            trace_id: "t1".into(),
            plugin_id: "p".into(),
            listener_id: "l".into(),
            listener_type: "command".into(),
            group_id: 10,
            user_id: 20,
            self_id: 30,
            message_id: 40,
            message_seq: "50".into(),
            trigger_data: json!({"k": "v"}),
            success: true,
            duration_ms: 60,
            error_message: String::new(),
            triggered_at: "2023-11-14T22:13:20+00:00".into(),
            recorded_at: "2023-11-14T22:13:21+00:00".into(),
        };
        let v = serde_json::to_value(&dto).unwrap();
        let obj = v.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "duration_ms",
                "error_message",
                "group_id",
                "listener_id",
                "listener_type",
                "message_id",
                "message_seq",
                "plugin_id",
                "recorded_at",
                "self_id",
                "success",
                "trace_id",
                "trigger_data",
                "triggered_at",
                "user_id"
            ]
        );
        assert_eq!(obj["trace_id"], json!("t1"));
        assert_eq!(obj["group_id"], json!(10));
        assert_eq!(obj["success"], json!(true));
        assert_eq!(obj["duration_ms"], json!(60));
        assert_eq!(obj["trigger_data"], json!({"k": "v"}));
        // 两个时间是字符串而非对象，前端直接展示。
        assert!(obj["triggered_at"].is_string());
        assert!(obj["recorded_at"].is_string());
    }

    #[test]
    fn trigger_record_clone_keeps_payload() {
        let r = sample_record("trace-clone");
        let c = r.clone();
        assert_eq!(c.trace_id, "trace-clone");
        assert_eq!(c.triggered_at, r.triggered_at);
        assert_eq!(c.trigger_data, json!({"cmd": "hi"}));
    }

    // ---------- flush_batch：落盘失败不阻塞、缓冲必清空 ----------

    /// connect_lazy 不做任何 I/O，可以用它拿到一个「空转」连接池；
    /// 指向 127.0.0.1:1 保证真正执行 SQL 时必然被拒连。
    fn refused_pool() -> PgPool {
        PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(500))
            .connect_lazy("postgres://u:p@127.0.0.1:1/nyanyabot_test")
            .expect("connect_lazy 只解析配置，不连接")
    }

    #[tokio::test]
    async fn flush_batch_with_empty_buffer_is_noop() {
        let pool = refused_pool();
        let mut buf: Vec<TriggerRecord> = vec![];
        flush_batch(&pool, &mut buf).await;
        assert!(buf.is_empty());
        pool.close().await;
    }

    #[tokio::test]
    async fn flush_batch_drains_buffer_even_when_inserts_fail() {
        // 落盘失败只 warn，绝不把记录留在缓冲里——否则缓冲区会无限增长，
        // 并把同一批坏数据反复重放。
        let pool = refused_pool();
        let mut buf = vec![sample_record("fail-1"), sample_record("fail-2")];
        flush_batch(&pool, &mut buf).await;
        assert!(buf.is_empty(), "无论成败，缓冲必须被 drain");
        pool.close().await;
    }
}
