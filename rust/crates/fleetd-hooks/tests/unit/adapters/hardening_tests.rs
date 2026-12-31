use super::*;

#[test]
fn agy_hook_transcript_spelling_normalizes_route_invocation_and_request() {
    let root = std::env::temp_dir().join(format!("fleet-adapters-agy-spelling-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let logs = root.join("brain").join("conv-1234").join(".system_generated").join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let canonical = logs.join("transcript.jsonl");
    let row = json!({
        "step_index": 5,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "content": "<USER_REQUEST>\nhello from agy\n</USER_REQUEST>"
    });
    std::fs::write(&canonical, format!("{row}\n")).unwrap();

    let canonical_s = canonical.to_string_lossy().into_owned();
    let hook_s = logs.join("conv-1234.jsonl").to_string_lossy().into_owned();
    let dotdot_s = format!(
        "{}/brain/conv-1234/./.system_generated/logs/sub/../conv-1234.jsonl",
        root.to_string_lossy()
    );
    let other_s = logs.join("other.jsonl").to_string_lossy().into_owned();
    let trav_s = "../../.system_generated/logs/...jsonl".to_string();
    let claude_s = "/tmp/claude/sess.jsonl".to_string();

    let make_payload = |tp: &str| {
        json!({
            "conversationId": "conv-1234",
            "invocationNum": 0,
            "transcriptPath": tp,
        })
        .as_object()
        .unwrap()
        .clone()
    };

    // 1. route() / agy_prompt_proof reads real transcript.jsonl and emits normalized transcript_path.
    let rt = AdapterRuntime::new(AdapterConfig::default());
    let (ev, mapped) = rt
        .route(AdapterKind::Agy, "agy:PreInvocation", &make_payload(&hook_s))
        .expect("hook spelling <id>.jsonl must route via real transcript.jsonl");
    assert_eq!(ev, Event::UserPromptSubmit);
    assert_eq!(mapped.get("prompt").and_then(Value::as_str), Some("hello from agy"));
    assert_eq!(mapped.get("transcript_path").and_then(Value::as_str), Some(canonical_s.as_str()));

    // 2. agy_invocation fallback (no initialNumSteps) reads real transcript.jsonl for both direct and ./.. forms.
    assert_eq!(
        rt.agy_invocation(&make_payload(&hook_s)),
        Some(("conv-1234".to_string(), Some(AgyInvocationKey::Record(5))))
    );
    assert_eq!(
        rt.agy_invocation(&make_payload(&dotdot_s)),
        Some(("conv-1234".to_string(), Some(AgyInvocationKey::Record(5))))
    );

    // 3. normalize_request (agy_request) names the written file for every .jsonl of the conversation's logs, however
    // agy spells it, and leaves a path outside one unchanged.
    for (input, expected) in [
        (hook_s.as_str(), canonical_s.as_str()),
        (dotdot_s.as_str(), canonical_s.as_str()),
        (canonical_s.as_str(), canonical_s.as_str()),
        (other_s.as_str(), canonical_s.as_str()),
        (trav_s.as_str(), trav_s.as_str()),
        (claude_s.as_str(), claude_s.as_str()),
    ] {
        let (stop_ev, norm) = rt
            .normalize_request(AdapterKind::Agy, "agy:Stop", &make_payload(input))
            .expect("agy:Stop normalizes");
        assert_eq!(stop_ev, Event::Stop);
        assert_eq!(
            norm.get("transcript_path").and_then(Value::as_str),
            Some(expected),
            "input={input}"
        );
    }

    // 4. `..` traversal must NOT resolve to transcript.jsonl.
    let rt_fresh = AdapterRuntime::new(AdapterConfig::default());
    let p = make_payload(&trav_s);
    assert!(rt_fresh.route(AdapterKind::Agy, "agy:PreInvocation", &p).is_none(), "rejected path must not route: {trav_s}");
    assert_eq!(
        rt_fresh.agy_invocation(&p),
        Some(("conv-1234".to_string(), None)),
        "rejected path must not read transcript.jsonl: {trav_s}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn agy_adapter_normalizes_transcript_full_chunks_and_artifact_dir_fallback() {
    let root = std::env::temp_dir().join(format!(
        "agy-adapter-transcript-full-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let brain_conv = root.join("brain/conv-5678");
    let logs = brain_conv.join(".system_generated/logs");
    let chunks = logs.join("chunks/transcript");
    let convs = root.join("conversations");
    std::fs::create_dir_all(&chunks).unwrap();
    std::fs::create_dir_all(&convs).unwrap();
    let canonical = logs.join("transcript.jsonl");
    let full = logs.join("transcript_full.jsonl");
    let chunk = chunks.join("00000002.jsonl");
    let db = convs.join("conv-5678.db");
    std::fs::write(&canonical, "{\"step_index\":1}\n").unwrap();
    std::fs::write(&full, "{\"step_index\":1}\n").unwrap();
    std::fs::write(&chunk, "{\"step_index\":1}\n").unwrap();
    std::fs::write(&db, b"sqlite").unwrap();
    let canonical_s = canonical.to_string_lossy().into_owned();

    let rt = AdapterRuntime::new(AdapterConfig::default());
    for raw in [
        full.to_string_lossy().into_owned(),
        chunk.to_string_lossy().into_owned(),
        db.to_string_lossy().into_owned(),
    ] {
        let payload = json!({
            "conversationId": "conv-5678",
            "transcriptPath": raw,
            "toolCall": {
                "name": "invoke_subagent",
                "args": { "TypeName": "self", "Role": "Worker", "Prompt": "go" }
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let (ev, norm) = rt
            .normalize_request(AdapterKind::Agy, "agy:PreToolUse", &payload)
            .expect("agy:PreToolUse normalizes");
        assert_eq!(ev, Event::PreToolUse);
        assert_eq!(
            norm.get("transcript_path").and_then(Value::as_str),
            Some(canonical_s.as_str()),
            "must normalize {raw} -> {canonical_s}"
        );
    }

    // Artifact directory fallback when transcriptPath is absent.
    let payload_art = json!({
        "conversationId": "conv-5678",
        "artifactDirectoryPath": brain_conv.to_string_lossy(),
        "toolCall": {
            "name": "invoke_subagent",
            "args": { "TypeName": "self", "Role": "Worker", "Prompt": "go" }
        }
    })
    .as_object()
    .unwrap()
    .clone();
    let (_, norm_art) = rt
        .normalize_request(AdapterKind::Agy, "agy:PreToolUse", &payload_art)
        .expect("artifactDirectoryPath normalizes");
    assert_eq!(
        norm_art.get("transcript_path").and_then(Value::as_str),
        Some(canonical_s.as_str()),
        "artifactDirectoryPath fallback must resolve canonical transcript.jsonl"
    );

    let _ = std::fs::remove_dir_all(&root);
}
