//! Optional focus behavior for the portable Voice launcher.
use serde::Deserialize;
use serde::Serialize;
use std::path::Path;

// A terminal created in the background may never receive an initial FocusLost.
// Query Herdr only on startup and blur, never on every frame or audio packet.
pub(super) async fn herdr_tab_selected() -> Option<bool> {
    let terminal = std::env::var("HC_TERMINAL_ID").ok()?;
    if terminal.is_empty() {
        return None;
    }
    let app = dirs::home_dir()?.join(".local/bin/herdr-app");
    if !app.is_file() {
        return None;
    }
    let mut command = tokio::process::Command::new(app);
    command.arg("status").kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_millis(400), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    selected_terminal(&terminal, &output.stdout)
}

pub(super) fn selected_terminal(terminal: &str, status: &[u8]) -> Option<bool> {
    let status: serde_json::Value = serde_json::from_slice(status).ok()?;

    match status.get("agent")? {
        serde_json::Value::String(active) => Some(active == terminal),
        serde_json::Value::Null => Some(false),
        _ => None,
    }
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Serialize, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    #[default]
    #[serde(rename = "lock", alias = "manual")]
    Manual,
    StopOnBlur,
    FollowFocus,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    mode: Mode,
}

pub(super) fn read(config: Option<&Path>, codex_home: &Path) -> Mode {
    let value = config
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    if let Some(mode) =
        value.and_then(|mut settings| settings.get_mut("focus_mode").map(std::mem::take))
    {
        return serde_json::from_value(mode).unwrap_or_default();
    }
    legacy_mode(codex_home)
}

pub(super) fn legacy_mode(codex_home: &Path) -> Mode {
    std::fs::read(codex_home.join("voice-focus.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Settings>(&bytes).ok())
        .map_or(Mode::Manual, |settings| settings.mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_lock_overrides_a_legacy_follow_focus_preference() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("voice-focus.json"),
            r#"{"mode":"follow_focus"}"#,
        )
        .unwrap();
        let config = home.path().join("config.json");
        for spelling in ["lock", "manual"] {
            std::fs::write(
                &config,
                serde_json::json!({"focus_mode": spelling}).to_string(),
            )
            .unwrap();
            assert!(read(Some(&config), home.path()) == Mode::Manual);
        }
    }

    #[test]
    fn only_explicit_follow_focus_enables_automatic_start() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("voice-focus.json");
        assert!(read(None, home.path()) == Mode::Manual);
        for (json, mode) in [
            (r#"{"mode":"stop_on_blur"}"#, Mode::StopOnBlur),
            (r#"{"mode":"follow_focus"}"#, Mode::FollowFocus),
            (r#"{"mode":"follow_focus","typo":true}"#, Mode::Manual),
            (r#"{"mode":"unknown"}"#, Mode::Manual),
        ] {
            std::fs::write(&path, json).unwrap();
            assert!(read(None, home.path()) == mode);
        }
    }
}
