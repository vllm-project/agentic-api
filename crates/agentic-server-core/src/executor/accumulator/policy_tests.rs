use std::collections::HashSet;

use super::*;
use crate::events::SseLine;
use crate::executor::pipeline::RoundIngestion;
use crate::executor::translate::TranslationContext;
use crate::executor::translate::TranslationDispatcher;
use crate::tool::ToolType;
use serde_json::json;

#[test]
fn non_data_lines_do_not_change_lifecycle_or_satisfy_strict_finalization() {
    for validation in [Validation::Strict, Validation::Lenient] {
        let mut acc = ResponseAccumulator::with_validation(validation);
        let mut translator = TranslationDispatcher::new(TranslationContext::default());
        for line in ["", ": heartbeat", "event: response.created", "data:   ", "data:[DONE]"] {
            assert!(
                RoundIngestion::translate_line(&mut acc, SseLine::parse(line), &mut translator)
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(acc.stream_lifecycle, StreamLifecycle::AwaitingCreated);
        assert!(acc.finish_strict_stream().is_err());

        for event in [
            json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
            json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[]}}),
        ] {
            RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data:{event}")), &mut translator)
                .unwrap();
        }
        for line in [": heartbeat", "data: [DONE]"] {
            assert!(
                RoundIngestion::translate_line(&mut acc, SseLine::parse(line), &mut translator)
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(acc.stream_lifecycle, StreamLifecycle::Terminal);
        acc.finish_strict_stream().unwrap();
        translator.finish().unwrap();
    }
}

#[test]
fn lenient_terminal_is_absorbing_and_the_first_terminal_stays_authoritative() {
    let mut acc = ResponseAccumulator::with_validation(Validation::Lenient);
    let mut translator = TranslationDispatcher::new(TranslationContext::default());
    let opening = json!({"type": "message", "id": "msg_1", "role": "assistant",
        "status": "in_progress", "content": []});
    let part = json!({"type": "output_text", "text": "HELLO", "annotations": [], "logprobs": []});
    let mut done = opening.clone();
    done["status"] = json!("completed");
    done["content"] = json!([part]);
    for event in [
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":opening}),
        json!({"type":"response.output_item.done","output_index":0,"item":done}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[done]}}),
    ] {
        RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {event}")), &mut translator).unwrap();
    }
    assert_eq!(acc.stream_lifecycle, StreamLifecycle::Terminal);

    // A late upstream event must not resurrect the stream, change the response
    // identity, append output, overwrite the terminal status, or emit a frame.
    let late_item = json!({"type": "message", "id": "msg_2", "role": "assistant",
        "status": "completed", "content": [part]});
    for event in [
        json!({"type":"response.created","response":{"id":"resp_2","status":"in_progress"}}),
        json!({"type":"response.in_progress","response":{"id":"resp_2","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":late_item}),
        json!({"type":"response.output_item.done","output_index":0,"item":late_item}),
        json!({"type":"response.failed","response":{"id":"resp_2","status":"failed"}}),
        json!({"type":"response.incomplete","response":{"id":"resp_2","status":"incomplete"}}),
    ] {
        assert!(
            RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {event}")), &mut translator)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(acc.stream_lifecycle, StreamLifecycle::Terminal);
    assert_eq!(acc.response_id, "resp_1");
    let payload = acc.finish("model", None).unwrap();
    assert_eq!(payload.status, "completed");
    assert_eq!(serde_json::to_value(&payload.output).unwrap(), json!([done]));
}

#[test]
fn strict_rejects_a_second_created_after_the_terminal_event() {
    let mut acc = ResponseAccumulator::with_validation(Validation::Strict);
    let mut translator = TranslationDispatcher::new(TranslationContext::default());
    for event in [
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[]}}),
    ] {
        RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {event}")), &mut translator).unwrap();
    }
    let late = json!({"type":"response.created","response":{"id":"resp_2","status":"in_progress"}});
    let error = RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {late}")), &mut translator)
        .unwrap_err();
    assert!(error.to_string().contains("after its terminal event"));
}

/// A terminal frame from a different response id is not a repeated terminal:
/// a second response leaking into the stream must not overwrite the first
/// response's usage, service tier, or error.
#[test]
fn lenient_absorbs_a_repeated_terminal_from_another_response_id() {
    let mut acc = ResponseAccumulator::with_validation(Validation::Lenient);
    let mut translator = TranslationDispatcher::new(TranslationContext::default());
    let terminal = |id: &str, tokens: i64, tier: &str, code: &str| {
        json!({"type": "response.failed", "response": {
            "id": id, "status": "failed", "output": [],
            "usage": {"input_tokens": tokens, "output_tokens": tokens, "total_tokens": tokens * 2},
            "service_tier": tier,
            "error": {"code": code, "message": code}
        }})
    };
    for event in [
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
        terminal("resp_1", 1, "default", "first"),
    ] {
        RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {event}")), &mut translator).unwrap();
    }
    assert_eq!(acc.stream_lifecycle, StreamLifecycle::Terminal);

    let late = terminal("resp_2", 99, "scale", "second");
    assert!(
        RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {late}")), &mut translator)
            .unwrap()
            .is_none(),
        "a terminal from another response id must be absorbed"
    );

    let payload = acc.finish("model", None).unwrap();
    assert_eq!(payload.id, "resp_1");
    assert_eq!(payload.status, "error");
    assert_eq!(payload.usage.as_ref().unwrap().input_tokens, 1);
    assert_eq!(payload.service_tier.as_deref(), Some("default"));
    assert_eq!(payload.error.as_ref().unwrap()["code"], "first");
}

/// The existing contract: a repeated terminal for the same response refreshes
/// usage, service tier, and terminal details rather than being dropped.
#[test]
fn lenient_repeated_terminal_from_the_same_response_id_refreshes_terminal_fields() {
    let mut acc = ResponseAccumulator::with_validation(Validation::Lenient);
    let mut translator = TranslationDispatcher::new(TranslationContext::default());
    let terminal = |tokens: i64, tier: &str, code: &str| {
        json!({"type": "response.failed", "response": {
            "id": "resp_1", "status": "failed", "output": [],
            "usage": {"input_tokens": tokens, "output_tokens": tokens, "total_tokens": tokens * 2},
            "service_tier": tier,
            "error": {"code": code, "message": code}
        }})
    };
    for event in [
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
        terminal(1, "default", "first"),
        terminal(2, "scale", "second"),
    ] {
        RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {event}")), &mut translator).unwrap();
    }

    let payload = acc.finish("model", None).unwrap();
    assert_eq!(payload.usage.as_ref().unwrap().input_tokens, 2);
    assert_eq!(payload.service_tier.as_deref(), Some("scale"));
    assert_eq!(payload.error.as_ref().unwrap()["code"], "second");
}

#[test]
fn lenient_absorbs_a_post_terminal_frame_with_an_invalid_output_index() {
    let mut acc = ResponseAccumulator::with_validation(Validation::Lenient);
    let mut translator = TranslationDispatcher::new(TranslationContext::default());
    for event in [
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[]}}),
    ] {
        RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {event}")), &mut translator).unwrap();
    }
    assert_eq!(acc.stream_lifecycle, StreamLifecycle::Terminal);

    // Normalization runs before the terminal guard, so a late frame that the
    // normalizer rejects must still be absorbed instead of failing the round.
    let late = json!({"type":"response.output_text.delta","output_index":-1,"item_id":"msg_1","delta":"late"});
    assert!(
        RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {late}")), &mut translator)
            .unwrap()
            .is_none()
    );
    assert_eq!(acc.stream_lifecycle, StreamLifecycle::Terminal);
    assert_eq!(acc.response_id, "resp_1");
    let payload = acc.finish("model", None).unwrap();
    assert_eq!(payload.status, "completed");
    assert!(payload.output.is_empty());
}

#[test]
fn strict_rejects_a_post_terminal_frame_with_an_invalid_output_index() {
    let mut acc = ResponseAccumulator::with_validation(Validation::Strict);
    let mut translator = TranslationDispatcher::new(TranslationContext::default());
    for event in [
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[]}}),
    ] {
        RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {event}")), &mut translator).unwrap();
    }
    assert_eq!(acc.stream_lifecycle, StreamLifecycle::Terminal);

    let late = json!({"type":"response.output_text.delta","output_index":-1,"item_id":"msg_1","delta":"late"});
    let error = RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {late}")), &mut translator)
        .unwrap_err();
    assert!(error.to_string().contains("invalid 'output_index'"));
}

#[test]
fn an_invalid_output_index_before_the_terminal_event_is_rejected_by_both_policies() {
    for validation in [Validation::Strict, Validation::Lenient] {
        let mut acc = ResponseAccumulator::with_validation(validation);
        let mut translator = TranslationDispatcher::new(TranslationContext::default());
        for event in [
            json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
            json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
        ] {
            RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {event}")), &mut translator)
                .unwrap();
        }
        assert_eq!(acc.stream_lifecycle, StreamLifecycle::InProgress);

        let invalid = json!({"type":"response.output_text.delta","output_index":-1,"item_id":"msg_1","delta":"late"});
        let error =
            RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {invalid}")), &mut translator)
                .unwrap_err();
        assert!(error.to_string().contains("invalid 'output_index'"));
        assert_eq!(acc.stream_lifecycle, StreamLifecycle::InProgress);
    }
}

#[test]
fn malformed_data_is_rejected_or_skipped_without_affecting_translation() {
    for validation in [Validation::Strict, Validation::Lenient] {
        let mut acc = ResponseAccumulator::with_validation(validation);
        let mut translator = TranslationDispatcher::new(TranslationContext::default());
        for line in [
            "data:{",
            "data: null",
            "data: []",
            "data: {\"type\":3}",
            r#"data: {"type":"response.output_text.delta","agent":{"agent_name":3}}"#,
        ] {
            let result = RoundIngestion::translate_line(&mut acc, SseLine::parse(line), &mut translator);
            match validation {
                Validation::Strict => assert!(result.unwrap_err().to_string().contains("malformed data frame")),
                Validation::Lenient => assert!(result.unwrap().is_none()),
            }
            assert_eq!(acc.stream_lifecycle, StreamLifecycle::AwaitingCreated);
            assert_eq!(acc.slots.len(), 0);
        }
        assert!(translator.finish().unwrap().unfinished_tool_search_item_ids.is_empty());
    }
}

#[test]
fn both_policies_translate_the_same_accepted_custom_call() {
    let mut public_streams = Vec::new();
    for validation in [Validation::Strict, Validation::Lenient] {
        let mut acc = ResponseAccumulator::with_validation(validation);
        let context = TranslationContext::new(
            HashMap::from([("raw_echo".to_owned(), ToolType::Custom)]),
            HashSet::new(),
            false,
        );
        let mut translator = TranslationDispatcher::new(context);
        let mut frames = Vec::new();
        let item = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"raw_echo",
            "arguments":"{\"input\":\"hi\"}","status":"completed"});
        for event in [
            json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
            json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"raw_echo","arguments":"","status":"in_progress"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"input\":\"hi\"}"}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_1","name":"raw_echo","arguments":"{\"input\":\"hi\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[item]}}),
        ] {
            let translated =
                RoundIngestion::translate_line(&mut acc, SseLine::parse(&format!("data: {event}")), &mut translator)
                    .unwrap()
                    .unwrap();
            frames.extend(
                translated
                    .frames
                    .into_iter()
                    .map(|frame| serde_json::to_value(frame.wire).unwrap()),
            );
        }
        acc.finish_strict_stream().unwrap();
        translator.finish().unwrap();
        assert_eq!(frames[2]["item"]["type"], "custom_tool_call");
        assert_eq!(frames[3]["delta"], "hi");
        assert_eq!(frames[4]["type"], "response.custom_tool_call_input.done");
        assert_eq!(frames[5]["item"]["input"], "hi");
        public_streams.push(frames);
    }
    assert_eq!(public_streams[0], public_streams[1]);
}
