//! Voice startup, shutdown, and retry maintain one active owned session.

use super::super::session_lock::SessionLock;
use super::*;
use crate::app_event::RealtimeWebrtcStartupFailure;
use crate::chatwidget::tests::helpers::drain_insert_history;
use crate::system_sleep::publish;
use pretty_assertions::assert_eq;

#[cfg(target_os = "macos")]
#[tokio::test]
async fn returning_to_another_thread_discards_stale_focus_replay() {
    let (mut chat, _, _, _) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.pending_focus_reply = Some((
        ThreadId::new(),
        "old-turn".into(),
        "old-item".into(),
        "Reply from a different thread".into(),
    ));
    chat.deliver_focus_reply();
    assert!(chat.pending_focus_reply.is_none());
    assert!(chat.realtime_conversation.verbatim_speech_sender.is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn herdr_background_launch_is_distinct_from_unknown_focus() {
    use super::super::focus::selected_terminal;
    let active = br#"{"agent":"t2"}"#;
    assert_eq!(selected_terminal("t1", active), Some(false));
    assert_eq!(selected_terminal("t2", active), Some(true));
    assert_eq!(selected_terminal("t1", br#"{"agent":null}"#), Some(false));
    assert_eq!(selected_terminal("t1", b"{}"), None);
    assert_eq!(selected_terminal("t1", b"invalid"), None);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn repeated_focus_handoffs_release_the_call_even_before_stop_acknowledgement() {
    use super::super::focus::Mode;
    use crate::tui::TuiEvent;

    let (mut a, _, _, _) = make_chatwidget_manual_with_sender().await;
    let (mut b, _, _, _) = make_chatwidget_manual_with_sender().await;
    let first = ThreadId::new();
    let second = ThreadId::new();
    let directory = tempfile::tempdir().unwrap();

    for _ in 0..2 {
        for (chat, thread) in [(&mut a, first), (&mut b, second)] {
            chat.thread_id = Some(thread);
            chat.handle_voice_focus_mode(&TuiEvent::FocusGained, true, Mode::FollowFocus);
            assert_eq!(chat.voice_focus_start.map(|(id, _)| id), Some(thread));
            activate_voice_for_thread(chat, thread);
            chat.realtime_conversation.dictation = true;
            chat.realtime_conversation.call = Some(codex_realtime_webrtc::VoiceCall::new(
                directory.path().join("voice.lock"),
            ));
            chat.handle_voice_focus_mode(&TuiEvent::FocusLost, true, Mode::FollowFocus);
            chat.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
            chat.yield_voice_to_focused_tab();
            assert!(chat.realtime_conversation.call.is_none());
            assert!(!chat.voice_focus_allows_playback);
            chat.realtime_stop_submitted();
            assert!(!chat.realtime_conversation_is_running());
            chat.schedule_voice_focus_start();
            assert!(chat.voice_focus_start.is_none());
            chat.handle_voice_focus_mode(&TuiEvent::FocusLost, true, Mode::FollowFocus);
            assert!(!chat.voice_focus_allows_playback);
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn dictation_focus_modes_release_or_keep_the_owning_session() {
    use super::super::focus::Mode;
    use crate::tui::TuiEvent;

    let (mut chat, _, _, _) = make_chatwidget_manual_with_sender().await;
    let thread = activate_voice(&mut chat);
    chat.realtime_conversation.dictation = true;

    chat.handle_voice_focus_mode(&TuiEvent::FocusLost, true, Mode::Manual);
    assert!(chat.realtime_dictation_is_running());
    assert!(chat.voice_focus_start.is_none());

    chat.handle_voice_focus_mode(&TuiEvent::FocusLost, true, Mode::FollowFocus);
    assert!(chat.realtime_dictation_is_running());
    assert!(chat.voice_focus_start.is_none());

    chat.handle_voice_focus_mode(&TuiEvent::FocusGained, true, Mode::FollowFocus);
    assert_eq!(
        chat.voice_focus_start.map(|(thread, _)| thread),
        Some(thread)
    );
    chat.handle_voice_focus_mode(&TuiEvent::FocusLost, true, Mode::FollowFocus);
    assert!(chat.voice_focus_start.is_none());
    chat.handle_voice_focus_mode(&TuiEvent::FocusLost, true, Mode::StopOnBlur);
    assert!(!chat.realtime_dictation_is_running());
}

#[tokio::test]
async fn enter_sends_a_finished_voice_call_caption_as_a_user_turn() {
    let (mut chat, _sender, _events, mut ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.on_realtime_transcript_done("user".into(), "Send this voice message".into());
    assert!(chat.bottom_pane.composer_text().is_empty());
    assert!(ops.try_recv().is_err());

    chat.handle_key_event(crossterm::event::KeyCode::Enter.into());
    assert!(matches!(
        ops.try_recv(),
        Ok(AppCommand::UserTurn { items, .. })
            if items.iter().any(|item| matches!(item, UserInput::Text { text, .. } if text == "Send this voice message"))
    ));

    chat.handle_key_event(crossterm::event::KeyCode::Enter.into());
    assert!(ops.try_recv().is_err());
}

#[tokio::test]
async fn enter_waits_for_an_in_flight_dictation_segment() {
    let (mut chat, _sender, _events, mut ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.realtime_conversation.dictation = true;
    chat.on_realtime_transcript_done("user".into(), "First part".into());
    chat.note_voice_input_started();
    chat.handle_key_event(crossterm::event::KeyCode::Enter.into());
    assert!(ops.try_recv().is_err());
    chat.on_realtime_transcript_done("user".into(), "second part".into());
    assert!(matches!(
        ops.try_recv(),
        Ok(AppCommand::UserTurn { items, .. })
            if items.iter().any(|item| matches!(item, UserInput::Text { text, .. } if text == "First part second part"))
    ));
}

#[tokio::test]
async fn forced_submit_does_not_leave_the_next_draft_waiting_for_voice() {
    let (mut chat, _sender, _events, mut ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.realtime_conversation.dictation = true;
    chat.on_realtime_transcript_done("user".into(), "First draft".into());
    chat.note_voice_input_started();
    chat.handle_key_event(crossterm::event::KeyCode::Enter.into());
    assert!(ops.try_recv().is_err());

    chat.handle_key_event(crossterm::event::KeyCode::Enter.into());
    assert!(matches!(ops.try_recv(), Ok(AppCommand::UserTurn { .. })));
    assert!(!chat.voice_has_pending_input());
}

#[tokio::test]
async fn voice_disconnect_does_not_submit_a_recovered_partial() {
    let (mut chat, _sender, _events, mut ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.on_realtime_transcript_delta("user".into(), "A partial sentence".into());
    chat.handle_key_event(crossterm::event::KeyCode::Enter.into());
    assert!(ops.try_recv().is_err());

    chat.on_realtime_conversation_closed(Some("transport_closed".into()));
    assert!(
        std::iter::from_fn(|| ops.try_recv().ok())
            .all(|operation| !matches!(operation, AppCommand::UserTurn { .. }))
    );
}

#[tokio::test]
async fn dictation_only_appends_completed_user_segments_to_the_draft() {
    let (mut chat, _sender, _events, mut ops) = make_chatwidget_manual_with_sender().await;
    chat.realtime_conversation.dictation = true;
    chat.realtime_conversation.phase = RealtimeConversationPhase::Active;
    chat.bottom_pane.insert_str("Bitte");

    chat.on_realtime_transcript_delta("user".into(), "prüfe".into());
    chat.on_realtime_transcript_done("assistant".into(), "ignored".into());
    assert_eq!(chat.bottom_pane.composer_text(), "Bitte");

    chat.on_realtime_transcript_done("user".into(), "prüfe das".into());
    chat.on_realtime_transcript_done("user".into(), "and report back".into());
    assert_eq!(
        chat.bottom_pane.composer_text(),
        "Bitte prüfe das and report back"
    );
    assert!(ops.try_recv().is_err());

    chat.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
    chat.on_realtime_transcript_done("user".into(), "late".into());
    assert_eq!(
        chat.bottom_pane.composer_text(),
        "Bitte prüfe das and report back"
    );
}

#[tokio::test]
async fn voice_cannot_start_in_a_side_conversation() {
    let (mut chat, _sender, mut events, mut ops) = make_chatwidget_manual_with_sender().await;
    chat.set_side_conversation_active(/*active*/ true);

    chat.toggle_realtime_conversation();

    commit_realtime_history_events(&mut chat, &mut events);
    let Ok(AppEvent::InsertHistoryCell(cell)) = events.try_recv() else {
        panic!("voice should report that side conversations are unsupported");
    };
    assert!(
        cell.display_lines(/*width*/ 80)
            .iter()
            .any(|line| line.to_string().contains("side conversations"))
    );
    assert!(ops.try_recv().is_err());
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Inactive
    );
}

#[tokio::test]
async fn mute_during_startup_is_saved_before_the_offer_handle_exists() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.thread_id = Some(ThreadId::new());

    chat.toggle_realtime_microphone();
    assert!(chat.realtime_conversation.microphone_muted);
    assert!(events.try_recv().is_err());

    chat.toggle_realtime_microphone();
    assert!(!chat.realtime_conversation.microphone_muted);
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn voice_cannot_start_on_a_parent_owned_thread() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    chat.blocks_direct_input = true;

    chat.toggle_realtime_conversation();

    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Inactive
    );
    assert!(matches!(
        events.try_recv(),
        Ok(AppEvent::InsertHistoryCell(_))
    ));
}

#[tokio::test]
async fn stopping_while_the_offer_is_pending_resets_the_session() {
    let (mut chat, sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    let (abort, _registration) = AbortHandle::new_pair();
    let observed_abort = abort.clone();
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.startup_abort = Some(abort);

    let (mut restored, _, _, mut ops) = make_chatwidget_manual_with_sender().await;
    let callback = chat.app_event_tx.clone();
    chat.park_voice();
    callback.send(AppEvent::ResetTranscriptForThreadSwitch);
    assert!(events.try_recv().is_err());
    callback.send(AppEvent::RefreshRateLimits {
        origin: crate::app_event::RateLimitRefreshOrigin::Recovery,
    });
    assert!(matches!(
        events.try_recv(),
        Ok(AppEvent::RefreshRateLimits {
            origin: crate::app_event::RateLimitRefreshOrigin::Recovery
        })
    ));
    sender.send(AppEvent::ResetTranscriptForThreadSwitch);
    assert!(events.try_recv().is_ok());
    restored.resume_background_voice(&mut chat);
    drop(chat);
    assert!(!observed_abort.is_aborted());
    restored.stop_realtime_conversation();

    assert_eq!(
        (
            restored.realtime_conversation.phase,
            ops.try_recv().ok(),
            observed_abort.is_aborted(),
        ),
        (RealtimeConversationPhase::Inactive, None, true)
    );
}

#[tokio::test]
async fn resetting_pending_voice_aborts_without_reporting_a_backend_session() {
    let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    let (abort, _registration) = AbortHandle::new_pair();
    let observed_abort = abort.clone();
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.thread_id = Some(ThreadId::new());
    chat.realtime_conversation.startup_abort = Some(abort);

    assert_eq!(
        (
            chat.reset_realtime_conversation(),
            chat.realtime_conversation.phase,
            observed_abort.is_aborted(),
        ),
        (None, RealtimeConversationPhase::Inactive, true)
    );
}

#[tokio::test]
async fn audio_failure_cancels_pending_voice_and_reports_the_device_error() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    let (abort, _registration) = AbortHandle::new_pair();
    let observed_abort = abort.clone();
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.startup_abort = Some(abort);

    chat.on_realtime_error(
        "speaker stream failed: device disconnected".to_string(),
        RealtimeFailureCause::AudioSession,
    );

    commit_realtime_history_events(&mut chat, &mut events);
    let cell = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell),
            _ => None,
        })
        .expect("voice should report the speaker failure");
    assert!(
        cell.display_lines(/*width*/ 80)
            .iter()
            .any(|line| line.to_string().contains("device disconnected"))
    );
    assert_eq!(
        (
            chat.realtime_conversation.phase,
            observed_abort.is_aborted()
        ),
        (RealtimeConversationPhase::Inactive, true)
    );
}

#[tokio::test]
async fn cloud_stop_finishes_if_the_peer_closes_before_the_stop_reply() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    chat.pending_cloud_turn_settings = Some(Default::default());
    activate_voice(&mut chat);
    chat.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
    // Backend switching binds the incoming Local workspace before parking this call.
    chat.pending_cloud_turn_settings = None;
    while events.try_recv().is_ok() {}
    chat.on_realtime_conversation_closed(Some("transport_closed".into()));

    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Inactive
    );
    assert!(chat.may_receive_realtime_transcripts());
    assert!(
        super::speech_recovery::history_text(&mut events)
            .contains("Voice conversation ended: transport_closed")
    );
}

#[tokio::test]
async fn voice_waits_for_the_previous_session_to_close_before_restarting() {
    let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    chat.realtime_conversation.phase = RealtimeConversationPhase::Stopping;

    chat.toggle_realtime_conversation();
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Stopping
    );

    chat.on_realtime_conversation_closed(/*reason*/ Some("requested".into()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Inactive
    );
}

#[tokio::test]
async fn canceled_offer_is_ignored_after_a_new_start_attempt() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.attempt_id = 2;

    chat.on_realtime_webrtc_offer_created(
        ThreadId::new(),
        /*attempt_id*/ 1,
        Err(RealtimeWebrtcStartupFailure {
            message: "superseded failure".into(),
            cause: codex_realtime_webrtc::ConnectionError::Failed,
        }),
    );

    assert_eq!(
        (
            chat.realtime_conversation.phase,
            chat.realtime_conversation.attempt_id,
            events.try_recv().is_err()
        ),
        (RealtimeConversationPhase::Starting, 2, true)
    );
}

#[tokio::test]
async fn voice_startup_failure_preserves_the_specific_error() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.attempt_id = 1;

    chat.on_realtime_webrtc_offer_created(
        ThreadId::new(),
        /*attempt_id*/ 1,
        Err(RealtimeWebrtcStartupFailure {
            message: "voice package unavailable".into(),
            cause: codex_realtime_webrtc::ConnectionError::Failed,
        }),
    );

    commit_realtime_history_events(&mut chat, &mut events);
    let cell = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell),
            _ => None,
        })
        .expect("voice should report the startup failure");
    insta::assert_snapshot!(
        cell.display_lines(/*width*/ 80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        @"■ Failed to start voice mode: voice package unavailable"
    );
}

#[tokio::test]
async fn previous_terminals_close_on_shared_thread_does_not_cancel_local_offer() {
    let (mut chat, _, _, _) = make_chatwidget_manual_with_sender().await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.start_realtime_conversation(
        thread_id, /*is_cloud_call*/ false, /*dictation*/ false,
    );
    let close = ServerNotification::ThreadRealtimeClosed(
        codex_app_server_protocol::ThreadRealtimeClosedNotification {
            thread_id: thread_id.to_string(),
            reason: Some("requested".into()),
        },
    );
    chat.handle_server_notification(close.clone(), /*replay_kind*/ None);
    chat.realtime_conversation
        .startup_abort
        .take()
        .unwrap()
        .abort();
    chat.handle_server_notification(close, /*replay_kind*/ None);
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Starting
    );
    chat.reset_realtime_conversation();
}

#[tokio::test]
async fn cloud_connection_replacement_can_end_a_call_before_started() {
    let (mut chat, _, _, _) = make_chatwidget_manual_with_sender().await;
    let thread_id = ThreadId::new();
    start_voice_attempt_for_test(&mut chat, thread_id, /*attempt_id*/ 1);
    chat.realtime_conversation.is_cloud_call = true;
    let _attaching = chat.begin_cloud_realtime_attachment();
    chat.on_realtime_conversation_closed(Some("requested".into()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Inactive
    );
}

#[tokio::test]
async fn queued_provider_answer_is_rejected_before_takeover_wakeup_is_handled() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    let thread_id = ThreadId::new();
    start_voice_attempt_for_test(&mut chat, thread_id, /*attempt_id*/ 1);
    chat.realtime_conversation.session_lock = Some(SessionLock::observe(
        thread_id,
        chat.app_event_tx.clone(),
        async { Ok(Box::pin(std::future::pending()) as crate::session_lock::Activation) },
        async { Ok(()) },
    ));
    while !matches!(
        events.recv().await.unwrap(),
        AppEvent::RealtimeSessionLockStopped { .. }
    ) {}
    // Leave the wakeup undispatched, as if the provider answer was ahead of it.
    assert!(!chat.is_starting_realtime_attempt(thread_id, /*attempt_id*/ 1));
}

#[tokio::test]
async fn takeover_stops_the_original_thread_and_explains_why() {
    let (mut chat, _sender, mut events, mut ops) = make_chatwidget_manual_with_sender().await;
    let thread_id = activate_voice(&mut chat);
    chat.realtime_conversation.session_lock = Some(SessionLock::observe(
        thread_id,
        chat.app_event_tx.clone(),
        async { Ok(Box::pin(std::future::pending()) as crate::session_lock::Activation) },
        async { Ok(()) },
    ));
    while !matches!(
        events.recv().await.unwrap(),
        AppEvent::RealtimeSessionLockStopped { .. }
    ) {}
    chat.stop_if_session_locked();
    assert_eq!(
        ops.try_recv().unwrap(),
        AppCommand::RealtimeConversationStop { thread_id }
    );
    commit_realtime_history_events(&mut chat, &mut events);
    let cells = crate::chatwidget::tests::helpers::drain_insert_history(&mut events);
    insta::assert_snapshot!(
        cells[0][0].to_string(),
        @"• Voice ended because you started voice in another terminal."
    );
}

#[tokio::test]
async fn voice_becomes_active_only_after_backend_and_current_peer_are_ready() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.attempt_id = 2;

    chat.on_realtime_webrtc_connected(/*attempt_id*/ 1, Ok(()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Starting
    );

    chat.on_realtime_webrtc_connected(/*attempt_id*/ 2, Ok(()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Starting
    );

    chat.on_realtime_conversation_started();
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Active
    );
    commit_realtime_history_events(&mut chat, &mut events);
    let Ok(AppEvent::InsertHistoryCell(cell)) = events.try_recv() else {
        panic!("voice start should insert its history banner");
    };
    insta::assert_snapshot!(
        "voice_start_banner",
        cell.display_lines(/*width*/ 80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[tokio::test]
async fn voice_close_history_distinguishes_system_sleep() {
    let mut cases = Vec::new();
    for (name, reason) in [
        ("normal", "transport_closed"),
        ("system sleep", "requested"),
    ] {
        let (mut chat, _, mut events, _ops) = make_chatwidget_manual_with_sender().await;
        activate_voice(&mut chat);
        while events.try_recv().is_ok() {}
        if reason == "requested" {
            publish(&chat.app_event_tx.system_sleep);
        }
        chat.on_realtime_conversation_closed(Some(reason.into()));
        assert!(!chat.realtime_conversation_is_running());
        commit_realtime_history_events(&mut chat, &mut events);
        let lines = drain_insert_history(&mut events);
        let rendered = lines
            .iter()
            .flatten()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let body = if rendered.is_empty() {
            "<none>"
        } else {
            &rendered
        };
        cases.push(format!("{name}:\n{body}"));
    }
    insta::assert_snapshot!("voice_ended_message", cases.join("\n\n"));
}

#[tokio::test]
async fn system_sleep_stop_error_accounts_for_old_close_in_either_order() {
    for reason in [None, Some("transport_closed")] {
        for close_first in [true, false] {
            let (mut chat, _, _, _ops) = make_chatwidget_manual_with_sender().await;
            activate_voice(&mut chat);
            publish(&chat.app_event_tx.system_sleep);
            chat.on_system_sleep();
            if close_first {
                chat.on_realtime_conversation_closed(reason.map(str::to_owned));
            } else {
                chat.on_realtime_stop_request_error("stop failed".into());
            }
            assert!(chat.waiting_for_sleep_stop());
            if close_first {
                chat.on_realtime_stop_request_error("stop failed".into());
            } else {
                chat.on_realtime_conversation_closed(reason.map(str::to_owned));
            }
            assert!(!chat.realtime_conversation_is_running());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn sleep_stop_recovers_when_cleanup_fails_or_never_reports_a_close() {
    for failure in ["rejected", "async", "silent", "history_recovery_required"] {
        let (mut chat, _, mut events, _ops) = make_chatwidget_manual_with_sender().await;
        let thread_id = activate_voice(&mut chat);
        publish(&chat.app_event_tx.system_sleep);
        chat.on_system_sleep();
        if failure == "rejected" {
            chat.on_realtime_stop_request_error("rejected".into());
        } else {
            chat.realtime_stop_submitted();
            if failure == "async" {
                chat.on_realtime_error("cleanup failed".into(), RealtimeFailureCause::Backend);
            } else if failure == "history_recovery_required" {
                chat.on_realtime_conversation_closed(Some(failure.into()));
                assert!(!chat.realtime_conversation_is_running());
            }
        }
        if failure != "history_recovery_required" {
            assert!(chat.waiting_for_sleep_stop());
        }
        let attempt = tokio::time::timeout(super::super::SLEEP_STOP_TIMEOUT * 2, async {
            loop {
                if let AppEvent::RealtimeSleepStopTimeout {
                    thread_id: id,
                    attempt_id,
                } = events.recv().await.unwrap()
                    && id == thread_id
                {
                    break attempt_id;
                }
            }
        })
        .await
        .expect("bounded cleanup");
        chat.on_realtime_sleep_stop_timeout(attempt);
        assert!(!chat.realtime_conversation_is_running());

        start_voice_attempt_for_test(&mut chat, thread_id, attempt + 1);
        chat.on_realtime_conversation_closed(Some("requested".into()));
        assert_eq!(
            chat.realtime_conversation.phase,
            RealtimeConversationPhase::Starting
        );
        activate_voice_for_thread(&mut chat, thread_id);
        chat.on_system_sleep();
        assert_eq!(
            chat.realtime_conversation.phase,
            RealtimeConversationPhase::Active
        );
        publish(&chat.app_event_tx.system_sleep);
        chat.on_system_sleep();
        chat.on_realtime_sleep_stop_timeout(attempt);
        assert!(chat.waiting_for_sleep_stop());
    }
}

#[tokio::test]
async fn realtime_error_observed_before_sleep_remains_visible_if_dispatched_after_sleep() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    while events.try_recv().is_ok() {}
    let error = ServerNotification::ThreadRealtimeError(
        codex_app_server_protocol::ThreadRealtimeErrorNotification {
            thread_id: chat.thread_id().unwrap().to_string(),
            message: "Voice conversation failed before sleep".into(),
        },
    );
    chat.observe_realtime_terminal(&error);
    publish(&chat.app_event_tx.system_sleep);
    chat.on_system_sleep();
    chat.handle_server_notification(error, /*replay_kind*/ None);
    commit_realtime_history_events(&mut chat, &mut events);
    assert!(
        drain_insert_history(&mut events)
            .iter()
            .flatten()
            .any(|line| {
                line.to_string()
                    .contains("Voice conversation failed before sleep")
            })
    );
}

#[tokio::test]
async fn dictation_accepts_backend_start_only_after_offer_is_ready() {
    let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    start_voice_attempt_for_test(&mut chat, thread_id, 2);
    chat.realtime_conversation.dictation = true;
    let (abort, _registration) = AbortHandle::new_pair();
    chat.realtime_conversation.startup_abort = Some(abort);
    let started = ServerNotification::ThreadRealtimeStarted(
        codex_app_server_protocol::ThreadRealtimeStartedNotification {
            thread_id: thread_id.to_string(),
            realtime_session_id: None,
            version: codex_protocol::protocol::RealtimeConversationVersion::V2,
        },
    );
    chat.handle_server_notification(started.clone(), None);
    assert!(!chat.realtime_conversation.backend_started);

    chat.begin_dictation_attachment();
    chat.handle_server_notification(started, None);
    assert!(chat.realtime_conversation.backend_started);
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Starting
    );
    chat.on_realtime_webrtc_connected(/*attempt_id*/ 2, Ok(()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Active
    );
}

#[tokio::test]
async fn voice_waits_for_peer_when_backend_starts_first() {
    let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.attempt_id = 2;

    chat.on_realtime_conversation_started();
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Starting
    );

    chat.on_realtime_webrtc_connected(/*attempt_id*/ 2, Ok(()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Active
    );
}

#[tokio::test]
async fn replacing_an_attachment_keeps_the_new_offer_until_its_started_event() {
    let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    let thread = ThreadId::new();
    chat.thread_id = Some(thread);
    start_voice_attempt_for_test(&mut chat, thread, 17);
    chat.on_realtime_conversation_closed(Some("requested".into()));
    assert!(chat.is_starting_realtime_attempt(thread, 17));
    chat.on_realtime_conversation_started();
    chat.on_realtime_webrtc_connected(17, Ok(()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Active
    );
}

#[tokio::test]
async fn failed_dictation_handshake_retries_once_without_waiting_for_a_close() {
    let (mut chat, _sender, _events, mut ops) = make_chatwidget_manual_with_sender().await;
    let thread = ThreadId::new();
    chat.thread_id = Some(thread);
    start_voice_attempt_for_test(&mut chat, thread, 0);
    chat.realtime_conversation.dictation = true;
    chat.realtime_conversation.microphone_muted = true;
    chat.bottom_pane.append_dictated_text("Ein Entwurf");
    let reset = "stream disconnected before completion: failed to connect realtime websocket: WebSocket protocol error: Connection reset without closing handshake";
    chat.on_realtime_error(reset.into(), RealtimeFailureCause::Backend);
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Starting
    );
    assert_ne!(chat.realtime_conversation.attempt_id, 0);
    assert!(chat.realtime_conversation.microphone_muted);
    assert!(chat.realtime_conversation.dictation);
    chat.on_realtime_error(reset.into(), RealtimeFailureCause::Backend);
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Inactive
    );
    assert!(chat.realtime_conversation.call.is_none());
    assert_eq!(chat.bottom_pane.composer_text(), "Ein Entwurf");
    assert!(ops.try_recv().is_err());
}

#[tokio::test]
async fn interrupted_dictation_keeps_draft_and_mute_and_waits_for_cleanup() {
    for message in [
        "Your session hit the maximum duration of 60 minutes.",
        "failed to connect realtime websocket: WebSocket protocol error: Connection reset without closing handshake",
    ] {
        let (mut chat, _sender, _events, mut ops) = make_chatwidget_manual_with_sender().await;
        let thread_id = activate_voice(&mut chat);
        chat.realtime_conversation.dictation = true;
        chat.realtime_conversation.microphone_muted = true;
        chat.bottom_pane.append_dictated_text("Ein Entwurf");
        chat.on_realtime_error(message.into(), RealtimeFailureCause::Backend);
        assert!(
            matches!(ops.try_recv(), Ok(AppCommand::RealtimeConversationStop { thread_id: owner }) if owner == thread_id)
        );
        chat.on_realtime_conversation_closed(Some("error".into()));
        assert_eq!(
            chat.realtime_conversation.phase,
            RealtimeConversationPhase::Stopping
        );
        chat.on_realtime_conversation_closed(Some("requested".into()));
        assert_eq!(
            chat.realtime_conversation.phase,
            RealtimeConversationPhase::Starting
        );
        assert!(chat.realtime_conversation.microphone_muted);
        assert!(chat.realtime_conversation.dictation);
        assert_eq!(chat.bottom_pane.composer_text(), "Ein Entwurf");
    }
}

#[tokio::test]
async fn active_dictation_reset_recovers_in_either_close_and_stop_order() {
    let reset = "stream disconnected before completion: failed to connect realtime websocket: WebSocket protocol error: Connection reset without closing handshake";
    for reason in ["error", "transport_closed"] {
        for close_first in [true, false] {
            let (mut chat, _sender, _events, mut ops) = make_chatwidget_manual_with_sender().await;
            let thread = activate_voice(&mut chat);
            let (observer, _activate) = watch_session_lock(&chat, thread);
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !observer.is_ready() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("active dictation must have a ready lock observer");
            chat.realtime_conversation.session_lock = Some(observer);
            chat.realtime_conversation.dictation = true;
            chat.realtime_conversation.microphone_muted = true;
            chat.bottom_pane.append_dictated_text("Ein Entwurf");

            chat.on_realtime_error(reset.into(), RealtimeFailureCause::Backend);
            assert!(
                matches!(ops.try_recv(), Ok(AppCommand::RealtimeConversationStop { thread_id }) if thread_id == thread)
            );
            if close_first {
                chat.on_realtime_conversation_closed(Some(reason.to_owned()));
            } else {
                chat.realtime_stop_submitted();
            }
            assert_eq!(
                chat.realtime_conversation.phase,
                RealtimeConversationPhase::Stopping
            );
            if close_first {
                chat.realtime_stop_submitted();
            } else {
                chat.on_realtime_conversation_closed(Some(reason.to_owned()));
            }

            let attempt = chat.realtime_conversation.attempt_id;
            assert_ne!(attempt, 0);
            assert!(chat.is_starting_realtime_attempt(thread, attempt));
            assert!(chat.realtime_conversation.microphone_muted);
            assert_eq!(chat.bottom_pane.composer_text(), "Ein Entwurf");
            chat.on_realtime_conversation_closed(Some("requested".into()));
            assert!(chat.is_starting_realtime_attempt(thread, attempt));
            assert!(ops.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn stop_after_dictation_transport_loss_prevents_renewal() {
    let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.realtime_conversation.dictation = true;
    chat.on_realtime_error(
        "WebSocket protocol error: Connection reset without closing handshake".into(),
        RealtimeFailureCause::Backend,
    );
    chat.on_realtime_conversation_closed(Some("error".into()));
    chat.stop_realtime_conversation();
    chat.realtime_stop_submitted();

    assert!(!chat.realtime_conversation_is_running());
    assert!(chat.realtime_conversation.call.is_none());
}

#[tokio::test]
async fn dictation_renewal_keeps_the_call_reserved_until_backend_close() {
    let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.realtime_conversation.dictation = true;
    chat.on_realtime_error(
        "Your session hit the maximum duration of 60 minutes.".into(),
        RealtimeFailureCause::Backend,
    );
    chat.realtime_stop_submitted();
    assert!(chat.realtime_retry_cleanup_pending());
    chat.stop_realtime_conversation();
    assert!(!chat.realtime_retry_cleanup_pending());
}

#[tokio::test]
async fn stopping_dictation_during_renewal_cancels_the_restart() {
    let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.realtime_conversation.dictation = true;
    chat.on_realtime_error(
        "Your session hit the maximum duration of 60 minutes.".into(),
        RealtimeFailureCause::Backend,
    );
    chat.stop_realtime_conversation();
    chat.on_realtime_conversation_closed(Some("requested".into()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Inactive
    );
}

#[tokio::test]
async fn startup_retry_waits_for_closed_then_uses_a_fresh_attempt_and_preserves_mute() {
    let (mut chat, _sender, mut events, mut ops) = make_chatwidget_manual_with_sender().await;
    let thread_id = activate_voice(&mut chat);
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.attempt_id = 0;
    chat.realtime_conversation.microphone_muted = true;
    chat.on_realtime_webrtc_connected(
        /*attempt_id*/ 0,
        Err(codex_realtime_webrtc::ConnectionError::NegotiationTimedOut),
    );
    assert!(
        matches!(ops.try_recv().unwrap(), AppCommand::RealtimeConversationStop { thread_id: id } if id == thread_id)
    );
    assert_eq!(
        (
            chat.realtime_conversation.phase,
            chat.realtime_conversation.startup_retry
        ),
        (
            RealtimeConversationPhase::Stopping,
            super::super::StartupRetry::WaitingForStop
        )
    );
    assert!(ops.try_recv().is_err());
    let mut rendered = Vec::new();
    commit_realtime_history_events(&mut chat, &mut events);
    while let Ok(event) = events.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            rendered.extend(
                cell.display_lines(/*width*/ 80)
                    .into_iter()
                    .map(|line| line.to_string()),
            );
        }
    }
    insta::assert_snapshot!("voice_startup_retry", rendered.join("\n"));
    chat.on_realtime_conversation_closed(Some("transport_closed".into()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Stopping
    );
    assert_eq!(chat.realtime_conversation.attempt_id, 0);
    chat.pending_cloud_turn_settings = Some(Default::default()); // Open Cloud while Local retries.
    chat.on_realtime_conversation_closed(Some("requested".into()));
    assert!(!chat.realtime_conversation.is_cloud_call);
    let new_attempt = chat.realtime_conversation.attempt_id;
    assert_ne!(new_attempt, 0);
    assert_eq!(
        (
            chat.realtime_conversation.phase,
            chat.realtime_conversation.startup_retry,
            chat.realtime_conversation.microphone_muted
        ),
        (
            RealtimeConversationPhase::Starting,
            super::super::StartupRetry::Used,
            true
        )
    );
    // A completion from the first attempt cannot finish or fail the retry.
    chat.on_realtime_webrtc_connected(
        /*attempt_id*/ 0,
        Err(codex_realtime_webrtc::ConnectionError::NegotiationTimedOut),
    );
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Starting
    );
    chat.on_realtime_webrtc_connected(new_attempt, Ok(()));
    chat.on_realtime_conversation_started();
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Active
    );
    chat.reset_realtime_conversation();
}

#[tokio::test]
async fn startup_retry_is_cancelled_while_waiting_for_backend_close() {
    let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.on_realtime_webrtc_connected(
        /*attempt_id*/ 0,
        Err(codex_realtime_webrtc::ConnectionError::NegotiationTimedOut),
    );
    chat.toggle_realtime_conversation();
    chat.on_realtime_conversation_closed(Some("transport_closed".into()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Stopping
    );
    chat.on_realtime_conversation_closed(Some("requested".into()));
    assert_eq!(
        (
            chat.realtime_conversation.phase,
            chat.realtime_conversation.attempt_id
        ),
        (RealtimeConversationPhase::Inactive, 0)
    );
}

fn watch_session_lock(
    chat: &ChatWidget,
    thread_id: ThreadId,
) -> (SessionLock, tokio::sync::oneshot::Sender<()>) {
    let (activate, activated) = tokio::sync::oneshot::channel();
    let observer = SessionLock::observe(
        thread_id,
        chat.app_event_tx.clone(),
        async { Ok(Box::pin(async { Ok(activated.await?) }) as crate::session_lock::Activation) },
        std::future::pending(),
    );
    (observer, activate)
}

#[tokio::test]
async fn unavailable_lock_monitor_never_starts_the_microphone() {
    let (mut chat, _, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    let thread_id = activate_voice(&mut chat);
    chat.park_voice();
    let observer = SessionLock::observe(
        thread_id,
        chat.app_event_tx.clone(),
        async { anyhow::bail!("current login session is not the active console session") },
        std::future::pending(),
    );
    let (opened, microphone) = tokio::sync::oneshot::channel();
    let abort = observer.start_media(move |_| {
        let _ = opened.send(());
    });
    assert!(microphone.await.is_err());
    assert!(abort.is_aborted());
    chat.realtime_conversation.session_lock = Some(observer);
    chat.stop_if_session_locked();
    assert!(!chat.realtime_conversation.taken_over);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event, AppEvent::BackgroundVoiceError { thread_id: owner, message }
            if owner == thread_id && message.contains("codex-voice resume and select this chat by title")
                && !message.contains(&thread_id.to_string())
        ))
    );
}

#[tokio::test]
async fn already_locked_session_prevents_microphone_startup() {
    let (chat, _, _events, _ops) = make_chatwidget_manual_with_sender().await;
    let observer = SessionLock::observe(
        ThreadId::new(),
        chat.app_event_tx.clone(),
        async { Ok(Box::pin(async { Ok(()) }) as crate::session_lock::Activation) },
        std::future::pending(),
    );
    let (opened, microphone) = tokio::sync::oneshot::channel();
    let abort = observer.start_media(move |_| {
        let _ = opened.send(());
    });
    assert!(microphone.await.is_err());
    assert!(abort.is_aborted());
}

#[tokio::test]
async fn session_lock_stops_a_parked_call_and_ignores_its_late_notice_after_restart() {
    let (mut chat, _, mut events, mut ops) = make_chatwidget_manual_with_sender().await;
    let thread_id = activate_voice(&mut chat);
    let (observer, activate) = watch_session_lock(&chat, thread_id);
    let (opened, microphone) = tokio::sync::oneshot::channel();
    observer.start_media(move |registration| {
        let _ = opened.send(registration);
    });
    chat.realtime_conversation.session_lock = Some(observer);
    let microphone =
        futures::future::Abortable::new(std::future::pending::<()>(), microphone.await.unwrap());
    chat.park_voice();
    activate.send(()).unwrap();
    // Media shuts down even before the UI dispatches the notice to the parked widget.
    assert!(microphone.await.is_err());
    let event = events.recv().await.unwrap();
    assert!(
        matches!(event, AppEvent::RealtimeSessionLockStopped { thread_id: owner } if owner == thread_id)
    );
    chat.stop_if_session_locked();
    assert_eq!(
        (chat.realtime_conversation.phase, ops.try_recv().ok()),
        (
            RealtimeConversationPhase::Inactive,
            Some(AppCommand::RealtimeConversationStop { thread_id })
        )
    );
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event, AppEvent::BackgroundVoiceError { thread_id: owner, message: reason }
            if owner == thread_id && reason.contains("session locked")
        ))
    );

    chat.start_realtime_conversation(
        thread_id, /*is_cloud_call*/ false, /*dictation*/ false,
    );
    chat.stop_if_session_locked();
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Starting
    );
    chat.reset_realtime_conversation();
}

#[tokio::test]
async fn session_lock_during_retry_cleanup_keeps_the_microphone_off() {
    let (mut chat, _, mut events, mut ops) = make_chatwidget_manual_with_sender().await;
    let thread_id = activate_voice(&mut chat);
    let first_attempt = chat.realtime_conversation.attempt_id;
    let (observer, activate) = watch_session_lock(&chat, thread_id);
    chat.realtime_conversation.session_lock = Some(observer);
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.on_realtime_webrtc_connected(
        first_attempt,
        Err(codex_realtime_webrtc::ConnectionError::NegotiationTimedOut),
    );
    assert_eq!(
        ops.try_recv().unwrap(),
        AppCommand::RealtimeConversationStop { thread_id }
    );
    activate.send(()).unwrap();
    while !matches!(
        events.recv().await.unwrap(),
        AppEvent::RealtimeSessionLockStopped { .. }
    ) {}
    // The close response can overtake dispatch of the queued session-lock event.
    chat.on_realtime_conversation_closed(Some("requested".into()));
    chat.stop_if_session_locked();
    assert_eq!(
        (
            chat.realtime_conversation.phase,
            chat.realtime_conversation.attempt_id
        ),
        (RealtimeConversationPhase::Inactive, first_attempt)
    );
    assert!(ops.try_recv().is_err());
    commit_realtime_history_events(&mut chat, &mut events);
    let rendered = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell.display_lines(/*width*/ 80)),
            _ => None,
        })
        .flatten()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("voice_session_lock_stop", rendered);
}

#[tokio::test]
async fn startup_transport_close_before_peer_timeout_retries_once_and_ignores_old_result() {
    let (mut chat, _sender, mut events, mut ops) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.realtime_conversation.phase = RealtimeConversationPhase::Starting;
    chat.realtime_conversation.attempt_id = 0;
    // The close can also overtake the backend's started notification.
    chat.realtime_conversation.backend_started = false;
    chat.realtime_conversation.microphone_muted = true;

    chat.on_realtime_conversation_closed(Some("transport_closed".into()));
    let retry_attempt = chat.realtime_conversation.attempt_id;
    assert_ne!(retry_attempt, 0);
    assert_eq!(
        (
            chat.realtime_conversation.phase,
            chat.realtime_conversation.startup_retry,
            chat.realtime_conversation.microphone_muted,
        ),
        (
            RealtimeConversationPhase::Starting,
            super::super::StartupRetry::Used,
            true,
        )
    );
    assert!(
        ops.try_recv().is_err(),
        "closed backend needs no extra stop"
    );
    commit_realtime_history_events(&mut chat, &mut events);
    let rendered = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(
                cell.display_lines(/*width*/ 80)
                    .into_iter()
                    .map(|line| line.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("voice_startup_transport_close_retry", rendered);

    chat.on_realtime_webrtc_connected(
        /*attempt_id*/ 0,
        Err(codex_realtime_webrtc::ConnectionError::NegotiationTimedOut),
    );
    assert_eq!(
        (
            chat.realtime_conversation.phase,
            chat.realtime_conversation.attempt_id
        ),
        (RealtimeConversationPhase::Starting, retry_attempt)
    );
    chat.on_realtime_conversation_started();
    chat.on_realtime_webrtc_connected(retry_attempt, Ok(()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Active
    );
    chat.on_realtime_conversation_closed(Some("transport_closed".into()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Inactive
    );
    assert!(ops.try_recv().is_err(), "retry budget must be used");
}

#[tokio::test]
async fn startup_retry_never_retries_twice_or_retries_other_errors_or_active_sessions() {
    for (phase, budget, error) in [
        (
            RealtimeConversationPhase::Starting,
            super::super::StartupRetry::Used,
            codex_realtime_webrtc::ConnectionError::NegotiationTimedOut,
        ),
        (
            RealtimeConversationPhase::Starting,
            super::super::StartupRetry::Available,
            codex_realtime_webrtc::ConnectionError::Failed,
        ),
        (
            RealtimeConversationPhase::Active,
            super::super::StartupRetry::Available,
            codex_realtime_webrtc::ConnectionError::NegotiationTimedOut,
        ),
    ] {
        let (mut chat, _sender, _events, mut ops) = make_chatwidget_manual_with_sender().await;
        let thread_id = activate_voice(&mut chat);
        chat.realtime_conversation.phase = phase;
        chat.realtime_conversation.startup_retry = budget;
        chat.on_realtime_webrtc_connected(/*attempt_id*/ 0, Err(error));
        assert_ne!(
            chat.realtime_conversation.startup_retry,
            super::super::StartupRetry::WaitingForStop
        );
        if phase == RealtimeConversationPhase::Starting {
            assert!(matches!(
                ops.try_recv(),
                Ok(AppCommand::RealtimeConversationStop { thread_id: stopped }) if stopped == thread_id
            ));
        }
        assert!(ops.try_recv().is_err(), "no retry may be queued");
    }
}

#[tokio::test]
async fn failure_cleanup_does_not_attribute_stop_to_the_user() {
    let (mut chat, _sender, mut events, _ops) = make_chatwidget_manual_with_sender().await;
    // A local failure initiates backend cleanup; its acknowledgement is still "requested".
    chat.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
    chat.realtime_conversation.failure_recorded = true;
    chat.on_realtime_error(
        format!(
            "Failed to connect voice mode: {}",
            codex_realtime_webrtc::ConnectionError::AudioDevices
        ),
        RealtimeFailureCause::AudioDevices,
    );
    chat.on_realtime_conversation_closed(Some("requested".into()));
    assert_eq!(
        chat.realtime_conversation.phase,
        RealtimeConversationPhase::Inactive
    );
    commit_realtime_history_events(&mut chat, &mut events);
    let rendered = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(
                cell.display_lines(/*width*/ 80)
                    .into_iter()
                    .map(|line| line.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("voice_device_failure_cleanup", rendered);
}

#[tokio::test]
async fn acknowledged_stop_releases_voice_even_without_a_close_notification() {
    let (mut chat, _, _, _) = make_chatwidget_manual_with_sender().await;
    activate_voice(&mut chat);
    chat.realtime_conversation.call = Some(codex_realtime_webrtc::VoiceCall::new(
        std::env::temp_dir().join("voice.lock"),
    ));
    chat.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
    chat.realtime_stop_submitted();
    assert!(chat.realtime_conversation.call.is_none());
    // Leaving the old terminal must not submit another stop by thread ID.
    assert!(chat.reset_realtime_conversation().is_none());
}

#[tokio::test]
async fn takeover_during_attachment_frees_voice_controls_without_a_close() {
    let (mut chat, _, _, _) = make_chatwidget_manual_with_sender().await;
    chat.realtime_conversation.thread_id = Some(ThreadId::new());
    chat.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
    chat.realtime_conversation.taken_over = true;

    chat.realtime_stop_submitted();

    assert!(!chat.realtime_conversation_is_running());
}
