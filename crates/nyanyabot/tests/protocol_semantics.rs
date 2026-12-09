//! 协议层与基础设施**公开 API 语义**的集成测试。
//!
//! 与库内 `#[cfg(test)]` 单测的分工：那些测的是模块内部实现，本文件从
//! **外部调用方视角**锁定跨模块的行为契约——尤其是 `doc-test-matrix.md` §十一
//! 记录为「没有独立单测」的两条聚合语义（`lookup_group_name` / `all_bots`），
//! 以及 `resolve` 的四级消歧规则、去重 TTL、统计口径、配置启用判定、
//! overrides 改写链。这些都是**改了会静默降级插件行为**的地方。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nyanyabot::config::ProtocolsConfig;
use nyanyabot::dedup::{Deduper, MemoryDeduper};
use nyanyabot::onebot::ob11::ApiResponse;
use nyanyabot::protocol::{
    Capabilities, ProtocolAdapter, ProtocolKind, ProtocolRegistry, UNSUPPORTED_ACTION_RETCODE,
    is_unsupported_action, parse_native_action, unsupported_action_response,
};
use nyanyabot::stats::Stats;
use nyanyabot::util::overrides::{
    CommandPattern, OverrideRule, apply_overrides, match_command_after_override,
    test_override_response,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// 测试替身：可按需配置 kind / bot_ids / 群名表 / 能力集
// ---------------------------------------------------------------------------

struct FakeAdapter {
    kind: ProtocolKind,
    bot_ids: Vec<i64>,
    /// group_id → 群名。`Some("")` 用来模拟「有键但值为空」的降级实现。
    group_names: HashMap<i64, String>,
    features: Vec<String>,
    /// 覆写 bots() 时的视图数量；`None` 表示走 trait 默认实现（由 bot_ids 合成）。
    bots_override: Option<Vec<nyanyabot::protocol::BotView>>,
}

impl FakeAdapter {
    fn new(kind: ProtocolKind, bot_ids: Vec<i64>) -> Arc<Self> {
        Arc::new(Self {
            kind,
            bot_ids,
            group_names: HashMap::new(),
            features: vec!["send_msg".into()],
            bots_override: None,
        })
    }

    /// builder 走 `Arc<Self>`：新建的 Arc 引用数为 1，`get_mut` 必然成功，
    /// 这样链式构造完可以直接 `register(...)`（Arc<FakeAdapter> 向上转型）。
    fn with_groups(mut self: Arc<Self>, pairs: &[(&str, &str)]) -> Arc<Self> {
        {
            let me = Arc::get_mut(&mut self).expect("新建 Arc 引用数为 1");
            for (id, name) in pairs {
                me.group_names
                    .insert(id.parse().expect("数字 group_id"), (*name).into());
            }
        }
        self
    }

    fn with_features(mut self: Arc<Self>, features: &[&str]) -> Arc<Self> {
        {
            let me = Arc::get_mut(&mut self).expect("新建 Arc 引用数为 1");
            me.features = features.iter().map(|s| (*s).into()).collect();
        }
        self
    }

    /// 显式指定 bots() 返回值，模拟「具备更丰富元数据」的适配器。
    fn with_bots(mut self: Arc<Self>, bots: Vec<nyanyabot::protocol::BotView>) -> Arc<Self> {
        {
            let me = Arc::get_mut(&mut self).expect("新建 Arc 引用数为 1");
            me.bots_override = Some(bots);
        }
        self
    }
}

#[async_trait]
impl ProtocolAdapter for FakeAdapter {
    fn kind(&self) -> ProtocolKind {
        self.kind
    }

    fn bot_ids(&self) -> Vec<i64> {
        self.bot_ids.clone()
    }

    async fn call(
        &self,
        _self_id: i64,
        action: &str,
        _params: Value,
    ) -> anyhow::Result<ApiResponse> {
        Ok(ApiResponse {
            status: "ok".into(),
            retcode: 0,
            msg: format!("called {action} on {}", self.kind),
            wording: String::new(),
            data: json!({"protocol": self.kind.as_str()}),
            echo: String::new(),
        })
    }

    async fn call_native(
        &self,
        _self_id: i64,
        action: &str,
        _params: Value,
    ) -> anyhow::Result<Value> {
        Ok(json!({"native": action, "protocol": self.kind.as_str()}))
    }

    fn capabilities(&self) -> Capabilities {
        let feats: Vec<&str> = self.features.iter().map(String::as_str).collect();
        Capabilities::new(self.kind, &feats)
    }

    fn group_name(&self, group_id: i64) -> Option<String> {
        self.group_names.get(&group_id).cloned()
    }

    fn bots(&self) -> Vec<nyanyabot::protocol::BotView> {
        self.bots_override.clone().unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// doc-test-matrix §十一 缺口 ①：lookup_group_name 跨适配器聚合
// ---------------------------------------------------------------------------

/// 群名反查必须**跳过不具备该能力的协议**，取第一个非空结果。
/// 若实现改成「取第一个适配器的结果」，纯 OneBot 缓存未命中时就会永远返回 None，
/// 群名日志会大面积变空——所以这条契约要钉死。
#[test]
fn lookup_group_name_skips_adapters_without_the_capability() {
    let mut reg = ProtocolRegistry::new();
    // Milky 没有群列表概念：group_name 恒 None（trait 默认实现）
    reg.register(FakeAdapter::new(ProtocolKind::Milky, vec![10001]));
    // OneBot 有群名缓存，认得 20001
    reg.register(
        FakeAdapter::new(ProtocolKind::OneBot, vec![10001]).with_groups(&[("20001", "测试群")]),
    );

    assert_eq!(
        reg.lookup_group_name(20001).as_deref(),
        Some("测试群"),
        "第一个适配器不认得群 id 时必须继续问下一个"
    );
    assert_eq!(
        reg.lookup_group_name(99999),
        None,
        "所有协议都不认得的群必须返回 None，不能编造"
    );
}

/// 只有**空串/纯空白**的名字不算有效结果——否则会渲染出「」（空括号群名）。
#[test]
fn lookup_group_name_rejects_blank_names() {
    let blank = "   ";
    let mut reg = ProtocolRegistry::new();
    reg.register(FakeAdapter::new(ProtocolKind::OneBot, vec![1]).with_groups(&[("20001", blank)]));
    reg.register(
        FakeAdapter::new(ProtocolKind::Milky, vec![1]).with_groups(&[("20001", "真群名")]),
    );

    assert_eq!(
        reg.lookup_group_name(20001).as_deref(),
        Some("真群名"),
        "纯空白群名必须被跳过，继续找下一个非空值"
    );
}

// ---------------------------------------------------------------------------
// doc-test-matrix §十一 缺口 ②：all_bots 跨协议聚合
// ---------------------------------------------------------------------------

/// WebUI 的 bot 列表必须聚合**所有**协议。早先只查反向 WS 连接表，
/// 纯 Milky / Satori 部署下即使已连上也显示「0 个机器人」。
#[test]
fn all_bots_aggregates_across_protocols() {
    use nyanyabot::protocol::BotView;

    let mut reg = ProtocolRegistry::new();
    // 空注册表：不能 panic，必须是空列表
    assert!(reg.all_bots().is_empty());

    let milky = FakeAdapter::new(ProtocolKind::Milky, vec![30001]).with_bots(vec![
        BotView {
            self_id: 30001,
            protocol: ProtocolKind::Milky,
            nickname: "milky机器人".into(),
            online: true,
            ..Default::default()
        },
        BotView {
            self_id: 30002,
            protocol: ProtocolKind::Milky,
            nickname: "milky二号".into(),
            online: false,
            ..Default::default()
        },
    ]);
    let satori = FakeAdapter::new(ProtocolKind::Satori, vec![40001]).with_bots(vec![BotView {
        self_id: 40001,
        protocol: ProtocolKind::Satori,
        nickname: "satori机器人".into(),
        online: true,
        ..Default::default()
    }]);
    reg.register(milky);
    reg.register(satori);

    let bots = reg.all_bots();
    assert_eq!(bots.len(), 3, "两个协议各贡献自己的 bot，总数必须相加");
    // 每个条目的 protocol 字段必须来自**它的来源适配器**，不能串味
    assert_eq!(bots[0].protocol, ProtocolKind::Milky);
    assert_eq!(bots[1].protocol, ProtocolKind::Milky);
    assert_eq!(bots[2].protocol, ProtocolKind::Satori);
    assert_eq!(bots[1].self_id, 30002);
    assert!(
        !bots[1].online,
        "离线的 bot 要保留并如实标 offline，不能丢弃"
    );
}

// ---------------------------------------------------------------------------
// all_bot_ids：去重 + 升序（自机回环过滤的地基）
// ---------------------------------------------------------------------------

/// 自机过滤靠这个列表；漏一个 id 或返回重复都会让机器人响应自己的消息形成回环。
#[test]
fn all_bot_ids_is_deduped_and_ascending() {
    let mut reg = ProtocolRegistry::new();
    reg.register(FakeAdapter::new(ProtocolKind::OneBot, vec![300, 100]));
    reg.register(FakeAdapter::new(ProtocolKind::Milky, vec![200, 100])); // 100 与上重复
    reg.register(FakeAdapter::new(ProtocolKind::Satori, vec![])); // 空列表不影响

    assert_eq!(reg.all_bot_ids(), vec![100, 200, 300], "必须去重且升序");
}

#[test]
fn registry_len_is_empty_are_consistent() {
    let mut reg = ProtocolRegistry::new();
    assert!(reg.is_empty());
    assert!(reg.adapters().is_empty());
    reg.register(FakeAdapter::new(ProtocolKind::OneBot, vec![1]));
    assert!(!reg.is_empty());
    assert_eq!(reg.len(), 1);
    assert_eq!(reg.adapters().len(), 1);
}

// ---------------------------------------------------------------------------
// resolve：四级消歧规则
// ---------------------------------------------------------------------------

/// 规则 1：self_id 命中某适配器声明的账号 → 用它（与注册顺序无关）。
#[test]
fn resolve_prefers_exact_self_id_match() {
    let mut reg = ProtocolRegistry::new();
    reg.register(FakeAdapter::new(ProtocolKind::OneBot, vec![111]));
    reg.register(FakeAdapter::new(ProtocolKind::Milky, vec![222]));
    assert_eq!(reg.resolve(222).unwrap().kind(), ProtocolKind::Milky);
    assert_eq!(reg.resolve(111).unwrap().kind(), ProtocolKind::OneBot);
}

/// 规则 2：self_id=0 且**只有一个**适配器真的连上机器人 → 用它。
/// 纯 Milky 部署下 OneBot 的 bot 列表恒空，没有这层消歧就永远报 multiple protocols。
#[test]
fn resolve_disambiguates_zero_self_id_by_connected_bots() {
    let mut reg = ProtocolRegistry::new();
    reg.register(FakeAdapter::new(ProtocolKind::OneBot, vec![])); // 已注册但没连上机器人
    reg.register(FakeAdapter::new(ProtocolKind::Milky, vec![777]));
    assert_eq!(
        reg.resolve(0).unwrap().kind(),
        ProtocolKind::Milky,
        "唯一连着机器人的适配器必须被选中，不让调用方去猜"
    );
}

/// 规则 3：只有一个适配器（哪怕 bot 为空）→ 用它。
#[test]
fn resolve_falls_back_to_single_adapter() {
    let mut reg = ProtocolRegistry::new();
    reg.register(FakeAdapter::new(ProtocolKind::Satori, vec![]));
    assert_eq!(reg.resolve(0).unwrap().kind(), ProtocolKind::Satori);
}

/// 规则 4：多个适配器都连着机器人且未指定 self_id → 明确报错，不猜。
#[test]
fn resolve_ambiguous_without_self_id_is_an_error() {
    let mut reg = ProtocolRegistry::new();
    reg.register(FakeAdapter::new(ProtocolKind::OneBot, vec![111]));
    reg.register(FakeAdapter::new(ProtocolKind::Milky, vec![222]));
    // `dyn ProtocolAdapter` 没有 Debug，用 map(drop) 把 Ok 侧换成 () 再取错误
    let err = reg.resolve(0).map(drop).unwrap_err().to_string();
    assert!(
        err.contains("multiple protocols"),
        "报错文案要能指路（要求显式 self_id），实际：{err}"
    );
}

#[test]
fn resolve_on_empty_registry_reports_no_adapter() {
    let reg = ProtocolRegistry::new();
    let err = reg.resolve(1).map(drop).unwrap_err().to_string();
    assert!(
        err.contains("no protocol adapter registered"),
        "实际：{err}"
    );
}

// ---------------------------------------------------------------------------
// resolve_kind：逃生门按协议种类定位
// ---------------------------------------------------------------------------

#[test]
fn resolve_kind_rejects_unconfigured_protocol_and_foreign_self_id() {
    let mut reg = ProtocolRegistry::new();
    reg.register(FakeAdapter::new(ProtocolKind::Milky, vec![555]));

    // 未配置的协议
    let err = reg
        .resolve_kind(ProtocolKind::Satori, 0)
        .map(drop)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not configured"), "实际：{err}");

    // 协议在，但该 self_id 不属于它
    let err = reg
        .resolve_kind(ProtocolKind::Milky, 999)
        .map(drop)
        .unwrap_err()
        .to_string();
    assert!(err.contains("has no bot"), "实际：{err}");

    // 正确组合
    assert_eq!(
        reg.resolve_kind(ProtocolKind::Milky, 555).unwrap().kind(),
        ProtocolKind::Milky
    );
    // self_id=0 表示「不校验账号归属」，应当放行
    assert!(reg.resolve_kind(ProtocolKind::Milky, 0).is_ok());
}

#[test]
fn capabilities_are_aggregated_per_adapter() {
    let mut reg = ProtocolRegistry::new();
    reg.register(
        FakeAdapter::new(ProtocolKind::OneBot, vec![1])
            .with_features(&["send_msg", "get_group_list"]),
    );
    reg.register(FakeAdapter::new(ProtocolKind::Milky, vec![2]).with_features(&["send_msg"]));
    let caps = reg.capabilities();
    assert_eq!(caps.len(), 2, "每个适配器各出一条能力");
    assert!(
        caps.iter()
            .any(|c| c.protocol == ProtocolKind::OneBot && c.supports("get_group_list"))
    );
    assert!(
        !caps
            .iter()
            .any(|c| c.protocol == ProtocolKind::Milky && c.supports("get_group_list")),
        "能力必须按协议隔离，不能把 OneBot 的能力算到 Milky 头上"
    );
}

// ---------------------------------------------------------------------------
// ProtocolKind / parse_native_action / Capabilities
// ---------------------------------------------------------------------------

/// `parse` 漏一个别名不会报错，只会让请求静默降级成普通 action 路由到错误适配器。
#[test]
fn protocol_kind_parse_covers_all_documented_aliases() {
    let ok: &[(&str, ProtocolKind)] = &[
        ("onebot", ProtocolKind::OneBot),
        ("OneBot11", ProtocolKind::OneBot),
        (" ob11 ", ProtocolKind::OneBot),
        ("onebot_v11", ProtocolKind::OneBot),
        ("milky", ProtocolKind::Milky),
        ("MILKY", ProtocolKind::Milky),
        ("satori", ProtocolKind::Satori),
        ("connect", ProtocolKind::Connect),
        ("nyaNyaBotConnect", ProtocolKind::Connect),
        ("nyanyabot_connect", ProtocolKind::Connect),
    ];
    for (raw, want) in ok {
        assert_eq!(
            ProtocolKind::parse(raw),
            Some(*want),
            "别名 {raw:?} 必须可解析"
        );
    }
    for bad in ["", "  ", "telegram", "onebot12", "native"] {
        assert_eq!(
            ProtocolKind::parse(bad),
            None,
            "{bad:?} 不该被解析成任何协议"
        );
    }
}

#[test]
fn protocol_kind_as_str_and_serde_are_lowercase() {
    for k in [
        ProtocolKind::OneBot,
        ProtocolKind::Milky,
        ProtocolKind::Satori,
        ProtocolKind::Connect,
    ] {
        assert_eq!(
            serde_json::to_value(k).unwrap(),
            Value::String(k.as_str().to_string()),
            "WebUI 依赖小写字面量，serde 表示必须与 as_str 一致"
        );
    }
    assert_eq!(ProtocolKind::OneBot.to_string(), "onebot");
}

/// 逃生门只在**第一个**点号切分：Satori 的 action 自身带点号命名空间。
#[test]
fn parse_native_action_splits_on_first_dot_only() {
    assert_eq!(
        parse_native_action("native:milky.get_cookies"),
        Some((ProtocolKind::Milky, "get_cookies"))
    );
    assert_eq!(
        parse_native_action("native:satori.message.create"),
        Some((ProtocolKind::Satori, "message.create")),
        "satori 的点号命名空间必须完整保留"
    );
    for bad in [
        "get_cookies",       // 没有前缀
        "native:milky",      // 没有点号
        "native:milky.",     // 点号后为空
        "native:telegram.x", // 未知协议
        "native:.x",         // 协议名为空
    ] {
        assert_eq!(
            parse_native_action(bad),
            None,
            "{bad:?} 必须解析失败而不是降级"
        );
    }
}

#[test]
fn capabilities_supports_is_exact_match() {
    let caps = Capabilities::new(ProtocolKind::Milky, &["send_msg", "get_msg"]);
    assert_eq!(caps.protocol, ProtocolKind::Milky);
    assert!(caps.supports("send_msg"));
    assert!(!caps.supports("send"), "前缀相同也不算支持");
    assert!(!caps.supports(""));
}

// ---------------------------------------------------------------------------
// 「协议不支持」的结构化失败（1404）
// ---------------------------------------------------------------------------

/// 三种适配器措辞都要被识别——识别不到就会把业务失败升级成 gRPC internal，
/// 插件被迫感知底层协议，违背「插件无感」。
#[test]
fn is_unsupported_action_recognizes_all_adapter_wordings() {
    for msg in [
        "unsupported action 'set_group_card' on milky",
        "satori: no mapping for onebot action 'get_group_honor_info'",
        "satori: action 'set_essence_msg' has no satori equivalent",
    ] {
        let err = anyhow::anyhow!(msg);
        assert!(is_unsupported_action(&err), "措辞未被识别：{msg}");
    }
}

#[test]
fn is_unsupported_action_does_not_swallow_transport_errors() {
    for msg in [
        "connection reset by peer",
        "request timed out after 30s",
        "invalid utf-8 sequence",
    ] {
        let err = anyhow::anyhow!(msg);
        assert!(
            !is_unsupported_action(&err),
            "传输层故障不能被误判成「不支持」，否则真实故障被伪装成 1404：{msg}"
        );
    }
}

#[test]
fn unsupported_action_response_matches_onebot_failed_shape() {
    let resp = unsupported_action_response("set_group_card", "milky");
    assert_eq!(resp.retcode, UNSUPPORTED_ACTION_RETCODE);
    assert_eq!(
        UNSUPPORTED_ACTION_RETCODE, 1404,
        "OneBot 语义里 1404 = 无此动作"
    );
    assert_eq!(resp.status, "failed");
    assert!(
        resp.msg.contains("set_group_card") && resp.msg.contains("milky"),
        "msg 要同时含动作与协议，便于排查：{}",
        resp.msg
    );
    assert!(!resp.wording.is_empty(), "中文提示不能为空（前端直接展示）");
    assert!(resp.data.is_null() && resp.echo.is_empty());
}

// ---------------------------------------------------------------------------
// MemoryDeduper：自机/重传去重语义
// ---------------------------------------------------------------------------

#[test]
fn dedup_marks_first_sighting_only_within_a_group() {
    let d = MemoryDeduper::new(60);
    assert!(d.try_mark_processed(20001, 777), "首次出现必须放行");
    assert!(!d.try_mark_processed(20001, 777), "同群同 seq 重复必须拦下");
    assert!(
        d.try_mark_processed(20002, 777),
        "seq 只在群内唯一，跨群不得互相干扰"
    );
    assert!(d.try_mark_processed(20001, 778), "同群不同 seq 是两条消息");
}

#[test]
fn dedup_zero_seq_is_still_deduplicated_consistently() {
    // real_seq=0 表示协议没给序号；行为要保持一致（拦重复），
    // 由调用方决定是否用 0 参与去重，这里只钉住纯函数语义。
    let d = MemoryDeduper::new(60);
    assert!(d.try_mark_processed(20001, 0));
    assert!(!d.try_mark_processed(20001, 0));
}

#[tokio::test]
async fn dedup_entries_expire_after_ttl() {
    let d = MemoryDeduper::new(1); // ttl 下限 1 秒
    assert!(d.try_mark_processed(1, 1));
    assert!(!d.try_mark_processed(1, 1));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        d.try_mark_processed(1, 1),
        "超过 TTL 后同 key 应重新放行，否则长命进程的去重表会无限增长并吞掉新消息"
    );
}

// ---------------------------------------------------------------------------
// Stats：计数口径（WebUI 与 /full_stat 的数据源）
// ---------------------------------------------------------------------------

#[test]
fn stats_counts_are_independent() {
    let s = Stats::new();
    s.inc_recv();
    s.inc_recv();
    s.inc_sent();
    s.inc_filtered_self();
    s.inc_dedup();
    let snap = s.snapshot();
    assert_eq!(snap.recv_count, 2);
    assert_eq!(snap.sent_count, 1);
    assert_eq!(snap.filtered_self_count, 1);
    assert_eq!(snap.dedup_count, 1);
}

/// `inc_sent_by_plugin` 同时计全局 sent；`inc_plugin_sent_only` **只**计插件维度。
/// 两者混淆会让 sent_count 重复计数（历史上踩过）。
#[test]
fn plugin_sent_counters_differ_in_whether_global_sent_moves() {
    let s = Stats::new();
    s.inc_sent_by_plugin("external.echo");
    assert_eq!(s.snapshot().sent_count, 1, "by_plugin 要动全局 sent");
    assert_eq!(s.snapshot().plugin_sent_stats["external.echo"], 1);

    s.inc_plugin_sent_only("external.configdump");
    let snap = s.snapshot();
    assert_eq!(
        snap.sent_count, 1,
        "only 版本不得再动全局 sent，否则重复计数"
    );
    assert_eq!(snap.plugin_sent_stats["external.configdump"], 1);
    assert_eq!(
        snap.plugin_sent_stats["external.echo"], 1,
        "既有插件计数不受影响"
    );

    let s2 = Stats::new();
    for _ in 0..3 {
        s2.inc_plugin_sent_only("p");
    }
    assert_eq!(s2.snapshot().plugin_sent_stats["p"], 3);
    assert_eq!(s2.snapshot().sent_count, 0);
}

/// 历史遗留指标：命令监听已放开到私聊/临时会话，生产路径**不再调用**这个方法，
/// 所以该字段实际恒为 0，仅为 WebUI 与旧快照结构兼容而保留。
///
/// 两个半边都要钉住：
/// 1. 其它计数路径**不得**顺带拨动它（否则老字段突然复活、WebUI 显示莫名数字）；
/// 2. 方法本身**不是**空实现——将来若要恢复统计，直接调用即生效，不该静默失败。
#[test]
fn legacy_filtered_non_group_field_is_untouched_by_live_paths() {
    let s = Stats::new();
    s.inc_recv();
    s.inc_sent();
    s.inc_sent_by_plugin("p");
    s.inc_filtered_self();
    s.inc_dedup();
    assert_eq!(
        s.snapshot().filtered_non_group_count,
        0,
        "现存所有统计路径都不得递增这个遗留字段（实际恒为 0 的成因是「无调用方」）"
    );

    // 显式调用则必须生效，证明它是可用方法而非空壳
    s.inc_filtered_non_group();
    assert_eq!(s.snapshot().filtered_non_group_count, 1);
}

#[test]
fn stats_snapshot_serializes_expected_shape() {
    let s = Stats::new();
    s.inc_recv();
    let v = serde_json::to_value(s.snapshot()).expect("Snapshot 必须可序列化");
    for key in [
        "recv_count",
        "sent_count",
        "filtered_self_count",
        "filtered_non_group_count",
        "dedup_count",
        "start_time",
        "uptime",
    ] {
        assert!(v.get(key).is_some(), "WebUI 依赖字段 {key} 必须存在");
    }
    assert!(
        v.get("plugin_sent_stats").is_none(),
        "plugin_sent_stats 为空时必须省略（skip_serializing_if），前端按存在性判断"
    );
    s.inc_plugin_sent_only("x");
    let v2 = serde_json::to_value(s.snapshot()).unwrap();
    assert!(v2.get("plugin_sent_stats").is_some());
}

// ---------------------------------------------------------------------------
// ProtocolsConfig：启用判定（「存在即启用 + 可显式关闭」）
// ---------------------------------------------------------------------------

#[test]
fn protocols_config_default_is_empty_and_has_no_non_onebot() {
    let c = ProtocolsConfig::default();
    assert!(c.is_empty());
    assert!(!c.has_non_onebot());
    assert!(c.active_protocol_names().is_empty());
}

/// `enabled` 省略 = 启用；显式 false = 关闭但**仍算已配置**（is_empty 为真值来源不同）。
#[test]
fn protocols_config_treats_missing_enabled_as_active() {
    let c = ProtocolsConfig {
        milky: Some(json!({"endpoint": "http://x"})),
        ..Default::default()
    };
    assert!(!c.is_empty(), "配置段存在就不算空");
    assert!(c.has_non_onebot());
    assert_eq!(c.active_protocol_names(), vec!["milky"]);
}

#[test]
fn protocols_config_respects_explicit_disable() {
    let c = ProtocolsConfig {
        milky: Some(json!({"enabled": false})),
        satori: Some(json!({"enabled": true})),
        connect: Some(json!({"enabled": false})),
    };
    assert!(!c.is_empty(), "三段都存在 → 已配置");
    assert!(c.has_non_onebot(), "satori 仍启用");
    assert_eq!(
        c.active_protocol_names(),
        vec!["satori"],
        "名单只含启用项，且顺序固定为 milky→satori→connect"
    );
}

#[test]
fn protocols_config_all_three_active_in_fixed_order() {
    let c = ProtocolsConfig {
        milky: Some(json!({})),
        satori: Some(json!({})),
        connect: Some(json!({})),
    };
    assert!(c.has_non_onebot());
    assert_eq!(
        c.active_protocol_names(),
        vec!["milky", "satori", "connect"],
        "日志顺序稳定性有契约（e2e 断言会 grep 这行）"
    );
}

#[test]
fn protocols_config_non_bool_enabled_is_treated_as_active() {
    // `"enabled": "false"` 这类写错类型的配置：按 unwrap_or(true) 走「存在即启用」，
    // 不能因为解析不到 bool 就静默关闭整个协议（用户会以为没生效）。
    let c = ProtocolsConfig {
        milky: Some(json!({"enabled": "nope"})),
        ..Default::default()
    };
    assert!(c.has_non_onebot());
    assert_eq!(c.active_protocol_names(), vec!["milky"]);
}

// ---------------------------------------------------------------------------
// overrides：改写链（先改写再匹配命令）
// ---------------------------------------------------------------------------

#[test]
fn apply_overrides_first_matching_rule_wins() {
    let rules = [
        OverrideRule {
            pattern: "^/echo (.+)$".into(),
            replacement: "/say $1".into(),
        },
        OverrideRule {
            pattern: "^/say ".into(),
            replacement: "/SHOUT ".into(),
        },
    ];
    assert_eq!(
        apply_overrides("/echo 你好", &rules),
        "/say 你好",
        "第一条命中即返回，不得继续级联"
    );
    assert_eq!(
        apply_overrides("/say hi", &rules),
        "/SHOUT hi",
        "第一条不命中则尝试第二条"
    );
    assert_eq!(
        apply_overrides("/other", &rules),
        "/other",
        "全不命中必须原样返回"
    );
}

#[test]
fn apply_overrides_skips_invalid_patterns_instead_of_failing() {
    let rules = [
        OverrideRule {
            pattern: "([unclosed".into(),
            replacement: "X".into(),
        },
        OverrideRule {
            pattern: "^/a$".into(),
            replacement: "/b".into(),
        },
    ];
    assert_eq!(
        apply_overrides("/a", &rules),
        "/b",
        "坏正则必须跳过而不是让整条改写链失效"
    );
}

#[test]
fn match_command_after_override_extracts_named_groups() {
    let cmds = [
        CommandPattern {
            id: "c1".into(),
            name: "echo".into(),
            pattern: r"^/echo (?P<content>.+)$".into(),
        },
        CommandPattern {
            id: "c2".into(),
            name: "other".into(),
            pattern: r"^/other$".into(),
        },
    ];
    let m = match_command_after_override("/echo 今天天气", &cmds).expect("应命中 c1");
    assert_eq!(m.command_id, "c1");
    assert_eq!(m.command_name, "echo");
    assert_eq!(
        m.groups.get("content").map(String::as_str),
        Some("今天天气")
    );

    let m2 = match_command_after_override("/other", &cmds).expect("应命中 c2");
    assert_eq!(m2.command_id, "c2");
    assert!(
        m2.groups.is_empty(),
        "无命名组的命令 groups 为空 map，而不是 None"
    );

    assert!(match_command_after_override("/nope", &cmds).is_none());
    assert!(
        match_command_after_override(
            "/echo x",
            &[CommandPattern {
                id: "bad".into(),
                name: "bad".into(),
                pattern: "([unclosed".into(),
            }]
        )
        .is_none(),
        "坏正则命令模板应被跳过"
    );
}

#[test]
fn test_override_response_composes_both_stages() {
    let rules = [OverrideRule {
        pattern: "^/e ".into(),
        replacement: "/echo ".into(),
    }];
    let cmds = [CommandPattern {
        id: "echo".into(),
        name: "echo".into(),
        pattern: r"^/echo (?P<content>.+)$".into(),
    }];

    let v = test_override_response("/e hi", &rules, &cmds);
    assert_eq!(v["result"], "/echo hi", "先改写");
    assert_eq!(
        v["match_info"]["command_id"], "echo",
        "再拿改写结果去匹配命令"
    );
    assert_eq!(v["match_info"]["groups"]["content"], "hi");

    // 改写后仍无命令命中：match_info 必须是 null（WebUI 按 null 判「未匹配」）
    let v2 = test_override_response("/zzz", &rules, &cmds);
    assert_eq!(v2["result"], "/zzz");
    assert!(
        v2["match_info"].is_null(),
        "未匹配时 match_info 为 null，不能缺键"
    );
}
