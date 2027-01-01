use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Query, State},
    http::{Method, StatusCode},
    response::IntoResponse,
};
use serde::Deserialize;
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

    /// The message that tells the controller this mode. The controller sends the same
    /// messages to request a mode.
    fn to_sysex(self) -> [u8; 5] {
        [0xF0, 0x7D, 0x01, (self == Mode::Gig) as u8, 0xF7]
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
    pub mode: Mode,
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
    /// Set the mode and tell the controller.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.announce_mode();
    }

    /// Tell the controller the mode. It shows the requested mode before the switch, so
    /// this also corrects it after a failure.
    pub fn announce_mode(&self) {
        self.jack.announce(&self.mode.to_sysex());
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn mode_message_round_trip() {
        for mode in [Mode::Studio, Mode::Gig] {
            assert_eq!(parse_gig_sysex(&mode.to_sysex()), Some(mode));
        }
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

    let requested = match &query.set {
        Some(m) => m.clone(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "use ?set=studio or ?set=gig\n".to_string(),
            );
        }
    };

    match requested.as_str() {
        "studio" => {
            if bridge.mode == Mode::Gig {
                // Always remove nologin first — regardless of whether isolate succeeds.
                // systemctl isolate writes /etc/nologin (owned by root) during the
                // transition and does not remove it on failure.
                let _ = Command::new("sudo")
                    .args(["rm", "-f", "/etc/nologin", "/run/nologin"])
                    .status();

                // Restore dev target (re-enables SSH, WiFi, avahi, MOD UI, etc.).
                let result = Command::new("sudo")
                    .args(["systemctl", "isolate", "pedalboard-dev.target"])
                    .status();
                match result {
                    Ok(s) if s.success() => {}
                    Ok(s) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("systemctl isolate failed with exit code: {}\n", s),
                        );
                    }
                    Err(e) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("failed to execute systemctl: {e}\n"),
                        );
                    }
                }
                tokio::time::sleep(Duration::from_millis(1000)).await;
            }
            bridge.set_mode(Mode::Studio);
            info!("Mode: studio");
            (StatusCode::OK, "studio\n".to_string())
        }
        "gig" => {
            // Isolate to gig target (stops SSH, WiFi, avahi, cron, journald, getty, MOD UI).
            let result = Command::new("sudo")
                .args(["systemctl", "isolate", "pedalboard-gig.target"])
                .status();
            match result {
                Ok(status) if status.success() => {
                    bridge.set_mode(Mode::Gig);
                    info!("Mode: gig (minimal runtime, non-audio services stopped)");
                    (StatusCode::OK, "gig\n".to_string())
                }
                Ok(status) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("systemctl isolate failed with exit code: {}\n", status),
                ),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to execute systemctl: {e}\n"),
                ),
            }
        }
        _ => (
            StatusCode::BAD_REQUEST,
            "use ?set=studio or ?set=gig\n".to_string(),
        ),
    }
}
