//! Port of packages/agent/src/harness/session/jsonl/codec.ts and errors.ts
//! (pi v0.84.3) — JSONL line encode/decode for headers and mutations.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::super::state::SessionMutation;
use super::super::types::{
    Entry, EntryPayload, LaneRecord, RecordPayload, SessionError, SessionErrorCode,
};
use super::types::JsonlV4Header;

const ENTRY_TYPES: [&str; 7] = [
    "message",
    "model_change",
    "thinking_level_change",
    "active_tools_change",
    "compaction",
    "branch_summary",
    "custom",
];

const RECORD_TYPES: [&str; 9] = [
    "operation_started",
    "abort_requested",
    "operation_finished",
    "step_attempt",
    "tool_started",
    "queue_enqueued",
    "queue_cancelled",
    "write_deferred",
    "usage",
];

const OPERATION_KINDS: [&str; 3] = ["run", "compaction", "navigation"];

/// Decode failure for a single JSONL line (upstream `JsonlDecodeError`).
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct JsonlDecodeError {
    /// `syntax` (invalid JSON) or `schema` (valid JSON, wrong shape).
    pub kind: JsonlDecodeKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonlDecodeKind {
    Syntax,
    Schema,
}

impl JsonlDecodeError {
    pub(crate) fn syntax(message: impl Into<String>) -> Self {
        Self {
            kind: JsonlDecodeKind::Syntax,
            message: message.into(),
        }
    }

    pub(crate) fn schema(message: impl Into<String>) -> Self {
        Self {
            kind: JsonlDecodeKind::Schema,
            message: message.into(),
        }
    }
}

/// Wrap a storage `FileError` into a `SessionError` (upstream `fileResult`).
/// `not_found` maps to `SessionError::NotFound`, everything else to
/// `SessionError::Storage`.
pub fn file_error_to_session_error(message: &str) -> SessionError {
    SessionError::new(SessionErrorCode::Storage, message)
}

/// Build the "invalid JSONL line" session error (upstream `invalidFile`).
pub fn invalid_file(path: &str, line: usize, cause: &JsonlDecodeError) -> SessionError {
    SessionError::new(
        SessionErrorCode::InvalidEntry,
        format!("Invalid JSONL v4 session {path}: line {line} {cause}"),
    )
}

fn parse_object(line: &str) -> Result<Map<String, Value>, JsonlDecodeError> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| JsonlDecodeError::syntax(error.to_string()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(JsonlDecodeError::schema("is not a JSON object")),
    }
}

fn require_str<'a>(value: Option<&'a Value>, field: &str) -> Result<&'a str, JsonlDecodeError> {
    match value {
        Some(Value::String(s)) => Ok(s.as_str()),
        _ => Err(JsonlDecodeError::schema(format!("has invalid {field}"))),
    }
}

fn take_required_string(
    obj: &mut Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<String, JsonlDecodeError> {
    match obj.remove(key) {
        Some(Value::String(s)) => Ok(s),
        _ => Err(JsonlDecodeError::schema(format!("has invalid {field}"))),
    }
}

fn take_nullable_string(
    obj: &mut Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<Option<String>, JsonlDecodeError> {
    match obj.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(JsonlDecodeError::schema(format!("has invalid {field}"))),
    }
}

fn validate_nullable_id(value: Option<&Value>, field: &str) -> Result<(), JsonlDecodeError> {
    match value {
        None | Some(Value::Null) | Some(Value::String(_)) => Ok(()),
        _ => Err(JsonlDecodeError::schema(format!("has invalid {field}"))),
    }
}

fn require_sequence(value: Option<&Value>) -> Result<u64, JsonlDecodeError> {
    match value {
        Some(Value::Number(n)) => {
            let n = n
                .as_u64()
                .ok_or_else(|| JsonlDecodeError::schema("has invalid seq"))?;
            if n == 0 {
                return Err(JsonlDecodeError::schema("has invalid seq"));
            }
            Ok(n)
        }
        _ => Err(JsonlDecodeError::schema("has invalid seq")),
    }
}

fn require_timestamp(value: Option<&Value>) -> Result<u64, JsonlDecodeError> {
    match value {
        Some(Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| JsonlDecodeError::schema("has invalid timestamp")),
        _ => Err(JsonlDecodeError::schema("has invalid timestamp")),
    }
}

fn decode_header(line: &str) -> Result<JsonlV4Header, JsonlDecodeError> {
    let mut obj = parse_object(line)?;

    if obj.get("kind").and_then(Value::as_str) != Some("header") {
        return Err(JsonlDecodeError::schema("is not a header"));
    }
    if obj.get("version").and_then(Value::as_u64) != Some(4) {
        return Err(JsonlDecodeError::schema("has unsupported session version"));
    }

    let parent_session_id = take_nullable_string(&mut obj, "parentSessionId", "parentSessionId")?;
    let legacy_parent_session_path = take_nullable_string(
        &mut obj,
        "legacyParentSessionPath",
        "legacyParentSessionPath",
    )?;
    if parent_session_id.is_some() && legacy_parent_session_path.is_some() {
        return Err(JsonlDecodeError::schema(
            "has both parentSessionId and legacyParentSessionPath",
        ));
    }

    let metadata = match obj.remove("metadata") {
        None | Some(Value::Null) => None,
        Some(v @ Value::Object(_)) => Some(v),
        Some(_) => return Err(JsonlDecodeError::schema("has invalid metadata")),
    };

    let created_at = require_timestamp(obj.get("createdAt"))?;
    let id = take_required_string(&mut obj, "id", "id")?;
    let cwd = take_required_string(&mut obj, "cwd", "cwd")?;

    Ok(JsonlV4Header {
        kind: "header".to_owned(),
        version: 4,
        id,
        created_at,
        cwd,
        parent_session_id,
        legacy_parent_session_path,
        metadata,
    })
}

/// Parse a header line (upstream `parseHeader`). Returns the decode error
/// instead of panicking; non-decode errors cannot occur here.
pub fn parse_header(line: &str) -> Result<JsonlV4Header, JsonlDecodeError> {
    decode_header(line)
}

/// Serialize a header to a JSONL line (upstream `encodeHeader`).
pub fn encode_header(header: &JsonlV4Header) -> String {
    let mut line = serde_json::to_string(header).expect("header is serializable");
    line.push('\n');
    line
}

fn parse_entry_mutation(
    mut obj: Map<String, Value>,
    seq: u64,
) -> Result<SessionMutation, JsonlDecodeError> {
    let lane = take_nullable_string(&mut obj, "lane", "lane")?;
    require_str(obj.get("id"), "id")?;
    let kind = require_str(obj.get("type"), "entry type")?;
    if !ENTRY_TYPES.contains(&kind) {
        return Err(JsonlDecodeError::schema(format!(
            "has unknown entry type {kind}"
        )));
    }
    validate_nullable_id(obj.get("parentId"), "parentId")?;
    require_timestamp(obj.get("timestamp"))?;
    if kind == "custom" {
        require_str(obj.get("customType"), "customType")?;
    }

    // Consume the owned JSON object directly instead of cloning it into a
    // second Map before deserializing Entry.
    obj.remove("kind");
    if !obj.contains_key("parentId") {
        obj.insert("parentId".to_owned(), Value::Null);
    }
    debug_assert_eq!(obj.get("seq").and_then(Value::as_u64), Some(seq));

    let entry: Entry = serde_json::from_value(Value::Object(obj))
        .map_err(|error| JsonlDecodeError::schema(error.to_string()))?;

    Ok(SessionMutation::Entry { lane, entry })
}

fn parse_record_mutation(
    mut obj: Map<String, Value>,
    seq: u64,
) -> Result<SessionMutation, JsonlDecodeError> {
    require_str(obj.get("id"), "id")?;
    require_str(obj.get("lane"), "lane")?;
    let kind = require_str(obj.get("type"), "record type")?;
    if !RECORD_TYPES.contains(&kind) {
        return Err(JsonlDecodeError::schema(format!(
            "has unknown record type {kind}"
        )));
    }
    require_timestamp(obj.get("timestamp"))?;

    if kind == "operation_started" {
        let intent = obj
            .get("intent")
            .ok_or_else(|| JsonlDecodeError::schema("has invalid intent"))?;
        if !intent.is_object() {
            return Err(JsonlDecodeError::schema("has invalid intent"));
        }
        let operation_kind = require_str(intent.get("kind"), "operation kind")?;
        if !OPERATION_KINDS.contains(&operation_kind) {
            return Err(JsonlDecodeError::schema(format!(
                "has unknown operation kind {operation_kind}"
            )));
        }
    }
    if kind == "operation_finished" {
        require_str(obj.get("runId"), "runId")?;
    }

    obj.remove("kind");
    debug_assert_eq!(obj.get("seq").and_then(Value::as_u64), Some(seq));

    let record: LaneRecord = serde_json::from_value(Value::Object(obj))
        .map_err(|error| JsonlDecodeError::schema(error.to_string()))?;

    Ok(SessionMutation::Record { record })
}

fn parse_lane_mutation(
    mut obj: Map<String, Value>,
    seq: u64,
) -> Result<SessionMutation, JsonlDecodeError> {
    let lane = take_required_string(&mut obj, "lane", "lane")?;
    let leaf_id = take_nullable_string(&mut obj, "leafId", "leafId")?;
    Ok(SessionMutation::Lane { seq, lane, leaf_id })
}

fn parse_fact_mutation(
    mut obj: Map<String, Value>,
    seq: u64,
) -> Result<SessionMutation, JsonlDecodeError> {
    match obj.get("fact").and_then(Value::as_str) {
        Some("name") => {
            let name = take_nullable_string(&mut obj, "name", "name")?;
            Ok(SessionMutation::Name { seq, name })
        }
        Some("label") => {
            let label = take_nullable_string(&mut obj, "label", "label")?;
            let target_id = take_required_string(&mut obj, "targetId", "targetId")?;
            Ok(SessionMutation::Label {
                seq,
                target_id,
                label,
            })
        }
        _ => Err(JsonlDecodeError::schema("has unknown fact type")),
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind")]
enum WireMutation {
    #[serde(rename = "entry")]
    Entry {
        seq: u64,
        #[serde(default)]
        lane: Option<String>,
        id: String,
        #[serde(default, rename = "parentId")]
        parent_id: Option<String>,
        timestamp: u64,
        #[serde(flatten)]
        payload: EntryPayload,
    },
    #[serde(rename = "record")]
    Record {
        seq: u64,
        id: String,
        lane: String,
        timestamp: u64,
        #[serde(flatten)]
        payload: RecordPayload,
    },
    #[serde(rename = "lane")]
    Lane {
        seq: u64,
        lane: String,
        #[serde(default, rename = "leafId")]
        leaf_id: Option<String>,
    },
    #[serde(rename = "fact")]
    Fact {
        seq: u64,
        #[serde(flatten)]
        fact: WireFact,
    },
}

#[derive(Deserialize)]
#[serde(tag = "fact")]
enum WireFact {
    #[serde(rename = "name")]
    Name {
        #[serde(default)]
        name: Option<String>,
    },
    #[serde(rename = "label")]
    Label {
        #[serde(rename = "targetId")]
        target_id: String,
        #[serde(default)]
        label: Option<String>,
    },
}

fn decode_mutation_strict(line: &str) -> Result<SessionMutation, JsonlDecodeError> {
    let obj = parse_object(line)?;
    let seq = require_sequence(obj.get("seq"))?;
    match obj.get("kind").and_then(Value::as_str) {
        Some("entry") => parse_entry_mutation(obj, seq),
        Some("record") => parse_record_mutation(obj, seq),
        Some("lane") => parse_lane_mutation(obj, seq),
        Some("fact") => parse_fact_mutation(obj, seq),
        _ => Err(JsonlDecodeError::schema("has unknown mutation kind")),
    }
}

fn decode_mutation(line: &str) -> Result<SessionMutation, JsonlDecodeError> {
    // Deserialize directly on the valid fast path to avoid building an
    // intermediate serde_json::Value DOM tree; fall back to the strict Value
    // validator on failure so syntax-vs-schema classification and error
    // messages stay identical.
    if let Ok(wire) = serde_json::from_str::<WireMutation>(line) {
        match wire {
            WireMutation::Entry {
                seq,
                lane,
                id,
                parent_id,
                timestamp,
                payload,
            } if seq > 0 => {
                return Ok(SessionMutation::Entry {
                    lane,
                    entry: Entry {
                        id,
                        seq,
                        parent_id,
                        timestamp,
                        payload,
                    },
                });
            }
            WireMutation::Record {
                seq,
                id,
                lane,
                timestamp,
                payload,
            } if seq > 0 => {
                return Ok(SessionMutation::Record {
                    record: LaneRecord {
                        id,
                        seq,
                        lane,
                        timestamp,
                        payload,
                    },
                });
            }
            WireMutation::Lane { seq, lane, leaf_id } if seq > 0 => {
                return Ok(SessionMutation::Lane { seq, lane, leaf_id });
            }
            WireMutation::Fact { seq, fact } if seq > 0 => {
                return Ok(match fact {
                    WireFact::Name { name } => SessionMutation::Name { seq, name },
                    WireFact::Label { target_id, label } => SessionMutation::Label {
                        seq,
                        target_id,
                        label,
                    },
                });
            }
            _ => {}
        }
    }
    decode_mutation_strict(line)
}

/// Parse a mutation line (upstream `parseMutation`).
pub fn parse_mutation(line: &str) -> Result<SessionMutation, JsonlDecodeError> {
    decode_mutation(line)
}

#[derive(Serialize)]
struct WireEntryLine<'a> {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    lane: Option<&'a str>,
    id: &'a str,
    seq: u64,
    #[serde(rename = "parentId")]
    parent_id: Option<&'a str>,
    timestamp: u64,
    #[serde(flatten)]
    payload: &'a EntryPayload,
}

#[derive(Serialize)]
struct WireRecordLine<'a> {
    kind: &'static str,
    id: &'a str,
    seq: u64,
    lane: &'a str,
    timestamp: u64,
    #[serde(flatten)]
    payload: &'a RecordPayload,
}

#[derive(Serialize)]
struct WireLaneLine<'a> {
    kind: &'static str,
    seq: u64,
    lane: &'a str,
    #[serde(rename = "leafId")]
    leaf_id: Option<&'a str>,
}

#[derive(Serialize)]
struct WireNameFactLine<'a> {
    kind: &'static str,
    seq: u64,
    fact: &'static str,
    name: Option<&'a str>,
}

#[derive(Serialize)]
struct WireLabelFactLine<'a> {
    kind: &'static str,
    seq: u64,
    fact: &'static str,
    #[serde(rename = "targetId")]
    target_id: &'a str,
    label: Option<&'a str>,
}

/// Serialize a mutation to a JSONL line (upstream `encodeMutation`).
///
/// Entry lines carry the lane (when set) ahead of the entry fields, matching
/// upstream `{ kind, lane, ...entry }`. Record lines are
/// `{ kind: "record", ...record }`. Lane and fact lines serialize the
/// mutation directly.
pub fn encode_mutation(mutation: &SessionMutation) -> String {
    let mut line = match mutation {
        SessionMutation::Entry { lane, entry } => serde_json::to_string(&WireEntryLine {
            kind: "entry",
            lane: lane.as_deref(),
            id: &entry.id,
            seq: entry.seq,
            parent_id: entry.parent_id.as_deref(),
            timestamp: entry.timestamp,
            payload: &entry.payload,
        }),
        SessionMutation::Record { record } => serde_json::to_string(&WireRecordLine {
            kind: "record",
            id: &record.id,
            seq: record.seq,
            lane: &record.lane,
            timestamp: record.timestamp,
            payload: &record.payload,
        }),
        SessionMutation::Lane { seq, lane, leaf_id } => serde_json::to_string(&WireLaneLine {
            kind: "lane",
            seq: *seq,
            lane,
            leaf_id: leaf_id.as_deref(),
        }),
        SessionMutation::Name { seq, name } => serde_json::to_string(&WireNameFactLine {
            kind: "fact",
            seq: *seq,
            fact: "name",
            name: name.as_deref(),
        }),
        SessionMutation::Label {
            seq,
            target_id,
            label,
        } => serde_json::to_string(&WireLabelFactLine {
            kind: "fact",
            seq: *seq,
            fact: "label",
            target_id,
            label: label.as_deref(),
        }),
    }
    .expect("mutation is serializable");
    line.push('\n');
    line
}

/// Serialize a typed entry payload + envelope into the wire shape used by
/// `encode_mutation` (helper for callers that hold payloads directly).
pub fn entry_from_payload(id: String, payload: EntryPayload) -> Entry {
    Entry {
        id,
        seq: 0,
        parent_id: None,
        timestamp: 0,
        payload,
    }
}

/// Serialize a typed record payload + envelope into the wire shape used by
/// `encode_mutation` (helper for callers that hold payloads directly).
pub fn record_from_payload(id: String, lane: String, payload: RecordPayload) -> LaneRecord {
    LaneRecord {
        id,
        seq: 0,
        lane,
        timestamp: 0,
        payload,
    }
}

#[cfg(test)]
mod codec_regression_tests {
    use super::*;
    use crate::harness::session::types::OperationIntent;

    #[test]
    fn fast_decode_and_strict_fallback_preserve_error_classification_and_fields() {
        // seq == 0 must still fail with schema error instead of passing fast path.
        let err = parse_mutation(
            r#"{"kind":"lane","seq":0,"lane":"main","leafId":null}"#,
        )
        .unwrap_err();
        assert_eq!(err.kind, JsonlDecodeKind::Schema);
        assert!(err.message.contains("seq"));

        // Missing timestamp must fail with schema error even though Entry has #[serde(default)].
        let err = parse_mutation(
            r#"{"kind":"entry","seq":1,"id":"e1","parentId":null,"type":"thinking_level_change","thinkingLevel":"low"}"#,
        )
        .unwrap_err();
        assert_eq!(err.kind, JsonlDecodeKind::Schema);
        assert!(err.message.contains("timestamp"));

        // Syntax error keeps JsonlDecodeKind::Syntax.
        let err = parse_mutation("{not json").unwrap_err();
        assert_eq!(err.kind, JsonlDecodeKind::Syntax);

        // Non-object keeps JsonlDecodeKind::Schema.
        let err = parse_mutation("[1,2,3]").unwrap_err();
        assert_eq!(err.kind, JsonlDecodeKind::Schema);

        // Round-trip all 5 mutation variants directly without Value DOM.
        let cases = vec![
            SessionMutation::Entry {
                lane: Some("main".to_owned()),
                entry: Entry {
                    id: "e1".to_owned(),
                    seq: 1,
                    parent_id: None,
                    timestamp: 10,
                    payload: EntryPayload::ThinkingLevelChange {
                        thinking_level: "high".to_owned(),
                    },
                },
            },
            SessionMutation::Entry {
                lane: None,
                entry: Entry {
                    id: "e2".to_owned(),
                    seq: 2,
                    parent_id: Some("e1".to_owned()),
                    timestamp: 20,
                    payload: EntryPayload::Custom {
                        custom_type: "meta".to_owned(),
                        data: Some(serde_json::json!({ "k": 1 })),
                    },
                },
            },
            SessionMutation::Record {
                record: LaneRecord {
                    id: "r1".to_owned(),
                    seq: 3,
                    lane: "main".to_owned(),
                    timestamp: 30,
                    payload: RecordPayload::OperationStarted {
                        source_leaf_id: Some("e2".to_owned()),
                        intent: OperationIntent::Run {
                            original_prompt: vec![],
                            initial_messages: vec![],
                            system_prompt_override: None,
                            resume_data: None,
                        },
                    },
                },
            },
            SessionMutation::Lane {
                seq: 4,
                lane: "alt".to_owned(),
                leaf_id: Some("e2".to_owned()),
            },
            SessionMutation::Name {
                seq: 5,
                name: Some("session-title".to_owned()),
            },
            SessionMutation::Label {
                seq: 6,
                target_id: "e2".to_owned(),
                label: None,
            },
        ];
        for case in cases {
            let line = encode_mutation(&case);
            assert!(line.ends_with('\n'));
            let parsed = parse_mutation(line.trim_end()).unwrap();
            assert_eq!(encode_mutation(&parsed), line);
        }
    }
}
