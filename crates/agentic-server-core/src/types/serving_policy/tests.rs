use super::*;

#[test]
fn actual_waits_replace_the_prior_and_change_priority() {
    let mut state = ServingLifecycleState::default();
    let initial = state.decision(true);
    state.observe(Event::ClientToolsDispatched, 100);
    state.observe(Event::ToolResultsReceived, 1_100);
    let measured = state.decision(true);
    assert!(measured.priority > initial.priority);
    assert_eq!(measured.expected_tool_wait_ms, 1_000);
    assert!(measured.resumed);
    assert_eq!(state.tool_wait_samples, 1);
    state.observe(Event::ClientToolsDispatched, 2_000);
    state.observe(Event::ToolResultsReceived, 62_000);
    assert!(state.decision(true).priority < measured.priority);
}

#[test]
fn actual_parent_dependencies_increase_priority_only_with_tools() {
    let mut state = ServingLifecycleState::default();
    let lifecycle = state.decision(true);
    assert_eq!(lifecycle.expected_tool_wait_ms, 10_000);
    state.parent_waiting = true;
    assert!(state.decision(true).priority > lifecycle.priority);
    assert_eq!(state.decision(false).priority, 0);
}

#[test]
fn expiry_clock_changes_mailbox_waits_and_task_cleanup_do_not_train_tool_latency() {
    for (start, end, event) in [
        (100, 50, Event::ClientToolsDispatched),
        (0, 3_600_001, Event::ClientToolsDispatched),
        (0, 100, Event::MailboxWaitStarted),
    ] {
        let mut state = ServingLifecycleState::default();
        state.observe(event, start);
        state.observe(Event::ToolResultsReceived, end);
        assert_eq!(state.tool_wait_samples, 0);
        assert!(state.observed_tool_wait_ms.is_none());
    }
    let mut state = ServingLifecycleState::default();
    state.observe(Event::ClientToolsDispatched, 100);
    state.observe(Event::TaskInterrupted, 200);
    assert!(state.wait.is_none());
    state.observe(Event::ToolResultsReceived, 300);
    assert_eq!(state.tool_wait_samples, 0);
}

#[test]
fn continuation_round_trip_preserves_pending_wait_and_accepts_older_state() {
    let mut state = ServingLifecycleState::default();
    state.observe(Event::ClientToolsDispatched, 100);
    let json = serde_json::to_string(&state).unwrap();
    let mut restored: ServingLifecycleState = serde_json::from_str(&json).unwrap();
    restored.observe(Event::ToolResultsReceived, 2_100);
    assert_eq!(restored.observed_tool_wait_ms, Some(2_000));
    assert_eq!(
        serde_json::from_str::<ServingLifecycleState>("{}").unwrap(),
        ServingLifecycleState::default()
    );
}

#[test]
fn restart_keeps_measured_history_but_clears_the_previous_wait() {
    let mut state = ServingLifecycleState::default();
    state.observe(Event::GatewayToolsStarted, 0);
    state.observe(Event::ToolResultsReceived, 2_000);
    state.observe(Event::ClientToolsDispatched, 2_100);
    state.restart();
    assert!(state.wait.is_none());
    assert!(!state.resumed);
    assert_eq!(state.observed_tool_wait_ms, Some(2_000));
}

#[test]
fn compaction_preserves_an_unresolved_tools_wait() {
    let mut state = ServingLifecycleState::default();
    state.observe(Event::ClientToolsDispatched, 100);
    state.observe(Event::ContextReplaced, 900);
    state.observe(Event::ToolResultsReceived, 1_100);
    assert_eq!(state.observed_tool_wait_ms, Some(1_000));
    assert_eq!(state.tool_wait_samples, 1);
}

#[test]
fn per_tool_history_uses_only_matching_returns_and_caps_history() {
    let mut waits = ToolWaits::default();
    for ms in 1..=34 {
        waits.dispatch("shell", "id");
        waits.resolve("id", ms * 1000);
    }
    for (id, ms) in [("wrong", 9), ("id", 0), ("id", 3_600_001)] {
        waits.dispatch("shell", "id");
        waits.resolve(id, ms);
    }
    let state = ServingLifecycleState {
        tool_waits: Some(waits),
        ..Default::default()
    };
    let restored: ServingLifecycleState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    let plan = restored.tool_retention();
    let timing = plan.timing("shell");
    assert_eq!((timing.samples, timing.median_ms, timing.p90_ms), (32, 18_500, 31_000));
    assert_eq!(plan.timing("search").samples, 0);
    assert_eq!(plan.decision(timing).retention_duration_ms, 60_000);
}

#[test]
fn named_function_decision_preserves_the_resume_event() {
    let mut state = ServingLifecycleState::default();
    state.observe(Event::ClientToolsDispatched, 100);
    state.observe(Event::ToolResultsReceived, 1_100);
    let resumed = state.tool_retention();
    let timing = resumed.timing("read");
    let decision = resumed.decision(timing);
    assert!(decision.resumed);

    state.observe(Event::ClientToolsDispatched, 1_200);
    let next = state.tool_retention().decision(timing);
    assert!(!next.resumed);
    assert_eq!(next.priority, decision.priority);
}

#[test]
fn per_tool_history_ranks_by_median_and_protects_until_twice_p90() {
    let mut waits = ToolWaits::default();
    for ms in [200, 600, 1_000, 4_000, 12_000] {
        waits.dispatch("search", "id");
        waits.resolve("id", ms);
    }
    waits.dispatch("read", "file");
    waits.resolve("file", 20);
    let state = ServingLifecycleState {
        tool_waits: Some(waits),
        ..Default::default()
    };
    let plan = state.tool_retention();
    for (tool, priority, ttl) in [("search", 100, 24_000), ("read", 100, 1_000), ("new", 60, 20_000)] {
        let d = plan.decision(plan.timing(tool));
        assert_eq!((d.priority, d.retention_duration_ms), (priority, ttl));
    }
}

#[test]
fn per_tool_history_bounds_names_and_clears_pending_on_interruption() {
    let mut waits = ToolWaits::default();
    for i in 0..17 {
        waits.dispatch(&format!("tool-{i}"), "id");
        waits.resolve("id", 3000);
    }
    waits.dispatch("read", "pending");
    let mut state = ServingLifecycleState {
        tool_waits: Some(waits),
        ..Default::default()
    };
    state.observe(ServingLifecycleEvent::TaskInterrupted, 1);
    state.tool_waits.as_mut().unwrap().resolve("pending", 200);
    let plan = state.tool_retention();
    assert_eq!(plan.timing("tool-0").samples, 0);
    assert_eq!(plan.timing("tool-1").samples, 1);
    assert_eq!(plan.timing("read").samples, 0);
}
