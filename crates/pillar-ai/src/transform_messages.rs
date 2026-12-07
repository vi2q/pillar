//! Port of packages/ai/src/api/transform-messages.ts (pi v0.84.3).
//!
//! Cross-provider message transformation before replay: unsupported image
//! downgrade, thinking-block / tool-call-signature handling across models,
//! tool-call ID normalization, and synthetic tool results for orphaned tool
//! calls.
//!
//! divergence: upstream normalizes `null` content from untyped callers; the
//! Rust message types cannot represent null content, so that pass is
//! unnecessary. Timestamps on synthetic tool results use the current wall
//! clock (upstream: `Date.now()`).

use std::collections::{HashMap, HashSet};

use crate::types::{AssistantMessage, Content, Message, Model, StopReason, ToolResultMessage};

const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn replace_images_with_placeholder(content: Vec<Content>, placeholder: &str) -> Vec<Content> {
    if !content
        .iter()
        .any(|block| matches!(block, Content::Image { .. }))
    {
        return content;
    }

    let mut result = Vec::with_capacity(content.len());
    let mut previous_was_placeholder = false;

    for block in content {
        if matches!(block, Content::Image { .. }) {
            if !previous_was_placeholder {
                result.push(Content::text(placeholder));
            }
            previous_was_placeholder = true;
            continue;
        }

        previous_was_placeholder = block.as_text() == Some(placeholder);
        result.push(block);
    }

    result
}

/// Normalize tool call ID for cross-provider compatibility. OpenAI Responses
/// API generates IDs that are 450+ chars with special characters like `|`;
/// Anthropic APIs require IDs matching `^[a-zA-Z0-9_-]+$` (max 64 chars).
/// Tool-call ID normalizer (upstream: `normalizeToolCallId?: (id, model,
/// source) => string`).
pub type NormalizeToolCallId<'a> = &'a dyn Fn(&str, &Model, &AssistantMessage) -> String;

pub fn transform_messages(
    messages: Vec<Message>,
    model: &Model,
    normalize_tool_call_id: Option<NormalizeToolCallId<'_>>,
) -> Vec<Message> {
    let supports_images = model.input.iter().any(|input| input == "image");
    let mut tool_call_id_map: HashMap<String, String> = HashMap::new();
    let mut result: Vec<Message> = Vec::with_capacity(messages.len());
    let mut pending_tool_calls: Vec<(String, String)> = Vec::new();
    let mut existing_tool_result_ids: HashSet<String> = HashSet::new();

    let insert_synthetic_tool_results =
        |result: &mut Vec<Message>,
         pending_tool_calls: &mut Vec<(String, String)>,
         existing_tool_result_ids: &mut HashSet<String>| {
            if pending_tool_calls.is_empty() {
                existing_tool_result_ids.clear();
                return;
            }
            for (id, name) in pending_tool_calls.drain(..) {
                if !existing_tool_result_ids.contains(&id) {
                    result.push(Message::ToolResult(Box::new(ToolResultMessage {
                        tool_call_id: id,
                        tool_name: name,
                        content: vec![Content::text("No result provided")],
                        details: None,
                        usage: None,
                        added_tool_names: None,
                        is_error: true,
                        timestamp: now_ms(),
                    })));
                }
            }
            existing_tool_result_ids.clear();
        };

    for message in messages {
        match message {
            Message::User { content, timestamp } => {
                insert_synthetic_tool_results(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                let content = if supports_images {
                    content
                } else {
                    match content {
                        crate::types::UserContent::Text(text) => {
                            crate::types::UserContent::Text(text)
                        }
                        crate::types::UserContent::Blocks(blocks) => {
                            crate::types::UserContent::Blocks(replace_images_with_placeholder(
                                blocks,
                                NON_VISION_USER_IMAGE_PLACEHOLDER,
                            ))
                        }
                    }
                };
                result.push(Message::User { content, timestamp });
            }
            Message::ToolResult(mut tool_result) => {
                if !supports_images {
                    tool_result.content = replace_images_with_placeholder(
                        tool_result.content,
                        NON_VISION_TOOL_IMAGE_PLACEHOLDER,
                    );
                }
                if let Some(normalized_id) = tool_call_id_map.get(&tool_result.tool_call_id)
                    && normalized_id != &tool_result.tool_call_id
                {
                    tool_result.tool_call_id = normalized_id.clone();
                }
                if !pending_tool_calls.is_empty() {
                    existing_tool_result_ids.insert(tool_result.tool_call_id.clone());
                }
                result.push(Message::ToolResult(tool_result));
            }
            Message::Assistant(mut assistant) => {
                insert_synthetic_tool_results(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );

                let is_same_model = assistant.provider == model.provider
                    && assistant.api == model.api
                    && assistant.model == model.id;

                // Record ID remappings before dropping errored/aborted turns so any
                // trailing tool results still resolve identically to the two-pass port.
                if assistant.stop_reason == StopReason::Error
                    || assistant.stop_reason == StopReason::Aborted
                {
                    if !is_same_model
                        && let Some(normalize) = normalize_tool_call_id
                    {
                        for block in &assistant.content {
                            if let Content::ToolCall { id, .. } = block {
                                let normalized_id = normalize(id, model, &assistant);
                                if normalized_id != *id {
                                    tool_call_id_map.insert(id.clone(), normalized_id);
                                }
                            }
                        }
                    }
                    continue;
                }

                if is_same_model {
                    assistant.content.retain(|block| {
                        !matches!(
                            block,
                            Content::Thinking {
                                thinking,
                                thinking_signature: None,
                                redacted,
                            } if *redacted != Some(true) && thinking.trim().is_empty()
                        )
                    });
                } else {
                    // Compute normalized tool-call IDs while borrowing the untouched
                    // AssistantMessage so `normalize` sees the original source without
                    // cloning the entire AssistantMessage.
                    let mut normalized_ids: Vec<(usize, String)> = Vec::new();
                    if let Some(normalize) = normalize_tool_call_id {
                        for (idx, block) in assistant.content.iter().enumerate() {
                            if let Content::ToolCall { id, .. } = block {
                                let normalized_id = normalize(id, model, &assistant);
                                if normalized_id != *id {
                                    tool_call_id_map.insert(id.clone(), normalized_id.clone());
                                    normalized_ids.push((idx, normalized_id));
                                }
                            }
                        }
                    }

                    let mut norm_iter = normalized_ids.into_iter().peekable();
                    let old_content = std::mem::take(&mut assistant.content);
                    let mut content = Vec::with_capacity(old_content.len());
                    for (idx, block) in old_content.into_iter().enumerate() {
                        match block {
                            Content::Thinking {
                                thinking, redacted, ..
                            } => {
                                // Redacted thinking is opaque encrypted content,
                                // only valid for the same model. Drop it for
                                // cross-model to avoid API errors.
                                if redacted == Some(true) || thinking.trim().is_empty() {
                                    continue;
                                }
                                content.push(Content::text(thinking));
                            }
                            Content::Text { text, .. } => {
                                content.push(Content::text(text));
                            }
                            image @ Content::Image { .. } => {
                                content.push(image);
                            }
                            Content::ToolCall {
                                mut id,
                                name,
                                arguments,
                                namespace,
                                ..
                            } => {
                                if let Some((_, new_id)) =
                                    norm_iter.next_if(|(norm_idx, _)| *norm_idx == idx)
                                {
                                    id = new_id;
                                }
                                content.push(Content::ToolCall {
                                    id,
                                    name,
                                    arguments,
                                    thought_signature: None,
                                    namespace,
                                });
                            }
                        }
                    }
                    assistant.content = content;
                }

                for block in &assistant.content {
                    if let Content::ToolCall { id, name, .. } = block {
                        pending_tool_calls.push((id.clone(), name.clone()));
                    }
                }
                if !pending_tool_calls.is_empty() {
                    existing_tool_result_ids.clear();
                }

                result.push(Message::Assistant(assistant));
            }
        }
    }

    insert_synthetic_tool_results(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::UserContent;

    fn test_model(supports_image: bool, model_id: &str) -> Model {
        Model {
            id: model_id.to_owned(),
            name: model_id.to_owned(),
            api: "anthropic-messages".to_owned(),
            provider: "anthropic".to_owned(),
            base_url: "https://api.example.com".to_owned(),
            reasoning: true,
            thinking_level_map: None,
            input: if supports_image {
                vec!["text".to_owned(), "image".to_owned()]
            } else {
                vec!["text".to_owned()]
            },
            cost: Default::default(),
            context_window: 200_000,
            max_tokens: 16_000,
            sampling_params: None,
            headers: None,
            compat: None,
        }
    }

    fn make_assistant(model: &str, stop_reason: StopReason, content: Vec<Content>) -> Message {
        Message::Assistant(Box::new(AssistantMessage {
            content,
            api: "anthropic-messages".to_owned(),
            provider: "anthropic".to_owned(),
            model: model.to_owned(),
            response_model: None,
            response_id: None,
            diagnostics: Vec::new(),
            usage: Default::default(),
            stop_reason,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 1,
        }))
    }

    #[test]
    fn same_model_moves_messages_without_cloning_and_prunes_empty_unsigned_thinking() {
        let model = test_model(true, "claude-sonnet");
        let user_text = "keep-this-allocation-alive".to_owned();
        let user_ptr = user_text.as_ptr();
        let reply_text = "assistant-reply-buffer".to_owned();
        let reply_ptr = reply_text.as_ptr();

        let messages = vec![
            Message::User {
                content: UserContent::Text(user_text),
                timestamp: 1,
            },
            make_assistant(
                "claude-sonnet",
                StopReason::Stop,
                vec![
                    Content::Thinking {
                        thinking: "   ".to_owned(),
                        thinking_signature: None,
                        redacted: None,
                    },
                    Content::Thinking {
                        thinking: String::new(),
                        thinking_signature: Some("encrypted-sig".to_owned()),
                        redacted: None,
                    },
                    Content::Thinking {
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: Some(true),
                    },
                    Content::text(reply_text),
                ],
            ),
        ];

        let out = transform_messages(messages, &model, None);
        assert_eq!(out.len(), 2);
        match &out[0] {
            Message::User {
                content: UserContent::Text(s),
                ..
            } => assert_eq!(s.as_ptr(), user_ptr),
            other => panic!("unexpected user message: {other:?}"),
        }
        match &out[1] {
            Message::Assistant(a) => {
                assert_eq!(a.content.len(), 3);
                assert_eq!(a.content[2].as_text().unwrap().as_ptr(), reply_ptr);
            }
            other => panic!("unexpected assistant message: {other:?}"),
        }
    }

    #[test]
    fn cross_model_normalizes_ids_from_unmodified_source_and_downgrades_images() {
        let model = test_model(false, "claude-opus");
        let messages = vec![
            Message::User {
                content: UserContent::Blocks(vec![
                    Content::Image {
                        data: "a".to_owned(),
                        mime_type: "image/png".to_owned(),
                    },
                    Content::Image {
                        data: "b".to_owned(),
                        mime_type: "image/png".to_owned(),
                    },
                    Content::text("caption"),
                ]),
                timestamp: 1,
            },
            make_assistant(
                "claude-sonnet",
                StopReason::ToolUse,
                vec![
                    Content::Thinking {
                        thinking: "opaque".to_owned(),
                        thinking_signature: Some("s".to_owned()),
                        redacted: Some(true),
                    },
                    Content::Thinking {
                        thinking: "chain of thought".to_owned(),
                        thinking_signature: Some("s2".to_owned()),
                        redacted: None,
                    },
                    Content::ToolCall {
                        id: "bad|1".to_owned(),
                        name: "read".to_owned(),
                        arguments: serde_json::json!({ "p": "a" }),
                        thought_signature: Some("drop-me".to_owned()),
                        namespace: None,
                    },
                    Content::ToolCall {
                        id: "bad|2".to_owned(),
                        name: "grep".to_owned(),
                        arguments: serde_json::json!({ "q": "b" }),
                        thought_signature: None,
                        namespace: None,
                    },
                ],
            ),
            Message::ToolResult(Box::new(ToolResultMessage {
                tool_call_id: "bad|1".to_owned(),
                tool_name: "read".to_owned(),
                content: vec![Content::Image {
                    data: "c".to_owned(),
                    mime_type: "image/png".to_owned(),
                }],
                details: None,
                usage: None,
                added_tool_names: None,
                is_error: false,
                timestamp: 2,
            })),
            make_assistant("claude-sonnet", StopReason::Error, vec![Content::text("err")]),
        ];

        let normalize = |id: &str, _m: &Model, source: &AssistantMessage| {
            // Source must still hold the original unmodified content when invoked.
            assert!(matches!(source.content[0], Content::Thinking { redacted: Some(true), .. }));
            id.replace('|', "_")
        };

        let out = transform_messages(messages, &model, Some(&normalize));
        // User, Assistant, remapped ToolResult (bad_1), synthetic ToolResult (bad_2); Error assistant dropped.
        assert_eq!(out.len(), 4);
        match &out[0] {
            Message::User {
                content: UserContent::Blocks(blocks),
                ..
            } => {
                assert_eq!(blocks.len(), 2);
                assert_eq!(blocks[0].as_text(), Some(NON_VISION_USER_IMAGE_PLACEHOLDER));
                assert_eq!(blocks[1].as_text(), Some("caption"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        match &out[1] {
            Message::Assistant(a) => {
                assert_eq!(a.content.len(), 3);
                assert_eq!(a.content[0].as_text(), Some("chain of thought"));
                match &a.content[1] {
                    Content::ToolCall {
                        id,
                        thought_signature,
                        ..
                    } => {
                        assert_eq!(id, "bad_1");
                        assert!(thought_signature.is_none());
                    }
                    other => panic!("unexpected: {other:?}"),
                }
            }
            other => panic!("unexpected: {other:?}"),
        }
        match &out[2] {
            Message::ToolResult(tr) => {
                assert_eq!(tr.tool_call_id, "bad_1");
                assert_eq!(
                    tr.content[0].as_text(),
                    Some(NON_VISION_TOOL_IMAGE_PLACEHOLDER)
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
        match &out[3] {
            Message::ToolResult(tr) => {
                assert_eq!(tr.tool_call_id, "bad_2");
                assert!(tr.is_error);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
