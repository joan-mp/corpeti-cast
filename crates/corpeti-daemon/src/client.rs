//! Async Unix Domain Socket client for talking to `corpeti-castd` from CLI & GUI.

use anyhow::{Context, Result};
use corpeti_core::{default_ipc_socket_path, DaemonRequest, DaemonResponse};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[derive(Debug, Clone)]
pub struct DaemonClient {
    socket_path: PathBuf,
}

impl Default for DaemonClient {
    fn default() -> Self {
        Self::new(None)
    }
}

impl DaemonClient {
    pub fn new(socket_path: Option<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.unwrap_or_else(default_ipc_socket_path),
        }
    }

    pub async fn request(&self, req: &DaemonRequest) -> Result<DaemonResponse> {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .with_context(|| {
                format!(
                    "Could not connect to corpeti-castd at {} (is the daemon running?)",
                    self.socket_path.display()
                )
            })?;
        let (rh, mut wh) = stream.into_split();
        let mut payload = serde_json::to_string(req)?;
        payload.push('\n');
        wh.write_all(payload.as_bytes()).await?;
        wh.flush().await?;

        let mut reader = BufReader::new(rh);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let resp: DaemonResponse = serde_json::from_str(line.trim())?;
        Ok(resp)
    }
}
