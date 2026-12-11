//! Local control interface of the routing daemon on a Unix domain socket.
//!
//! The protocol (JSON lines) is defined in [kira_r2kad::domain::control].
//! Requests are passed to the R²/KAD instance as [ApiEvent]s.

use std::{
    io,
    os::unix::fs::{
        FileTypeExt,
        PermissionsExt,
    },
    path::PathBuf,
    time::Duration,
};

use kira_r2kad::{
    domain::{
        NodeId,
        control::{
            ControlRequest,
            ControlResponse,
        },
        protocol_event::DebugEvent,
    },
    use_cases::ApiEvent,
};
use tokio::{
    io::{
        AsyncBufReadExt,
        AsyncWrite,
        AsyncWriteExt,
        BufReader,
    },
    net::{
        UnixListener,
        UnixStream,
    },
    sync::mpsc,
    time::timeout,
};

/// How long a request waits for the answer of the R²/KAD instance.
///
/// Requests are only processed when no protocol messages are pending,
/// so they may take long while the network converges.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration of the control interface.
#[derive(Debug, Clone)]
pub struct ControlConfig {
    /// Path of the Unix domain socket.
    pub path: PathBuf,
    /// The [NodeId] of the node.
    pub node_id: NodeId,
    /// The bucket size of the routing table.
    pub bucket_size: usize,
    /// The /16 prefix of NodeIPs.
    pub node_ip_prefix: String,
    /// The /16 prefix of KeyIPs.
    pub key_ip_prefix: String,
    /// Whether the node routes packets to KeyIPs (key-based routing).
    pub key_routing: bool,
}

/// Binds the socket of the control interface.
///
/// A socket left behind by a previous instance is removed,
/// any other file at the path is an error.
pub fn bind(path: &PathBuf) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is no socket", path.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    // only the owner and its group may control the routing daemon
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    Ok(listener)
}

/// Serves the control interface until the R²/KAD instance stops.
pub async fn serve(
    listener: UnixListener,
    config: ControlConfig,
    sender: mpsc::Sender<DebugEvent>,
) {
    log::info!(target: "control", "Serving control interface on {}", config.path.display());
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                log::error!(target: "control", "Accepting control connection failed: {e}");
                continue;
            }
        };
        if sender.is_closed() {
            break;
        }
        let config = config.clone();
        let sender = sender.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_connection(stream, &config, &sender).await {
                log::debug!(target: "control", "Control connection closed: {e}");
            }
        });
    }
}

async fn write_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &impl serde::Serialize,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line).await
}

/// Passes the API event to the R²/KAD instance and waits for its answer.
async fn ask<T>(
    sender: &mpsc::Sender<DebugEvent>,
    event: impl FnOnce(mpsc::UnboundedSender<T>) -> ApiEvent,
) -> Result<T, String> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    sender
        .send(DebugEvent::Api(event(tx)))
        .await
        .map_err(|_| "routing daemon stopped".to_string())?;
    match timeout(REQUEST_TIMEOUT, rx.recv()).await {
        Ok(Some(answer)) => Ok(answer),
        Ok(None) => Err("request was not answered".to_string()),
        Err(_) => Err("request timed out".to_string()),
    }
}

async fn handle_connection(
    stream: UnixStream,
    config: &ControlConfig,
    sender: &mpsc::Sender<DebugEvent>,
) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let request = match serde_json::from_str::<ControlRequest>(&line) {
            Ok(request) => request,
            Err(e) => {
                let error = ControlResponse::Error {
                    message: format!("invalid request: {e}"),
                };
                write_line(&mut writer, &error).await?;
                continue;
            }
        };
        log::trace!(target: "control", "Request: {request:?}");

        let response = match request {
            ControlRequest::NodeInfo => Ok(ControlResponse::NodeInfo {
                node_id: config.node_id,
                bucket_size: config.bucket_size,
                node_ip_prefix: config.node_ip_prefix.clone(),
                key_ip_prefix: config.key_ip_prefix.clone(),
                key_routing: config.key_routing,
            }),
            ControlRequest::RoutingTable => ask(sender, ApiEvent::RoutingTableView)
                .await
                .map(ControlResponse::RoutingTable),
            ControlRequest::UnderlayNeighbors => ask(sender, ApiEvent::UnderlayNeighbors)
                .await
                .map(|(neighbors, ssn)| ControlResponse::UnderlayNeighbors {
                    neighbors,
                    state_seq_nr: ssn.into(),
                }),
            ControlRequest::KeyRoute { key } => ask(sender, |tx| ApiEvent::KeyRoute(key, tx))
                .await
                .map(ControlResponse::KeyRoute),
            ControlRequest::Subscribe => {
                let (tx, mut events) = mpsc::unbounded_channel();
                if sender
                    .send(DebugEvent::Api(ApiEvent::Subscribe(tx)))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
                write_line(&mut writer, &ControlResponse::Subscribed).await?;
                // the connection only carries events from now on
                while let Some(event) = events.recv().await {
                    write_line(&mut writer, &event).await?;
                }
                return Ok(());
            }
        };
        let response = response.unwrap_or_else(|message| ControlResponse::Error { message });
        write_line(&mut writer, &response).await?;
    }
    Ok(())
}
