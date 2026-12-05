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
