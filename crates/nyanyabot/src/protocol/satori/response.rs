//! Satori 响应体 → OneBot v11 形状（纯函数）。
//!
//! 出站链路原本只做到「OneBot action → Satori method」，回来的 `data` 仍是 Satori
//! 原生结构。本模块补的是最后一段：把 `data` 造型成插件期望的 OneBot v11 形状。
//!
//! 入参的 `action` 是 **OneBot action 名**（与
//! [`nyanyabot_connect::satori_translate::translate_action`] 同一个字符串），这样
//! Milky / Satori 两个适配器的造型表写法一致，调用方也不必关系 method 名。
//!
//! 三个 Satori 侧的坑（来自 `@satorijs/protocol` 的 TS 声明）：
//!
//! 1. `message.create` 返回 **`Message[]`**，OneBot 的发送类 action 只要一个
//!    `message_id`，取第一个元素的 `id`。
//! 2. `guild.list` / `guild.member.list` 返回 `{data: [...], next?}`，有 `data`
//!    包裹；而 OneBot 的 `data` 本身就是数组。部分实现直接返回数组，两种都兼容。
//! 3. `Guild` 没有成员数、`User` 没有性别年龄 —— 这些字段留 `0` / `""`，
//!    **不编造**。
//!
//! 未列出的 action 原样透传，保证 `native:` 逃生门的语义不被破坏。

use serde_json::{Map, Value, json};

use nyanyabot_connect::satori_translate::{
    CHANNEL_DIRECT, channel_type_number, elements_to_segments, extract_elements, first_non_empty,
    id_from_str, js_string, segments_to_cq, sender_object,
};

/// 把 Satori 的响应 `data` 归一化成 OneBot v11 形状。
///
/// `action` 是 **OneBot action 名**，未覆盖的 action 原样返回 `data`。
pub fn shape_onebot_data(action: &str, data: Value) -> Value {
    // 失败响应的 `data` 通常是 null：造一个全零对象会伪装成"成功"，
    // 原样保留才符合 OneBot 的失败语义。
    if data.is_null() {
        return data;
    }
    match action.trim() {
        "get_login_info" => login_info(&data),
        "get_group_info" => group_info(&data),
        "get_group_list" => Value::Array(list_items(&data).iter().map(group_info).collect()),
        "get_group_member_info" => group_member_info(&data),
        "get_group_member_list" => {
            Value::Array(list_items(&data).iter().map(group_member_info).collect())
        }
        "get_stranger_info" => user_info(&data),
        "get_msg" => message(&data),
        "send_group_msg" | "send_private_msg" | "send_msg" => send_result(&data),
        _ => data,
    }
}

/// `Login{user: {id, name, nick}}` → `{user_id, nickname}`。
fn login_info(data: &Value) -> Value {
    let user = data.get("user").and_then(Value::as_object);
    // `login.self_id` 已废弃，仅作 user.id 缺失时的兜底。
    let id_text = user
        .and_then(|u| u.get("id"))
        .map(js_string)
        .filter(|id| !id.is_empty())
        .or_else(|| data.get("self_id").map(js_string))
        .unwrap_or_default();
    json!({
        "user_id": id_from_str(&id_text),
        "nickname": first_non_empty(&[user_name(user), user_nick(user)]),
    })
}

/// `Guild{id, name}` → `{group_id, group_name, member_count, max_member_count}`。
fn group_info(data: &Value) -> Value {
    json!({
        "group_id": object_id(data, &["id", "guild_id"]),
        "group_name": data.get("name").and_then(Value::as_str).unwrap_or_default(),
        // Satori 的 Guild 没有成员数字段，留 0 而不是编造。
        "member_count": 0,
        "max_member_count": 0,
    })
}

/// `GuildMember{user: {id, name, nick}, nick, name, roles}` → OneBot 群成员。
fn group_member_info(data: &Value) -> Value {
    let user = data.get("user").and_then(Value::as_object);
    let user_id_text = user
        .and_then(|u| u.get("id"))
        .map(js_string)
        .filter(|id| !id.is_empty())
        .or_else(|| data.get("user_id").map(js_string))
        .unwrap_or_default();
    let user_id = id_from_str(&user_id_text);
    // 复用入站事件的 sender 形状（昵称优先级与 role 推断完全一致）。
    let mut member = sender_object(user, data.as_object(), user_id);
    if let Value::Object(map) = &mut member {
        // GuildMember 本身不带 guild_id，有就填，没有留 0。
        map.insert(
            "group_id".into(),
            json!(object_id(data, &["guild_id", "channel_id"])),
        );
    }
    member
}

/// `User{id, name, nick}` → `{user_id, nickname, sex, age}`。
fn user_info(data: &Value) -> Value {
    let user = data.as_object();
    json!({
        "user_id": object_id(data, &["id"]),
        "nickname": first_non_empty(&[user_name(user), user_nick(user)]),
        // Satori 的 User 没有性别与年龄字段。
        "sex": "",
        "age": 0,
    })
}

/// `Message{id, channel, user, member, content/elements}` → OneBot `get_msg` 形状。
fn message(data: &Value) -> Value {
    let channel = data.get("channel");
    let channel_type = channel
        .and_then(|c| c.get("type"))
        .and_then(channel_type_number)
        .unwrap_or(0);
    let direct = channel_type == CHANNEL_DIRECT;
    let channel_id = channel
        .and_then(|c| c.get("id"))
        .map(js_string)
        .unwrap_or_default();

    let user = data.get("user").and_then(Value::as_object).or_else(|| {
        data.get("member")
            .and_then(|m| m.get("user"))
            .and_then(Value::as_object)
    });
    let member = data.get("member").and_then(Value::as_object);
    // 私聊消息的对方 id 只出现在 channel.id 上。
    let user_id_text = user
        .and_then(|u| u.get("id"))
        .map(js_string)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            if direct {
                Some(channel_id.clone())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let user_id = id_from_str(&user_id_text);

    let segments = match data.as_object() {
        Some(obj) => elements_to_segments(&extract_elements(obj)),
        None => Vec::new(),
    };
    let raw_message = segments_to_cq(&segments);

    json!({
        "message_id": id_from_str(&data.get("id").map(js_string).unwrap_or_default()),
        "message_type": if direct { "private" } else { "group" },
        "group_id": if direct { 0 } else { id_from_str(&channel_id) },
        "user_id": user_id,
        // Satori 的 created_at 是毫秒时间戳，OneBot 用秒。
        "time": data
            .get("created_at")
            .and_then(Value::as_i64)
            .map(|ms| ms / 1000)
            .unwrap_or(0),
        "message": segments,
        "raw_message": raw_message,
        "sender": sender_object(user, member, user_id),
    })
}

/// `message.create` 返回 `Message[]`，取第一条的 id。
fn send_result(data: &Value) -> Value {
    let first = list_items(data)
        .first()
        .or_else(|| data.is_object().then_some(data));
    let id_text = first
        .and_then(|m| m.get("id"))
        .map(js_string)
        .unwrap_or_default();
    json!({ "message_id": id_from_str(&id_text) })
}

/// Satori 的列表响应可能是 `{data: [...], next?}`，也可能直接是数组。
fn list_items(data: &Value) -> &[Value] {
    if let Some(items) = data.get("data").and_then(Value::as_array) {
        return items;
    }
    data.as_array().map(Vec::as_slice).unwrap_or(&[])
}

/// 取第一个存在的字符串 ID 字段并折叠成 i64。
fn object_id(data: &Value, keys: &[&str]) -> i64 {
    keys.iter()
        .find_map(|key| data.get(key).map(js_string))
        .map(|text| id_from_str(&text))
        .unwrap_or(0)
}

fn user_name(user: Option<&Map<String, Value>>) -> &str {
    user.and_then(|u| u.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn user_nick(user: Option<&Map<String, Value>>) -> &str {
    user.and_then(|u| u.get("nick"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_info_reads_user_object() {
        let data = json!({
            "sn": 12,
            "adapter": "qq",
            "user": {"id": "10001", "name": "机器人", "nick": "喵"},
            "platform": "qq",
            "self_id": "10001",
            "status": 1,
            "features": [],
        });
        let onebot = shape_onebot_data("get_login_info", data);
        assert_eq!(onebot["user_id"], json!(10001));
        assert_eq!(onebot["nickname"], json!("机器人"));
    }

    #[test]
    fn group_info_fills_missing_counts_with_zero() {
        let data = json!({"id": "7001", "name": "测试群", "avatar": "http://x/y.png"});
        let onebot = shape_onebot_data("get_group_info", data);
        assert_eq!(onebot["group_id"], json!(7001));
        assert_eq!(onebot["group_name"], json!("测试群"));
        assert_eq!(onebot["member_count"], json!(0));
        assert_eq!(onebot["max_member_count"], json!(0));
    }

    #[test]
    fn group_member_info_infers_role() {
        let data = json!({
            "user": {"id": "42", "name": "阿喵", "nick": "喵"},
            "name": "群名片",
            "nick": "小喵",
            "avatar": "",
            "roles": [{"id": "1", "name": "owner"}],
        });
        let onebot = shape_onebot_data("get_group_member_info", data);
        assert_eq!(onebot["user_id"], json!(42));
        assert_eq!(onebot["nickname"], json!("阿喵"));
        assert_eq!(onebot["card"], json!("群名片"));
        assert_eq!(onebot["role"], json!("owner"));
        // GuildMember 不带 guild_id，只能留 0。
        assert_eq!(onebot["group_id"], json!(0));
    }

    #[test]
    fn group_member_list_accepts_data_wrapper() {
        let data = json!({
            "data": [
                {"user": {"id": "1", "name": "甲"}, "roles": []},
                {"user": {"id": "2", "name": "乙"}, "roles": [{"id": "9", "name": "admin"}]},
            ],
            "next": "cursor",
        });
        let onebot = shape_onebot_data("get_group_member_list", data);
        let members = onebot.as_array().expect("must be a top-level array");
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["role"], json!("member"));
        assert_eq!(members[1]["role"], json!("admin"));
        assert_eq!(members[1]["user_id"], json!(2));
    }

    #[test]
    fn group_list_accepts_both_shapes() {
        let wrapped = json!({
            "data": [
                {"id": "7001", "name": "群一"},
                {"id": "7002", "name": "群二"},
            ]
        });
        let bare = json!([{"id": "7001", "name": "群一"}]);
        for (data, expected) in [(wrapped, 2), (bare, 1)] {
            let onebot = shape_onebot_data("get_group_list", data);
            let groups = onebot.as_array().expect("must be a top-level array");
            assert_eq!(groups.len(), expected);
            assert_eq!(groups[0]["group_name"], json!("群一"));
            assert_eq!(groups[0]["member_count"], json!(0));
        }
    }

    #[test]
    fn stranger_info_leaves_absent_fields_empty() {
        let data = json!({"id": "42", "name": "阿喵", "nick": "喵", "is_bot": false});
        let onebot = shape_onebot_data("get_stranger_info", data);
        assert_eq!(onebot["user_id"], json!(42));
        assert_eq!(onebot["nickname"], json!("阿喵"));
        assert_eq!(onebot["sex"], json!(""));
        assert_eq!(onebot["age"], json!(0));
    }

    #[test]
    fn message_is_flattened_into_onebot_shape() {
        let data = json!({
            "id": "9001",
            "content": "你好<at id=\"10001\"/>",
            "channel": {"id": "7001", "type": 0},
            "guild": {"id": "7001", "name": "测试群"},
            "user": {"id": "42", "name": "阿喵"},
            "created_at": 1_700_000_000_000_i64,
        });
        let onebot = shape_onebot_data("get_msg", data);
        assert_eq!(onebot["message_id"], json!(9001));
        assert_eq!(onebot["message_type"], json!("group"));
        assert_eq!(onebot["group_id"], json!(7001));
        assert_eq!(onebot["user_id"], json!(42));
        assert_eq!(onebot["time"], json!(1_700_000_000));
        assert_eq!(onebot["sender"]["user_id"], json!(42));
        assert_eq!(onebot["sender"]["nickname"], json!("阿喵"));
        let segments = onebot["message"].as_array().expect("segment array");
        assert_eq!(segments[0]["type"], json!("text"));
        assert_eq!(segments[0]["data"]["text"], json!("你好"));
        assert_eq!(segments[1]["type"], json!("at"));
        assert_eq!(segments[1]["data"]["qq"], json!("10001"));
        assert_eq!(onebot["raw_message"], json!("你好[CQ:at,qq=10001]"));
    }

    #[test]
    fn direct_message_uses_channel_id_as_user() {
        let data = json!({
            "id": "9002",
            "content": "hi",
            "channel": {"id": "555", "type": 1},
            "created_at": 1_700_000_000_000_i64,
        });
        let onebot = shape_onebot_data("get_msg", data);
        assert_eq!(onebot["message_type"], json!("private"));
        assert_eq!(onebot["group_id"], json!(0));
        assert_eq!(onebot["user_id"], json!(555));
    }

    #[test]
    fn send_results_pick_first_message() {
        for action in ["send_group_msg", "send_private_msg", "send_msg"] {
            let data = json!([{"id": "9010", "content": "hi"}]);
            let onebot = shape_onebot_data(action, data);
            assert_eq!(onebot["message_id"], json!(9010), "action={action}");
        }
        // 空数组：没有可用的 id，留 0。
        let onebot = shape_onebot_data("send_group_msg", json!([]));
        assert_eq!(onebot["message_id"], json!(0));
    }

    #[test]
    fn uncovered_action_passes_through_untouched() {
        let data = json!({"id": "r1", "emoji": "👍", "native": [1, 2]});
        assert_eq!(shape_onebot_data("set_msg_emoji_like", data.clone()), data);
        assert_eq!(shape_onebot_data("get_friend_list", data.clone()), data);
    }

    #[test]
    fn null_data_stays_null() {
        assert_eq!(
            shape_onebot_data("get_group_info", Value::Null),
            Value::Null
        );
    }
}
