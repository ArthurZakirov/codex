//! TUI orchestration for an app-server-signaled, locally owned WebRTC voice session.
//! Completed captions and both speakers' partials stay bounded across widget replacement.
//! Interleaved speakers retain separate displays so settled caption text never reanimates.
//! Speech recovery suppresses stale queued answers while preserving unspoken text fallbacks.
//! The first terminal notification or OS suspend fixes the active session's outcome
//! at ingress, before queued presentation or a reconnect can reorder them.

#[cfg(target_os = "macos")]
mod audio_lease;
mod failure_metrics;
#[cfg(target_os = "macos")]
mod focus;
mod recording_controls;
mod session_lock;
mod transcript_replay;
#[cfg(target_os = "macos")]
mod verbatim_speech;
#[cfg(target_os = "macos")]
pub(crate) use verbatim_speech::{markdown_to_spoken_text, reading_controls};

pub(crate) use failure_metrics::RealtimeFailureCause;

use super::ChatWidget;
use super::HistoryCell;
use super::PARENT_OWNED_INPUT_MESSAGE;
use super::realtime_split_flap::SplitFlapTranscriptCell;
use super::realtime_split_flap::VoiceAmplitudeHistory;
use crate::app_command::AppCommand;
use crate::app_event::AppEvent;
use crate::app_event::RealtimeWebrtcStartupFailure;
use crate::bottom_pane::VoiceStripPhase;
use crate::bottom_pane::VoiceStripState;
use crate::history_cell;
use crate::motion::MotionMode;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::UserInput;
use codex_protocol::ThreadId;
use codex_protocol::models::MessagePhase;
use codex_realtime_webrtc::RealtimeWebrtcSession;
use codex_realtime_webrtc::RealtimeWebrtcSessionHandle;
use codex_realtime_webrtc::StartedRealtimeWebrtcSession;
use codex_realtime_webrtc::VoiceCall;
use futures::future::AbortHandle;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

#[path = "realtime_navigation.rs"]
mod navigation;

#[cfg(test)]
#[path = "realtime_tests.rs"]
pub(crate) mod tests;

pub(crate) const MAX_TRANSCRIPT_BYTES: usize = 1024;
const MAX_PENDING_TRANSCRIPT_CELLS: usize = 32;
pub(crate) const MAX_REPLAY_TRANSCRIPT_CELLS: usize = MAX_PENDING_TRANSCRIPT_CELLS + 2;
const MAX_PENDING_SPEECH_DELIVERIES: usize = 16;
const MAX_RETAINED_DELEGATED_REASONING_TURNS: usize = 16;
const MAX_PENDING_SPEECH_ITEM_BYTES: usize = 64 * 1024;
const MAX_PENDING_SPEECH_TURN_ID_BYTES: usize = 512;
// Leave room for Core's optional backend prefix within its 1,000-token speech limit.
const MAX_SPEAKABLE_FINAL_TOKENS: usize = 990;
const AUDIO_METER_SEGMENTS: usize = 5;
const AUDIO_METER_NOISE_FLOOR: u16 = 512;
const AUDIO_METER_FULL_SCALE: u16 = 8192;
const MAX_REALTIME_AUDIO_METER_FRAMES: usize = 12;
// Allow core's 30-second hangup deadline to report recovery before releasing the UI.
const SLEEP_STOP_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 35);
const MICROPHONE_METER_INTERVAL: Duration = Duration::from_millis(100);
const SPEAKER_ACTIVITY_HOLD: Duration = Duration::from_millis(500);
const INTERRUPTION_ACKNOWLEDGMENT: Duration = Duration::from_millis(400);
static NEXT_REALTIME_ATTEMPT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_REALTIME_SPEECH_DELIVERY_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct PendingRealtimeSpeech {
    state: PendingSpeechState,
    captioned: bool,
    rendered_in_history: bool,
    input_generation: u64,
    thread_id: ThreadId,
    turn_id: String,
    item: ThreadItemPayload,
}

#[derive(Clone)]
pub(crate) struct RealtimeTranscriptRecord {
    pub(crate) role: String,
    pub(crate) text: String,
    pub(crate) complete: bool,
    pub(crate) before_turn_id: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingSpeechState {
    AwaitingTurn,
    Queued(u64),
    Accepted,
}

fn can_retain_realtime_speech(turn_id: &str, item: &ThreadItemPayload) -> bool {
    turn_id.len() <= MAX_PENDING_SPEECH_TURN_ID_BYTES
        && serde_json::to_vec(item)
            .is_ok_and(|encoded| encoded.len() <= MAX_PENDING_SPEECH_ITEM_BYTES)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RealtimeConversationPhase {
    #[default]
    Inactive,
    Starting,
    Active,
    Stopping,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RealtimeEnd {
    #[default]
    Pending,
    Backend,
    SystemSleep,
}

#[derive(Default, PartialEq, Eq)]
enum SleepStop {
    #[default]
    Waiting,
    Rejected,
    TransportClosed,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum RealtimeAgentItemOrigin {
    Typed,
    Delegated {
        may_speak: bool,
        completed: bool,
        suppressed_nonfinal: bool,
        input_generation: u64,
    },
}

#[derive(Clone, Debug)]
enum RealtimeTurnOrigin {
    Typed {
        input_generation: u64,
    },
    Delegated {
        user_item_id: String,
        may_speak: bool,
        input_generation: u64,
    },
}

fn recoverable_dictation_error(message: &str) -> bool {
    message == "Your session hit the maximum duration of 60 minutes."
        || message.ends_with("WebSocket protocol error: Connection reset without closing handshake")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StartupRetry {
    #[default]
    Available,
    WaitingForStop,
    RenewingConnection,
    Used,
}

#[derive(Default)]
pub(super) struct RealtimeConversationUiState {
    startup_retry: StartupRetry,
    // Held across media attempts, including retry cleanup.
    call: Option<VoiceCall>,
    taken_over: bool,
    stop_submitted: bool,
    dictation_close_before_stop_ack: Option<String>,
    session_lock: Option<session_lock::SessionLock>,
    #[cfg(target_os = "linux")]
    sleep_session: Option<crate::system_sleep::VoiceSession>,
    pub(super) phase: RealtimeConversationPhase,
    recover_late_transcripts: bool,
    attempt_id: u64,
    dictation: bool,
    pending_voice_message: String,
    voice_segment_pending: bool,
    submit_voice_when_ready: bool,
    thread_id: Option<ThreadId>,
    pub(super) handle: Option<RealtimeWebrtcSessionHandle>,
    pub(super) startup_abort: Option<AbortHandle>,
    // Cancelled on reset, not on stop: Cloud queues the stop behind this attachment.
    cloud_attachment: Option<AbortHandle>,
    // Capture at startup: workspace navigation rebinds the widget before parking the call.
    is_cloud_call: bool,
    backend_started: bool,
    webrtc_connected: bool,
    active_since: Option<Instant>,
    finished_duration: Option<Duration>,
    pub(super) end: RealtimeEnd,
    failure_recorded: bool,
    sleep_stop: SleepStop,
    microphone_muted: bool,
    microphone_level: usize,
    speaker_level: usize,
    microphone_intensity: u8,
    speaker_intensity: u8,
    microphone_history: VoiceAmplitudeHistory,
    speaker_history: VoiceAmplitudeHistory,
    audio_meter_history: VecDeque<(u8, u8)>,
    next_audio_meter_sample_at: Option<Instant>,
    speaker_active_until: Option<Instant>,
    interruption_acknowledged_until: Option<Instant>,
    speaker_suppression_generation: Option<u64>,
    transcript_role: Option<String>,
    transcript: String,
    // The other speaker's bounded partial while duplex deltas interleave.
    interleaved_transcript: Option<(String, String)>,
    interleaved_transcript_cell: Option<Box<dyn HistoryCell>>,
    transcript_input_generation: Option<u64>,
    assistant_transcript_generation: Option<u64>,
    assistant_caption_started_after_speech_queue: bool,
    pub(super) live_transcript_cell: Option<Box<dyn HistoryCell>>,
    pub(super) pending_history_cells: VecDeque<Box<dyn HistoryCell>>,
    accepted_transcripts: VecDeque<RealtimeTranscriptRecord>,
    replay_transcripts: Option<VecDeque<RealtimeTranscriptRecord>>,
    latest_input_was_voice: bool,
    input_generation: u64,
    latest_voice_input_fingerprint: Option<(usize, u64)>,
    pending_typed_input: Option<String>,
    turn_origins: HashMap<String, RealtimeTurnOrigin>,
    delegated_reasoning_turns: VecDeque<String>,
    pub(super) agent_items: HashMap<(String, String), RealtimeAgentItemOrigin>,
    pending_speech: VecDeque<PendingRealtimeSpeech>,
    #[cfg(target_os = "macos")]
    verbatim_speech_task: Option<tokio::task::JoinHandle<()>>,
    #[cfg(target_os = "macos")]
    retiring_speech_task: Option<tokio::task::JoinHandle<()>>,
    #[cfg(target_os = "macos")]
    verbatim_speech_sender:
        Option<tokio::sync::mpsc::UnboundedSender<verbatim_speech::SpeechQueueItem>>,
    #[cfg(target_os = "macos")]
    spoken_line_progress:
        std::sync::Arc<std::sync::Mutex<Option<crate::transcript_view::SpokenLine>>>,
    #[cfg(target_os = "macos")]
    verbatim_speech_control: Option<verbatim_speech::SpeechPlaybackControl>,
    #[cfg(target_os = "macos")]
    narrated_agent_items: VecDeque<(String, String)>,
}

impl RealtimeConversationUiState {
    pub(super) fn live_transcript_cells(&self) -> impl Iterator<Item = &Box<dyn HistoryCell>> {
        // Keep the user above the reply even when their last packets interleave.
        let cells = if self.transcript_role.as_deref() == Some("user") {
            [
                &self.live_transcript_cell,
                &self.interleaved_transcript_cell,
            ]
        } else {
            [
                &self.interleaved_transcript_cell,
                &self.live_transcript_cell,
            ]
        };
        cells.into_iter().filter_map(Option::as_ref)
    }
}

pub(crate) fn realtime_delegation_input(items: &[UserInput]) -> Option<&str> {
    let [
        UserInput::Text {
            text,
            text_elements,
        },
    ] = items
    else {
        return None;
    };
    if !text_elements.is_empty() {
        return None;
    }
    let body = text
        .trim()
        .strip_prefix("<realtime_delegation>")
        .and_then(|body| body.strip_suffix("</realtime_delegation>"))?;
    let (_, input) = body.split_once("<input>")?;
    input.split_once("</input>").map(|(input, _)| input)
}

pub(crate) fn is_private_realtime_agent_item(item: &ThreadItemPayload) -> bool {
    if matches!(item, ThreadItemPayload::Reasoning { .. }) {
        return true;
    }
    let ThreadItemPayload::AgentMessage { text, phase, .. } = item else {
        return false;
    };
    let text = text.trim_start();
    matches!(phase, Some(MessagePhase::Commentary))
        || (!matches!(phase, Some(MessagePhase::FinalAnswer))
            && (text.starts_with("[ANALYSIS]") || text.starts_with("[COMMENTARY]")))
}

pub(crate) fn realtime_delegation_display_text(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn realtime_input_fingerprint(input: &str) -> (usize, u64) {
    let input = input.trim();
    let mut hasher = DefaultHasher::new();
    input.hash(&mut hasher);
    (input.len(), hasher.finish())
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct DictationSettings {
    enabled: bool,
    auto_start: bool,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct VoiceSettings {
    dictation: DictationSettings,
}

fn voice_config_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(std::path::PathBuf::from(home).join(".config/codex-voice/config.json"))
}

#[cfg(target_os = "macos")]
fn replay_on_focus() -> bool {
    voice_config_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|settings| settings["replay_on_focus"] == true)
}

#[cfg(target_os = "macos")]
pub(crate) fn voice_replay_shortcut() -> Option<crate::key_hint::KeyBinding> {
    static SHORTCUT: std::sync::OnceLock<Option<crate::key_hint::KeyBinding>> =
        std::sync::OnceLock::new();
    *SHORTCUT.get_or_init(|| {
        let settings = voice_config_path()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        match settings
            .as_ref()
            .and_then(|settings| settings.get("replay_shortcut"))
        {
            Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(key)) => {
                crate::keymap::parse_keybinding(&key.to_ascii_lowercase()).filter(|binding| {
                    let (code, modifiers) = binding.parts();
                    matches!(code, crossterm::event::KeyCode::F(_))
                        || (matches!(code, crossterm::event::KeyCode::Char(_))
                            && modifiers.intersects(
                                crossterm::event::KeyModifiers::CONTROL
                                    | crossterm::event::KeyModifiers::ALT
                                    | crossterm::event::KeyModifiers::SUPER,
                            ))
                })
            }
            _ => Some(crate::key_hint::plain(crossterm::event::KeyCode::F(10))),
        }
    })
}

fn prepare_voice_config(
    path: &std::path::Path,
    codex_home: &std::path::Path,
) -> std::io::Result<()> {
    let original = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut value = if let Some(bytes) = &original {
        let Ok(value) = serde_json::from_slice(bytes) else {
            // Open invalid JSON as-is so it can be repaired in the editor.
            return Ok(());
        };
        value
    } else {
        serde_json::json!({})
    };
    let Some(settings) = value.as_object_mut() else {
        return Ok(());
    };
    let original_settings = settings.clone();
    for (name, default) in [
        ("paragraph_highlight_color", serde_json::json!("#63A8F8")),
        ("paragraph_highlight_opacity_percent", serde_json::json!(10)),
        ("replay_on_focus", serde_json::json!(false)),
        ("paragraph_navigation", serde_json::json!(false)),
        ("previous_paragraph_shortcut", serde_json::json!("shift-up")),
        ("next_paragraph_shortcut", serde_json::json!("shift-down")),
        ("skip_message_shortcut", serde_json::json!("alt-shift-n")),
        ("mute_shortcut", serde_json::json!("alt-shift-m")),
    ] {
        settings.entry(name).or_insert(default);
    }
    settings
        .entry("replay_shortcut")
        .or_insert(serde_json::json!("f10"));
    let help = settings.entry("_help").or_insert_with(|| serde_json::json!({
        "focus_mode": {
            "follow_focus": "Keep listening in other apps. Transfer the microphone when another Codex tab gains focus. Requires terminal focus reporting.",
            "lock": "Keep listening in the owning chat until you stop it. Other Codex tabs cannot start voice.",
            "stop_on_blur": "Stop listening when the terminal loses focus. Start again manually."
        },
        "dictation": "enabled selects Dictation for F8. auto_start also starts it on launch; follow_focus starts it on focus gain.",
        "replay_shortcut": "Single shortcut, for example f10, ctrl-shift-r or super-r (Command+R if passed through by the terminal). Use null to disable. Restart after changing it.",
        "commands": "Type /voice and press Enter for the Voice menu. Press ? for keyboard shortcuts."
    }));
    if let Some(help) = help.as_object_mut() {
        help.entry("replay_on_focus").or_insert_with(|| {
            serde_json::json!("With follow_focus, read the newest final reply completed while away once on return.")
        });
    }
    settings
        .entry("speech_rate")
        .or_insert(serde_json::json!(1.8));
    settings
        .entry("dictation")
        .or_insert_with(|| serde_json::json!({"enabled": false, "auto_start": false}));
    if let Some(dictation) = settings
        .get_mut("dictation")
        .and_then(serde_json::Value::as_object_mut)
    {
        dictation
            .entry("model")
            .or_insert(serde_json::json!("gpt-4o-mini-transcribe"));
        dictation
            .entry("noise_reduction")
            .or_insert(serde_json::json!("default"));
    }
    if let Some(help) = settings
        .get_mut("_help")
        .and_then(serde_json::Value::as_object_mut)
    {
        help.entry("dictation_audio").or_insert(serde_json::json!("model: gpt-4o-mini-transcribe or gpt-4o-transcribe. noise_reduction: default, off, near_field (headset), or far_field (room microphone). Restart dictation to apply."));
    }
    if !settings.contains_key("focus_mode") {
        #[cfg(target_os = "macos")]
        let focus_mode =
            serde_json::to_value(focus::legacy_mode(codex_home)).map_err(std::io::Error::other)?;
        #[cfg(not(target_os = "macos"))]
        let focus_mode = {
            let _ = codex_home;
            serde_json::json!("lock")
        };
        settings.insert("focus_mode".into(), focus_mode);
    }
    if *settings == original_settings {
        return Ok(());
    }
    let directory = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing config directory"))?;
    std::fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut file, &value).map_err(std::io::Error::other)?;
    std::io::Write::write_all(&mut file, b"\n")?;
    if let Some(original) = original {
        if std::fs::read(path)? == original {
            file.persist(path).map_err(|error| error.error)?;
        }
    } else if let Err(error) = file.persist_noclobber(path)
        && error.error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error.error);
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn opening_config_migrates_focus_without_losing_other_settings() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config.json");
    std::fs::write(
        &config,
        r#"{"speech_rate":1.4,"dictation":{"enabled":true}}"#,
    )
    .unwrap();
    std::fs::write(
        home.path().join("voice-focus.json"),
        r#"{"mode":"follow_focus"}"#,
    )
    .unwrap();

    prepare_voice_config(&config, home.path()).unwrap();
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    assert_eq!(settings["speech_rate"], 1.4);
    assert_eq!(settings["dictation"]["enabled"], true);
    assert_eq!(settings["focus_mode"], "follow_focus");
    assert_eq!(settings["replay_on_focus"], false);
    assert!(settings["_help"]["replay_on_focus"].is_string());
    assert!(settings["_help"]["focus_mode"]["lock"].is_string());
    std::fs::remove_file(home.path().join("voice-focus.json")).unwrap();
    assert!(focus::read(Some(&config), home.path()) == focus::Mode::FollowFocus);
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn existing_voice_help_gains_replay_guidance_without_overwriting_custom_help() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config.json");
    std::fs::write(&config, r#"{"_help":{"commands":"custom"}}"#).unwrap();
    prepare_voice_config(&config, home.path()).unwrap();
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    assert_eq!(settings["_help"]["commands"], "custom");
    assert!(settings["_help"]["replay_on_focus"].is_string());
}

fn dictation_settings() -> DictationSettings {
    voice_config_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|json| serde_json::from_slice::<VoiceSettings>(&json).ok())
        .unwrap_or_default()
        .dictation
}

impl ChatWidget {
    pub(crate) fn open_voice_config(&mut self) {
        let Some(path) = voice_config_path() else {
            self.add_error_message("Unable to locate Voice configuration.".into());
            return;
        };
        let result = prepare_voice_config(&path, self.config.codex_home.as_path()).and_then(|()| {
            #[cfg(target_os = "macos")]
            let mut command = {
                let mut command = std::process::Command::new("/usr/bin/open");
                command.args(["-b", "com.microsoft.VSCode"]);
                command
            };
            #[cfg(not(target_os = "macos"))]
            let mut command = std::process::Command::new("code");
            let status = command
                .arg(&path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()?;
            if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(
                    "Visual Studio Code did not open the file",
                ))
            }
        });
        if let Err(error) = result {
            self.add_error_message(format!(
                "Unable to open {} in VS Code: {error}",
                path.display()
            ));
        }
    }

    pub(super) fn note_voice_input_started(&mut self) {
        if self.realtime_conversation.phase == RealtimeConversationPhase::Active {
            self.realtime_conversation.voice_segment_pending = true;
        }
    }

    /// Prepare an explicit Enter submission using the ordinary composer path.
    pub(super) fn prepare_voice_submit(&mut self) -> bool {
        if self.realtime_conversation.phase != RealtimeConversationPhase::Active {
            return false;
        }
        let has_draft = !self.bottom_pane.composer_text().is_empty();
        if !self.realtime_conversation.dictation && has_draft {
            return false;
        }
        if self.realtime_conversation.voice_segment_pending {
            if !self.realtime_conversation.submit_voice_when_ready {
                self.realtime_conversation.submit_voice_when_ready = true;
                return true;
            }
            // A second Enter sends the text already available if recognition stalls.
            self.cancel_pending_voice_submit();
            self.realtime_conversation.voice_segment_pending = false;
        }
        let text = std::mem::take(&mut self.realtime_conversation.pending_voice_message);
        if !text.is_empty() {
            self.bottom_pane.append_dictated_text(&text);
        }
        false
    }

    pub(crate) fn voice_has_pending_input(&self) -> bool {
        self.realtime_conversation.phase == RealtimeConversationPhase::Active
            && (self.realtime_conversation.voice_segment_pending
                || !self.realtime_conversation.pending_voice_message.is_empty())
    }

    pub(super) fn cancel_pending_voice_submit(&mut self) {
        self.realtime_conversation.submit_voice_when_ready = false;
    }

    fn finish_voice_input_segment(&mut self, text: &str) -> bool {
        let state = &mut self.realtime_conversation;
        if state.phase != RealtimeConversationPhase::Active {
            return false;
        }
        state.voice_segment_pending = false;
        let text = text.trim();
        if state.dictation {
            if !text.is_empty() {
                self.bottom_pane.append_dictated_text(text);
            }
        } else if !text.is_empty() && text.len() <= MAX_TRANSCRIPT_BYTES {
            if state.pending_voice_message.len() + text.len() + 1 > MAX_TRANSCRIPT_BYTES {
                state.pending_voice_message.clear();
            }
            if !state.pending_voice_message.is_empty() {
                state.pending_voice_message.push(' ');
            }
            state.pending_voice_message.push_str(text);
        }
        std::mem::take(&mut state.submit_voice_when_ready)
    }

    fn submit_completed_voice_input(&mut self) {
        if self.bottom_pane.no_modal_or_popup_active() && !self.shortcut_overlay_visible() {
            self.handle_key_event_with_activation_key(
                crossterm::event::KeyCode::Enter.into(),
                /*activation_key*/ None,
            );
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn voice_replay_shortcut_available(&self) -> bool {
        self.realtime_conversation_available_for_thread && !self.side_conversation_active()
    }

    pub(crate) fn realtime_conversation_is_running(&self) -> bool {
        self.realtime_conversation.phase != RealtimeConversationPhase::Inactive
    }

    pub(crate) fn may_receive_realtime_transcripts(&self) -> bool {
        self.realtime_conversation.phase != RealtimeConversationPhase::Inactive
            || self.realtime_conversation.recover_late_transcripts
    }

    pub(crate) fn realtime_dictation_is_running(&self) -> bool {
        self.realtime_conversation.dictation && self.realtime_conversation_is_running()
    }

    pub(super) fn dictation_auto_start_enabled() -> bool {
        let settings = dictation_settings();
        settings.enabled && settings.auto_start
    }

    pub(crate) async fn maybe_auto_start_dictation(&mut self) {
        if !Self::dictation_auto_start_enabled() || self.realtime_conversation_is_running() {
            return;
        }
        #[cfg(target_os = "macos")]
        if self.voice_focus_mode() == focus::Mode::FollowFocus {
            if focus::herdr_tab_selected().await == Some(false) {
                self.handle_voice_focus_mode(
                    &crate::tui::TuiEvent::FocusLost,
                    false,
                    focus::Mode::FollowFocus,
                );
                self.yield_voice_to_focused_tab();
                return;
            }
            self.schedule_voice_focus_start();
            return;
        }
        self.toggle_realtime_conversation_inner();
    }

    pub(crate) fn has_realtime_handoff(&self) -> bool {
        let voice = &self.realtime_conversation;
        self.may_receive_realtime_transcripts()
            || !voice.accepted_transcripts.is_empty()
            || !voice.pending_speech.is_empty()
            || voice.interleaved_transcript.is_some()
            || !voice.transcript.is_empty()
    }

    pub(crate) fn toggle_realtime_conversation(&mut self) {
        #[cfg(target_os = "macos")]
        {
            // F8 during a focus transfer must not cancel the pending request.
            if !self.realtime_conversation_is_running()
                && (self.voice_focus_background || self.voice_focus_start.is_some())
                && self.voice_focus_mode() == focus::Mode::FollowFocus
            {
                return;
            }
            self.voice_focus_start = None;
            self.voice_handoff_request = None;
        }
        self.toggle_realtime_conversation_inner();
    }

    fn toggle_realtime_conversation_inner(&mut self) {
        if self.realtime_conversation.phase == RealtimeConversationPhase::Stopping {
            self.realtime_conversation.startup_retry = StartupRetry::Used;
            self.add_info_message(
                "Voice conversation is still stopping.".to_string(),
                /*hint*/ None,
            );
            return;
        }

        if self.realtime_conversation.phase != RealtimeConversationPhase::Inactive {
            self.stop_realtime_conversation();
            return;
        }

        if self.has_misalignment_policy_violation() {
            self.show_misalignment_policy_precaution();
            return;
        }

        if self.side_conversation_active() {
            self.add_error_message(
                "Voice mode is unavailable in side conversations. Return to the main thread first."
                    .to_string(),
            );
            return;
        }

        if self.blocks_direct_input {
            self.add_error_message(PARENT_OWNED_INPUT_MESSAGE.to_string());
            return;
        }

        if !RealtimeWebrtcSession::is_supported() {
            self.add_error_message(
                "Voice requires macOS, an MSVC-based Windows build, or a glibc-based Linux build."
                    .to_string(),
            );
            return;
        }

        let Some(thread_id) = self.thread_id() else {
            self.add_error_message("Start a conversation before using voice mode.".to_string());
            return;
        };

        self.session_telemetry
            .counter("codex.voice.session.start", /*inc*/ 1, &[]);
        self.start_realtime_conversation(
            thread_id,
            self.pending_cloud_turn_settings.is_some(),
            dictation_settings().enabled,
        );
    }

    fn start_realtime_conversation(
        &mut self,
        thread_id: ThreadId,
        is_cloud_call: bool,
        dictation: bool,
    ) {
        let Some(audio) = self.realtime_audio_settings() else {
            return;
        };
        #[cfg(target_os = "macos")]
        let lease = if verbatim_speech::enabled() || dictation {
            match audio_lease::acquire() {
                Ok(lease) => Some(lease),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && self.voice_focus_mode() == focus::Mode::FollowFocus =>
                {
                    self.schedule_voice_focus_start();
                    return;
                }
                Err(error) => {
                    self.add_error_message(format!("Unable to start Voice: {error}"));
                    return;
                }
            }
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        let lease = None;
        // Audio devices are local even when the thread lives on a remote app server.
        let Some(lock_path) = dirs::runtime_dir()
            .or_else(dirs::data_local_dir)
            .map(|dir| dir.join("com.openai.codex").join("voice.lock"))
        else {
            self.add_realtime_error("Could not locate the local data directory for voice.".into());
            return;
        };
        let call = self
            .realtime_conversation
            .call
            .get_or_insert_with(|| VoiceCall::new(lock_path))
            .clone();
        self.realtime_conversation.is_cloud_call = is_cloud_call;
        self.realtime_conversation.recover_late_transcripts = false;
        self.realtime_conversation.dictation = dictation;
        self.realtime_conversation.attempt_id =
            NEXT_REALTIME_ATTEMPT_ID.fetch_add(1, Ordering::Relaxed);
        self.realtime_conversation.thread_id = Some(thread_id);
        let attempt_id = self.realtime_conversation.attempt_id;
        self.realtime_conversation.phase = RealtimeConversationPhase::Starting;
        self.update_realtime_footer();
        #[cfg(target_os = "linux")]
        {
            self.realtime_conversation.sleep_session =
                Some(self.app_event_tx.system_sleep.linux.start_voice());
        }
        let session_lock = self
            .realtime_conversation
            .session_lock
            .get_or_insert_with(|| {
                session_lock::SessionLock::observe(
                    thread_id,
                    self.app_event_tx.clone(),
                    crate::session_lock::observe(),
                    call.clone().takeover_requested(),
                )
            });
        let selection = codex_realtime_webrtc::AudioDeviceSelection {
            microphone: audio.microphone,
            speaker: audio.speaker,
            channel: audio
                .microphone_channel
                .map(|channels| channels.as_slice().to_vec()),
        };
        let app_event_tx = self.app_event_tx.clone();
        let startup_abort = session_lock.start_media(move |abort_registration| {
            let result = RealtimeWebrtcSession::start_with_audio_lease(
                abort_registration,
                selection,
                call,
                lease,
            )
            .map_err(|error| RealtimeWebrtcStartupFailure {
                cause: error
                    .downcast_ref::<codex_realtime_webrtc::ConnectionError>()
                    .copied()
                    .unwrap_or(codex_realtime_webrtc::ConnectionError::Failed),
                message: error.to_string(),
            });
            app_event_tx.send(AppEvent::RealtimeWebrtcOfferCreated {
                thread_id,
                attempt_id,
                result,
            });
        });
        self.realtime_conversation.startup_abort = Some(startup_abort);
        self.request_redraw();
    }

    #[cfg(target_os = "macos")]
    fn voice_focus_mode(&self) -> focus::Mode {
        focus::read(
            voice_config_path().as_deref(),
            self.config.codex_home.as_path(),
        )
    }

    #[cfg(target_os = "macos")]
    fn deliver_focus_reply(&mut self) {
        if let Some((thread, turn, item, markdown)) = self.pending_focus_reply.take()
            && self.thread_id() == Some(thread)
            && replay_on_focus()
        {
            self.narrate_visible_agent_message(&turn, &item, &markdown, false, true);
        }
    }

    #[cfg(target_os = "macos")]
    fn schedule_voice_focus_start(&mut self) {
        if !self.voice_focus_background
            && let Some(thread_id) = self.thread_id()
        {
            self.voice_focus_start = Some((thread_id, Instant::now() + Duration::from_secs(5)));
            self.frame_requester.schedule_frame();
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) async fn handle_voice_focus_event(
        &mut self,
        event: &crate::tui::TuiEvent,
        allow_auto_start: bool,
    ) {
        use crate::tui::TuiEvent;

        if !matches!(event, TuiEvent::FocusGained | TuiEvent::FocusLost)
            && !(matches!(event, TuiEvent::Draw)
                && (self.voice_focus_start.is_some() || self.voice_focus_background))
        {
            return;
        }
        if verbatim_speech::enabled()
            || self.realtime_dictation_is_running()
            || dictation_settings().enabled
        {
            let mode = self.voice_focus_mode();
            self.handle_voice_focus_mode(event, allow_auto_start, mode);
            if matches!(event, TuiEvent::FocusLost)
                && mode == focus::Mode::FollowFocus
                && self.voice_focus_allows_playback
                && focus::herdr_tab_selected().await == Some(false)
            {
                self.yield_voice_to_focused_tab();
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn handle_voice_focus_mode(
        &mut self,
        event: &crate::tui::TuiEvent,
        allow_auto_start: bool,
        mode: focus::Mode,
    ) {
        use crate::tui::TuiEvent;

        match event {
            TuiEvent::FocusLost => {
                self.voice_focus_start = None;
                self.voice_handoff_request = None;
                self.voice_focus_background = mode == focus::Mode::FollowFocus;
                // Preserve an existing session in other apps, but never let an
                // idle background tab claim audio for a new reply.
                let owns_audio = self.realtime_conversation_is_running()
                    || self.realtime_verbatim_speech_active();
                self.voice_focus_allows_playback =
                    mode == focus::Mode::Manual || (self.voice_focus_background && owns_audio);
                if self.voice_focus_background && owns_audio {
                    self.frame_requester.schedule_frame();
                }
                if !self.voice_focus_allows_playback {
                    self.stop_realtime_conversation();
                }
            }
            TuiEvent::FocusGained => {
                self.voice_focus_background = false;
                self.voice_focus_allows_playback = true;
                if allow_auto_start && mode == focus::Mode::FollowFocus {
                    self.schedule_voice_focus_start();
                }
            }
            TuiEvent::Draw => {
                if self.voice_focus_background
                    && (self.realtime_conversation_is_running()
                        || self.realtime_verbatim_speech_active())
                {
                    if mode == focus::Mode::FollowFocus {
                        if matches!(audio_lease::request_handoff(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
                        {
                            self.yield_voice_to_focused_tab();
                        } else {
                            self.frame_requester
                                .schedule_frame_in(Duration::from_millis(100));
                        }
                    }
                    return;
                }
                let Some((thread_id, deadline)) = self.voice_focus_start else {
                    return;
                };
                if self.thread_id() != Some(thread_id)
                    || !allow_auto_start
                    || self.has_active_modal()
                    || self.side_conversation_active()
                    || self.blocks_direct_input
                    || !self.voice_focus_allows_playback
                    || mode != focus::Mode::FollowFocus
                {
                    self.voice_focus_start = None;
                    self.voice_handoff_request = None;
                    return;
                }
                if Instant::now() >= deadline {
                    self.voice_focus_start = None;
                    self.voice_handoff_request = None;
                    self.add_error_message(
                        "Voice Follow Focus is still waiting for the microphone. Check terminal focus reporting and close any older Voice session.".into(),
                    );
                    return;
                }
                match self.realtime_conversation.phase {
                    RealtimeConversationPhase::Inactive => match audio_lease::acquire() {
                        Ok(_lease) => {
                            self.voice_focus_start = None;
                            self.voice_handoff_request = None;
                            self.toggle_realtime_conversation_inner();
                            self.deliver_focus_reply();
                            return;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if !self.voice_focus_background && self.voice_handoff_request.is_none()
                            {
                                self.voice_handoff_request = audio_lease::request_handoff().ok();
                            }
                        }
                        Err(error) => {
                            self.voice_focus_start = None;
                            self.voice_handoff_request = None;
                            self.add_error_message(format!("Unable to start Voice: {error}"));
                            return;
                        }
                    },
                    RealtimeConversationPhase::Stopping => {}
                    _ => {
                        self.deliver_focus_reply();
                        self.voice_focus_start = None;
                        self.voice_handoff_request = None;
                        return;
                    }
                }
                self.frame_requester
                    .schedule_frame_in(Duration::from_millis(100));
            }
            _ => {}
        }
    }

    #[cfg(target_os = "macos")]
    fn yield_voice_to_focused_tab(&mut self) {
        self.voice_focus_allows_playback = false;
        // Never wait for a backend close to release the logical call.
        // Native audio stays leased until the host exits.
        self.realtime_conversation.call.take();
        if self.realtime_conversation_is_running() {
            self.realtime_conversation.taken_over = true;
        }
        self.stop_realtime_conversation();
    }

    pub(crate) fn realtime_stop_submitted(&mut self) {
        if self.realtime_conversation.phase == RealtimeConversationPhase::Stopping {
            // Core may acknowledge the stop without emitting a close if startup
            // never attached. Only retry cleanup needs to keep the reservation.
            #[cfg(target_os = "linux")]
            self.realtime_conversation.sleep_session.take();
            self.realtime_conversation.stop_submitted = true;
            self.realtime_conversation.backend_started = false;
            if self.realtime_conversation.taken_over {
                // Attachment can end without a close event. Free terminal-wide controls too.
                self.reset_realtime_conversation();
            } else if let Some(reason) = self
                .realtime_conversation
                .dictation_close_before_stop_ack
                .take()
            {
                self.on_realtime_conversation_closed(Some(reason));
            } else if !self.realtime_retry_cleanup_pending() {
                self.realtime_conversation.call.take();
            }
        }
    }

    pub(crate) fn stop_realtime_conversation(&mut self) {
        self.realtime_conversation.session_lock.take();
        #[cfg(target_os = "macos")]
        self.cancel_verbatim_speech();
        self.realtime_conversation.startup_retry = StartupRetry::Used;
        if self.realtime_conversation.stop_submitted {
            // An explicit stop or takeover can cancel an already acknowledged retry.
            self.realtime_stop_submitted();
        }
        if matches!(
            self.realtime_conversation.phase,
            RealtimeConversationPhase::Inactive | RealtimeConversationPhase::Stopping
        ) {
            return;
        }
        // A stop between the OS callback and app event must preserve observation-time duration.
        let system_sleep = self.accept_pending_system_sleep();
        #[cfg(target_os = "linux")]
        if !system_sleep {
            self.realtime_conversation.sleep_session.take();
        }
        self.capture_realtime_session_duration();
        self.restore_all_undelivered_realtime_speech();

        // Stopping may prevent final transcript events from arriving.
        self.finish_realtime_partial_transcripts();

        if self.realtime_conversation.startup_abort.is_some() {
            // The offer or provider call is still being prepared. No attachment was requested.
            self.reset_realtime_conversation();
            self.request_redraw();
            return;
        }
        let had_handle = if let Some(handle) = self.realtime_conversation.handle.take() {
            handle.close();
            true
        } else {
            false
        };
        // Keep a pending Cloud attachment alive until the queued stop can cancel it.
        if had_handle
            || self.realtime_conversation.cloud_attachment.is_some()
            || (system_sleep && self.realtime_conversation.backend_started)
        {
            self.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
            self.refresh_terminal_title();
            self.bottom_pane.set_voice_strip(/*state*/ None);
            let Some(thread_id) = self.realtime_conversation.thread_id else {
                self.reset_realtime_conversation();
                return;
            };
            if !self.submit_op(AppCommand::RealtimeConversationStop { thread_id }) {
                self.record_realtime_failure(RealtimeFailureCause::LocalRequest);
                self.reset_realtime_conversation();
            } else if system_sleep {
                // Stop only acknowledges submission. Cleanup may fail asynchronously
                // or finish without a close, even when the RPC succeeded.
                let tx = self.app_event_tx.clone();
                let attempt_id = self.realtime_conversation.attempt_id;
                let timeout = tokio::time::sleep(SLEEP_STOP_TIMEOUT);
                tokio::spawn(async move {
                    timeout.await;
                    tx.send(AppEvent::RealtimeSleepStopTimeout {
                        thread_id,
                        attempt_id,
                    });
                });
            }
        } else {
            if let Some(thread_id) = self.reset_realtime_conversation() {
                self.submit_op(AppCommand::RealtimeConversationStop { thread_id });
            }
        }
        self.request_redraw();
    }

    pub(crate) fn on_realtime_webrtc_offer_created(
        &mut self,
        thread_id: ThreadId,
        attempt_id: u64,
        result: Result<StartedRealtimeWebrtcSession, RealtimeWebrtcStartupFailure>,
    ) {
        self.stop_if_session_locked();
        if self.realtime_conversation.phase != RealtimeConversationPhase::Starting
            || self.realtime_conversation.attempt_id != attempt_id
        {
            if let Ok(offer) = result {
                offer.handle.close();
            }
            return;
        }

        let offer = match result {
            Ok(offer) => offer,
            Err(error) => {
                self.on_realtime_error(
                    format!("Failed to start voice mode: {}", error.message),
                    error.cause.into(),
                );
                return;
            }
        };
        if self.realtime_conversation.microphone_muted
            && let Err(error) = offer.handle.set_microphone_muted(/*muted*/ true)
        {
            let failure = offer.handle.take_error();
            offer.handle.close();
            let (message, cause) = match failure {
                Some((cause, error)) => {
                    (format!("Voice conversation failed: {error}"), cause.into())
                }
                None => (
                    format!("Failed to restore microphone mute: {error}"),
                    RealtimeFailureCause::AudioControls,
                ),
            };
            self.on_realtime_error(message, cause);
            return;
        }
        self.realtime_conversation.handle = Some(offer.handle);
        #[cfg(target_os = "macos")]
        if verbatim_speech::enabled() {
            self.suppress_realtime_speaker();
        }
        self.update_realtime_footer();
        self.refresh_terminal_title();
        self.frame_requester
            .schedule_frame_in(MICROPHONE_METER_INTERVAL);
        if !self.submit_op(AppCommand::RealtimeConversationStart {
            thread_id,
            attempt_id,
            offer_sdp: offer.offer_sdp.into(),
            dictation: self.realtime_conversation.dictation,
        }) {
            self.record_realtime_failure(RealtimeFailureCause::LocalRequest);
            self.reset_realtime_conversation();
        }
    }

    pub(crate) fn is_starting_realtime_attempt(
        &self,
        thread_id: ThreadId,
        attempt_id: u64,
    ) -> bool {
        self.realtime_conversation.thread_id == Some(thread_id)
            && self.realtime_conversation.attempt_id == attempt_id
            && self.realtime_conversation.phase == RealtimeConversationPhase::Starting
            // The observer can stop media before the TUI processes its wakeup.
            && self
                .realtime_conversation
                .session_lock
                .as_ref()
                .is_none_or(session_lock::SessionLock::is_ready)
    }

    pub(crate) fn stopping_realtime_attempt(&self, thread_id: ThreadId) -> Option<u64> {
        (self.realtime_conversation.thread_id == Some(thread_id)
            && self.realtime_conversation.phase == RealtimeConversationPhase::Stopping)
            .then_some(self.realtime_conversation.attempt_id)
    }

    pub(crate) fn begin_dictation_attachment(&mut self) {
        // Dictation receives both Started and the SDP answer from app-server.
        // The offer is complete, so those notifications now belong to this attempt.
        self.realtime_conversation.startup_abort = None;
    }

    pub(crate) fn begin_call_negotiation(&mut self) -> futures::future::AbortRegistration {
        let (abort, registration) = AbortHandle::new_pair();
        self.realtime_conversation.startup_abort = Some(abort);
        registration
    }

    pub(crate) fn begin_cloud_realtime_attachment(&mut self) -> futures::future::AbortRegistration {
        let (abort, registration) = AbortHandle::new_pair();
        self.realtime_conversation.cloud_attachment = Some(abort);
        registration
    }

    /// The media connection can already be active when Cloud's sideband replies.
    pub(crate) fn finish_cloud_attachment(&mut self, thread_id: ThreadId, attempt_id: u64) -> bool {
        self.stop_if_session_locked();
        let call = &mut self.realtime_conversation;
        call.thread_id == Some(thread_id)
            && call.attempt_id == attempt_id
            && matches!(
                call.phase,
                RealtimeConversationPhase::Starting | RealtimeConversationPhase::Active
            )
            && call.cloud_attachment.take().is_some()
    }

    pub(super) fn accept_dictation_answer(&mut self, answer: String) {
        if self.realtime_conversation.dictation
            && self.realtime_conversation.phase == RealtimeConversationPhase::Starting
            && self.realtime_conversation.startup_abort.is_none()
        {
            self.accept_realtime_call(answer.into());
        }
    }

    pub(crate) fn accept_realtime_call(&mut self, answer: crate::app_command::RealtimeSdp) {
        self.realtime_conversation.startup_abort = None;
        let Some(handle) = self.realtime_conversation.handle.clone() else {
            return;
        };
        let Some(thread_id) = self.thread_id() else {
            return;
        };
        let attempt_id = self.realtime_conversation.attempt_id;
        let app_event_tx = self.app_event_tx.clone();
        std::thread::spawn(move || {
            let result = handle.apply_answer_sdp(answer.into());
            app_event_tx.send(AppEvent::RealtimeWebrtcConnected {
                thread_id,
                attempt_id,
                result,
            });
        });
    }

    pub(super) fn on_realtime_conversation_started(&mut self) {
        if self.realtime_conversation.phase != RealtimeConversationPhase::Starting {
            return;
        }
        self.realtime_conversation.backend_started = true;
        self.maybe_activate_realtime_conversation();
    }

    pub(crate) fn on_realtime_webrtc_connected(
        &mut self,
        attempt_id: u64,
        result: Result<(), codex_realtime_webrtc::ConnectionError>,
    ) {
        self.stop_if_session_locked();
        if self.realtime_conversation.phase != RealtimeConversationPhase::Starting
            || self.realtime_conversation.attempt_id != attempt_id
        {
            return;
        }
        if let Err(error) = result {
            if error == codex_realtime_webrtc::ConnectionError::NegotiationTimedOut
                && self.realtime_conversation.startup_retry == StartupRetry::Available
                && let Some(thread_id) = self.realtime_conversation.thread_id
            {
                if let Some(handle) = self.realtime_conversation.handle.take() {
                    handle.close();
                }
                self.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
                self.realtime_conversation.startup_retry = StartupRetry::WaitingForStop;
                self.refresh_terminal_title();
                if !self.submit_op(AppCommand::RealtimeConversationStop { thread_id }) {
                    self.record_realtime_failure(RealtimeFailureCause::LocalRequest);
                    self.reset_realtime_conversation();
                } else {
                    self.add_info_message(
                        "Voice connection timed out. Retrying once after cleanup.".into(),
                        /*hint*/ None,
                    );
                }
                return;
            }
            let stored_error = self
                .realtime_conversation
                .handle
                .as_ref()
                .and_then(RealtimeWebrtcSessionHandle::take_error);
            let (message, cause) = match stored_error {
                Some((cause, message)) => (
                    format!("Voice conversation failed: {message}"),
                    cause.into(),
                ),
                None => (
                    format!("Failed to connect voice mode: {error}"),
                    error.into(),
                ),
            };
            self.on_realtime_error(message, cause);
            return;
        }

        self.realtime_conversation.webrtc_connected = true;
        self.maybe_activate_realtime_conversation();
    }

    fn maybe_activate_realtime_conversation(&mut self) {
        if self.realtime_conversation.phase != RealtimeConversationPhase::Starting
            || !self.realtime_conversation.backend_started
            || !self.realtime_conversation.webrtc_connected
        {
            return;
        }
        let active_since = self.app_event_tx.system_sleep.begin_active_session();
        self.realtime_conversation.active_since = Some(active_since);
        self.realtime_conversation.phase = RealtimeConversationPhase::Active;
        self.session_telemetry
            .counter("codex.voice.session.connected", /*inc*/ 1, &[]);
        let running_delegation =
            self.turn_lifecycle
                .last_turn_id
                .as_deref()
                .is_some_and(|turn_id| {
                    matches!(
                        self.realtime_conversation.turn_origins.get(turn_id),
                        Some(RealtimeTurnOrigin::Delegated {
                            may_speak: true,
                            ..
                        })
                    )
                });
        self.realtime_conversation.latest_input_was_voice =
            !self.turn_lifecycle.agent_turn_running || running_delegation;
        if self.turn_lifecycle.agent_turn_running
            && let Some(turn_id) = self.turn_lifecycle.last_turn_id.clone()
        {
            self.realtime_conversation
                .turn_origins
                .entry(turn_id)
                .or_insert(RealtimeTurnOrigin::Typed {
                    input_generation: self.realtime_conversation.input_generation,
                });
        }
        self.update_realtime_footer();
        self.frame_requester
            .schedule_frame_in(MICROPHONE_METER_INTERVAL);
        if self.realtime_conversation.dictation {
            self.add_info_message(
                "Dictation started.".to_string(),
                Some("Press Enter to send your draft or F8 to stop dictation.".to_string()),
            );
            return;
        }
        self.add_info_message(
            "Voice conversation started.".to_string(),
            Some(
                "Press Enter to send the latest spoken input. Use /voice stop to stop.".to_string(),
            ),
        );
    }

    pub(crate) fn is_current_realtime_attempt(
        &self,
        thread_id: ThreadId,
        attempt_id: u64,
        input_generation: u64,
    ) -> bool {
        self.realtime_conversation.phase == RealtimeConversationPhase::Active
            && self.realtime_conversation.thread_id == Some(thread_id)
            && self.realtime_conversation.attempt_id == attempt_id
            && self.realtime_conversation.input_generation == input_generation
            && self.realtime_conversation.latest_input_was_voice
    }

    pub(super) fn note_realtime_typed_input(&mut self, text: &str) {
        #[cfg(target_os = "macos")]
        self.interrupt_current_verbatim_speech();
        self.invalidate_realtime_voice_input();
        if self.realtime_conversation.phase == RealtimeConversationPhase::Active {
            self.realtime_conversation.pending_typed_input = Some(text.to_string());
        }
    }

    fn invalidate_realtime_voice_input(&mut self) {
        if self.realtime_conversation.phase != RealtimeConversationPhase::Active {
            return;
        }
        self.realtime_conversation.latest_input_was_voice = false;
        // Typed questions do not interrupt the already queued local narration.
        self.realtime_conversation.input_generation = self
            .realtime_conversation
            .input_generation
            .wrapping_add(/*rhs*/ 1);
        // Typing supersedes the old voice answer. Suppress the helper before
        // another queued audio frame can play, even when the mic is muted.
        self.realtime_conversation.speaker_suppression_generation =
            Some(self.realtime_conversation.input_generation);
        if let Some(handle) = self.realtime_conversation.handle.as_ref() {
            handle.set_speaker_suppressed(/*suppressed*/ true);
        }
        self.realtime_conversation.speaker_level = 0;
        self.realtime_conversation.speaker_active_until = None;
        self.update_realtime_footer();
        for origin in self.realtime_conversation.turn_origins.values_mut() {
            if let RealtimeTurnOrigin::Delegated { may_speak, .. } = origin {
                *may_speak = false;
            }
        }
        for origin in self.realtime_conversation.agent_items.values_mut() {
            if let RealtimeAgentItemOrigin::Delegated { may_speak, .. } = origin {
                *may_speak = false;
            }
        }
    }

    pub(super) fn note_realtime_user_item_started(
        &mut self,
        turn_id: &str,
        item_id: &str,
        items: &[UserInput],
    ) {
        if !matches!(
            self.realtime_conversation.phase,
            RealtimeConversationPhase::Starting | RealtimeConversationPhase::Active
        ) {
            if realtime_delegation_input(items).is_some() {
                self.remember_realtime_delegated_reasoning_turn(turn_id);
            }
            return;
        }
        let matches_local_typed_input = self
            .realtime_conversation
            .pending_typed_input
            .as_ref()
            .is_some_and(|pending| {
                items
                    .iter()
                    .any(|item| matches!(item, UserInput::Text { text, .. } if text == pending))
            });
        if matches_local_typed_input {
            self.realtime_conversation.pending_typed_input = None;
        }
        if let Some(input) = realtime_delegation_input(items)
            && !matches_local_typed_input
        {
            // A duplicate start must not consume a new draft or rearm an answer.
            if matches!(self.realtime_conversation.turn_origins.get(turn_id),
                Some(RealtimeTurnOrigin::Delegated { user_item_id, .. }) if user_item_id == item_id)
            {
                return;
            }
            // The conversational service can also hand the same caption to Codex.
            // Once that arrives, Enter should not send that caption again.
            let pending = &mut self.realtime_conversation.pending_voice_message;
            if !pending.is_empty() && pending.split_whitespace().eq(input.split_whitespace()) {
                pending.clear();
                self.realtime_conversation.submit_voice_when_ready = false;
            }

            let transcript_tail_flush = items.iter().any(|item| {
                matches!(item, UserInput::Text { text, .. }
                    if text.contains("<source>transcript_tail_flush</source>"))
            });
            let stale_voice_input = !self.realtime_conversation.latest_input_was_voice
                && self
                    .realtime_conversation
                    .latest_voice_input_fingerprint
                    .is_some_and(|latest| {
                        latest
                            == realtime_input_fingerprint(&realtime_delegation_display_text(input))
                    });
            let (typed_turn_generation, delegated_turn_generation) =
                match self.realtime_conversation.turn_origins.get(turn_id) {
                    Some(RealtimeTurnOrigin::Typed { input_generation }) => {
                        (Some(*input_generation), None)
                    }
                    Some(RealtimeTurnOrigin::Delegated {
                        input_generation, ..
                    }) => (None, Some(*input_generation)),
                    None => (None, None),
                };
            let voice_supersedes_typed_turn = typed_turn_generation.is_some_and(|generation| {
                generation != self.realtime_conversation.input_generation
                    || !self.realtime_conversation.latest_input_was_voice
            }) && !transcript_tail_flush
                && !stale_voice_input;
            let typed_turn = typed_turn_generation.is_some() && !voice_supersedes_typed_turn;
            let may_speak = !transcript_tail_flush && !stale_voice_input && !typed_turn;
            if may_speak {
                // A new question on the same turn also supersedes speech that
                // was already queued at item completion (may_speak is false).
                let same_turn =
                    delegated_turn_generation == Some(self.realtime_conversation.input_generation);
                let replaces_current_delegation = self
                    .realtime_conversation
                    .turn_origins
                    .values()
                    .any(|origin| {
                        matches!(
                            origin,
                            RealtimeTurnOrigin::Delegated {
                                may_speak: true,
                                input_generation,
                                ..
                            } if *input_generation == self.realtime_conversation.input_generation
                        )
                    });
                if !self.realtime_conversation.latest_input_was_voice
                    || same_turn
                    || replaces_current_delegation
                {
                    self.realtime_conversation.input_generation = self
                        .realtime_conversation
                        .input_generation
                        .wrapping_add(/*rhs*/ 1);
                    if self
                        .realtime_conversation
                        .speaker_suppression_generation
                        .is_some()
                    {
                        self.realtime_conversation.speaker_suppression_generation =
                            Some(self.realtime_conversation.input_generation);
                    }
                }
                self.realtime_conversation.latest_input_was_voice = true;
            }
            let delegated_origin = RealtimeTurnOrigin::Delegated {
                user_item_id: item_id.to_owned(),
                may_speak,
                input_generation: self.realtime_conversation.input_generation,
            };
            let supersedes_previous_delegation = may_speak
                && delegated_turn_generation.is_some_and(|generation| {
                    generation != self.realtime_conversation.input_generation
                });
            if voice_supersedes_typed_turn || supersedes_previous_delegation {
                self.realtime_conversation
                    .turn_origins
                    .insert(turn_id.to_string(), delegated_origin);
            } else {
                self.realtime_conversation
                    .turn_origins
                    .entry(turn_id.to_string())
                    .or_insert(delegated_origin);
            }
            if matches!(
                self.realtime_conversation.turn_origins.get(turn_id),
                Some(RealtimeTurnOrigin::Delegated { .. })
            ) {
                self.remember_realtime_delegated_reasoning_turn(turn_id);
            }
            return;
        }

        self.invalidate_realtime_voice_input();
        self.realtime_conversation.turn_origins.insert(
            turn_id.to_string(),
            RealtimeTurnOrigin::Typed {
                input_generation: self.realtime_conversation.input_generation,
            },
        );
        self.realtime_conversation
            .delegated_reasoning_turns
            .retain(|saved| saved != turn_id);
    }

    pub(crate) fn remember_typed_reasoning_item(&mut self, turn_id: String, item_id: &str) {
        self.realtime_conversation
            .agent_items
            .entry((turn_id, item_id.to_owned()))
            .or_insert(RealtimeAgentItemOrigin::Typed);
    }

    pub(crate) fn remember_realtime_delegated_reasoning_turn(&mut self, turn_id: &str) {
        if turn_id.len() > 512
            || self
                .realtime_conversation
                .delegated_reasoning_turns
                .iter()
                .any(|saved| saved == turn_id)
        {
            return;
        }
        self.realtime_conversation
            .delegated_reasoning_turns
            .push_back(turn_id.to_string());
        if self.realtime_conversation.delegated_reasoning_turns.len()
            > MAX_RETAINED_DELEGATED_REASONING_TURNS
        {
            self.realtime_conversation
                .delegated_reasoning_turns
                .pop_front();
        }
    }

    pub(super) fn is_realtime_delegated_reasoning_turn(&self, turn_id: &str) -> bool {
        self.realtime_conversation
            .delegated_reasoning_turns
            .iter()
            .any(|saved| saved == turn_id)
    }

    pub(super) fn is_realtime_delegated_reasoning_item(
        &self,
        turn_id: &str,
        item_id: &str,
    ) -> bool {
        self.is_realtime_delegated_reasoning_turn(turn_id)
            && !matches!(
                self.realtime_conversation
                    .agent_items
                    .get(&(turn_id.to_string(), item_id.to_string())),
                Some(RealtimeAgentItemOrigin::Typed)
            )
    }

    pub(super) fn should_hide_realtime_delegation(&self, turn_id: &str) -> bool {
        matches!(
            self.realtime_conversation.phase,
            RealtimeConversationPhase::Starting | RealtimeConversationPhase::Active
        ) && matches!(
            self.realtime_conversation.turn_origins.get(turn_id),
            Some(RealtimeTurnOrigin::Delegated { .. })
        )
    }

    pub(super) fn is_realtime_delegated_agent_item(
        &mut self,
        turn_id: &str,
        item_id: &str,
    ) -> bool {
        if !matches!(
            self.realtime_conversation.phase,
            RealtimeConversationPhase::Starting | RealtimeConversationPhase::Active
        ) {
            return false;
        }
        let default_origin = match self.realtime_conversation.turn_origins.get(turn_id) {
            Some(RealtimeTurnOrigin::Delegated {
                may_speak,
                input_generation,
                ..
            }) => RealtimeAgentItemOrigin::Delegated {
                may_speak: *may_speak,
                completed: false,
                suppressed_nonfinal: false,
                input_generation: *input_generation,
            },
            Some(RealtimeTurnOrigin::Typed { .. }) | None => RealtimeAgentItemOrigin::Typed,
        };
        matches!(
            self.realtime_conversation
                .agent_items
                .entry((turn_id.to_string(), item_id.to_string()))
                .or_insert(default_origin),
            RealtimeAgentItemOrigin::Delegated { .. }
        )
    }

    pub(super) fn complete_realtime_delegated_agent_item(
        &mut self,
        turn_id: &str,
        item: &ThreadItemPayload,
        from_replay: bool,
    ) -> bool {
        let ThreadItemPayload::AgentMessage {
            id: item_id,
            text,
            phase,
            questions,
            ..
        } = item
        else {
            return false;
        };
        // The ordinary completion path opens the structured question editor.
        // A question-bearing answer must remain visible instead of being speech-only.
        if questions.is_some() {
            return false;
        }
        if from_replay {
            return self
                .realtime_conversation
                .pending_speech
                .iter()
                .any(|pending| pending.turn_id == turn_id && pending.item.id() == item_id);
        }
        if !self.is_realtime_delegated_agent_item(turn_id, item_id) {
            return false;
        }
        let Some(RealtimeAgentItemOrigin::Delegated {
            may_speak,
            completed,
            suppressed_nonfinal,
            ..
        }) = self
            .realtime_conversation
            .agent_items
            .get_mut(&(turn_id.to_string(), item_id.to_string()))
        else {
            return false;
        };
        if *completed {
            return true;
        }
        // The delegated agent's commentary and reasoning are private to the
        // voice handoff. Never put them in the fallback queue, even when the
        // item is too large to retain.
        let trimmed = text.trim();
        let explicitly_final = matches!(phase, Some(MessagePhase::FinalAnswer));
        if is_private_realtime_agent_item(item)
            || (!explicitly_final && trimmed == "[FINAL]")
            || trimmed.is_empty()
        {
            *completed = true;
            *suppressed_nonfinal = true;
            return true;
        }
        // Only the delegated final answer is eligible for visible Markdown.
        // A provisional item with no final marker must never leak into history.
        if !explicitly_final && !trimmed.starts_with("[FINAL]") {
            *completed = true;
            *suppressed_nonfinal = true;
            return true;
        }
        // Keep visible answers in the transcript if typing superseded speech or
        // the conversation runs on Cloud.
        if !*may_speak || self.realtime_conversation.is_cloud_call {
            return false;
        }
        // A final item that cannot be retained for delivery recovery stays in
        // ordinary history instead of becoming a voice-only answer.
        if !can_retain_realtime_speech(turn_id, item) {
            return false;
        }
        let Some(thread_id) = self.realtime_conversation.thread_id else {
            return false;
        };
        let input_generation = self.realtime_conversation.input_generation;
        *completed = true;
        self.transcript.last_completed_agent_message =
            Some((turn_id.to_string(), item_id.to_string()));
        if self.realtime_conversation.pending_speech.len() >= MAX_PENDING_SPEECH_DELIVERIES
            && let Some(oldest) = self.realtime_conversation.pending_speech.pop_front()
        {
            self.restore_realtime_speech(oldest);
        }
        self.realtime_conversation
            .pending_speech
            .push_back(PendingRealtimeSpeech {
                state: PendingSpeechState::AwaitingTurn,
                captioned: false,
                rendered_in_history: true,
                input_generation,
                thread_id,
                turn_id: turn_id.to_string(),
                item: item.clone(),
            });

        // Keep the speech handoff, but also render the final answer as Markdown.
        // Private commentary and reasoning still return early above.
        false
    }

    pub(super) fn speak_completed_realtime_delegation(
        &mut self,
        turn_id: &str,
        item: &ThreadItemPayload,
    ) {
        // Local narration happens for each visible completed item, including
        // commentary and typed answers. Do not schedule the final twice.
        #[cfg(target_os = "macos")]
        if verbatim_speech::enabled() {
            return;
        }
        let ThreadItemPayload::AgentMessage {
            id: item_id, text, ..
        } = item
        else {
            return;
        };
        let Some(RealtimeAgentItemOrigin::Delegated {
            may_speak: true,
            completed: true,
            suppressed_nonfinal,
            input_generation,
        }) = self
            .realtime_conversation
            .agent_items
            .get(&(turn_id.to_string(), item_id.to_string()))
        else {
            return;
        };
        let input_generation = *input_generation;
        let suppressed_nonfinal = *suppressed_nonfinal;
        // Only turn completion can identify an unphased, unmarked item as
        // the final answer. A provisional guess must not consume the speech slot.
        if suppressed_nonfinal && self.turn_lifecycle.completing_turn_id.as_deref() != Some(turn_id)
        {
            return;
        }
        if input_generation != self.realtime_conversation.input_generation {
            return;
        }
        let trimmed = text.trim();
        if is_private_realtime_agent_item(item)
            || trimmed.is_empty()
            || !self.realtime_conversation.latest_input_was_voice
        {
            return;
        }
        let Some(thread_id) = self.realtime_conversation.thread_id else {
            return;
        };
        if self.thread_id() != Some(thread_id) {
            return;
        }
        let text = trimmed
            .strip_prefix("[FINAL]")
            .map(str::trim_start)
            .unwrap_or(trimmed)
            .to_string();
        if text.is_empty() {
            return;
        }
        let Some(RealtimeTurnOrigin::Delegated {
            may_speak,
            input_generation: turn_input_generation,
            ..
        }) = self.realtime_conversation.turn_origins.get_mut(turn_id)
        else {
            return;
        };
        if !*may_speak || *turn_input_generation != input_generation {
            return;
        }
        *may_speak = false;
        let native_speech = cfg!(target_os = "macos")
            && std::env::var("CODEX_REALTIME_VERBATIM_SPEECH").is_ok_and(|value| value == "1");
        if !can_retain_realtime_speech(turn_id, item)
            || (!native_speech
                && codex_utils_string::approx_token_count(&text) > MAX_SPEAKABLE_FINAL_TOKENS)
        {
            self.remove_waiting_realtime_speech(turn_id, item_id);
            self.finish_realtime_turn(turn_id);
            // The completed item has already been rendered in Markdown.
            // Do not render it again merely because speech is over budget.
            return;
        }
        let delivery_id = NEXT_REALTIME_SPEECH_DELIVERY_ID.fetch_add(1, Ordering::Relaxed);
        let index = self
            .realtime_conversation
            .pending_speech
            .iter_mut()
            .position(|pending| {
                pending.turn_id == turn_id
                    && matches!(&pending.item, ThreadItemPayload::AgentMessage { id, .. } if id == item_id)
                    && pending.state == PendingSpeechState::AwaitingTurn
            });
        let index = match index {
            Some(index) => index,
            None if suppressed_nonfinal => {
                if self.realtime_conversation.pending_speech.len() >= MAX_PENDING_SPEECH_DELIVERIES
                    && let Some(oldest) = self.realtime_conversation.pending_speech.pop_front()
                {
                    self.restore_realtime_speech(oldest);
                }
                self.realtime_conversation
                    .pending_speech
                    .push_back(PendingRealtimeSpeech {
                        state: PendingSpeechState::AwaitingTurn,
                        captioned: false,
                        rendered_in_history: false,
                        input_generation,
                        thread_id,
                        turn_id: turn_id.to_string(),
                        item: item.clone(),
                    });
                self.realtime_conversation.pending_speech.len() - 1
            }
            None => return,
        };
        let pending = &mut self.realtime_conversation.pending_speech[index];
        pending.item = item.clone();
        pending.state = PendingSpeechState::Queued(delivery_id);
        if !self.submit_op(AppCommand::RealtimeConversationSpeech {
            thread_id,
            attempt_id: self.realtime_conversation.attempt_id,
            input_generation,
            delivery_id,
            text: text.into(),
        }) {
            self.restore_undelivered_realtime_speech(delivery_id);
            self.on_realtime_error(
                "Failed to deliver the voice response.".to_string(),
                RealtimeFailureCause::SpeechDelivery,
            );
        } else {
            self.realtime_conversation.pending_speech.retain(|pending| {
                pending.turn_id != turn_id || pending.state != PendingSpeechState::AwaitingTurn
            });
        }
    }

    pub(super) fn discard_realtime_speech_for_turn(&mut self, turn_id: &str) {
        // The RPC may still be in the app queue. Removing its delivery ID makes
        // the existing dispatch guard reject it without touching other turns.
        self.realtime_conversation
            .pending_speech
            .retain(|delivery| delivery.turn_id != turn_id);
    }

    pub(super) fn pending_realtime_answer_key(&self) -> Option<(String, String)> {
        let key = self.transcript.last_completed_agent_message.as_ref()?;
        self.realtime_conversation
            .pending_speech
            .iter()
            .any(|delivery| {
                delivery.rendered_in_history
                    && delivery.state == PendingSpeechState::AwaitingTurn
                    && delivery.turn_id == key.0
                    && delivery.item.id() == key.1
            })
            .then(|| key.clone())
    }

    /// Reconcile a correction to an already visible answer, including a final
    /// that no longer fits the bounded speech buffer. Never replay the old text.
    pub(super) fn reconcile_realtime_final(
        &mut self,
        turn_id: &str,
        item: &ThreadItemPayload,
    ) -> bool {
        let ThreadItemPayload::AgentMessage { id, text, .. } = item else {
            return false;
        };
        if text.trim().is_empty() {
            return false;
        }
        let Some(index) = self.realtime_conversation.pending_speech.iter().position(|delivery| {
            delivery.rendered_in_history && delivery.turn_id == turn_id
                && matches!(&delivery.item, ThreadItemPayload::AgentMessage { id: previous_id, text: previous, .. }
                    if previous_id == id && previous.trim() != text.trim())
        }) else { return false; };
        self.realtime_conversation.pending_speech.remove(index);
        let key = (turn_id.to_owned(), id.clone());
        if let Some(RealtimeAgentItemOrigin::Delegated {
            may_speak,
            completed,
            ..
        }) = self.realtime_conversation.agent_items.get_mut(&key)
        {
            *may_speak = false;
            *completed = false;
        }
        self.transcript.last_flushed_agent_message = Some(key);
        true
    }

    pub(crate) fn has_pending_realtime_speech(&self, delivery_id: u64) -> bool {
        self.realtime_conversation
            .pending_speech
            .iter()
            .any(|delivery| delivery.state == PendingSpeechState::Queued(delivery_id))
    }

    pub(crate) fn take_undelivered_realtime_speech_for_replay(
        &mut self,
    ) -> Vec<(ThreadId, String, ThreadItemPayload)> {
        let input_generation = self.realtime_conversation.input_generation;
        self.realtime_conversation
            .pending_speech
            .drain(..)
            .filter(|delivery| {
                !delivery.captioned
                    && (delivery.state == PendingSpeechState::AwaitingTurn
                        || delivery.input_generation == input_generation)
            })
            .map(|delivery| (delivery.thread_id, delivery.turn_id, delivery.item))
            .collect()
    }

    pub(crate) fn take_realtime_transcript_cells_for_replay(
        &mut self,
    ) -> VecDeque<RealtimeTranscriptRecord> {
        let records = self.realtime_transcript_cells_for_replay();
        self.realtime_conversation.accepted_transcripts.clear();
        self.realtime_conversation.pending_history_cells.clear();
        self.realtime_conversation.interleaved_transcript = None;
        self.realtime_conversation.interleaved_transcript_cell = None;
        self.realtime_conversation.transcript_role = None;
        self.realtime_conversation.transcript.clear();
        self.realtime_conversation.live_transcript_cell = None;
        records
    }

    pub(crate) fn realtime_transcript_cells_for_replay(
        &self,
    ) -> VecDeque<RealtimeTranscriptRecord> {
        let mut records = self.realtime_conversation.accepted_transcripts.clone();
        // Accepted records include cells already flushed into the old widget as
        // well as those still deferred behind another assistant stream.
        let mut retain_partial = |role: String, text: String| {
            if text.trim().is_empty() {
                return;
            }
            if let Some(partial) = records
                .iter_mut()
                .rev()
                .find(|record| record.role == role && !record.complete)
            {
                partial.text = text;
                return;
            }
            if records.len() >= MAX_REPLAY_TRANSCRIPT_CELLS {
                records.pop_front();
            }
            records.push_back(RealtimeTranscriptRecord {
                role,
                text,
                complete: false,
                before_turn_id: None,
            });
        };
        if let Some((role, text)) = self.realtime_conversation.interleaved_transcript.clone() {
            retain_partial(role, text);
        }
        if let Some(role) = self.realtime_conversation.transcript_role.clone() {
            retain_partial(role, self.realtime_conversation.transcript.clone());
        }
        records
    }

    pub(crate) fn restore_realtime_transcript_cells(
        &mut self,
        records: VecDeque<RealtimeTranscriptRecord>,
    ) {
        self.realtime_conversation.recover_late_transcripts = true;
        for record in records {
            if self.realtime_conversation.accepted_transcripts.len() >= MAX_REPLAY_TRANSCRIPT_CELLS
            {
                self.realtime_conversation.accepted_transcripts.pop_front();
            }
            if record.complete {
                if self.realtime_conversation.pending_history_cells.len()
                    >= MAX_REPLAY_TRANSCRIPT_CELLS
                {
                    self.realtime_conversation.pending_history_cells.pop_front();
                }
                let cell = self.realtime_transcript_history_cell(&record.role, &record.text);
                self.realtime_conversation
                    .pending_history_cells
                    .push_back(cell);
                self.bump_active_cell_revision();
            } else {
                // Keep an unfinished caption editable until its late completion or close.
                self.on_realtime_transcript_delta(record.role.clone(), record.text.clone());
            }
            self.realtime_conversation
                .accepted_transcripts
                .push_back(record);
        }
        self.flush_realtime_transcript_history();
    }

    pub(crate) fn render_undelivered_realtime_speech(
        &mut self,
        thread_id: ThreadId,
        turn_id: String,
        item: ThreadItemPayload,
    ) {
        if self.thread_id() == Some(thread_id) {
            self.handle_thread_item(item, turn_id, super::ThreadItemRenderSource::Live);
        }
    }

    pub(crate) fn accept_realtime_speech(&mut self, delivery_id: u64) {
        if let Some(delivery) = self
            .realtime_conversation
            .pending_speech
            .iter_mut()
            .find(|delivery| delivery.state == PendingSpeechState::Queued(delivery_id))
        {
            delivery.state = PendingSpeechState::Accepted;
        }
        self.realtime_conversation
            .pending_speech
            .retain(|delivery| !delivery.captioned);
    }

    pub(crate) fn restore_undelivered_realtime_speech(&mut self, delivery_id: u64) {
        if self.app_event_tx.voice_only.load(Ordering::Relaxed) {
            return;
        }
        if let Some(index) = self
            .realtime_conversation
            .pending_speech
            .iter()
            .position(|delivery| delivery.state == PendingSpeechState::Queued(delivery_id))
            && let Some(delivery) = self.realtime_conversation.pending_speech.remove(index)
        {
            self.restore_realtime_speech(delivery);
        }
    }

    fn restore_realtime_speech(&mut self, delivery: PendingRealtimeSpeech) {
        // Do not append old queued speech under a newer question. An answer that
        // never reached speech still needs its text fallback: a delayed user
        // transcript can advance the generation after its delegation starts.
        if delivery.rendered_in_history
            || delivery.captioned
            || (delivery.state != PendingSpeechState::AwaitingTurn
                && delivery.input_generation != self.realtime_conversation.input_generation)
            || self.thread_id() != Some(delivery.thread_id)
        {
            return;
        }
        self.forget_realtime_turn_origin(&delivery.turn_id);
        self.handle_thread_item(
            delivery.item,
            delivery.turn_id,
            super::ThreadItemRenderSource::Live,
        );
    }

    fn restore_all_undelivered_realtime_speech(&mut self) {
        // Preserve parked recovery without undoing overflow eviction.
        if self.app_event_tx.voice_only.load(Ordering::Relaxed) {
            return;
        }
        while let Some(delivery) = self.realtime_conversation.pending_speech.pop_front() {
            self.restore_realtime_speech(delivery);
        }
    }

    pub(super) fn finish_realtime_turn(&mut self, turn_id: &str) {
        let mut waiting = Vec::new();
        let mut index = 0;
        while index < self.realtime_conversation.pending_speech.len() {
            if self.realtime_conversation.pending_speech[index].turn_id == turn_id
                && self.realtime_conversation.pending_speech[index].state
                    == PendingSpeechState::AwaitingTurn
            {
                if let Some(delivery) = self.realtime_conversation.pending_speech.remove(index) {
                    waiting.push(delivery);
                }
            } else {
                index += 1;
            }
        }
        self.forget_realtime_turn_origin(turn_id);
        for delivery in waiting {
            self.restore_realtime_speech(delivery);
        }
    }

    fn remove_waiting_realtime_speech(&mut self, turn_id: &str, item_id: &str) {
        self.realtime_conversation.pending_speech.retain(|pending| {
            pending.turn_id != turn_id
                || pending.state != PendingSpeechState::AwaitingTurn
                || !matches!(&pending.item, ThreadItemPayload::AgentMessage { id, .. } if id == item_id)
        });
    }

    fn forget_realtime_turn_origin(&mut self, turn_id: &str) {
        self.realtime_conversation.turn_origins.remove(turn_id);
        self.realtime_conversation
            .delegated_reasoning_turns
            .retain(|saved| saved != turn_id);
        self.realtime_conversation
            .agent_items
            .retain(|(item_turn_id, _), _| item_turn_id != turn_id);
    }

    pub(super) fn on_realtime_transcript_delta(&mut self, role: String, delta: String) {
        if role == "user" && !delta.trim().is_empty() {
            self.note_voice_input_started();
        }
        if self.realtime_conversation.dictation {
            return;
        }
        #[cfg(target_os = "macos")]
        if verbatim_speech::enabled() && role == "assistant" {
            return;
        }
        if self.realtime_conversation.phase == RealtimeConversationPhase::Inactive
            && !self.realtime_conversation.recover_late_transcripts
        {
            return;
        }
        let active = matches!(
            self.realtime_conversation.phase,
            RealtimeConversationPhase::Starting | RealtimeConversationPhase::Active
        );
        // A new spoken request supersedes local narration immediately, even
        // before the user finishes the utterance.
        #[cfg(target_os = "macos")]
        if active && role == "user" && !delta.trim().is_empty() {
            self.interrupt_current_verbatim_speech();
        }
        // Duplex transcript chunks can interleave. Display role changes are not input boundaries.
        if active
            && role == "user"
            && self
                .realtime_conversation
                .transcript_input_generation
                .is_none()
        {
            let interrupted = self.realtime_conversation.phase == RealtimeConversationPhase::Active
                && !self.realtime_conversation.microphone_muted
                && !delta.trim().is_empty()
                && (self.realtime_conversation.speaker_level > 0
                    || self
                        .realtime_conversation
                        .speaker_active_until
                        .is_some_and(|deadline| deadline > Instant::now()));
            self.realtime_conversation.input_generation = self
                .realtime_conversation
                .input_generation
                .wrapping_add(/*rhs*/ 1);
            self.realtime_conversation.transcript_input_generation =
                Some(self.realtime_conversation.input_generation);
            if interrupted && self.local_settings.tui.animations {
                self.realtime_conversation.interruption_acknowledged_until =
                    Some(Instant::now() + INTERRUPTION_ACKNOWLEDGMENT);
            }
            self.suppress_active_realtime_speaker();
        }
        if active
            && role == "assistant"
            && !delta.trim().is_empty()
            && self
                .realtime_conversation
                .assistant_transcript_generation
                .is_none()
        {
            self.realtime_conversation.assistant_transcript_generation =
                Some(self.realtime_conversation.input_generation);
            self.realtime_conversation
                .assistant_caption_started_after_speech_queue = self
                .realtime_conversation
                .pending_speech
                .iter()
                .any(|delivery| {
                    delivery.input_generation == self.realtime_conversation.input_generation
                        && delivery.state != PendingSpeechState::AwaitingTurn
                });
        }
        if active {
            self.resume_realtime_speaker_for(&role, &delta);
        }
        if active
            && role == "user"
            && self.realtime_conversation.transcript_input_generation
                == Some(self.realtime_conversation.input_generation)
        {
            self.realtime_conversation.latest_input_was_voice = true;
        }
        if self.realtime_conversation.transcript_role.as_deref() != Some(role.as_str()) {
            let previous = self.realtime_conversation.transcript_role.take();
            let previous_text = std::mem::take(&mut self.realtime_conversation.transcript);
            let saved = self.realtime_conversation.interleaved_transcript.take();
            let saved_cell = self
                .realtime_conversation
                .interleaved_transcript_cell
                .take();
            let previous_cell = self.realtime_conversation.live_transcript_cell.take();
            self.realtime_conversation.transcript = match saved {
                Some((saved_role, saved_text)) if saved_role == role => {
                    self.realtime_conversation.live_transcript_cell = saved_cell;
                    saved_text
                }
                _ => String::new(),
            };
            if let Some(previous_role) = previous {
                self.realtime_conversation.interleaved_transcript =
                    Some((previous_role, previous_text));
                self.realtime_conversation.interleaved_transcript_cell = previous_cell;
            }
            self.realtime_conversation.transcript_role = Some(role);
        }
        self.realtime_conversation.transcript.push_str(&delta);
        let mut discarded_prefix_bytes = 0;
        if self.realtime_conversation.transcript.len() > MAX_TRANSCRIPT_BYTES {
            let mut start = self.realtime_conversation.transcript.len() - MAX_TRANSCRIPT_BYTES;
            while !self
                .realtime_conversation
                .transcript
                .is_char_boundary(start)
            {
                start += 1;
            }
            self.realtime_conversation.transcript.drain(..start);
            discarded_prefix_bytes = start;
        }
        let role = self
            .realtime_conversation
            .transcript_role
            .as_deref()
            .unwrap_or("");
        // Keep recognition and interruption state current without echoing each partial utterance.
        // The final event commits the ordinary user history cell once.
        if role == "user" && !self.local_settings.tui.animations {
            if self
                .realtime_conversation
                .live_transcript_cell
                .take()
                .is_some()
            {
                self.bump_active_cell_revision();
                self.request_redraw();
            }
            return;
        }
        let previous = self
            .realtime_conversation
            .live_transcript_cell
            .as_deref()
            .and_then(|cell| cell.as_any().downcast_ref::<SplitFlapTranscriptCell>());
        let live_cell = SplitFlapTranscriptCell::new(
            |text| self.realtime_transcript_history_cell(role, text),
            role,
            &self.realtime_conversation.transcript,
            previous,
            discarded_prefix_bytes,
            MotionMode::from_animations_enabled(self.local_settings.tui.animations),
            self.frame_requester.clone(),
        );
        self.realtime_conversation.live_transcript_cell = Some(Box::new(live_cell));
        self.bump_active_cell_revision();
        self.request_redraw();
    }

    pub(super) fn on_realtime_transcript_done(&mut self, role: String, mut text: String) {
        if self.realtime_conversation.dictation {
            if role == "user" && self.finish_voice_input_segment(&text) {
                self.submit_completed_voice_input();
            }
            return;
        }
        #[cfg(target_os = "macos")]
        if verbatim_speech::enabled() && role == "assistant" {
            return;
        }
        if matches!(
            self.realtime_conversation.phase,
            RealtimeConversationPhase::Inactive | RealtimeConversationPhase::Stopping
        ) {
            if self.realtime_conversation.phase == RealtimeConversationPhase::Inactive
                && !self.realtime_conversation.recover_late_transcripts
            {
                return;
            }
            if self.realtime_conversation.transcript_role.as_deref() == Some(role.as_str()) {
                self.realtime_conversation.transcript_role = None;
                self.realtime_conversation.transcript.clear();
                self.realtime_conversation.live_transcript_cell = None;
                self.bump_active_cell_revision();
            } else if self
                .realtime_conversation
                .interleaved_transcript
                .as_ref()
                .is_some_and(|(saved_role, _)| saved_role == &role)
            {
                self.realtime_conversation.interleaved_transcript = None;
                self.realtime_conversation.interleaved_transcript_cell = None;
                self.bump_active_cell_revision();
            }
            if text.trim().is_empty() {
                if let Some(index) = self
                    .realtime_conversation
                    .accepted_transcripts
                    .iter()
                    .rposition(|record| record.role == role && !record.complete)
                {
                    self.realtime_conversation
                        .accepted_transcripts
                        .remove(index);
                }
                return;
            }
            if text.len() > MAX_TRANSCRIPT_BYTES {
                let mut end = MAX_TRANSCRIPT_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
            let display_text = if let Some(partial) = self
                .realtime_conversation
                .accepted_transcripts
                .iter_mut()
                .rev()
                .find(|record| record.role == role && !record.complete)
            {
                partial.text = text.clone();
                partial.complete = true;
                text.clone()
            } else {
                // A separate final can share a prefix with an earlier caption.
                // Show it in full rather than guessing it extends that caption.
                if self.realtime_conversation.accepted_transcripts.len()
                    >= MAX_REPLAY_TRANSCRIPT_CELLS
                {
                    self.realtime_conversation.accepted_transcripts.pop_front();
                }
                self.realtime_conversation.accepted_transcripts.push_back(
                    RealtimeTranscriptRecord {
                        role: role.clone(),
                        text: text.clone(),
                        complete: true,
                        before_turn_id: None,
                    },
                );
                text.clone()
            };
            if display_text.is_empty() {
                return;
            }
            if self.realtime_conversation.pending_history_cells.len() >= MAX_REPLAY_TRANSCRIPT_CELLS
            {
                self.realtime_conversation.pending_history_cells.pop_front();
            }
            let cell = self.realtime_transcript_history_cell(&role, &display_text);
            self.realtime_conversation
                .pending_history_cells
                .push_back(cell);
            self.bump_active_cell_revision();
            self.flush_realtime_transcript_history();
            return;
        }
        if !matches!(
            self.realtime_conversation.phase,
            RealtimeConversationPhase::Starting | RealtimeConversationPhase::Active
        ) {
            return;
        }
        let has_text = !text.trim().is_empty();
        // Some providers deliver a completed caption without partial deltas.
        #[cfg(target_os = "macos")]
        if role == "user" && has_text {
            self.interrupt_current_verbatim_speech();
        }
        if role == "assistant" && has_text {
            // appendSpeech's RPC acknowledgement only means the request was
            // queued. A subsequent assistant caption is the closest signal
            // available here that its answer reached the voice session. The
            // protocol does not identify which speech request produced it.
            // A done-only caption has no generation owner, so it cannot retire
            // a newer answer's fallback.
            if self
                .realtime_conversation
                .assistant_caption_started_after_speech_queue
                && let Some(caption_generation) =
                self.realtime_conversation.assistant_transcript_generation
                && let Some(delivery) =
                    self.realtime_conversation
                        .pending_speech
                        .iter_mut()
                        .find(|delivery| {
                            !delivery.captioned
                                && delivery.input_generation == caption_generation
                                && delivery.state != PendingSpeechState::AwaitingTurn
                                && matches!(&delivery.item, ThreadItemPayload::AgentMessage { text: answer, .. }
                                    if answer.trim().strip_prefix("[FINAL]").unwrap_or(answer.trim())
                                        .split_whitespace().eq(text.split_whitespace()))
                        })
            {
                delivery.captioned = true;
            }
            self.realtime_conversation
                .pending_speech
                .retain(|delivery| {
                    !delivery.captioned || matches!(delivery.state, PendingSpeechState::Queued(_))
                });
        }
        if has_text
            && self
                .realtime_conversation
                .transcript_input_generation
                .is_none()
        {
            self.resume_realtime_speaker_for(&role, &text);
        }
        // Check ownership before retiring the old output: its final chunk must not unmute it.
        if role == "assistant" {
            self.realtime_conversation.assistant_transcript_generation = None;
            self.realtime_conversation
                .assistant_caption_started_after_speech_queue = false;
        }
        let voice_input_fingerprint = (role == "user").then(|| realtime_input_fingerprint(&text));
        if role == "user" {
            match self
                .realtime_conversation
                .transcript_input_generation
                .take()
            {
                Some(generation) => {
                    if generation == self.realtime_conversation.input_generation {
                        self.realtime_conversation.latest_input_was_voice = has_text;
                        if !has_text {
                            self.release_realtime_speaker();
                        }
                    }
                }
                None => {
                    let old_superseded_transcript =
                        !self.realtime_conversation.latest_input_was_voice
                            && self
                                .realtime_conversation
                                .latest_voice_input_fingerprint
                                .is_some_and(|latest| Some(latest) == voice_input_fingerprint);
                    if old_superseded_transcript || !has_text {
                        self.realtime_conversation.voice_segment_pending = false;
                        self.cancel_pending_voice_submit();
                        return;
                    }
                    self.realtime_conversation.input_generation = self
                        .realtime_conversation
                        .input_generation
                        .wrapping_add(/*rhs*/ 1);
                    self.realtime_conversation.latest_input_was_voice = true;
                    self.suppress_active_realtime_speaker();
                }
            }
        }
        if self.realtime_conversation.transcript_role.as_deref() == Some(role.as_str()) {
            self.realtime_conversation.transcript.clear();
            self.realtime_conversation.transcript_role = None;
            self.realtime_conversation.live_transcript_cell = None;
            self.bump_active_cell_revision();
        } else if self
            .realtime_conversation
            .interleaved_transcript
            .as_ref()
            .is_some_and(|(saved_role, _)| saved_role == &role)
        {
            self.realtime_conversation.interleaved_transcript = None;
            self.realtime_conversation.interleaved_transcript_cell = None;
            self.bump_active_cell_revision();
        }
        if text.len() > MAX_TRANSCRIPT_BYTES {
            let mut end = MAX_TRANSCRIPT_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        if role == "user" {
            self.realtime_conversation.latest_voice_input_fingerprint = voice_input_fingerprint;
        }
        if !text.trim().is_empty() {
            while self.realtime_conversation.accepted_transcripts.len()
                >= MAX_PENDING_TRANSCRIPT_CELLS
            {
                self.realtime_conversation.accepted_transcripts.pop_front();
            }
            self.realtime_conversation
                .accepted_transcripts
                .push_back(RealtimeTranscriptRecord {
                    role: role.clone(),
                    text: text.clone(),
                    complete: true,
                    before_turn_id: None,
                });
            while self.realtime_conversation.pending_history_cells.len()
                >= MAX_PENDING_TRANSCRIPT_CELLS
            {
                self.realtime_conversation.pending_history_cells.pop_front();
                tracing::warn!("dropping the oldest deferred voice transcript");
            }
            let cell = self.realtime_transcript_history_cell(&role, &text);
            self.realtime_conversation
                .pending_history_cells
                .push_back(cell);
            self.bump_active_cell_revision();
            self.flush_realtime_transcript_history();
        }
        if role == "user" && self.finish_voice_input_segment(&text) {
            self.submit_completed_voice_input();
        }
    }

    fn finish_realtime_partial_transcripts(&mut self) {
        // These partials are recovered for display after transport closure.
        self.cancel_pending_voice_submit();
        if let Some((role, text)) = self.realtime_conversation.interleaved_transcript.take() {
            self.realtime_conversation.interleaved_transcript_cell = None;
            self.on_realtime_transcript_done(role, text);
        }
        if let Some(role) = self.realtime_conversation.transcript_role.clone() {
            let text = std::mem::take(&mut self.realtime_conversation.transcript);
            self.on_realtime_transcript_done(role, text);
        }
    }

    fn realtime_transcript_history_cell(&self, role: &str, text: &str) -> Box<dyn HistoryCell> {
        if role == "user" {
            Box::new(history_cell::new_spoken_user_prompt(text.to_string()))
        } else {
            Box::new(history_cell::AgentMarkdownCell::new_spoken(
                text.to_string(),
                &self.config.cwd,
            ))
        }
    }

    pub(super) fn flush_realtime_transcript_history(&mut self) {
        if self.stream_controller.is_some()
            || self.plan_stream_controller.is_some()
            || self.pending_stream_consolidations > 0
        {
            return;
        }
        if !self.realtime_conversation.pending_history_cells.is_empty() {
            self.app_event_tx
                .send(AppEvent::CommitRealtimeTranscriptHistory);
            self.request_redraw();
        }
    }

    pub(crate) fn take_realtime_transcript_history(&mut self) -> Vec<Box<dyn HistoryCell>> {
        if self.stream_controller.is_some()
            || self.plan_stream_controller.is_some()
            || self.pending_stream_consolidations > 0
        {
            return Vec::new();
        }
        let mut cells = Vec::new();
        while let Some(cell) = self.realtime_conversation.pending_history_cells.pop_front() {
            if let Some(active) = self.take_history_insertion_prefix(cell.as_ref()) {
                cells.push(active);
            }
            cells.push(cell);
        }
        if !cells.is_empty() {
            self.bump_active_cell_revision();
        }
        cells
    }

    pub(super) fn realtime_retry_cleanup_pending(&self) -> bool {
        matches!(
            self.realtime_conversation.startup_retry,
            StartupRetry::WaitingForStop | StartupRetry::RenewingConnection
        )
    }

    pub(crate) fn observe_realtime_terminal(&mut self, notification: &ServerNotification) {
        if self.realtime_conversation.phase != RealtimeConversationPhase::Active
            || self.realtime_conversation.end != RealtimeEnd::Pending
        {
            return;
        }
        let cause = match notification {
            ServerNotification::ThreadRealtimeError(_) => Some(RealtimeFailureCause::Backend),
            ServerNotification::ThreadRealtimeClosed(close) => {
                RealtimeFailureCause::from_close(close.reason.as_deref())
            }
            _ => return,
        };
        if !self.accept_pending_system_sleep() {
            self.realtime_conversation.end = RealtimeEnd::Backend;
            self.capture_realtime_session_duration();
            if let Some(cause) = cause {
                self.record_realtime_failure(cause);
            }
        }
    }

    pub(crate) fn on_realtime_error(&mut self, message: String, cause: RealtimeFailureCause) {
        if self.realtime_conversation.phase == RealtimeConversationPhase::Inactive {
            return;
        }
        if self.accept_pending_system_sleep() {
            if self.realtime_conversation.phase == RealtimeConversationPhase::Active {
                self.stop_realtime_conversation();
            } else if cause == RealtimeFailureCause::Backend
                && self.realtime_conversation.stop_submitted
            {
                self.on_realtime_stop_request_error(message);
            }
            return;
        }
        // A failed websocket handshake never attached. Core reports the start
        // error without a close, so waiting for a stop can strand the draft.
        if self.realtime_conversation.phase == RealtimeConversationPhase::Starting
            && self.realtime_conversation.dictation
            && !self.realtime_conversation.backend_started
            && !self.realtime_conversation.is_cloud_call
            && cause == RealtimeFailureCause::Backend
            && message.contains("failed to connect realtime websocket:")
            && recoverable_dictation_error(&message)
        {
            if self.realtime_conversation.startup_retry == StartupRetry::Available {
                self.on_realtime_conversation_closed(Some("transport_closed".into()));
            } else {
                self.record_realtime_failure(cause);
                self.reset_realtime_conversation();
                self.add_realtime_error(message);
            }
            return;
        }
        if self.realtime_conversation.phase == RealtimeConversationPhase::Active
            && self.realtime_conversation.dictation
            && cause == RealtimeFailureCause::Backend
            && recoverable_dictation_error(&message)
            && let Some(thread_id) = self.realtime_conversation.thread_id
        {
            self.finish_realtime_partial_transcripts();
            if let Some(handle) = self.realtime_conversation.handle.take() {
                handle.close();
            }
            self.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
            self.realtime_conversation.startup_retry = StartupRetry::RenewingConnection;
            self.bottom_pane.set_voice_strip(None);
            if self.submit_op(AppCommand::RealtimeConversationStop { thread_id }) {
                self.request_redraw();
                return;
            }
            self.reset_realtime_conversation();
            self.add_realtime_error(message);
            return;
        }
        if self.realtime_conversation.startup_retry == StartupRetry::RenewingConnection
            && cause == RealtimeFailureCause::Backend
            && recoverable_dictation_error(&message)
        {
            return;
        }
        if self.realtime_conversation.phase != RealtimeConversationPhase::Stopping
            || self.realtime_retry_cleanup_pending()
        {
            self.record_realtime_failure(cause);
        }
        self.stop_realtime_conversation();
        self.add_realtime_error(message);
    }

    pub(super) fn on_realtime_conversation_closed(&mut self, reason: Option<String>) {
        self.stop_if_session_locked();
        if self.realtime_conversation.phase == RealtimeConversationPhase::Inactive {
            if self.realtime_conversation.recover_late_transcripts {
                self.finish_realtime_partial_transcripts();
                self.realtime_conversation.recover_late_transcripts = false;
            }
            return;
        }
        // A shared daemon can deliver a previous terminal's stop after our provider answer.
        // Cloud scopes the close to this call and can cancel it before Started.
        if !self.realtime_conversation.is_cloud_call
            && reason.as_deref() == Some("requested")
            && self.realtime_conversation.phase == RealtimeConversationPhase::Starting
            && !self.realtime_conversation.backend_started
        {
            return;
        }
        let system_sleep = self.accept_pending_system_sleep();
        if system_sleep
            && reason.as_deref() == Some("transport_closed")
            && self.realtime_conversation.phase == RealtimeConversationPhase::Active
        {
            // A V3 transport can detach without closing the logical session.
            self.stop_realtime_conversation();
            if self.realtime_conversation.phase != RealtimeConversationPhase::Stopping {
                return;
            }
        }
        let renew_dictation = !system_sleep
            && (self.realtime_conversation.startup_retry == StartupRetry::RenewingConnection
                || (self.realtime_conversation.phase == RealtimeConversationPhase::Active
                    && self.realtime_conversation.dictation
                    && reason.as_deref() == Some("transport_closed")));
        let retry_after_stop =
            self.realtime_conversation.startup_retry == StartupRetry::WaitingForStop;
        let retry_after_early_close = self.realtime_conversation.phase
            == RealtimeConversationPhase::Starting
            && self.realtime_conversation.startup_retry == StartupRetry::Available
            && reason.as_deref() == Some("transport_closed");
        let stopping = self.realtime_conversation.phase == RealtimeConversationPhase::Stopping;
        let is_cloud_call = self.realtime_conversation.is_cloud_call;
        let cloud_stop = stopping && is_cloud_call;
        // Cloud emits one terminal notification. Accept its actual reason so a failed
        // stop exchange records the transport failure rather than a successful hangup.
        // Local V2 dictation has no detached logical session. When the socket
        // dies first, Core can emit only "error" or "transport_closed". Wait
        // for the pending stop RPC too, so it cannot close a fresh attempt.
        let dictation_ended = stopping
            && !cloud_stop
            && !system_sleep
            && self.realtime_conversation.dictation
            && matches!(reason.as_deref(), Some("error" | "transport_closed"));
        if dictation_ended && !self.realtime_conversation.stop_submitted {
            self.realtime_conversation.dictation_close_before_stop_ack = reason;
            return;
        }
        if stopping && !cloud_stop && !dictation_ended && reason.as_deref() != Some("requested") {
            if !system_sleep {
                return;
            }
            if !matches!(
                reason.as_deref(),
                Some("error" | "history_recovery_required")
            ) && self.realtime_conversation.sleep_stop != SleepStop::Rejected
            {
                self.realtime_conversation.sleep_stop = SleepStop::TransportClosed;
                return;
            }
        }
        // A transport close may arrive without final transcript events. Recover
        // answers before flushing partial captions, which do not prove delivery.
        self.restore_all_undelivered_realtime_speech();
        self.finish_realtime_partial_transcripts();
        let muted = self.realtime_conversation.microphone_muted;
        let thread_id = self.realtime_conversation.thread_id;
        let retry_thread_id = if retry_after_stop || retry_after_early_close || renew_dictation {
            thread_id.filter(|id| Some(*id) == self.thread_id())
        } else {
            None
        };
        if !system_sleep {
            self.realtime_conversation.end = RealtimeEnd::Backend;
            if retry_thread_id.is_none()
                && let Some(cause) = RealtimeFailureCause::from_close(reason.as_deref())
            {
                self.record_realtime_failure(cause);
            }
        }
        let call = self.realtime_conversation.call.take();
        let session_lock =
            retry_thread_id.and_then(|_| self.realtime_conversation.session_lock.take());
        self.reset_realtime_connection(renew_dictation && retry_thread_id.is_some());
        // Keep a final Cloud caption that was already queued before we stopped.
        self.realtime_conversation.recover_late_transcripts = cloud_stop;
        if let Some(thread_id) = retry_thread_id {
            self.realtime_conversation.call = call;
            self.realtime_conversation.session_lock = session_lock;
            // The old backend is closed. A late peer result belongs to its attempt ID.
            self.realtime_conversation.startup_retry = if renew_dictation {
                StartupRetry::Available
            } else {
                StartupRetry::Used
            };
            self.realtime_conversation.microphone_muted = muted;
            if retry_after_early_close {
                self.add_info_message(
                    "Voice connection closed during startup. Retrying once.".into(),
                    /*hint*/ None,
                );
            }
            self.start_realtime_conversation(
                thread_id,
                is_cloud_call,
                self.realtime_conversation.dictation,
            );
            return;
        }
        if !system_sleep
            && let Some(reason) = reason
            && reason != "error"
            && reason != "requested"
        {
            let message = format!("Voice conversation ended: {reason}");
            if self.app_event_tx.voice_only.load(Ordering::Relaxed) {
                self.add_realtime_error(message);
            } else {
                self.add_info_message(message, /*hint*/ None);
            }
        }
        self.request_redraw();
    }

    fn capture_realtime_session_duration(&mut self) {
        if self.realtime_conversation.finished_duration.is_none()
            && let Some(active_since) = self.realtime_conversation.active_since.take()
        {
            self.realtime_conversation.finished_duration = Some(active_since.elapsed());
        }
    }

    pub(super) fn accept_pending_system_sleep(&mut self) -> bool {
        let session = &mut self.realtime_conversation;
        if session.end == RealtimeEnd::Pending
            && session.phase == RealtimeConversationPhase::Active
            && !session.failure_recorded
            && let Some(start) = session.active_since
            && let Some(sleep) = self.app_event_tx.system_sleep.observed_at()
            && let Some(duration) = sleep.checked_duration_since(start)
        {
            session.end = RealtimeEnd::SystemSleep;
            session.active_since = None;
            session.finished_duration = Some(duration);
            // A backend close may arrive only after resume. Record the terminal
            // outcome once, before acknowledging cleanup to the sleep observer.
            self.finish_realtime_session_metrics();
            return true;
        }
        session.end == RealtimeEnd::SystemSleep
    }

    pub(crate) fn on_realtime_stop_request_error(&mut self, message: String) {
        if self.accept_pending_system_sleep() {
            #[cfg(target_os = "linux")]
            self.realtime_conversation.sleep_session.take();
            if self.realtime_conversation.sleep_stop == SleepStop::TransportClosed {
                self.reset_realtime_conversation();
            } else {
                self.realtime_conversation.sleep_stop = SleepStop::Rejected;
            }
            return;
        }
        self.reset_realtime_conversation();
        self.add_realtime_error(message);
    }

    pub(crate) fn waiting_for_sleep_stop(&self) -> bool {
        self.realtime_conversation.phase == RealtimeConversationPhase::Stopping
            && self.realtime_conversation.end == RealtimeEnd::SystemSleep
    }

    pub(crate) fn on_realtime_sleep_stop_timeout(&mut self, attempt_id: u64) {
        if self.realtime_conversation.attempt_id == attempt_id && self.waiting_for_sleep_stop() {
            self.reset_realtime_conversation();
            self.request_redraw();
        }
    }

    pub(crate) fn on_system_sleep(&mut self) {
        if self.realtime_conversation.phase == RealtimeConversationPhase::Active
            && self.accept_pending_system_sleep()
        {
            self.stop_realtime_conversation();
        }
    }

    fn finish_realtime_session_metrics(&mut self) {
        self.capture_realtime_session_duration();
        if let Some(duration) = self.realtime_conversation.finished_duration.take() {
            let outcome = if self.realtime_conversation.failure_recorded {
                "failure"
            } else {
                "success"
            };
            self.session_telemetry
                .counter("codex.voice.session.ended", /*inc*/ 1, &[]);
            let attributes: &[(&str, &str)] =
                if self.realtime_conversation.end == RealtimeEnd::SystemSleep {
                    &[("outcome", outcome), ("end_reason", "system_sleep")]
                } else {
                    &[("outcome", outcome)]
                };
            self.session_telemetry.record_duration(
                "codex.voice.session.duration",
                duration,
                attributes,
            );
        }
    }

    pub(crate) fn reset_realtime_conversation(&mut self) -> Option<ThreadId> {
        self.reset_realtime_connection(false)
    }

    fn reset_realtime_connection(&mut self, keep_narration: bool) -> Option<ThreadId> {
        #[cfg(not(target_os = "macos"))]
        let _ = keep_narration;
        #[cfg(target_os = "macos")]
        if !keep_narration {
            self.cancel_verbatim_speech();
        }
        self.accept_pending_system_sleep();
        if self.realtime_conversation_is_running() {
            self.app_event_tx
                .send(AppEvent::RealtimeConversationStateChanged);
        }
        self.finish_realtime_session_metrics();
        let should_refresh_terminal_title = self.realtime_conversation.phase
            != RealtimeConversationPhase::Inactive
            && self.last_terminal_title.is_some();
        self.restore_all_undelivered_realtime_speech();
        // Delegated final answers now enter ordinary Markdown history at item
        // completion. Keep their completion identity when voice closes: clearing
        // it would cause TurnCompleted to insert the same answer a second time.
        // The helper may already have exited while app-server still owns the
        // voice session. An acknowledged backend start still needs a stop RPC.
        let backend_thread_id = if (self.realtime_conversation.handle.is_some()
            && self.realtime_conversation.startup_abort.is_none())
            || self.realtime_conversation.cloud_attachment.is_some()
            || self.realtime_conversation.backend_started
        {
            self.realtime_conversation.thread_id
        } else {
            None
        };
        if let Some(abort) = self.realtime_conversation.cloud_attachment.take() {
            abort.abort();
        }
        if let Some(abort) = self.realtime_conversation.startup_abort.take() {
            abort.abort();
        }
        if let Some(handle) = self.realtime_conversation.handle.take() {
            handle.close();
        }
        // Direct resets (for example, switching to a resumed thread) do not
        // pass through the normal stop/close transcript flush.
        let partials = [
            self.realtime_conversation.interleaved_transcript.take(),
            self.realtime_conversation
                .transcript_role
                .take()
                .map(|role| {
                    (
                        role,
                        std::mem::take(&mut self.realtime_conversation.transcript),
                    )
                }),
        ];
        for (role, text) in partials.into_iter().flatten() {
            if text.trim().is_empty() {
                continue;
            }
            if self.realtime_conversation.accepted_transcripts.len() >= MAX_REPLAY_TRANSCRIPT_CELLS
            {
                self.realtime_conversation.accepted_transcripts.pop_front();
            }
            if self.realtime_conversation.pending_history_cells.len() >= MAX_REPLAY_TRANSCRIPT_CELLS
            {
                self.realtime_conversation.pending_history_cells.pop_front();
            }
            let cell = self.realtime_transcript_history_cell(&role, &text);
            self.realtime_conversation
                .pending_history_cells
                .push_back(cell);
            self.bump_active_cell_revision();
            self.realtime_conversation
                .accepted_transcripts
                .push_back(RealtimeTranscriptRecord {
                    role,
                    text,
                    complete: true,
                    before_turn_id: None,
                });
        }
        let pending_history_cells =
            std::mem::take(&mut self.realtime_conversation.pending_history_cells);
        let accepted_transcripts =
            std::mem::take(&mut self.realtime_conversation.accepted_transcripts);
        let delegated_reasoning_turns =
            std::mem::take(&mut self.realtime_conversation.delegated_reasoning_turns);
        let had_live_transcript = self
            .realtime_conversation
            .live_transcript_cells()
            .next()
            .is_some();
        let mut next = RealtimeConversationUiState {
            attempt_id: self.realtime_conversation.attempt_id,
            dictation: self.realtime_conversation.dictation,
            // Keep parked speech tied to its input until it is taken for replay.
            input_generation: self.realtime_conversation.input_generation,
            pending_speech: std::mem::take(&mut self.realtime_conversation.pending_speech),
            pending_history_cells,
            accepted_transcripts,
            delegated_reasoning_turns,
            ..RealtimeConversationUiState::default()
        };
        #[cfg(target_os = "macos")]
        if keep_narration {
            std::mem::swap(
                &mut next.verbatim_speech_task,
                &mut self.realtime_conversation.verbatim_speech_task,
            );
            std::mem::swap(
                &mut next.retiring_speech_task,
                &mut self.realtime_conversation.retiring_speech_task,
            );
            std::mem::swap(
                &mut next.verbatim_speech_sender,
                &mut self.realtime_conversation.verbatim_speech_sender,
            );
            std::mem::swap(
                &mut next.spoken_line_progress,
                &mut self.realtime_conversation.spoken_line_progress,
            );
            std::mem::swap(
                &mut next.verbatim_speech_control,
                &mut self.realtime_conversation.verbatim_speech_control,
            );
            std::mem::swap(
                &mut next.narrated_agent_items,
                &mut self.realtime_conversation.narrated_agent_items,
            );
        }
        self.realtime_conversation = next;
        if had_live_transcript {
            self.bump_active_cell_revision();
        }
        self.bottom_pane.set_voice_strip(/*state*/ None);
        self.flush_realtime_transcript_history();
        if should_refresh_terminal_title {
            self.refresh_terminal_title();
        }
        backend_thread_id
    }
}
