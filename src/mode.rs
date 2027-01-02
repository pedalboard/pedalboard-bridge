use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Query, State},
    http::{Method, StatusCode},
    response::IntoResponse,
};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::audio::AudioEngine;
use crate::modhost::ModHostClient;
use crate::modui;

/// Link to the systemd target that is started at boot.
const DEFAULT_TARGET: &str = "/etc/systemd/system/default.target";

/// Operating mode of the bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Full stack: audio + MOD UI + SSH + WiFi + avahi + cron.
    #[default]
    Studio,
    /// Minimal audio-only runtime: non-audio services stopped via systemd isolate.
    Gig,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Studio => "studio",
            Mode::Gig => "gig",
        }
    }

    /// The mode the system starts in. systemd's default target stores the mode used last.
    pub fn at_start() -> Self {
        std::fs::read_link(DEFAULT_TARGET)
            .map(|target| Self::from_target(&target))
            .unwrap_or_default()
    }

    fn from_target(target: &Path) -> Self {
        if target
            .file_name()
            .is_some_and(|name| name == "pedalboard-gig.target")
        {
            Mode::Gig
        } else {
            Mode::Studio
        }
    }
}

/// Shared bridge state for mode management.
pub struct BridgeState {
    pub modhost: ModHostClient,
    pub audio_engine: Option<AudioEngine>,
    /// Why the configured rig file can't be used.
    pub audio_error: Option<String>,
    pub mode: Mode,
    /// The new mode while it is changing. Can be read while the state is locked.
    pub switching: Arc<std::sync::Mutex<Option<Mode>>>,
    /// MOD UI controls mod-host, so the bridge must not connect to it.
    pub modui_owns_modhost: bool,
    /// Index of the snapshot selected last, loaded when the bridge takes over mod-host.
    pub selected_snapshot: usize,
    /// SysEx broadcast receiver for firmware replies.
    pub sysex_tx: Option<tokio::sync::broadcast::Sender<Vec<u8>>>,
    /// MIDI to and from the controller.
    pub jack: Arc<crate::jack_midi::JackMidi>,
}

impl BridgeState {
    /// Whether the rig is loaded. In studio mode, MOD UI loads it itself. In gig mode,
    /// `modui_owns_modhost` can still be set for a moment after MOD UI has stopped.
    pub fn rig_ready(&self) -> bool {
        (self.mode == Mode::Studio && self.modui_owns_modhost)
            || (self.audio_problem().is_none()
                && self.audio_engine.as_ref().is_none_or(|engine| {
                    self.modhost.is_connected() && engine.active_snapshot_name().is_some()
                }))
    }

    /// What is wrong with the rig file or its amp models. None without a configured rig.
    pub fn audio_problem(&self) -> Option<&str> {
        self.audio_error
            .as_deref()
            .or_else(|| self.audio_engine.as_ref()?.problem())
    }

    /// Switch the system to this mode. Takes a few seconds.
    pub async fn switch_mode(&mut self, mode: Mode) -> Result<(), String> {
        if self.mode == mode {
            return Ok(());
        }
        *self.switching.lock().unwrap() = Some(mode);
        let result = isolate(mode).await;
        if result.is_ok() {
            self.mode = mode;
        }
        *self.switching.lock().unwrap() = None;
        match &result {
            Ok(()) => info!("Mode: {}", mode.as_str()),
            Err(e) => error!("Switching to {} mode failed: {e}", mode.as_str()),
        }
        result
    }

    /// Switch to the snapshot at this position in the audio config.
    pub async fn select_snapshot(&mut self, index: usize) {
        let Some(engine) = self.audio_engine.as_mut() else {
            return;
        };
        let Some(snapshot) = engine.config.snapshots.get(index) else {
            return;
        };
        self.selected_snapshot = index;

        if self.modui_owns_modhost {
            let name = snapshot.name.clone();
            match modui::load_snapshot(modui::ADDR, &name).await {
                Ok(()) => info!("Audio: snapshot '{name}' active in MOD UI"),
                Err(e) => warn!("Audio: snapshot '{name}' not loaded: {e}"),
            }
        } else if self.modhost.is_connected()
            && let Err(e) = engine
                .switch_snapshot_by_index(&mut self.modhost, index)
                .await
        {
            error!("Audio: switching the snapshot failed: {e}");
        }
    }
}

/// Stop or start services with the systemd target of this mode.
async fn isolate(mode: Mode) -> Result<(), String> {
    let target = match mode {
        Mode::Gig => "pedalboard-gig.target",
        Mode::Studio => {
            // Leftovers of switching to gig mode that block SSH logins.
            let _ = Command::new("sudo")
                .args(["rm", "-f", "/etc/nologin", "/run/nologin"])
                .status()
                .await;
            "pedalboard-dev.target"
        }
    };
    let status = Command::new("sudo")
        .args(["systemctl", "isolate", target])
        .status()
        .await
        .map_err(|e| format!("failed to execute systemctl: {e}"))?;
    if !status.success() {
        return Err(format!("systemctl isolate failed with {status}"));
    }
    if mode == Mode::Studio {
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct ModeQuery {
    #[serde(default)]
    pub set: Option<String>,
}

/// Parse a gig-mode SysEx message from the controller.
///
/// Returns `Some(Mode::Gig)` for `F0 7D 01 01 F7` (enter gig)
/// and `Some(Mode::Studio)` for `F0 7D 01 00 F7` (exit gig).
/// Returns `None` for any other message.
pub fn parse_gig_sysex(data: &[u8]) -> Option<Mode> {
    match data {
        [0xF0, 0x7D, 0x01, 0x01, 0xF7] => Some(Mode::Gig),
        [0xF0, 0x7D, 0x01, 0x00, 0xF7] => Some(Mode::Studio),
        _ => None,
    }
}

/// Handler for /mode endpoint.
/// GET:             returns current mode ("studio" or "gig").
/// POST ?set=studio: restore pedalboard-dev.target if coming from gig.
/// POST ?set=gig:    isolate to pedalboard-gig.target (minimal runtime, audio only).
pub async fn handle_mode(
    method: Method,
    Query(query): Query<ModeQuery>,
    State(state): State<Arc<Mutex<BridgeState>>>,
) -> impl IntoResponse {
    let mut bridge = state.lock().await;

    if method == Method::GET {
        return (StatusCode::OK, format!("{}\n", bridge.mode.as_str()));
    }

    let mode = match query.set.as_deref() {
        Some("studio") => Mode::Studio,
        Some("gig") => Mode::Gig,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "use ?set=studio or ?set=gig\n".to_string(),
            );
        }
    };
    match bridge.switch_mode(mode).await {
        Ok(()) => (StatusCode::OK, format!("{}\n", mode.as_str())),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}\n")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::AudioConfig;

    fn state(audio_path: Option<&Path>) -> BridgeState {
        let audio = audio_path.map(AudioConfig::load).transpose();
        BridgeState {
            modhost: ModHostClient::disconnected(),
            audio_error: audio.as_ref().err().cloned(),
            audio_engine: audio.ok().flatten().map(AudioEngine::new),
            mode: Mode::Gig,
            switching: Default::default(),
            modui_owns_modhost: false,
            selected_snapshot: 0,
            sysex_tx: None,
            jack: Default::default(),
        }
    }

    #[test]
    fn ready_without_a_configured_rig() {
        let state = state(None);
        assert!(state.rig_ready());
        assert_eq!(state.audio_problem(), None);
    }

    #[test]
    fn missing_rig_file_is_a_problem() {
        let mut state = state(Some(Path::new("/nowhere/my-rig.yaml")));
        assert!(!state.rig_ready());
        let problem = state.audio_problem().unwrap();
        assert!(problem.starts_with("/nowhere/my-rig.yaml: No such file"));

        // MOD UI has its own rig.
        state.mode = Mode::Studio;
        state.modui_owns_modhost = true;
        assert!(state.rig_ready());
        assert!(state.audio_problem().is_some());
    }

    #[test]
    fn mode_from_default_target() {
        let mode = |target| Mode::from_target(Path::new(target));
        assert_eq!(mode("/lib/systemd/system/pedalboard-gig.target"), Mode::Gig);
        assert_eq!(
            mode("/lib/systemd/system/pedalboard-dev.target"),
            Mode::Studio
        );
        assert_eq!(mode("/lib/systemd/system/graphical.target"), Mode::Studio);
    }

    #[test]
    fn enter_gig_sysex_parsed() {
        assert_eq!(
            parse_gig_sysex(&[0xF0, 0x7D, 0x01, 0x01, 0xF7]),
            Some(Mode::Gig)
        );
    }

    #[test]
    fn exit_gig_sysex_parsed() {
        assert_eq!(
            parse_gig_sysex(&[0xF0, 0x7D, 0x01, 0x00, 0xF7]),
            Some(Mode::Studio)
        );
    }

    #[test]
    fn unrelated_sysex_returns_none() {
        assert_eq!(parse_gig_sysex(&[0xF0, 0x7E, 0x01, 0x01, 0xF7]), None);
    }

    #[test]
    fn pe_sysex_returns_none() {
        // MIDI-CI PE SysEx should not be mistaken for gig commands
        assert_eq!(parse_gig_sysex(&[0xF0, 0x7E, 0x7F, 0x0D, 0x20, 0xF7]), None);
    }

    #[test]
    fn truncated_sysex_returns_none() {
        assert_eq!(parse_gig_sysex(&[0xF0, 0x7D, 0x01]), None);
        assert_eq!(parse_gig_sysex(&[]), None);
    }

    #[test]
    fn extra_bytes_returns_none() {
        assert_eq!(parse_gig_sysex(&[0xF0, 0x7D, 0x01, 0x01, 0x00, 0xF7]), None);
    }

    #[test]
    fn wrong_command_byte_returns_none() {
        assert_eq!(parse_gig_sysex(&[0xF0, 0x7D, 0x01, 0x02, 0xF7]), None);
    }
}
