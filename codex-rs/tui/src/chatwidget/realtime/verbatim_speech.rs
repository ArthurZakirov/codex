//! Opt-in local TTS for all visible backend assistant messages on macOS.
//! The realtime model still handles listening and delegation, but never rewrites speech.

use super::*;
use crate::transcript_view::SpokenLine;
use crate::tui::FrameRequester;
use base64::Engine as _;
use std::process::Stdio;
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use objc2_app_kit::NSSpeechBoundary;
#[allow(deprecated)]
use objc2_app_kit::NSSpeechSynthesizer;
use objc2_foundation::NSString;
use pulldown_cmark::Event;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

static MUTED: AtomicBool = AtomicBool::new(false);
pub(crate) struct ReadingControls {
    pub(crate) navigation: bool,
    pub(crate) paragraph_color: (u8, u8, u8),
    pub(crate) paragraph_opacity: f32,
    skip: Option<crate::key_hint::KeyBinding>,
    mute: Option<crate::key_hint::KeyBinding>,
    previous: Option<crate::key_hint::KeyBinding>,
    next: Option<crate::key_hint::KeyBinding>,
}

pub(crate) fn reading_controls() -> &'static ReadingControls {
    static CONTROLS: std::sync::OnceLock<ReadingControls> = std::sync::OnceLock::new();
    CONTROLS.get_or_init(|| {
        let settings = voice_config_path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|v| serde_json::from_slice::<serde_json::Value>(&v).ok())
            .unwrap_or_default();
        let binding = |name: &str, default: &str| {
            let key = match settings.get(name) {
                Some(value) => value.as_str()?,
                None => default,
            };
            let binding = crate::keymap::parse_keybinding(key)?;
            let (code, mods) = binding.parts();
            (matches!(code, crossterm::event::KeyCode::F(_)) || !mods.is_empty()).then_some(binding)
        };
        let rgb = settings["paragraph_highlight_color"]
            .as_str()
            .and_then(|color| color.strip_prefix('#'))
            .filter(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .map(|rgb| ((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
            .unwrap_or(crate::style::UI_ACCENT);
        ReadingControls {
            paragraph_color: rgb,
            paragraph_opacity: settings["paragraph_highlight_opacity_percent"]
                .as_f64()
                .unwrap_or(10.0)
                .clamp(0.0, 100.0) as f32
                / 100.0,
            navigation: settings["paragraph_navigation"].as_bool().unwrap_or(false),
            skip: binding("skip_message_shortcut", "alt-shift-n"),
            mute: binding("mute_shortcut", "alt-shift-m"),
            previous: binding("previous_paragraph_shortcut", "shift-up"),
            next: binding("next_paragraph_shortcut", "shift-down"),
        }
    })
}

impl ChatWidget {
    pub(crate) fn narration_muted(&self) -> bool {
        MUTED.load(Ordering::Acquire)
    }

    pub(crate) fn handle_reading_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        if !enabled() {
            return false;
        }
        let controls = reading_controls();
        let pressed =
            |binding: Option<crate::key_hint::KeyBinding>| binding.is_some_and(|b| b.is_press(key));
        if pressed(controls.skip) && self.realtime_verbatim_speech_active() {
            self.interrupt_current_verbatim_speech();
            return true;
        }
        if pressed(controls.mute) {
            let was_muted = MUTED.fetch_xor(true, Ordering::AcqRel);
            self.refresh_status_line();
            self.request_redraw();
            self.add_info_message(
                if was_muted {
                    "Voice narration audible."
                } else {
                    "Voice narration muted. Word highlighting is active."
                }
                .into(),
                None,
            );
            return true;
        }
        let back = pressed(controls.previous);
        if controls.navigation
            && (back || pressed(controls.next))
            && let Some(line) = self.spoken_line_highlight()
        {
            if let Some(start) = adjacent_paragraph(&line.spoken, line.utf16_start, back)
                && let Err(error) = self.replace_narration(
                    &line.markdown,
                    line.spoken.to_string(),
                    start,
                    line.cell_id,
                )
            {
                self.add_error_message(format!("Unable to read paragraph: {error}"));
            }
            return true;
        }
        false
    }
}

fn adjacent_paragraph(spoken: &str, current_utf16: usize, back: bool) -> Option<usize> {
    let mut byte = 0;
    let mut utf16 = 0;
    let mut previous = None;
    let mut current = None;
    for line in spoken.split_inclusive('\n') {
        if !line.trim_end_matches('\n').is_empty() {
            if utf16 > current_utf16 {
                return if back { previous } else { Some(byte) };
            }
            previous = current;
            current = Some(byte);
        }
        byte += line.len();
        utf16 += line.encode_utf16().count();
    }
    if back { previous } else { None }
}

const MAX_NARRATED_ITEM_IDS: usize = 256;

/// Controls the native speech synthesizer, including cancellation of a
/// paused utterance. Queued speech does not intercept Space until it begins.
pub(super) struct SpeechPlaybackControl {
    paused: tokio::sync::watch::Sender<bool>,
    active: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    interruption_generation: Arc<AtomicU64>,
}

impl SpeechPlaybackControl {
    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn set_paused(&self, paused: bool) -> bool {
        if !self.is_active() {
            return false;
        }
        self.paused.send_if_modified(|current| {
            if *current == paused {
                return false;
            }
            *current = paused;
            true
        })
    }

    fn interrupt_current(&self) {
        if self.is_active() {
            self.interruption_generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn speech_should_stop(
    cancelled: &AtomicBool,
    interruption_generation: &AtomicU64,
    utterance_generation: u64,
) -> bool {
    cancelled.load(Ordering::Acquire)
        || interruption_generation.load(Ordering::Acquire) != utterance_generation
}

pub(super) struct SpeechQueueItem {
    start: usize,
    cell_id: Option<usize>,
    markdown: String,
    spoken: String,
    replay: bool,
}

/// Run a real input handler with one active utterance and two queued messages.
/// Keep the receiver here so the fixture never starts the native synthesizer.
#[cfg(test)]
pub(super) fn assert_current_narration_interrupted(
    chat: &mut ChatWidget,
    input: impl FnOnce(&mut ChatWidget),
) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let (paused, _pause_receiver) = tokio::sync::watch::channel(false);
    let cancelled = Arc::new(AtomicBool::new(false));
    let generation = Arc::new(AtomicU64::new(0));
    chat.realtime_conversation.verbatim_speech_control = Some(SpeechPlaybackControl {
        paused,
        active: Arc::new(AtomicBool::new(true)),
        cancelled: Arc::clone(&cancelled),
        interruption_generation: Arc::clone(&generation),
    });
    chat.realtime_conversation.verbatim_speech_sender = Some(sender);
    chat.play_verbatim_speech("Commentary").unwrap();
    chat.play_verbatim_speech("Final answer").unwrap();

    input(chat);

    assert!(speech_should_stop(&cancelled, &generation, 0));
    assert!(!cancelled.load(Ordering::Acquire));
    assert!(!receiver.is_closed());
    assert_eq!(receiver.try_recv().unwrap().spoken, "Commentary");
    assert_eq!(receiver.try_recv().unwrap().spoken, "Final answer");
    assert!(receiver.try_recv().is_err());
}

struct SpokenHighlightGuard {
    position: Arc<Mutex<Option<SpokenLine>>>,
    frames: FrameRequester,
}

impl Drop for SpokenHighlightGuard {
    fn drop(&mut self) {
        *self.position.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.frames.schedule_frame();
    }
}

fn speech_helper_path() -> Option<std::path::PathBuf> {
    if let Some(override_path) = std::env::var_os("CODEX_VOICE_SPEECH_HELPER") {
        let path = std::path::PathBuf::from(override_path);
        return path.is_file().then_some(path);
    }
    let path = codex_install_context::CodexPackageLayout::for_running_voice()?
        .package_dir
        .as_path()
        .join("codex-resources/voice/bin/codex-voice-speech-helper");
    path.is_file().then_some(path)
}

/// The Swift worker reports word positions from AppKit, bridging a missing adjacent
/// word within a phrase using the active speaking rate.
async fn speak_with_word_positions(
    item: SpeechQueueItem,
    mut pause_rx: tokio::sync::watch::Receiver<bool>,
    active: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    interruption_generation: Arc<AtomicU64>,
    position: Arc<Mutex<Option<SpokenLine>>>,
    frames: FrameRequester,
    helper: std::path::PathBuf,
) -> std::io::Result<()> {
    let generation = interruption_generation.load(Ordering::Acquire);
    if speech_should_stop(&cancelled, &interruption_generation, generation) {
        return Ok(());
    }
    let _highlight_guard = SpokenHighlightGuard {
        position: Arc::clone(&position),
        frames: frames.clone(),
    };
    let voice = choose_speech_voice(detect_speech_language(&item.spoken)).unwrap_or_default();
    let mut child = tokio::process::Command::new(helper)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let result = async {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("speech helper stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("speech helper stdout unavailable"))?;
    let mut words = BufReader::new(stdout).lines();
    let markdown_source: Arc<str> = Arc::from(item.markdown.as_str());
    let utf16_base = item.spoken[..item.start].encode_utf16().count();
    let spoken_source: Arc<str> = Arc::from(item.spoken.as_str());
    let payload = base64::engine::general_purpose::STANDARD.encode(item.spoken.as_bytes());
    // The native helper (used for highlighting) must honor the same per-utterance
    // configuration as the in-process synthesizer fallback.
    let rate = configured_speech_rate_multiplier();
    let mut muted = MUTED.load(Ordering::Acquire);
    if muted { stdin.write_all(b"MUTE\n").await?; }
    stdin
        .write_all(format!("SPEAK\t{payload}\t{voice}\t{rate}\t{utf16_base}\n").as_bytes())
        .await?;
    stdin.flush().await?;
    active.store(true, Ordering::Release);
    let _active_guard = ActiveSpeechGuard(active);
    let mut paused = false;
    loop {
        tokio::select! {
            line = words.next_line() => {
                let line = match line? {
                    Some(line) => line,
                    None => break Err(std::io::Error::other("speech helper closed without completion")),
                };
                if let Some(position_text) = line.strip_prefix("WORD\t") {
                    let mut parts = position_text.split('\t');
                    if let (Some(start), Some(len)) = (parts.next(), parts.next())
                        && let (Ok(utf16_start), Ok(utf16_len)) =
                            (start.parse::<usize>(), len.parse::<usize>())
                        && parts.next().is_none()
                    {
                        *position.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(SpokenLine {
                                markdown: Arc::clone(&markdown_source),
                                replay: item.replay,
                                spoken: Arc::clone(&spoken_source),
                                cell_id: item.cell_id,
                                utf16_start,
                                utf16_len,
                            });
                        frames.schedule_frame();
                    }
                } else if line == "DONE\ttrue" {
                    break Ok(());
                } else if let Some(warning) = line.strip_prefix("WARN\t") {
                    tracing::warn!("macOS word-position speech helper: {warning}");
                } else if let Some(error) = line.strip_prefix("ERROR\t") {
                    break Err(std::io::Error::other(error.to_string()));
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(20)) => {
                if speech_should_stop(&cancelled, &interruption_generation, generation) {
                    let _ = stdin.write_all(b"STOP\n").await;
                    break Ok(());
                }
                let next_mute = MUTED.load(Ordering::Acquire);
                if next_mute != muted {
                    stdin.write_all(if next_mute { b"MUTE\n" } else { b"UNMUTE\n" }).await?;
                    stdin.flush().await?;
                    muted = next_mute;
                }
                let requested_pause = *pause_rx.borrow_and_update();
                if paused != requested_pause {
                    stdin.write_all(if requested_pause { b"PAUSE\n" } else { b"RESUME\n" }).await?;
                    stdin.flush().await?;
                    paused = requested_pause;
                }
            }
        }
    }
    }
    .await;
    // Retain the audio lease through child exit, even after a broken pipe.
    if result.is_err() {
        let _ = child.start_kill();
    }
    if tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .is_err()
    {
        child.kill().await?;
    }
    result
}

struct ActiveSpeechGuard(Arc<AtomicBool>);

impl Drop for ActiveSpeechGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) fn enabled() -> bool {
    std::env::var("CODEX_REALTIME_VERBATIM_SPEECH").is_ok_and(|value| value == "1")
}

/// Read one nonblank line backward, retaining the byte offset in the original
/// Markdown. This recognizes the presentation-only footer without rewriting
/// the message that the TUI displays and exposes for copy/paste.
fn previous_nonblank_line<'a>(markdown: &'a str, cursor: &mut usize) -> Option<(usize, &'a str)> {
    while *cursor > 0 {
        let mut end = *cursor;
        if markdown.as_bytes()[end - 1] == b'\n' {
            end -= 1;
        }
        let start = markdown[..end].rfind('\n').map_or(0, |pos| pos + 1);
        *cursor = start;
        let line = markdown[start..end].trim();
        if !line.is_empty() {
            return Some((start, line));
        }
    }
    None
}

/// Recognize only the canonical *terminal* checkout review presentation.
/// In particular, body code examples, paths and branch names still speak.
fn trailing_checkout_footer_start(markdown: &str) -> Option<usize> {
    let mut cursor = markdown.len();
    let (link_start, branch_line) = previous_nonblank_line(markdown, &mut cursor)?;
    let link = branch_line.strip_prefix("- ").unwrap_or(branch_line);
    if let Some((branch, path)) = link
        .strip_prefix('[')
        .and_then(|line| line.strip_suffix(">)"))
        .and_then(|line| line.split_once("](<"))
        && !branch.is_empty()
        && !branch.contains(char::is_whitespace)
        && path.starts_with('/')
        && path.contains(".worktrees/")
    {
        return Some(link_start);
    }
    let branch = ["**Branch:**", "**Branch**:", "**Zweig:**", "**Zweig**:"]
        .into_iter()
        .find_map(|label| branch_line.strip_prefix(label))?
        .trim();
    let branch = branch.strip_prefix('`')?.strip_suffix('`')?;
    if branch.is_empty() || branch.contains('`') {
        return None;
    }

    let (_, closing_fence) = previous_nonblank_line(markdown, &mut cursor)?;
    if closing_fence != "```" {
        return None;
    }
    let (_, checkout_path) = previous_nonblank_line(markdown, &mut cursor)?;
    if !checkout_path.starts_with('/') || checkout_path.len() == 1 {
        return None;
    }
    let (fence_start, opening_fence) = previous_nonblank_line(markdown, &mut cursor)?;
    if opening_fence != "```bash" {
        return None;
    }
    let (start, heading) = previous_nonblank_line(markdown, &mut cursor)?;
    let heading = heading
        .strip_prefix("**")
        .and_then(|text| text.strip_suffix("**"))
        .unwrap_or_else(|| heading.trim_start_matches('#').trim_start())
        .trim_end_matches(':');
    if !matches!(
        heading,
        "Checkout path (copy for VS Code)" | "Checkout path" | "Checkout-Pfad" | "Worktree-Pfad"
    ) {
        return None;
    }

    // A similar sequence shown *inside* a larger code sample is not a footer.
    // The fenced path must really be a Markdown code block in the full message.
    let is_actual_code_block = Parser::new(markdown)
        .into_offset_iter()
        .any(|(event, range)| {
            range.start == fence_start && matches!(event, Event::Start(Tag::CodeBlock(_)))
        });
    is_actual_code_block.then_some(start)
}

fn spoken_markdown_without_checkout_footers(mut markdown: &str) -> &str {
    // Multiple changed checkouts can each have their own final review block.
    while let Some(start) = trailing_checkout_footer_start(markdown) {
        markdown = &markdown[..start];
    }
    markdown
}

/// Chezmoi creates this file on first apply. Missing or invalid configuration
/// does not prevent voice playback on a machine that has not been provisioned.
const DEFAULT_SPEECH_RATE_MULTIPLIER: f32 = 1.8;

fn speech_rate_multiplier_from_json(json: &str) -> Option<f32> {
    let config: serde_json::Value = serde_json::from_str(json).ok()?;
    let rate = config.get("speech_rate")?.as_f64()?;
    (0.5..=2.0).contains(&rate).then_some(rate as f32)
}

fn speech_rate_multiplier_from_path(path: &std::path::Path) -> f32 {
    match std::fs::read_to_string(path) {
        Ok(json) => speech_rate_multiplier_from_json(&json).unwrap_or_else(|| {
            tracing::warn!(path = %path.display(), "invalid Codex Voice speech rate; using default");
            DEFAULT_SPEECH_RATE_MULTIPLIER
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            DEFAULT_SPEECH_RATE_MULTIPLIER
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot read Codex Voice speech rate; using default");
            DEFAULT_SPEECH_RATE_MULTIPLIER
        }
    }
}

fn configured_speech_rate_multiplier() -> f32 {
    let Some(path) = super::voice_config_path() else {
        return DEFAULT_SPEECH_RATE_MULTIPLIER;
    };
    speech_rate_multiplier_from_path(&path)
}

/// Convert Markdown presentation into the same ordered words for the speech engine.
/// The original Markdown remains unchanged in the chat history.
pub(crate) fn markdown_to_spoken_text(markdown: &str) -> String {
    let mut spoken = String::new();
    for event in Parser::new_ext(
        spoken_markdown_without_checkout_footers(markdown),
        pulldown_cmark::Options::ENABLE_TABLES,
    ) {
        match event {
            Event::Text(text) | Event::Code(text) => spoken.push_str(&text),
            Event::SoftBreak if reading_controls().navigation => spoken.push(' '),
            Event::SoftBreak | Event::HardBreak | Event::Rule => spoken.push('\n'),
            Event::Start(
                Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::Item
                | Tag::CodeBlock(_)
                | Tag::TableRow,
            ) => {
                if !spoken.is_empty() && !spoken.ends_with('\n') {
                    spoken.push('\n');
                }
            }
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::CodeBlock
                | TagEnd::TableHead
                | TagEnd::TableRow,
            ) => {
                if !spoken.ends_with('\n') {
                    spoken.push('\n');
                }
            }
            Event::End(TagEnd::TableCell) => {
                if !spoken.ends_with(['.', '!', '?', '\n']) {
                    spoken.push('.');
                }
                spoken.push(' ');
            }
            Event::TaskListMarker(checked) => {
                spoken.push_str(if checked { "checked. " } else { "unchecked. " });
            }
            Event::FootnoteReference(label) => spoken.push_str(&label),
            _ => {}
        }
    }
    spoken.trim().to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpeechLanguage {
    German,
    English,
}

/// Technical identifiers should not overwhelm natural-language cues.
fn detect_speech_language(text: &str) -> SpeechLanguage {
    const GERMAN: &[&str] = &[
        "der", "die", "das", "und", "ist", "ich", "nicht", "mit", "für", "eine", "einen", "wir",
        "werden", "kann", "bitte", "diese", "wenn", "dann", "auch", "wird", "auf", "von", "zu",
        "den", "dem", "sie", "hallo", "guten", "morgen", "wie", "geht", "es", "dir", "mir", "du",
        "dein", "deine", "danke", "heute", "jetzt", "noch", "schon", "aber", "doch", "haben",
        "sind", "kein", "keine", "kannst", "können", "weiter", "mal",
    ];
    const ENGLISH: &[&str] = &[
        "the", "and", "is", "are", "with", "for", "this", "that", "you", "your", "will", "can",
        "please", "when", "then", "from", "not", "we", "have", "does", "into", "should", "it",
        "of", "to",
    ];
    let mut german = 0;
    let mut english = 0;
    for word in text
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| !w.is_empty())
    {
        let lower = word.to_lowercase();
        if lower.chars().any(|c| matches!(c, 'ä' | 'ö' | 'ü' | 'ß')) {
            german += 3;
        }
        if GERMAN.contains(&lower.as_str()) {
            german += 1;
        }
        if ENGLISH.contains(&lower.as_str()) {
            english += 1;
        }
    }
    if german > english {
        SpeechLanguage::German
    } else {
        SpeechLanguage::English
    }
}

fn speech_voice_quality_rank(voice: &str) -> u8 {
    let name = voice.to_ascii_lowercase();
    if name.contains(".premium.") {
        3
    } else if name.contains(".enhanced.") {
        2
    } else {
        1
    }
}

#[allow(deprecated)]
fn choose_speech_voice(language: SpeechLanguage) -> Option<String> {
    if language == SpeechLanguage::English {
        // Preserve the macOS system default, just as /usr/bin/say did before.
        // Explicitly selecting compact Samantha changes the English voice.
        return configured_narration_voice().map(str::to_owned);
    }
    let voices = NSSpeechSynthesizer::availableVoices();
    let candidates: Vec<String> = voices.iter().map(|voice| voice.to_string()).collect();
    let german_voices: Vec<&String> = candidates
        .iter()
        .filter(|voice| voice.to_ascii_lowercase().contains("de-de"))
        .collect();
    if let Ok(requested) = std::env::var("CODEX_REALTIME_GERMAN_VOICE") {
        if let Some(voice) = german_voices
            .iter()
            .filter(|voice| {
                voice.eq_ignore_ascii_case(&requested)
                    || voice
                        .rsplit('.')
                        .next()
                        .is_some_and(|name| name.eq_ignore_ascii_case(&requested))
            })
            .max_by_key(|voice| speech_voice_quality_rank(voice))
        {
            return Some((*voice).clone());
        }
        tracing::warn!(
            "German speech voice {requested:?} is not installed; using a German system voice"
        );
    }
    german_voices
        .iter()
        .filter(|voice| voice.to_ascii_lowercase().ends_with(".anna"))
        .max_by_key(|voice| speech_voice_quality_rank(voice))
        .or_else(|| {
            german_voices
                .iter()
                .max_by_key(|voice| speech_voice_quality_rank(voice))
        })
        .map(|voice| (*voice).clone())
}

fn configured_narration_voice() -> Option<&'static str> {
    static VOICE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VOICE
        .get_or_init(|| {
            let settings: serde_json::Value =
                serde_json::from_slice(&std::fs::read(voice_config_path()?).ok()?).ok()?;
            settings["speech_voice"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
        .as_deref()
}

/// The speech engine, not its process, owns the playback position.
/// SIGSTOP on /usr/bin/say only suspends its client process; CoreAudio may
/// continue consuming queued audio, resulting in mute rather than true pause.
/// NSSpeechSynthesizer explicitly preserves its utterance position on pause.
#[allow(deprecated)]
fn speak_spoken_text_blocking(
    spoken: String,
    mut pause_rx: tokio::sync::watch::Receiver<bool>,
    active: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    interruption_generation: Arc<AtomicU64>,
) -> std::io::Result<()> {
    let utterance_generation = interruption_generation.load(Ordering::Acquire);
    if speech_should_stop(&cancelled, &interruption_generation, utterance_generation) {
        return Ok(());
    }
    let synthesizer = NSSpeechSynthesizer::new();
    if let Some(voice) = choose_speech_voice(detect_speech_language(&spoken)) {
        if !synthesizer.setVoice(Some(&NSString::from_str(&voice))) {
            return Err(std::io::Error::other(format!(
                "Configured speech voice {voice} is unavailable"
            )));
        }
    }
    // Set the per-voice rate *before* starting each utterance. Changing
    // NSSpeechSynthesizer.rate during an utterance has no audible effect.
    synthesizer.setRate(synthesizer.rate() * configured_speech_rate_multiplier());
    synthesizer.setVolume(if MUTED.load(Ordering::Acquire) {
        0.0
    } else {
        1.0
    });
    if !synthesizer.startSpeakingString(&NSString::from_str(&spoken)) {
        return Err(std::io::Error::other(
            "macOS speech synthesizer could not start",
        ));
    }
    active.store(true, Ordering::Release);
    let _active_guard = ActiveSpeechGuard(active);
    let mut paused = false;
    while synthesizer.isSpeaking() {
        synthesizer.setVolume(if MUTED.load(Ordering::Acquire) {
            0.0
        } else {
            1.0
        });
        if speech_should_stop(&cancelled, &interruption_generation, utterance_generation) {
            synthesizer.stopSpeaking();
            return Ok(());
        }
        let requested_pause = *pause_rx.borrow_and_update();
        if requested_pause != paused {
            if requested_pause {
                synthesizer.pauseSpeakingAtBoundary(NSSpeechBoundary::ImmediateBoundary);
            } else {
                synthesizer.continueSpeaking();
            }
            paused = requested_pause;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

async fn speak_spoken_text(
    spoken: String,
    pause_rx: tokio::sync::watch::Receiver<bool>,
    active: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    interruption_generation: Arc<AtomicU64>,
    lease: Arc<std::fs::File>,
) -> std::io::Result<()> {
    // Native AppKit synthesizers are managed on their owning thread.
    // Cancellation remains cooperative even when the queue task is aborted.
    tokio::task::spawn_blocking(move || {
        let _lease = lease;
        speak_spoken_text_blocking(spoken, pause_rx, active, cancelled, interruption_generation)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// A single consumer ensures FIFO playback and prevents later messages from
/// interrupting an earlier one even when the agent emits them rapidly.
async fn drain_speech_queue<F, Fut, T>(
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<T>,
    mut synthesize: F,
) where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<()>>,
{
    while let Some(spoken) = receiver.recv().await {
        if let Err(error) = synthesize(spoken).await {
            tracing::warn!("macOS speech synthesis failed: {error}");
        }
    }
}

impl ChatWidget {
    pub(crate) fn spoken_line_highlight(&self) -> Option<SpokenLine> {
        self.realtime_conversation
            .spoken_line_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn realtime_verbatim_speech_enabled(&self) -> bool {
        enabled()
    }

    pub(crate) fn realtime_verbatim_speech_active(&self) -> bool {
        self.realtime_conversation
            .verbatim_speech_control
            .as_ref()
            .is_some_and(SpeechPlaybackControl::is_active)
    }

    /// Consume the key only when it changes playback state.
    pub(crate) fn set_verbatim_speech_paused(&self, paused: bool) -> bool {
        self.realtime_conversation
            .verbatim_speech_control
            .as_ref()
            .is_some_and(|control| control.set_paused(paused))
    }

    /// A new user input interrupts only the current utterance. The existing
    /// sender and queue worker remain alive to narrate pending replies in FIFO order.
    pub(crate) fn interrupt_current_verbatim_speech(&mut self) {
        if let Some(control) = self.realtime_conversation.verbatim_speech_control.as_ref() {
            control.interrupt_current();
            *self
                .realtime_conversation
                .spoken_line_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            self.frame_requester.schedule_frame();
        }
    }

    /// End the entire voice session, including its queued narrations.
    pub(crate) fn cancel_verbatim_speech(&mut self) {
        *self
            .realtime_conversation
            .spoken_line_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.frame_requester.schedule_frame();
        self.realtime_conversation.verbatim_speech_sender.take();
        let control = self.realtime_conversation.verbatim_speech_control.take();
        let task = self.realtime_conversation.verbatim_speech_task.take();
        if let Some(control) = control {
            control.cancel();
            // A new worker waits until native audio and the lease have been released.
            self.realtime_conversation.retiring_speech_task = task;
        } else if let Some(task) = task {
            task.abort();
        }
    }

    /// Include every completed assistant message that is shown in the live TUI:
    /// typed replies, progress/commentary, and voice-delegated final answers.
    /// Do not read out transcript snapshots or items already narrated.
    pub(crate) fn narrate_visible_agent_message(
        &mut self,
        turn_id: &str,
        item_id: &str,
        markdown: &str,
        from_replay: bool,
        final_answer: bool,
    ) {
        if final_answer && !from_replay && enabled() {
            self.pending_focus_reply = None;
            if self.voice_focus_background
                && super::replay_on_focus()
                && let Some(thread) = self.thread_id()
            {
                self.pending_focus_reply = Some((
                    thread,
                    turn_id.to_owned(),
                    item_id.to_owned(),
                    markdown.to_owned(),
                ));
                return;
            }
        }
        if !self.voice_focus_allows_playback
            || !should_narrate_visible_agent_message(enabled(), from_replay, markdown)
            || self
                .realtime_conversation
                .narrated_agent_items
                .iter()
                .any(|(turn, item)| turn == turn_id && item == item_id)
        {
            return;
        }
        match self.play_verbatim_speech(markdown) {
            Ok(()) => {
                let items = &mut self.realtime_conversation.narrated_agent_items;
                if items.len() == MAX_NARRATED_ITEM_IDS {
                    items.pop_front();
                }
                items.push_back((turn_id.to_string(), item_id.to_string()));
            }
            Err(error) => self.add_error_message(format!(
                "Unable to read this assistant message aloud: {error}"
            )),
        }
    }

    /// Queue local playback rather than cancelling the preceding assistant
    /// message. The worker exits when voice mode is explicitly stopped.
    pub(crate) fn play_verbatim_speech(&mut self, markdown: &str) -> std::io::Result<()> {
        self.queue_verbatim_speech(markdown, markdown_to_spoken_text(markdown), false, 0, None)
    }

    pub(crate) fn replay_verbatim_speech(&mut self, markdown: &str) -> std::io::Result<()> {
        self.replace_narration(markdown, markdown_to_spoken_text(markdown), 0, None)
    }

    pub(crate) fn read_from_paragraph(
        &mut self,
        markdown: &str,
        spoken: String,
        start: usize,
        cell_id: usize,
    ) -> std::io::Result<()> {
        self.replace_narration(markdown, spoken, start, Some(cell_id))
    }

    fn replace_narration(
        &mut self,
        markdown: &str,
        spoken: String,
        start: usize,
        cell_id: Option<usize>,
    ) -> std::io::Result<()> {
        if spoken.is_empty() {
            return Ok(());
        }
        self.cancel_verbatim_speech();
        // Seed the destination so another keypress can navigate before the first word callback.
        self.realtime_conversation.spoken_line_progress = Arc::new(Mutex::new(Some(SpokenLine {
            markdown: Arc::from(markdown),
            spoken: Arc::from(spoken.as_str()),
            replay: true,
            cell_id,
            utf16_start: spoken[..start].encode_utf16().count(),
            utf16_len: 0,
        })));
        self.queue_verbatim_speech(markdown, spoken, true, start, cell_id)
    }

    fn queue_verbatim_speech(
        &mut self,
        markdown: &str,
        spoken: String,
        replay: bool,
        start: usize,
        cell_id: Option<usize>,
    ) -> std::io::Result<()> {
        if spoken.is_empty() {
            return Ok(());
        }
        if let Some(sender) = &self.realtime_conversation.verbatim_speech_sender
            && sender
                .send(SpeechQueueItem {
                    markdown: markdown.to_owned(),
                    start,
                    cell_id,
                    spoken: spoken.clone(),
                    replay,
                })
                .is_ok()
        {
            return Ok(());
        }
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<SpeechQueueItem>();
        sender
            .send(SpeechQueueItem {
                markdown: markdown.to_owned(),
                start,
                cell_id,
                spoken,
                replay,
            })
            .map_err(|_| std::io::Error::other("Unable to queue macOS speech"))?;
        let (pause_sender, pause_receiver) = tokio::sync::watch::channel(false);
        let active = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let interruption_generation = Arc::new(AtomicU64::new(0));
        self.realtime_conversation.verbatim_speech_sender = Some(sender);
        self.realtime_conversation.verbatim_speech_control = Some(SpeechPlaybackControl {
            paused: pause_sender.clone(),
            active: Arc::clone(&active),
            cancelled: Arc::clone(&cancelled),
            interruption_generation: Arc::clone(&interruption_generation),
        });
        let progress = Arc::clone(&self.realtime_conversation.spoken_line_progress);
        let frames = self.frame_requester.clone();
        let previous = self.realtime_conversation.retiring_speech_task.take();
        self.realtime_conversation.verbatim_speech_task = Some(tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            drain_speech_queue(receiver, move |item| {
                // Each new spoken item starts unpaused. All queued items retain
                // their original FIFO order during an earlier item's pause.
                pause_sender.send_replace(false);
                let pause_rx = pause_receiver.clone();
                let active = Arc::clone(&active);
                let cancelled = Arc::clone(&cancelled);
                let interrupted = Arc::clone(&interruption_generation);
                let progress = Arc::clone(&progress);
                let frames = frames.clone();
                async move {
                    if cancelled.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    let lease = match super::audio_lease::acquire() {
                        Ok(lease) => lease,
                        // Keep the reply visible without narrating over the other tab.
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            return Ok(());
                        }
                        Err(error) => return Err(error),
                    };
                    if let Some(helper) = speech_helper_path() {
                        let _lease = lease;
                        speak_with_word_positions(
                            item,
                            pause_rx,
                            active,
                            cancelled,
                            interrupted,
                            progress,
                            frames,
                            helper,
                        )
                        .await
                    } else {
                        // Preserve old voice behavior for a plain development build.
                        speak_spoken_text(
                            item.spoken[item.start..].to_owned(),
                            pause_rx,
                            active,
                            cancelled,
                            interrupted,
                            lease,
                        )
                        .await
                    }
                }
            })
            .await;
        }));
        Ok(())
    }
}

fn should_narrate_visible_agent_message(
    native_speech_enabled: bool,
    from_replay: bool,
    visible_text: &str,
) -> bool {
    // The dedicated codex-voice launcher enables local narration. Typed
    // replies must be audible even before the microphone call is started.
    native_speech_enabled && !from_replay && !visible_text.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::SpeechPlaybackControl;
    use super::drain_speech_queue;
    use super::markdown_to_spoken_text;
    use super::should_narrate_visible_agent_message;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    #[test]
    fn repeated_paragraph_navigation_uses_the_last_destination() {
        let spoken = "🍎 one\n\nZwei\nThree";
        assert_eq!(super::adjacent_paragraph(spoken, 0, false), Some(10));
        assert_eq!(super::adjacent_paragraph(spoken, 8, false), Some(15));
        assert_eq!(super::adjacent_paragraph(spoken, 13, true), Some(10));
        assert_eq!(super::adjacent_paragraph(spoken, 8, true), Some(0));
        assert_eq!(super::adjacent_paragraph(spoken, 0, true), None);
    }

    #[test]
    fn voice_speed_configuration_uses_valid_json_and_rejects_bad_rates() {
        use super::speech_rate_multiplier_from_json;
        assert!(
            (speech_rate_multiplier_from_json(r#"{"speech_rate":1.8}"#).unwrap() - 1.8).abs()
                < 0.0001
        );
        assert_eq!(
            speech_rate_multiplier_from_json(r#"{"speech_rate":0.5}"#),
            Some(0.5)
        );
        assert_eq!(
            speech_rate_multiplier_from_json(r#"{"speech_rate":2.0}"#),
            Some(2.0)
        );
        for invalid in [
            "",
            "not JSON",
            r#"{}"#,
            r#"{"speech_rate":"fast"}"#,
            r#"{"speech_rate":0.1}"#,
            r#"{"speech_rate":3.0}"#,
            r#"{"speech_rate":null}"#,
        ] {
            assert_eq!(speech_rate_multiplier_from_json(invalid), None);
        }
    }

    #[test]
    fn rate_file_is_reread_for_each_utterance_and_missing_file_is_safe() {
        let folder = tempfile::tempdir().unwrap();
        let config = folder.path().join("config.json");
        assert_eq!(super::speech_rate_multiplier_from_path(&config), 1.8);
        std::fs::write(&config, r#"{"speech_rate":1.4}"#).unwrap();
        assert!((super::speech_rate_multiplier_from_path(&config) - 1.4).abs() < 0.0001);
        std::fs::write(&config, r#"{"speech_rate":2.0}"#).unwrap();
        assert_eq!(super::speech_rate_multiplier_from_path(&config), 2.0);
        std::fs::write(&config, r#"{"speech_rate":0}"#).unwrap();
        assert_eq!(super::speech_rate_multiplier_from_path(&config), 1.8);
        std::fs::remove_file(&config).unwrap();
        assert_eq!(super::speech_rate_multiplier_from_path(&config), 1.8);
    }

    #[test]
    fn detects_german_prose_and_technical_terms() {
        assert_eq!(
            super::detect_speech_language(
                "Bitte erkläre, wie wir den Pydantic Validator mit Git rebase testen können."
            ),
            super::SpeechLanguage::German
        );
        assert_eq!(
            super::detect_speech_language("Die Funktion ist für diese API nicht verfügbar."),
            super::SpeechLanguage::German
        );
        assert_eq!(
            super::detect_speech_language("Guten Morgen, wie geht es dir heute?"),
            super::SpeechLanguage::German
        );
        assert_eq!(
            super::detect_speech_language("Hallo, kannst du mir helfen?"),
            super::SpeechLanguage::German
        );
    }

    #[test]
    fn detects_english_prose_and_technical_terms() {
        assert_eq!(
            super::detect_speech_language(
                "Please explain how we can test the Pydantic validator with Git rebase."
            ),
            super::SpeechLanguage::English
        );
        assert_eq!(
            super::detect_speech_language("The function is not available for this API."),
            super::SpeechLanguage::English
        );
    }

    #[test]
    fn defaults_to_english_for_code_only_or_ambiguous_text() {
        assert_eq!(
            super::detect_speech_language("git switch feature; cargo test"),
            super::SpeechLanguage::English
        );
    }

    #[test]
    fn linked_table_cells_keep_the_full_sentence_and_separate_rows() {
        let markdown = "| Reviewer | Summary |\n|---|---|\n| [Standards](/tmp/link) | Checks two explicit conventions about argument parsing, formatting, and import-time behavior. |\n| Correctness | Exercises edge cases. |";
        let spoken = markdown_to_spoken_text(markdown);
        assert_eq!(
            spoken.lines().map(str::trim_end).collect::<Vec<_>>(),
            [
                "Reviewer. Summary.",
                "Standards. Checks two explicit conventions about argument parsing, formatting, and import-time behavior.",
                "Correctness. Exercises edge cases.",
            ]
        );
    }

    #[test]
    fn code_and_explanation_are_spoken_once_and_in_order() {
        let markdown = "**Squash** combines commits.\n\n```bash\ngit switch feature\ngit merge main\n```\n\n**Rebase** replays commits.";
        assert_eq!(
            markdown_to_spoken_text(markdown),
            "Squash combines commits.\ngit switch feature\ngit merge main\nRebase replays commits."
        );
    }

    #[test]
    fn pydantic_code_and_validation_rules_are_not_summarized() {
        let markdown = "Pydantic v2:\n\n```python\nclass User(BaseModel):\n    age: int = Field(ge=18)\n```\n\n- **Required:** age must be present.\n- **Constraint:** age >= 18.";
        let speech = markdown_to_spoken_text(markdown);
        assert_eq!(
            speech,
            "Pydantic v2:\nclass User(BaseModel):\n    age: int = Field(ge=18)\nRequired: age must be present.\nConstraint: age >= 18."
        );
    }

    #[test]
    fn compact_checkout_links_are_silent_only_at_the_end() {
        let link = "[fix/voice](</Users/example/Repos/codex.worktrees/fix-voice>)";
        assert_eq!(
            super::spoken_markdown_without_checkout_footers(&format!("Ready\n\n{link}")).trim(),
            "Ready"
        );
        let body = format!("{link}\nMore text");
        assert_eq!(super::spoken_markdown_without_checkout_footers(&body), body);
    }

    #[test]
    fn terminal_checkout_footer_is_visual_only_in_english_and_german() {
        for explanation in [
            "The relevant file is `/tmp/project/src/main.rs`. Review it first.",
            "Die Datei `/tmp/project/src/main.rs` ist relevant. Bitte prüfen.",
        ] {
            let markdown = format!(
                "{explanation}\n\n**Checkout path (copy for VS Code):**\n\n```bash\n/Users/example/Repos/codex.worktrees/feature\n```\n\n**Branch:** `feat/feature`\n"
            );
            assert_eq!(
                markdown_to_spoken_text(&markdown),
                super::markdown_to_spoken_text(explanation)
            );
            assert!(markdown.contains("/Users/example/Repos/codex.worktrees/feature"));
            assert!(markdown.contains("**Branch:** `feat/feature`"));
        }
    }

    #[test]
    fn localized_checkout_footer_is_visual_only() {
        for heading in [
            "**Checkout-Pfad**",
            "### Checkout-Pfad",
            "**Worktree-Pfad:**",
        ] {
            let markdown = format!(
                "Änderung geprüft.

{heading}

```bash
/Users/example/Repos/demo
```

**Branch:** `fix/voice`"
            );
            assert_eq!(
                super::markdown_to_spoken_text(&markdown),
                "Änderung geprüft."
            );
        }
    }

    #[test]
    fn terminal_footer_supports_whitespace_crlf_and_multiple_checkouts() {
        let heading = "**Checkout path (copy for VS Code):**";
        let first = format!(
            "{heading}\r\n\r\n```bash\r\n/Users/example/Repos/first\r\n```\r\n\r\n**Branch:** `feat/one`"
        );
        let second = format!(
            "{heading}\n\n```bash\n/Users/example/Repos/second\n```\n\n**Branch:** `feat/two`"
        );
        let markdown = format!("All checks passed.\n\n{first}\n \n{second}\n  ");
        assert_eq!(markdown_to_spoken_text(&markdown), "All checks passed.");
    }

    #[test]
    fn paths_and_code_in_the_body_remain_spoken_without_complete_footer() {
        let samples = [
            "Run `git switch feat/fix` inside `/Users/example/Repos/code`.",
            "**Checkout path (copy for VS Code):**\n\n```bash\n/Users/example/Repos/code\n```",
            "**Checkout path (copy for VS Code):**\n\n```bash\n/Users/example/Repos/code\n```\n\n**Branch:** `feat/fix`\n\nThis is an explanation after the footer.",
            "**Checkout path (copy for VS Code):**\n\n```bash\nrelative/path\n```\n\n**Branch:** `feat/fix`",
            "**Checkout path (copy for VS Code):**\n\n```bash\n/Users/example/Repos/code\n```\n\n**Branch:** feat/fix",
        ];
        for markdown in samples {
            assert_eq!(
                super::spoken_markdown_without_checkout_footers(markdown),
                markdown,
                "ordinary Markdown must not be stripped: {markdown:?}"
            );
        }
    }

    #[test]
    fn footer_example_inside_outer_code_fence_is_still_spoken() {
        let markdown = "Example:\n\n~~~~text\n**Checkout path (copy for VS Code):**\n\n```bash\n/Users/example/Repos/demo\n```\n\n**Branch:** `feat/demo`\n~~~~";
        assert_eq!(
            super::spoken_markdown_without_checkout_footers(markdown),
            markdown
        );
        assert!(markdown_to_spoken_text(markdown).contains("/Users/example/Repos/demo"));
    }

    #[test]
    fn footer_only_message_has_no_speech_but_is_preserved_visually() {
        let markdown = "**Checkout path (copy for VS Code):**\n\n```bash\n/Users/example/Repos/code\n```\n\n**Branch:** `detached HEAD`";
        assert_eq!(markdown_to_spoken_text(markdown), "");
        assert!(super::should_narrate_visible_agent_message(
            true, false, markdown
        ));
    }

    #[tokio::test]
    async fn a_later_completed_footer_is_filtered_while_earlier_speech_is_playing() {
        use std::sync::Mutex;

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let speaking = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let worker = tokio::spawn(drain_speech_queue(receiver, {
            let spoken = Arc::clone(&spoken);
            let speaking = Arc::clone(&speaking);
            let resume = Arc::clone(&resume);
            move |message| {
                let spoken = Arc::clone(&spoken);
                let speaking = Arc::clone(&speaking);
                let resume = Arc::clone(&resume);
                async move {
                    if message == "First complete message." {
                        speaking.notify_one();
                        resume.notified().await;
                    }
                    spoken.lock().unwrap().push(message);
                    Ok(())
                }
            }
        }));

        sender
            .send(markdown_to_spoken_text("First complete message."))
            .unwrap();
        speaking.notified().await;
        let second = "Zweite abgeschlossene Nachricht.\n\n**Checkout path (copy for VS Code):**\n\n```bash\n/Users/example/Repos/code\n```\n\n**Branch:** `feat/foo`";
        sender.send(markdown_to_spoken_text(second)).unwrap();
        assert!(spoken.lock().unwrap().is_empty());
        resume.notify_one();
        drop(sender);
        worker.await.unwrap();
        assert_eq!(
            *spoken.lock().unwrap(),
            [
                "First complete message.",
                "Zweite abgeschlossene Nachricht."
            ]
        );
    }

    #[test]
    fn narrate_completed_visible_messages_without_origin_or_phase_filter() {
        for visible_message in [
            "Progress update marked commentary.",
            "Final answer to voice request.",
            "Final answer to typed request.",
            "Earlier completed answer after a newer input.",
        ] {
            assert!(should_narrate_visible_agent_message(
                true,
                false,
                visible_message
            ));
        }
    }

    #[tokio::test]
    async fn spoken_messages_are_queued_in_order_and_never_replace_earlier_messages() {
        use std::sync::Arc;
        use std::sync::Mutex;

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let first_is_done = Arc::new(tokio::sync::Notify::new());
        let started = Arc::new(tokio::sync::Notify::new());

        let handle = tokio::spawn(drain_speech_queue(receiver, {
            let spoken = Arc::clone(&spoken);
            let first_is_done = Arc::clone(&first_is_done);
            let started = Arc::clone(&started);
            move |message| {
                let spoken = Arc::clone(&spoken);
                let first_is_done = Arc::clone(&first_is_done);
                let started = Arc::clone(&started);
                async move {
                    if message == "Commentary" {
                        started.notify_one();
                        first_is_done.notified().await;
                    }
                    spoken.lock().unwrap().push(message);
                    Ok(())
                }
            }
        }));

        sender.send("Commentary".to_string()).unwrap();
        started.notified().await;
        sender.send("Typed reply".to_string()).unwrap();
        sender.send("Final answer".to_string()).unwrap();
        assert!(spoken.lock().unwrap().is_empty());
        first_is_done.notify_one();
        drop(sender);
        handle.await.unwrap();
        assert_eq!(
            *spoken.lock().unwrap(),
            ["Commentary", "Typed reply", "Final answer"]
        );
    }

    #[tokio::test]
    async fn interrupting_one_utterance_keeps_pending_narrations_in_fifo_order() {
        use std::sync::Mutex;

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (paused, _pause_receiver) = tokio::sync::watch::channel(false);
        let active = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let interruption_generation = Arc::new(AtomicU64::new(0));
        let control = SpeechPlaybackControl {
            paused,
            active: Arc::clone(&active),
            cancelled: Arc::clone(&cancelled),
            interruption_generation: Arc::clone(&interruption_generation),
        };
        let started = Arc::new(tokio::sync::Notify::new());
        let allow_first_to_end = Arc::new(tokio::sync::Notify::new());
        let narrated = Arc::new(Mutex::new(Vec::new()));

        let worker = tokio::spawn(drain_speech_queue(receiver, {
            let started = Arc::clone(&started);
            let allow_first_to_end = Arc::clone(&allow_first_to_end);
            let active = Arc::clone(&active);
            let cancelled = Arc::clone(&cancelled);
            let interruption_generation = Arc::clone(&interruption_generation);
            let narrated = Arc::clone(&narrated);
            move |message| {
                let started = Arc::clone(&started);
                let allow_first_to_end = Arc::clone(&allow_first_to_end);
                let active = Arc::clone(&active);
                let cancelled = Arc::clone(&cancelled);
                let interruption_generation = Arc::clone(&interruption_generation);
                let narrated = Arc::clone(&narrated);
                async move {
                    let start_generation = interruption_generation.load(Ordering::Acquire);
                    if message == "Current" {
                        active.store(true, Ordering::Release);
                        started.notify_one();
                        allow_first_to_end.notified().await;
                        active.store(false, Ordering::Release);
                    }
                    if !super::speech_should_stop(
                        &cancelled,
                        &interruption_generation,
                        start_generation,
                    ) {
                        narrated.lock().unwrap().push(message);
                    }
                    Ok(())
                }
            }
        }));

        sender.send("Current".to_string()).unwrap();
        started.notified().await;
        sender.send("Queued commentary".to_string()).unwrap();
        sender.send("Queued final".to_string()).unwrap();
        assert!(control.set_paused(true));
        assert!(!control.set_paused(true));
        control.interrupt_current();

        assert!(!cancelled.load(Ordering::Acquire));
        assert_eq!(interruption_generation.load(Ordering::Acquire), 1);
        allow_first_to_end.notify_one();
        drop(sender);
        tokio::time::timeout(std::time::Duration::from_secs(3), worker)
            .await
            .expect("speech queue should drain")
            .expect("speech worker should succeed");
        assert_eq!(
            *narrated.lock().unwrap(),
            ["Queued commentary", "Queued final"]
        );
        assert!(!control.set_paused(true));
    }

    #[test]
    fn interruption_is_ignored_when_no_speech_is_active() {
        let (paused, _receiver) = tokio::sync::watch::channel(false);
        let interruption_generation = Arc::new(AtomicU64::new(0));
        let control = SpeechPlaybackControl {
            paused,
            active: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            interruption_generation: Arc::clone(&interruption_generation),
        };
        control.interrupt_current();
        assert_eq!(interruption_generation.load(Ordering::Acquire), 0);
    }

    #[test]
    fn space_toggles_only_when_a_speech_process_is_active() {
        let (paused, _receiver) = tokio::sync::watch::channel(false);
        let active = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let control = SpeechPlaybackControl {
            paused,
            active: Arc::clone(&active),
            cancelled,
            interruption_generation: Arc::new(AtomicU64::new(0)),
        };
        assert!(!control.set_paused(true));
        active.store(true, Ordering::Release);
        assert!(control.set_paused(true));
        assert!(!control.set_paused(true));
        assert!(control.set_paused(false));
        assert!(!control.set_paused(false));
        active.store(false, Ordering::Release);
        assert!(!control.set_paused(true));
    }

    #[test]
    fn cancellation_reaches_a_paused_native_speech_worker() {
        let (paused, _receiver) = tokio::sync::watch::channel(false);
        let active = Arc::new(AtomicBool::new(true));
        let cancelled = Arc::new(AtomicBool::new(false));
        let control = SpeechPlaybackControl {
            paused,
            active,
            cancelled: Arc::clone(&cancelled),
            interruption_generation: Arc::new(AtomicU64::new(0)),
        };
        assert!(control.set_paused(true));
        assert!(!control.set_paused(true));
        control.cancel();
        assert!(cancelled.load(Ordering::Acquire));
        // The native speech worker notices cancellation even while paused.
        assert!(control.set_paused(false));
        assert!(!control.set_paused(false));
    }

    #[test]
    fn dedicated_voice_launcher_reads_typed_answers_without_microphone_call() {
        assert!(should_narrate_visible_agent_message(
            true,
            false,
            "Typed answer without an active call"
        ));
        assert!(!should_narrate_visible_agent_message(
            false,
            false,
            "The normal Codex launcher must stay silent"
        ));
        assert!(!should_narrate_visible_agent_message(
            true,
            true,
            "Replayed answer"
        ));
        assert!(!should_narrate_visible_agent_message(true, false, " \n "));
    }
}
