use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tracing::warn;

/// Errors returned by the mod-host client.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("connection failed: {0}")]
    Connect(#[from] std::io::Error),
    #[error("mod-host error {code}: {message}")]
    ModHost { code: i32, message: String },
    #[error("timeout waiting for response")]
    Timeout,
    #[error("invalid response: {0}")]
    InvalidResponse(String),
    #[error("not connected")]
    NotConnected,
}

/// A TCP client for the mod-host LV2 plugin host.
///
/// mod-host protocol:
/// - Commands are newline-terminated UTF-8 strings.
/// - Responses are null-byte terminated: `resp <status> [value]\0`
/// - Only one client at a time; further clients wait in the queue.
/// - With a feedback port (`-f`, always control port + 1 like MOD UI expects),
///   mod-host reads no command until a client has connected to that port too.
pub struct ModHostClient {
    stream: Option<TcpStream>,
    timeout: Duration,
}

/// Parsed response from mod-host.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: i32,
    pub value: Option<String>,
}

impl ModHostClient {
    /// Connect to mod-host at the given address (e.g., "localhost:5555").
    ///
    /// Returns once mod-host has answered a first command. While another client
    /// (e.g. MOD UI) is being served this waits, so do not hold locks here.
    pub async fn connect(addr: &str) -> Result<Self, Error> {
        let stream = TcpStream::connect(addr).await?;
        connect_feedback(&stream).await?;

        let mut client = Self {
            stream: Some(stream),
            timeout: Duration::from_secs(30),
        };
        // Wait without a limit: mod-host would still process the commands of a
        // connection that was given up while queued.
        {
            let handshake = client.exchange("cpu_load");
            tokio::pin!(handshake);
            match timeout(Duration::from_secs(5), &mut handshake).await {
                Ok(result) => result?,
                Err(_) => {
                    warn!("mod-host does not answer, probably serving another client; waiting");
                    handshake.await?
                }
            };
        }
        Ok(client)
    }

    /// Create a disconnected client (until connected, or while MOD UI controls mod-host).
    pub fn disconnected() -> Self {
        Self {
            stream: None,
            timeout: Duration::from_secs(30),
        }
    }

    /// Returns true if this client has an active connection.
    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// Set the response timeout (default: 30s, needed for heavy plugin loads).
    pub fn set_timeout(&mut self, duration: Duration) {
        self.timeout = duration;
    }

    /// Send a raw command and return the parsed response.
    ///
    /// Drops the connection on a timeout or I/O error: a late response would
    /// otherwise be taken for the answer to the next command.
    pub async fn send(&mut self, command: &str) -> Result<Response, Error> {
        let result = match timeout(self.timeout, self.exchange(command)).await {
            Ok(result) => result,
            Err(_) => Err(Error::Timeout),
        };
        if matches!(result, Err(Error::Timeout | Error::Connect(_))) {
            self.stream = None;
        }
        result
    }

    async fn exchange(&mut self, command: &str) -> Result<Response, Error> {
        let stream = self.stream.as_mut().ok_or(Error::NotConnected)?;

        stream.write_all(format!("{command}\n").as_bytes()).await?;

        let mut buf = Vec::with_capacity(256);
        while !buf.contains(&0) {
            let mut chunk = [0u8; 4096];
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Err(Error::Connect(std::io::ErrorKind::UnexpectedEof.into()));
            }
            buf.extend_from_slice(&chunk[..n]);
        }

        // Strip null terminator and parse.
        let raw = String::from_utf8_lossy(&buf)
            .trim_end_matches('\0')
            .trim()
            .to_string();

        Self::parse_response(&raw)
    }

    fn parse_response(raw: &str) -> Result<Response, Error> {
        let raw = raw.trim();
        if !raw.starts_with("resp ") {
            return Err(Error::InvalidResponse(raw.to_string()));
        }

        let rest = &raw[5..];
        let mut parts = rest.splitn(2, ' ');

        let status: i32 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| Error::InvalidResponse(raw.to_string()))?;

        let value = parts.next().map(|s| s.to_string());

        if status < 0 {
            return Err(Error::ModHost {
                code: status,
                message: error_message(status).to_string(),
            });
        }

        Ok(Response { status, value })
    }

    // --- High-level commands ---

    /// Add an LV2 plugin instance.
    pub async fn add_plugin(&mut self, uri: &str, instance_id: u32) -> Result<(), Error> {
        self.send(&format!("add {uri} {instance_id}")).await?;
        Ok(())
    }

    /// Remove a plugin instance.
    pub async fn remove_plugin(&mut self, instance_id: u32) -> Result<(), Error> {
        self.send(&format!("remove {instance_id}")).await?;
        Ok(())
    }

    /// Remove all plugin instances.
    pub async fn remove_all(&mut self) -> Result<(), Error> {
        self.send("remove -1").await?;
        Ok(())
    }

    /// Load a preset by URI onto a plugin instance.
    pub async fn preset_load(&mut self, instance_id: u32, preset_uri: &str) -> Result<(), Error> {
        self.send(&format!("preset_load {instance_id} {preset_uri}"))
            .await?;
        Ok(())
    }

    /// Set a parameter value on a plugin instance.
    pub async fn param_set(
        &mut self,
        instance_id: u32,
        symbol: &str,
        value: f64,
    ) -> Result<(), Error> {
        self.send(&format!("param_set {instance_id} {symbol} {value}"))
            .await?;
        Ok(())
    }

    /// Get a parameter value from a plugin instance.
    pub async fn param_get(&mut self, instance_id: u32, symbol: &str) -> Result<f64, Error> {
        let resp = self
            .send(&format!("param_get {instance_id} {symbol}"))
            .await?;
        resp.value
            .as_deref()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| Error::InvalidResponse("missing value".into()))
    }

    /// Toggle bypass on a plugin instance.
    pub async fn bypass(&mut self, instance_id: u32, bypassed: bool) -> Result<(), Error> {
        let val = if bypassed { 1 } else { 0 };
        self.send(&format!("bypass {instance_id} {val}")).await?;
        Ok(())
    }

    /// Connect two JACK ports.
    pub async fn connect_ports(&mut self, from: &str, to: &str) -> Result<(), Error> {
        self.send(&format!("connect {from} {to}")).await?;
        Ok(())
    }

    /// Disconnect two JACK ports.
    pub async fn disconnect_ports(&mut self, from: &str, to: &str) -> Result<(), Error> {
        self.send(&format!("disconnect {from} {to}")).await?;
        Ok(())
    }

    /// Register an LV2 bundle (makes presets available for preset_load).
    pub async fn bundle_add(&mut self, path: &str) -> Result<(), Error> {
        self.send(&format!("bundle_add {path}")).await?;
        Ok(())
    }

    /// Unregister an LV2 bundle.
    pub async fn bundle_remove(&mut self, path: &str) -> Result<(), Error> {
        self.send(&format!("bundle_remove {path} \"\"")).await?;
        Ok(())
    }

    /// Get current JACK CPU load.
    pub async fn cpu_load(&mut self) -> Result<f64, Error> {
        let resp = self.send("cpu_load").await?;
        resp.value
            .as_deref()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| Error::InvalidResponse("missing cpu_load value".into()))
    }
}

/// Open the feedback port and discard what mod-host sends there.
///
/// The task ends when mod-host closes the port, which it does together with the
/// control connection. Closing it earlier would break mod-host's writes.
async fn connect_feedback(control: &TcpStream) -> Result<(), Error> {
    let mut addr = control.peer_addr()?;
    addr.set_port(addr.port() + 1);
    match TcpStream::connect(addr).await {
        Ok(mut feedback) => {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut feedback, &mut tokio::io::sink()).await;
            });
            Ok(())
        }
        // mod-host was started without a feedback port.
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn error_message(code: i32) -> &'static str {
    match code {
        -1 => "instance invalid",
        -2 => "instance already exists",
        -3 => "instance does not exist",
        -4 => "instance unlicensed",
        -101 => "invalid LV2 URI",
        -102 => "LV2 instantiation failed",
        -103 => "invalid parameter symbol",
        -104 => "invalid preset URI",
        -105 => "can't load state",
        -201 => "JACK client creation failed",
        -202 => "JACK client activation failed",
        -203 => "JACK client deactivation failed",
        -204 => "JACK port register failed",
        -205 => "JACK port connection failed",
        -206 => "JACK port disconnection failed",
        -207 => "JACK value out of range",
        -901 => "memory allocation failed",
        -902 => "invalid operation",
        _ => "unknown error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// Two listeners on neighbouring ports, like `mod-host -p N -f N+1`.
    async fn listeners() -> (TcpListener, TcpListener, String) {
        loop {
            let control = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = control.local_addr().unwrap();
            let Some(port) = addr.port().checked_add(1) else {
                continue;
            };
            if let Ok(feedback) = TcpListener::bind(("127.0.0.1", port)).await {
                return (control, feedback, addr.to_string());
            }
        }
    }

    /// Answer every command until the client leaves or sends "hang".
    async fn serve(stream: &mut TcpStream) {
        let mut buf = [0u8; 1024];
        while let Ok(n) = stream.read(&mut buf).await {
            if n == 0 {
                return;
            }
            if !buf.starts_with(b"hang") {
                stream.write_all(b"resp 0 1.5\0").await.unwrap();
            }
        }
    }

    /// Same order as mod-host: one client at a time, no command is read before
    /// the feedback port is connected.
    fn spawn_modhost(control: TcpListener, feedback: TcpListener) {
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = control.accept().await.unwrap();
                let (_feedback, _) = feedback.accept().await.unwrap();
                serve(&mut stream).await;
            }
        });
    }

    #[tokio::test]
    async fn connects_when_modhost_waits_for_feedback_port() {
        let (control, feedback, addr) = listeners().await;
        spawn_modhost(control, feedback);
        let connect = ModHostClient::connect(&addr);
        let mut client = timeout(Duration::from_secs(2), connect)
            .await
            .expect("feedback port not opened")
            .unwrap();
        assert_eq!(client.cpu_load().await.unwrap(), 1.5);
    }

    #[tokio::test]
    async fn connects_without_feedback_port() {
        let (control, feedback, addr) = listeners().await;
        drop(feedback);
        tokio::spawn(async move {
            let (mut stream, _) = control.accept().await.unwrap();
            serve(&mut stream).await;
        });
        assert!(ModHostClient::connect(&addr).await.unwrap().is_connected());
    }

    #[tokio::test]
    async fn second_client_waits_for_the_first() {
        let (control, feedback, addr) = listeners().await;
        spawn_modhost(control, feedback);
        let first = ModHostClient::connect(&addr).await.unwrap();
        let second = tokio::spawn(async move { ModHostClient::connect(&addr).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!second.is_finished());
        drop(first);
        let second = timeout(Duration::from_secs(2), second).await.unwrap();
        assert!(second.unwrap().unwrap().is_connected());
    }

    #[tokio::test]
    async fn timeout_drops_the_connection() {
        let (control, feedback, addr) = listeners().await;
        spawn_modhost(control, feedback);
        let mut client = ModHostClient::connect(&addr).await.unwrap();
        client.set_timeout(Duration::from_millis(50));
        assert!(matches!(client.send("hang").await, Err(Error::Timeout)));
        assert!(!client.is_connected());
    }
}
