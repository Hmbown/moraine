use super::shared::*;
use super::{
    emitter::{EventBuilder, SourceEmitter},
    IngestSource, NormalizedPartials, SourceMetadata, SourceRecordContext, SourceFormat,
};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

pub(crate) static CODEWHALE: CodeWhale = CodeWhale;

pub(crate) struct CodeWhale;

impl IngestSource for CodeWhale {
    fn harness(&self) -> &'static str {
        "codewhale"
    }

    fn default_inference_provider(&self) -> Option<&'static str> {
        None
    }

    fn format(&self) -> SourceFormat {
        SourceFormat::SessionJson
    }

    fn source_metadata(&self, record: &Value) -> SourceMetadata {
        // CodeWhale stores model in metadata.model
        let model = to_str(record.get("model"));
        SourceMetadata {
            inference_provider: infer_provider(&model),
            model_hint_fallback: model,
        }
    }

    fn top_type(&self, record: &Value) -> String {
        // The dispatch router already sets top_type to "session_meta" or "session_message"
        // This serves as the fallback when no type is set by the dispatch layer.
        let explicit = to_str(record.get("type"));
        if explicit.is_empty() {
            // Check if this is a session-level record (has messages array) or a message
            if record.get("messages").is_some() || record.get("metadata").is_some() {
                "session_meta".to_string()
            } else if record.get("role").is_some() {
                "session_message".to_string()
            } else {
                "session".to_string()
            }
        } else {
            explicit
        }
    }

    fn session_id(&self, record: &Value, ctx: &SourceRecordContext<'_>) -> String {
        // For session_meta records, extract from metadata.id
        let explicit_session_id = to_str(record.get("session_id"));
        if !explicit_session_id.is_empty() {
            return format!("codewhale:{explicit_session_id}");
        }
        // Try metadata.id (depth 2)
        if let Some(meta) = record.get("metadata") {
            let meta_id = to_str(meta.get("id"));
            if !meta_id.is_empty() {
                return format!("codewhale:{meta_id}");
            }
        }
        // Fallback to file-based inference
        if ctx.session_hint.is_empty() {
            infer_session_id_from_file(ctx.source_file)
        } else {
            ctx.session_hint.to_string()
        }
    }

    fn cwd(&self, record: &Value) -> String {
        // CodeWhale stores workspace in metadata.workspace
        to_str(
            record
                .get("metadata")
                .and_then(|m| m.get("workspace"))
                .or_else(|| record.get("workspace")),
        )
    }

    fn normalize(
        &self,
        record: &Value,
        ctx: &RecordContext<'_>,
        top_type: &str,
        base_uid: &str,
        _model_hint: &str,
    ) -> NormalizedPartials {
        match top_type {
            "session_meta" => normalize_codewhale_session_meta(record, ctx, base_uid),
            "session_message" => {
                normalize_codewhale_session_message(record, ctx, base_uid, _model_hint)
            }
            _ => {
                // Fallback: try to process as session JSON
                if let Some(messages) = record.get("messages").and_then(|v| v.as_array()) {
                    let metadata = self.source_metadata(record);
                    normalize_codewhale_session(
                        record,
                        messages,
                        ctx,
                        base_uid,
                        &metadata.model_hint_fallback,
                    )
                } else {
                    NormalizedPartials::default()
                }
            }
        }
    }
}

// ──────────────────────────────────────────────
// Session-level helpers
// ──────────────────────────────────────────────

fn codewhale_session_id(record: &Value) -> String {
    to_str(
        record
            .get("metadata")
            .and_then(|m| m.get("id"))
            .or_else(|| record.get("session_id")),
    )
}

fn codewhale_model(record: &Value) -> String {
    to_str(
        record
            .get("metadata")
            .and_then(|m| m.get("model"))
            .or_else(|| record.get("model")),
    )
}

fn codewhale_session_start(record: &Value) -> Option<DateTime<Utc>> {
    let ts_str = to_str(
        record
            .get("metadata")
            .and_then(|m| m.get("created_at"))
            .or_else(|| record.get("session_start")),
    );
    parse_ts(&ts_str)
}

fn codewhale_cwd(record: &Value) -> String {
    to_str(
        record
            .get("metadata")
            .and_then(|m| m.get("workspace")),
    )
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    if s.is_empty() {
        return None;
    }
    // Try ISO 8601 formats: "2026-06-24T05:16:16.938578Z" or "2026-06-24T05:16:16Z"
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            // Try "2026-06-24T05:16:16" (no timezone)
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S")
                .ok()
                .map(|ndt| ndt.and_utc())
        })
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|ndt| ndt.and_utc())
        })
}

fn format_record_ts(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn format_event_ts(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

fn codewhale_event_dt(base_dt: Option<DateTime<Utc>>, sub_index: usize) -> DateTime<Utc> {
    base_dt
        .map(|dt| dt + chrono::Duration::milliseconds(sub_index as i64 * 100))
        .unwrap_or_else(|| {
            DateTime::from_timestamp_millis(0).expect("valid epoch timestamp")
        })
}

// ──────────────────────────────────────────────
// Normalize: session_meta
// ──────────────────────────────────────────────

fn normalize_codewhale_session_meta(
    record: &Value,
    ctx: &RecordContext<'_>,
    base_uid: &str,
) -> NormalizedPartials {
    let mut emitter = SourceEmitter::new(ctx);
    let session_id = codewhale_session_id(record);
    let model = codewhale_model(record);
    let uid = emitter.uid(base_uid, "session_meta");

    let payload = json!({
        "session_id": session_id,
        "model": model,
        "workspace": codewhale_cwd(record),
        "metadata": record.get("metadata"),
    });

    let event = emitter
        .event(
            &uid,
            "session_meta",
            "session_meta",
            "system",
            "",
            &compact_json(&payload),
        )
        .model(&model);

    emitter.push_event(event);
    emitter.finish()
}

// ──────────────────────────────────────────────
// Normalize: session_message (called per message)
// ──────────────────────────────────────────────

fn normalize_codewhale_session_message(
    record: &Value,
    ctx: &RecordContext<'_>,
    _base_uid: &str,
    model: &str,
) -> NormalizedPartials {
    let mut emitter = SourceEmitter::new(ctx);
    let base_dt = parse_record_ts(ctx.record_ts);

    let role = to_str(record.get("role"));
    // content is an array of content-parts
    let content = record.get("content").and_then(|v| v.as_array()).cloned();
    let message_index = to_u32(record.get("message_index"));

    let message_ctx = CodeWhaleMessageContext {
        role: &role,
        content: content.as_deref(),
        message_index,
        model,
        base_dt,
        record,
    };

    let mut sub_event_index = 0usize;
    match role.as_str() {
        "user" => emit_codewhale_user_message(&message_ctx, &mut emitter, &mut sub_event_index),
        "assistant" => {
            emit_codewhale_assistant_message(&message_ctx, &mut emitter, &mut sub_event_index)
        }
        _ => {
            emit_codewhale_unknown_message(&message_ctx, &mut emitter, &mut sub_event_index)
        }
    }

    emitter.finish()
}

// ──────────────────────────────────────────────
// Normalize: full session (fallback when not split by dispatch)
// ──────────────────────────────────────────────

fn normalize_codewhale_session(
    record: &Value,
    messages: &[Value],
    ctx: &RecordContext<'_>,
    _base_uid: &str,
    model: &str,
) -> NormalizedPartials {
    let mut emitter = SourceEmitter::new(ctx);
    let base_dt = codewhale_session_start(record);

    for (msg_idx, msg) in messages.iter().enumerate() {
        let role = to_str(msg.get("role"));
        let content = msg.get("content").and_then(|v| v.as_array()).cloned();

        let message_ctx = CodeWhaleMessageContext {
            role: &role,
            content: content.as_deref(),
            message_index: msg_idx as u32,
            model,
            base_dt,
            record: msg,
        };

        let mut sub_event_index = 0usize;
        match role.as_str() {
            "user" => {
                emit_codewhale_user_message(&message_ctx, &mut emitter, &mut sub_event_index)
            }
            "assistant" => {
                emit_codewhale_assistant_message(&message_ctx, &mut emitter, &mut sub_event_index)
            }
            _ => {
                emit_codewhale_unknown_message(&message_ctx, &mut emitter, &mut sub_event_index)
            }
        }
    }

    emitter.finish()
}

// ──────────────────────────────────────────────
// Message context
// ──────────────────────────────────────────────

struct CodeWhaleMessageContext<'a> {
    role: &'a str,
    content: Option<&'a [Value]>,
    message_index: u32,
    model: &'a str,
    base_dt: Option<DateTime<Utc>>,
    record: &'a Value,
}

impl<'a> CodeWhaleMessageContext<'a> {
    fn uid(&self, emitter: &SourceEmitter<'_>, suffix: &str) -> String {
        emitter.uid_for_json(self.record, suffix)
    }
}

// ──────────────────────────────────────────────
// Content-part emitter functions
// ──────────────────────────────────────────────

/// Emit events for a user message.
/// User messages can contain:
///   - text content parts
///   - tool_result content parts
fn emit_codewhale_user_message(
    ctx: &CodeWhaleMessageContext<'_>,
    emitter: &mut SourceEmitter<'_>,
    sub_event_index: &mut usize,
) {
    let parts = ctx.content.unwrap_or(&[]);
    for part in parts {
        match part.get("type").and_then(|v| v.as_str()) {
            Some("text") => {
                let text = to_str(part.get("text"));
                if !text.is_empty() {
                    emit_codewhale_session_text(ctx, emitter, sub_event_index, &text);
                }
            }
            Some("tool_result") => {
                emit_codewhale_session_tool_result(ctx, emitter, sub_event_index, part);
            }
            _ => {
                // Unknown content type — emit as text
                let text = compact_json(part);
                if !text.is_empty() && text != "null" {
                    emit_codewhale_session_text(ctx, emitter, sub_event_index, &text);
                }
            }
        }
    }
}

/// Emit events for an assistant message.
/// Assistant messages can contain:
///   - thinking content parts
///   - text content parts
///   - tool_use content parts
fn emit_codewhale_assistant_message(
    ctx: &CodeWhaleMessageContext<'_>,
    emitter: &mut SourceEmitter<'_>,
    sub_event_index: &mut usize,
) {
    let parts = ctx.content.unwrap_or(&[]);
    for part in parts {
        match part.get("type").and_then(|v| v.as_str()) {
            Some("thinking") => {
                let thinking = to_str(part.get("thinking"));
                if !thinking.is_empty() {
                    emit_codewhale_session_thinking(ctx, emitter, sub_event_index, &thinking);
                }
            }
            Some("text") => {
                let text = to_str(part.get("text"));
                if !text.is_empty() {
                    emit_codewhale_session_text(ctx, emitter, sub_event_index, &text);
                }
            }
            Some("tool_use") => {
                emit_codewhale_session_tool_call(ctx, emitter, sub_event_index, part);
            }
            _ => {
                let text = compact_json(part);
                if !text.is_empty() && text != "null" {
                    emit_codewhale_session_text(ctx, emitter, sub_event_index, &text);
                }
            }
        }
    }
}

fn emit_codewhale_unknown_message(
    ctx: &CodeWhaleMessageContext<'_>,
    emitter: &mut SourceEmitter<'_>,
    sub_event_index: &mut usize,
) {
    let text = extract_message_text(ctx.record.get("content"));
    let uid = ctx.uid(emitter, "unknown");
    let event = codewhale_event_defaults(
        emitter.event(&uid, "unknown", "unknown", "system", &text, &compact_json(ctx.record)),
        ctx.model,
    )
    .turn_index(ctx.message_index);
    push_codewhale_event(emitter, event, ctx.base_dt, sub_event_index);
}

/// Emit a "text" event from a content part.
fn emit_codewhale_session_text(
    ctx: &CodeWhaleMessageContext<'_>,
    emitter: &mut SourceEmitter<'_>,
    sub_event_index: &mut usize,
    text: &str,
) {
    let uid = ctx.uid(emitter, "text");
    let event = codewhale_event_defaults(
        emitter.event(&uid, "message", "text", ctx.role, text, &compact_json(ctx.record)),
        ctx.model,
    )
    .turn_index(ctx.message_index);
    push_codewhale_event(emitter, event, ctx.base_dt, sub_event_index);
}

/// Emit a "thinking" event from a content part.
fn emit_codewhale_session_thinking(
    ctx: &CodeWhaleMessageContext<'_>,
    emitter: &mut SourceEmitter<'_>,
    sub_event_index: &mut usize,
    thinking: &str,
) {
    let uid = ctx.uid(emitter, "reasoning");
    let event = codewhale_event_defaults(
        emitter.event(
            &uid,
            "reasoning",
            "reasoning",
            ctx.role,
            thinking,
            &compact_json(ctx.record),
        ),
        ctx.model,
    )
    .has_reasoning(true)
    .turn_index(ctx.message_index);
    push_codewhale_event(emitter, event, ctx.base_dt, sub_event_index);
}

/// Emit a "tool_use" event from a content part.
fn emit_codewhale_session_tool_call(
    ctx: &CodeWhaleMessageContext<'_>,
    emitter: &mut SourceEmitter<'_>,
    sub_event_index: &mut usize,
    part: &Value,
) {
    let tool_call_id = to_str(part.get("id"));
    let tool_name = to_str(part.get("name"));
    let raw_input = part.get("input").cloned().unwrap_or(Value::Null);
    let input_json = compact_json(&raw_input);
    let input_text = raw_input.to_string();

    let uid = ctx.uid(emitter, "tool_call");
    let event = codewhale_event_defaults(
        emitter.event(
            &uid,
            "tool_call",
            "tool_use",
            "assistant",
            &input_text,
            &compact_json(part),
        ),
        ctx.model,
    )
    .tool_call_id(tool_call_id.clone())
    .tool_name(tool_name.clone())
    .content_types(["tool_use"])
    .turn_index(ctx.message_index);
    push_codewhale_event(emitter, event, ctx.base_dt, sub_event_index);

    emitter.push_tool_request(&uid, &tool_call_id, "", &tool_name, &input_json);
}

/// Emit a "tool_result" event from a content part.
fn emit_codewhale_session_tool_result(
    ctx: &CodeWhaleMessageContext<'_>,
    emitter: &mut SourceEmitter<'_>,
    sub_event_index: &mut usize,
    part: &Value,
) {
    let tool_call_id = to_str(part.get("tool_use_id"));
    let raw_content = part.get("content").cloned().unwrap_or(Value::Null);
    let is_error = to_u8_bool(part.get("is_error"));

    let text = match &raw_content {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => raw_content.to_string(),
    };
    let output_json = compact_json(&raw_content);

    let uid = ctx.uid(emitter, "tool_result");
    let event = codewhale_event_defaults(
        emitter.event(
            &uid,
            "tool_result",
            "tool_result",
            "tool",
            &text,
            &compact_json(part),
        ),
        ctx.model,
    )
    .tool_call_id(tool_call_id.clone())
    .content_types(["tool_result"])
    .tool_error(is_error)
    .turn_index(ctx.message_index);
    push_codewhale_event(emitter, event, ctx.base_dt, sub_event_index);

    emitter.push_tool_response(
        &uid, &tool_call_id, "", "", 0, "", &output_json, &text,
    );
}

// ──────────────────────────────────────────────
// Event helpers
// ──────────────────────────────────────────────

fn codewhale_event_defaults(event: EventBuilder, model: &str) -> EventBuilder {
    let event = event.token_accounting(TokenAccounting::new(TokenEndpointKind::Generation));
    if model.is_empty() {
        event
    } else {
        event.model(model)
    }
}

fn push_codewhale_event(
    emitter: &mut SourceEmitter<'_>,
    event: EventBuilder,
    base_dt: Option<DateTime<Utc>>,
    sub_event_index: &mut usize,
) {
    let dt = codewhale_event_dt(base_dt, *sub_event_index);
    let event = event
        .record_ts(format_record_ts(&dt))
        .event_ts(format_event_ts(&dt));
    emitter.push_event(event);
    *sub_event_index += 1;
}

// ──────────────────────────────────────────────
// Utility helpers
// ──────────────────────────────────────────────

/// Extract provider name from model string.
/// "deepseek-v4-flash" → "deepseek", "gpt-4" → "openai", etc.
fn infer_provider(model: &str) -> String {
    if model.is_empty() {
        return String::new();
    }
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("deepseek") {
        "deepseek".to_string()
    } else if lower.starts_with("gpt") || lower.starts_with("o1") || lower.starts_with("o3") {
        "openai".to_string()
    } else if lower.starts_with("claude") {
        "anthropic".to_string()
    } else if lower.starts_with("gemini") {
        "google".to_string()
    } else if lower.starts_with("llama") || lower.starts_with("qwen") {
        "open-source".to_string()
    } else {
        String::new()
    }
}

/// Extract message text from a content field (array or string).
fn extract_message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|part| match part.get("type").and_then(|v| v.as_str()) {
                Some("text") => part.get("text").and_then(|v| v.as_str()),
                Some("thinking") => part.get("thinking").and_then(|v| v.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}
