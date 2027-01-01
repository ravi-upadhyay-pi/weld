#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::UnixStream;

use anyhow::Result;
#[cfg(unix)]
use anyhow::anyhow;
#[cfg(unix)]
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;
#[cfg(unix)]
use serde::de::DeserializeOwned;

#[cfg(unix)]
use crate::cli::progress::UiEvent;
use crate::model::CommandOutput;

#[cfg(unix)]
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Persisted metadata identifying a live workspace daemon process, socket, and environment fingerprint.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonMeta {
    pub pid: u32,
    pub exe_path: String,
    pub exe_mtime_secs: u64,
    pub exe_mtime_nanos: u32,
    pub exe_size: u64,
    pub version: String,
    pub socket_path: String,
    pub env_fingerprint: String,
}

/// Prepared executable invocation returned by `weld run` builds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedRun {
    pub program: String,
    pub fixed_args: Vec<String>,
    pub run_args: Vec<String>,
    pub watch_notify: bool,
}

/// Request sent from the thin CLI client to the resident workspace daemon.
#[cfg(unix)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientRequest {
    Run {
        cli_args: Vec<String>,
        cwd: String,
        stream_events: bool,
    },
    Status,
    Stop,
    Flush,
    WaitChanges {
        debounce_ms: u64,
    },
}

/// Streamed response frame emitted by the resident workspace daemon.
#[cfg(unix)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerFrame {
    Event(UiEvent),
    Finished(CommandResponse),
    Flushed(bool),
    WatchChanged,
    Shutdown,
}

/// Final response payload returned once a daemon command completes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResponse {
    pub ok: bool,
    pub exit_code: u8,
    pub output_json: Option<String>,
    pub run_exec: Option<PreparedRun>,
    pub daemon_pid: u32,
    pub error: Option<String>,
}

impl CommandResponse {
    /// Builds a successful daemon response with optional serialized payload text.
    #[cfg(unix)]
    pub fn ok(daemon_pid: u32, output_json: Option<String>) -> Self {
        Self {
            ok: true,
            exit_code: 0,
            output_json,
            run_exec: None,
            daemon_pid,
            error: None,
        }
    }

    /// Builds a failing daemon response with explicit exit status and error text.
    #[cfg(unix)]
    pub fn err(daemon_pid: u32, exit_code: u8, error: String) -> Self {
        Self {
            ok: false,
            exit_code,
            output_json: None,
            run_exec: None,
            daemon_pid,
            error: Some(error),
        }
    }

    /// Builds a daemon response from a completed `CommandOutput` and optional prepared `run` payload.
    #[cfg(unix)]
    pub fn from_output(
        daemon_pid: u32,
        output: CommandOutput,
        run_exec: Option<PreparedRun>,
    ) -> Self {
        let exit_code = if output.ok {
            0
        } else {
            output
                .run_exit_code
                .map_or(1, |code| code.clamp(1, 255) as u8)
        };
        let output_json = match serde_json::to_string(&output) {
            Ok(json) => Some(json),
            Err(err) => {
                return Self::err(daemon_pid, 1, format!("serialize command output: {err}"));
            }
        };
        Self {
            ok: output.ok,
            exit_code,
            output_json,
            run_exec,
            daemon_pid,
            error: output.error,
        }
    }

    /// Decodes the embedded `CommandOutput` JSON payload, if present.
    pub fn decode_output(&self) -> Result<Option<CommandOutput>> {
        self.output_json
            .as_deref()
            .map(|raw| serde_json::from_str(raw).map_err(Into::into))
            .transpose()
    }
}

#[cfg(unix)]
pub(super) fn write_frame<T: Serialize>(stream: &mut UnixStream, value: &T) -> Result<()> {
    let mut frame = postcard::to_extend(value, vec![0u8; 4]).map_err(|err| anyhow!("{err}"))?;
    let payload_len = frame.len() - 4;
    if payload_len > MAX_FRAME_BYTES {
        bail!("daemon frame exceeds maximum size ({payload_len} bytes)");
    }
    frame[..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    stream.write_all(&frame)?;
    Ok(())
}

#[cfg(unix)]
pub(super) fn read_frame<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        bail!("daemon frame exceeds maximum size ({len} bytes)");
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    postcard::from_bytes(&payload).map_err(|err| anyhow!("decode daemon frame: {err}"))
}
