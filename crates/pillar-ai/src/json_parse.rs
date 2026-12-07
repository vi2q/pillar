//! Port of packages/ai/src/utils/json-parse.ts (pi v0.84.3).
//!
//! Repairs malformed JSON string literals (raw control characters, invalid
//! escapes) and parses potentially incomplete JSON during streaming,
//! returning the partially-parsed value.
//!
//! divergence: upstream delegates partial parsing to the `partial-json`
//! package. The port implements a small recursive scanner that closes open
//! strings/containers; exotic partial-json edge cases (e.g. `+Infinity`)
//! fall back to an empty object just like upstream's final catch.

use std::borrow::Cow;

use serde_json::{Map, Value};

#[inline]
fn is_valid_json_escape(b: u8) -> bool {
    matches!(
        b,
        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' | b'u'
    )
}

#[inline]
fn push_escaped_control_byte(out: &mut String, b: u8) {
    match b {
        0x08 => out.push_str("\\b"),
        0x0c => out.push_str("\\f"),
        b'\n' => out.push_str("\\n"),
        b'\r' => out.push_str("\\r"),
        b'\t' => out.push_str("\\t"),
        other => {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let buf = [
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(other >> 4) as usize],
                HEX[(other & 0x0f) as usize],
            ];
            if let Ok(s) = std::str::from_utf8(&buf) {
                out.push_str(s);
            }
        }
    }
}

/// Byte-level copy-on-write repair: all JSON syntax/escape/control bytes are
/// ASCII (< 0x80), so scanning UTF-8 bytes directly is exact and avoids any
/// allocation when no repair is needed.
fn repair_json_cow(json: &str) -> Cow<'_, str> {
    let bytes = json.as_bytes();
    let mut repaired: Option<String> = None;
    let mut last_copied = 0usize;
    let mut in_string = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];

        if !in_string {
            if b == b'"' {
                in_string = true;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = false;
            i += 1;
            continue;
        }

        if b == b'\\' {
            let Some(&next) = bytes.get(i + 1) else {
                let out = repaired.get_or_insert_with(|| String::with_capacity(json.len() + 16));
                out.push_str(&json[last_copied..i]);
                out.push_str("\\\\");
                i += 1;
                last_copied = i;
                continue;
            };

            if next == b'u'
                && bytes
                    .get(i + 2..i + 6)
                    .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
            {
                i += 6;
                continue;
            }

            if is_valid_json_escape(next) {
                i += 2;
                continue;
            }

            let out = repaired.get_or_insert_with(|| String::with_capacity(json.len() + 16));
            out.push_str(&json[last_copied..i]);
            out.push_str("\\\\");
            i += 1;
            last_copied = i;
            continue;
        }

        if b <= 0x1f {
            let out = repaired.get_or_insert_with(|| String::with_capacity(json.len() + 16));
            out.push_str(&json[last_copied..i]);
            push_escaped_control_byte(out, b);
            i += 1;
            last_copied = i;
            continue;
        }

        i += 1;
    }

    match repaired {
        Some(mut out) => {
            out.push_str(&json[last_copied..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(json),
    }
}

/// Repairs malformed JSON string literals by escaping raw control characters
/// inside strings and doubling backslashes before invalid escape characters.
pub fn repair_json(json: &str) -> String {
    repair_json_cow(json).into_owned()
}

fn parse_json(json: &str) -> Option<Value> {
    serde_json::from_str(json).ok()
}

/// Parse JSON, falling back to [`repair_json`] when the raw parse fails.
pub fn parse_json_with_repair(json: &str) -> Option<Value> {
    parse_json(json).or_else(|| match repair_json_cow(json) {
        Cow::Owned(repaired) => parse_json(&repaired),
        Cow::Borrowed(_) => None,
    })
}

/// Close unterminated strings/containers of a truncated JSON document.
fn close_partial_json(json: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
    let mut inline_stack = [0u8; 32];
    let mut inline_len = 0usize;
    let mut overflow_stack: Vec<u8> = Vec::new();

    for &b in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                if !overflow_stack.is_empty() {
                    overflow_stack.push(b);
                } else if inline_len < inline_stack.len() {
                    inline_stack[inline_len] = b;
                    inline_len += 1;
                } else {
                    overflow_stack.reserve(inline_stack.len() + 16);
                    overflow_stack.extend_from_slice(&inline_stack);
                    overflow_stack.push(b);
                }
            }
            b'}' | b']' => {
                if !overflow_stack.is_empty() {
                    overflow_stack.pop();
                } else {
                    inline_len = inline_len.saturating_sub(1);
                }
            }
            _ => {}
        }
    }

    let stack: &[u8] = if overflow_stack.is_empty() {
        &inline_stack[..inline_len]
    } else {
        &overflow_stack
    };

    if stack.is_empty() && !in_string {
        return None;
    }

    let mut append_quote = false;
    let mut append_null = false;
    let base = if in_string {
        append_quote = true;
        // A dangling escape before the cut would make the closing quote an
        // escaped quote; drop that trailing ASCII backslash directly.
        if escaped {
            &json[..json.len() - 1]
        } else {
            json
        }
    } else {
        let trimmed = json.trim_end();
        if trimmed.ends_with(',') {
            trimmed.trim_end_matches(',')
        } else if trimmed.ends_with(':') {
            append_null = true;
            trimmed
        } else {
            json
        }
    };

    let extra = usize::from(append_quote) + if append_null { 4 } else { 0 } + stack.len();
    let mut repaired = String::with_capacity(base.len() + extra);
    repaired.push_str(base);
    if append_quote {
        repaired.push('"');
    } else if append_null {
        repaired.push_str("null");
    }
    for &open in stack.iter().rev() {
        repaired.push(if open == b'{' { '}' } else { ']' });
    }
    Some(repaired)
}

fn partial_parse(json: &str) -> Option<Value> {
    let closed = close_partial_json(json)?;
    parse_json(&closed)
}

/// Attempts to parse potentially incomplete JSON during streaming. Always
/// returns a valid value, even if the JSON is incomplete (empty object on
/// total failure, matching upstream).
pub fn parse_streaming_json(partial_json: Option<&str>) -> Value {
    let Some(partial_json) = partial_json else {
        return Value::Object(Map::new());
    };
    if partial_json.trim().is_empty() {
        return Value::Object(Map::new());
    }

    if let Some(value) = parse_json(partial_json) {
        return value;
    }
    // Most streaming chunks are simply truncated valid JSON: try closing
    // containers before running repair so clean chunks skip repair scanning.
    if let Some(value) = partial_parse(partial_json) {
        return value;
    }
    if let Cow::Owned(repaired) = repair_json_cow(partial_json) {
        if let Some(value) = parse_json(&repaired) {
            return value;
        }
        if let Some(value) = partial_parse(&repaired) {
            return value;
        }
    }
    Value::Object(Map::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_json_handles_escapes_controls_and_utf8_zero_alloc_when_clean() {
        let clean = r#"{"k":"hello \n \t \" \\ \/ \b \f \r \u0041 日本語"}"#;
        assert!(matches!(repair_json_cow(clean), Cow::Borrowed(_)));
        assert_eq!(repair_json(clean), clean);

        let dirty = "{\"a\":\"line1\n\t\x01\\a\\日\\u12\"}";
        assert_eq!(
            repair_json(dirty),
            "{\"a\":\"line1\\n\\t\\u0001\\\\a\\\\日\\u12\"}"
        );

        assert_eq!(repair_json("\"trailing\\"), "\"trailing\\\\");
    }

    #[test]
    fn streaming_json_closes_truncated_malformed_and_deeply_nested_inputs() {
        assert_eq!(parse_streaming_json(None), serde_json::json!({}));
        assert_eq!(parse_streaming_json(Some("   ")), serde_json::json!({}));
        assert_eq!(
            parse_streaming_json(Some(r#"{"a":"hel"#)),
            serde_json::json!({ "a": "hel" })
        );
        assert_eq!(
            parse_streaming_json(Some(r#"{"a":"hel\"#)),
            serde_json::json!({ "a": "hel" })
        );
        assert_eq!(
            parse_streaming_json(Some(r#"{"a":1,"b":"#)),
            serde_json::json!({ "a": 1, "b": null })
        );
        assert_eq!(
            parse_streaming_json(Some(r#"{"a":1,"#)),
            serde_json::json!({ "a": 1 })
        );
        assert_eq!(
            parse_streaming_json(Some("{\"a\":\"line1\nline2")),
            serde_json::json!({ "a": "line1\nline2" })
        );
        assert_eq!(
            parse_streaming_json(Some("{\"a\":\"c:\\foo\\bar\"}")),
            serde_json::json!({ "a": "c:\u{000c}oo\u{0008}ar" })
        );
        assert_eq!(
            parse_streaming_json(Some("{\"a\":\"c:\\src\\main.rs\"}")),
            serde_json::json!({ "a": "c:\\src\\main.rs" })
        );

        // Deep nesting (> 32) exercises the overflow stack in close_partial_json.
        let deep = format!("{}1", "[".repeat(40));
        let parsed = parse_streaming_json(Some(&deep));
        let mut cur = &parsed;
        for _ in 0..40 {
            cur = &cur.as_array().unwrap()[0];
        }
        assert_eq!(cur, &serde_json::json!(1));
    }
}
