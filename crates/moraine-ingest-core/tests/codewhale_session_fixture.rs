//! Integration test for the CodeWhale session-json ingest path.
//!
//! Drives `normalize_record` with synthetic `session_meta` / `session_message`
//! records built from a redacted CodeWhale session fixture, mirroring what
//! the dispatcher builds when it reads `~/.codewhale/sessions/*.json`.

use std::path::PathBuf;

use moraine_ingest_core::model::NormalizedRecord;
use moraine_ingest_core::normalize::normalize_record;
use serde_json::{json, Value};

fn fixture_path() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .join("..")
        .join("..")
        .join("fixtures")
        .join("codewhale")
        .join("sessions")
        .join("session_test_01.json")
}

fn load_fixture() -> Value {
    let body = std::fs::read_to_string(fixture_path()).expect("read CodeWhale session fixture");
    serde_json::from_str(&body).expect("parse CodeWhale session fixture")
}

fn build_session_meta_record(session_doc: &Value) -> Value {
    let meta = session_doc
        .get("metadata")
        .expect("session_doc.metadata");
    json!({
        "type": "session_meta",
        "session_id": meta.get("id"),
        "timestamp": meta.get("created_at"),
        "model": meta.get("model"),
        "workspace": meta.get("workspace"),
        "message_count": meta.get("message_count"),
        "system_prompt": session_doc.get("system_prompt"),
    })
}

fn build_session_message_record(
    session_doc: &Value,
    msg: &Value,
    message_index: usize,
) -> Value {
    let meta = session_doc.get("metadata").expect("session_doc.metadata");
    let model = meta
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let created_at = meta
        .get("created_at")
        .and_then(Value::as_str)
        .unwrap_or("");
    let updated_at = meta
        .get("updated_at")
        .and_then(Value::as_str)
        .unwrap_or("");

    json!({
        "type": "session_message",
        "timestamp": created_at,
        "session_id": meta.get("id").cloned(),
        "role": msg.get("role").cloned(),
        "content": msg.get("content").cloned(),
        "message_index": message_index,
        "model": model,
        "session_start": created_at,
        "last_updated": updated_at,
    })
}

fn normalize_all(session_doc: &Value) -> Vec<NormalizedRecord> {
    let messages = session_doc
        .get("messages")
        .and_then(Value::as_array)
        .expect("session_doc.messages array");
    let meta_record = build_session_meta_record(session_doc);
    let source_file = fixture_path().to_string_lossy().to_string();
    let mut results = Vec::new();

    // Normalize session_meta
    let meta_result = normalize_record(
        &meta_record,
        "codewhale-test",
        "codewhale",
        &source_file,
        0,    // source_inode (0 for session-json)
        1,    // source_generation
        0,    // source_line_no
        0,    // source_offset
        "",   // session_hint (empty: first record determines it)
        "",   // model_hint
        "",   // cwd_hint
    )
    .expect("normalize session_meta");
    results.push(meta_result);

    // Normalize each session_message
    let meta = session_doc.get("metadata").expect("metadata");
    let model_hint = meta
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cwd_hint = meta
        .get("workspace")
        .and_then(Value::as_str)
        .unwrap_or("");

    for (idx, msg) in messages.iter().enumerate() {
        let msg_record = build_session_message_record(session_doc, msg, idx);
        let msg_result = normalize_record(
            &msg_record,
            "codewhale-test",
            "codewhale",
            &source_file,
            0,   // source_inode (session-json uses 0)
            1,   // source_generation
            0,   // source_line_no (all messages share inode/gen)
            0,   // source_offset
            &results[0].session_hint, // chain session_hint from meta
            model_hint,
            cwd_hint,
        )
        .expect("normalize session_message");
        results.push(msg_result);
    }

    results
}

// ──────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────

#[test]
fn session_meta_has_expected_session_id() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);
    let meta = &normalized[0];

    // Should have 1 event row for session_meta
    assert_eq!(meta.event_rows.len(), 1, "session_meta should produce 1 event");

    let evt = &meta.event_rows[0];
    assert_eq!(
        evt.get("event_kind").and_then(Value::as_str),
        Some("session_meta"),
    );
    assert_eq!(
        evt.get("actor_kind").and_then(Value::as_str),
        Some("system"),
    );

    // session_hint should include the codewhale prefix + session id
    assert!(
        meta.session_hint.contains("da13b054"),
        "session_hint should contain the session ID: {}",
        meta.session_hint,
    );

    // model_hint should be "deepseek-v4-flash"
    assert_eq!(meta.model_hint, "deepseek-v4-flash");
}

#[test]
fn user_message_has_text_events() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);

    // Record 1 = first user message (index 0)
    let user_rec = &normalized[1];
    assert_eq!(
        user_rec.event_rows.len(),
        2,
        "first user message has 2 text content-parts"
    );

    // First content part: "记住我喜欢喝咖啡"
    let evt1 = &user_rec.event_rows[0];
    assert_eq!(
        evt1.get("event_kind").and_then(Value::as_str),
        Some("message"),
    );
    assert_eq!(
        evt1.get("actor_kind").and_then(Value::as_str),
        Some("user"),
    );
    assert!(
        evt1
            .get("text_content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("记住"),
        "text_content should contain '记住': {}",
        evt1
            .get("text_content")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );

    // Second content part: turn_meta
    let evt2 = &user_rec.event_rows[1];
    assert_eq!(
        evt2.get("actor_kind").and_then(Value::as_str),
        Some("user"),
    );
}

#[test]
fn assistant_message_has_thinking_text_tool_use() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);

    // Record 2 = first assistant message (index 1)
    let asst_rec = &normalized[2];
    // thinking + tool_use = 2 events
    assert_eq!(
        asst_rec.event_rows.len(),
        2,
        "first assistant message: thinking + 1 tool_call"
    );

    // First event should be reasoning (thinking)
    let evt1 = &asst_rec.event_rows[0];
    assert_eq!(
        evt1.get("event_kind").and_then(Value::as_str),
        Some("reasoning"),
    );
    assert_eq!(
        evt1.get("actor_kind").and_then(Value::as_str),
        Some("assistant"),
    );
    assert_eq!(
        evt1.get("has_reasoning").and_then(Value::as_u64),
        Some(1),
    );

    // Second event should be tool_call
    let evt2 = &asst_rec.event_rows[1];
    assert_eq!(
        evt2.get("event_kind").and_then(Value::as_str),
        Some("tool_call"),
    );
    assert_eq!(
        evt2.get("actor_kind").and_then(Value::as_str),
        Some("assistant"),
    );

    // Should have a tool request row
    assert_eq!(asst_rec.tool_rows.len(), 1, "should have 1 tool request");
    let tool_req = &asst_rec.tool_rows[0];
    assert_eq!(
        tool_req.get("tool_phase").and_then(Value::as_str),
        Some("request"),
    );
    assert_eq!(
        tool_req
            .get("tool_name")
            .and_then(Value::as_str),
        Some("create_memory"),
    );
}

#[test]
fn tool_result_message_has_tool_result_event() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);

    // Record 3 = tool result for first tool call (index 2)
    let tool_rec = &normalized[3];
    assert_eq!(
        tool_rec.event_rows.len(),
        1,
        "tool_result should produce 1 event"
    );

    let evt = &tool_rec.event_rows[0];
    assert_eq!(
        evt.get("event_kind").and_then(Value::as_str),
        Some("tool_result"),
    );
    assert_eq!(
        evt.get("actor_kind").and_then(Value::as_str),
        Some("tool"),
    );

    // Should have a tool response row
    assert_eq!(tool_rec.tool_rows.len(), 1, "should have 1 tool response");
    let tool_resp = &tool_rec.tool_rows[0];
    assert_eq!(
        tool_resp.get("tool_phase").and_then(Value::as_str),
        Some("response"),
    );

    // tool_call_id should chain through
    assert!(
        evt.get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("call_test"),
    );
}

#[test]
fn complex_assistant_message_has_thinking_text_tool_use() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);

    // Record 4 = second assistant message (index 3)
    // Has: thinking + text + tool_use = 3 events
    let asst_rec = &normalized[4];
    assert_eq!(
        asst_rec.event_rows.len(),
        3,
        "second assistant message: thinking + text + 1 tool_call"
    );

    // First: thinking
    assert_eq!(
        asst_rec.event_rows[0]
            .get("event_kind")
            .and_then(Value::as_str),
        Some("reasoning"),
    );

    // Second: text message
    assert_eq!(
        asst_rec.event_rows[1]
            .get("event_kind")
            .and_then(Value::as_str),
        Some("message"),
    );
    assert!(asst_rec.event_rows[1]
        .get("text_content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .contains("咖啡"));

    // Third: tool_call
    assert_eq!(
        asst_rec.event_rows[2]
            .get("event_kind")
            .and_then(Value::as_str),
        Some("tool_call"),
    );
    assert_eq!(
        asst_rec.event_rows[2]
            .get("tool_name")
            .and_then(Value::as_str),
        Some("exec_shell"),
    );
}

#[test]
fn final_assistant_message_has_thinking_and_text() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);

    // Record 6 = last assistant message (index 5)
    let last_rec = &normalized[6];
    assert_eq!(
        last_rec.event_rows.len(),
        2,
        "last assistant message: thinking + text"
    );

    // First: thinking
    assert_eq!(
        last_rec.event_rows[0]
            .get("event_kind")
            .and_then(Value::as_str),
        Some("reasoning"),
    );

    // Second: text
    assert_eq!(
        last_rec.event_rows[1]
            .get("event_kind")
            .and_then(Value::as_str),
        Some("message"),
    );
    assert_eq!(
        last_rec.event_rows[1]
            .get("actor_kind")
            .and_then(Value::as_str),
        Some("assistant"),
    );
}

#[test]
fn all_messages_share_a_stable_session_id() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);
    // The session_hint from the meta record should contain the session id
    let expected_prefix = "da13b054";
    
    for (i, rec) in normalized.iter().enumerate() {
        for row in &rec.event_rows {
            let session_id = row.get("session_id").and_then(Value::as_str).unwrap_or("");
            assert!(
                session_id.contains(expected_prefix),
                "record {i} session_id '{}' must contain '{}'",
                session_id,
                expected_prefix,
            );
        }
    }
}

#[test]
fn total_events_count_matches_expected() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);

    // 1 session_meta + 6 messages = 7 records
    assert_eq!(normalized.len(), 7, "should have 7 records (1 meta + 6 messages)");

    // Expected event counts per record:
    // [0] session_meta: 1 event
    // [1] user msg 0: 2 text events
    // [2] assistant msg 1: 1 thinking + 1 tool_call = 2
    // [3] user msg 2 (tool_result): 1 event
    // [4] assistant msg 3: 1 thinking + 1 text + 1 tool_call = 3
    // [5] user msg 4 (tool_result): 1 event
    // [6] assistant msg 5: 1 thinking + 1 text = 2
    // Total: 1 + 2 + 2 + 1 + 3 + 1 + 2 = 12
    let expected_event_counts = [1usize, 2, 2, 1, 3, 1, 2];
    for (i, (&expected, rec)) in expected_event_counts
        .iter()
        .zip(normalized.iter())
        .enumerate()
    {
        assert_eq!(
            rec.event_rows.len(),
            expected,
            "record {i} should have {expected} event(s), got {}",
            rec.event_rows.len(),
        );
    }
}

#[test]
fn error_rows_are_empty() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);
    for (i, rec) in normalized.iter().enumerate() {
        assert!(
            rec.error_rows.is_empty(),
            "record {i} should have no errors, got {} error(s): {:?}",
            rec.error_rows.len(),
            rec.error_rows
                .iter()
                .map(|r| r.get("error_text").and_then(Value::as_str))
                .collect::<Vec<_>>(),
        );
    }
}

#[test]
fn tool_result_chains_to_tool_call() {
    let doc = load_fixture();
    let normalized = normalize_all(&doc);

    // Record 3 (user msg 2): tool_result for call_test_memory_001
    let tool_resp_rec = &normalized[3];
    let tool_resp_event = &tool_resp_rec.event_rows[0];
    let resp_call_id = tool_resp_event
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    // Record 2 (assistant msg 1): tool_call for create_memory
    let tool_call_rec = &normalized[2];
    let tool_call_event = &tool_call_rec.event_rows[1]; // second event is tool_call
    let call_id = tool_call_event
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    assert_eq!(
        resp_call_id, call_id,
        "tool_result.tool_call_id '{}' should match tool_call.id '{}'",
        resp_call_id, call_id,
    );
}
