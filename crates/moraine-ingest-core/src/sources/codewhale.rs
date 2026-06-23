use super::shared::*;
use super::{
    emitter::{EventBuilder, SourceEmitter},
    IngestSource, NormalizedPartials, SourceFormat, SourceMetadata, SourceRecordContext,
};
use serde_json::Value;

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
        SourceMetadata {
            inference_provider: to_str(record.get("inference_provider")),
            model_hint_fallback: to_str(record.get("model")),
        }
    }

    fn session_id(&self, record: &Value, ctx: &SourceRecordContext<'_>) -> String {
        let session_id = to_str(record.get("session_id"));
        if !session_id.is_empty() {
            return session_id;
        }

        if ctx.session_hint.is_empty() {
            infer_session_id_from_file(ctx.source_file)
        } else {
            ctx.session_hint.to_string()
        }
    }

    fn cwd(&self, record: &Value) -> String {
        to_str(record.get("workspace"))
    }

    fn normalize(
        &self,
        record: &Value,
        ctx: &RecordContext<'_>,
        top_type: &str,
        base_uid: &str,
        model_hint: &str,
    ) -> NormalizedPartials {
        match top_type {
            "session_meta" => normalize_codewhale_session_meta(record, ctx, base_uid),
            "session_message" => {
                normalize_codewhale_session_message(record, ctx, base_uid, model_hint)
            }
            _ => normalize_codewhale_unknown(record, ctx, top_type, base_uid, model_hint),
        }
    }
}

fn normalize_codewhale_session_meta(
    record: &Value,
    ctx: &RecordContext<'_>,
    base_uid: &str,
) -> NormalizedPartials {
    let mut emitter = SourceEmitter::new(ctx);
    let model = canonicalize_model("codewhale", &to_str(record.get("model")));
    let text = to_str(record.get("title"));
    let mut event = emitter
        .event_for_json(
            base_uid,
            "session_meta",
            "session_meta",
            "system",
            &text,
            record,
        )
        .item_id(to_str(record.get("session_id")))
        .agent_label(to_str(record.get("mode")));
    if !model.is_empty() {
        event = event.model(model);
    }
    emitter.push_event(event);
    emitter.finish()
}

fn normalize_codewhale_unknown(
    record: &Value,
    ctx: &RecordContext<'_>,
    top_type: &str,
    base_uid: &str,
    model_hint: &str,
) -> NormalizedPartials {
    let mut emitter = SourceEmitter::new(ctx);
    emitter.push_event(codewhale_stamp_message_common(
        emitter.event_for_json(
            base_uid,
            "unknown",
            top_type,
            "system",
            &extract_message_text(record),
            record,
        ),
        record,
        model_hint,
    ));
    emitter.finish()
}

fn normalize_codewhale_session_message(
    record: &Value,
    ctx: &RecordContext<'_>,
    base_uid: &str,
    model_hint: &str,
) -> NormalizedPartials {
    let mut emitter = SourceEmitter::new(ctx);
    let Some(message) = record.get("message") else {
        return emitter.finish();
    };
    let record_model = to_str(record.get("model"));
    let active_model_hint = if record_model.trim().is_empty() {
        model_hint
    } else {
        record_model.as_str()
    };
    let message_index = record
        .get("message_index")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let turn_index = ((message_index + 1).min(u32::MAX as u64)) as u32;
    let role = to_str(message.get("role"));
    let content = message.get("content").unwrap_or_else(null_value);

    match content {
        Value::Array(parts) => {
            if parts.is_empty() {
                emit_codewhale_message_fallback(
                    message,
                    &role,
                    base_uid,
                    turn_index,
                    active_model_hint,
                    &mut emitter,
                );
            } else {
                for (idx, part) in parts.iter().enumerate() {
                    emit_codewhale_content_part(
                        message,
                        &role,
                        part,
                        &emitter.uid_for_json(part, &format!("codewhale:{message_index}:{idx}")),
                        turn_index,
                        active_model_hint,
                        &mut emitter,
                    );
                }
            }
        }
        _ => emit_codewhale_message_fallback(
            message,
            &role,
            base_uid,
            turn_index,
            active_model_hint,
            &mut emitter,
        ),
    }

    emitter.finish()
}

fn emit_codewhale_message_fallback(
    message: &Value,
    role: &str,
    event_uid: &str,
    turn_index: u32,
    model_hint: &str,
    emitter: &mut SourceEmitter<'_>,
) {
    let actor = codewhale_actor_for_role(role);
    let payload_type = match actor {
        "assistant" => "agent_message",
        "user" => "user_message",
        "tool" => "tool_result",
        "system" => "system",
        _ => "message",
    };
    let event = codewhale_stamp_message_common(
        emitter
            .event_for_json(
                event_uid,
                if actor == "tool" {
                    "tool_result"
                } else {
                    "message"
                },
                payload_type,
                actor,
                &extract_message_text(message.get("content").unwrap_or_else(null_value)),
                message,
            )
            .content_types(extract_content_types(
                message.get("content").unwrap_or_else(null_value),
            ))
            .turn_index(turn_index),
        message,
        model_hint,
    );
    emitter.push_event(event);
}

fn emit_codewhale_content_part(
    message: &Value,
    role: &str,
    part: &Value,
    event_uid: &str,
    turn_index: u32,
    model_hint: &str,
    emitter: &mut SourceEmitter<'_>,
) {
    let part_type = to_str(part.get("type"));
    match part_type.as_str() {
        "thinking" => {
            emit_codewhale_reasoning_part(message, part, event_uid, turn_index, model_hint, emitter)
        }
        "tool_use" => {
            emit_codewhale_tool_use_part(message, part, event_uid, turn_index, model_hint, emitter)
        }
        "tool_result" => emit_codewhale_tool_result_part(
            message, part, event_uid, turn_index, model_hint, emitter,
        ),
        "text" => emit_codewhale_text_part(
            message, role, part, event_uid, turn_index, model_hint, emitter,
        ),
        _ => emit_codewhale_text_part(
            message, role, part, event_uid, turn_index, model_hint, emitter,
        ),
    }
}

fn emit_codewhale_reasoning_part(
    message: &Value,
    part: &Value,
    event_uid: &str,
    turn_index: u32,
    model_hint: &str,
    emitter: &mut SourceEmitter<'_>,
) {
    let text = to_str(part.get("thinking"));
    let event = codewhale_stamp_message_common(
        emitter
            .event_for_json(
                event_uid,
                "reasoning",
                "reasoning",
                "assistant",
                &text,
                part,
            )
            .content_types(["reasoning"])
            .has_reasoning(true)
            .turn_index(turn_index),
        message,
        model_hint,
    );
    emitter.push_event(event);
}

fn emit_codewhale_tool_use_part(
    message: &Value,
    part: &Value,
    event_uid: &str,
    turn_index: u32,
    model_hint: &str,
    emitter: &mut SourceEmitter<'_>,
) {
    let tool_call_id = to_str(part.get("id"));
    let tool_name = to_str(part.get("name"));
    let input = part.get("input").unwrap_or_else(null_value);
    let input_json = compact_json(input);
    let event = codewhale_stamp_message_common(
        emitter
            .event_for_json(
                event_uid,
                "tool_call",
                "tool_use",
                "assistant",
                &extract_message_text(input),
                part,
            )
            .content_types(["tool_use"])
            .tool_call_id(tool_call_id.clone())
            .tool_name(tool_name.clone())
            .turn_index(turn_index),
        message,
        model_hint,
    );
    emitter.push_event(event);
    emitter.push_tool_request(event_uid, &tool_call_id, "", &tool_name, &input_json);
}

fn emit_codewhale_tool_result_part(
    message: &Value,
    part: &Value,
    event_uid: &str,
    turn_index: u32,
    model_hint: &str,
    emitter: &mut SourceEmitter<'_>,
) {
    let tool_call_id = to_str(part.get("tool_use_id"));
    let content = part.get("content").unwrap_or_else(null_value);
    let output_text = extract_message_text(content);
    let output_json = compact_json(content);
    let is_error = to_u8_bool(part.get("is_error"));
    let event = codewhale_stamp_message_common(
        emitter
            .event_for_json(
                event_uid,
                "tool_result",
                "tool_result",
                "tool",
                &output_text,
                part,
            )
            .content_types(["tool_result"])
            .tool_call_id(tool_call_id.clone())
            .tool_error(is_error)
            .turn_index(turn_index),
        message,
        model_hint,
    );
    emitter.push_event(event);
    emitter.push_tool_response(
        event_uid,
        &tool_call_id,
        "",
        "",
        is_error,
        "",
        &output_json,
        &output_text,
    );
}

fn emit_codewhale_text_part(
    message: &Value,
    role: &str,
    part: &Value,
    event_uid: &str,
    turn_index: u32,
    model_hint: &str,
    emitter: &mut SourceEmitter<'_>,
) {
    let actor = codewhale_actor_for_role(role);
    let payload_type = match actor {
        "assistant" => "agent_message",
        "user" => "user_message",
        "system" => "system",
        _ => "text",
    };
    let event = codewhale_stamp_message_common(
        emitter
            .event_for_json(
                event_uid,
                "message",
                payload_type,
                actor,
                &extract_message_text(part),
                part,
            )
            .content_types([to_str(part.get("type"))])
            .turn_index(turn_index),
        message,
        model_hint,
    );
    emitter.push_event(event);
}

fn codewhale_stamp_message_common(
    mut event: EventBuilder,
    message: &Value,
    model_hint: &str,
) -> EventBuilder {
    let raw_model = to_str(message.get("model"));
    let model_source = if raw_model.trim().is_empty() {
        model_hint
    } else {
        raw_model.as_str()
    };
    let model = canonicalize_model("codewhale", model_source);
    if !model.is_empty() {
        event = event.model(model);
    }
    event
}

fn codewhale_actor_for_role(role: &str) -> &'static str {
    match role {
        "assistant" => "assistant",
        "user" => "user",
        "tool" | "toolResult" | "bashExecution" => "tool",
        "system" => "system",
        _ => "unknown",
    }
}

fn null_value<'a>() -> &'a Value {
    static NULL: Value = Value::Null;
    &NULL
}
