#![allow(dead_code)]

mod audio;
mod deploy;
mod flash;
mod jack_midi;
mod mode;
mod modhost;
mod modui;
mod websocket;

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    Router,
    extract::State,
    routing::{get, post},
};
use clap::Parser;
use tokio::sync::{Mutex, broadcast, mpsc};
use tracing::{info, warn};

use audio::{AudioConfig, AudioEngine};
use jack_midi::JackMidi;
use mode::BridgeState;
use modhost::ModHostClient;
use websocket::WsState;

/// Pedalboard bridge — WebSocket↔MIDI + audio patch switching.
#[derive(Parser)]
#[command(version = concat!(env!("CARGO_PKG_VERSION"), "-", env!("GIT_HASH")), about)]
struct Args {
    /// Listen address for HTTP/WebSocket server.
    #[arg(short, long, default_value = ":8080")]
    addr: String,

    /// JACK MIDI port alias pattern for auto-connect.
    #[arg(short, long)]
    midi: Option<String>,

    /// Audio patch config JSON file (enables mod-host integration).
    #[arg(long)]
    audio: Option<PathBuf>,

    /// mod-host TCP address.
    #[arg(long, default_value = "localhost:5555")]
    modhost: String,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let args = Args::parse();

    // Normalize listen address.
    let listen_addr = if args.addr.starts_with(':') {
        format!("0.0.0.0{}", args.addr)
    } else {
        args.addr.clone()
    };

    // 1. JACK MIDI (background). JACK may start later than the bridge, or restart.
    let jack = Arc::new(JackMidi::default());
    let (midi_tx, mut midi_rx) = mpsc::unbounded_channel();
    {
        let jack = jack.clone();
        let pattern = args.midi.clone();
        tokio::spawn(async move { jack.run("pedalboard-bridge", pattern, midi_tx).await });
    }

    // 2. Load audio config.
    let audio_engine = if let Some(ref audio_path) = args.audio {
        match AudioConfig::load(audio_path) {
            Ok(config) => {
                info!(
                    "Audio engine enabled: {} patches configured",
                    config.snapshots.len()
                );
                Some(AudioEngine::new(config))
            }
            Err(e) => {
                warn!("Audio config: {e} (audio disabled)");
                None
            }
        }
    } else {
        None
    };

    // 3. Shared bridge state.
    let mode = mode::Mode::at_start();
    info!("Mode at start: {}", mode.as_str());
    let bridge_state = Arc::new(Mutex::new(BridgeState {
        modhost: ModHostClient::disconnected(),
        audio_engine,
        mode,
        modui_owns_modhost: false,
        selected_snapshot: 0,
        sysex_tx: None,
        jack: jack.clone(),
    }));

    // 4. WebSocket channels.
    let (monitor_tx, _) = broadcast::channel::<Vec<u8>>(256);
    let (sysex_tx, _) = broadcast::channel::<Vec<u8>>(64);
    let (midi_out_tx, mut midi_out_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    let ws_state = Arc::new(WsState {
        midi_out_tx,
        monitor_tx: monitor_tx.clone(),
        sysex_tx: sysex_tx.clone(),
    });

    // Provide the SysEx channel to bridge state (for /deploy).
    {
        let mut state = bridge_state.lock().await;
        state.sysex_tx = Some(sysex_tx.clone());
        state.announce_mode();
    }

    // Forward MIDI output channel to JACK.
    let jack_for_output = jack.clone();
    tokio::spawn(async move {
        while let Some(data) = midi_out_rx.recv().await {
            jack_for_output.send(&data);
        }
    });

    // 5. MIDI processing task.
    let bridge_for_midi = bridge_state.clone();
    let monitor_tx_midi = monitor_tx.clone();
    let sysex_tx_midi = sysex_tx.clone();
    tokio::spawn(async move {
        let mut sysex_buf: Vec<u8> = Vec::new();

        while let Some(data) = midi_rx.recv().await {
            // Forward raw bytes to monitor clients.
            let _ = monitor_tx_midi.send(data.clone());

            // Assemble SysEx messages.
            for &b in &data {
                if b == 0xF0 {
                    sysex_buf = vec![b];
                } else if b == 0xF7 && !sysex_buf.is_empty() {
                    sysex_buf.push(b);
                    info!("MIDI IN:  {}", hex_encode(&sysex_buf));

                    // Gig mode SysEx from controller:
                    //   F0 7D 01 01 F7 → switch to gig
                    //   F0 7D 01 00 F7 → switch to studio
                    if let Some(target_mode) = mode::parse_gig_sysex(&sysex_buf) {
                        let bridge = bridge_for_midi.clone();
                        tokio::spawn(async move {
                            let mut state = bridge.lock().await;
                            if state.mode == target_mode {
                                return;
                            }
                            match target_mode {
                                mode::Mode::Gig => {
                                    let result = std::process::Command::new("sudo")
                                        .args(["systemctl", "isolate", "pedalboard-gig.target"])
                                        .status();
                                    match result {
                                        Ok(s) if s.success() => {
                                            state.set_mode(mode::Mode::Gig);
                                            info!("Mode: gig (triggered by controller SysEx)");
                                        }
                                        Ok(s) => {
                                            warn!("systemctl isolate gig failed: {}", s);
                                            state.announce_mode();
                                        }
                                        Err(e) => {
                                            warn!("systemctl isolate gig error: {e}");
                                            state.announce_mode();
                                        }
                                    }
                                }
                                mode::Mode::Studio => {
                                    // Remove nologin first — before isolate, unconditionally.
                                    let _ = std::process::Command::new("sudo")
                                        .args(["rm", "-f", "/etc/nologin", "/run/nologin"])
                                        .status();
                                    let result = std::process::Command::new("sudo")
                                        .args(["systemctl", "isolate", "pedalboard-dev.target"])
                                        .status();
                                    match result {
                                        Ok(s) if s.success() => {
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                1000,
                                            ))
                                            .await;
                                            state.set_mode(mode::Mode::Studio);
                                            info!("Mode: studio (triggered by controller SysEx)");
                                        }
                                        Ok(s) => {
                                            warn!("systemctl isolate dev failed: {}", s);
                                            state.announce_mode();
                                        }
                                        Err(e) => {
                                            warn!("systemctl isolate dev error: {e}");
                                            state.announce_mode();
                                        }
                                    }
                                }
                            }
                        });
                    } else {
                        let _ = sysex_tx_midi.send(sysex_buf.clone());
                    }

                    sysex_buf.clear();
                } else if !sysex_buf.is_empty() {
                    sysex_buf.push(b);
                }
            }

            // Detect Program Change and CC for audio engine.
            if data.len() >= 2 {
                let mut i = 0;
                while i < data.len() {
                    let status = data[i];
                    if status & 0x80 == 0 {
                        i += 1;
                        continue;
                    }
                    let msg_type = status & 0xF0;
                    let channel = (status & 0x0F) + 1;
                    if msg_type == 0xC0 && i + 1 < data.len() {
                        // Program Change → switch snapshot.
                        let program = data[i + 1] as usize;
                        let bridge = bridge_for_midi.clone();
                        tokio::spawn(async move {
                            bridge.lock().await.select_snapshot(program).await;
                        });
                        i += 2;
                    } else if msg_type == 0xB0 && i + 2 < data.len() {
                        // Control Change → expression pedal routing.
                        let cc = data[i + 1];
                        let value = data[i + 2];
                        let bridge = bridge_for_midi.clone();
                        tokio::spawn(async move {
                            let mut state = bridge.lock().await;
                            if !state.modhost.is_connected() {
                                return;
                            }
                            let BridgeState {
                                ref mut modhost,
                                ref mut audio_engine,
                                ..
                            } = *state;
                            if let Some(engine) = audio_engine.as_ref() {
                                let _ = engine.handle_cc(modhost, channel, cc, value).await;
                            }
                        });
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
            }
        }
    });

    // 6. mod-host connection (background).
    tokio::spawn(supervise_modhost(
        bridge_state.clone(),
        args.modhost.clone(),
    ));

    // 7. Build HTTP router and start listening.
    let app = Router::new()
        .route("/", get(handle_status))
        .route(
            "/raw",
            get(websocket::handle_raw).with_state(ws_state.clone()),
        )
        .route(
            "/monitor",
            get(websocket::handle_monitor).with_state(ws_state),
        )
        .route("/flash", get(flash::handle_check).post(flash::handle_flash))
        .route("/deploy", post(deploy::handle_deploy))
        .route("/mode", get(mode::handle_mode).post(mode::handle_mode))
        .with_state(bridge_state)
        .layer(tower_http::cors::CorsLayer::permissive());

    info!("pedalboard-bridge listening on {}", listen_addr);
    let listener = {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .expect("Failed to create socket");
        socket.set_reuse_address(true).expect("SO_REUSEADDR");
        let addr: std::net::SocketAddr = listen_addr.parse().expect("Invalid listen address");
        socket.bind(&addr.into()).expect("Failed to bind");
        socket.listen(128).expect("Failed to listen");
        socket.set_nonblocking(true).expect("set_nonblocking");
        tokio::net::TcpListener::from_std(socket.into()).expect("Failed to create tokio listener")
    };
    axum::serve(listener, app).await.unwrap();
}

/// Keep the mod-host connection alive and load the rig on every new connection,
/// unless MOD UI controls mod-host.
async fn supervise_modhost(bridge: Arc<Mutex<BridgeState>>, addr: String) {
    let mut failed = false;
    loop {
        let modui_running = modui::service_running().await;
        let idle = {
            let mut state = bridge.lock().await;
            if state.modui_owns_modhost != modui_running {
                let owner = if modui_running {
                    "MOD UI"
                } else {
                    "the bridge"
                };
                info!("mod-host is controlled by {owner}");
                state.modui_owns_modhost = modui_running;
            }
            if modui_running {
                // Closes the connection, so that mod-host serves MOD UI.
                state.modhost = ModHostClient::disconnected();
                if let Some(engine) = &mut state.audio_engine {
                    engine.reset();
                }
                true
            } else {
                // Notices a restarted mod-host: a failed command drops the connection.
                state.modhost.is_connected() && {
                    let _ = state.modhost.cpu_load().await;
                    state.modhost.is_connected()
                }
            }
        };
        if idle {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            continue;
        }

        // May wait for another client to leave, so the state must not be locked.
        match ModHostClient::connect(&addr).await {
            Ok(client) => {
                failed = false;
                // MOD UI may have been started while this was waiting.
                if modui::service_running().await {
                    continue;
                }
                info!("mod-host connected: {addr}");
                let mut state = bridge.lock().await;
                state.modhost = client;
                if let Some(engine) = &mut state.audio_engine {
                    engine.reset();
                }
                let index = state.selected_snapshot;
                state.select_snapshot(index).await;
            }
            Err(e) => {
                if !failed {
                    warn!("mod-host: {e} (no audio, will retry)");
                }
                failed = true;
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
}

async fn handle_status(
    State(state): State<Arc<Mutex<BridgeState>>>,
) -> axum::Json<serde_json::Value> {
    let bridge = state.lock().await;

    let midi_info = bridge.jack.connection_info();

    let audio = bridge.audio_engine.as_ref().map(|engine| {
        serde_json::json!({
            "active_snapshot": engine.active_snapshot_name(),
            "snapshots": engine.config.snapshots.len(),
            "plugins": engine.loaded_plugins(),
            "plugins_configured": engine.config.plugins.len(),
        })
    });

    axum::Json(serde_json::json!({
        "version": format!("{}-{}", env!("CARGO_PKG_VERSION"), env!("GIT_HASH")),
        "mode": bridge.mode.as_str(),
        "jack": { "connected": bridge.jack.is_available() },
        "midi": {
            "connected": midi_info.input_port.is_some() || midi_info.output_port.is_some(),
            "input": midi_info.input_port,
            "output": midi_info.output_port,
        },
        "modhost": {
            "connected": bridge.modhost.is_connected(),
            "owner": if bridge.modui_owns_modhost { "modui" } else { "bridge" },
        },
        "audio": audio,
    }))
}

fn hex_encode(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}
