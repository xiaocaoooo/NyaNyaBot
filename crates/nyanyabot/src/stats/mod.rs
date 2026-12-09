use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub recv_count: i64,
    pub sent_count: i64,
    pub filtered_self_count: i64,
    pub filtered_non_group_count: i64,
    pub dedup_count: i64,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub plugin_sent_stats: HashMap<String, i64>,
    pub start_time: DateTime<Utc>,
    pub uptime: String,
}

#[derive(Debug)]
pub struct Stats {
    recv: AtomicI64,
    sent: AtomicI64,
    filtered_self: AtomicI64,
    filtered_non_group: AtomicI64,
    dedup: AtomicI64,
    plugin_sent: DashMap<String, AtomicI64>,
    start: Mutex<std::time::Instant>,
    start_wall: Mutex<DateTime<Utc>>,
}

impl Stats {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            recv: AtomicI64::new(0),
            sent: AtomicI64::new(0),
            filtered_self: AtomicI64::new(0),
            filtered_non_group: AtomicI64::new(0),
            dedup: AtomicI64::new(0),
            plugin_sent: DashMap::new(),
            start: Mutex::new(std::time::Instant::now()),
            start_wall: Mutex::new(Utc::now()),
        })
    }

    pub fn inc_recv(&self) {
        self.recv.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_sent(&self) {
        self.sent.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_sent_by_plugin(&self, plugin_id: &str) {
        if plugin_id.is_empty() {
            return;
        }
        self.inc_plugin_sent_only(plugin_id);
        self.inc_sent();
    }

    /// Per-plugin counter only (Go host.IncPluginSent); global sent is owned by reversews.
    pub fn inc_plugin_sent_only(&self, plugin_id: &str) {
        if plugin_id.is_empty() {
            return;
        }
        self.plugin_sent
            .entry(plugin_id.to_string())
            .or_insert_with(|| AtomicI64::new(0))
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_filtered_self(&self) {
        self.filtered_self.fetch_add(1, Ordering::Relaxed);
    }

    /// 历史指标：过去用于统计"非群聊消息被命令监听过滤"的数量。
    ///
    /// 命令监听现已放开到私聊与临时会话，因此该计数不再递增；仅为兼容 WebUI 与
    /// 旧版快照结构而保留（恒为 0）。
    #[allow(dead_code)]
    pub fn inc_filtered_non_group(&self) {
        self.filtered_non_group.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_dedup(&self) {
        self.dedup.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Snapshot {
        let start = *self.start.lock();
        let elapsed = start.elapsed();
        let mut plugin_sent_stats = HashMap::new();
        for entry in self.plugin_sent.iter() {
            plugin_sent_stats.insert(entry.key().clone(), entry.value().load(Ordering::Relaxed));
        }
        Snapshot {
            recv_count: self.recv.load(Ordering::Relaxed),
            sent_count: self.sent.load(Ordering::Relaxed),
            filtered_self_count: self.filtered_self.load(Ordering::Relaxed),
            filtered_non_group_count: self.filtered_non_group.load(Ordering::Relaxed),
            dedup_count: self.dedup.load(Ordering::Relaxed),
            plugin_sent_stats,
            start_time: *self.start_wall.lock(),
            uptime: format_uptime(elapsed),
        }
    }
}

fn format_uptime(d: Duration) -> String {
    // Align with Go stats.FormatDuration Chinese output.
    let total = d.as_secs();
    let days = total / 86400;
    let hours = (total % 86400) / 3600;
    let mins = (total % 3600) / 60;
    let secs = total % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}天"));
    }
    if hours > 0 {
        parts.push(format!("{hours}小时"));
    }
    if mins > 0 {
        parts.push(format!("{mins}分"));
    }
    if secs > 0 || parts.is_empty() {
        parts.push(format!("{secs}秒"));
    }
    parts.concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_chinese() {
        assert_eq!(format_uptime(Duration::from_secs(12)), "12秒");
        assert_eq!(format_uptime(Duration::from_secs(60 + 34)), "1分34秒");
        assert_eq!(
            format_uptime(Duration::from_secs(12 * 3600 + 45 * 60 + 23)),
            "12小时45分23秒"
        );
        assert_eq!(
            format_uptime(Duration::from_secs(23 * 86400 + 23 * 3600 + 23 * 60 + 23)),
            "23天23小时23分23秒"
        );
    }
}

#[cfg(test)]
mod tests_extra {
    use super::*;

    // ---------- format_uptime 的零值省略与边界 ----------

    /// `parts.is_empty()` 那条兜底是唯一能让输出非空的东西：若去掉，刚启动的宿主
    /// WebUI「运行时长」一格会是**空白**（不是 0 秒），看起来像数据没加载出来。
    /// 顺带锁死「向下取整」：999ms 必须还是 `0秒`，不能四舍五入——
    /// uptime 被提前进位，用户就会认为进程比实际多活了一截。
    #[test]
    fn a_zero_or_sub_second_uptime_is_zero_seconds_not_an_empty_string() {
        assert_eq!(format_uptime(Duration::ZERO), "0秒");
        assert_eq!(format_uptime(Duration::from_millis(999)), "0秒");
        assert_eq!(format_uptime(Duration::from_millis(1_000)), "1秒");
        // 60 秒整：分位进位、秒位归零后必须被省略，而不是写成 "1分0秒"
        assert_eq!(format_uptime(Duration::from_secs(60)), "1分");
    }

    /// 每个单位**恰好进位**的那一刻，低位归零后不得留下 "0小时/0分/0秒" 这类噪声。
    /// 86400 秒必须显示成 `1天` 而不是 `24小时`——Go 侧就是这么渲染的，
    /// 两个宿主版本并排跑时这一格对不上，运维会怀疑统计口径不一致。
    #[test]
    fn each_unit_boundary_omits_the_zero_components() {
        assert_eq!(format_uptime(Duration::from_secs(3_600)), "1小时");
        assert_eq!(format_uptime(Duration::from_secs(86_400)), "1天");
        // 跨单位但中间有一位为 0：必须整段跳过该位（不是补 "0分"）
        assert_eq!(format_uptime(Duration::from_secs(3_600 + 5)), "1小时5秒");
        assert_eq!(format_uptime(Duration::from_secs(86_400 + 60)), "1天1分");
        assert_eq!(
            format_uptime(Duration::from_secs(86_400 + 5)),
            "1天5秒",
            "天与秒之间的 0 小时 / 0 分都不得渲染"
        );
    }

    /// 天位不做周/月折算、小时位必须对 24 取模：`/86400` 与 `%86400` 两处算式
    /// 一旦写成不取模，90000 秒会显示成 `25小时`。
    #[test]
    fn days_roll_over_into_days_and_never_into_weeks() {
        assert_eq!(format_uptime(Duration::from_secs(90_000)), "1天1小时");
        assert_eq!(format_uptime(Duration::from_secs(7 * 86_400)), "7天");
        assert_eq!(
            format_uptime(Duration::from_secs(400 * 86_400)),
            "400天",
            "不做月/年折算，长跑进程的天数必须是真实天数"
        );
    }

    // ---------- 计数器之间的隔离与两个 send 辅助函数的差异 ----------

    /// 五个计数槽各用一个 `AtomicI64`。这类结构最容易出的复制粘贴事故是
    /// 某个 `inc_*` 写到了隔壁字段（例如 `inc_dedup` 增了 `recv`）——
    /// 症状是 WebUI 的「去重数」凭空吃掉了「接收数」，两个数怎么对都对不上。
    /// 这里逐个单独递增，要求**只有**自己那一格变成 1。
    #[test]
    fn each_increment_touches_exactly_its_own_slot() {
        let s = Stats::new();
        s.inc_recv();
        s.inc_filtered_self();
        s.inc_dedup();
        let snap = s.snapshot();
        assert_eq!(snap.recv_count, 1);
        assert_eq!(snap.filtered_self_count, 1);
        assert_eq!(snap.dedup_count, 1);
        // 没碰过的两格必须留在 0
        assert_eq!(
            snap.sent_count, 0,
            "inc_recv/filtered_self/dedup 不得动全局 sent"
        );
        assert_eq!(
            snap.filtered_non_group_count, 0,
            "该指标已无生产调用方（见 inc_filtered_non_group 的文档注释），默认必须为 0"
        );
        assert!(
            snap.plugin_sent_stats.is_empty(),
            "没走插件路径就不该出现插件维度统计"
        );
    }

    /// 这两个函数的**唯一**差异就是全局 `sent` 加不加：
    /// `inc_sent_by_plugin` 两格都加，`inc_plugin_sent_only` 只加插件那一格
    /// （注释写明全局由 reversews 负责）。若有人「顺手统一」让 only 版也加全局，
    /// 一条经手 N 个插件的消息会被记成 N+1 次发送；反过来把 by 版改成只加一格，
    /// WebUI 的「已发送」会直接停在 0。两半都钉住才锁得住这个不对称。
    #[test]
    fn the_two_send_helpers_differ_by_exactly_the_global_counter() {
        let s = Stats::new();
        s.inc_sent_by_plugin("p");
        let snap = s.snapshot();
        assert_eq!(snap.sent_count, 1);
        assert_eq!(snap.plugin_sent_stats.get("p"), Some(&1));

        let s = Stats::new();
        s.inc_plugin_sent_only("p");
        let snap = s.snapshot();
        assert_eq!(snap.sent_count, 0, "only 版绝不能碰全局 sent（会双计）");
        assert_eq!(snap.plugin_sent_stats.get("p"), Some(&1));
    }

    /// 空 plugin_id 时 `inc_sent_by_plugin` **提前返回**，连全局 sent 也不加。
    /// 按现状锁定：宿主内部自发（无插件来源）的消息若走这个入口，用户看到的是
    /// 「机器人明明回了话，WebUI 发送数一直是 0」。这是现状还是缺陷见报告 §5，
    /// 测试只负责让「空 id 静默吞掉全局计数」不再悄悄变化。
    #[test]
    fn an_empty_plugin_id_counts_as_neither_a_plugin_send_nor_a_global_send() {
        let s = Stats::new();
        s.inc_sent_by_plugin("");
        let snap = s.snapshot();
        assert_eq!(
            snap.sent_count, 0,
            "空 id 的提前 return 发生在 inc_sent() 之前"
        );
        assert!(snap.plugin_sent_stats.is_empty());
        // 纯空白不算「空」：只有 len()==0 才跳过，否则 WebUI 会多出一个名为 " " 的插件
        s.inc_plugin_sent_only(" ");
        assert_eq!(s.snapshot().plugin_sent_stats.get(" "), Some(&1));
    }

    /// 插件维度按 id 分桶，互不污染；同一 id 反复递增要在同一格上累加。
    /// 若 `entry().or_insert_with()` 被改成「每次都 insert 新 0 再 +1」，
    /// 每个插件的计数会永远停在 1。
    #[test]
    fn per_plugin_counters_accumulate_without_leaking_across_ids() {
        let s = Stats::new();
        for _ in 0..3 {
            s.inc_plugin_sent_only("a");
        }
        s.inc_plugin_sent_only("b");
        let snap = s.snapshot();
        assert_eq!(snap.plugin_sent_stats.get("a"), Some(&3));
        assert_eq!(snap.plugin_sent_stats.get("b"), Some(&1));
        assert_eq!(snap.plugin_sent_stats.len(), 2);
    }

    /// 历史指标：默认恒为 0，但**递增通路本身是通的**。
    /// 两个方向都要锁：① 生产码若有人重新接上调用方，WebUI 会立刻出现非零值；
    /// ② 若有人把字段从 Snapshot 删了或接错槽，后半个断言会红。
    #[test]
    fn the_historical_non_group_counter_is_wired_but_unused() {
        let s = Stats::new();
        s.inc_recv();
        s.inc_dedup();
        assert_eq!(
            s.snapshot().filtered_non_group_count,
            0,
            "命令监听已放开私聊，该计数不应被递增"
        );
        s.inc_filtered_non_group();
        assert_eq!(
            s.snapshot().filtered_non_group_count,
            1,
            "字段本身必须仍然连着槽位，否则删除它的决定要连测试一起改"
        );
    }

    // ---------- snapshot 的读取语义与线上形状 ----------

    /// `snapshot()` 必须是**只读**：`load(Relaxed)` 不是 `swap(0)`。
    /// WebUI 每隔 `refresh_interval` 秒就拉一次快照，一旦改成「取走即清零」，
    /// 面板上的计数会随刷新次数反复归零，而且没有任何报错。
    /// 同时锁「快照是值拷贝」——已交出的旧快照不随后续递增变化。
    #[test]
    fn a_snapshot_is_a_read_and_is_not_consumed_by_being_taken() {
        let s = Stats::new();
        s.inc_recv();
        s.inc_sent_by_plugin("p");
        let first = s.snapshot();
        let second = s.snapshot();
        assert_eq!(
            first.recv_count, second.recv_count,
            "两次快照必须一致，计数不得被读取消耗"
        );
        assert_eq!(second.sent_count, 1);
        assert_eq!(second.plugin_sent_stats, first.plugin_sent_stats);
        // 旧快照是独立副本：后续递增不得回头改写它
        s.inc_recv();
        s.inc_plugin_sent_only("p");
        assert_eq!(
            first.recv_count, 1,
            "已交出的快照必须是拷贝，不能别名活计数器"
        );
        assert_eq!(first.plugin_sent_stats.get("p"), Some(&1));
        assert_eq!(s.snapshot().plugin_sent_stats.get("p"), Some(&2));
    }

    /// `plugin_sent_stats` 带 `skip_serializing_if = "HashMap::is_empty"`：
    /// 空表时 JSON 里**没有这个键**，非空时才是对象。前端若按「键存在但为 {}」
    /// 写逻辑，就会在冷启动那一帧拿不到数组而报错——两种形状必须分别钉住。
    #[test]
    fn the_plugin_stats_key_is_absent_until_the_first_plugin_send() {
        let s = Stats::new();
        let empty = serde_json::to_value(s.snapshot()).expect("serialize");
        assert!(
            empty.get("plugin_sent_stats").is_none(),
            "空表必须整键省略，而不是序列化成对象：实际为 {empty}"
        );
        s.inc_plugin_sent_only("p");
        let full = serde_json::to_value(s.snapshot()).expect("serialize");
        assert_eq!(full["plugin_sent_stats"]["p"], serde_json::json!(1));
    }

    /// `start_time` 是 `DateTime<Utc>`，序列化成 RFC3339 字符串供 WebUI 直接显示。
    /// 若哪天改成数字时间戳，前端会渲染出 `Invalid Date`（而不是报错），所以连
    /// **形状**一起锁；同时确认它取的是构造那一刻的墙钟，而不是每次快照重新取
    /// （否则「启动时间」会跟着刷新往后爬）。
    #[test]
    fn start_time_is_the_construction_instant_serialized_as_text() {
        let before = chrono::Utc::now();
        let s = Stats::new();
        let snap = s.snapshot();
        let after = chrono::Utc::now();
        assert!(
            snap.start_time >= before - chrono::Duration::seconds(5)
                && snap.start_time <= after + chrono::Duration::seconds(5),
            "start_time 必须落在构造时刻附近，实际 {}",
            snap.start_time
        );
        // 二次快照不得重新采样（否则启动时间会随刷新不断变新）
        assert_eq!(s.snapshot().start_time, snap.start_time);
        let json = serde_json::to_value(&snap).expect("serialize");
        let text = json["start_time"].as_str().unwrap_or_default();
        // 实测形状是 `2026-12-09T11:16:33.047304Z`：UTC 用 `Z` 后缀而非 `+00:00`，
        // 且**小数位长度不固定**（chrono 取 0/3/6/9 位中最短的可表示形式），
        // 所以只能按「可被 RFC3339 解析」锁，任何按定长/定后缀的断言都会随机红。
        assert!(
            text.contains('T') && text.ends_with('Z'),
            "DateTime<Utc> 序列化成 RFC3339 字符串，前端按字符串直接显示：{text}"
        );
        // 不写 matches!(.., Ok(_))：那等于只问「能不能解析」。这里把解析回来的
        // **时刻**与本字段比较，锁的是往返保真——前端拿到的字符串必须能还原成
        // 同一个 start_time，否则哪怕格式合法但丢了时区/截断了秒，也照样是故障。
        match chrono::DateTime::parse_from_rfc3339(text) {
            Ok(reparsed) => assert_eq!(
                reparsed.to_utc(),
                snap.start_time,
                "序列化必须可无损往返：{text}"
            ),
            Err(err) => panic!(
                "改成数字时间戳或别的日期格式，前端那一格会变成 Invalid Date 而不是报错：{err}"
            ),
        }
    }

    /// 并发递增必须**一条不丢**。基线用的是 `fetch_add`，但这类代码极易被
    /// 「优化」成 `store(load() + 1)`——那样低流量下测试照样绿，上线后表现为
    /// 高并发时接收数明显少于实际（排障时会误判成消息没到宿主）。
    /// 8 线程 × 500 次足以让 load/store 版本稳定丢数。
    #[test]
    fn concurrent_increments_never_lose_a_message() {
        const THREADS: usize = 8;
        const PER_THREAD: i64 = 500;
        let s = Stats::new();
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                let s = &s;
                scope.spawn(move || {
                    for _ in 0..PER_THREAD {
                        s.inc_recv();
                        s.inc_sent_by_plugin("hot");
                    }
                });
            }
        });
        let snap = s.snapshot();
        assert_eq!(snap.recv_count, (THREADS as i64) * PER_THREAD);
        assert_eq!(
            snap.sent_count,
            (THREADS as i64) * PER_THREAD,
            "全局 sent 与插件维度必须同步递增，二者不同即说明有丢更新"
        );
        assert_eq!(
            snap.plugin_sent_stats.get("hot"),
            Some(&(THREADS as i64 * PER_THREAD)),
            "DashMap entry 路径在并发下也必须不丢数"
        );
    }
}
