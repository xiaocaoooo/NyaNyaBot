//! Milky ↔ OneBot v11 的双向翻译。
//!
//! 所有函数都是**纯函数**（除日志外无副作用），因此可以脱离网络单独单测。
//!
//! 三条翻译链：
//!
//! - 入站事件：Milky 的 `{"time","self_id","event_type","data"}` → OneBot 形状。
//!   除标准字段外还附加 `_protocol` 与 `_native`（原始事件），作为逃生门。
//! - 出站调用：OneBot action 名 + 参数 → Milky 端点名 + 裸参数 JSON。
//! - 消息段：OneBot 段数组 ↔ Milky 段数组，另有 OneBot 段 → CQ 码字符串。
//!
//! [`segments_to_cq`] 是必需的：AmiaBot 的命令插件直接用正则匹配 CQ 码
//! （如 `\[CQ:at,[^\]]+\]`），`plugin-common` 里还有手写 CQ 解析器，因此
//! `raw_message` 必须是真正合成出来的 CQ 码，不能退化成纯文本。

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

/// Milky 事件 → OneBot v11 形状。无法识别的事件类型返回 `None`。
pub fn translate_event(raw: &Value, self_id: i64) -> Option<Value> {
    let event_type = raw.get("event_type").and_then(Value::as_str)?;
    let data = raw.get("data").cloned().unwrap_or_else(|| json!({}));
    let time = i64_field(raw, "time");
    // 事件里的 self_id 比配置里的 hint 更权威。
    let self_id = raw.get("self_id").and_then(as_i64).unwrap_or(self_id);

    let mut event = match event_type {
        "message_receive" => translate_message(&data, self_id, time)?,
        "bot_offline" => json!({
            "post_type": "meta_event",
            "meta_event_type": "lifecycle",
            "sub_type": "disable",
            "time": time,
            "self_id": self_id,
            "comment": format!("bot offline: {}", str_field(&data, "reason")),
        }),
        "message_recall" => notice_recall(&data, self_id, time),
        "peer_pin_change" => notice_peer_pin(&data, self_id, time),
        "friend_request" => json!({
            "post_type": "request",
            "request_type": "friend",
            "time": time,
            "self_id": self_id,
            "user_id": i64_field(&data, "initiator_id"),
            "group_id": 0,
            "comment": str_field(&data, "comment"),
            "via": str_field(&data, "via"),
            // Milky 没有 OneBot 的 flag，这里用 initiator_uid 充当回执标识。
            "flag": str_field(&data, "initiator_uid"),
        }),
        "group_join_request" => json!({
            "post_type": "request",
            "request_type": "group",
            "sub_type": "add",
            "time": time,
            "self_id": self_id,
            "group_id": i64_field(&data, "group_id"),
            "user_id": i64_field(&data, "initiator_id"),
            "comment": str_field(&data, "comment"),
            "flag": i64_field(&data, "notification_seq").to_string(),
            "is_filtered": bool_field(&data, "is_filtered").unwrap_or(false),
        }),
        "group_invited_join_request" => json!({
            "post_type": "request",
            "request_type": "group",
            "sub_type": "invite",
            "time": time,
            "self_id": self_id,
            "group_id": i64_field(&data, "group_id"),
            "user_id": i64_field(&data, "target_user_id"),
            "invitor_id": i64_field(&data, "initiator_id"),
            "comment": "",
            "flag": i64_field(&data, "notification_seq").to_string(),
        }),
        "group_invitation" => json!({
            "post_type": "request",
            "request_type": "group",
            "sub_type": "invite",
            "time": time,
            "self_id": self_id,
            "group_id": i64_field(&data, "group_id"),
            "user_id": i64_field(&data, "initiator_id"),
            "comment": "",
            "flag": i64_field(&data, "invitation_seq").to_string(),
            "source_group_id": data.get("source_group_id").and_then(as_i64).unwrap_or(0),
        }),
        "friend_nudge" => json!({
            "post_type": "notice",
            "notice_type": "friend_nudge",
            "time": time,
            "self_id": self_id,
            "group_id": 0,
            "user_id": i64_field(&data, "user_id"),
            "is_self_send": bool_field(&data, "is_self_send").unwrap_or(false),
            "is_self_receive": bool_field(&data, "is_self_receive").unwrap_or(false),
            "display_action": str_field(&data, "display_action"),
            "display_suffix": str_field(&data, "display_suffix"),
            "display_action_img_url": str_field(&data, "display_action_img_url"),
        }),
        "friend_file_upload" => json!({
            "post_type": "notice",
            "notice_type": "friend_file_upload",
            "time": time,
            "self_id": self_id,
            "group_id": 0,
            "user_id": i64_field(&data, "user_id"),
            "file": file_payload(&data),
            "is_self": bool_field(&data, "is_self").unwrap_or(false),
        }),
        "group_admin_change" => {
            let is_set = bool_field(&data, "is_set").unwrap_or(false);
            json!({
                "post_type": "notice",
                "notice_type": "group_admin",
                "sub_type": if is_set { "set" } else { "unset" },
                "time": time,
                "self_id": self_id,
                "group_id": i64_field(&data, "group_id"),
                "user_id": i64_field(&data, "user_id"),
                "operator_id": i64_field(&data, "operator_id"),
            })
        }
        "group_essence_message_change" => {
            let is_set = bool_field(&data, "is_set").unwrap_or(false);
            json!({
                "post_type": "notice",
                "notice_type": "group_essence",
                "sub_type": if is_set { "add" } else { "delete" },
                "time": time,
                "self_id": self_id,
                "group_id": i64_field(&data, "group_id"),
                "operator_id": i64_field(&data, "operator_id"),
                "message_id": i64_field(&data, "message_seq"),
                "real_seq": i64_field(&data, "message_seq"),
            })
        }
        "group_member_increase" => {
            let invitor = data.get("invitor_id").and_then(as_i64);
            json!({
                "post_type": "notice",
                "notice_type": "group_increase",
                "sub_type": if invitor.is_some_and(|v| v != 0) { "invite" } else { "approve" },
                "time": time,
                "self_id": self_id,
                "group_id": i64_field(&data, "group_id"),
                "user_id": i64_field(&data, "user_id"),
                "operator_id": data.get("operator_id").and_then(as_i64).unwrap_or(0),
                "invitor_id": invitor.unwrap_or(0),
            })
        }
        "group_member_decrease" => {
            let operator = data.get("operator_id").and_then(as_i64);
            json!({
                "post_type": "notice",
                "notice_type": "group_decrease",
                "sub_type": if operator.is_some_and(|v| v != 0) { "kick" } else { "leave" },
                "time": time,
                "self_id": self_id,
                "group_id": i64_field(&data, "group_id"),
                "user_id": i64_field(&data, "user_id"),
                "operator_id": operator.unwrap_or(0),
            })
        }
        "group_disband" => json!({
            "post_type": "notice",
            "notice_type": "group_disband",
            "time": time,
            "self_id": self_id,
            "group_id": i64_field(&data, "group_id"),
            "user_id": 0,
            "operator_id": i64_field(&data, "operator_id"),
        }),
        "group_name_change" => json!({
            "post_type": "notice",
            "notice_type": "group_name_change",
            "time": time,
            "self_id": self_id,
            "group_id": i64_field(&data, "group_id"),
            "user_id": 0,
            "operator_id": i64_field(&data, "operator_id"),
            "new_group_name": str_field(&data, "new_group_name"),
        }),
        "group_message_reaction" => json!({
            "post_type": "notice",
            "notice_type": "group_msg_emoji_like",
            "time": time,
            "self_id": self_id,
            "group_id": i64_field(&data, "group_id"),
            "user_id": i64_field(&data, "user_id"),
            "message_id": i64_field(&data, "message_seq"),
            "real_seq": i64_field(&data, "message_seq"),
            // OneBot 用 likes 数组承载表情；Milky 一次只给一个表情。
            "likes": [{
                "emoji_id": str_field(&data, "face_id"),
                "count": 1,
            }],
            "reaction_type": str_field(&data, "reaction_type"),
            "is_add": bool_field(&data, "is_add").unwrap_or(true),
        }),
        "group_mute" => {
            let duration = i64_field(&data, "duration");
            json!({
                "post_type": "notice",
                "notice_type": "group_ban",
                "sub_type": if duration > 0 { "ban" } else { "lift_ban" },
                "time": time,
                "self_id": self_id,
                "group_id": i64_field(&data, "group_id"),
                "user_id": i64_field(&data, "user_id"),
                "operator_id": i64_field(&data, "operator_id"),
                "duration": duration,
            })
        }
        "group_whole_mute" => json!({
            "post_type": "notice",
            "notice_type": "group_whole_ban",
            "time": time,
            "self_id": self_id,
            "group_id": i64_field(&data, "group_id"),
            "user_id": 0,
            "operator_id": i64_field(&data, "operator_id"),
            "is_mute": bool_field(&data, "is_mute").unwrap_or(false),
        }),
        "group_nudge" => json!({
            "post_type": "notice",
            "notice_type": "group_nudge",
            "time": time,
            "self_id": self_id,
            "group_id": i64_field(&data, "group_id"),
            "user_id": i64_field(&data, "sender_id"),
            "target_id": i64_field(&data, "receiver_id"),
            "display_action": str_field(&data, "display_action"),
            "display_suffix": str_field(&data, "display_suffix"),
            "display_action_img_url": str_field(&data, "display_action_img_url"),
        }),
        "group_file_upload" => json!({
            "post_type": "notice",
            "notice_type": "group_upload",
            "time": time,
            "self_id": self_id,
            "group_id": i64_field(&data, "group_id"),
            "user_id": i64_field(&data, "user_id"),
            "file": file_payload(&data),
        }),
        _ => return None,
    };

    if let Some(obj) = event.as_object_mut() {
        obj.insert("_protocol".to_string(), Value::String("milky".to_string()));
        obj.insert("_native".to_string(), raw.clone());
    }
    Some(event)
}

/// `message_receive` 的翻译。`IncomingMessage` 是**平铺**结构，没有 `data` 包裹。
fn translate_message(data: &Value, self_id: i64, time: i64) -> Option<Value> {
    let scene = str_field(data, "message_scene");
    let peer_id = i64_field(data, "peer_id");
    let sender_id = i64_field(data, "sender_id");
    let message_seq = i64_field(data, "message_seq");
    let segments: Vec<Value> = data
        .get("segments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let message = segments_from_milky(&segments);
    let raw_message = segments_to_cq(&message);
    // 事件自带的 time 与消息时间基本一致，事件缺 time 时回落到消息时间。
    let time = if time != 0 {
        time
    } else {
        i64_field(data, "time")
    };

    let (message_type, sub_type, group_id, sender) = match scene.as_str() {
        "group" => {
            let member = data
                .get("group_member")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let role = {
                let role = str_field(&member, "role");
                if role.is_empty() {
                    "member".to_string()
                } else {
                    role
                }
            };
            (
                "group",
                "normal",
                peer_id,
                json!({
                    "user_id": sender_id,
                    "nickname": str_field(&member, "nickname"),
                    "card": str_field(&member, "card"),
                    "role": role,
                }),
            )
        }
        "temp" => {
            // 临时会话来自某个群；OneBot 的 temp 消息把来源群放在 group_id。
            let group_id = data
                .get("group")
                .map(|g| i64_field(g, "group_id"))
                .unwrap_or(0);
            (
                "private",
                "group",
                group_id,
                // Milky 的 temp 消息不带发送者资料，昵称只能留空。
                json!({
                    "user_id": sender_id,
                    "nickname": "",
                    "card": "",
                    "role": "",
                }),
            )
        }
        // "friend" 以及未知场景都按私聊处理，避免丢消息。
        _ => {
            let friend = data.get("friend").cloned().unwrap_or_else(|| json!({}));
            (
                "private",
                "friend",
                0,
                json!({
                    "user_id": sender_id,
                    "nickname": str_field(&friend, "nickname"),
                    // OneBot 的私聊 sender 没有群名片，留空更贴近原语义。
                    "card": "",
                    "role": "",
                }),
            )
        }
    };

    Some(json!({
        "post_type": "message",
        "message_type": message_type,
        "sub_type": sub_type,
        "time": time,
        "self_id": self_id,
        "user_id": sender_id,
        "group_id": group_id,
        "message_id": message_seq,
        // 宿主的去重与 message_id 回填都读 `real_seq`，必须给。
        "real_seq": message_seq,
        "message": message,
        "raw_message": raw_message,
        "sender": sender,
    }))
}

fn notice_recall(data: &Value, self_id: i64, time: i64) -> Value {
    let scene = str_field(data, "message_scene");
    let is_group = scene == "group";
    json!({
        "post_type": "notice",
        "notice_type": if is_group { "group_recall" } else { "friend_recall" },
        "time": time,
        "self_id": self_id,
        "group_id": if is_group { i64_field(data, "peer_id") } else { 0 },
        // OneBot 的 recall 里 user_id 是被撤回消息的发送者。
        "user_id": i64_field(data, "sender_id"),
        "operator_id": i64_field(data, "operator_id"),
        "message_id": i64_field(data, "message_seq"),
        "real_seq": i64_field(data, "message_seq"),
        "display_suffix": str_field(data, "display_suffix"),
    })
}

fn notice_peer_pin(data: &Value, self_id: i64, time: i64) -> Value {
    let scene = str_field(data, "message_scene");
    let peer_id = i64_field(data, "peer_id");
    let is_group = scene == "group";
    json!({
        "post_type": "notice",
        "notice_type": "peer_pin_change",
        "time": time,
        "self_id": self_id,
        "group_id": if is_group { peer_id } else { 0 },
        "user_id": if is_group { 0 } else { peer_id },
        "peer_id": peer_id,
        "message_scene": scene,
        "is_pinned": bool_field(data, "is_pinned").unwrap_or(false),
    })
}

/// 入站段：Milky segments → OneBot 段数组。
pub fn segments_from_milky(segments: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        let ty = seg.get("type").and_then(Value::as_str).unwrap_or_default();
        let data = seg.get("data").cloned().unwrap_or_else(|| json!({}));
        let converted = match ty {
            "text" => json!({"type": "text", "data": {"text": str_field(&data, "text")}}),
            "mention" => json!({
                "type": "at",
                "data": {"qq": i64_field(&data, "user_id").to_string(), "name": str_field(&data, "name")},
            }),
            "mention_all" => json!({"type": "at", "data": {"qq": "all"}}),
            "face" => json!({
                "type": "face",
                "data": {
                    "id": str_field(&data, "face_id"),
                    "raw": {"is_large": bool_field(&data, "is_large").unwrap_or(false)},
                },
            }),
            "reply" => json!({
                "type": "reply",
                "data": {
                    "id": i64_field(&data, "message_seq").to_string(),
                    "sender_id": i64_field(&data, "sender_id"),
                    "time": i64_field(&data, "time"),
                },
            }),
            "image" => media_from_milky("image", &data),
            "record" => media_from_milky("record", &data),
            "video" => media_from_milky("video", &data),
            "file" => json!({
                "type": "file",
                "data": {
                    "file": str_field(&data, "file_id"),
                    "name": str_field(&data, "file_name"),
                    "file_size": i64_field(&data, "file_size"),
                    "file_hash": str_field(&data, "file_hash"),
                },
            }),
            "forward" => json!({
                "type": "forward",
                "data": {
                    "id": str_field(&data, "forward_id"),
                    "title": str_field(&data, "title"),
                    "summary": str_field(&data, "summary"),
                    "preview": data.get("preview").cloned().unwrap_or_else(|| json!([])),
                },
            }),
            "light_app" => json!({
                "type": "json",
                "data": {"data": str_field(&data, "json_payload"), "app": str_field(&data, "app_name")},
            }),
            "xml" => json!({
                "type": "xml",
                "data": {"data": str_field(&data, "xml_payload"), "service_id": i64_field(&data, "service_id")},
            }),
            "markdown" => json!({"type": "text", "data": {"text": str_field(&data, "content")}}),
            // OneBot 没有市场表情段，用图片承载（Milky 给了 url）。
            "market_face" => json!({
                "type": "image",
                "data": {
                    "file": str_field(&data, "url"),
                    "url": str_field(&data, "url"),
                    "summary": str_field(&data, "summary"),
                },
            }),
            other => json!({
                "type": "text",
                "data": {"text": format!("[milky:{other}]")},
            }),
        };
        out.push(converted);
    }
    out
}

/// 入站富媒体段：`resource_id` 是稳定标识，`temp_url` 方便直接下载。
fn media_from_milky(onebot_type: &str, data: &Value) -> Value {
    let url = str_field(data, "temp_url");
    let resource_id = str_field(data, "resource_id");
    let mut payload = Map::new();
    let file = if url.is_empty() {
        resource_id.clone()
    } else {
        url.clone()
    };
    payload.insert("file".to_string(), Value::String(file));
    if !url.is_empty() {
        payload.insert("url".to_string(), Value::String(url));
    }
    if !resource_id.is_empty() {
        payload.insert("resource_id".to_string(), Value::String(resource_id));
    }
    for key in ["width", "height", "duration"] {
        let value = i64_field(data, key);
        if value != 0 {
            payload.insert(key.to_string(), json!(value));
        }
    }
    json!({"type": onebot_type, "data": Value::Object(payload)})
}

/// 出站段：OneBot 段数组 → Milky segments。第二项是降级警告（供调用方记日志）。
pub fn segments_to_milky(segments: &[Value]) -> (Vec<Value>, Vec<String>) {
    let mut out = Vec::with_capacity(segments.len());
    let mut warnings = Vec::new();

    for (idx, seg) in segments.iter().enumerate() {
        let ty = seg.get("type").and_then(Value::as_str).unwrap_or_default();
        let data = seg.get("data").cloned().unwrap_or_else(|| json!({}));
        match ty {
            "text" => out.push(json!({
                "type": "text",
                "data": {"text": str_field(&data, "text")},
            })),
            "at" => {
                let qq = param_string(&data, "qq");
                if qq == "all" {
                    out.push(json!({"type": "mention_all", "data": {}}));
                } else if let Ok(user_id) = qq.trim().parse::<i64>() {
                    out.push(json!({"type": "mention", "data": {"user_id": user_id}}));
                } else {
                    warnings.push(format!(
                        "segment #{idx}: at qq '{qq}' is not a numeric id, degraded to text"
                    ));
                    out.push(json!({"type": "text", "data": {"text": format!("@{qq}")}}));
                }
            }
            "image" => {
                if let Some(uri) = media_uri(&data, idx, &mut warnings) {
                    let mut payload = Map::new();
                    payload.insert("uri".to_string(), Value::String(uri));
                    let sub_type = str_field(&data, "sub_type");
                    if !sub_type.is_empty() {
                        payload.insert("sub_type".to_string(), Value::String(sub_type));
                    }
                    let summary = str_field(&data, "summary");
                    if !summary.is_empty() {
                        payload.insert("summary".to_string(), Value::String(summary));
                    }
                    out.push(json!({"type": "image", "data": Value::Object(payload)}));
                }
            }
            "record" => {
                if let Some(uri) = media_uri(&data, idx, &mut warnings) {
                    out.push(json!({"type": "record", "data": {"uri": uri}}));
                }
            }
            "video" => {
                if let Some(uri) = media_uri(&data, idx, &mut warnings) {
                    let mut payload = Map::new();
                    payload.insert("uri".to_string(), Value::String(uri));
                    let thumb = str_field(&data, "thumb_uri");
                    if !thumb.is_empty() {
                        payload.insert("thumb_uri".to_string(), Value::String(thumb));
                    }
                    out.push(json!({"type": "video", "data": Value::Object(payload)}));
                }
            }
            // Milky 的出站段没有 file 变体：发送文件必须走 upload_* 接口。
            "file" => {
                let name = {
                    let name = str_field(&data, "name");
                    if name.is_empty() {
                        str_field(&data, "file")
                    } else {
                        name
                    }
                };
                warnings.push(format!(
                    "segment #{idx}: OneBot 'file' segment cannot be sent inline via Milky, \
                     use upload_group_file/upload_private_file instead; degraded to text"
                ));
                out.push(json!({"type": "text", "data": {"text": format!("[file: {name}]")}}));
            }
            "reply" => {
                let id = param_string(&data, "id");
                match id.trim().parse::<i64>() {
                    Ok(message_seq) => out.push(json!({
                        "type": "reply",
                        "data": {"message_seq": message_seq},
                    })),
                    Err(_) => warnings.push(format!(
                        "segment #{idx}: reply id '{id}' is not a message sequence, dropped"
                    )),
                }
            }
            "face" => out.push(json!({
                "type": "face",
                "data": {
                    "face_id": param_string(&data, "id"),
                    "is_large": bool_field(&data, "is_large").unwrap_or(false),
                },
            })),
            "forward" => match build_forward(&data, idx, &mut warnings) {
                Some(forward) => out.push(json!({"type": "forward", "data": forward})),
                None => warnings.push(format!(
                    "segment #{idx}: OneBot 'forward' segment without messages cannot be sent, dropped"
                )),
            },
            "json" => {
                warnings.push(format!(
                    "segment #{idx}: OneBot 'json' segment is sent as Milky light_app (lossy)"
                ));
                out.push(json!({
                    "type": "light_app",
                    "data": {"json_payload": str_field(&data, "data")},
                }));
            }
            "xml" => {
                warnings.push(format!(
                    "segment #{idx}: OneBot 'xml' segment is sent as Milky light_app (lossy, \
                     payload is not a json document)"
                ));
                out.push(json!({
                    "type": "light_app",
                    "data": {"json_payload": str_field(&data, "data")},
                }));
            }
            other => warnings.push(format!(
                "segment #{idx}: OneBot segment '{other}' has no Milky equivalent, dropped"
            )),
        }
    }

    (out, warnings)
}

/// OneBot 段数组 → CQ 码字符串。
///
/// `text` 段按 CQ 文本规则转义，其余段统一拼成 `[CQ:type,k=v,...]`。字段顺序
/// 取决于 `serde_json::Map`（默认 BTreeMap，即字典序），对消费方无影响。
pub fn segments_to_cq(segments: &[Value]) -> String {
    let mut out = String::new();
    for seg in segments {
        let ty = seg.get("type").and_then(Value::as_str).unwrap_or_default();
        if ty.is_empty() {
            continue;
        }
        if ty == "text" {
            let text = seg
                .get("data")
                .and_then(|data| data.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            out.push_str(&cq_escape(text));
            continue;
        }
        out.push_str("[CQ:");
        out.push_str(ty);
        if let Some(data) = seg.get("data").and_then(Value::as_object) {
            for (key, value) in data {
                let text = cq_value_string(value);
                if text.is_empty() {
                    continue;
                }
                out.push(',');
                out.push_str(key);
                out.push('=');
                out.push_str(&cq_escape(&text));
            }
        }
        out.push(']');
    }
    out
}

/// CQ 码转义：`&`、`[`、`]`、`,`。
fn cq_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '[' => out.push_str("&#91;"),
            ']' => out.push_str("&#93;"),
            ',' => out.push_str("&#44;"),
            _ => out.push(ch),
        }
    }
    out
}

fn cq_value_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

/// OneBot action + 参数 → (Milky 端点名, Milky 裸参数 JSON)。
pub fn translate_action(action: &str, params: &Value) -> Result<(String, Value)> {
    let action = action.trim();
    let translated = match action {
        // ---- 消息 ----
        "send_group_msg" => (
            "send_group_message",
            json!({
                "group_id": i64_field(params, "group_id"),
                "message": milky_segments(params.get("message")),
            }),
        ),
        "send_private_msg" => (
            "send_private_message",
            json!({
                "user_id": i64_field(params, "user_id"),
                "message": milky_segments(params.get("message")),
            }),
        ),
        // OneBot 的通用发送入口：按 message_type（缺失时按 group_id）分派到
        // Milky 的两个独立端点，Milky 本身没有 send_message。
        "send_msg" => {
            let message_type = str_field(params, "message_type");
            let is_group = if message_type.is_empty() {
                i64_field(params, "group_id") > 0
            } else {
                message_type == "group"
            };
            if is_group {
                (
                    "send_group_message",
                    json!({
                        "group_id": i64_field(params, "group_id"),
                        "message": milky_segments(params.get("message")),
                    }),
                )
            } else {
                (
                    "send_private_message",
                    json!({
                        "user_id": i64_field(params, "user_id"),
                        "message": milky_segments(params.get("message")),
                    }),
                )
            }
        }
        "send_group_forward_msg" => (
            "send_group_message",
            json!({
                "group_id": i64_field(params, "group_id"),
                "message": forward_segments(params),
            }),
        ),
        "send_private_forward_msg" => (
            "send_private_message",
            json!({
                "user_id": i64_field(params, "user_id"),
                "message": forward_segments(params),
            }),
        ),
        // Milky 的 get_message 需要 (message_scene, peer_id, message_seq)，而 OneBot
        // 只给 message_id，因此必须借助参数里的群号/好友号定位。
        "get_msg" => {
            let (scene, peer_id) = peer_from_params(params)?;
            (
                "get_message",
                json!({
                    "message_scene": scene,
                    "peer_id": peer_id,
                    "message_seq": i64_field(params, "message_id"),
                }),
            )
        }
        "get_forward_msg" => {
            let forward_id = {
                let id = param_string(params, "id");
                if id.is_empty() {
                    param_string(params, "forward_id")
                } else {
                    id
                }
            };
            ("get_forwarded_messages", json!({"forward_id": forward_id}))
        }
        "delete_msg" => {
            let group_id = i64_field(params, "group_id");
            let message_seq = i64_field(params, "message_id");
            if group_id != 0 {
                (
                    "recall_group_message",
                    json!({"group_id": group_id, "message_seq": message_seq}),
                )
            } else {
                (
                    "recall_private_message",
                    json!({
                        "user_id": i64_field(params, "user_id"),
                        "message_seq": message_seq,
                    }),
                )
            }
        }
        // ---- 系统 ----
        "get_login_info" => ("get_login_info", json!({})),
        "get_group_list" => ("get_group_list", json!({})),
        "get_group_info" => (
            "get_group_info",
            json!({"group_id": i64_field(params, "group_id")}),
        ),
        "get_group_member_list" => (
            "get_group_member_list",
            json!({"group_id": i64_field(params, "group_id")}),
        ),
        "get_group_member_info" => (
            "get_group_member_info",
            json!({
                "group_id": i64_field(params, "group_id"),
                "user_id": i64_field(params, "user_id"),
            }),
        ),
        "get_stranger_info" => (
            "get_user_profile",
            json!({"user_id": i64_field(params, "user_id")}),
        ),
        // ---- 群管理 ----
        "set_group_card" => (
            "set_group_member_card",
            json!({
                "group_id": i64_field(params, "group_id"),
                "user_id": i64_field(params, "user_id"),
                "card": param_string(params, "card"),
            }),
        ),
        "set_group_ban" => (
            "set_group_member_mute",
            json!({
                "group_id": i64_field(params, "group_id"),
                "user_id": i64_field(params, "user_id"),
                "duration": i64_field(params, "duration"),
            }),
        ),
        "set_group_whole_ban" => (
            "set_group_whole_mute",
            json!({
                "group_id": i64_field(params, "group_id"),
                "is_mute": bool_field(params, "enable").unwrap_or(true),
            }),
        ),
        "set_group_special_title" => (
            "set_group_member_special_title",
            json!({
                "group_id": i64_field(params, "group_id"),
                "user_id": i64_field(params, "user_id"),
                "special_title": param_string(params, "special_title"),
            }),
        ),
        "set_group_kick" => (
            "kick_group_member",
            json!({
                "group_id": i64_field(params, "group_id"),
                "user_id": i64_field(params, "user_id"),
                "reject_add_request": bool_field(params, "reject_add_request").unwrap_or(false),
            }),
        ),
        // ---- 表情回应 ----
        "set_msg_emoji_like" => {
            let reaction = {
                let id = param_string(params, "emoji_id");
                if id.is_empty() {
                    param_string(params, "code")
                } else {
                    id
                }
            };
            (
                "send_group_message_reaction",
                json!({
                    "group_id": i64_field(params, "group_id"),
                    "message_seq": i64_field(params, "message_id"),
                    "reaction": reaction,
                    "is_add": bool_field(params, "set").unwrap_or(true),
                }),
            )
        }
        // ---- 文件 ----
        "upload_group_file" => {
            let uri = media_uri(params, 0, &mut Vec::new()).unwrap_or_default();
            let name = {
                let name = param_string(params, "name");
                if name.is_empty() {
                    base_name(&uri)
                } else {
                    name
                }
            };
            (
                "upload_group_file",
                json!({
                    "group_id": i64_field(params, "group_id"),
                    "file_uri": uri,
                    "file_name": name,
                }),
            )
        }
        other => bail!("unsupported action '{other}' on milky"),
    };

    Ok((translated.0.to_string(), translated.1))
}

/// OneBot 的 `message` 参数（段数组或纯文本）→ Milky 段数组。
fn milky_segments(message: Option<&Value>) -> Vec<Value> {
    match message {
        Some(Value::Array(segments)) => segments_to_milky(segments).0,
        Some(Value::String(text)) => {
            if text.contains("[CQ:") {
                // 字符串形式的 CQ 码不做解析：按纯文本发送，避免把 CQ 语法当内容丢失。
                tracing::debug!("milky: string message contains CQ codes, treated as plain text");
            }
            segments_to_milky(&[json!({"type": "text", "data": {"text": text}})]).0
        }
        _ => Vec::new(),
    }
}

/// `send_*_forward_msg` 的 `messages` → 只含一个 forward 段的数组。
fn forward_segments(params: &Value) -> Vec<Value> {
    let mut warnings = Vec::new();
    let data = json!({
        "messages": params.get("messages").cloned().unwrap_or_else(|| json!([])),
    });
    match build_forward(&data, 0, &mut warnings) {
        Some(forward) => {
            for warning in warnings {
                tracing::debug!(%warning, "milky forward translation warning");
            }
            vec![json!({"type": "forward", "data": forward})]
        }
        None => Vec::new(),
    }
}

/// OneBot `node` 数组 → Milky `forward.messages`。
fn build_forward(data: &Value, idx: usize, warnings: &mut Vec<String>) -> Option<Value> {
    let nodes = data.get("messages").and_then(Value::as_array)?;
    let mut messages = Vec::with_capacity(nodes.len());
    for node in nodes {
        let node_data = node.get("data").unwrap_or(node);
        let user_id = i64_field(node_data, "user_id");
        let sender_name = {
            let name = str_field(node_data, "nickname");
            if name.is_empty() {
                str_field(node_data, "name")
            } else {
                name
            }
        };
        let segments: Vec<Value> = match node_data.get("content") {
            Some(Value::Array(segments)) => segments.clone(),
            Some(Value::String(text)) => {
                vec![json!({"type": "text", "data": {"text": text}})]
            }
            _ => Vec::new(),
        };
        let (milky, inner) = segments_to_milky(&segments);
        for warning in inner {
            warnings.push(format!("forward node #{idx}: {warning}"));
        }
        messages.push(json!({
            "user_id": user_id,
            "sender_name": if sender_name.is_empty() { user_id.to_string() } else { sender_name },
            "segments": milky,
        }));
    }
    if messages.is_empty() {
        return None;
    }
    Some(json!({"messages": messages}))
}

/// 从 OneBot 参数里推断 Milky 的 `(message_scene, peer_id)`。
fn peer_from_params(params: &Value) -> Result<(&'static str, i64)> {
    let group_id = i64_field(params, "group_id");
    if group_id != 0 {
        return Ok(("group", group_id));
    }
    let user_id = i64_field(params, "user_id");
    if user_id != 0 {
        return Ok(("friend", user_id));
    }
    let message_type = str_field(params, "message_type");
    bail!(
        "cannot resolve milky peer: neither group_id nor user_id is set (message_type='{message_type}')"
    )
}

/// 从 OneBot 富媒体段取 URI，并按 Milky 要求规范成 `file://`/`http(s)://`/`base64://`。
fn media_uri(data: &Value, idx: usize, warnings: &mut Vec<String>) -> Option<String> {
    let url = str_field(data, "url");
    let file = str_field(data, "file");
    // url 是现成 URI 时优先用它；否则退回 file 路径；两者都没有时仍用 url
    // （空字符串走下面的丢弃分支，相对路径会被 normalize_uri 补成 file://）。
    let raw = if is_uri(&url) || file.is_empty() {
        url
    } else {
        file
    };
    if raw.is_empty() {
        warnings.push(format!(
            "segment #{idx}: media segment has neither file nor url, dropped"
        ));
        return None;
    }
    Some(normalize_uri(&raw, idx, warnings))
}

fn is_uri(raw: &str) -> bool {
    ["file://", "http://", "https://", "base64://"]
        .iter()
        .any(|scheme| raw.starts_with(scheme))
}

fn normalize_uri(raw: &str, idx: usize, warnings: &mut Vec<String>) -> String {
    if is_uri(raw) {
        return raw.to_string();
    }
    if raw.starts_with('/') {
        // 绝对路径直接当作本地文件。
        return format!("file://{raw}");
    }
    warnings.push(format!(
        "segment #{idx}: media '{raw}' is neither a uri nor an absolute path, \
         treated as a local file path"
    ));
    format!("file://{raw}")
}

fn file_payload(data: &Value) -> Value {
    json!({
        "id": str_field(data, "file_id"),
        "name": str_field(data, "file_name"),
        "size": i64_field(data, "file_size"),
        "hash": str_field(data, "file_hash"),
    })
}

fn base_name(uri: &str) -> String {
    let trimmed = uri.trim_end_matches('/');
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

fn str_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn i64_field(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(as_i64).unwrap_or(0)
}

/// 参数既可能是数字也可能是字符串（OneBot 生态里两者都很常见）。
fn param_string(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn bool_field(value: &Value, key: &str) -> Option<bool> {
    match value.get(key)? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(n.as_i64().unwrap_or(0) != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn as_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group_message_event() -> Value {
        json!({
            "time": 1_700_000_000i64,
            "self_id": 10_000i64,
            "event_type": "message_receive",
            "data": {
                "message_scene": "group",
                "peer_id": 123_456i64,
                "message_seq": 777i64,
                "sender_id": 999i64,
                "time": 1_700_000_000i64,
                "segments": [
                    {"type": "reply", "data": {"message_seq": 700i64, "sender_id": 555i64, "time": 1_699_999_000i64, "segments": []}},
                    {"type": "mention", "data": {"user_id": 10_000i64, "name": "bot"}},
                    {"type": "text", "data": {"text": " 你好"}},
                    {"type": "image", "data": {"resource_id": "res1", "temp_url": "https://cdn/x.png", "width": 100, "height": 50, "summary": "[图片]", "sub_type": "normal"}}
                ],
                "group": {"group_id": 123_456i64, "group_name": "测试群"},
                "group_member": {
                    "user_id": 999i64,
                    "nickname": "小明",
                    "card": "小明明",
                    "role": "admin",
                    "group_id": 123_456i64
                }
            }
        })
    }

    #[test]
    fn group_message_event_translated() {
        let event = translate_event(&group_message_event(), 0).expect("translated");
        assert_eq!(event["post_type"], "message");
        assert_eq!(event["message_type"], "group");
        assert_eq!(event["sub_type"], "normal");
        assert_eq!(event["self_id"], json!(10_000));
        assert_eq!(event["group_id"], json!(123_456));
        assert_eq!(event["user_id"], json!(999));
        assert_eq!(event["message_id"], json!(777));
        // 宿主去重读 real_seq
        assert_eq!(event["real_seq"], json!(777));
        assert_eq!(event["sender"]["user_id"], json!(999));
        assert_eq!(event["sender"]["nickname"], "小明");
        assert_eq!(event["sender"]["card"], "小明明");
        assert_eq!(event["sender"]["role"], "admin");
        // 逃生门
        assert_eq!(event["_protocol"], "milky");
        assert_eq!(event["_native"]["event_type"], "message_receive");

        // raw_message 必须真合成出 CQ 码
        let raw_message = event["raw_message"].as_str().expect("raw_message");
        assert!(raw_message.contains("[CQ:reply,id=700"), "{raw_message}");
        assert!(raw_message.contains("[CQ:at,"), "{raw_message}");
        assert!(raw_message.contains("qq=10000"), "{raw_message}");
        assert!(raw_message.contains("[CQ:image,"), "{raw_message}");
        assert!(raw_message.contains(" 你好"), "{raw_message}");

        // message 必须是 OneBot 段数组
        let message = event["message"].as_array().expect("message array");
        assert_eq!(message.len(), 4);
        assert_eq!(message[0]["type"], "reply");
        assert_eq!(message[1]["type"], "at");
        assert_eq!(message[2]["type"], "text");
        assert_eq!(message[3]["type"], "image");
        assert_eq!(message[3]["data"]["url"], "https://cdn/x.png");
    }

    #[test]
    fn private_message_event_translated() {
        let raw = json!({
            "time": 1_700_000_001i64,
            "self_id": 10_000i64,
            "event_type": "message_receive",
            "data": {
                "message_scene": "friend",
                "peer_id": 555i64,
                "message_seq": 12i64,
                "sender_id": 555i64,
                "time": 1_700_000_001i64,
                "segments": [{"type": "text", "data": {"text": "私聊一下"}}],
                "friend": {"user_id": 555i64, "nickname": "小红", "remark": "", "sex": "female", "qid": "", "category": {"category_id": 0, "category_name": ""}}
            }
        });
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["post_type"], "message");
        assert_eq!(event["message_type"], "private");
        assert_eq!(event["sub_type"], "friend");
        assert_eq!(event["user_id"], json!(555));
        assert_eq!(event["group_id"], json!(0));
        assert_eq!(event["sender"]["nickname"], "小红");
        assert_eq!(event["raw_message"], "私聊一下");
    }

    #[test]
    fn temp_message_event_translated() {
        let raw = json!({
            "time": 5i64,
            "self_id": 10_000i64,
            "event_type": "message_receive",
            "data": {
                "message_scene": "temp",
                "peer_id": 888i64,
                "message_seq": 3i64,
                "sender_id": 888i64,
                "time": 5i64,
                "segments": [{"type": "text", "data": {"text": "临时"}}],
                "group": {"group_id": 4242i64, "group_name": "来源群"}
            }
        });
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["message_type"], "private");
        assert_eq!(event["sub_type"], "group");
        assert_eq!(event["user_id"], json!(888));
        // 临时会话的 group_id 是来源群
        assert_eq!(event["group_id"], json!(4242));
    }

    #[test]
    fn notice_events_translated() {
        let increase = json!({
            "time": 1i64, "self_id": 2i64, "event_type": "group_member_increase",
            "data": {"group_id": 100i64, "user_id": 7i64, "operator_id": 8i64, "invitor_id": 9i64},
        });
        let event = translate_event(&increase, 0).expect("translated");
        assert_eq!(event["post_type"], "notice");
        assert_eq!(event["notice_type"], "group_increase");
        assert_eq!(event["sub_type"], "invite");
        assert_eq!(event["group_id"], json!(100));
        assert_eq!(event["user_id"], json!(7));

        let left = json!({
            "time": 1i64, "self_id": 2i64, "event_type": "group_member_decrease",
            "data": {"group_id": 100i64, "user_id": 7i64},
        });
        let event = translate_event(&left, 0).expect("translated");
        assert_eq!(event["notice_type"], "group_decrease");
        assert_eq!(event["sub_type"], "leave");

        let reaction = json!({
            "time": 1i64, "self_id": 2i64, "event_type": "group_message_reaction",
            "data": {"group_id": 100i64, "user_id": 7i64, "message_seq": 55i64, "face_id": "128512", "reaction_type": "face", "is_add": true},
        });
        let event = translate_event(&reaction, 0).expect("translated");
        assert_eq!(event["notice_type"], "group_msg_emoji_like");
        assert_eq!(event["message_id"], json!(55));
        assert_eq!(event["likes"][0]["emoji_id"], "128512");

        let recall = json!({
            "time": 1i64, "self_id": 2i64, "event_type": "message_recall",
            "data": {"message_scene": "group", "peer_id": 100i64, "message_seq": 55i64, "sender_id": 7i64, "operator_id": 8i64, "display_suffix": ""},
        });
        let event = translate_event(&recall, 0).expect("translated");
        assert_eq!(event["notice_type"], "group_recall");
        assert_eq!(event["group_id"], json!(100));
        assert_eq!(event["user_id"], json!(7));
        assert_eq!(event["operator_id"], json!(8));

        let mute = json!({
            "time": 1i64, "self_id": 2i64, "event_type": "group_mute",
            "data": {"group_id": 100i64, "user_id": 7i64, "operator_id": 8i64, "duration": 600i64},
        });
        let event = translate_event(&mute, 0).expect("translated");
        assert_eq!(event["notice_type"], "group_ban");
        assert_eq!(event["sub_type"], "ban");
        assert_eq!(event["duration"], json!(600));
    }

    #[test]
    fn request_events_translated() {
        let friend = json!({
            "time": 1i64, "self_id": 2i64, "event_type": "friend_request",
            "data": {"initiator_id": 555i64, "initiator_uid": "u_abc", "comment": "求加", "via": "qq"},
        });
        let event = translate_event(&friend, 0).expect("translated");
        assert_eq!(event["post_type"], "request");
        assert_eq!(event["request_type"], "friend");
        assert_eq!(event["user_id"], json!(555));
        assert_eq!(event["flag"], "u_abc");

        let join = json!({
            "time": 1i64, "self_id": 2i64, "event_type": "group_join_request",
            "data": {"group_id": 100i64, "notification_seq": 33i64, "is_filtered": false, "initiator_id": 555i64, "comment": "进群"},
        });
        let event = translate_event(&join, 0).expect("translated");
        assert_eq!(event["request_type"], "group");
        assert_eq!(event["sub_type"], "add");
        assert_eq!(event["group_id"], json!(100));
        assert_eq!(event["flag"], "33");
    }

    #[test]
    fn bot_offline_is_meta_event() {
        let raw = json!({
            "time": 1i64, "self_id": 2i64, "event_type": "bot_offline",
            "data": {"reason": "kick"},
        });
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["post_type"], "meta_event");
        assert_eq!(event["meta_event_type"], "lifecycle");
        assert_eq!(event["self_id"], json!(2));
    }

    #[test]
    fn unknown_event_returns_none() {
        let raw = json!({"event_type": "not_a_real_event", "data": {}});
        assert!(translate_event(&raw, 0).is_none());
        assert!(translate_event(&json!({"data": {}}), 0).is_none());
    }

    #[test]
    fn send_group_msg_action_translated() {
        let params = json!({
            "group_id": 123_456i64,
            "message": [
                {"type": "at", "data": {"qq": "10000"}},
                {"type": "text", "data": {"text": " ping"}}
            ],
        });
        let (endpoint, body) = translate_action("send_group_msg", &params).expect("translated");
        assert_eq!(endpoint, "send_group_message");
        assert_eq!(body["group_id"], json!(123_456));
        assert_eq!(
            body["message"][0],
            json!({"type": "mention", "data": {"user_id": 10000}})
        );
        assert_eq!(
            body["message"][1],
            json!({"type": "text", "data": {"text": " ping"}})
        );
    }

    #[test]
    fn send_private_msg_action_translated() {
        let params = json!({
            "user_id": 555i64,
            "message": [{"type": "text", "data": {"text": "hi"}}],
        });
        let (endpoint, body) = translate_action("send_private_msg", &params).expect("translated");
        assert_eq!(endpoint, "send_private_message");
        assert_eq!(body["user_id"], json!(555));
    }

    #[test]
    fn send_msg_dispatches_by_message_type() {
        let group = json!({
            "message_type": "group",
            "group_id": 42i64,
            "message": [{"type": "text", "data": {"text": "g"}}],
        });
        let (endpoint, body) = translate_action("send_msg", &group).expect("translated");
        assert_eq!(endpoint, "send_group_message");
        assert_eq!(body["group_id"], json!(42));

        let private = json!({
            "message_type": "private",
            "user_id": 7i64,
            "message": [{"type": "text", "data": {"text": "p"}}],
        });
        let (endpoint, body) = translate_action("send_msg", &private).expect("translated");
        assert_eq!(endpoint, "send_private_message");
        assert_eq!(body["user_id"], json!(7));

        // message_type 缺失时按 group_id 推断
        let inferred = json!({
            "group_id": 42i64,
            "message": [{"type": "text", "data": {"text": "g"}}],
        });
        let (endpoint, _) = translate_action("send_msg", &inferred).expect("translated");
        assert_eq!(endpoint, "send_group_message");
    }

    #[test]
    fn cq_code_synthesis() {
        // text + at + image + reply，覆盖宿主插件正则会匹配的形状
        let segments = vec![
            json!({"type": "reply", "data": {"id": "42"}}),
            json!({"type": "at", "data": {"qq": "10001"}}),
            json!({"type": "text", "data": {"text": " hello [world], ok&"}}),
            json!({"type": "image", "data": {"file": "https://cdn/a.png"}}),
        ];
        let cq = segments_to_cq(&segments);
        assert_eq!(
            cq,
            "[CQ:reply,id=42][CQ:at,qq=10001] hello &#91;world&#93;&#44; ok&amp;[CQ:image,file=https://cdn/a.png]"
        );
        // query 插件的 at 正则必须能命中
        assert!(cq.contains("[CQ:at,qq=10001]"));
    }

    #[test]
    fn cq_at_all() {
        let cq = segments_to_cq(&[json!({"type": "at", "data": {"qq": "all"}})]);
        assert_eq!(cq, "[CQ:at,qq=all]");
    }

    #[test]
    fn milky_segments_roundtrip() {
        let milky = json!([
            {"type": "text", "data": {"text": "abc"}},
            {"type": "mention", "data": {"user_id": 7i64, "name": "n"}},
            {"type": "image", "data": {"resource_id": "r", "temp_url": "https://cdn/i.png"}},
        ]);
        let onebot = segments_from_milky(milky.as_array().unwrap());
        assert_eq!(onebot[0], json!({"type": "text", "data": {"text": "abc"}}));
        assert_eq!(onebot[1]["type"], "at");
        assert_eq!(onebot[1]["data"]["qq"], "7");
        assert_eq!(onebot[2]["type"], "image");
        assert_eq!(onebot[2]["data"]["file"], "https://cdn/i.png");

        let (back, warnings) = segments_to_milky(&onebot);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(back[0], json!({"type": "text", "data": {"text": "abc"}}));
        assert_eq!(back[1], json!({"type": "mention", "data": {"user_id": 7}}));
        assert_eq!(back[2]["type"], "image");
        assert_eq!(back[2]["data"]["uri"], "https://cdn/i.png");
    }

    #[test]
    fn json_segment_degrades_to_light_app() {
        let segments = vec![json!({"type": "json", "data": {"data": "{\"app\":\"x\"}"}})];
        let (out, warnings) = segments_to_milky(&segments);
        assert_eq!(out[0]["type"], "light_app");
        assert_eq!(out[0]["data"]["json_payload"], "{\"app\":\"x\"}");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("light_app"));
    }

    #[test]
    fn file_segment_degrades_to_text() {
        let segments =
            vec![json!({"type": "file", "data": {"file": "/tmp/a.txt", "name": "a.txt"}})];
        let (out, warnings) = segments_to_milky(&segments);
        assert_eq!(out[0]["type"], "text");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("file"));
    }

    #[test]
    fn local_path_becomes_file_uri() {
        let segments = vec![json!({"type": "image", "data": {"file": "/tmp/a.png"}})];
        let (out, warnings) = segments_to_milky(&segments);
        assert_eq!(out[0]["data"]["uri"], "file:///tmp/a.png");
        assert!(warnings.is_empty());
    }

    #[test]
    fn delete_msg_picks_endpoint_by_group() {
        let group = json!({"group_id": 42i64, "message_id": 9i64});
        let (endpoint, body) = translate_action("delete_msg", &group).expect("translated");
        assert_eq!(endpoint, "recall_group_message");
        assert_eq!(body["message_seq"], json!(9));

        let private = json!({"user_id": 7i64, "message_id": 9i64});
        let (endpoint, body) = translate_action("delete_msg", &private).expect("translated");
        assert_eq!(endpoint, "recall_private_message");
        assert_eq!(body["user_id"], json!(7));
    }

    #[test]
    fn group_admin_actions_translated() {
        let params = json!({"group_id": 42i64, "user_id": 7i64, "enable": false});
        let (endpoint, body) =
            translate_action("set_group_whole_ban", &params).expect("translated");
        assert_eq!(endpoint, "set_group_whole_mute");
        assert_eq!(body["is_mute"], json!(false));

        let params = json!({"group_id": 42i64, "user_id": 7i64, "duration": 600i64});
        let (endpoint, body) = translate_action("set_group_ban", &params).expect("translated");
        assert_eq!(endpoint, "set_group_member_mute");
        assert_eq!(body["duration"], json!(600));

        let params = json!({"group_id": 42i64, "user_id": 7i64, "card": "名片"});
        let (endpoint, body) = translate_action("set_group_card", &params).expect("translated");
        assert_eq!(endpoint, "set_group_member_card");
        assert_eq!(body["card"], "名片");
    }

    #[test]
    fn emoji_like_action_translated() {
        let params =
            json!({"group_id": 42i64, "message_id": 9i64, "emoji_id": "128512", "set": true});
        let (endpoint, body) = translate_action("set_msg_emoji_like", &params).expect("translated");
        assert_eq!(endpoint, "send_group_message_reaction");
        assert_eq!(body["message_seq"], json!(9));
        assert_eq!(body["reaction"], "128512");
        assert_eq!(body["is_add"], json!(true));
    }

    #[test]
    fn upload_group_file_action_translated() {
        let params = json!({"group_id": 42i64, "file": "https://cdn/a.zip", "name": "a.zip"});
        let (endpoint, body) = translate_action("upload_group_file", &params).expect("translated");
        assert_eq!(endpoint, "upload_group_file");
        assert_eq!(body["file_uri"], "https://cdn/a.zip");
        assert_eq!(body["file_name"], "a.zip");
    }

    #[test]
    fn no_param_action_sends_empty_object() {
        let (endpoint, body) = translate_action("get_login_info", &json!({})).expect("translated");
        assert_eq!(endpoint, "get_login_info");
        assert_eq!(body, json!({}));
    }

    #[test]
    fn get_msg_requires_peer() {
        let params = json!({"message_id": 9i64});
        assert!(translate_action("get_msg", &params).is_err());

        let params = json!({"group_id": 42i64, "message_id": 9i64});
        let (endpoint, body) = translate_action("get_msg", &params).expect("translated");
        assert_eq!(endpoint, "get_message");
        assert_eq!(body["message_scene"], "group");
        assert_eq!(body["peer_id"], json!(42));
        assert_eq!(body["message_seq"], json!(9));
    }

    #[test]
    fn unsupported_action_errors() {
        let err = translate_action("send_poke", &json!({}))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "unsupported action 'send_poke' on milky");
    }

    #[test]
    fn group_forward_action_builds_forward_segment() {
        let params = json!({
            "group_id": 42i64,
            "messages": [
                {"type": "node", "data": {"user_id": 7i64, "nickname": "甲", "content": [{"type": "text", "data": {"text": "一"}}]}},
                {"type": "node", "data": {"user_id": 8i64, "nickname": "乙", "content": "二"}}
            ],
        });
        let (endpoint, body) =
            translate_action("send_group_forward_msg", &params).expect("translated");
        assert_eq!(endpoint, "send_group_message");
        assert_eq!(body["message"][0]["type"], "forward");
        let messages = body["message"][0]["data"]["messages"]
            .as_array()
            .expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["user_id"], json!(7));
        assert_eq!(messages[0]["sender_name"], "甲");
        assert_eq!(
            messages[0]["segments"][0],
            json!({"type": "text", "data": {"text": "一"}})
        );
        // 字符串 content 按纯文本处理
        assert_eq!(
            messages[1]["segments"][0],
            json!({"type": "text", "data": {"text": "二"}})
        );
    }
}

/// 边界与类型判别测试。
///
/// 现有 `tests` 覆盖的是各条链路的**正常形状**；本模块只钉边界，因为 Milky 适配层的
/// 历史故障全部出在边界上：缺字段补 0、数字/字符串/null 不可区分、群与私聊互相误判、
/// 降级段静默消失。每条测试首行注释写明它锁住的**用户可见症状**。
#[cfg(test)]
mod edge_tests {
    use super::*;

    /// 一条字段齐全的群消息事件，变体由 `without` / `with_data` 增删。
    fn group_msg() -> Value {
        json!({
            "event_type": "message_receive",
            "data": {
                "message_scene": "group",
                "peer_id": 123_456i64,
                "sender_id": 999i64,
                "message_seq": 777i64,
                "segments": [{"type": "text", "data": {"text": "hi"}}]
            }
        })
    }

    fn without(raw: &Value, keys: &[&str]) -> Value {
        let mut out = raw.clone();
        if let Some(obj) = out.get_mut("data").and_then(Value::as_object_mut) {
            for key in keys {
                obj.remove(*key);
            }
        }
        out
    }

    fn with_data(raw: &Value, key: &str, value: Value) -> Value {
        let mut out = raw.clone();
        out["data"][key] = value;
        out
    }

    /// 宿主去重实际读取的四个 id，用于比较不同输入形态是否可区分。
    fn id_shape(event: &Value) -> Vec<Value> {
        ["group_id", "user_id", "message_id", "real_seq"]
            .iter()
            .map(|key| event[*key].clone())
            .collect()
    }

    #[test]
    fn missing_peer_sender_seq_are_filled_with_zero_not_dropped() {
        // 症状：Milky 重发同一条消息时机器人**重复应答**。缺 peer_id/sender_id/message_seq
        // 的帧不是被丢弃，而是补数字 0；宿主 dispatch 的去重前置条件是
        // `group_id > 0 && real_seq > 0`（dispatch/mod.rs:71-72），补 0 ⇒ 整条帧绕过守卫。
        let raw = without(&group_msg(), &["peer_id", "sender_id", "message_seq"]);
        let event = translate_event(&raw, 0).expect("缺 id 的群消息仍必须翻译，不能整条丢弃");
        assert_eq!(
            id_shape(&event),
            vec![json!(0), json!(0), json!(0), json!(0)]
        );
        // real_seq 必须是**存在的键**：若改成缺键，宿主会读成 Null，行为再次改变。
        let obj = event.as_object().expect("event object");
        assert!(obj.contains_key("real_seq"), "real_seq 键必须存在");
        assert!(obj.contains_key("group_id"), "group_id 键必须存在");
        // 补 0 不影响内容翻译，所以这条消息会正常进入插件链并应答。
        assert_eq!(event["message"][0]["data"]["text"], "hi");
        assert_eq!(event["message_type"], "group");
    }

    #[test]
    fn absent_null_and_zero_ids_produce_identical_translation() {
        // 症状：任何"只在缺字段时拒收"的补丁都挡不住 null 与显式 0 两种上游形态。
        // 三种输入必须翻译成完全相同的形状，这一点是边界拒收方案的前提约束。
        let absent = without(&group_msg(), &["peer_id", "sender_id", "message_seq"]);
        let nulls = json!({
            "event_type": "message_receive",
            "data": {
                "message_scene": "group",
                "peer_id": null, "sender_id": null, "message_seq": null,
                "segments": []
            }
        });
        let zeros = json!({
            "event_type": "message_receive",
            "data": {
                "message_scene": "group",
                "peer_id": 0i64, "sender_id": 0i64, "message_seq": 0i64,
                "segments": []
            }
        });
        let expected = vec![json!(0), json!(0), json!(0), json!(0)];
        for raw in [absent, nulls, zeros] {
            let event = translate_event(&raw, 0).expect("translated");
            assert_eq!(id_shape(&event), expected, "输入形态不可区分：{raw}");
        }
    }

    #[test]
    fn string_typed_ids_resolve_to_the_same_numbers() {
        // 症状：机器人**回错对象**且每条消息都重复应答。上游把 id 传成 JSON 字符串是常见
        // 变体，此处必须与数字等价；若有人把 as_i64 收窄成只认 JSON 数字，这些 id 会全部
        // 静默变 0，退化成上一条测试记录的绕过。
        let mut raw = group_msg();
        raw["data"]["peer_id"] = json!("123456");
        raw["data"]["sender_id"] = json!("999");
        raw["data"]["message_seq"] = json!("777");
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(
            id_shape(&event),
            vec![json!(123_456), json!(999), json!(777), json!(777)]
        );
    }

    #[test]
    fn id_whitespace_is_trimmed_but_unparseable_ids_become_zero() {
        // 症状：脏 id 不报错也不拒收，一律变 0（⇒ 绕过宿主去重）。同时钉住一个不对称：
        // 字符串 "12.5" 解析失败变 0，而 JSON 浮点 12.5 会被截断成 12（见下一条）。
        let cases: [(&str, i64); 5] = [
            (" 999 ", 999),
            ("abc", 0),
            ("", 0),
            ("12.5", 0),
            ("+999", 999),
        ];
        for (raw_id, expected) in cases {
            let raw = with_data(&group_msg(), "sender_id", json!(raw_id));
            let event = translate_event(&raw, 0).expect("translated");
            assert_eq!(
                event["user_id"],
                json!(expected),
                "sender_id={raw_id:?} 应译成 {expected}"
            );
        }
    }

    #[test]
    fn float_ids_truncate_toward_zero_and_saturate_out_of_range() {
        // 症状：上游用浮点传 id 时静默丢小数位（发送者 id 变成另一个人），
        // 超出 i64 范围时**饱和成 i64::MAX** 而不是报错。钉住现状以免被当成
        // "已正确校验"而依赖它。
        let cases: [(f64, i64); 4] = [(12.7, 12), (-3.9, -3), (1.0e3, 1000), (1.0e19, i64::MAX)];
        for (raw_id, expected) in cases {
            let raw = with_data(&group_msg(), "sender_id", json!(raw_id));
            let event = translate_event(&raw, 0).expect("translated");
            assert_eq!(
                event["user_id"],
                json!(expected),
                "sender_id={raw_id} 应译成 {expected}"
            );
        }
    }

    #[test]
    fn numeric_message_scene_degrades_a_group_message_to_private() {
        // 症状：**群消息被当私聊**，回复投向发送者的私聊窗口（或 user_id=0），用户在群里
        // 看不到应答。场景走 str_field（只认 JSON 字符串），所以数字场景值等价于"缺场景"。
        for scene in [json!(1), json!(0), Value::Null] {
            let raw = with_data(&group_msg(), "message_scene", scene.clone());
            let event = translate_event(&raw, 0).expect("translated");
            assert_eq!(event["message_type"], "private", "场景 {scene} 被当私聊");
            assert_eq!(event["sub_type"], "friend");
            // peer_id 123456 被丢弃：群号没有任何痕迹留下。
            assert_eq!(event["group_id"], json!(0));
        }
    }

    #[test]
    fn missing_or_unknown_scene_keeps_the_message() {
        // 症状：未知场景的消息被丢掉，用户发消息后机器人完全无反应。
        // 钉住"宁可降级成私聊也不丢消息"的设计意图（见 translate_message 的 `_` 分支）。
        let missing = without(&group_msg(), &["message_scene"]);
        let event = translate_event(&missing, 0).expect("缺场景不能丢消息");
        assert_eq!(event["message_type"], "private");
        assert_eq!(event["sub_type"], "friend");

        let weird = with_data(&group_msg(), "message_scene", json!("stranger"));
        let event = translate_event(&weird, 0).expect("未知场景不能丢消息");
        assert_eq!(event["message_type"], "private");
        assert_eq!(event["raw_message"], "hi");
    }

    #[test]
    fn group_message_without_member_card_defaults_role_to_member() {
        // 症状：插件按 `sender.role` 判权限，缺资料时 role 若是空串会让管理员判定失效，
        // 表现为"管理员的命令被当成普通成员拒绝"。此处钉住回落值是 "member"。
        let raw = without(&group_msg(), &[]);
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["sender"]["role"], "member");
        assert_eq!(event["sender"]["nickname"], "");
        assert_eq!(event["sender"]["user_id"], json!(999));

        // 显式空 role 同样回落，不保留空串。
        let with_empty = json!({
            "event_type": "message_receive",
            "data": {
                "message_scene": "group", "peer_id": 1i64, "sender_id": 2i64,
                "message_seq": 3i64, "segments": [],
                "group_member": {"user_id": 2i64, "role": ""}
            }
        });
        let event = translate_event(&with_empty, 0).expect("translated");
        assert_eq!(event["sender"]["role"], "member");
    }

    #[test]
    fn temp_scene_without_source_group_does_not_invent_group_id() {
        // 症状：临时会话被挂到一个不存在的群号上，插件里的"本群专用命令"判断被错误放行。
        let raw = json!({
            "event_type": "message_receive",
            "data": {
                "message_scene": "temp", "peer_id": 888i64, "sender_id": 888i64,
                "message_seq": 3i64, "segments": [{"type": "text", "data": {"text": "临时"}}]
            }
        });
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["message_type"], "private");
        assert_eq!(event["sub_type"], "group");
        assert_eq!(event["group_id"], json!(0));
        assert_eq!(event["user_id"], json!(888));
        // 临时会话不带发送者资料，昵称只能留空（不能编造成 peer_id）。
        assert_eq!(event["sender"]["nickname"], "");
    }

    #[test]
    fn peer_pin_group_and_private_ids_are_mutually_exclusive() {
        // 症状：置顶通知同时填群号和私聊号时，宿主按群通知处理私聊事件（或反之），
        // 插件的"本群"过滤会把事件投给错误的会话。此前该事件类型完全没有测试。
        let group = json!({
            "event_type": "peer_pin_change",
            "data": {"message_scene": "group", "peer_id": 123_456i64, "is_pinned": true}
        });
        let event = translate_event(&group, 0).expect("translated");
        assert_eq!(event["notice_type"], "peer_pin_change");
        assert_eq!(event["group_id"], json!(123_456));
        assert_eq!(event["user_id"], json!(0));
        assert_eq!(event["peer_id"], json!(123_456));
        assert_eq!(event["message_scene"], "group");
        assert_eq!(event["is_pinned"], json!(true));

        let friend = json!({
            "event_type": "peer_pin_change",
            "data": {"message_scene": "friend", "peer_id": 555i64}
        });
        let event = translate_event(&friend, 0).expect("translated");
        assert_eq!(event["group_id"], json!(0));
        assert_eq!(event["user_id"], json!(555));
        // 缺 is_pinned 时默认 false ⇒ 语义是"取消置顶"，不是"置顶"。
        assert_eq!(event["is_pinned"], json!(false));
    }

    #[test]
    fn private_recall_forces_group_id_to_zero() {
        // 症状：私聊撤回被当成群撤回，撤回通知带着 group_id=0 进群里广播。
        // 此前 message_recall 只测过 group 场景。
        let raw = json!({
            "event_type": "message_recall",
            "data": {
                "message_scene": "friend", "peer_id": 555i64,
                "sender_id": 777i64, "message_seq": 42i64
            }
        });
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["notice_type"], "friend_recall");
        assert_eq!(event["group_id"], json!(0));
        assert_eq!(event["user_id"], json!(777));
        // 撤回也要带 real_seq，否则宿主按 real_seq 回填 message_id 时拿到空值。
        assert_eq!(event["message_id"], json!(42));
        assert_eq!(event["real_seq"], json!(42));
    }

    #[test]
    fn mute_without_duration_reads_as_lift_ban() {
        // 症状：**方向反转**。缺 duration 的禁言通知被翻译成"解除禁言"，
        // 插件里的禁言提醒/自动解封逻辑看到的是相反事件。
        let raw = json!({
            "event_type": "group_mute",
            "data": {"group_id": 100i64, "user_id": 7i64}
        });
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["notice_type"], "group_ban");
        assert_eq!(event["sub_type"], "lift_ban");
        assert_eq!(event["duration"], json!(0));

        // 字符串 duration 仍要认（Milky 两种都发过），否则同样落到 lift_ban。
        let raw = json!({
            "event_type": "group_mute",
            "data": {"group_id": 100i64, "user_id": 7i64, "duration": "600"}
        });
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["sub_type"], "ban");
        assert_eq!(event["duration"], json!(600));
    }

    #[test]
    fn zero_operator_reads_as_self_leave_and_zero_invitor_as_self_join() {
        // 症状：**管理员踢人被记成主动退群**，群流失统计与"谁踢的"审计全错。
        // 判别字段是 operator_id/invitor_id 的真值，显式 0 与缺失等价。
        let kick = json!({
            "event_type": "group_member_decrease",
            "data": {"group_id": 100i64, "user_id": 7i64, "operator_id": 0i64}
        });
        let event = translate_event(&kick, 0).expect("translated");
        assert_eq!(event["sub_type"], "leave");
        assert_eq!(event["operator_id"], json!(0));

        let real_kick = json!({
            "event_type": "group_member_decrease",
            "data": {"group_id": 100i64, "user_id": 7i64, "operator_id": "8"}
        });
        let event = translate_event(&real_kick, 0).expect("translated");
        assert_eq!(event["sub_type"], "kick");
        assert_eq!(event["operator_id"], json!(8));

        let approved = json!({
            "event_type": "group_member_increase",
            "data": {"group_id": 100i64, "user_id": 7i64, "invitor_id": 0i64}
        });
        let event = translate_event(&approved, 0).expect("translated");
        assert_eq!(event["sub_type"], "approve");
        assert_eq!(event["invitor_id"], json!(0));
    }

    #[test]
    fn unparseable_is_add_defaults_to_true() {
        // 症状：用户**取消**表情回应被上报成"新增表情回应"。该字段解析失败时的默认值是
        // true（与同文件的 is_mute/is_filtered 默认 false 相反），钉住这个不对称。
        let raw = json!({
            "event_type": "group_message_reaction",
            "data": {
                "group_id": 1i64, "user_id": 2i64, "message_seq": 5i64,
                "face_id": "178", "is_add": "maybe"
            }
        });
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["is_add"], json!(true));
        assert_eq!(event["likes"][0]["emoji_id"], "178");
        assert_eq!(event["likes"][0]["count"], json!(1));

        for off in [json!("0"), json!(0), json!("no"), json!(false)] {
            let raw = with_data(
                &json!({
                    "event_type": "group_message_reaction",
                    "data": {"group_id": 1i64, "user_id": 2i64, "message_seq": 5i64}
                }),
                "is_add",
                off.clone(),
            );
            let event = translate_event(&raw, 0).expect("translated");
            assert_eq!(event["is_add"], json!(false), "is_add={off} 应为 false");
        }
    }

    #[test]
    fn event_time_falls_back_to_message_time_without_any_wall_clock() {
        // 症状：消息在宿主里显示成 1970-01-01（time=0）或与内容时间不一致的表头时间。
        // 全部时间戳来自输入 JSON，无 SystemTime/chrono，因此断言是确定性的。
        let raw = with_data(&group_msg(), "time", json!(12_345i64));
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["time"], json!(12_345));

        let both = json!({
            "event_type": "message_receive", "time": 999i64,
            "data": {
                "message_scene": "group", "peer_id": 1i64, "sender_id": 2i64,
                "message_seq": 3i64, "time": 12_345i64, "segments": []
            }
        });
        let event = translate_event(&both, 0).expect("translated");
        assert_eq!(event["time"], json!(999), "事件级 time 优先于消息级 time");

        let neither = without(&group_msg(), &[]);
        let event = translate_event(&neither, 0).expect("translated");
        assert_eq!(event["time"], json!(0), "两处都缺时补 0，不能编造当前时间");
    }

    #[test]
    fn message_seq_has_no_alias_fallback_seq_is_ignored() {
        // 症状：上游把序号字段改名为 `seq`（或只回填 `real_seq`）后，**宿主去重静默失效**，
        // 机器人对同一条消息重复应答。本文件只读 `message_seq`，没有别名回退链 ——
        // 这条断言把"没有回退"这件事本身锁住。
        let raw = json!({
            "event_type": "message_receive",
            "data": {
                "message_scene": "group", "peer_id": 1i64, "sender_id": 2i64,
                "seq": 55i64, "real_seq": 66i64, "segments": []
            }
        });
        let event = translate_event(&raw, 0).expect("translated");
        assert_eq!(event["message_id"], json!(0));
        assert_eq!(event["real_seq"], json!(0));
    }

    #[test]
    fn essence_and_reaction_events_emit_real_seq_equal_to_message_id() {
        // 症状：宿主去重与 message_id 回填都读 real_seq，任何一处只发 message_id
        // 不发 real_seq，该事件就绕过守卫（重复处理）或回填不到正确消息号。
        let essence = json!({
            "event_type": "group_essence_message_change",
            "data": {"group_id": 100i64, "operator_id": 8i64, "message_seq": 55i64, "is_set": true}
        });
        let event = translate_event(&essence, 0).expect("translated");
        assert_eq!(event["notice_type"], "group_essence");
        assert_eq!(event["sub_type"], "add");
        assert_eq!(event["message_id"], json!(55));
        assert_eq!(event["real_seq"], json!(55));

        // 缺 is_set ⇒ delete（不是 add），加精/取消加精方向同样依赖默认值。
        let unset = without(&essence, &["is_set"]);
        let event = translate_event(&unset, 0).expect("translated");
        assert_eq!(event["sub_type"], "delete");

        let reaction = json!({
            "event_type": "group_message_reaction",
            "data": {"group_id": 1i64, "user_id": 2i64, "message_seq": 7i64}
        });
        let event = translate_event(&reaction, 0).expect("translated");
        assert_eq!(event["message_id"], json!(7));
        assert_eq!(event["real_seq"], json!(7));
    }

    #[test]
    fn self_id_hint_is_used_only_when_the_event_omits_it() {
        // 症状：多账号实例下事件被归到错误的账号，插件按 self_id 过滤会话时漏处理。
        let raw = without(&group_msg(), &[]);
        let event = translate_event(&raw, 4242).expect("translated");
        assert_eq!(event["self_id"], json!(4242));

        let with_hint = with_data(&raw, "unused", json!(1));
        let mut authoritative = without(&with_hint, &["unused"]);
        authoritative["self_id"] = json!("55");
        let event = translate_event(&authoritative, 4242).expect("translated");
        assert_eq!(
            event["self_id"],
            json!(55),
            "事件里的 self_id 比配置 hint 更权威"
        );
    }

    #[test]
    fn non_numeric_at_degrades_to_text_and_numeric_forms_are_accepted() {
        // 症状：`@群管` 这类非数字 qq 变成裸文本 `@群管`（可接受），但数字形态的 qq
        // 若被误判成非数字，用户会看到 **@ 变成文字**，被 @ 的人收不到提醒。
        let (out, warnings) = segments_to_milky(&[json!({"type": "at", "data": {"qq": "群主"}})]);
        assert_eq!(
            out,
            vec![json!({"type": "text", "data": {"text": "@群主"}})]
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("degraded to text"), "{warnings:?}");

        // 带空白的数字串、JSON 数字都要认。
        for qq in [json!(" 123 "), json!(123)] {
            let (out, warnings) = segments_to_milky(&[json!({"type": "at", "data": {"qq": qq}})]);
            assert_eq!(
                out,
                vec![json!({"type": "mention", "data": {"user_id": 123}})],
                "qq={qq}"
            );
            assert!(warnings.is_empty(), "{warnings:?}");
        }

        // 缺 qq 变成裸 "@"：钉住现状，边界若要拒收必须覆盖这一形态。
        let (out, warnings) = segments_to_milky(&[json!({"type": "at", "data": {}})]);
        assert_eq!(out, vec![json!({"type": "text", "data": {"text": "@"}})]);
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn unparseable_reply_and_unknown_segment_are_dropped_with_exact_reasons() {
        // 症状：回复/未知段**整段消失**（不是降级成文本），用户发出的引用回复变成
        // 一条不带引用的普通消息。警告必须逐条给出原因，否则无人能定位丢在哪。
        let (out, warnings) = segments_to_milky(&[
            json!({"type": "reply", "data": {"id": "abc"}}),
            json!({"type": "text", "data": {"text": "after"}}),
        ]);
        assert_eq!(
            out,
            vec![json!({"type": "text", "data": {"text": "after"}})]
        );
        assert_eq!(
            warnings,
            vec!["segment #0: reply id 'abc' is not a message sequence, dropped"]
        );

        // 缺 type 的段静默消失，警告里的段名是空串。
        let (out, warnings) = segments_to_milky(&[json!({"data": {"text": "x"}})]);
        assert!(out.is_empty(), "缺 type 的段不能产出任何内容");
        assert_eq!(
            warnings,
            vec!["segment #0: OneBot segment '' has no Milky equivalent, dropped"]
        );
    }

    #[test]
    fn warning_index_tracks_input_position_not_output_position() {
        // 症状：日志说"segment #1 被丢弃"而实际丢的是第 3 段，排障时指错段、
        // 有人照着错误的行号去改插件输出。丢弃前面的段不能让后续序号前移。
        let (out, warnings) = segments_to_milky(&[
            json!({"type": "text", "data": {"text": "one"}}),
            json!({"type": "music", "data": {}}),
            json!({"type": "reply", "data": {"id": "x"}}),
            json!({"type": "text", "data": {"text": "two"}}),
        ]);
        assert_eq!(
            out,
            vec![
                json!({"type": "text", "data": {"text": "one"}}),
                json!({"type": "text", "data": {"text": "two"}}),
            ]
        );
        assert_eq!(
            warnings,
            vec![
                "segment #1: OneBot segment 'music' has no Milky equivalent, dropped",
                "segment #2: reply id 'x' is not a message sequence, dropped",
            ]
        );
    }

    #[test]
    fn media_uri_prefers_url_only_when_url_is_already_a_uri() {
        // 症状：url 与 file 同时存在时若挑错，本地文件被当成远程 URL 交给 Milky ⇒ 发送失败；
        // 或远程 CDN 地址被换成本机路径 ⇒ 对方收到坏图。判据是"url 本身是不是 URI"，
        // 而不是"哪个字段更像地址"，四种形态全部钉住。
        let (out, warnings) = segments_to_milky(&[json!({
            "type": "image",
            "data": {"url": "https://cdn/a.png", "file": "/tmp/local.png"}
        })]);
        assert_eq!(out[0]["data"]["uri"], "https://cdn/a.png");
        assert!(warnings.is_empty(), "{warnings:?}");

        // url 不是 URI（相对名）⇒ 整个丢掉 url，改用 file；file 是绝对路径 ⇒ 不告警。
        let (out, warnings) = segments_to_milky(&[json!({
            "type": "image",
            "data": {"url": "raw.png", "file": "/tmp/local.png"}
        })]);
        assert_eq!(out[0]["data"]["uri"], "file:///tmp/local.png");
        assert!(
            warnings.is_empty(),
            "选中的是绝对路径 file，不该因为被丢弃的 url 告警：{warnings:?}"
        );

        // url 是绝对路径（非 URI）而 file 也在 ⇒ 仍然选 file，两者结果相同但来源不同。
        let (out, warnings) = segments_to_milky(&[json!({
            "type": "image",
            "data": {"url": "/tmp/from-url.png", "file": "/tmp/from-file.png"}
        })]);
        assert_eq!(
            out[0]["data"]["uri"], "file:///tmp/from-file.png",
            "url 不是 URI 时 file 优先，即使 url 也能用"
        );
        assert!(warnings.is_empty(), "{warnings:?}");

        // 只有相对 url 时才走告警分支。
        let (out, warnings) = segments_to_milky(&[json!({
            "type": "image", "data": {"url": "raw.png"}
        })]);
        assert_eq!(out[0]["data"]["uri"], "file://raw.png");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("neither a uri nor an absolute path"),
            "{warnings:?}"
        );
    }

    #[test]
    fn media_segment_without_any_source_is_dropped_silently_from_payload() {
        // 症状：图片段**整段消失**，用户看到一条缺图的消息而没有任何提示。
        // 现状只留警告；断言同时锁住"不能降级成空 text 占位"。
        let (out, warnings) = segments_to_milky(&[
            json!({"type": "image", "data": {}}),
            json!({"type": "record", "data": {"file": "", "url": ""}}),
        ]);
        assert!(out.is_empty(), "无来源的富媒体不能产出任何段：{out:?}");
        assert_eq!(
            warnings,
            vec![
                "segment #0: media segment has neither file nor url, dropped",
                "segment #1: media segment has neither file nor url, dropped",
            ]
        );
    }

    #[test]
    fn scheme_handling_is_case_sensitive_and_relative_paths_get_file_scheme() {
        // 症状：相对路径被原样交给 Milky ⇒ 对方按远程地址解析失败；大写 scheme 的 URL
        // 不被识别成 URI ⇒ 被补成 `file://HTTP://x`，发出去是坏链接。钉住两个现状。
        let (out, warnings) =
            segments_to_milky(&[json!({"type": "image", "data": {"file": "rel/a.png"}})]);
        assert_eq!(out[0]["data"]["uri"], "file://rel/a.png");
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("neither a uri nor an absolute path"),
            "{warnings:?}"
        );

        // base64:// 必须原样透传（宿主贴图常用）。
        let (out, warnings) = segments_to_milky(&[json!({
            "type": "image", "data": {"url": "base64://aGVsbG8="}
        })]);
        assert_eq!(out[0]["data"]["uri"], "base64://aGVsbG8=");
        assert!(warnings.is_empty(), "{warnings:?}");

        // 大写 scheme 不被认成 URI：走相对路径分支。
        let (out, warnings) = segments_to_milky(&[json!({
            "type": "image", "data": {"url": "HTTP://cdn/a.png"}
        })]);
        assert_eq!(out[0]["data"]["uri"], "file://HTTP://cdn/a.png");
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn video_and_record_map_uri_and_omit_empty_optional_fields() {
        // 症状：视频没封面时若塞 `thumb_uri: ""`，Milky 严格校验会**直接拒绝整条消息**；
        // 用户表现为"发视频总是失败"。锁住"缺字段就整键省略"。
        let (out, warnings) = segments_to_milky(&[
            json!({"type": "video", "data": {"file": "/v/a.mp4", "thumb_uri": "https://c/t.jpg"}}),
            json!({"type": "record", "data": {"url": "https://c/a.amr"}}),
            json!({"type": "video", "data": {"url": "https://c/b.mp4"}}),
        ]);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            out[0],
            json!({"type": "video", "data": {
                "uri": "file:///v/a.mp4", "thumb_uri": "https://c/t.jpg"
            }})
        );
        assert_eq!(
            out[1],
            json!({"type": "record", "data": {"uri": "https://c/a.amr"}})
        );
        assert_eq!(out[2]["type"], "video");
        assert!(
            out[2]["data"].get("thumb_uri").is_none(),
            "无封面不能塞空 thumb_uri：{}",
            out[2]["data"]
        );
    }

    #[test]
    fn image_optional_fields_are_passed_through_only_when_present() {
        // 症状：表情包（sub_type）丢失后客户端按普通大图渲染；空 summary 会让 Milky 校验失败。
        let (out, warnings) = segments_to_milky(&[json!({
            "type": "image",
            "data": {"url": "https://c/a.png", "sub_type": "face", "summary": "[表情]"}
        })]);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            out[0],
            json!({"type": "image", "data": {
                "uri": "https://c/a.png", "sub_type": "face", "summary": "[表情]"
            }})
        );

        let (out, _) = segments_to_milky(&[json!({
            "type": "image", "data": {"url": "https://c/a.png"}
        })]);
        assert!(
            out[0]["data"].get("sub_type").is_none(),
            "{}",
            out[0]["data"]
        );
        assert!(
            out[0]["data"].get("summary").is_none(),
            "{}",
            out[0]["data"]
        );
    }

    #[test]
    fn face_segment_id_is_stringified_and_is_large_defaults_false() {
        // 症状：Milky 要求 face_id 是字符串，数字 id 若原样透传会被拒绝 ⇒ 表情发不出去；
        // is_large 缺失必须是 false 而不是 null。
        let (out, warnings) = segments_to_milky(&[
            json!({"type": "face", "data": {"id": 178}}),
            json!({"type": "face", "data": {"id": "178", "is_large": "yes"}}),
        ]);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            out[0],
            json!({"type": "face", "data": {"face_id": "178", "is_large": false}})
        );
        assert_eq!(
            out[1],
            json!({"type": "face", "data": {"face_id": "178", "is_large": true}})
        );
    }

    #[test]
    fn unknown_inbound_segment_becomes_visible_placeholder_not_nothing() {
        // 症状：新增的 Milky 段类型在宿主里表现为**消息内容缺一块**（静默丢）。
        // 现状是留下 `[milky:类型名]` 占位，便于用户和排障者看见。
        let out = segments_from_milky(&[
            json!({"type": "sticker", "data": {"url": "https://c/s.png"}}),
            json!({"data": {"text": "x"}}),
        ]);
        assert_eq!(
            out[0],
            json!({"type": "text", "data": {"text": "[milky:sticker]"}})
        );
        assert_eq!(
            out[1],
            json!({"type": "text", "data": {"text": "[milky:]"}})
        );
    }

    #[test]
    fn inbound_media_without_temp_url_uses_resource_id_and_omits_zero_dimensions() {
        // 症状：图片只有 resource_id 时，若 file 留空则宿主拿不到任何可下载地址 ⇒ 图裂；
        // width/height 为 0 若照原样透传，客户端会按 0 尺寸渲染 ⇒ 图片"看不见"。
        let out = segments_from_milky(&[json!({
            "type": "image",
            "data": {"resource_id": "r1", "width": 0, "height": 50}
        })]);
        assert_eq!(out[0]["type"], "image");
        assert_eq!(out[0]["data"]["file"], "r1");
        assert_eq!(out[0]["data"]["resource_id"], "r1");
        assert!(
            out[0]["data"].get("url").is_none(),
            "无 temp_url 不能塞空 url"
        );
        assert!(out[0]["data"].get("width").is_none(), "width=0 必须省略");
        assert_eq!(out[0]["data"]["height"], json!(50));
    }

    #[test]
    fn inbound_at_reply_and_face_carry_the_shapes_plugins_parse() {
        // 症状：回复段 id 若译成数字，插件按字符串比对会**认不出被引用的消息**；
        // mention_all 丢失 ⇒ "全体成员"提醒发不出。缺 user_id 的 mention 变成 qq="0"
        // （钉住现状：下游会 @ 一个不存在的用户）。
        let out = segments_from_milky(&[
            json!({"type": "mention_all", "data": {}}),
            json!({"type": "reply", "data": {"message_seq": 700i64, "sender_id": 5i64, "time": 9i64}}),
            json!({"type": "face", "data": {"face_id": "178", "is_large": true}}),
            json!({"type": "mention", "data": {}}),
        ]);
        assert_eq!(out[0], json!({"type": "at", "data": {"qq": "all"}}));
        assert_eq!(
            out[1],
            json!({"type": "reply", "data": {"id": "700", "sender_id": 5, "time": 9}})
        );
        assert_eq!(
            out[2],
            json!({"type": "face", "data": {"id": "178", "raw": {"is_large": true}}})
        );
        assert_eq!(
            out[3],
            json!({"type": "at", "data": {"qq": "0", "name": ""}})
        );
    }

    #[test]
    fn rich_inbound_segments_keep_their_payload_out_of_the_bitbucket() {
        // 症状：转发卡片/文件/小程序/_XML 卡片_在宿主里渲染成空白消息，
        // 用户只看到"机器人发了个空消息"。逐段钉住载荷字段名。
        let out = segments_from_milky(&[
            json!({"type": "markdown", "data": {"content": "# 标题"}}),
            json!({"type": "market_face", "data": {"url": "https://c/f.png", "summary": "[表情]"}}),
            json!({"type": "light_app", "data": {"json_payload": "{\"app\":\"x\"}", "app_name": "w"}}),
            json!({"type": "xml", "data": {"xml_payload": "<a/>", "service_id": "123"}}),
            json!({"type": "file", "data": {
                "file_id": "f1", "file_name": "a.zip", "file_size": "10", "file_hash": "h1"
            }}),
            json!({"type": "forward", "data": {"forward_id": "fw1", "title": "标题"}}),
        ]);
        assert_eq!(out[0], json!({"type": "text", "data": {"text": "# 标题"}}));
        assert_eq!(
            out[1],
            json!({"type": "image", "data": {
                "file": "https://c/f.png", "url": "https://c/f.png", "summary": "[表情]"
            }})
        );
        assert_eq!(
            out[2],
            json!({"type": "json", "data": {"data": "{\"app\":\"x\"}", "app": "w"}})
        );
        assert_eq!(
            out[3],
            json!({"type": "xml", "data": {"data": "<a/>", "service_id": 123}})
        );
        assert_eq!(
            out[4],
            json!({"type": "file", "data": {
                "file": "f1", "name": "a.zip", "file_size": 10, "file_hash": "h1"
            }})
        );
        assert_eq!(out[5]["type"], "forward");
        assert_eq!(out[5]["data"]["id"], "fw1");
        // preview 缺失时必须是空数组：null 会让宿主的转发卡片渲染 panic/空白。
        assert_eq!(out[5]["data"]["preview"], json!([]));
    }

    #[test]
    fn cq_code_skips_typeless_segments_and_omits_empty_attributes() {
        // 症状：`plugin-common` 里的手写 CQ 解析器遇到 `url=`（空值）会切出空字段，
        // 导致整条 raw_message 解析错位 ⇒ 命令前缀匹配不上，机器人对指令无反应。
        let cq = segments_to_cq(&[
            json!({"data": {"text": "看不见"}}),
            json!({"type": "image", "data": {"file": "x", "url": null, "summary": ""}}),
            json!({"type": "text", "data": {"text": "尾巴"}}),
        ]);
        assert_eq!(cq, "[CQ:image,file=x]尾巴");
    }

    #[test]
    fn cq_code_renders_non_string_scalars_and_escapes_attribute_values() {
        // 症状：属性值里的 `,` `]` 不转义会提前闭合 CQ 段，把后半截内容暴露成裸文本；
        // 数字/布尔属性必须可见，否则插件读到缺字段的段。
        let cq = segments_to_cq(&[json!({
            "type": "face",
            "data": {"id": 42, "ok": true, "name": "a,b]c[d&e"}
        })]);
        // serde_json 默认 BTreeMap，属性按字典序输出。
        assert_eq!(cq, "[CQ:face,id=42,name=a&#44;b&#93;c&#91;d&amp;e,ok=true]");
    }

    #[test]
    fn forward_node_without_data_wrapper_and_without_nickname_falls_back_to_user_id() {
        // 症状：转发记录里发送者显示空白/unknown，用户看不出每段是谁说的。
        // 同时也钉住 OneBot 允许 node 不带 data 包裹这一形态。
        let params = json!({
            "user_id": 7i64,
            "messages": [{"user_id": 8i64, "content": "hi"}],
        });
        let (endpoint, body) =
            translate_action("send_private_forward_msg", &params).expect("translated");
        assert_eq!(endpoint, "send_private_message");
        assert_eq!(body["user_id"], json!(7));
        assert_eq!(body["message"][0]["type"], "forward");
        let node = &body["message"][0]["data"]["messages"][0];
        assert_eq!(node["user_id"], json!(8));
        assert_eq!(node["sender_name"], "8");
        assert_eq!(
            node["segments"][0],
            json!({"type": "text", "data": {"text": "hi"}})
        );
    }

    #[test]
    fn forward_without_any_node_is_dropped_rather_than_sent_empty() {
        // 症状：空转发段发出去 ⇒ 对方收到一张空白卡片。现状是整个 action 的 message
        // 变成空数组（Milky 侧会因缺内容报错），此断言锁住"绝不产出空 forward 段"。
        let (out, warnings) = segments_to_milky(&[json!({"type": "forward", "data": {}})]);
        assert!(out.is_empty(), "无内容的 forward 不能产出段：{out:?}");
        assert_eq!(
            warnings,
            vec!["segment #0: OneBot 'forward' segment without messages cannot be sent, dropped"]
        );

        let params = json!({"group_id": 42i64, "messages": []});
        let (endpoint, body) =
            translate_action("send_group_forward_msg", &params).expect("translated");
        assert_eq!(endpoint, "send_group_message");
        assert_eq!(body["message"], json!([]));
    }

    #[test]
    fn get_forward_msg_prefers_id_then_falls_back_to_forward_id() {
        // 症状：取转发消息时 forward_id 取空 ⇒ 用户"看转发记录"得到空列表。
        // 这是本文件**唯一真实存在的取值回退链**，逐个形态钉住。
        for (params, expected) in [
            (json!({"id": "A"}), "A"),
            (json!({"forward_id": "B"}), "B"),
            (json!({"id": "A", "forward_id": "B"}), "A"),
            (json!({"id": "", "forward_id": "B"}), "B"),
            (json!({"id": 123}), "123"),
            // 两个键都没有时仍然发出空 forward_id（钉住现状：本地不拦，错误留给上游）。
            (json!({}), ""),
        ] {
            let (endpoint, body) =
                translate_action("get_forward_msg", &params).expect("translated");
            assert_eq!(endpoint, "get_forwarded_messages");
            assert_eq!(
                body["forward_id"],
                json!(expected),
                "params={params} 应取到 forward_id={expected:?}"
            );
        }
    }

    #[test]
    fn emoji_reaction_falls_back_to_code_and_defaults_is_add_true() {
        // 症状：宿主只传 `code`（如 "[表情]"）时 reaction 取空 ⇒ 回应失败；
        // 而缺 `set` 参数时默认 is_add=true，取消回应的调用会变成"再点一次"。
        for (params, reaction) in [
            (
                json!({"group_id": 1i64, "message_id": 2i64, "emoji_id": "1", "code": "2"}),
                "1",
            ),
            (
                json!({"group_id": 1i64, "message_id": 2i64, "code": "like"}),
                "like",
            ),
            (
                json!({"group_id": 1i64, "message_id": 2i64, "emoji_id": "", "code": "c"}),
                "c",
            ),
        ] {
            let (_, body) = translate_action("set_msg_emoji_like", &params).expect("translated");
            assert_eq!(body["reaction"], json!(reaction), "params={params}");
        }

        let (_, body) = translate_action(
            "set_msg_emoji_like",
            &json!({"group_id": 1i64, "message_id": 2i64, "emoji_id": "1"}),
        )
        .expect("translated");
        assert_eq!(body["is_add"], json!(true), "缺 set 时默认是加，不是取消");

        let (_, body) = translate_action(
            "set_msg_emoji_like",
            &json!({"group_id": 1i64, "message_id": 2i64, "emoji_id": "1", "set": "no"}),
        )
        .expect("translated");
        assert_eq!(body["is_add"], json!(false));
    }

    #[test]
    fn whole_group_mute_defaults_to_muting_when_enable_is_absent() {
        // 症状：OneBot 客户端省略 `enable` 时，语义是"开启全员禁言"（默认 true）。
        // 若有人把它改成默认 false，管理员的"禁言"命令会变成"解禁"，且没有任何报错。
        let (endpoint, body) = translate_action("set_group_whole_ban", &json!({"group_id": 42i64}))
            .expect("translated");
        assert_eq!(endpoint, "set_group_whole_mute");
        assert_eq!(body["is_mute"], json!(true));
        assert_eq!(body["group_id"], json!(42));

        // enable 传 "false" 字符串也要真关掉。
        let (_, body) = translate_action(
            "set_group_whole_ban",
            &json!({"group_id": 42i64, "enable": "false"}),
        )
        .expect("translated");
        assert_eq!(body["is_mute"], json!(false));
    }

    #[test]
    fn kick_reject_add_request_defaults_to_false_but_accepts_strings() {
        // 症状：默认值决定"踢人后是否永久拒绝再加"。默认必须保守（false），
        // 否则一次误踢会把对方**永久挡在群外**；同时字符串 "true" 要生效。
        let (endpoint, body) = translate_action(
            "set_group_kick",
            &json!({"group_id": 1i64, "user_id": 2i64}),
        )
        .expect("translated");
        assert_eq!(endpoint, "kick_group_member");
        assert_eq!(body["reject_add_request"], json!(false));

        let (_, body) = translate_action(
            "set_group_kick",
            &json!({"group_id": 1i64, "user_id": 2i64, "reject_add_request": "true"}),
        )
        .expect("translated");
        assert_eq!(body["reject_add_request"], json!(true));
    }

    #[test]
    fn action_name_is_trimmed_and_error_reports_the_trimmed_name() {
        // 症状：客户端多带一个空格的 action 名会得到 "unsupported action" 而非正常执行，
        // 用户表现为"这个功能时好时坏"。同时错误信息里必须是被 trim 后的名字。
        let (endpoint, _) = translate_action(
            "  send_group_msg  ",
            &json!({"group_id": 1i64, "message": []}),
        )
        .expect("带空白的 action 名必须能匹配");
        assert_eq!(endpoint, "send_group_message");

        let err = translate_action("\t send_poke \n", &json!({}))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "unsupported action 'send_poke' on milky");
    }

    #[test]
    fn send_group_msg_without_group_id_still_dispatches_with_zero() {
        // 症状：群号缺失时请求**照样发出去**并带着 group_id=0 ⇒ Milky 可能落到某个
        // 默认会话或直接报错，用户看到的是"消息不知道发到哪去了"。钉住现状（本地不拦）。
        let (endpoint, body) = translate_action(
            "send_group_msg",
            &json!({"message": [{"type": "text", "data": {"text": "hi"}}]}),
        )
        .expect("translated");
        assert_eq!(endpoint, "send_group_message");
        assert_eq!(body["group_id"], json!(0));
        assert_eq!(body["message"][0]["data"]["text"], "hi");
    }

    #[test]
    fn send_msg_routes_numeric_and_string_zero_message_type_to_different_endpoints() {
        // 症状：**同一个意图被发到两个不同会话**。`message_type` 走 str_field（只认字符串），
        // 所以 JSON 数字 0 变成"字段缺失"⇒ 退回按 group_id 推断 ⇒ 正确发到群；
        // 而字符串 "0" 是**非空**值 ⇒ 直接判为"不是群"⇒ 发到 user_id=0 的私聊，群号 42 被丢弃。
        let (endpoint, body) = translate_action(
            "send_msg",
            &json!({"message_type": 0, "group_id": 42i64, "message": []}),
        )
        .expect("translated");
        assert_eq!(
            endpoint, "send_group_message",
            "数字 message_type 视为缺失，退到 group_id 推断"
        );
        assert_eq!(body["group_id"], json!(42));

        let (endpoint, body) = translate_action(
            "send_msg",
            &json!({"message_type": "0", "group_id": 42i64, "message": []}),
        )
        .expect("translated");
        assert_eq!(
            endpoint, "send_private_message",
            "字符串 \"0\" 非空 ⇒ 判为非群，群号被静默丢弃"
        );
        assert_eq!(body["user_id"], json!(0));
        assert!(
            body.get("group_id").is_none(),
            "私聊分支不能带 group_id：{body}"
        );

        // 数字 message_type 且群号也缺 ⇒ 才是真正落到 user_id=0 的私聊。
        let (endpoint, body) =
            translate_action("send_msg", &json!({"message_type": 0, "message": []}))
                .expect("translated");
        assert_eq!(endpoint, "send_private_message");
        assert_eq!(body["user_id"], json!(0));

        // 显式字符串 group 优先于推断，即使 group_id 为 0。
        let (endpoint, body) =
            translate_action("send_msg", &json!({"message_type": "group", "message": []}))
                .expect("translated");
        assert_eq!(endpoint, "send_group_message");
        assert_eq!(body["group_id"], json!(0));
    }

    #[test]
    fn get_msg_resolves_private_peer_and_names_message_type_in_the_error() {
        // 症状：查私聊消息时被当成群消息查 ⇒ 查不到 ⇒ 用户"引用一条消息让机器人看"失败。
        // 另外错误信息要带上 message_type 便于定位是哪个调用方没给对端号。
        let (endpoint, body) =
            translate_action("get_msg", &json!({"user_id": 7i64, "message_id": 9i64}))
                .expect("translated");
        assert_eq!(endpoint, "get_message");
        assert_eq!(body["message_scene"], "friend");
        assert_eq!(body["peer_id"], json!(7));
        assert_eq!(body["message_seq"], json!(9));

        let err = translate_action(
            "get_msg",
            &json!({"message_type": "group", "message_id": 9i64}),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "cannot resolve milky peer: neither group_id nor user_id is set (message_type='group')"
        );

        // group_id 传 0 与缺失等价 ⇒ 同样落回 user_id / 报错。
        let err = translate_action("get_msg", &json!({"group_id": 0i64, "message_id": 9i64}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("neither group_id nor user_id is set"), "{err}");
    }

    #[test]
    fn upload_group_file_derives_name_from_uri_and_keeps_query_string() {
        // 症状：客户端只给 file 不给 name 时，文件名从 URI 末段取；取错 ⇒ 对方收到
        // "a.zip?t=1" 这种带查询串的文件名，或彻底空文件名而无法保存。钉住现状。
        let (endpoint, body) = translate_action(
            "upload_group_file",
            &json!({"group_id": 42i64, "file": "https://cdn/p/a.zip?t=1"}),
        )
        .expect("translated");
        assert_eq!(endpoint, "upload_group_file");
        assert_eq!(body["file_uri"], "https://cdn/p/a.zip?t=1");
        assert_eq!(body["file_name"], "a.zip?t=1");

        let (_, body) = translate_action(
            "upload_group_file",
            &json!({"group_id": 42i64, "file": "/data/x/b.bin"}),
        )
        .expect("translated");
        assert_eq!(body["file_uri"], "file:///data/x/b.bin");
        assert_eq!(body["file_name"], "b.bin");

        // 本地路径带尾斜杠时末段仍取自去掉斜杠后的路径。
        let (_, body) = translate_action(
            "upload_group_file",
            &json!({"group_id": 42i64, "file": "/data/x/", "name": "given.bin"}),
        )
        .expect("显式 name 优先");
        assert_eq!(body["file_name"], "given.bin");

        // 既无 file 也无 url：file_uri 与 file_name 都是空串（钉住现状，本地不拦）。
        let (_, body) =
            translate_action("upload_group_file", &json!({"group_id": 42i64})).expect("translated");
        assert_eq!(body["file_uri"], "");
        assert_eq!(body["file_name"], "");
    }

    #[test]
    fn read_only_and_profile_actions_map_their_ids() {
        // 症状：这几个 action 此前无人看守；若群号/用户号丢失，用户看到的是
        // "查群成员永远返回同一个群"或"查资料报参数错误"。
        let cases = [
            (
                "get_group_info",
                json!({"group_id": 5i64}),
                "get_group_info",
                "/group_id",
            ),
            (
                "get_group_member_list",
                json!({"group_id": 6i64}),
                "get_group_member_list",
                "/group_id",
            ),
            (
                "get_group_member_info",
                json!({"group_id": 7i64, "user_id": 8i64}),
                "get_group_member_info",
                "/user_id",
            ),
            (
                "get_stranger_info",
                json!({"user_id": 9i64}),
                "get_user_profile",
                "/user_id",
            ),
        ];
        for (action, params, endpoint, pointer) in cases {
            let (got_endpoint, body) = translate_action(action, &params).expect(action);
            assert_eq!(got_endpoint, endpoint, "action={action}");
            let found = body
                .pointer(pointer)
                .unwrap_or_else(|| panic!("{action}: 缺少 {pointer}，body={body}"))
                .clone();
            let want = params.pointer(pointer).expect("param present").clone();
            assert_eq!(found, want, "action={action} body={body}");
        }
    }

    #[test]
    fn card_and_title_params_accept_numbers_while_reason_string_field_does_not() {
        // 症状：两个取值助手对**数字**的处理相反 —— `param_string` 会把数字转成字符串，
        // `str_field` 会把数字当成"没有这个字段"。混用会让"改群名片为数字"这类调用
        // 静默写入空串（用户看到名片被清空）。这里把不对称本身钉住。
        let (_, body) = translate_action(
            "set_group_card",
            &json!({"group_id": 1i64, "user_id": 2i64, "card": 123}),
        )
        .expect("translated");
        assert_eq!(body["card"], "123", "param_string 要接受数字");

        let (_, body) = translate_action(
            "set_group_special_title",
            &json!({"group_id": 1i64, "user_id": 2i64, "special_title": 456}),
        )
        .expect("translated");
        assert_eq!(body["special_title"], "456");

        // 同一形态走 str_field 则变成空串。
        let event = translate_event(
            &json!({"event_type": "bot_offline", "data": {"reason": 7}}),
            0,
        )
        .expect("translated");
        assert_eq!(
            event["comment"], "bot offline: ",
            "str_field 不认数字，reason 丢失"
        );
    }

    #[test]
    fn string_message_is_sent_as_one_text_segment_and_cq_codes_stay_literal() {
        // 症状：OneBot 允许 `message` 传纯字符串。若这里当成空 ⇒ 用户"发一句话"
        // 机器人静默不回；若这里去解析 CQ 码 ⇒ 用户想发的字面 `[CQ:...]` 内容丢失。
        let (_, body) = translate_action(
            "send_group_msg",
            &json!({"group_id": 1i64, "message": "hello"}),
        )
        .expect("translated");
        assert_eq!(
            body["message"],
            json!([{"type": "text", "data": {"text": "hello"}}])
        );

        let (_, body) = translate_action(
            "send_group_msg",
            // 注意：本模块的字面量与注释里都不要放**不配平的花括号**。
            // `verify-prod-untouched.py` 的 cfg-test 剥离器按字符配平大括号、
            // 不识别字符串与注释，单个左括号或右括号都会让它提前结束剥离，
            // 进而把本模块尾部误判成生产代码改动。
            &json!({"group_id": 1i64, "message": "[CQ:at,qq=1]"}),
        )
        .expect("translated");
        assert_eq!(
            body["message"],
            json!([{"type": "text", "data": {"text": "[CQ:at,qq=1]"}}]),
            "字符串里的 CQ 码不能当语法解析"
        );

        // message 缺失 / 类型不对时是空数组，而不是 null。
        let (_, body) =
            translate_action("send_group_msg", &json!({"group_id": 1i64})).expect("translated");
        assert_eq!(body["message"], json!([]));
    }
}
