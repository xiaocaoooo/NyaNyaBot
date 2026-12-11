//! Milky 响应体 → OneBot v11 形状（纯函数）。
//!
//! 出站链路原本只做到了「OneBot action → Milky 端点」，回来的 `data` 仍是 Milky
//! 原生结构，而插件期望 OneBot v11 的平铺形状。本模块补的就是这一段。
//!
//! 三个协议事实决定了这里的映射方式（逐字核对自 Milky 官方 `out.rs`）：
//!
//! 1. **单对象 API 多包一层**：`get_group_info` 返回 `{"group": {...}}`，
//!    `get_group_member_info` 返回 `{"member": {...}}`，OneBot 是平铺的，必须展平。
//! 2. **列表 API 也多包一层**：`get_group_list` 返回 `{"groups": [...]}`，
//!    `get_group_member_list` 返回 `{"members": [...]}`，而 OneBot 的 `data`
//!    本身就是数组，必须提到顶层。
//! 3. **字段名不总是对齐**：`get_login_info` 用的是 `uin` 而不是 `user_id`；
//!    发送类 API 用 `message_seq` 而不是 `message_id`。
//!
//! 只做形状映射，**不伪造数据**：协议没有的字段留 `0` / `""` / `[]`。未列出的
//! action 原样透传，保证 `native:` 逃生门的语义不被破坏。

use serde_json::{Value, json};

use super::translate::{segments_from_milky, segments_to_cq};

/// 把 Milky 的响应 `data` 归一化成 OneBot v11 形状。
///
/// `action` 是 **OneBot action 名**（`get_group_info` 这类），不是 Milky 端点名。
/// 未覆盖的 action 原样返回 `data`。
pub fn shape_onebot_data(action: &str, data: Value) -> Value {
    // 失败响应的 `data` 通常是 null：此时造一个全零对象会伪装成"成功",
    // 原样保留才符合 OneBot 的失败语义。
    if data.is_null() {
        return data;
    }
    match action.trim() {
        "get_login_info" => login_info(&data),
        "get_group_info" => group_info(&data),
        "get_group_list" => group_list(&data),
        "get_group_member_info" => group_member_info(&data),
        "get_group_member_list" => group_member_list(&data),
        "get_stranger_info" => user_profile(&data),
        "get_msg" => message(&data),
        // Milky 没有 send_message，`send_msg` 已被分派到群/私聊两个端点，
        // 但三者返回结构完全相同。
        "send_group_msg" | "send_private_msg" | "send_msg" => send_result(&data),
        _ => data,
    }
}

/// `GetLoginInfoOutput { uin, nickname }` → `{user_id, nickname}`。
fn login_info(data: &Value) -> Value {
    json!({
        "user_id": int_of(data, "uin"),
        "nickname": text_of(data, "nickname"),
    })
}

/// `{group: GroupEntity}` → 平铺的群信息。
fn group_info(data: &Value) -> Value {
    group_object(data.get("group").filter(|v| v.is_object()).unwrap_or(data))
}

/// `{groups: [GroupEntity]}` → 顶层数组。
fn group_list(data: &Value) -> Value {
    Value::Array(list_at(data, "groups").iter().map(group_object).collect())
}

fn group_object(group: &Value) -> Value {
    json!({
        "group_id": int_of(group, "group_id"),
        "group_name": text_of(group, "group_name"),
        "member_count": int_of(group, "member_count"),
        "max_member_count": int_of(group, "max_member_count"),
    })
}

/// `{member: GroupMemberEntity}` → 平铺的群成员信息。
fn group_member_info(data: &Value) -> Value {
    member_object(data.get("member").filter(|v| v.is_object()).unwrap_or(data))
}

/// `{members: [GroupMemberEntity]}` → 顶层数组。
fn group_member_list(data: &Value) -> Value {
    Value::Array(list_at(data, "members").iter().map(member_object).collect())
}

fn member_object(member: &Value) -> Value {
    json!({
        "group_id": int_of(member, "group_id"),
        "user_id": int_of(member, "user_id"),
        "nickname": text_of(member, "nickname"),
        "card": text_of(member, "card"),
        "role": role_of(Some(member)),
    })
}

/// `GetUserProfileOutput` 没有 `user_id` 字段，只能用响应里可能带的那个；
/// 协议端不给就留 0，绝不拿别的东西冒充。
fn user_profile(data: &Value) -> Value {
    json!({
        "user_id": int_of(data, "user_id"),
        "nickname": text_of(data, "nickname"),
        "sex": text_of(data, "sex"),
        "age": int_of(data, "age"),
    })
}

/// `{message: IncomingMessage}` → OneBot 的 `get_msg` 形状。
///
/// `IncomingMessage` 按 `message_scene`（`friend` / `group` / `temp`）打标签，
/// 三个变体的字段集合略有不同，这里统一归一化。
fn message(data: &Value) -> Value {
    let msg = data
        .get("message")
        .filter(|v| v.is_object())
        .unwrap_or(data);
    let scene = text_of(msg, "message_scene");
    let sender_id = int_of(msg, "sender_id");
    let segments = msg
        .get("segments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let segments = segments_from_milky(&segments);
    let raw_message = segments_to_cq(&segments);

    let (message_type, group_id) = match scene.as_str() {
        "group" => ("group", int_of(msg, "peer_id")),
        // 临时会话来自某个群，OneBot 把来源群放在 group_id。
        "temp" => ("private", pick_int(msg.get("group"), "group_id")),
        // "friend" 与未知场景都按私聊处理，避免丢字段。
        _ => ("private", 0),
    };

    json!({
        "message_id": int_of(msg, "message_seq"),
        "message_type": message_type,
        "group_id": group_id,
        "user_id": sender_id,
        "time": int_of(msg, "time"),
        "message": segments,
        "raw_message": raw_message,
        "sender": message_sender(msg, &scene, sender_id),
    })
}

fn message_sender(msg: &Value, scene: &str, sender_id: i64) -> Value {
    match scene {
        "group" => {
            let member = msg.get("group_member");
            json!({
                "user_id": sender_id,
                "nickname": pick_text(member, "nickname"),
                "card": pick_text(member, "card"),
                "role": role_of(member),
            })
        }
        // Milky 的 temp 消息不带发送者资料，昵称只能留空。
        "temp" => json!({"user_id": sender_id, "nickname": "", "card": "", "role": ""}),
        _ => json!({
            "user_id": sender_id,
            "nickname": pick_text(msg.get("friend"), "nickname"),
            // OneBot 的私聊 sender 没有群名片，留空更贴近原语义。
            "card": "",
            "role": "",
        }),
    }
}

/// `SendGroupMessageOutput` / `SendPrivateMessageOutput` → `{message_id}`。
fn send_result(data: &Value) -> Value {
    json!({ "message_id": int_of(data, "message_seq") })
}

/// Milky 的 `role` 已经是 `owner|admin|member`，直接透传；其它取值按低权限兜底。
fn role_of(member: Option<&Value>) -> String {
    match pick_text(member, "role").to_ascii_lowercase().as_str() {
        "owner" => "owner".to_string(),
        "admin" => "admin".to_string(),
        _ => "member".to_string(),
    }
}

fn text_of(data: &Value, key: &str) -> String {
    pick_text(Some(data), key)
}

fn int_of(data: &Value, key: &str) -> i64 {
    pick_int(Some(data), key)
}

fn pick_text(value: Option<&Value>, key: &str) -> String {
    match value.and_then(|v| v.get(key)) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn pick_int(value: Option<&Value>, key: &str) -> i64 {
    match value.and_then(|v| v.get(key)) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_u64().map(|n| n as i64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// 取列表：优先 `data.{key}`，其次 `data` 自己就是数组时直接用。
fn list_at<'a>(data: &'a Value, key: &str) -> &'a [Value] {
    if let Some(items) = data.get(key).and_then(Value::as_array) {
        return items;
    }
    data.as_array().map(Vec::as_slice).unwrap_or(&[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_info_renames_uin() {
        let data = json!({"uin": 10001, "nickname": "机器人"});
        let onebot = shape_onebot_data("get_login_info", data);
        assert_eq!(onebot["user_id"], json!(10001));
        assert_eq!(onebot["nickname"], json!("机器人"));
        assert!(onebot.get("uin").is_none());
    }

    #[test]
    fn group_info_is_flattened() {
        let data = json!({
            "group": {
                "group_id": 123,
                "group_name": "测试群",
                "member_count": 5,
                "max_member_count": 200,
                "remark": "",
            }
        });
        let onebot = shape_onebot_data("get_group_info", data);
        assert_eq!(onebot["group_id"], json!(123));
        assert_eq!(onebot["group_name"], json!("测试群"));
        assert_eq!(onebot["member_count"], json!(5));
        assert_eq!(onebot["max_member_count"], json!(200));
        assert!(onebot.get("group").is_none(), "group wrapper must be gone");
    }

    #[test]
    fn group_member_info_is_flattened() {
        let data = json!({
            "member": {
                "group_id": 123,
                "user_id": 42,
                "nickname": "阿喵",
                "card": "群名片",
                "role": "admin",
                "level": 3,
            }
        });
        let onebot = shape_onebot_data("get_group_member_info", data);
        assert_eq!(onebot["group_id"], json!(123));
        assert_eq!(onebot["user_id"], json!(42));
        assert_eq!(onebot["nickname"], json!("阿喵"));
        assert_eq!(onebot["card"], json!("群名片"));
        assert_eq!(onebot["role"], json!("admin"));
        assert!(
            onebot.get("member").is_none(),
            "member wrapper must be gone"
        );
    }

    #[test]
    fn group_member_list_becomes_top_level_array() {
        let data = json!({
            "members": [
                {"group_id": 123, "user_id": 1, "nickname": "甲", "card": "", "role": "owner"},
                {"group_id": 123, "user_id": 2, "nickname": "乙", "card": "小乙", "role": "member"},
            ]
        });
        let onebot = shape_onebot_data("get_group_member_list", data);
        let members = onebot.as_array().expect("must be a top-level array");
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["role"], json!("owner"));
        assert_eq!(members[1]["card"], json!("小乙"));
        assert_eq!(members[1]["group_id"], json!(123));
    }

    #[test]
    fn group_list_becomes_top_level_array() {
        let data = json!({
            "groups": [
                {"group_id": 123, "group_name": "群一", "member_count": 5, "max_member_count": 200},
                {"group_id": 456, "group_name": "群二", "member_count": 1, "max_member_count": 500},
            ]
        });
        let onebot = shape_onebot_data("get_group_list", data);
        let groups = onebot.as_array().expect("must be a top-level array");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[1]["group_name"], json!("群二"));
        assert_eq!(groups[1]["max_member_count"], json!(500));
    }

    #[test]
    fn stranger_info_keeps_known_fields() {
        let data = json!({
            "nickname": "阿喵",
            "qid": "",
            "age": 18,
            "sex": "female",
            "remark": "",
            "bio": "",
            "level": 9,
        });
        let onebot = shape_onebot_data("get_stranger_info", data);
        assert_eq!(onebot["nickname"], json!("阿喵"));
        assert_eq!(onebot["sex"], json!("female"));
        assert_eq!(onebot["age"], json!(18));
        // GetUserProfileOutput 不带 user_id，只能留 0。
        assert_eq!(onebot["user_id"], json!(0));
    }

    #[test]
    fn group_message_is_flattened() {
        let data = json!({
            "message": {
                "message_scene": "group",
                "peer_id": 123,
                "message_seq": 9001,
                "sender_id": 42,
                "time": 1_700_000_000,
                "segments": [
                    {"type": "text", "data": {"text": "你好"}},
                    {"type": "mention", "data": {"user_id": 10001}},
                ],
                "group": {"group_id": 123, "group_name": "测试群"},
                "group_member": {"user_id": 42, "nickname": "阿喵", "card": "名片", "role": "member"},
            }
        });
        let onebot = shape_onebot_data("get_msg", data);
        assert_eq!(onebot["message_id"], json!(9001));
        assert_eq!(onebot["message_type"], json!("group"));
        assert_eq!(onebot["group_id"], json!(123));
        assert_eq!(onebot["user_id"], json!(42));
        assert_eq!(onebot["time"], json!(1_700_000_000));
        assert_eq!(onebot["sender"]["card"], json!("名片"));
        assert_eq!(onebot["sender"]["role"], json!("member"));
        let segments = onebot["message"].as_array().expect("segment array");
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[1]["type"], json!("at"));
        assert_eq!(segments[1]["data"]["qq"], json!("10001"));
        assert_eq!(onebot["raw_message"], json!("你好[CQ:at,qq=10001]"));
    }

    #[test]
    fn send_results_rename_message_seq() {
        for action in ["send_group_msg", "send_private_msg", "send_msg"] {
            let onebot =
                shape_onebot_data(action, json!({"message_seq": 777, "time": 1_700_000_000}));
            assert_eq!(onebot["message_id"], json!(777), "action={action}");
            assert!(onebot.get("message_seq").is_none(), "action={action}");
        }
    }

    #[test]
    fn uncovered_action_passes_through_untouched() {
        let data = json!({
            "result": {"anything": [1, 2, 3]},
            "note": "milky native payload",
        });
        assert_eq!(shape_onebot_data("set_group_card", data.clone()), data);
        assert_eq!(shape_onebot_data("get_cookies", data.clone()), data);
    }

    #[test]
    fn null_data_stays_null() {
        assert_eq!(
            shape_onebot_data("get_group_info", Value::Null),
            Value::Null
        );
    }

    // ==================== 归一化入口的边界 ====================

    #[test]
    fn action_is_trimmed_before_dispatch() {
        // action 名来自插件/REST，可能带空白；带空白的已知 action 仍须归一化，
        // 否则插件会拿到 Milky 原生形状（键名不同 → 静默读到 undefined）。
        let got = shape_onebot_data("  get_login_info ", json!({"uin": 1, "nickname": "n"}));
        assert_eq!(got["user_id"], json!(1));
        assert_eq!(got["nickname"], json!("n"));
        // 空 action 与全空白都算「未覆盖」，原样透传
        let data = json!({"uin": 1});
        assert_eq!(shape_onebot_data("", data.clone()), data);
        assert_eq!(shape_onebot_data("   ", data.clone()), data);
    }

    #[test]
    fn only_literal_null_is_treated_as_a_failure_response() {
        // 失败保护的判据是 `data.is_null()`。空对象 **不** 是 null，
        // 于是仍会被摊成一份全零的「成功形状」——这是已知边界：
        // 协议端如果用 `{}` 表示失败，上层只能靠 retcode 判断，不能靠 data。
        let shaped = shape_onebot_data("get_group_info", json!({}));
        assert_eq!(
            shaped,
            json!({"group_id": 0, "group_name": "", "member_count": 0, "max_member_count": 0})
        );
        // 而 null 必须一个字段都不造
        assert!(shape_onebot_data("get_login_info", Value::Null).is_null());
        // 非对象、非 null 的畸形 data 也不会 panic：`.get(key)` 在标量/数组上
        // 一律返回 None，于是所有字段都落到零值（不是把整个 payload 当字符串塞进去）
        assert_eq!(
            shape_onebot_data("get_login_info", json!("oops")),
            json!({"user_id": 0, "nickname": ""})
        );
        assert_eq!(
            shape_onebot_data("send_msg", json!([1, 2])),
            json!({"message_id": 0})
        );
    }

    // ==================== 取数原语 ====================

    #[test]
    fn pick_int_coercions_and_the_float_data_loss() {
        assert_eq!(int_of(&json!({"v": 12}), "v"), 12);
        assert_eq!(int_of(&json!({"v": "12"}), "v"), 12, "字符串 id 要能吃下");
        assert_eq!(int_of(&json!({"v": " 12 "}), "v"), 12);
        assert_eq!(int_of(&json!({"v": "abc"}), "v"), 0);
        assert_eq!(
            int_of(&json!({"v": "1e3"}), "v"),
            0,
            "非十进制一律 0，不做浮点解析"
        );
        // 已知数据丢失：浮点既不是 i64 也不是 u64 → 0（不是四舍五入）
        assert_eq!(int_of(&json!({"v": 12.0}), "v"), 0);
        assert_eq!(int_of(&json!({"v": 12.9}), "v"), 0);
        // 布尔/null/容器 → 0
        for v in [json!(true), Value::Null, json!([]), json!({})] {
            assert_eq!(int_of(&json!({"v": v}), "v"), 0, "{v} 应降级为 0");
        }
        // 超出 i64 的 u64 走 `as i64` 回绕成负数，而不是报错
        assert_eq!(int_of(&json!({"v": u64::MAX}), "v"), -1);
        assert_eq!(int_of(&json!({"v": i64::MAX}), "v"), i64::MAX);
        // 键缺失
        assert_eq!(int_of(&json!({}), "v"), 0);
        assert_eq!(int_of(&Value::Null, "v"), 0);
    }

    #[test]
    fn pick_text_stringifies_unexpected_types_instead_of_dropping_them() {
        assert_eq!(text_of(&json!({"k": "abc"}), "k"), "abc");
        // 数字昵称（协议端偶尔会这么给）用 Display 转字符串，不丢
        assert_eq!(text_of(&json!({"k": 123}), "k"), "123");
        assert_eq!(text_of(&json!({"k": true}), "k"), "true");
        // 容器类型会被 JSON 化成一行文本 —— 形状怪但不 panic、不丢字段
        assert_eq!(text_of(&json!({"k": [1, 2]}), "k"), "[1,2]");
        // 显式 null 与缺失都归空串；而字符串 "null" 保持原样（不能被当成 null）
        assert_eq!(text_of(&json!({"k": null}), "k"), "");
        assert_eq!(text_of(&json!({}), "k"), "");
        assert_eq!(text_of(&json!({"k": "null"}), "k"), "null");
        assert_eq!(text_of(&json!({"k": ""}), "k"), "");
    }

    #[test]
    fn list_at_accepts_wrapped_bare_and_malformed_shapes() {
        // 包装形态
        let wrapped = json!({"groups": [{"group_id": 1}]});
        assert_eq!(list_at(&wrapped, "groups").len(), 1);
        // 直接就是数组
        let bare = json!([{"group_id": 1}, {"group_id": 2}]);
        assert_eq!(list_at(&bare, "groups").len(), 2);
        // 包装键存在但不是数组：不会退回去把对象当一个元素，而是空表
        let wrong_key = json!({"groups": {"group_id": 1}});
        assert!(list_at(&wrong_key, "groups").is_empty());
        // 完全无关的形状
        assert!(list_at(&json!("x"), "groups").is_empty());
        assert!(list_at(&Value::Null, "groups").is_empty());
        assert!(list_at(&json!({}), "groups").is_empty());
    }

    // ==================== 展平与兜底 ====================

    #[test]
    fn group_info_falls_back_to_the_payload_itself() {
        // 有 group 包装 → 用包装内对象
        let wrapped = shape_onebot_data(
            "get_group_info",
            json!({"group": {"group_id": 5, "group_name": "g"}, "group_id": 999}),
        );
        assert_eq!(wrapped["group_id"], json!(5), "包装内层优先");
        // group 不是对象（畸形）→ 退回用整个 data，而不是报错或产出 null
        let flat = shape_onebot_data("get_group_info", json!({"group_id": 7, "group_name": "f"}));
        assert_eq!(flat["group_id"], json!(7));
        let broken = shape_onebot_data(
            "get_group_info",
            json!({"group": "nope", "group_id": 8, "group_name": "b"}),
        );
        assert_eq!(broken["group_id"], json!(8), "group 非对象时退回 data 本体");
        // 未知多余字段一律被裁掉：只输出 OneBot 的四个键
        assert_eq!(
            flat.as_object()
                .expect("应是对象")
                .keys()
                .collect::<Vec<_>>(),
            vec!["group_id", "group_name", "max_member_count", "member_count"]
        );
    }

    #[test]
    fn malformed_list_items_degrade_to_zeros_instead_of_panicking() {
        let got = shape_onebot_data(
            "get_group_list",
            json!({"groups": [null, 5, "x", {"group_id": "11", "group_name": 22}]}),
        );
        let arr = got.as_array().expect("必须是数组");
        assert_eq!(arr.len(), 4, "坏元素被零值化而不是被丢掉，数组下标保持稳定");
        assert_eq!(
            arr[0],
            json!({"group_id": 0, "group_name": "", "member_count": 0, "max_member_count": 0})
        );
        assert_eq!(arr[3]["group_id"], json!(11));
        assert_eq!(arr[3]["group_name"], json!("22"), "数字群名转字符串");
    }

    #[test]
    fn member_role_falls_back_to_the_least_privileged_value() {
        // 权限字段只能收紧不能放宽：任何无法识别的取值（含缺失、大小写、垃圾值）
        // 都必须落到 member，否则插件会误判出「这是群主」的授权结果。
        for (role, want) in [
            ("owner", "owner"),
            ("OWNER", "owner"),
            ("Admin", "admin"),
            ("", "member"),
            ("visitor", "member"),
            ("creator", "member"),
            ("owner ", "member"), // 带空白不认，宁严勿松
        ] {
            let got = shape_onebot_data(
                "get_group_member_info",
                json!({"member": {"user_id": 1, "role": role}}),
            );
            assert_eq!(got["role"], json!(want), "role={role:?}");
        }
        // 非字符串 role
        let got = shape_onebot_data(
            "get_group_member_info",
            json!({"member": {"user_id": 1, "role": 1}}),
        );
        assert_eq!(
            got["role"],
            json!("member"),
            "数字 role 不能猜成 owner/admin"
        );
        // 完全缺失 member 包装
        let got = shape_onebot_data("get_group_member_info", json!({"user_id": 1}));
        assert_eq!(got["role"], json!("member"));
    }

    // ==================== get_msg 的场景分派 ====================

    #[test]
    fn message_scene_drives_message_type_and_group_id() {
        // group：group_id 取 peer_id
        let got = shape_onebot_data(
            "get_msg",
            json!({"message": {"message_scene": "group", "peer_id": 111, "sender_id": 2,
                               "message_seq": 9, "time": 100, "segments": [],
                               "group_member": {"nickname": "n", "card": "c", "role": "admin"}}}),
        );
        assert_eq!(got["message_type"], json!("group"));
        assert_eq!(got["group_id"], json!(111));
        assert_eq!(got["user_id"], json!(2));
        assert_eq!(got["message_id"], json!(9), "message_seq → message_id");
        assert_eq!(got["sender"]["role"], json!("admin"));
        assert_eq!(got["sender"]["card"], json!("c"));
        assert_eq!(got["sender"]["user_id"], json!(2));

        // temp：是私聊，但要把来源群带上
        let got = shape_onebot_data(
            "get_msg",
            json!({"message": {"message_scene": "temp", "sender_id": 3, "peer_id": 555,
                               "group": {"group_id": 777}, "segments": []}}),
        );
        assert_eq!(got["message_type"], json!("private"));
        assert_eq!(
            got["group_id"],
            json!(777),
            "temp 的 group_id 来自嵌套 group，而不是 peer_id"
        );
        assert_eq!(
            got["sender"],
            json!({"user_id": 3, "nickname": "", "card": "", "role": ""}),
            "temp 不带发送者资料，昵称必须留空而不是从别处冒充"
        );

        // friend：私聊，昵称来自 friend
        let got = shape_onebot_data(
            "get_msg",
            json!({"message": {"message_scene": "friend", "sender_id": 4,
                               "friend": {"nickname": "好友"}, "segments": []}}),
        );
        assert_eq!(got["message_type"], json!("private"));
        assert_eq!(got["group_id"], json!(0), "私聊没有群号");
        assert_eq!(got["sender"]["nickname"], json!("好友"));
        assert_eq!(got["sender"]["card"], json!(""), "私聊 sender 不该有群名片");

        // 未知场景按私聊处理（不丢消息），且不会误带 group
        let got = shape_onebot_data(
            "get_msg",
            json!({"message": {"message_scene": "channel", "peer_id": 9, "sender_id": 5,
                               "segments": []}}),
        );
        assert_eq!(got["message_type"], json!("private"));
        assert_eq!(got["group_id"], json!(0), "未知场景不得把 peer_id 当群号");
        // scene 缺失同样落到私聊
        let got = shape_onebot_data("get_msg", json!({"message": {"sender_id": 6}}));
        assert_eq!(got["message_type"], json!("private"));
        assert_eq!(got["time"], json!(0));
        assert_eq!(
            got["message"],
            json!([]),
            "segments 缺失给空数组而不是 null"
        );
        assert_eq!(got["raw_message"], json!(""));
    }

    #[test]
    fn message_without_the_wrapper_and_with_malformed_segments() {
        // 没有 message 包装时直接用 data 本体
        let got = shape_onebot_data(
            "get_msg",
            json!({"message_scene": "group", "peer_id": 1, "sender_id": 2, "segments": []}),
        );
        assert_eq!(got["message_type"], json!("group"));
        // message 是非对象（畸形）→ 退回 data 本体
        let got = shape_onebot_data(
            "get_msg",
            json!({"message": "x", "message_scene": "group", "peer_id": 3}),
        );
        assert_eq!(got["group_id"], json!(3));
        // segments 不是数组 → 空数组
        let got = shape_onebot_data(
            "get_msg",
            json!({"message_scene": "friend", "segments": {"type": "text"}}),
        );
        assert_eq!(got["message"], json!([]));
        // group 场景但缺 group_member：sender 用空资料 + member 兜底
        let got = shape_onebot_data(
            "get_msg",
            json!({"message_scene": "group", "peer_id": 1, "sender_id": 2}),
        );
        assert_eq!(
            got["sender"],
            json!({"user_id": 2, "nickname": "", "card": "", "role": "member"})
        );
    }

    #[test]
    fn user_profile_never_invents_a_user_id() {
        // Milky 的 GetUserProfileOutput 里没有 user_id：只能留 0，
        // 不能拿 nickname 之类的东西凑数（否则插件会把 0 当成真实 QQ 号）。
        let got = shape_onebot_data(
            "get_stranger_info",
            json!({"nickname": "n", "sex": "male", "age": 18, "uin": 12345}),
        );
        assert_eq!(got["user_id"], json!(0), "uin 不会被当成 user_id 的替身");
        assert_eq!(got["nickname"], json!("n"));
        assert_eq!(got["sex"], json!("male"));
        assert_eq!(got["age"], json!(18));
        let got = shape_onebot_data("get_stranger_info", json!({"user_id": "77"}));
        assert_eq!(got["user_id"], json!(77), "协议端真给了 user_id 才用它");
        assert_eq!(got["age"], json!(0));
    }
}

/// Milky 与 Satori 是一对对称的「响应体造型」实现，两边各自维护一张 action 表，
/// 改一边忘另一边是这对文件的核心风险。本模块与
/// `protocol/satori/response.rs` 末尾的 `pair_parity_tests` **成对维护**：
/// 两边的 action 清单、payload 形状、断言顺序逐行对齐，只允许产出值不同。
/// 任一侧擅自增删 action、改动兜底方向或字段语义，对应模块就会红，
/// 从而强制改的人同时看另一侧。
///
/// 两个 `mod response` 都是私有模块且没有 `pub use`，跨文件的同一测试无法
/// 同时 import 两个 `shape_onebot_data`，所以奇偶对照只能以「同名成对模块」的
/// 形式落地，这是当前可见性下的最强形式。
#[cfg(test)]
mod pair_parity_tests {
    use super::*;

    /// 造型表覆盖的全部 action（与 satori 侧 `SHAPED_ACTIONS` 必须逐项相同）。
    const SHAPED_ACTIONS: [&str; 10] = [
        "get_login_info",
        "get_group_info",
        "get_group_list",
        "get_group_member_info",
        "get_group_member_list",
        "get_stranger_info",
        "get_msg",
        "send_group_msg",
        "send_private_msg",
        "send_msg",
    ];

    /// 表外 action 的样本。payload 故意把两个协议造型表**会读的所有键**都塞进去，
    /// 一旦被误分派，输出必然与输入不同，断言立刻失效。
    fn poisonous() -> Value {
        json!({
            "uin": 1,
            "self_id": 2,
            "user": {"id": "9", "name": "n"},
            "member": {"user_id": 6, "role": "owner"},
            "group": {"group_id": 3},
            "groups": [{"group_id": 4}],
            "members": [{"user_id": 5}],
            "message_seq": 7,
            "message_scene": "group",
            "nickname": "n",
            "id": "8",
            "data": [{"id": "9"}],
            "roles": [{"name": "群主"}],
        })
    }

    /// 逐 action 钉住**整个**产出对象：键集合、键序无关的取值、兜底值一次定死。
    #[test]
    fn shaped_table_rebuilds_every_covered_action() {
        assert_eq!(
            shape_onebot_data(
                "get_login_info",
                json!({"uin": 10001, "nickname": "喵", "extra": 1})
            ),
            json!({"nickname": "喵", "user_id": 10001})
        );
        assert_eq!(
            shape_onebot_data(
                "get_group_info",
                json!({"group": {"group_id": 1, "group_name": "g", "member_count": 2,
                                   "max_member_count": 3, "junk": 9}})
            ),
            json!({"group_id": 1, "group_name": "g", "member_count": 2, "max_member_count": 3})
        );
        assert_eq!(
            shape_onebot_data(
                "get_group_list",
                json!({"groups": [{"group_id": 1}, {"group_name": "b"}]})
            ),
            json!([
                {"group_id": 1, "group_name": "", "member_count": 0, "max_member_count": 0},
                {"group_id": 0, "group_name": "b", "member_count": 0, "max_member_count": 0},
            ])
        );
        assert_eq!(
            shape_onebot_data(
                "get_group_member_info",
                json!({"member": {"group_id": 1, "user_id": 2, "nickname": "n", "card": "c",
                                  "role": "ADMIN", "junk": 1}})
            ),
            json!({"group_id": 1, "user_id": 2, "nickname": "n", "card": "c", "role": "admin"})
        );
        assert_eq!(
            shape_onebot_data(
                "get_group_member_list",
                json!({"members": [{"role": "owner"}, {"user_id": 5}]})
            ),
            json!([
                {"group_id": 0, "user_id": 0, "nickname": "", "card": "", "role": "owner"},
                {"group_id": 0, "user_id": 5, "nickname": "", "card": "", "role": "member"},
            ])
        );
        assert_eq!(
            shape_onebot_data(
                "get_stranger_info",
                json!({"nickname": "n", "sex": "male", "age": 18, "uin": 7})
            ),
            json!({"user_id": 0, "nickname": "n", "sex": "male", "age": 18})
        );
        assert_eq!(
            shape_onebot_data(
                "get_msg",
                json!({"message": {"message_scene": "group", "peer_id": 1, "sender_id": 2,
                                   "message_seq": 3, "time": 4}})
            ),
            json!({
                "message_id": 3,
                "message_type": "group",
                "group_id": 1,
                "user_id": 2,
                "time": 4,
                "message": [],
                "raw_message": "",
                "sender": {"user_id": 2, "nickname": "", "card": "", "role": "member"},
            })
        );
        for action in ["send_group_msg", "send_private_msg", "send_msg"] {
            assert_eq!(
                shape_onebot_data(action, json!({"message_seq": 7, "time": 8, "junk": 9})),
                json!({"message_id": 7}),
                "action={action}"
            );
        }
    }

    /// 表外 action 必须逐字节原样透传；清单与 satori 侧完全相同。
    #[test]
    fn actions_outside_the_table_are_passed_through_byte_identical() {
        let data = poisonous();
        for action in [
            "get_friend_list",
            "get_status",
            "get_version_info",
            "get_group_member_profile",
            "set_group_kick",
            "delete_msg",
            "set_msg_emoji_like",
            "get_capabilities",
            // 前缀相同但不是表内名字
            "get_msgs",
            "get_login_info2",
            "get_group_info_list",
            // native 逃生门的名字永远不该被造型
            "native:api/get_login_info",
            "api/get_login_info",
        ] {
            assert_eq!(
                shape_onebot_data(action, data.clone()),
                data,
                "action={action} 不在造型表内，必须原样透传"
            );
        }
    }

    /// `sender` 的角色兜底方向：只有群聊给 `member`，私聊/临时/未知场景给**空串**。
    /// 这是与 Satori 侧的**已知分歧**（Satori 的 `sender_object` 在没有 `member` 时
    /// 一律给 `member`），本测试把分歧钉成显式契约：谁把某一侧统一掉，谁就必须
    /// 同时改两个模块并说明插件侧的判定逻辑。
    #[test]
    fn only_the_group_scene_gets_a_role_and_the_others_stay_empty() {
        let base = |scene: &str| {
            json!({"message": {"message_scene": scene, "peer_id": 11, "sender_id": 9,
                               "group": {"group_id": 12}}})
        };
        for scene in ["friend", "temp", "channel", ""] {
            let got = shape_onebot_data("get_msg", base(scene));
            assert_eq!(
                got["sender"],
                json!({"user_id": 9, "nickname": "", "card": "", "role": ""}),
                "scene={scene:?}"
            );
        }
        // 群聊缺 group_member 时收紧到 member，绝不留空让插件误判权限
        assert_eq!(
            shape_onebot_data("get_msg", base("group"))["sender"]["role"],
            json!("member")
        );
        // sender 的键集合恒为 4 个，不随场景增减（与 satori 的 sender_object 同形）
        for scene in ["friend", "temp", "group", "channel", ""] {
            let got = shape_onebot_data("get_msg", base(scene));
            let keys: Vec<&str> = got["sender"]
                .as_object()
                .expect("sender 必须是对象")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                keys,
                ["card", "nickname", "role", "user_id"],
                "scene={scene:?}"
            );
        }
    }

    /// 取数原语在**造型后的字段**上的表现：类型不符与浮点一律降到 0（缺失哨兵），
    /// 越界的 u64 回绕成负数而不是报错或饱和。与 Satori 侧的「折叠成 FNV 正数」
    /// 是有意分歧，见 satori/response.rs 的 `type_mismatched_ids_fold_to_a_hash`。
    #[test]
    fn malformed_and_out_of_range_ids_degrade_to_zero_or_wrap() {
        for bad in [
            json!(true),
            json!(false),
            json!([1, 2]),
            json!({"n": 1}),
            json!(12.5),
        ] {
            assert_eq!(
                shape_onebot_data("get_group_info", json!({"group_id": bad.clone()}))["group_id"],
                json!(0),
                "类型不符的 id 必须落在 0 哨兵，实际输入 {bad}"
            );
        }
        assert_eq!(
            shape_onebot_data(
                "get_group_member_info",
                json!({"member": {"user_id": {"n": 1}}})
            )["user_id"],
            json!(0)
        );
        // 十进制字符串（含负数）吃下；非十进制一律 0，Satori 会把它们折成 hash
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"group_id": "-42"}))["group_id"],
            json!(-42)
        );
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"group_id": "12.5"}))["group_id"],
            json!(0)
        );
        // 溢出：u64 上界走 `as i64` 回绕成 -1；i64 上界原样；负序号不饱和
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"group_id": u64::MAX}))["group_id"],
            json!(-1)
        );
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"group_id": i64::MAX}))["group_id"],
            json!(i64::MAX)
        );
        assert_eq!(
            shape_onebot_data("send_msg", json!({"message_seq": -9})),
            json!({"message_id": -9})
        );
    }

    /// 空值、缺失、空表三类退化输入不许改变产出形状：null 仍是 null，
    /// 列表永远是数组（绝不给 null，插件直接取长度会炸），空串与键缺失同形，
    /// unicode 与空白逐字保留（造型层不 trim，只有 action 名 trim）。
    #[test]
    fn empty_null_and_unicode_inputs_keep_the_output_shape_stable() {
        for action in SHAPED_ACTIONS {
            assert!(
                shape_onebot_data(action, Value::Null).is_null(),
                "action={action} 的 null 必须原样返回，不许造全零对象"
            );
        }
        for data in [
            json!({"groups": []}),
            json!({"groups": Value::Null}),
            json!({"groups": "x"}),
            json!([]),
            json!({}),
        ] {
            assert_eq!(
                shape_onebot_data("get_group_list", data.clone()),
                json!([]),
                "输入 {data} 必须落成空数组"
            );
        }
        for data in [
            json!({"members": []}),
            json!({"members": Value::Null}),
            json!([]),
            json!({}),
        ] {
            assert_eq!(
                shape_onebot_data("get_group_member_list", data.clone()),
                json!([]),
                "输入 {data} 必须落成空数组"
            );
        }
        // 裸数组（非空）也必须被认出来，不能因为少了包裹键就退化成空表
        assert_eq!(
            shape_onebot_data("get_group_list", json!([{"group_id": 7}])),
            json!([{"group_id": 7, "group_name": "", "member_count": 0, "max_member_count": 0}]),
            "没有包裹键时 data 自己就是列表"
        );
        assert_eq!(
            shape_onebot_data(
                "get_group_member_list",
                json!([{"user_id": 8, "role": "owner"}])
            ),
            json!([{"group_id": 0, "user_id": 8, "nickname": "", "card": "", "role": "owner"}]),
            "没有包裹键时 data 自己就是列表"
        );
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"group_id": 1, "group_name": ""})),
            shape_onebot_data("get_group_info", json!({"group_id": 1})),
            "空串与键缺失必须同形"
        );
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"group_name": "  群 🐱  "})),
            json!({"group_id": 0, "group_name": "  群 🐱  ", "member_count": 0, "max_member_count": 0}),
            "群名里的空白与 emoji 必须逐字保留"
        );
    }

    /// 群聊场景的 `group_id` **只**来自顶层 `peer_id`，嵌套的 `group.group_id` 被丢弃。
    /// Satori 侧同样只有一条取数路径（`channel.id`），两边都是「单一来源、宁缺勿猜」。
    /// 本测试由变异自检逼出来：在此之前，往这一行上加一个「peer_id 没有就读嵌套
    /// group」的兜底，整套测试全绿 —— 那会让同一 action 在两条链路上给出不同数字。
    #[test]
    fn group_scene_group_id_is_taken_from_peer_id_only() {
        // 只有嵌套 group、没有 peer_id：必须是 0，不许从嵌套对象凑数
        assert_eq!(
            shape_onebot_data(
                "get_msg",
                json!({"message": {"message_scene": "group", "sender_id": 9,
                                   "group": {"group_id": 12}}})
            )["group_id"],
            json!(0)
        );
        // 两者都有且不一致：peer_id 赢，嵌套值不得靠取大/取小翻盘
        assert_eq!(
            shape_onebot_data(
                "get_msg",
                json!({"message": {"message_scene": "group", "peer_id": 11, "sender_id": 9,
                                   "group": {"group_id": 12}}})
            )["group_id"],
            json!(11)
        );
        assert_eq!(
            shape_onebot_data(
                "get_msg",
                json!({"message": {"message_scene": "group", "peer_id": 11, "sender_id": 9,
                                   "group": {"group_id": 3}}})
            )["group_id"],
            json!(11)
        );
        // 没有 message 包装时同样只认顶层 peer_id
        assert_eq!(
            shape_onebot_data(
                "get_msg",
                json!({"message_scene": "group", "group": {"group_id": 5}})
            )["group_id"],
            json!(0)
        );
    }
}
