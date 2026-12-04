use super::*;
use serde_json::json;

const SESSION: &str = "ee2c3d39-30ac-42d2-a361-5d72f1e5781c";

fn verify_tracker() -> StageSubmission<'static> {
    StageSubmission::for_request(SESSION, StageProtocol::Verify, Some("Verify")).unwrap()
}

fn submission(id: &str) -> (Value, Value) {
    let report = json!({
        "opsx_status": "VERIFIED",
        "summary": "0001-3-gate passed. Campaign final acceptance is separate.",
        "review": {"findings": [], "areas": [{
            "id":"delete-conditions","sources":["acceptance/observations.md"],
            "paths":["src/components/namespace/ordinary_delete.go"],"status":"reviewed",
            "limitations":"Conditional deletes slice only."
        }]}
    });
    let call = json!({"type":"assistant","session_id":SESSION,"parent_tool_use_id":null,
        "message":{"content":[{"type":"tool_use","id":id,"name":"StructuredOutput","input":report}]}});
    let ack = json!({"type":"user","session_id":SESSION,"parent_tool_use_id":null,
        "message":{"content":[{"type":"tool_result","tool_use_id":id,"content":"Structured output provided successfully"}]}});
    (call, ack)
}

#[test]
fn only_an_acknowledged_current_session_review_can_be_recovered() {
    let (call, ack) = submission("verify");
    for (pointer, value) in [
        ("/session_id", json!("another-turn")),
        ("/parent_tool_use_id", json!("delegate")),
        ("/type", json!("assistant")),
        ("/message/content/0/tool_use_id", json!("another-call")),
        ("/message/content/0/content", json!("error handling tool")),
    ] {
        let mut tracker = verify_tracker();
        tracker.observe(&call.to_string());
        let mut other = ack.clone();
        *other.pointer_mut(pointer).unwrap() = value;
        tracker.observe(&other.to_string());
        assert!(tracker.finish_at().is_none(), "{pointer}");
    }
    for (pointer, value) in [
        ("/parent_tool_use_id", json!("delegate")),
        ("/session_id", json!("another-turn")),
        ("/message/content/0/name", json!("Bash")),
        ("/message/content/0/input/review", json!({})),
        ("/message/content/0/input/opsx_status", json!("READY")),
    ] {
        let mut tracker = verify_tracker();
        let mut other = call.clone();
        *other.pointer_mut(pointer).unwrap() = value;
        tracker.observe(&other.to_string());
        tracker.observe(&ack.to_string());
        assert!(tracker.finish_at().is_none(), "{pointer}");
    }
    let mut tracker = verify_tracker();
    tracker.observe(&call.to_string());
    assert!(tracker.finish_at().is_none());
    let mut rejected = ack.clone();
    rejected["message"]["content"][0]["is_error"] = json!(true);
    tracker.observe(&rejected.to_string());
    tracker.observe(&ack.to_string());
    assert!(tracker.finish_at().is_none());

    let mut replay = call.clone();
    replay["isReplay"] = json!(true);
    tracker.observe(&replay.to_string());
    tracker.observe(&ack.to_string());
    assert!(tracker.finish_at().is_none());
}

#[test]
fn only_apply_uses_an_acknowledged_worker_ready() {
    for stage in [None, Some("Explore"), Some("Repair")] {
        assert!(StageSubmission::for_request(SESSION, StageProtocol::Worker, stage).is_none());
    }
    assert!(StageSubmission::for_request(SESSION, StageProtocol::Ready, Some("Apply")).is_none());

    let (mut call, ack) = submission("apply-status");
    let input = "/message/content/0/input";
    for invalid in [
        json!({"opsx_status":"INCOMPLETE","summary":"Waiting for versioned-native."}),
        json!({"opsx_status":"BLOCKED","summary":"Input required."}),
        json!({"opsx_status":"TOO_LARGE","summary":"Capacity reached."}),
        json!({"opsx_status":"READY"}),
        json!({"opsx_status":"READY","summary":"Wrong schema","review":{}}),
    ] {
        let mut tracker =
            StageSubmission::for_request(SESSION, StageProtocol::Worker, Some("Apply")).unwrap();
        *call.pointer_mut(input).unwrap() = invalid;
        tracker.observe(&call.to_string());
        tracker.observe(&ack.to_string());
        assert!(tracker.finish_at().is_none());
    }
    let mut tracker =
        StageSubmission::for_request(SESSION, StageProtocol::Worker, Some("Apply")).unwrap();
    *call.pointer_mut(input).unwrap() =
        json!({"opsx_status":"READY","summary":"versioned-native 56/56 and models passed."});
    tracker.observe(&call.to_string());
    assert!(tracker.finish_at().is_none());
    let mut wrong_ack = ack.clone();
    wrong_ack["message"]["content"][0]["tool_use_id"] = json!("other-call");
    tracker.observe(&wrong_ack.to_string());
    assert!(tracker.finish_at().is_none());
    tracker.observe(&ack.to_string());
    assert!(tracker.finish_at().is_some());

    // A new tool action during the grace window supersedes the submission.
    call["message"]["content"][0]["name"] = json!("Bash");
    tracker.observe(&call.to_string());
    assert!(tracker.into_result().is_none());
}

#[test]
fn repeated_submissions_keep_the_original_deadline_until_the_review_changes() {
    let mut tracker = verify_tracker();
    let (call, ack) = submission("first");
    tracker.observe(&call.to_string());
    tracker.observe(&ack.to_string());
    let original = tracker.finish_at().unwrap();
    let (mut call, mut ack) = submission("second");
    ack["message"]["content"][0]["is_error"] = json!(false);
    tracker.observe(&call.to_string());
    tracker.observe(&ack.to_string());
    assert_eq!(tracker.finish_at(), Some(original));
    call["message"]["content"][0]["input"]["opsx_status"] = json!("BLOCKED");
    tracker.observe(&call.to_string());
    assert!(tracker.finish_at().is_none());
    tracker.observe(&ack.to_string());
    assert_eq!(tracker.into_result().unwrap().signal, StageSignal::Blocked);
}

#[test]
fn acknowledged_review_goes_through_normal_coverage_validation() {
    let (mut call, mut ack) = submission("partial");
    call["message"]["content"][0]["input"]["review"]["areas"][0]["status"] = json!("partial");
    ack["message"]["content"][0]["content"] =
        json!([{"type":"text","text":"Structured output provided successfully"}]);
    let mut tracker = verify_tracker();
    tracker.observe(&call.to_string());
    tracker.observe(&ack.to_string());
    assert_eq!(
        tracker.into_result().unwrap().signal,
        StageSignal::Incomplete
    );
}

#[cfg(unix)]
#[test]
fn s3_conditionals_repeated_verified_submissions_finish_despite_background_monitors() {
    use crate::usage::tests::RecordingUi;
    let directory = std::env::temp_dir().join(format!("opsx-verify-monitor-{}", Uuid::new_v4()));
    fs::create_dir_all(&directory).unwrap();
    let mut stream = String::new();
    for n in 0..4 {
        let (call, ack) = submission(&format!("report-{n}"));
        for event in [
            call,
            ack,
            json!({"type":"system","subtype":"task_notification","session_id":SESSION}),
        ] {
            stream.push_str(&event.to_string());
            stream.push('\n');
        }
    }
    let mut other_session =
        json!({"type":"result","session_id":"unrelated","result":"OPSX_STATUS: BLOCKED"});
    stream.push_str(&format!("{other_session}\n"));
    other_session["session_id"] = json!(SESSION);
    other_session["parent_tool_use_id"] = json!("delegate");
    stream.push_str(&format!("{other_session}\n"));
    fs::write(directory.join("events"), stream).unwrap();
    let script = directory.join("claude.sh");
    fs::write(&script, "IFS= read -r prompt\ncat events\nsleep 20\n").unwrap();
    let launcher = shell_launcher(&script);
    let ui = RecordingUi::default();
    *ui.stage_override.lock().unwrap() = Some("Verify".into());
    let backend = ClaudeBackend::new(&directory, &launcher, "auto", true, None, 0, &ui)
        .with_stage_timeout(Duration::from_secs(8));
    let session = SessionMode::New {
        id: SessionId::new(SESSION),
        name: None,
    };
    let result = backend
        .invoke(
            session.clone(),
            "Verify the deletes slice",
            "Verify",
            StageProtocol::Verify,
        )
        .unwrap();
    assert_eq!(result.signal, StageSignal::Verified);
    assert_eq!(result.session_id.as_deref(), Some(SESSION));
    assert_eq!(result.review.unwrap().areas[0].id, "delete-conditions");
    assert_eq!(ui.records.lock().unwrap().len(), 1);

    // A normal final event arriving during the grace window has precedence.
    let terminal = json!({"type":"result","session_id":SESSION,"subtype":"success","structured_output":{
        "opsx_status":"BLOCKED","summary":"New external input is required","review":{"findings":[],"areas":[]}}});
    fs::write(directory.join("terminal"), terminal.to_string()).unwrap();
    fs::write(&script, "IFS= read -r prompt\ncat events terminal\n").unwrap();
    let result = backend
        .invoke(
            session.clone(),
            "Verify the deletes slice",
            "Verify",
            StageProtocol::Verify,
        )
        .unwrap();
    assert_eq!(result.signal, StageSignal::Blocked);

    let failure = json!({"type":"result","session_id":SESSION,"subtype":"error_during_execution",
        "is_error":true,"result":"simulated provider failure"});
    fs::write(directory.join("terminal"), failure.to_string()).unwrap();
    let error = backend
        .invoke(session.clone(), "Verify", "Verify", StageProtocol::Verify)
        .unwrap_err();
    assert!(
        error.to_string().contains("simulated provider failure"),
        "{error:#}"
    );

    fs::write(
        &script,
        "IFS= read -r prompt\ncat events\necho 'simulated CLI failure' >&2\nexit 17\n",
    )
    .unwrap();
    let error = backend
        .invoke(session.clone(), "Verify", "Verify", StageProtocol::Verify)
        .unwrap_err();
    assert!(
        error.to_string().contains("simulated CLI failure"),
        "{error:#}"
    );

    fs::write(&script, "IFS= read -r prompt\ncat events\nsleep 20\n").unwrap();
    let error = backend
        .with_stage_timeout(Duration::from_millis(300))
        .invoke(session, "Verify", "Verify", StageProtocol::Verify)
        .unwrap_err();
    assert!(error.is::<WorkerEscalationRequested>(), "{error:#}");
    fs::remove_dir_all(&directory).unwrap();
}
