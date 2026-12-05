//! OneBot v11 ⇄ Satori 双向翻译（纯函数，便于单测）。
//!
//! # 事件类型：线上值和协议声明不一样！
//!
//! `@satorijs/protocol` 的 `EventName` 声明了 `message`，但 `@satorijs/core`
//! 的 `dispatch()` 在 emit 之前用别名表改写 `session.type`：
//!
//! ```text
//! message-created       → message          （线上只会看到 message-created）
//! guild-removed         ← guild-deleted
//! guild-member-removed  ← guild-member-deleted
//! ```
//!
//! 也就是说 `type` 的**线上值**是 `message-created`，`message` 永不出现。
//! 除此之外适配器还会发协议里没声明的类型（`login-added` / `channel-removed` /
//! `message-update` / `interaction/button` / `friend-added` / `reaction-deleted` …）。
//!
//! 因此本模块对 `type` 用 `String` 匹配，**成对接受别名**，并且未知类型也会
//! 产出 `meta_event/unknown` 事件（保留 `_native` 原始载荷），**绝不丢弃**。
//!
//! # ID 语义
//!
//! Satori 的 `id` 一律是字符串，OneBot 的 `group_id` / `user_id` / `message_id`
//! 是 i64。纯数字 ID 原样解析；非数字 ID（例如 Discord snowflake 之外的复合 ID）
//! 用稳定的 63 位 FNV-1a 哈希折叠，保证同一 ID 在同一群里始终一致，可安全用于
//! 去重与日志。同时额外输出 `message_id_str` / `channel_id_str` 保留原值。

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};
use tracing::warn;

use super::element::{Element, parse, stringify};

/// Satori `Channel.Type`：`TEXT=0, DIRECT=1, CATEGORY=2, VOICE=3`。
pub(super) const CHANNEL_DIRECT: i64 = 1;

/// 事件分类。`post_type` 之外还需要细化到具体填充逻辑。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Message,
    Recall,
    Edit,
    Reaction,
    ReactionRemoved,
    GroupAdd,
    GroupRemove,
    BotJoinedGuild,
    BotLeftGuild,
    Interaction,
    RequestFriend,
    RequestGroup,
    Login,
    Unknown,
}

/// 归类 `type`。**别名成对接受**：线上值来自 `@satorijs/core` 的 `dispatch()`
/// 改写，比协议声明多出一批类型，未知类型一律落到 [`Kind::Unknown`]。
fn classify(event_type: &str) -> (Kind, &'static str) {
    match event_type {
        // 线上值是 `message-created`，`message` 只是别名兼容。
        "message-created" | "message" => (Kind::Message, "message"),
        "message-deleted" => (Kind::Recall, "notice"),
        "message-updated" | "message-update" => (Kind::Edit, "notice"),
        "reaction-added" => (Kind::Reaction, "notice"),
        "reaction-deleted" => (Kind::ReactionRemoved, "notice"),
        "friend-request" => (Kind::RequestFriend, "request"),
        "guild-request" | "guild-member-request" => (Kind::RequestGroup, "request"),
        "guild-member-added" => (Kind::GroupAdd, "notice"),
        "guild-member-removed" | "guild-member-deleted" => (Kind::GroupRemove, "notice"),
        "guild-added" => (Kind::BotJoinedGuild, "notice"),
        "guild-removed" | "guild-deleted" => (Kind::BotLeftGuild, "notice"),
        "login-added" | "login-updated" | "login-removed" => (Kind::Login, "meta_event"),
        "interaction/button" => (Kind::Interaction, "notice"),
        _ => (Kind::Unknown, "meta_event"),
    }
}

/// Satori 事件 → OneBot v11 形状。`None` 只表示载荷根本不是对象。
pub fn translate_event(raw: &Value, platform_self_id: i64) -> Option<Value> {
    let obj = raw.as_object()?;
    let event_type = obj.get("type").and_then(Value::as_str).unwrap_or_default();
    let self_id = obj
        .get("self_id")
        .and_then(id_i64)
        .or_else(|| {
            pick(obj, "login")
                .and_then(|login| login.get("self_id"))
                .and_then(id_i64)
        })
        .unwrap_or(platform_self_id);
    let timestamp = obj
        .get("timestamp")
        .and_then(Value::as_i64)
        .unwrap_or_else(now_millis);
    // Satori 是毫秒，OneBot 是秒。
    let time = timestamp.div_euclid(1000);

    let (kind, post_type) = classify(event_type);

    let mut out = Map::new();
    out.insert("post_type".into(), json!(post_type));
    out.insert("time".into(), json!(time));
    out.insert("self_id".into(), json!(self_id));
    // 逃生门：保留原始载荷与协议标记，插件可绕开 OneBot 语义直读。
    out.insert("_protocol".into(), json!("satori"));
    out.insert("_native".into(), raw.clone());
    out.insert("_satori_type".into(), json!(event_type));

    match kind {
        Kind::Message => fill_message(&mut out, obj, self_id),
        Kind::Recall => fill_message_deleted(&mut out, obj),
        Kind::Edit => {
            fill_message_deleted(&mut out, obj);
            out.insert("notice_type".into(), json!("message_edit"));
        }
        Kind::Reaction => fill_reaction(&mut out, obj),
        Kind::ReactionRemoved => {
            fill_reaction(&mut out, obj);
            out.insert("notice_type".into(), json!("message_emoji_like_removed"));
        }
        Kind::GroupAdd => fill_group_change(&mut out, obj, false, false, self_id),
        Kind::GroupRemove => fill_group_change(&mut out, obj, true, false, self_id),
        Kind::BotJoinedGuild => fill_group_change(&mut out, obj, false, true, self_id),
        Kind::BotLeftGuild => fill_group_change(&mut out, obj, true, true, self_id),
        Kind::Interaction => {
            fill_notice_scope(&mut out, obj);
            out.insert("notice_type".into(), json!("interaction"));
            out.insert(
                "data".into(),
                obj.get("button").cloned().unwrap_or(Value::Null),
            );
        }
        Kind::RequestFriend => {
            fill_notice_scope(&mut out, obj);
            out.insert("request_type".into(), json!("friend"));
            out.insert("comment".into(), json!(request_comment(obj)));
        }
        Kind::RequestGroup => {
            fill_notice_scope(&mut out, obj);
            out.insert("request_type".into(), json!("group"));
            out.insert("sub_type".into(), json!("add"));
            out.insert("comment".into(), json!(request_comment(obj)));
        }
        Kind::Login => {
            out.insert("meta_event_type".into(), json!("lifecycle"));
            let sub_type = match event_type {
                "login-added" => "connect",
                "login-updated" => "update",
                "login-removed" => "disconnect",
                _ => "unknown",
            };
            out.insert("sub_type".into(), json!(sub_type));
            if let Some(login) = pick(obj, "login") {
                out.insert("satori_login".into(), Value::Object(login.clone()));
            }
        }
        Kind::Unknown => {
            // 线上类型比协议声明多得多：保留成 meta_event，绝不丢弃。
            out.insert("meta_event_type".into(), json!("unknown"));
        }
    }

    Some(Value::Object(out))
}

fn fill_message(out: &mut Map<String, Value>, obj: &Map<String, Value>, self_id: i64) {
    let message = pick(obj, "message");
    let channel = message
        .and_then(|m| pick(m, "channel"))
        .or_else(|| pick(obj, "channel"));
    let guild = message
        .and_then(|m| pick(m, "guild"))
        .or_else(|| pick(obj, "guild"));
    let user = message
        .and_then(|m| pick(m, "user"))
        .or_else(|| pick(obj, "user"))
        .or_else(|| message.and_then(|m| pick(m, "member")).and_then(|mem| pick(mem, "user")))
        .or_else(|| pick(obj, "member").and_then(|mem| pick(mem, "user")));
    let member = message
        .and_then(|m| pick(m, "member"))
        .or_else(|| pick(obj, "member"));

    let channel_type = channel
        .and_then(|c| c.get("type"))
        .and_then(channel_type_number)
        .unwrap_or(0);
    let direct = channel_type == CHANNEL_DIRECT;
    let channel_id = channel.and_then(|c| c.get("id")).map(js_string);
    let group_id = channel_id.as_deref().map(id_from_str);
    let user_id = user
        .and_then(|u| u.get("id"))
        .and_then(id_i64)
        .or_else(|| if direct { channel_id.as_deref().map(id_from_str) } else { None })
        .unwrap_or(0);

    let message_id_value = message
        .and_then(|m| m.get("id"))
        .or_else(|| message.and_then(|m| m.get("message_id")))
        .or_else(|| obj.get("message_id"));
    let message_id_text = message_id_value.map(js_string).unwrap_or_default();
    let message_id = id_from_str(&message_id_text);

    let elements = message.map(extract_elements).unwrap_or_default();
    let segments = elements_to_segments(&elements);
    let raw_message = segments_to_cq(&segments);

    out.insert("message_type".into(), json!(if direct { "private" } else { "group" }));
    out.insert("sub_type".into(), json!(if direct { "friend" } else { "normal" }));
    out.insert("user_id".into(), json!(user_id));
    if !direct {
        out.insert("group_id".into(), json!(group_id.unwrap_or(0)));
    }
    if let Some(guild) = guild {
        out.insert("guild_id".into(), guild.get("id").map(js_string).map(Value::String).unwrap_or(Value::Null));
    }
    if let Some(channel_id) = &channel_id {
        out.insert("channel_id_str".into(), json!(channel_id));
    }
    out.insert("message_id".into(), json!(message_id));
    // `real_seq` 是宿主去重键。Milky 侧由 `message_seq` 提供；Satori 没有同名字段，
    // 用已算好的稳定 message id 充当 —— 不补的话，Satori 部署下去重会完全失效，
    // 同一条消息可能被反复处理，插件就能「感知到」自己跑在哪个协议上。
    out.insert("real_seq".into(), json!(message_id));
    if !message_id_text.is_empty() {
        out.insert("message_id_str".into(), json!(message_id_text));
    }
    out.insert("message".into(), Value::Array(segments));
    out.insert("raw_message".into(), json!(raw_message));
    out.insert("sender".into(), sender_object(user, member, user_id));
    // `to_me`：正文里是否有指向本机的 `<at>`（`@全体` 不算）。
    out.insert("to_me".into(), json!(mentions_self(&elements, self_id)));
}

pub(super) fn extract_elements(message: &Map<String, Value>) -> Vec<Element> {
    // `elements` 优先；只有它缺失或为空时才回落到 `content` 字符串语法。
    if let Some(raw_elements) = message
        .get("elements")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    {
        match serde_json::from_value::<Vec<Element>>(Value::Array(raw_elements.clone())) {
            Ok(elements) => return elements,
            Err(err) => warn!(error = %err, "satori: failed to decode message.elements"),
        }
    }
    if let Some(content) = message.get("content").and_then(Value::as_str) {
        return parse(content);
    }
    Vec::new()
}

pub(super) fn sender_object(
    user: Option<&Map<String, Value>>,
    member: Option<&Map<String, Value>>,
    user_id: i64,
) -> Value {
    let user_name = user
        .and_then(|u| u.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let user_nick = user
        .and_then(|u| u.get("nick"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let member_name = member
        .and_then(|m| m.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let member_nick = member
        .and_then(|m| m.get("nick"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let nickname = first_non_empty(&[user_name, user_nick, member_nick, member_name]);
    let card = first_non_empty(&[member_name, member_nick, &nickname]);

    json!({
        "user_id": user_id,
        "nickname": nickname,
        "card": card,
        "role": member.map(member_role).unwrap_or_else(|| "member".to_string()),
    })
}

fn member_role(member: &Map<String, Value>) -> String {
    let Some(Value::Array(roles)) = member.get("roles") else {
        return "member".to_string();
    };
    let has = |needle: &str| {
        roles.iter().any(|role| {
            role.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.to_ascii_lowercase().contains(needle))
                || role
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.to_ascii_lowercase().contains(needle))
        })
    };
    if has("owner") || has("群主") {
        "owner".to_string()
    } else if !roles.is_empty() {
        "admin".to_string()
    } else {
        "member".to_string()
    }
}

pub(super) fn first_non_empty(candidates: &[&str]) -> String {
    candidates
        .iter()
        .find(|candidate| !candidate.trim().is_empty())
        .map(|candidate| (*candidate).to_string())
        .unwrap_or_default()
}

/// 正文里是否有指向本机的 `<at>`（`@全体` 不算 `to_me`）。
fn mentions_self(elements: &[Element], self_id: i64) -> bool {
    let self_id = self_id.to_string();
    elements.iter().any(|element| {
        if element.r#type != "at" {
            return false;
        }
        match element.attrs.get("id") {
            Some(id) => id == &self_id,
            None => false,
        }
    })
}

fn fill_message_deleted(out: &mut Map<String, Value>, obj: &Map<String, Value>) {
    fill_notice_scope(out, obj);
    out.insert("notice_type".into(), json!("message_recall"));
    let message = pick(obj, "message");
    let message_id_text = message
        .and_then(|m| m.get("id"))
        .or_else(|| obj.get("message_id"))
        .map(js_string)
        .unwrap_or_default();
    out.insert("message_id".into(), json!(id_from_str(&message_id_text)));
    if !message_id_text.is_empty() {
        out.insert("message_id_str".into(), json!(message_id_text));
    }
    if let Some(operator) = pick(obj, "operator").and_then(|o| o.get("id")).and_then(id_i64) {
        out.insert("operator_id".into(), json!(operator));
        out.insert("user_id".into(), json!(operator));
    } else if let Some(user) = pick(obj, "user").and_then(|u| u.get("id")).and_then(id_i64) {
        out.insert("user_id".into(), json!(user));
    }
}

fn fill_reaction(out: &mut Map<String, Value>, obj: &Map<String, Value>) {
    fill_notice_scope(out, obj);
    out.insert("notice_type".into(), json!("group_msg_emoji_like"));
    let message_id_text = pick(obj, "message")
        .and_then(|m| m.get("id"))
        .or_else(|| obj.get("message_id"))
        .map(js_string)
        .unwrap_or_default();
    out.insert("message_id".into(), json!(id_from_str(&message_id_text)));
    if !message_id_text.is_empty() {
        out.insert("message_id_str".into(), json!(message_id_text));
    }
    let emoji = pick(obj, "emoji");
    let emoji_id = emoji
        .and_then(|e| e.get("id"))
        .map(js_string)
        .filter(|id| !id.is_empty())
        .or_else(|| emoji.and_then(|e| e.get("name")).map(js_string))
        .unwrap_or_default();
    out.insert("emoji_id".into(), json!(emoji_id));
    out.insert("likes".into(), json!([{ "emoji_id": emoji_id, "count": 1 }]));
}

/// 成员进出（`guild-member-added` / `guild-member-removed` / `guild-added` /
/// `guild-removed`）统一成 OneBot 的 `group_increase` / `group_decrease`。
///
/// - `leaving`：增加还是减少
/// - `bot_level`：事件主体是本喵自己（机器人被拉进/踢出群），此时 `user_id` 就是 self_id
fn fill_group_change(
    out: &mut Map<String, Value>,
    obj: &Map<String, Value>,
    leaving: bool,
    bot_level: bool,
    self_id: i64,
) {
    fill_notice_scope(out, obj);
    let operator_present = obj.get("operator").is_some();
    if leaving {
        out.insert("notice_type".into(), json!("group_decrease"));
        out.insert(
            "sub_type".into(),
            json!(if operator_present { "kick" } else { "leave" }),
        );
    } else {
        out.insert("notice_type".into(), json!("group_increase"));
        out.insert(
            "sub_type".into(),
            json!(if operator_present { "approve" } else { "invite" }),
        );
    }
    if bot_level {
        out.insert("user_id".into(), json!(self_id));
    }
}

/// 填充 notice/request 的公共作用域字段（`user_id` / `group_id` / `operator_id`）。
fn fill_notice_scope(out: &mut Map<String, Value>, obj: &Map<String, Value>) {
    let channel = pick(obj, "channel").or_else(|| pick(obj, "message").and_then(|m| pick(m, "channel")));
    let channel_type = channel
        .and_then(|c| c.get("type"))
        .and_then(channel_type_number)
        .unwrap_or(0);
    let channel_id = channel.and_then(|c| c.get("id")).map(js_string);
    if channel_type == CHANNEL_DIRECT {
        let direct_id = pick(obj, "user").and_then(|u| u.get("id")).and_then(id_i64);
        out.insert("user_id".into(), json!(direct_id.unwrap_or(0)));
    } else if let Some(group_id) = channel_id.as_deref().map(id_from_str) {
        out.insert("group_id".into(), json!(group_id));
    }
    if let Some(channel_id) = &channel_id {
        out.insert("channel_id_str".into(), json!(channel_id));
    }
    let fallback_user = pick(obj, "user")
        .and_then(|u| u.get("id"))
        .and_then(id_i64);
    if let (false, Some(user_id)) = (out.contains_key("user_id"), fallback_user) {
        out.insert("user_id".into(), json!(user_id));
    }
    if let Some(operator_id) = pick(obj, "operator").and_then(|o| o.get("id")).and_then(id_i64) {
        out.insert("operator_id".into(), json!(operator_id));
    }
    if let Some(guild) = pick(obj, "guild") {
        out.insert(
            "guild_id".into(),
            guild.get("id").map(js_string).map(Value::String).unwrap_or(Value::Null),
        );
    }
}

fn request_comment(obj: &Map<String, Value>) -> String {
    pick(obj, "message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| obj.get("comment").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// action 翻译
// ---------------------------------------------------------------------------

/// OneBot action → `(Satori method, Satori body)`。
///
/// # 私聊发送的两阶段约定
///
/// Satori 的 `message.create` 只接受 `channel_id`，而 OneBot 的
/// `send_private_msg` 只有 `user_id`。本函数为保持纯函数语义，`send_private_msg`
/// 返回的 body 里带的是 `user_id` 占位；适配器负责先调 `user.channel.create`
/// 换出 DIRECT channel，再把 `channel_id` 填进去。
pub fn translate_action(action: &str, params: &Value) -> Result<(String, Value)> {
    let params = params.as_object().cloned().unwrap_or_default();
    match action {
        "send_msg" => {
            let is_group = params.get("message_type").and_then(Value::as_str) == Some("group")
                || params.get("group_id").is_some();
            if is_group {
                group_message_body(&params)
            } else {
                private_message_body(&params)
            }
        }
        "send_group_msg" => group_message_body(&params),
        "send_private_msg" => private_message_body(&params),
        "send_group_forward_msg" | "send_forward_msg" => {
            // Satori 没有合并转发 API：降级成一条普通消息，内容按行拼接。
            let (elements, warnings) = flatten_forward(params.get("messages"));
            for warning in &warnings {
                warn!(action, warning, "satori: degraded action");
            }
            let mut body = Map::new();
            body.insert("content".into(), json!(stringify(&elements)));
            match params.get("group_id") {
                Some(group_id) => {
                    body.insert("channel_id".into(), json!(js_string(group_id)));
                }
                None => {
                    body.insert(
                        "user_id".into(),
                        params
                            .get("user_id")
                            .map(js_string)
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                    );
                }
            }
            Ok(("message.create".to_string(), Value::Object(body)))
        }
        "get_msg" => {
            let mut body = Map::new();
            if let Some(channel_id) = params.get("group_id").or_else(|| params.get("channel_id")) {
                body.insert("channel_id".into(), json!(js_string(channel_id)));
            }
            body.insert(
                "message_id".into(),
                params
                    .get("message_id")
                    .map(js_string)
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            Ok(("message.get".to_string(), Value::Object(body)))
        }
        "delete_msg" => Ok((
            "message.delete".to_string(),
            json!({ "message_id": params.get("message_id").map(js_string).unwrap_or_default() }),
        )),
        "get_group_info" => {
            let guild_id = required_id(&params, "group_id")?;
            Ok(("guild.get".to_string(), json!({ "guild_id": guild_id })))
        }
        "get_group_list" => Ok(("guild.list".to_string(), json!({}))),
        "get_group_member_info" => {
            let guild_id = required_id(&params, "group_id")?;
            let user_id = required_id(&params, "user_id")?;
            Ok((
                "guild.member.get".to_string(),
                json!({ "guild_id": guild_id, "user_id": user_id }),
            ))
        }
        "get_group_member_list" => {
            let guild_id = required_id(&params, "group_id")?;
            let mut body = Map::new();
            body.insert("guild_id".into(), json!(guild_id));
            if let Some(next) = params.get("next").map(js_string) {
                body.insert("next".into(), json!(next));
            }
            Ok(("guild.member.list".to_string(), Value::Object(body)))
        }
        "get_stranger_info" => {
            let user_id = required_id(&params, "user_id")?;
            Ok(("user.get".to_string(), json!({ "user_id": user_id })))
        }
        "get_login_info" => Ok(("login.get".to_string(), json!({}))),
        "get_friend_list" => Ok(("friend.list".to_string(), json!({}))),
        "delete_friend" => {
            let user_id = required_id(&params, "user_id")?;
            Ok(("friend.delete".to_string(), json!({ "user_id": user_id })))
        }
        "set_msg_emoji_like" => {
            let mut body = Map::new();
            if let Some(channel_id) = params.get("group_id").or_else(|| params.get("channel_id")) {
                body.insert("channel_id".into(), json!(js_string(channel_id)));
            }
            body.insert(
                "message_id".into(),
                json!(params.get("message_id").map(js_string).unwrap_or_default()),
            );
            let emoji = params
                .get("emoji_id")
                .or_else(|| params.get("emoji"))
                .map(js_string)
                .unwrap_or_default();
            body.insert("emoji".into(), json!(emoji));
            Ok(("reaction.create".to_string(), Value::Object(body)))
        }
        "set_group_card" => bail!(
            "satori: action 'set_group_card' has no satori equivalent (guild member rename is not in the protocol)"
        ),
        "set_group_ban" => bail!(
            "satori: action 'set_group_ban' has no satori equivalent (guild.member.mute needs a duration unit satori does not define)"
        ),
        other => bail!("satori: no mapping for onebot action '{other}'"),
    }
}

fn group_message_body(params: &Map<String, Value>) -> Result<(String, Value)> {
    let channel_id = required_id(params, "group_id")?;
    let mut body = Map::new();
    body.insert("channel_id".into(), json!(channel_id));
    body.insert("content".into(), json!(message_content(params)));
    Ok(("message.create".to_string(), Value::Object(body)))
}

fn private_message_body(params: &Map<String, Value>) -> Result<(String, Value)> {
    let user_id = required_id(params, "user_id")?;
    let mut body = Map::new();
    // 占位：适配器会先用 user.channel.create 换成真正的 DIRECT channel_id。
    body.insert("user_id".into(), json!(user_id));
    body.insert("content".into(), json!(message_content(params)));
    Ok(("message.create".to_string(), Value::Object(body)))
}

/// 把 OneBot 的 `message` 参数（段数组 / 字符串 / 单段对象）渲染成 Satori 字符串。
fn message_content(params: &Map<String, Value>) -> String {
    let auto_escape = params
        .get("auto_escape")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match params.get("message") {
        Some(Value::Array(segments)) => {
            let (elements, warnings) = segments_to_elements(segments);
            for warning in &warnings {
                warn!(warning, "satori: segment degraded or dropped");
            }
            stringify(&elements)
        }
        Some(Value::String(text)) if auto_escape || !text.contains("[CQ:") => {
            stringify(&[Element::text(text)])
        }
        Some(Value::String(text)) => {
            let segments = cq_to_segments(text);
            let (elements, _warnings) = segments_to_elements(&segments);
            stringify(&elements)
        }
        Some(Value::Object(_)) => {
            let segments = vec![params.get("message").cloned().unwrap_or(Value::Null)];
            let (elements, _warnings) = segments_to_elements(&segments);
            stringify(&elements)
        }
        _ => String::new(),
    }
}

fn flatten_forward(messages: Option<&Value>) -> (Vec<Element>, Vec<String>) {
    let mut elements: Vec<Element> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    match messages.and_then(Value::as_array) {
        Some(nodes) => {
            for (index, node) in nodes.iter().enumerate() {
                if index > 0 {
                    elements.push(Element::text("\n"));
                }
                let data = node.get("data").unwrap_or(node);
                match data.get("content") {
                    Some(Value::Array(segments)) => {
                        let (mut node_elements, mut node_warnings) = segments_to_elements(segments);
                        elements.append(&mut node_elements);
                        warnings.append(&mut node_warnings);
                    }
                    Some(Value::String(text)) => elements.push(Element::text(text.as_str())),
                    _ => warnings.push(format!("forward node #{index} has no content")),
                }
            }
        }
        None => warnings.push("forward payload has no messages array".to_string()),
    }
    warnings.push("send_group_forward_msg degraded to a plain message.create".to_string());
    (elements, warnings)
}

fn required_id(params: &Map<String, Value>, key: &str) -> Result<String> {
    match params.get(key) {
        Some(value) if !value.is_null() => {
            let text = js_string(value);
            if text.is_empty() {
                bail!("satori: missing required parameter '{key}'");
            }
            Ok(text)
        }
        _ => bail!("satori: missing required parameter '{key}'"),
    }
}

// ---------------------------------------------------------------------------
// 段 ⇄ 元素
// ---------------------------------------------------------------------------

/// OneBot 段数组 → Satori 元素列表，附带降级/丢弃警告。
pub fn segments_to_elements(segments: &[Value]) -> (Vec<Element>, Vec<String>) {
    let mut elements = Vec::new();
    let mut warnings = Vec::new();
    for segment in segments {
        let (element, mut segment_warnings) = segment_to_element(segment);
        if let Some(element) = element {
            elements.push(element);
        }
        warnings.append(&mut segment_warnings);
    }
    (elements, warnings)
}

fn segment_to_element(segment: &Value) -> (Option<Element>, Vec<String>) {
    let mut warnings = Vec::new();
    let segment_type = segment.get("type").and_then(Value::as_str).unwrap_or_default();
    let data = segment.get("data").and_then(Value::as_object);
    let field = |key: &str| data.and_then(|d| d.get(key)).map(js_string).filter(|v| !v.is_empty());

    let element = match segment_type {
        "text" => Some(Element::text(field("text").unwrap_or_default())),
        "at" => {
            let qq = field("qq").unwrap_or_default();
            if qq == "all" {
                Some(Element::new("at").with_attr("type", "all"))
            } else {
                Some(Element::new("at").with_attr("id", qq))
            }
        }
        "image" => field("url")
            .or_else(|| field("file"))
            .map(|src| Element::new("img").with_attr("src", src)),
        "record" => field("url")
            .or_else(|| field("file"))
            .map(|src| Element::new("audio").with_attr("src", src)),
        "video" => field("url")
            .or_else(|| field("file"))
            .map(|src| Element::new("video").with_attr("src", src)),
        "file" => field("url")
            .or_else(|| field("file"))
            .map(|src| Element::new("file").with_attr("src", src)),
        "reply" => field("id").map(|id| Element::new("reply").with_attr("id", id)),
        "face" => {
            // Satori 没有 QQ 表情元素：降级成文本，保留原 id 以免信息全丢。
            let id = field("id").unwrap_or_default();
            warnings.push(format!("segment 'face' degraded to text (id={id})"));
            Some(Element::text(format!("[face:{id}]")))
        }
        "mface" | "dice" | "rps" | "shake" | "poke" => {
            warnings.push(format!("segment '{segment_type}' degraded to text"));
            Some(Element::text(format!("[{segment_type}]")))
        }
        "json" | "xml" | "markdown" => {
            let raw = field("data").unwrap_or_default();
            warnings.push(format!("segment '{segment_type}' degraded to text"));
            Some(Element::text(raw))
        }
        "node" | "forward" => {
            warnings.push(format!("segment '{segment_type}' dropped: satori has no forward message"));
            None
        }
        other => {
            warnings.push(format!("unknown onebot segment '{other}' dropped"));
            None
        }
    };
    (element, warnings)
}

/// Satori 元素列表 → OneBot 段数组。
pub fn elements_to_segments(elements: &[Element]) -> Vec<Value> {
    let mut segments = Vec::new();
    for element in elements {
        push_segments(element, &mut segments);
    }
    segments
}

fn push_segments(element: &Element, out: &mut Vec<Value>) {
    let attr = |key: &str| element.attrs.get(key).map(String::as_str).unwrap_or_default();
    match element.r#type.as_str() {
        "text" => out.push(json!({"type": "text", "data": {"text": attr("content")}})),
        "at" => {
            let qq = if attr("type") == "all" || attr("id") == "all" {
                "all".to_string()
            } else {
                attr("id").to_string()
            };
            out.push(json!({"type": "at", "data": {"qq": qq}}));
        }
        "img" => out.push(json!({"type": "image", "data": {"file": attr("src")}})),
        "audio" => out.push(json!({"type": "record", "data": {"file": attr("src")}})),
        "video" => out.push(json!({"type": "video", "data": {"file": attr("src")}})),
        "file" => out.push(json!({"type": "file", "data": {"file": attr("src")}})),
        "reply" | "quote" => out.push(json!({"type": "reply", "data": {"id": attr("id")}})),
        // `<br/>` 是换行。
        "br" => out.push(json!({"type": "text", "data": {"text": "\n"}})),
        "face" => out.push(json!({"type": "face", "data": {"id": attr("id")}})),
        // `<sharp .../>`（@频道机器人）、`<author .../>`、`<button .../>` 属于元数据，
        // OneBot 无对应段，直接跳过但不打断正文。
        "sharp" | "author" | "button" | "channel" => {}
        other => {
            warn!(element = other, "satori: unknown element degraded to text");
            out.push(json!({"type": "text", "data": {"text": format!("[{other}]")}}));
        }
    }
    for child in &element.children {
        push_segments(child, out);
    }
}

/// 段数组 → CQ 码字符串。
pub fn segments_to_cq(segments: &[Value]) -> String {
    let mut out = String::new();
    for segment in segments {
        let segment_type = segment.get("type").and_then(Value::as_str).unwrap_or_default();
        let data = segment.get("data").and_then(Value::as_object);
        if segment_type == "text" {
            let text = data.and_then(|d| d.get("text")).map(js_string).unwrap_or_default();
            out.push_str(&escape_cq(&text));
            continue;
        }
        if segment_type.is_empty() {
            continue;
        }
        out.push_str("[CQ:");
        out.push_str(segment_type);
        if let Some(data) = data {
            let mut pairs: BTreeMap<String, String> = BTreeMap::new();
            for (key, value) in data {
                pairs.insert(key.clone(), js_string(value));
            }
            for (key, value) in pairs {
                out.push(',');
                out.push_str(&key);
                out.push('=');
                out.push_str(&escape_cq(&value));
            }
        }
        out.push(']');
    }
    out
}

/// CQ 码固定转义表。
fn escape_cq(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for ch in source.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '[' => out.push_str("&#91;"),
            ']' => out.push_str("&#93;"),
            ',' => out.push_str("&#44;"),
            other => out.push(other),
        }
    }
    out
}

fn unescape_cq(source: &str) -> String {
    source
        .replace("&#91;", "[")
        .replace("&#93;", "]")
        .replace("&#44;", ",")
        .replace("&amp;", "&")
}

/// CQ 码字符串 → 段数组（与 [`segments_to_cq`] 互逆，遇到畸形片段按正文处理）。
pub fn cq_to_segments(source: &str) -> Vec<Value> {
    let mut segments = Vec::new();
    let mut text = String::new();
    let chars: Vec<char> = source.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        if let Some((next, segment)) = parse_cq_at(&chars, index) {
            if !text.is_empty() {
                segments.push(json!({"type": "text", "data": {"text": unescape_cq(&text)}}));
                text.clear();
            }
            segments.push(segment);
            index = next;
            continue;
        }
        text.push(chars[index]);
        index += 1;
    }
    if !text.is_empty() {
        segments.push(json!({"type": "text", "data": {"text": unescape_cq(&text)}}));
    }
    segments
}

/// 尝试在 `index` 处解析一个 `[CQ:type,key=value]`，返回 `(下一位置, 段)`。
fn parse_cq_at(chars: &[char], index: usize) -> Option<(usize, Value)> {
    if chars.get(index) != Some(&'[') {
        return None;
    }
    let prefix: String = chars[index..(index + 4).min(chars.len())].iter().collect();
    if prefix != "[CQ:" {
        return None;
    }
    let end = (index..chars.len()).find(|&i| chars[i] == ']')?;
    let body: String = chars[index + 4..end].iter().collect();
    let (segment_type, data) = parse_cq_body(&body)?;
    Some((end + 1, json!({"type": segment_type, "data": data})))
}

fn parse_cq_body(body: &str) -> Option<(String, Value)> {
    let mut parts = body.split(',');
    let segment_type = parts.next()?.trim().to_string();
    if segment_type.is_empty() {
        return None;
    }
    let mut data = Map::new();
    for part in parts {
        let (key, value) = part.split_once('=')?;
        data.insert(key.trim().to_string(), json!(unescape_cq(value)));
    }
    Some((segment_type, Value::Object(data)))
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

fn pick<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    obj.get(key).and_then(Value::as_object)
}

pub(super) fn channel_type_number(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse::<i64>().ok()))
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 把任意 JSON 标量按 JS 的 `'' + value` 语义转成字符串。
pub fn js_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(flag) => flag.to_string(),
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

fn id_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| number.as_u64().map(|u| u as i64)),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                None
            } else {
                Some(text.parse::<i64>().unwrap_or_else(|_| id_from_str(text)))
            }
        }
        _ => None,
    }
}

/// 字符串 ID → i64。纯数字原样返回，其余用 63 位 FNV-1a 折叠（恒为正）。
pub fn id_from_str(source: &str) -> i64 {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return 0;
    }
    if let Ok(number) = trimmed.parse::<i64>() {
        return number;
    }
    if let Ok(number) = trimmed.parse::<u64>() {
        return number as i64;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in trimmed.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash & 0x7fff_ffff_ffff_ffff) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn satori_message_event() -> Value {
        json!({
            "sn": 12,
            "type": "message-created",
            "platform": "qq",
            "self_id": "10001",
            "timestamp": 1_700_000_123_456_i64,
            "login": {"sn": 1, "adapter": "qq", "status": 1, "features": [], "user": {"id": "10001"}},
            "channel": {"id": "7788", "type": 0, "name": "测试群"},
            "guild": {"id": "7788", "name": "测试群"},
            "user": {"id": "42", "name": "阿喵", "nick": "喵"},
            "member": {"nick": "群名片", "roles": [{"id": "admin", "name": "Admin"}]},
            "message": {
                "id": "abc-1",
                "content": "看这个<at id=\"10001\"/>",
                "channel": {"id": "7788", "type": 0},
                "user": {"id": "42", "name": "阿喵"},
                "timestamp": 1_700_000_123_456_i64
            }
        })
    }

    #[test]
    fn message_created_alias_is_handled() {
        let event = translate_event(&satori_message_event(), 10001).expect("event");
        assert_eq!(event["post_type"], "message");
        assert_eq!(event["message_type"], "group");
        assert_eq!(event["sub_type"], "normal");
        assert_eq!(event["group_id"], 7788);
        assert_eq!(event["user_id"], 42);
        assert_eq!(event["self_id"], 10001);
        // 毫秒 → 秒
        assert_eq!(event["time"], 1_700_000_123_i64);
        assert_eq!(event["sender"]["nickname"], "阿喵");
        assert_eq!(event["sender"]["card"], "群名片");
        assert_eq!(event["sender"]["role"], "admin");
        assert_eq!(event["_protocol"], "satori");
        assert_eq!(event["_native"]["type"], "message-created");
        // 非数字 message id 用稳定哈希，同时保留原文
        assert_eq!(event["message_id_str"], "abc-1");
        assert_ne!(event["message_id"], 0);
        assert_eq!(event["message"][0]["type"], "text");
        assert_eq!(event["message"][1]["type"], "at");
        assert_eq!(event["raw_message"], "看这个[CQ:at,qq=10001]");
    }

    #[test]
    fn legacy_message_type_is_accepted_too() {
        // 别名表改写前的老适配器可能仍发 `message`。
        let mut raw = satori_message_event();
        raw["type"] = json!("message");
        let event = translate_event(&raw, 10001).expect("event");
        assert_eq!(event["post_type"], "message");
    }

    #[test]
    fn elements_take_priority_over_content() {
        let mut raw = satori_message_event();
        raw["message"]["content"] = json!("ignored");
        raw["message"]["elements"] = json!([
            {"type": "text", "attrs": {"content": "hi "}},
            {"type": "img", "attrs": {"src": "https://a/b.png"}}
        ]);
        let event = translate_event(&raw, 10001).expect("event");
        assert_eq!(event["message"][0]["data"]["text"], "hi ");
        assert_eq!(event["message"][1]["type"], "image");
        assert_eq!(event["message"][1]["data"]["file"], "https://a/b.png");
        assert_eq!(event["raw_message"], "hi [CQ:image,file=https://a/b.png]");
    }

    #[test]
    fn direct_channel_becomes_private() {
        let mut raw = satori_message_event();
        raw["channel"] = json!({"id": "42", "type": 1});
        raw["message"]["channel"] = json!({"id": "42", "type": 1});
        let event = translate_event(&raw, 10001).expect("event");
        assert_eq!(event["message_type"], "private");
        assert_eq!(event["sub_type"], "friend");
        assert_eq!(event["user_id"], 42);
        assert!(event.get("group_id").is_none());
    }

    #[test]
    fn message_deleted_becomes_recall_notice() {
        let raw = json!({
            "type": "message-deleted",
            "self_id": "10001",
            "timestamp": 1_700_000_000_000_i64,
            "channel": {"id": "7788", "type": 0},
            "message": {"id": "999"},
            "operator": {"id": "42"},
            "user": {"id": "42"}
        });
        let event = translate_event(&raw, 10001).expect("event");
        assert_eq!(event["post_type"], "notice");
        assert_eq!(event["notice_type"], "message_recall");
        assert_eq!(event["group_id"], 7788);
        assert_eq!(event["message_id"], 999);
        assert_eq!(event["operator_id"], 42);
        assert_eq!(event["user_id"], 42);
        assert_eq!(event["_native"]["type"], "message-deleted");
    }

    #[test]
    fn reaction_added_becomes_emoji_like_notice() {
        let raw = json!({
            "type": "reaction-added",
            "self_id": "10001",
            "timestamp": 1_700_000_000_000_i64,
            "channel": {"id": "7788", "type": 0},
            "message": {"id": "999"},
            "user": {"id": "42"},
            "emoji": {"id": "128077", "name": "👍"}
        });
        let event = translate_event(&raw, 10001).expect("event");
        assert_eq!(event["notice_type"], "group_msg_emoji_like");
        assert_eq!(event["emoji_id"], "128077");
        assert_eq!(event["message_id"], 999);
        assert_eq!(event["group_id"], 7788);
        assert_eq!(event["likes"][0]["count"], 1);
    }

    #[test]
    fn guild_aliases_are_accepted() {
        for (incoming, expected) in [
            ("guild-removed", "group_decrease"),
            ("guild-deleted", "group_decrease"),
            ("guild-member-removed", "group_decrease"),
            ("guild-member-deleted", "group_decrease"),
            ("guild-member-added", "group_increase"),
            ("guild-added", "group_increase"),
        ] {
            let raw = json!({
                "type": incoming,
                "self_id": "10001",
                "channel": {"id": "7788", "type": 0},
                "user": {"id": "42"}
            });
            let event = translate_event(&raw, 10001).expect("event");
            assert_eq!(event["notice_type"], expected, "for {incoming}");
        }
    }

    #[test]
    fn login_events_become_lifecycle_meta() {
        let raw = json!({"type": "login-added", "self_id": "10001", "login": {"sn": 3, "adapter": "qq", "status": 1, "features": []}});
        let event = translate_event(&raw, 10001).expect("event");
        assert_eq!(event["post_type"], "meta_event");
        assert_eq!(event["meta_event_type"], "lifecycle");
        assert_eq!(event["sub_type"], "connect");
        assert_eq!(event["satori_login"]["sn"], 3);
    }

    #[test]
    fn unknown_event_type_is_kept_not_dropped() {
        let raw = json!({"type": "channel-removed", "self_id": "10001", "channel": {"id": "1", "type": 0}});
        let event = translate_event(&raw, 10001).expect("event");
        assert_eq!(event["post_type"], "meta_event");
        assert_eq!(event["meta_event_type"], "unknown");
        assert_eq!(event["_native"]["type"], "channel-removed");
    }

    #[test]
    fn non_object_payload_is_none() {
        assert!(translate_event(&json!("nope"), 1).is_none());
    }

    #[test]
    fn send_group_msg_translates() {
        let (method, body) = translate_action(
            "send_group_msg",
            &json!({"group_id": 7788, "message": [
                {"type": "text", "data": {"text": "hi "}},
                {"type": "at", "data": {"qq": "42"}}
            ]}),
        )
        .expect("translate");
        assert_eq!(method, "message.create");
        assert_eq!(body["channel_id"], "7788");
        assert_eq!(body["content"], "hi <at id=\"42\"/>");
    }

    #[test]
    fn send_group_msg_accepts_cq_string() {
        let (_, body) = translate_action(
            "send_group_msg",
            &json!({"group_id": "7788", "message": "看[CQ:at,qq=42]"}),
        )
        .expect("translate");
        assert_eq!(body["content"], "看<at id=\"42\"/>");
    }

    #[test]
    fn send_private_msg_uses_user_id_placeholder() {
        let (method, body) = translate_action(
            "send_private_msg",
            &json!({"user_id": 42, "message": "hi"}),
        )
        .expect("translate");
        assert_eq!(method, "message.create");
        assert_eq!(body["user_id"], "42");
        assert!(body.get("channel_id").is_none());
    }

    #[test]
    fn forward_degrades_to_plain_message() {
        let (method, body) = translate_action(
            "send_group_forward_msg",
            &json!({"group_id": 7788, "messages": [
                {"type": "node", "data": {"content": [{"type": "text", "data": {"text": "a"}}]}},
                {"type": "node", "data": {"content": "b"}}
            ]}),
        )
        .expect("translate");
        assert_eq!(method, "message.create");
        assert_eq!(body["content"], "a\nb");
    }

    #[test]
    fn unsupported_actions_error_out() {
        for action in ["set_group_card", "set_group_ban", "no_such_action"] {
            let err = translate_action(action, &json!({"group_id": 1})).expect_err("must fail");
            assert!(err.to_string().contains(action), "unexpected: {err}");
        }
        // 缺参数也要报错而不是发出空 ID 的请求
        assert!(translate_action("send_group_msg", &json!({"message": "x"})).is_err());
        assert!(translate_action("set_msg_emoji_like", &json!({"message_id": 1})).is_ok());
    }

    #[test]
    fn read_actions_translate() {
        let cases = [
            ("get_msg", json!({"message_id": 999}), "message.get"),
            ("delete_msg", json!({"message_id": 999}), "message.delete"),
            ("get_group_info", json!({"group_id": 7788}), "guild.get"),
            ("get_group_list", json!({}), "guild.list"),
            ("get_group_member_info", json!({"group_id": 7788, "user_id": 42}), "guild.member.get"),
            ("get_group_member_list", json!({"group_id": 7788}), "guild.member.list"),
            ("get_stranger_info", json!({"user_id": 42}), "user.get"),
            ("get_login_info", json!({}), "login.get"),
            ("get_friend_list", json!({}), "friend.list"),
            ("set_msg_emoji_like", json!({"message_id": 999, "emoji_id": "128077"}), "reaction.create"),
        ];
        for (action, params, expected) in cases {
            let (method, _) = translate_action(action, &params).expect(action);
            assert_eq!(method, expected, "for {action}");
        }
        let (_, body) = translate_action("get_group_member_info", &json!({"group_id": 7788, "user_id": 42})).unwrap();
        assert_eq!(body["guild_id"], "7788");
        assert_eq!(body["user_id"], "42");
    }

    #[test]
    fn segment_mapping_roundtrip() {
        let segments = json!([
            {"type": "text", "data": {"text": "hi"}},
            {"type": "at", "data": {"qq": "all"}},
            {"type": "image", "data": {"file": "https://a/b.png"}},
            {"type": "reply", "data": {"id": "7"}},
            {"type": "record", "data": {"file": "a.amr"}},
            {"type": "video", "data": {"file": "a.mp4"}},
            {"type": "file", "data": {"file": "a.txt"}},
            {"type": "face", "data": {"id": "14"}}
        ]);
        let (elements, warnings) = segments_to_elements(segments.as_array().unwrap());
        assert_eq!(elements.len(), 8);
        assert!(warnings.iter().any(|w| w.contains("face")));

        // @全体
        assert_eq!(elements[1].r#type, "at");
        assert_eq!(elements[1].attrs.get("type").map(String::as_str), Some("all"));
        // face 降级为文本
        assert_eq!(elements[7].as_text(), Some("[face:14]"));

        let back = elements_to_segments(&elements);
        assert_eq!(back[0]["type"], "text");
        assert_eq!(back[1]["data"]["qq"], "all");
        assert_eq!(back[2]["type"], "image");
        assert_eq!(back[3]["type"], "reply");
        assert_eq!(back[4]["type"], "record");
        assert_eq!(back[5]["type"], "video");
        assert_eq!(back[6]["type"], "file");
    }

    #[test]
    fn forward_segment_is_dropped_with_warning() {
        let (elements, warnings) =
            segments_to_elements(json!([{"type": "node", "data": {"content": "x"}}]).as_array().unwrap());
        assert!(elements.is_empty());
        assert!(warnings.iter().any(|w| w.contains("forward")));
    }

    #[test]
    fn cq_code_is_synthesized_and_reparsed() {
        let segments = json!([
            {"type": "text", "data": {"text": "a,b[c]&d"}},
            {"type": "at", "data": {"qq": "42"}},
            {"type": "image", "data": {"file": "https://x/y.png"}}
        ]);
        let cq = segments_to_cq(segments.as_array().unwrap());
        assert_eq!(cq, "a&#44;b&#91;c&#93;&amp;d[CQ:at,qq=42][CQ:image,file=https://x/y.png]");
        let back = cq_to_segments(&cq);
        assert_eq!(back[0]["data"]["text"], "a,b[c]&d");
        assert_eq!(back[1]["data"]["qq"], "42");
        assert_eq!(back[2]["type"], "image");
    }

    #[test]
    fn ids_are_stable() {
        assert_eq!(id_from_str("123"), 123);
        assert_eq!(id_from_str(""), 0);
        let hashed = id_from_str("guild-abc");
        assert_eq!(hashed, id_from_str("guild-abc"));
        assert!(hashed > 0);
        assert_ne!(hashed, id_from_str("guild-abd"));
    }
}
