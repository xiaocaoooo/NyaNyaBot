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

    // ==================== 入口边界 ====================

    #[test]
    fn action_is_trimmed_and_empty_action_passes_through() {
        let got = shape_onebot_data(" get_login_info ", json!({"user": {"id": "7"}}));
        assert_eq!(got["user_id"], json!(7));
        let data = json!({"user": {"id": "7"}});
        assert_eq!(shape_onebot_data("", data.clone()), data);
        assert_eq!(shape_onebot_data(" \t ", data.clone()), data);
    }

    #[test]
    fn empty_object_is_shaped_into_zeros_not_left_empty() {
        // 失败保护只认字面 null。`{}` 会被摊成全零的「成功形状」，
        // 所以调用方判断成败必须看 retcode，不能看 data 是否为空。
        assert_eq!(
            shape_onebot_data("get_group_info", json!({})),
            json!({"group_id": 0, "group_name": "", "member_count": 0, "max_member_count": 0})
        );
        assert_eq!(
            shape_onebot_data("get_login_info", json!({})),
            json!({"user_id": 0, "nickname": ""})
        );
        assert_eq!(
            shape_onebot_data("get_stranger_info", json!({})),
            json!({"user_id": 0, "nickname": "", "sex": "", "age": 0})
        );
        // 列表类：畸形 data 落成空数组，而不是 null 或整个 payload
        assert_eq!(shape_onebot_data("get_group_list", json!({})), json!([]));
        assert_eq!(
            shape_onebot_data("get_group_list", json!({"data": {"id": "1"}})),
            json!([]),
            "data 包裹键存在但不是数组 → 空表"
        );
        assert_eq!(
            shape_onebot_data("get_group_member_list", json!("nope")),
            json!([])
        );
    }

    // ==================== id 取值 ====================

    #[test]
    fn a_present_but_null_id_shadows_the_fallback_key() {
        // object_id 用的是 find_map：第一个**存在**的键就赢，哪怕它解出空串。
        // 因此 `{"id": null, "guild_id": "5"}` 得到 0 而不是 5 —— 已知边界，
        // 实现方如果多吐一个 null 的 id 就会把正确的 guild_id 挡掉。
        assert_eq!(
            shape_onebot_data(
                "get_group_info",
                json!({"id": Value::Null, "guild_id": "5"})
            )["group_id"],
            json!(0)
        );
        // id 缺失时才轮到 guild_id
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"guild_id": "5"}))["group_id"],
            json!(5)
        );
        // 数字与字符串 id 等价
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": 5}))["group_id"],
            json!(5)
        );
    }

    #[test]
    fn non_numeric_ids_fold_to_a_stable_non_zero_number() {
        // Satori 很多平台用字符串 id（如 Discord 雪花），这里折成 i64：
        // 必须稳定（同一 id 多次调用同值，否则插件缓存会错乱）且非 0（0 是缺失哨兵）。
        let once = shape_onebot_data("get_group_info", json!({"id": "snow-123"}))["group_id"]
            .as_i64()
            .expect("应是数字");
        let twice = shape_onebot_data("get_group_info", json!({"id": "snow-123"}))["group_id"]
            .as_i64()
            .expect("应是数字");
        assert_eq!(once, twice, "同一字符串 id 必须折叠出同一个数字");
        assert!(once > 0, "折叠结果必须落在正区间，实际 {once}");
        assert_ne!(
            once,
            shape_onebot_data("get_group_info", json!({"id": "snow-124"}))["group_id"]
                .as_i64()
                .expect("应是数字"),
            "不同字符串 id 不该撞上"
        );
        // 空白 id 等价于缺失
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": "   "}))["group_id"],
            json!(0)
        );
    }

    // ==================== 不编造字段 ====================

    #[test]
    fn user_info_never_inherits_sex_or_age_from_the_payload() {
        // Satori 的 User 没有性别/年龄：即使协议端塞了也不得透传，
        // 否则不同平台的语义会被当成 OneBot 的权威字段用出去。
        let got = shape_onebot_data(
            "get_stranger_info",
            json!({"id": "8", "name": "n", "sex": "male", "age": 18}),
        );
        assert_eq!(got["user_id"], json!(8));
        assert_eq!(got["nickname"], json!("n"));
        assert_eq!(got["sex"], json!(""));
        assert_eq!(got["age"], json!(0));
        // user_id 只认 id，不认 user_id / self_id 之类的替身
        let got = shape_onebot_data("get_stranger_info", json!({"user_id": "9"}));
        assert_eq!(got["user_id"], json!(0));
    }

    #[test]
    fn group_name_requires_a_real_string() {
        // 与 Milky 的形状函数**故意不同**：Milky 的 text_of 会把数字转成字符串，
        // Satori 这里用 as_str，非字符串一律视为没有名字。
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": "1", "name": 123}))["group_name"],
            json!("")
        );
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": "1", "name": null}))["group_name"],
            json!("")
        );
        // 空白群名照原样给出（这里不 trim，trim 是下游 chatlog 的事）
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": "1", "name": "  "}))["group_name"],
            json!("  ")
        );
    }

    #[test]
    fn login_info_falls_back_to_the_deprecated_self_id() {
        // user.id 缺失 / 空串 / null 三种都算「没有」，才轮到 self_id
        for missing in [
            json!({"self_id": "7"}),
            json!({"user": {}, "self_id": "7"}),
            json!({"user": {"id": ""}, "self_id": "7"}),
            json!({"user": {"id": Value::Null}, "self_id": "7"}),
        ] {
            assert_eq!(
                shape_onebot_data("get_login_info", missing.clone())["user_id"],
                json!(7),
                "{missing} 应回落到 self_id"
            );
        }
        // user.id 存在时优先，哪怕 self_id 是别的值
        assert_eq!(
            shape_onebot_data(
                "get_login_info",
                json!({"user": {"id": "1"}, "self_id": "2"})
            )["user_id"],
            json!(1)
        );
        // 两个都没有 → 0
        assert_eq!(
            shape_onebot_data("get_login_info", json!({"adapter": "qq"}))["user_id"],
            json!(0)
        );
    }

    #[test]
    fn nickname_prefers_name_but_skips_whitespace_only_values() {
        // first_non_empty 的判据是 trim().is_empty()，但返回的是**原串**
        let got = shape_onebot_data(
            "get_login_info",
            json!({"user": {"id": "1", "name": "   ", "nick": "昵称"}}),
        );
        assert_eq!(
            got["nickname"],
            json!("昵称"),
            "全空白的 name 不能顶掉 nick"
        );
        let got = shape_onebot_data(
            "get_login_info",
            json!({"user": {"id": "1", "name": " 名字 ", "nick": "昵称"}}),
        );
        assert_eq!(got["nickname"], json!(" 名字 "), "name 优先且不被 trim");
        let got = shape_onebot_data("get_login_info", json!({"user": {"id": "1"}}));
        assert_eq!(got["nickname"], json!(""));
    }

    // ==================== 群成员 / 角色推断 ====================

    #[test]
    fn group_member_id_and_group_id_fallbacks() {
        // 没有 user 对象时用顶层 user_id
        let got = shape_onebot_data(
            "get_group_member_info",
            json!({"user_id": "9", "guild_id": "3"}),
        );
        assert_eq!(got["user_id"], json!(9));
        assert_eq!(got["group_id"], json!(3), "guild_id 用来补 group_id");
        // channel_id 是 group_id 的第二顺位
        let got = shape_onebot_data(
            "get_group_member_info",
            json!({"user": {"id": "9"}, "channel_id": "4"}),
        );
        assert_eq!(got["group_id"], json!(4));
        // user.id 优先于顶层 user_id
        let got = shape_onebot_data(
            "get_group_member_info",
            json!({"user": {"id": "1"}, "user_id": "2"}),
        );
        assert_eq!(got["user_id"], json!(1));
    }

    #[test]
    fn any_non_empty_roles_array_promotes_the_member_to_admin() {
        // 角色由 `roles` 数组的名字/ID 子串推断（实现在 Connect crate 的
        // satori_translate::member_role）。这里是本模块对外的既有语义：
        // 只有 owner/群主 是 owner；空数组是 member；**其它任何非空数组都是 admin**。
        for (roles, want) in [
            (json!([]), "member"),
            (json!([{"name": "群主"}]), "owner"),
            (json!([{"id": "OWNER-1"}]), "owner"),
            (json!([{"name": "随便一个角色"}]), "admin"),
            (json!("owner"), "member"), // 不是数组 → 降级
            (Value::Null, "member"),
        ] {
            let mut data = json!({"user": {"id": "1"}});
            data["roles"] = roles.clone();
            let got = shape_onebot_data("get_group_member_info", data.clone());
            assert_eq!(got["role"], json!(want), "roles={roles}");
        }
    }

    #[test]
    fn member_nickname_and_card_have_distinct_priority_orders() {
        // nickname: user.name → user.nick → member.nick → member.name
        // card:     member.name → member.nick → nickname
        let got = shape_onebot_data(
            "get_group_member_info",
            json!({"user": {"id": "1", "name": "网友"}, "nick": "名片", "roles": []}),
        );
        assert_eq!(got["nickname"], json!("网友"));
        assert_eq!(got["card"], json!("名片"));

        let got = shape_onebot_data(
            "get_group_member_info",
            json!({"user": {"id": "1"}, "nick": "群昵称", "roles": []}),
        );
        assert_eq!(got["nickname"], json!("群昵称"));
        assert_eq!(
            got["card"],
            json!("群昵称"),
            "只有 nick 时 card 与 nickname 同源"
        );

        let got = shape_onebot_data("get_group_member_info", json!({"user": {"id": "1"}}));
        assert_eq!(got["nickname"], json!(""));
        assert_eq!(got["card"], json!(""));
    }

    // ==================== get_msg 的时间与场景 ====================

    #[test]
    fn created_at_is_truncated_from_milliseconds_to_seconds() {
        let seconds_of = |data: Value| shape_onebot_data("get_msg", data)["time"].clone();
        assert_eq!(
            seconds_of(json!({"created_at": 1_700_000_000_123_i64})),
            json!(1_700_000_000_i64)
        );
        // 整除向零截断：不足 1s 的负数落到 0
        assert_eq!(seconds_of(json!({"created_at": -500})), json!(0));
        assert_eq!(seconds_of(json!({"created_at": -1_500})), json!(-1));
        // 字符串时间戳不被接受（as_i64 对字符串是 None）→ 0
        assert_eq!(seconds_of(json!({"created_at": "1700000000123"})), json!(0));
        // 浮点同理
        assert_eq!(
            seconds_of(json!({"created_at": 1_700_000_000_000.0})),
            json!(0)
        );
        assert_eq!(seconds_of(json!({})), json!(0));
    }

    #[test]
    fn direct_channel_type_accepts_both_number_and_string_forms() {
        // CHANNEL_DIRECT == 1
        for type_value in [json!(1), json!("1"), json!(" 1 ")] {
            let got = shape_onebot_data(
                "get_msg",
                json!({"id": "9", "channel": {"type": type_value.clone(), "id": "500"}}),
            );
            assert_eq!(
                got["message_type"],
                json!("private"),
                "type={type_value} 应判为私聊"
            );
            assert_eq!(got["group_id"], json!(0), "私聊不得带群号");
            assert_eq!(
                got["user_id"],
                json!(500),
                "私聊的对方 id 只出现在 channel.id 上"
            );
        }
        // 其它类型（含缺失/垃圾值）都按群聊处理
        for type_value in [json!(0), json!(2), json!("text"), Value::Null] {
            let got = shape_onebot_data(
                "get_msg",
                json!({"id": "9", "channel": {"type": type_value.clone(), "id": "500"}}),
            );
            assert_eq!(
                got["message_type"],
                json!("group"),
                "type={type_value} 应判为群聊"
            );
            assert_eq!(got["group_id"], json!(500));
            // 群聊里缺 user 时**不能**拿 channel.id 冒充发送者
            assert_eq!(got["user_id"], json!(0), "群聊的 channel.id 是群号不是人");
        }
    }

    #[test]
    fn message_user_falls_back_through_member_user() {
        let got = shape_onebot_data(
            "get_msg",
            json!({
                "id": "9",
                "channel": {"type": 0, "id": "1"},
                "member": {"user": {"id": "77", "name": "甲"}, "roles": []},
            }),
        );
        assert_eq!(got["user_id"], json!(77));
        assert_eq!(got["sender"]["nickname"], json!("甲"));
        // user 存在但 id 为空串 → 不算有 id；非私聊也不回落到 channel.id
        let got = shape_onebot_data(
            "get_msg",
            json!({
                "id": "9",
                "channel": {"type": 0, "id": "1"},
                "user": {"id": "", "name": "甲"},
            }),
        );
        assert_eq!(got["user_id"], json!(0));
        assert_eq!(
            got["sender"]["nickname"],
            json!("甲"),
            "昵称与 id 判定互不影响"
        );
        // 完全畸形（非对象）不 panic
        let got = shape_onebot_data("get_msg", json!("x"));
        assert_eq!(got["message"], json!([]));
        assert_eq!(got["message_id"], json!(0));
        assert_eq!(got["raw_message"], json!(""));
    }

    #[test]
    fn send_result_handles_wrapped_single_and_empty_shapes() {
        // 数组取第一条
        assert_eq!(
            shape_onebot_data("send_msg", json!([{"id": "7"}, {"id": "8"}]))["message_id"],
            json!(7)
        );
        // {data: [...]} 包裹同样取第一条
        assert_eq!(
            shape_onebot_data("send_msg", json!({"data": [{"id": "7"}]}))["message_id"],
            json!(7)
        );
        // 裸对象（部分实现只回一条 Message）→ 用它自己
        assert_eq!(
            shape_onebot_data("send_msg", json!({"id": "7"}))["message_id"],
            json!(7)
        );
        // 空数组 / 空包裹 / 无 id → 一律 0，绝不猜
        assert_eq!(
            shape_onebot_data("send_msg", json!([]))["message_id"],
            json!(0)
        );
        assert_eq!(
            shape_onebot_data("send_msg", json!({"data": []}))["message_id"],
            json!(0)
        );
        assert_eq!(
            shape_onebot_data("send_msg", json!({"content": "hi"}))["message_id"],
            json!(0)
        );
    }
}

/// Satori 与 Milky 是一对对称的「响应体造型」实现，两边各自维护一张 action 表，
/// 改一边忘另一边是这对文件的核心风险。本模块与
/// `protocol/milky/response.rs` 末尾的 `pair_parity_tests` **成对维护**：
/// 两边的 action 清单、payload 形状、断言顺序逐行对齐，只允许产出值不同。
///
/// 两个 `mod response` 都是私有模块且没有 `pub use`，跨文件的同一测试无法
/// 同时 import 两个 `shape_onebot_data`，所以奇偶对照只能以「同名成对模块」的
/// 形式落地，这是当前可见性下的最强形式。
#[cfg(test)]
mod pair_parity_tests {
    use super::*;

    /// 造型表覆盖的全部 action（与 milky 侧 `SHAPED_ACTIONS` 必须逐项相同）。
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
            "member": {"user_id": 6, "roles": [{"name": "群主"}]},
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
                json!({"user": {"id": "10001", "name": "喵", "nick": "n"}, "self_id": "9", "junk": 1})
            ),
            json!({"nickname": "喵", "user_id": 10001})
        );
        assert_eq!(
            shape_onebot_data(
                "get_group_info",
                json!({"id": "7001", "name": "g", "junk": 9, "member_count": 50, "max_member_count": 200})
            ),
            json!({"group_id": 7001, "group_name": "g", "member_count": 0, "max_member_count": 0})
        );
        assert_eq!(
            shape_onebot_data(
                "get_group_list",
                json!({"data": [{"id": "1"}, {"name": "b"}], "next": "c"})
            ),
            json!([
                {"group_id": 1, "group_name": "", "member_count": 0, "max_member_count": 0},
                {"group_id": 0, "group_name": "b", "member_count": 0, "max_member_count": 0},
            ])
        );
        assert_eq!(
            shape_onebot_data(
                "get_group_member_info",
                json!({"user": {"id": "2", "name": "n", "nick": "nk"}, "name": "card", "nick": "nc",
                         "roles": [{"id": "1", "name": "群主"}], "guild_id": "9", "junk": 1})
            ),
            json!({"group_id": 9, "user_id": 2, "nickname": "n", "card": "card", "role": "owner"})
        );
        assert_eq!(
            shape_onebot_data(
                "get_group_member_list",
                json!({"data": [{"user": {"id": "1"}, "roles": []},
                                {"user": {"id": "2"}, "roles": [{"name": "打杂的"}]}]})
            ),
            json!([
                {"group_id": 0, "user_id": 1, "nickname": "", "card": "", "role": "member"},
                {"group_id": 0, "user_id": 2, "nickname": "", "card": "", "role": "admin"},
            ])
        );
        assert_eq!(
            shape_onebot_data(
                "get_stranger_info",
                json!({"id": "42", "name": "n", "nick": "nk", "sex": "male", "age": 18})
            ),
            json!({"user_id": 42, "nickname": "n", "sex": "", "age": 0})
        );
        assert_eq!(
            shape_onebot_data(
                "get_msg",
                json!({"id": "9001", "channel": {"id": "7001", "type": 0},
                       "user": {"id": "42", "name": "阿喵"},
                       "member": {"nick": "名片", "roles": [{"name": "管理员"}]},
                       "created_at": 1_700_000_000_123_i64})
            ),
            json!({
                "message_id": 9001,
                "message_type": "group",
                "group_id": 7001,
                "user_id": 42,
                "time": 1_700_000_000_i64,
                "message": [],
                "raw_message": "",
                "sender": {"user_id": 42, "nickname": "阿喵", "card": "名片", "role": "admin"},
            })
        );
        for action in ["send_group_msg", "send_private_msg", "send_msg"] {
            assert_eq!(
                shape_onebot_data(
                    action,
                    json!([{"id": "9010", "content": "hi"}, {"id": "9011"}])
                ),
                json!({"message_id": 9010}),
                "action={action}"
            );
        }
    }

    /// 表外 action 必须逐字节原样透传；清单与 milky 侧完全相同。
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

    /// `sender` 的角色兜底方向：**任何**拿不到 `member` 对象的情形都给 `member`。
    /// 这是与 Milky 侧的**已知分歧**（Milky 的私聊/临时 sender 给空串），本测试把
    /// 分歧钉成显式契约：谁把某一侧统一掉，谁就必须同时改两个模块并说明插件侧
    /// 的权限判定逻辑。
    #[test]
    fn every_sender_without_a_member_object_gets_the_member_role() {
        // 私聊：只有 user，没有 member
        let got = shape_onebot_data(
            "get_msg",
            json!({"id": "1", "channel": {"id": "555", "type": 1}, "user": {"id": "555", "name": "某人"}}),
        );
        assert_eq!(
            got["sender"],
            json!({"user_id": 555, "nickname": "某人", "card": "某人", "role": "member"})
        );
        // 群聊：同样没有 member
        let got = shape_onebot_data(
            "get_msg",
            json!({"id": "1", "channel": {"id": "7001", "type": 0}, "user": {"id": "42", "name": "甲"}}),
        );
        assert_eq!(
            got["sender"],
            json!({"user_id": 42, "nickname": "甲", "card": "甲", "role": "member"})
        );
        // member 显式为 null 与键缺失同形：都算「没有 member」
        let with_null = shape_onebot_data(
            "get_msg",
            json!({"id": "1", "channel": {"id": "7001", "type": 0},
                   "user": {"id": "7", "name": "n"}, "member": Value::Null}),
        );
        let without_key = shape_onebot_data(
            "get_msg",
            json!({"id": "1", "channel": {"id": "7001", "type": 0}, "user": {"id": "7", "name": "n"}}),
        );
        assert_eq!(
            with_null["sender"], without_key["sender"],
            "member 的 null 与缺失必须同形"
        );
        assert_eq!(with_null["sender"]["role"], json!("member"));
        // 连 user 都没有：id 落 0，role 依旧是 member 而不是空串
        let got = shape_onebot_data(
            "get_msg",
            json!({"id": "1", "channel": {"id": "7001", "type": 0}}),
        );
        assert_eq!(
            got["sender"],
            json!({"user_id": 0, "nickname": "", "card": "", "role": "member"})
        );
        // sender 的键集合恒为 4 个，不随场景增减（与 milky 的 sender 同形）
        for data in [
            json!({"id": "1", "channel": {"id": "555", "type": 1}}),
            json!({"id": "1", "channel": {"id": "7001", "type": 0}, "user": {"id": "1"}}),
            json!({"id": "1", "channel": {"id": "7001", "type": 0}, "member": {"roles": []}}),
        ] {
            let got = shape_onebot_data("get_msg", data.clone());
            let keys: Vec<&str> = got["sender"]
                .as_object()
                .expect("sender 必须是对象")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, ["card", "nickname", "role", "user_id"], "输入 {data}");
        }
    }

    /// 类型不符的 id 会先经 `js_string` 再折成 63 位 FNV-1a **正数**，而不是像
    /// Milky 的 `int_of` 那样落到 0 哨兵。后果必须写清：插件用「等于 0 表示缺失」
    /// 的判断，在 Satori 链路上会把垃圾值当成真实 id 用出去。
    /// 溢出行为与 Milky 对称：u64 上界回绕成 -1。
    #[test]
    fn type_mismatched_ids_fold_to_a_hash_instead_of_the_missing_sentinel() {
        // 期望值 = FNV-1a 64 位哈希去掉最高位，逐字复算自 satori_translate::id_from_str
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": true}))["group_id"],
            json!(6_583_304_908_937_478_053_i64),
            "布尔 id 折成的是 js_string 结果 true 的哈希"
        );
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": [1, 2]}))["group_id"],
            json!(7_643_436_694_368_528_822_i64),
            "数组 id 折成其 JSON 文本的哈希"
        );
        assert_eq!(
            shape_onebot_data("get_stranger_info", json!({"id": {"n": 1}}))["user_id"],
            json!(902_357_593_452_078_752_i64)
        );
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": 12.5}))["group_id"],
            json!(2_261_995_520_632_798_587_i64),
            "浮点 id 不走四舍五入，走文本哈希"
        );
        // 只有 null 与空白串才是缺失哨兵
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": Value::Null}))["group_id"],
            json!(0)
        );
        // 溢出与 milky 对称：数字超 i64 上界时 `as i64` 回绕
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": u64::MAX}))["group_id"],
            json!(-1)
        );
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": i64::MAX}))["group_id"],
            json!(i64::MAX)
        );
        // 字符串形式的超界值同样回绕：js_string 之后仍然 parse 成 u64
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": "18446744073709551615"}))["group_id"],
            json!(-1)
        );
        // 负数原样，不饱和到 0
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": "-42"}))["group_id"],
            json!(-42)
        );
    }

    /// Satori 契约里不存在的字段即使出现在 payload 上也**不许**读出来。
    /// Milky 的 `group_object` 会老老实实读 `member_count`，这里恒为 0 ——
    /// 这是最容易被「顺手补上」的一侧，补上之后同一 action 在两条链路给出
    /// 不同数值，且没有任何其它测试会红。
    #[test]
    fn member_counts_present_in_the_payload_are_still_reported_as_zero() {
        let payload = json!({"id": "1", "name": "g", "member_count": 50, "max_member_count": 200});
        assert_eq!(
            shape_onebot_data("get_group_info", payload.clone()),
            json!({"group_id": 1, "group_name": "g", "member_count": 0, "max_member_count": 0})
        );
        let got = shape_onebot_data("get_group_list", json!({"data": [payload]}));
        let groups = got.as_array().expect("必须是数组");
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0],
            json!({"group_id": 1, "group_name": "g", "member_count": 0, "max_member_count": 0})
        );
        // 群成员对象的键集合恒为 5 个：sender_object 的 4 个加补上去的 group_id
        let got = shape_onebot_data("get_group_member_info", json!({"user": {"id": "1"}}));
        let keys: Vec<&str> = got
            .as_object()
            .expect("必须是对象")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["card", "group_id", "nickname", "role", "user_id"]);
    }

    /// 空值、缺失、空表三类退化输入不许改变产出形状：null 仍是 null，
    /// 列表永远是数组（绝不给 null），空串与键缺失同形，unicode 逐字保留。
    #[test]
    fn empty_null_and_unicode_inputs_keep_the_output_shape_stable() {
        for action in SHAPED_ACTIONS {
            assert!(
                shape_onebot_data(action, Value::Null).is_null(),
                "action={action} 的 null 必须原样返回，不许造全零对象"
            );
        }
        // 两个列表 action 共用 data 包裹键，四种退化形状都必须给空数组
        for data in [
            json!({"data": []}),
            json!({"data": Value::Null}),
            json!({"data": "x"}),
            json!([]),
            json!({}),
        ] {
            assert_eq!(
                shape_onebot_data("get_group_list", data.clone()),
                json!([]),
                "输入 {data} 必须落成空数组"
            );
            assert_eq!(
                shape_onebot_data("get_group_member_list", data.clone()),
                json!([]),
                "输入 {data} 必须落成空数组"
            );
        }
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": "1", "name": ""})),
            shape_onebot_data("get_group_info", json!({"id": "1"})),
            "空串与键缺失必须同形"
        );
        assert_eq!(
            shape_onebot_data("get_group_info", json!({"id": "1", "name": "  群 🐱  "}))["group_name"],
            json!("  群 🐱  "),
            "群名里的空白与 emoji 必须逐字保留，造型层不 trim"
        );
    }
}
