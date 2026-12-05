//! Satori 消息元素模型（XHTML 风格字符串语法的编解码）。
//!
//! 与 `@satorijs/element@3.2.0` 对齐的三条关键事实：
//!
//! 1. [`Element::attrs`] 的值**一律是字符串**。布尔语义靠字符串 `"true"` / `"false"`
//!    表达（序列化为只有一个属性名的 ` key` 与 ` no-key`），不要改成 `Value`。
//! 2. `type == "text"` 且带 `content` 属性时，序列化结果是**转义后的纯文本**，
//!    不会出现 `<text>` 标签。
//! 3. `children` 为空时输出自闭合形式 `<tag .../>`。
//!
//! 转义方向必须严格：编码时单遍扫描（`&` 先转，天然不会被二次转义）；解码时
//! 单遍扫描，并对 `&#x26;` 特判**不还原**，避免把 `&amp;lt;` 之类还原成 `<` 后再被
//! 下一轮编码误解。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// Satori 消息元素。
///
/// 例如 `<at id="123" name="喵"/>` 对应
/// `Element { r#type: "at", attrs: {"id": "123", "name": "喵"}, children: [] }`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Element {
    /// 元素类型（`text` / `at` / `img` / `reply` / `quote` / `br` …）。
    pub r#type: String,
    /// 属性，键为 camelCase，值一律为字符串。
    pub attrs: BTreeMap<String, String>,
    /// 子元素。
    pub children: Vec<Element>,
}

impl Element {
    /// 新建无属性的元素。
    pub fn new(r#type: impl Into<String>) -> Self {
        Self {
            r#type: r#type.into(),
            attrs: BTreeMap::new(),
            children: Vec::new(),
        }
    }

    /// 纯文本元素：`type == "text"` + `content` 属性。
    pub fn text(content: impl Into<String>) -> Self {
        let mut attrs = BTreeMap::new();
        attrs.insert("content".to_string(), content.into());
        Self {
            r#type: "text".to_string(),
            attrs,
            children: Vec::new(),
        }
    }

    /// 带一个属性的元素。
    pub fn with_attr(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attrs.insert(key.into(), value.into());
        self
    }

    /// 追加一个子元素（构建器）。
    pub fn with_child(mut self, child: Element) -> Self {
        self.children.push(child);
        self
    }

    /// 纯文本元素的文本内容（非 text 元素返回 `None`）。
    pub fn as_text(&self) -> Option<&str> {
        if self.r#type == "text" {
            self.attrs.get("content").map(String::as_str)
        } else {
            None
        }
    }

    /// 按 Satori 规则序列化为 XHTML 片段。
    pub fn to_xhtml(&self) -> String {
        let mut out = String::new();
        self.write_xhtml(&mut out);
        out
    }

    fn write_xhtml(&self, out: &mut String) {
        // 文本元素直接输出转义后的正文（此处不转义引号，与 `Element.escape` 默认一致）。
        if let (true, Some(content)) = (self.r#type == "text", self.attrs.get("content")) {
            out.push_str(&escape(content, false));
            return;
        }
        out.push('<');
        out.push_str(&self.r#type);
        for (key, value) in &self.attrs {
            let key = hyphenate(key);
            // 布尔真：只输出属性名；布尔假：`no-` 前缀。
            if value == "true" {
                out.push(' ');
                out.push_str(&key);
            } else if value == "false" {
                out.push_str(" no-");
                out.push_str(&key);
            } else {
                out.push(' ');
                out.push_str(&key);
                out.push_str("=\"");
                out.push_str(&escape(value, true));
                out.push('"');
            }
        }
        if self.children.is_empty() {
            out.push_str("/>");
            return;
        }
        out.push('>');
        for child in &self.children {
            child.write_xhtml(out);
        }
        out.push_str("</");
        out.push_str(&self.r#type);
        out.push('>');
    }
}

impl fmt::Display for Element {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_xhtml())
    }
}

impl Serialize for Element {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("Element", 3)?;
        s.serialize_field("type", &self.r#type)?;
        s.serialize_field("attrs", &self.attrs)?;
        s.serialize_field("children", &self.children)?;
        s.end()
    }
}

impl<'de> Deserialize<'de> for Element {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(RawElement::deserialize(deserializer)?.into_element())
    }
}

/// 反序列化中间层：`attrs` 先收成 `Value`，再按 JS 的 `'' + value` 语义归一化成
/// 字符串，容忍部分适配器发数字/布尔值。
#[derive(Deserialize)]
struct RawElement {
    #[serde(rename = "type", default)]
    r#type: String,
    #[serde(default)]
    attrs: BTreeMap<String, Value>,
    #[serde(default)]
    children: Vec<RawElement>,
}

impl RawElement {
    fn into_element(self) -> Element {
        Element {
            r#type: self.r#type,
            attrs: self
                .attrs
                .into_iter()
                .map(|(key, value)| (key, js_attr_string(&value)))
                .collect(),
            children: self.children.into_iter().map(Self::into_element).collect(),
        }
    }
}

/// 把 Satori 对象形态的属性值按 JS 的 `'' + value` 语义转成字符串。
///
/// 部分适配器会在 `attrs` 里发数字或布尔值，`stringify` 前必须先归一化。
fn js_attr_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return i.to_string();
            }
            if let Some(u) = n.as_u64() {
                return u.to_string();
            }
            let f = n.as_f64().unwrap_or(0.0);
            // JS 对整数值浮点打印不带 `.0`。
            if f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{}", f as i64)
            } else {
                f.to_string()
            }
        }
        other => other.to_string(),
    }
}

/// 把元素列表序列化为 Satori 消息字符串。
pub fn stringify(elements: &[Element]) -> String {
    let mut out = String::new();
    for element in elements {
        element.write_xhtml(&mut out);
    }
    out
}

/// 把 Satori 消息字符串解析为元素列表。
///
/// 解析对残缺输入宽容：多余的 `<` 当作正文，没有闭合的标签按已读内容收尾，
/// 不 panic、不丢正文。
pub fn parse(source: &str) -> Vec<Element> {
    if source.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = source.chars().collect();
    let mut pos = 0usize;
    parse_nodes(&chars, &mut pos)
}

fn parse_nodes(chars: &[char], pos: &mut usize) -> Vec<Element> {
    let mut out: Vec<Element> = Vec::new();
    let mut text = String::new();

    while *pos < chars.len() {
        let ch = chars[*pos];
        if ch == '<' {
            if chars.get(*pos + 1) == Some(&'/') {
                // 闭合标签：冲刷正文后返回（父层继续消费）。
                let mut i = *pos + 2;
                while i < chars.len() && chars[i] != '>' {
                    i += 1;
                }
                *pos = if i < chars.len() { i + 1 } else { chars.len() };
                flush_text(&mut out, &mut text);
                return out;
            }
            match parse_open_tag(chars, pos) {
                Some((element, self_closing)) => {
                    flush_text(&mut out, &mut text);
                    if self_closing {
                        out.push(element);
                    } else {
                        let children = parse_nodes(chars, pos);
                        out.push(Element {
                            children,
                            ..element
                        });
                    }
                }
                None => {
                    // 孤立的 `<`：当正文。
                    text.push('<');
                    *pos += 1;
                }
            }
        } else {
            text.push(ch);
            *pos += 1;
        }
    }
    flush_text(&mut out, &mut text);
    out
}

fn flush_text(out: &mut Vec<Element>, text: &mut String) {
    if text.is_empty() {
        return;
    }
    out.push(Element::text(unescape(text)));
    text.clear();
}

/// 解析一个起始标签。返回 `(元素, 是否自闭合)`；返回 `None` 表示这不是一个合法标签。
fn parse_open_tag(chars: &[char], pos: &mut usize) -> Option<(Element, bool)> {
    let len = chars.len();
    let mut i = *pos + 1;
    let mut tag = String::new();
    while i < len && !chars[i].is_whitespace() && chars[i] != '>' && chars[i] != '/' {
        tag.push(chars[i]);
        i += 1;
    }
    if tag.is_empty() {
        return None;
    }
    let mut attrs: BTreeMap<String, String> = BTreeMap::new();

    loop {
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            // 输入在标签里结束：按已读内容收尾。
            *pos = i;
            return Some((Element::open(tag, attrs), false));
        }
        if chars[i] == '>' {
            i += 1;
            *pos = i;
            return Some((Element::open(tag, attrs), false));
        }
        if chars[i] == '/' {
            i += 1;
            if i < len && chars[i] == '>' {
                i += 1;
            }
            *pos = i;
            return Some((Element::open(tag, attrs), true));
        }

        // 属性名
        let mut key = String::new();
        while i < len
            && !chars[i].is_whitespace()
            && chars[i] != '='
            && chars[i] != '>'
            && chars[i] != '/'
        {
            key.push(chars[i]);
            i += 1;
        }
        if key.is_empty() {
            i += 1;
            continue;
        }
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i < len && chars[i] == '=' {
            i += 1;
            while i < len && chars[i].is_whitespace() {
                i += 1;
            }
            let mut value = String::new();
            if i < len && (chars[i] == '"' || chars[i] == '\'') {
                let quote = chars[i];
                i += 1;
                while i < len && chars[i] != quote {
                    value.push(chars[i]);
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            } else {
                while i < len
                    && !chars[i].is_whitespace()
                    && chars[i] != '>'
                    && chars[i] != '/'
                {
                    value.push(chars[i]);
                    i += 1;
                }
            }
            attrs.insert(camelize(&key), unescape(&value));
        } else if let Some(rest) = key.strip_prefix("no-") {
            attrs.insert(camelize(rest), "false".to_string());
        } else {
            attrs.insert(camelize(&key), "true".to_string());
        }
    }
}

impl Element {
    /// 以已解析好的属性构造一个无子元素的标签。
    fn open(r#type: String, attrs: BTreeMap<String, String>) -> Self {
        Self {
            r#type,
            attrs,
            children: Vec::new(),
        }
    }
}

/// 转义：`&` → `&amp;`、`<` → `&lt;`、`>` → `&gt;`，`inline == true` 时再加
/// `"` → `&quot;`（属性值场景）。
///
/// 单遍扫描保证 `&` 只被编码一次。
pub fn escape(source: &str, inline: bool) -> String {
    let mut out = String::with_capacity(source.len());
    for ch in source.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if inline => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

/// 反转义，单遍扫描。
///
/// `&#x26;` 特判为**不还原**（保持字面量），这是 Satori 官方实现为避免
/// “反转义得到 `&` 再被重新转义”而保留的行为。
pub fn unescape(source: &str) -> String {
    if !source.contains('&') {
        return source.to_string();
    }
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        if let Some(semi) = tail.find(';') {
            let entity = &tail[1..semi];
            if let Some(replacement) = decode_entity(entity) {
                out.push_str(&replacement);
                rest = &tail[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

fn decode_entity(entity: &str) -> Option<Cow<'static, str>> {
    let named = match entity {
        "amp" => Some("&"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "quot" => Some("\""),
        _ => None,
    };
    if let Some(s) = named {
        return Some(Cow::Borrowed(s));
    }
    let digits = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X"));
    let (digits, radix) = match digits {
        Some(hex) => (hex, 16),
        None => (entity.strip_prefix('#')?, 10),
    };
    let code = u32::from_str_radix(digits, radix).ok()?;
    // 只有十六进制写法 `&#x26;` 特判为**不还原**（JS 实现里就是这么写死的），
    // 十进制 `&#38;` 仍还原成 `&`，避免二次转义。
    if radix == 16 && code == 0x26 {
        return Some(Cow::Owned("&#x26;".to_string()));
    }
    char::from_u32(code).map(|c| Cow::Owned(c.to_string()))
}

/// camelCase → kebab-case（Satori 属性名的线上写法）。
pub fn hyphenate(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for (index, ch) in source.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if index > 0 {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch == '_' || ch == ' ' {
            out.push('-');
        } else {
            out.push(ch);
        }
    }
    out
}

/// kebab-case → camelCase（解析线上属性名时使用）。
pub fn camelize(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut upper_next = false;
    for ch in source.chars() {
        if ch == '-' || ch == '_' {
            upper_next = true;
            continue;
        }
        if upper_next {
            out.extend(ch.to_uppercase());
            upper_next = false;
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_escaped() {
        let elements = vec![Element::text("a<b>&c")];
        assert_eq!(stringify(&elements), "a&lt;b&gt;&amp;c");
    }

    #[test]
    fn text_with_quotes_keeps_quotes_unless_inline() {
        assert_eq!(stringify(&[Element::text(r#"say "hi""#)]), r#"say "hi""#);
        assert_eq!(escape(r#"say "hi""#, true), "say &quot;hi&quot;");
    }

    #[test]
    fn at_element_roundtrip() {
        let elements = parse(r#"<at id="1"/>"#);
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].r#type, "at");
        assert_eq!(elements[0].attrs.get("id").map(String::as_str), Some("1"));
        assert!(elements[0].children.is_empty());
        // 自闭合判定：无 children 必须是 `<at id="1"/>`
        assert_eq!(stringify(&elements), r#"<at id="1"/>"#);
    }

    #[test]
    fn nested_children_roundtrip() {
        let source = r#"<message id="9">先<at id="2"/>后</message>"#;
        let elements = parse(source);
        assert_eq!(elements.len(), 1);
        let root = &elements[0];
        assert_eq!(root.r#type, "message");
        assert_eq!(root.children.len(), 3);
        assert_eq!(root.children[0].as_text(), Some("先"));
        assert_eq!(root.children[1].r#type, "at");
        assert_eq!(root.children[2].as_text(), Some("后"));
        assert_eq!(stringify(&elements), source);
    }

    #[test]
    fn boolean_attrs_true_and_false() {
        let mut el = Element::new("at").with_attr("id", "5").with_attr("attach", "true");
        // attrs 是 BTreeMap，属性顺序按 key 字典序（确定性输出）。
        assert_eq!(el.to_xhtml(), r#"<at attach id="5"/>"#);
        el.attrs.insert("attach".into(), "false".into());
        assert_eq!(el.to_xhtml(), r#"<at no-attach id="5"/>"#);

        let parsed = parse(r#"<at attach id="5" no-bold/>"#);
        assert_eq!(parsed[0].attrs.get("attach").map(String::as_str), Some("true"));
        assert_eq!(parsed[0].attrs.get("bold").map(String::as_str), Some("false"));
    }

    #[test]
    fn escaped_lt_roundtrip_is_not_double_escaped() {
        let first = stringify(&[Element::text("<hi>")]);
        assert_eq!(first, "&lt;hi&gt;");
        let parsed = parse(&first);
        assert_eq!(parsed[0].as_text(), Some("<hi>"));
        assert_eq!(stringify(&parsed), first);
        // `&amp;lt;` 只还原一层
        assert_eq!(unescape("&amp;lt;"), "&lt;");
        // `&#x26;` 特判不还原
        assert_eq!(unescape("&#x26;"), "&#x26;");
        assert_eq!(unescape("&#38;"), "&");
    }

    #[test]
    fn attr_value_with_quote_and_gt_roundtrip() {
        let el = Element::new("img").with_attr("src", r#"http://a/b?c="d">e"#);
        let text = el.to_xhtml();
        assert!(!text.contains(r#"">e"#), "quotes must be escaped: {text}");
        let parsed = parse(&text);
        assert_eq!(
            parsed[0].attrs.get("src").map(String::as_str),
            Some(r#"http://a/b?c="d">e"#)
        );
    }

    #[test]
    fn self_closing_detection() {
        // 无 children → 自闭合
        assert_eq!(Element::new("br").to_xhtml(), "<br/>");
        // 有 children（哪怕只是空文本）→ 成对标签
        let with_text = Element::new("div").with_child(Element::text(""));
        assert_eq!(with_text.to_xhtml(), "<div></div>");
    }

    #[test]
    fn hyphenate_and_camelize() {
        assert_eq!(hyphenate("createdAt"), "created-at");
        assert_eq!(hyphenate("id"), "id");
        assert_eq!(camelize("created-at"), "createdAt");
        assert_eq!(camelize("is_bot"), "isBot");
    }

    #[test]
    fn parse_tolerates_broken_input() {
        assert!(parse("").is_empty());
        assert!(parse("plain").len() == 1);
        let broken = parse("<at id=\"1\"");
        assert_eq!(broken[0].r#type, "at");
        // 孤立 `<` 保留为正文
        let stray = parse("a < b");
        assert_eq!(stray[0].as_text(), Some("a < b"));
    }

    #[test]
    fn deserialize_accepts_non_string_attrs() {
        let element: Element =
            serde_json::from_value(serde_json::json!({"type":"at","attrs":{"id":1},"children":[]}))
                .expect("deserialize");
        assert_eq!(element.attrs.get("id").map(String::as_str), Some("1"));

        let nested: Element = serde_json::from_value(
            serde_json::json!({"type":"message","attrs":{},"children":[{"type":"text","attrs":{"content":"hi"}}]}),
        )
        .expect("deserialize nested");
        assert_eq!(nested.children[0].as_text(), Some("hi"));

        // 缺字段也要能解析
        let minimal: Element = serde_json::from_value(serde_json::json!({"type":"br"}))
            .expect("deserialize minimal");
        assert!(minimal.attrs.is_empty());
    }
}
