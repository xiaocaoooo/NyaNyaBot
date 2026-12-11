//! 命令表情回执（reaction）与配置模板替换（configtmpl）的公开 API 契约测试。
//!
//! 选这两块的理由：都是**纯逻辑**、且失败方式是「静默出错」——
//! 表情只发一次 / 重发丢失、模板变量没替换却当成功写进配置，都不会抛异常，
//! 只能靠断言钉住。本子系统的行为语义散落在注释里，本文件把它们变成可回归的约束。

use std::collections::HashMap;

use nyanyabot::configtmpl::{substitute_json, substitute_string};
use nyanyabot::reaction::{
    CommandReactionContext, CommandReactionTracker, extract_message_id, onebot_action_ok,
};
use serde_json::{Value, json};

fn ctx(plugin_id: &str) -> CommandReactionContext {
    CommandReactionContext {
        plugin_id: plugin_id.into(),
        listener_id: "cmd".into(),
        self_id: 10001,
        message_id: json!(42),
        effective: false,
        start_sent: false,
    }
}

// ---------------------------------------------------------------------------
// CommandReactionTracker：一次命令回执的生命周期
// ---------------------------------------------------------------------------

/// `trace_id` 是这张表的唯一键；空白 trace 没有归属，**必须直接丢弃**，
/// 否则不同命令的回执会串到同一个 key 上（表情打错消息）。
#[test]
fn begin_ignores_blank_trace_id() {
    let t = CommandReactionTracker::new();
    t.begin("", ctx("p"));
    t.begin("   ", ctx("p"));
    assert!(t.take("").is_none());
    assert!(t.take("   ").is_none());
    assert!(
        !t.mark_effective(""),
        "空白 trace 不该有可标记的上下文（begin 已丢弃）"
    );
}

#[test]
fn mark_effective_requires_existing_context() {
    let t = CommandReactionTracker::new();
    assert!(
        !t.mark_effective("missing"),
        "不存在的 trace 必须返回 false"
    );
    t.begin("t1", ctx("p"));
    assert!(t.mark_effective("t1"));
    // 幂等：重复标记仍为 true，effective 不会因为标记两次而失效
    assert!(t.mark_effective("t1"));
}

/// 归属校验：只有**当前在飞的那条命令属于该插件**时才允许标记。
/// 否则 A 插件能把 B 插件命令的表情「抢走」。
#[test]
fn mark_effective_for_plugin_enforces_ownership() {
    let t = CommandReactionTracker::new();
    t.begin("t1", ctx("external.echo"));

    assert!(
        !t.mark_effective_for_plugin("t1", "external.configdump"),
        "别的插件不得认领这条命令"
    );
    assert!(
        !t.claim_start_send("t1").is_some(),
        "被拒的认领不能顺带把 effective 置真"
    );
    assert!(t.mark_effective_for_plugin("t1", "external.echo"));
    assert!(t.claim_start_send("t1").is_some(), "归属正确后才可领取");
    assert!(!t.mark_effective_for_plugin("nope", "external.echo"));
}

/// 「开始」表情只能被**领取一次**：领取即乐观置位 `start_sent`，
/// 并发的第二个调用者必须拿到 None（这是防重复表情的核心）。
#[test]
fn claim_start_send_is_single_shot() {
    let t = CommandReactionTracker::new();
    t.begin("t1", ctx("p"));

    assert!(
        t.claim_start_send("t1").is_none(),
        "还没 effective 之前不得领取"
    );
    t.mark_effective("t1");
    let first = t.claim_start_send("t1").expect("首次领取应成功");
    assert_eq!(first.message_id, json!(42), "领取要返回发送所需的快照");
    assert_eq!(first.self_id, 10001);
    assert!(
        t.claim_start_send("t1").is_none(),
        "第二次领取必须失败，否则同一条命令发两次开始表情"
    );
    assert!(
        t.claim_start_send("missing").is_none(),
        "不存在的 trace 返回 None"
    );
}

/// 发送失败要能**退回领取**，否则表情永久丢失且再无重试机会。
#[test]
fn clear_start_sent_allows_retry() {
    let t = CommandReactionTracker::new();
    t.begin("t1", ctx("p"));
    t.mark_effective("t1");
    assert!(t.claim_start_send("t1").is_some());
    assert!(t.claim_start_send("t1").is_none());

    t.clear_start_sent("t1"); // 模拟发送失败后回滚
    assert!(
        t.claim_start_send("t1").is_some(),
        "回滚后必须可重试（effective 仍保留）"
    );
    t.clear_start_sent("missing"); // 不存在的 key 不得 panic
}

/// `take` 是**取出并删除**：回执结束时调用，防止表无限增长。
#[test]
fn take_removes_the_context() {
    let t = CommandReactionTracker::new();
    t.begin("t1", ctx("p"));
    let got = t.take("t1").expect("应能取回");
    assert_eq!(got.plugin_id, "p");
    assert!(t.take("t1").is_none(), "第二次取必须为空");
    assert!(!t.mark_effective("t1"), "已删除的 trace 不可再标记");
}

#[test]
fn with_mut_edits_in_place_and_reports_absence() {
    let t = CommandReactionTracker::new();
    t.begin("t1", ctx("p"));
    let old = t
        .with_mut("t1", |c| {
            let prev = c.message_id.clone();
            c.message_id = json!("99");
            prev
        })
        .expect("存在时必须执行闭包");
    assert_eq!(old, json!(42));
    assert_eq!(
        t.with_mut("t1", |c| c.message_id.clone()).as_ref(),
        Some(&json!("99")),
        "改动要落回表内"
    );
    assert!(t.with_mut("missing", |_| 1u8).is_none());
}

/// Tracker 被多处克隆共享（宿主与各插件服务共用同一份）。
/// 克隆必须共享状态，否则回执标记落在副本上、表情永远发不出。
#[test]
fn cloned_tracker_shares_state() {
    let t = CommandReactionTracker::new();
    let clone = t.clone();
    clone.begin("t1", ctx("p"));
    assert!(t.mark_effective("t1"), "begin 写在克隆上，原对象也要看得见");
    assert!(t.claim_start_send("t1").is_some());
    assert!(
        clone.claim_start_send("t1").is_none(),
        "领取状态必须在两个句柄间互斥"
    );
}

#[test]
fn concurrent_claims_send_start_only_once() {
    // 真并发：10 个线程抢同一条命令的「开始」表情，只允许 1 个成功。
    let t = CommandReactionTracker::new();
    t.begin("race", ctx("p"));
    t.mark_effective("race");
    let claims: Vec<bool> = std::thread::scope(|s| {
        (0..10)
            .map(|_| {
                let tk = t.clone();
                s.spawn(move || tk.claim_start_send("race").is_some())
                    .join()
            })
            .collect::<Result<Vec<_>, _>>()
            .expect("线程不得 panic")
    });
    assert_eq!(
        claims.iter().filter(|ok| **ok).count(),
        1,
        "并发下开始表情必须恰好发一次，实际成功 {claims:?}"
    );
}

// ---------------------------------------------------------------------------
// onebot_action_ok：成败判定（判错会把失败当成功、或把成功当失败重试）
// ---------------------------------------------------------------------------

#[test]
fn onebot_action_ok_truth_table() {
    // 文档口径：retcode == 0 **或** status 为 ok（大小写不敏感）
    assert!(onebot_action_ok(0, "ok"));
    assert!(onebot_action_ok(0, ""));
    assert!(
        onebot_action_ok(0, "failed"),
        "retcode=0 即成功，不看 status 文案"
    );
    assert!(onebot_action_ok(1, "OK"));
    assert!(onebot_action_ok(-1, "Ok"), "status 判定必须大小写不敏感");

    // 失败：既非 0 也不是 ok
    assert!(
        !onebot_action_ok(1404, "failed"),
        "1404（无此动作）必须是失败"
    );
    assert!(!onebot_action_ok(1, ""), "空 status + 非 0 retcode 是失败");
    assert!(
        !onebot_action_ok(1, "okay"),
        "必须整串等值比较，前缀匹配会把 okay/ok-ish 误判成成功"
    );
}

// ---------------------------------------------------------------------------
// extract_message_id：跨事件形状取消息 id
// ---------------------------------------------------------------------------

#[test]
fn extract_message_id_prefers_real_message_id() {
    assert_eq!(extract_message_id(&json!({"message_id": 42})), json!(42));
    assert_eq!(
        extract_message_id(&json!({"message_id": "42", "real_seq": "99"})),
        json!(42),
        "数字字符串要归一成数字，且优先于 real_seq"
    );
    assert_eq!(
        extract_message_id(&json!({"message_id": "abc-123"})),
        json!("abc-123"),
        "非数字 id 原样保留（有些实现用字符串 id）"
    );
    assert_eq!(
        extract_message_id(&json!({"message_id": " 42 "})),
        json!(42),
        "两侧空白要 trim"
    );
}

/// `message_id = 0` / `"0"` / `""` 都是「没有 id」的哨兵值，必须回落到 `real_seq`；
/// 回落也没有就返回 Null（宁可不发表情，也不能发到 id=0 那条消息上）。
#[test]
fn extract_message_id_falls_back_to_real_seq_on_sentinels() {
    for sentinel in [json!(0), json!("0"), json!(""), json!("  ")] {
        let ev = json!({"message_id": sentinel, "real_seq": "99"});
        assert_eq!(
            extract_message_id(&ev),
            json!(99),
            "message_id={sentinel} 应视为缺失并回落 real_seq"
        );
    }
    assert_eq!(extract_message_id(&json!({"real_seq": "99"})), json!(99));
    assert_eq!(
        extract_message_id(&json!({"real_seq": 99})),
        json!(99),
        "real_seq 是数字也要直接用"
    );
    assert_eq!(
        extract_message_id(&json!({"real_seq": "custom-id"})),
        json!("custom-id")
    );
}

#[test]
fn extract_message_id_returns_null_when_nothing_usable() {
    for ev in [
        json!({}),
        json!({"real_seq": "0"}),
        json!({"real_seq": 0}),
        json!({"real_seq": ""}),
        json!({"message_id": 0}),
        json!({"message_id": null, "real_seq": null}),
        json!({"real_seq": true}),
    ] {
        assert_eq!(
            extract_message_id(&ev),
            Value::Null,
            "{ev} 不含可用 id，必须返回 Null"
        );
    }
}

// ---------------------------------------------------------------------------
// configtmpl：${global:} / ${env:} 模板替换
// ---------------------------------------------------------------------------

fn globals(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

#[test]
fn substitute_string_replaces_global_vars() {
    let g = globals(&[("TOKEN", "secret123")]);
    let (out, changed) = substitute_string("Bearer ${global:TOKEN}", &g);
    assert_eq!(out, "Bearer secret123");
    assert!(changed);

    let (out, changed) = substitute_string("a${global:TOKEN}b${global:TOKEN}c", &g);
    assert_eq!(out, "asecret123bsecret123c", "同一变量出现多次要全部替换");
    assert!(changed);
}

#[test]
fn substitute_string_leaves_unknown_and_invalid_names_untouched() {
    let g = globals(&[("A", "1")]);
    let (out, changed) = substitute_string("${global:MISSING}", &g);
    assert_eq!(
        out, "${global:MISSING}",
        "未定义变量必须原样保留，不能替换成空串"
    );
    assert!(
        !changed,
        "没替换成功时 changed 必须为 false，调用方据此告警"
    );

    // 非法变量名（数字开头 / 含连字符）不参与替换
    for bad in [
        "${global:1ABC}",
        "${global:A-B}",
        "${global:}",
        "${global: }",
    ] {
        let (out, changed) = substitute_string(bad, &g);
        assert_eq!(out, bad, "{bad} 不该被改写");
        assert!(!changed);
    }
}

#[test]
fn substitute_string_reports_changed_false_for_plain_text() {
    let g = globals(&[("A", "1")]);
    for plain in ["", "no vars here", "$notavar", "${unclosed"] {
        let (out, changed) = substitute_string(plain, &g);
        assert_eq!(out, plain);
        assert!(!changed, "{plain:?} 未发生替换");
    }
}

/// 转义写法 `\\${...}` 必须产出**字面量** `${...}`（配置里要写真实美元符号时用）。
#[test]
fn substitute_string_honors_escape() {
    let g = globals(&[("A", "1")]);
    let (out, changed) = substitute_string(r"\${global:A}", &g);
    assert_eq!(out, "${global:A}", "转义后不得替换");
    assert!(changed, "转义本身是一次有效改写，changed 应为 true");

    let (out, _) = substitute_string(r"x\${A}${global:A}", &g);
    assert_eq!(out, "x${A}1", "同一串里转义与真替换要各自生效");
}

/// 注：Rust 2024 起 `set_var`/`remove_var` 是 unsafe（与其它线程读环境竞争是 UB）。
/// 这里用一个**全仓库唯一**的变量名，且只在本测试内读写，实测不与并行的其它
/// 测试共享该 key —— 这是在不引入「串行跑全测试」代价下的最小安全用法。
#[test]
fn substitute_string_reads_env_when_present() {
    let key = "NNY_TMPL_TEST_ONLY_UNSET_LATER";
    // 目标字面量： ${env:NNY_TMPL_TEST_ONLY_UNSET_LATER}（必须带 env: 前缀）
    let tpl = format!("${{env:{key}}}");

    unsafe { std::env::remove_var(key) };
    let (out, changed) = substitute_string(&tpl, &HashMap::new());
    assert_eq!(out, tpl, "env 未设置时原样保留");
    assert!(!changed);

    unsafe { std::env::set_var(key, "from-env") };
    let (out, changed) = substitute_string(&tpl, &HashMap::new());
    assert_eq!(out, "from-env", "env 前缀变量必须能从进程环境取值");
    assert!(changed);
    unsafe { std::env::remove_var(key) };
}

#[test]
fn substitute_json_walks_nested_structures() {
    let g = globals(&[("HOST", "127.0.0.1"), ("PORT", "3001")]);
    let input = json!({
        "url": "http://${global:HOST}:${global:PORT}/api",
        "nested": { "token": "${global:HOST}" },
        "list": ["${global:PORT}", 8080, true, null],
        "keep_numbers": 3001,
        "keep_bool": false,
    });
    let (out, changed) = substitute_json(&input, &g);
    assert!(changed);
    assert_eq!(out["url"], "http://127.0.0.1:3001/api");
    assert_eq!(out["nested"]["token"], "127.0.0.1");
    assert_eq!(out["list"][0], "3001", "数组里的字符串要替换");
    assert_eq!(out["list"][1], 8080, "数组里的数字原样保留");
    assert_eq!(out["list"][2], true);
    assert!(out["list"][3].is_null());
    assert_eq!(out["keep_numbers"], 3001, "非字符串标量绝不被改成字符串");
    assert_eq!(out["keep_bool"], false);
    // 键名不参与替换（只替换字符串值）
    assert!(out.get("url").is_some());
}

#[test]
fn substitute_json_reports_no_change_when_nothing_matches() {
    let g = HashMap::new();
    let input = json!({"a": "plain", "b": ["1", 2]});
    let (out, changed) = substitute_json(&input, &g);
    assert_eq!(out, input);
    assert!(
        !changed,
        "无替换时 changed=false，让调用方知道配置其实是原样"
    );
}
