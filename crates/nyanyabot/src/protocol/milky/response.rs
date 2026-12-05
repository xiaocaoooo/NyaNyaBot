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
}
