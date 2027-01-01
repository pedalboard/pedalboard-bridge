//! MOD UI controls mod-host while its service is running (ADR 007), because
//! mod-host serves only one client. The bridge then switches snapshots through
//! MOD UI's HTTP API.

use std::collections::HashMap;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::timeout;

/// MOD UI's web server (see pedalboard-modui.service).
pub const ADDR: &str = "localhost:8888";

const SERVICE: &str = "pedalboard-modui.service";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("MOD UI: {0}")]
    Io(#[from] std::io::Error),
    #[error("MOD UI does not answer")]
    Timeout,
    #[error("MOD UI: unexpected response to {0}")]
    InvalidResponse(String),
    #[error("the pedalboard open in MOD UI has no snapshot '{0}'")]
    NoSnapshot(String),
    #[error("MOD UI could not load snapshot '{0}'")]
    LoadFailed(String),
}

/// Whether the MOD UI service is running or about to run.
///
/// False if that can't be determined, e.g. without systemd.
pub async fn service_running() -> bool {
    match Command::new("systemctl")
        .args(["is-active", SERVICE])
        .output()
        .await
    {
        Ok(output) => is_running(&String::from_utf8_lossy(&output.stdout)),
        Err(_) => false,
    }
}

/// "activating" includes waiting for an automatic restart after a crash.
fn is_running(state: &str) -> bool {
    matches!(state.trim(), "active" | "activating" | "reloading")
}

/// Load the snapshot with this name in the pedalboard open in MOD UI.
pub async fn load_snapshot(addr: &str, name: &str) -> Result<(), Error> {
    let snapshots: HashMap<String, String> = get(addr, "/snapshot/list").await?;
    let id = snapshots
        .iter()
        .find(|(_, n)| n.as_str() == name)
        .and_then(|(id, _)| id.parse::<u32>().ok())
        .ok_or_else(|| Error::NoSnapshot(name.to_string()))?;

    if get(addr, &format!("/snapshot/load?id={id}")).await? {
        Ok(())
    } else {
        Err(Error::LoadFailed(name.to_string()))
    }
}

/// GET a JSON value.
async fn get<T: serde::de::DeserializeOwned>(addr: &str, path: &str) -> Result<T, Error> {
    let response = timeout(Duration::from_secs(5), request(addr, path))
        .await
        .map_err(|_| Error::Timeout)??;

    let invalid = || Error::InvalidResponse(path.to_string());
    let (head, body) = response.split_once("\r\n\r\n").ok_or_else(invalid)?;
    if head.split_whitespace().nth(1) != Some("200") {
        return Err(invalid());
    }
    serde_json::from_str(body).map_err(|_| invalid())
}

/// HTTP/1.0, so that the response is not chunked and ends with the connection.
async fn request(addr: &str, path: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(addr).await?;
    stream
        .write_all(format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n").as_bytes())
        .await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    Ok(String::from_utf8_lossy(&response).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    /// Answers one request per response and returns the requested paths.
    async fn serve(responses: Vec<&'static str>) -> (String, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let mut paths = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                paths.push(request.split(' ').nth(1).unwrap().to_string());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            paths
        });
        (addr, server)
    }

    const LIST: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n\
                        {\"0\": \"Lead\", \"1\": \"Crunch\", \"3\": \"Clean\"}";

    #[tokio::test]
    async fn loads_snapshot_by_name() {
        let (addr, server) = serve(vec![LIST, "HTTP/1.1 200 OK\r\n\r\ntrue"]).await;
        load_snapshot(&addr, "Clean").await.unwrap();
        assert_eq!(
            server.await.unwrap(),
            ["/snapshot/list", "/snapshot/load?id=3"]
        );
    }

    #[tokio::test]
    async fn unknown_snapshot_is_not_loaded() {
        let (addr, server) = serve(vec![LIST]).await;
        let result = load_snapshot(&addr, "Solo").await;
        assert!(matches!(result, Err(Error::NoSnapshot(name)) if name == "Solo"));
        assert_eq!(server.await.unwrap(), ["/snapshot/list"]);
    }

    #[tokio::test]
    async fn refused_snapshot_is_an_error() {
        let (addr, _server) = serve(vec![LIST, "HTTP/1.1 200 OK\r\n\r\nfalse"]).await;
        let result = load_snapshot(&addr, "Lead").await;
        assert!(matches!(result, Err(Error::LoadFailed(_))));
    }

    #[tokio::test]
    async fn http_error_is_an_error() {
        let (addr, _server) = serve(vec!["HTTP/1.1 500 Internal Server Error\r\n\r\n{}"]).await;
        let result = load_snapshot(&addr, "Lead").await;
        assert!(matches!(result, Err(Error::InvalidResponse(_))));
    }

    #[test]
    fn service_states() {
        for state in ["active\n", "activating\n", "reloading\n"] {
            assert!(is_running(state), "{state}");
        }
        for state in ["inactive\n", "deactivating\n", "failed\n", "unknown\n", ""] {
            assert!(!is_running(state), "{state}");
        }
    }
}
