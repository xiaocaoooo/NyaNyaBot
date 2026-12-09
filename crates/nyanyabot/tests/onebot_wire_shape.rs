//! OneBot v11 **线格式**契约测试（`onebot::ob11`）+ `util::fs` 基础件。
//!
//! 为什么值得单独立一个文件：`AGENTS.md` 把「OneBot 11 行为 / REST 与响应字段形状」
//! 列为**必须保持兼容**的项，而 `ApiRequest` / `ApiResponse` 正是这条契约的载体：
//! - 出站请求把 `params` / `echo` 序列化成 `null`（而不是省略）会让部分实现直接拒帧；
//! - 入站响应少一个字段就 panic，会让 NapCat / Lagrange / PicoOnebot 的差异化返回打崩宿主。
//!
//! 这些都不是「逻辑」能看出来的，只能靠断言把形状钉死。

use std::collections::BTreeSet;

use nyanyabot::onebot::ob11::{ApiRequest, ApiResponse, Event};
use nyanyabot::util::{ensure_dir, workspace_data_dir};
use serde_json::json;

// ---------------------------------------------------------------------------
// ApiRequest：出站请求形状
// ---------------------------------------------------------------------------

/// `params` / `echo` 为 `None` 时必须**整键省略**，不能输出 `null`。
#[test]
fn api_request_omits_none_fields_entirely() {
    let req = ApiRequest {
        action: "get_login_info".into(),
        params: None,
        echo: None,
    };
    let v = serde_json::to_value(&req).expect("可序列化");
    let keys: BTreeSet<String> = v.as_object().expect("对象").keys().cloned().collect();
    assert_eq!(
        keys,
        BTreeSet::from(["action".to_string()]),
        "无 params / echo 时只该有 action，实际键集 {keys:?}"
    );
    assert_eq!(v["action"], "get_login_info");
}

#[test]
fn api_request_keeps_fields_when_present() {
    let req = ApiRequest {
        action: "send_group_msg".into(),
        params: Some(json!({"group_id": 1, "message": "hi"})),
        echo: Some("e-1".into()),
    };
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(
        v["params"]["group_id"], 1,
        "params 必须原样嵌套，不能被扁平化"
    );
    assert_eq!(v["params"]["message"], "hi");
    assert_eq!(v["echo"], "e-1");
}

/// 空字符串 echo 与 `None` 语义不同：空串**仍要写出**（有些实现靠 echo 是否存在配对）。
#[test]
fn api_request_empty_echo_is_still_serialized() {
    let req = ApiRequest {
        action: "get_status".into(),
        params: None,
        echo: Some(String::new()),
    };
    let v = serde_json::to_value(&req).unwrap();
    assert!(v.get("echo").is_some(), "Some(\"\") 不是 None，键必须存在");
    assert_eq!(v["echo"], "");
    assert!(v.get("params").is_none());
}

#[test]
fn api_request_roundtrip_and_missing_optionals_default_to_none() {
    let original = json!({"action":"set_group_card","params":{"card":"名片"},"echo":"x"});
    let parsed: ApiRequest = serde_json::from_value(original.clone()).expect("必须可解析");
    assert_eq!(parsed.action, "set_group_card");
    assert_eq!(parsed.params.as_ref().unwrap()["card"], "名片");
    assert_eq!(parsed.echo.as_deref(), Some("x"));

    // 只有 action 的最小帧：Option 字段必须自动为 None（不能报缺字段）
    let minimal: ApiRequest = serde_json::from_value(json!({"action": "get_status"}))
        .expect("缺失的 Option 字段该按 None 处理");
    assert!(minimal.params.is_none() && minimal.echo.is_none());

    // 往返稳定
    let back = serde_json::to_value(&parsed).unwrap();
    let reparsed: ApiRequest = serde_json::from_value(back).unwrap();
    assert_eq!(reparsed.action, parsed.action);
    assert_eq!(reparsed.echo, parsed.echo);
}

// ---------------------------------------------------------------------------
// ApiResponse：入站响应容错（各家实现返回不齐是常态）
// ---------------------------------------------------------------------------

/// 空对象也必须能解析成默认响应——第三方实现常只回 `{}`。
#[test]
fn api_response_parses_from_empty_object() {
    let resp: ApiResponse = serde_json::from_value(json!({})).expect("空对象必须可解析");
    assert_eq!(resp.status, "");
    assert_eq!(resp.retcode, 0);
    assert_eq!(resp.msg, "");
    assert_eq!(resp.wording, "");
    assert!(resp.data.is_null());
    assert_eq!(resp.echo, "");
}

/// 只有 retcode 的部分响应（很多实现失败时不给 status/msg）。
#[test]
fn api_response_parses_partial_payloads() {
    let resp: ApiResponse =
        serde_json::from_value(json!({"retcode": 1404})).expect("部分字段必须可解析");
    assert_eq!(resp.retcode, 1404);
    assert_eq!(resp.status, "", "缺失字段按 Default 补，不得 panic");

    let resp = serde_json::from_value::<ApiResponse>(json!({
        "status": "failed",
        "retcode": 1400,
        "msg": "bad param",
        "wording": "参数错误",
        "data": {"foo": 1},
        "echo": "e9"
    }))
    .expect("全字段必须可解析");
    assert_eq!(resp.retcode, 1400);
    assert_eq!(
        resp.wording, "参数错误",
        "中文 wording 要原样保留（前端直接展示）"
    );
    assert_eq!(resp.data["foo"], 1);
    assert_eq!(resp.echo, "e9");
}

/// 各家实现会塞自家扩展字段——解析必须**忽略未知键**而不是报错。
#[test]
fn api_response_ignores_unknown_fields() {
    let resp: ApiResponse = serde_json::from_value(json!({
        "status": "ok",
        "retcode": 0,
        "data": {"x": 1},
        "client": "NapCat",
        "app_version": "11.18.0",
        "wording_extra": "别的实现加的"
    }))
    .expect("未知字段必须被忽略");
    assert_eq!(resp.status, "ok");
    assert_eq!(resp.data["x"], 1);
}

/// 出站给插件/WS 客户端的响应必须**六个键齐全**——这是 OneBot 11 的形状契约。
#[test]
fn api_response_serializes_all_six_keys() {
    let resp = ApiResponse::default();
    let v = serde_json::to_value(&resp).expect("可序列化");
    let obj = v.as_object().expect("对象");
    for key in ["status", "retcode", "msg", "wording", "data", "echo"] {
        assert!(
            obj.contains_key(key),
            "响应缺键 {key} 会让插件取值 panic，实际键 {obj:?}"
        );
    }
    assert_eq!(obj.len(), 6, "不应泄漏额外字段");
}

/// 失败响应的 `data` 保持 `null`——不能为了「好看」造一个空对象，
/// 那会让插件把失败误判成「成功但结果为空」。
#[test]
fn api_response_keeps_null_data_on_failure() {
    let resp: ApiResponse = serde_json::from_value(
        json!({"status": "failed", "retcode": 1404, "msg": "no such action"}),
    )
    .unwrap();
    assert!(
        resp.data.is_null(),
        "失败时 data 必须是 null，不能是空对象或空数组"
    );
    assert_ne!(resp.retcode, 0);
}

// ---------------------------------------------------------------------------
// Event 类型别名：事件就是任意 JSON
// ---------------------------------------------------------------------------

/// `Event` 是 `serde_json::Value` 的别名——协议翻译层产出的事件必须能塞进任意形状
/// 并原样序列化（别针住这个前提，否则将来有人想把它换成强类型结构会静默丢字段）。
#[test]
fn event_is_a_passthrough_json_value() {
    let raw = json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 20001,
        "sender": {"card": "名片", "role": "admin"},
        "future_field_from_new_impl": [1, 2, 3],
    });
    let ev: Event = raw.clone();
    assert_eq!(serde_json::to_value(&ev).unwrap(), raw, "事件必须无损往返");
    assert_eq!(ev["sender"]["role"], "admin");
    assert!(
        ev.get("future_field_from_new_impl").is_some(),
        "未知字段不得被丢弃"
    );
}

// ---------------------------------------------------------------------------
// util::fs
// ---------------------------------------------------------------------------

#[test]
fn ensure_dir_creates_nested_dirs_and_is_idempotent() {
    let tmp = tempfile::tempdir().expect("临时目录");
    let deep = tmp.path().join("a").join("b").join("c");
    assert!(!deep.exists());

    ensure_dir(&deep).expect("多级目录必须能创建");
    assert!(deep.is_dir(), "ensure_dir 要真的建出目录");

    // 幂等：已存在时不得报错（启动路径每次都调）
    ensure_dir(&deep).expect("重复调用必须成功");
    ensure_dir(tmp.path()).expect("对已存在的单个目录也要成功");
}

#[test]
fn ensure_dir_errors_when_path_is_an_existing_file() {
    let tmp = tempfile::tempdir().expect("临时目录");
    let file = tmp.path().join("occupied");
    std::fs::write(&file, b"x").expect("写入占位文件");
    assert!(
        ensure_dir(&file).is_err(),
        "同名普通文件存在时必须报错，而不是静默「成功」导致后续写配置失败"
    );
}

#[test]
fn workspace_data_dir_is_absolute_and_ends_with_data() {
    let dir = workspace_data_dir();
    assert!(dir.is_absolute(), "数据目录必须是绝对路径：{dir:?}");
    assert_eq!(
        dir.file_name().and_then(|s| s.to_str()),
        Some("data"),
        "约定数据目录名为 data：{dir:?}"
    );
}
