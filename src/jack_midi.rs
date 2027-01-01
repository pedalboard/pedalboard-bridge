use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jack::{Client, ClientOptions, MidiIn, MidiOut, Port, PortFlags, PortId, ProcessScope};
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};

/// Messages received from the JACK MIDI input port.
pub type MidiMessage = Vec<u8>;

const MIDI_TYPE: &str = "8 bit raw midi";

/// Pause between attempts to reach the JACK server.
const RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// MIDI port connection state (queryable from status endpoint).
#[derive(Debug, Clone, Default)]
pub struct MidiConnectionInfo {
    pub input_port: Option<String>,
    pub output_port: Option<String>,
}

/// MIDI through JACK. Waits for the JACK server and reconnects when it restarts.
#[derive(Default)]
pub struct JackMidi {
    /// Queue for outgoing messages, `None` while there is no JACK server.
    out_tx: Mutex<Option<mpsc::UnboundedSender<MidiMessage>>>,
    /// Current MIDI connection state (for the status endpoint).
    connection_info: Mutex<MidiConnectionInfo>,
    /// Sent to the device each time it is connected.
    greeting: Mutex<MidiMessage>,
}

/// An active client of a running JACK server.
struct Connection {
    async_client: jack::AsyncClient<PortNotifier, JackProcess>,
    client_name: String,
    /// Fires when JACK ports are registered, unregistered, connected or disconnected.
    port_change: Arc<Notify>,
    /// Set when the JACK server has stopped.
    server_gone: Arc<AtomicBool>,
}

/// Notification handler — signals when ports change.
struct PortNotifier {
    port_change: Arc<Notify>,
    server_gone: Arc<AtomicBool>,
}

impl jack::NotificationHandler for PortNotifier {
    // Only async-signal-safe operations are allowed here.
    unsafe fn shutdown(&mut self, _: jack::ClientStatus, _: &str) {
        self.server_gone.store(true, Ordering::Relaxed);
    }

    fn port_registration(&mut self, _: &Client, _port_id: PortId, _is_registered: bool) {
        self.port_change.notify_one();
    }

    fn ports_connected(&mut self, _: &Client, _a: PortId, _b: PortId, _are_connected: bool) {
        self.port_change.notify_one();
    }
}

/// Process handler — reads/writes MIDI in the realtime callback.
struct JackProcess {
    in_port: Port<MidiIn>,
    out_port: Port<MidiOut>,
    data_tx: mpsc::UnboundedSender<MidiMessage>,
    out_rx: Mutex<mpsc::UnboundedReceiver<MidiMessage>>,
}

impl jack::ProcessHandler for JackProcess {
    fn process(&mut self, _client: &Client, scope: &ProcessScope) -> jack::Control {
        // Read MIDI input events.
        for event in self.in_port.iter(scope) {
            let data = event.bytes.to_vec();
            let _ = self.data_tx.send(data);
        }

        // Write pending MIDI output events.
        let mut out_writer = self.out_port.writer(scope);
        if let Ok(ref mut rx) = self.out_rx.lock() {
            while let Ok(msg) = rx.try_recv() {
                let raw = jack::RawMidi {
                    time: 0,
                    bytes: &msg,
                };
                if out_writer.write(&raw).is_err() {
                    // Buffer full — drop message.
                }
            }
        }

        jack::Control::Continue
    }
}

impl JackMidi {
    /// Stay connected to JACK and to the MIDI ports that match the pattern.
    /// Incoming messages are sent to `data_tx`.
    pub async fn run(
        &self,
        client_name: &'static str,
        pattern: Option<String>,
        data_tx: mpsc::UnboundedSender<MidiMessage>,
    ) {
        let mut waiting = false;
        loop {
            let data_tx = data_tx.clone();
            let opened =
                tokio::task::spawn_blocking(move || Connection::open(client_name, data_tx))
                    .await
                    .expect("opening the JACK client panicked");

            let (connection, out_tx) = match opened {
                Ok(opened) => opened,
                Err(e) => {
                    if !waiting {
                        warn!("JACK is not available: {e} (no MIDI, will retry)");
                    }
                    waiting = true;
                    tokio::time::sleep(RETRY_INTERVAL).await;
                    continue;
                }
            };
            waiting = false;
            info!(
                "JACK MIDI client '{}' active (ports: midi_in, midi_out)",
                connection.client_name
            );

            *self.out_tx.lock().unwrap() = Some(out_tx);
            connection
                .keep_ports_connected(pattern.as_deref(), self)
                .await;
            *self.out_tx.lock().unwrap() = None;
            *self.connection_info.lock().unwrap() = MidiConnectionInfo::default();

            warn!("JACK has stopped");
            let _ = tokio::task::spawn_blocking(move || drop(connection)).await;
        }
    }

    /// Whether there is a JACK server.
    pub fn is_available(&self) -> bool {
        self.out_tx.lock().unwrap().is_some()
    }

    /// Query the current MIDI port connection state.
    pub fn connection_info(&self) -> MidiConnectionInfo {
        self.connection_info.lock().unwrap().clone()
    }

    /// Send this message now, and again each time the device is connected.
    pub fn announce(&self, data: &[u8]) {
        *self.greeting.lock().unwrap() = data.to_vec();
        self.send(data);
    }

    /// Queue a MIDI message for output on the next process cycle.
    /// Dropped while there is no JACK server.
    pub fn send(&self, data: &[u8]) {
        if let Some(out_tx) = &*self.out_tx.lock().unwrap() {
            let _ = out_tx.send(data.to_vec());
        }
    }
}

impl Connection {
    /// Create and activate a JACK client. Also returns the queue for outgoing messages.
    fn open(
        client_name: &str,
        data_tx: mpsc::UnboundedSender<MidiMessage>,
    ) -> Result<(Self, mpsc::UnboundedSender<MidiMessage>), jack::Error> {
        // JACK logs several errors for each attempt without a server.
        jack::set_logger(jack::LoggerType::None);
        let (client, _status) = Client::new(client_name, ClientOptions::default())?;
        jack::set_logger(jack::LoggerType::default());

        let in_port = client.register_port("midi_in", MidiIn::default())?;
        let out_port = client.register_port("midi_out", MidiOut::default())?;

        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let port_change = Arc::new(Notify::new());
        let server_gone = Arc::new(AtomicBool::new(false));

        let notifier = PortNotifier {
            port_change: port_change.clone(),
            server_gone: server_gone.clone(),
        };
        let process = JackProcess {
            in_port,
            out_port,
            data_tx,
            out_rx: Mutex::new(out_rx),
        };
        let async_client = client.activate_async(notifier, process)?;
        let client_name = async_client.as_client().name().to_string();

        Ok((
            Self {
                async_client,
                client_name,
                port_change,
                server_gone,
            },
            out_tx,
        ))
    }

    /// Find MIDI ports matching a pattern in their aliases.
    /// Returns (capture_port_name, playback_port_name).
    fn find_ports_by_alias(&self, pattern: &str) -> (String, String) {
        let client = self.async_client.as_client();
        let lower_pattern = pattern.to_lowercase();

        let mut capture_port = String::new();
        let mut playback_port = String::new();

        // MIDI output ports = device capture (we receive from these).
        for port_name in client.ports(None, Some(MIDI_TYPE), PortFlags::IS_OUTPUT) {
            if let Some(port) = client.port_by_name(&port_name)
                && let Ok(aliases) = port.aliases()
                && aliases
                    .iter()
                    .any(|a| a.to_lowercase().contains(&lower_pattern))
            {
                capture_port = port_name;
                break;
            }
        }

        // MIDI input ports = device playback (we send to these).
        for port_name in client.ports(None, Some(MIDI_TYPE), PortFlags::IS_INPUT) {
            if let Some(port) = client.port_by_name(&port_name)
                && let Ok(aliases) = port.aliases()
                && aliases
                    .iter()
                    .any(|a| a.to_lowercase().contains(&lower_pattern))
            {
                playback_port = port_name;
                break;
            }
        }

        (capture_port, playback_port)
    }

    /// Whether our own port is connected to another port.
    fn is_connected(&self, own_port: &str, other: &str) -> bool {
        self.async_client
            .as_client()
            .port_by_name(own_port)
            .is_some_and(|port| port.is_connected_to(other).unwrap_or(false))
    }

    /// Connect two ports by name.
    fn connect(&self, from: &str, to: &str) -> bool {
        self.async_client
            .as_client()
            .connect_ports_by_name(from, to)
            .is_ok()
    }

    /// Connect our ports to the matching device until the JACK server stops.
    ///
    /// Uses JACK's callbacks for instant detection when the device appears or
    /// disappears, or when another client removes the connection: mod-host
    /// disconnects all MIDI devices when MOD UI starts. Falls back to a 10s poll
    /// as safety net.
    async fn keep_ports_connected(&self, pattern: Option<&str>, midi: &JackMidi) {
        let in_target = format!("{}:midi_in", self.client_name);
        let out_source = format!("{}:midi_out", self.client_name);
        let mut connected = MidiConnectionInfo::default();

        loop {
            // Small delay to let JACK finish registering all ports for a device.
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.server_gone.load(Ordering::Relaxed) {
                return;
            }

            if let Some(pattern) = pattern {
                let (capture, playback) = self.find_ports_by_alias(pattern);

                // Ask JACK instead of remembering: others can remove connections.
                let mut now = MidiConnectionInfo::default();
                if !capture.is_empty() {
                    if self.is_connected(&in_target, &capture) {
                        now.input_port = Some(capture);
                    } else if self.connect(&capture, &in_target) {
                        info!("MIDI auto-connected: {} → {}", capture, in_target);
                        now.input_port = Some(capture);
                    }
                }
                if !playback.is_empty() {
                    if self.is_connected(&out_source, &playback) {
                        now.output_port = Some(playback);
                    } else if self.connect(&out_source, &playback) {
                        info!("MIDI auto-connected: {} → {}", out_source, playback);
                        now.output_port = Some(playback);
                        let greeting = midi.greeting.lock().unwrap().clone();
                        midi.send(&greeting);
                    }
                }

                if connected.input_port.is_some() && now.input_port.is_none() {
                    info!("MIDI input disconnected (waiting for reconnect...)");
                }
                if connected.output_port.is_some() && now.output_port.is_none() {
                    info!("MIDI output disconnected (waiting for reconnect...)");
                }
                connected = now;
                *midi.connection_info.lock().unwrap() = connected.clone();
            }

            // Wait for a port change, the safety net, or the end of the server.
            let _ = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::select! {
                    _ = self.port_change.notified() => {}
                    _ = self.wait_server_gone() => {}
                }
            })
            .await;
        }
    }

    /// The shutdown callback may only set a flag, so this has to poll it.
    async fn wait_server_gone(&self) {
        while !self.server_gone.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}
