//! 非有限浮点在 serde_json 下的真实行为——**机制裁决**测试（结论由实测得出，非推断）。
//!
//! 起因：补测中想构造「载荷无法编码 → `fragment()` 返回 Err」分支，用
//! `json!({"score": f64::NAN})` 断言 `encode()` 失败，结果**断言失败**（编码成功了）。
//! 围绕「为什么」先后出现过三种猜测，其中两个都被本文件否证：
//!
//! | 猜测 | 结论 |
//! |---|---|
//! | A：`json!` 宏在构造期把 NaN 变成 `null`（`Number::from_f64` 对非有限值返回 `None`） | ✅ 成立 |
//! | B：裸 `f64::NAN` 会让 serde_json **报错**，所以「加了裸 f64 字段该分支就可构造」 | ❌ **否证**：serializer 同样输出 `null`，不报错 |
//! | C：serde_json 对非有限值一律宽容输出 `null`（两条路径都是） | ✅ 成立，**这才是正确定性** |
//!
//! 因此那条 `fragment()` 失败分支的正确定性是：
//! **在 serde_json 下无法用浮点值构造出来**，而且**不会因为协议结构里新增裸 `f64`
//! 字段就变成可构造**——要触发编码失败得换别的触发源（例如非字符串的 map key、
//! 自定义 `Serialize` 主动报错、或序列化深度上限），不是靠 NaN。

use serde_json::{Value, json};

/// 猜测 A：`json!` 构造期就把非有限值归一成 `null`。
/// 直接检查 `Value` 本身（**尚未经过任何序列化**），所以这条证明的是宏/From 路径。
#[test]
fn json_macro_normalizes_non_finite_floats_to_null() {
    for (label, value) in [
        ("NaN", f64::NAN),
        ("+inf", f64::INFINITY),
        ("-inf", f64::NEG_INFINITY),
    ] {
        let v = json!({ "score": value });
        assert!(
            v["score"].is_null(),
            "{label} 应在 json! 构造期就被归一成 null，实际是 {v}"
        );
    }
    // 有限值不受影响：归一只针对非有限值
    assert_eq!(json!({ "score": 1.5 })["score"], 1.5);
    assert_eq!(json!({ "score": -0.0 })["score"], 0.0);
}

/// 猜测 B 被否证 / 猜测 C 被证实：裸 `f64::NAN` **不报错**，serializer 输出 `null`
/// （与 RFC 8259 及 JS `JSON.stringify` 一致）。
#[test]
fn serializer_emits_null_for_non_finite_instead_of_failing() {
    for (label, value) in [
        ("NaN", f64::NAN),
        ("+inf", f64::INFINITY),
        ("-inf", f64::NEG_INFINITY),
    ] {
        let out = serde_json::to_string(&value)
            .unwrap_or_else(|err| panic!("裸 {label} 竟然报错了：{err}"));
        assert_eq!(
            out, "null",
            "serde_json 应把非有限浮点写成 null，实际 {out}"
        );
    }

    // 结构体里的裸 f64 字段同理：整个序列化成功，字段值为 null。
    // 这正是「加了 f64 字段也不会让编码失败分支变可构造」的依据。
    #[derive(serde::Serialize)]
    struct Probe {
        score: f64,
    }
    let out =
        serde_json::to_string(&Probe { score: f64::NAN }).expect("裸 f64 字段不得导致序列化失败");
    assert_eq!(out, r#"{"score":null}"#, "字段应被写成 null 而非报错");
}

/// 两条路径**结果一致**（都归一成 null），所以「当前用 Value 承载所以不可构造」
/// 这个说法也不准确——换承载方式同样构造不出来。
#[test]
fn both_paths_converge_to_null() {
    let via_value: Value = json!({ "score": f64::NAN });
    assert_eq!(
        serde_json::to_string(&via_value).expect("Value 路径应成功"),
        r#"{"score":null}"#
    );
    assert_eq!(
        serde_json::to_string(&f64::NAN).expect("裸 f64 路径应成功"),
        "null",
        "两条路径都归一——NaN 不是可用的编码失败触发源"
    );
}

/// 反证补一条：**真正能**让 serde_json 失败的触发源长什么样，
/// 供将来需要覆盖「编码失败」分支时参考（不是 NaN）。
#[test]
fn map_key_that_is_not_a_string_is_a_real_serialization_failure() {
    use std::collections::BTreeMap;
    let mut m: BTreeMap<(i32, i32), i32> = BTreeMap::new();
    m.insert((1, 2), 3);
    let err = serde_json::to_string(&m).expect_err("非字符串 map key 必然序列化失败");
    assert!(
        !err.to_string().is_empty(),
        "这是可用来构造「编码失败」分支的触发源之一"
    );
}
