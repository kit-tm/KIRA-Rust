//! Local control interface of the routing daemon on a Unix domain socket.
//!
//! The protocol (JSON lines) is defined in [kira_r2kad::domain::control].
//! Requests are passed to the R²/KAD instance as [ApiEvent]s.
//! Names registered on a connection (see [ControlRequest::RegisterName]) are
//! refreshed in the DHT until they are deregistered or the connection closes.

use std::{
    collections::HashMap,
    io,
    net::Ipv6Addr,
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
    /// Where applications register names, `None` if the node doesn't resolve names.
    pub names: Option<NameConfig>,
}

/// Configuration of the names applications register for the node.
#[derive(Debug, Clone)]
pub struct NameConfig {
    /// The DNS zone of the names, e.g., `kira.internal`.
    pub zone: String,
    /// The NodeIP registered under the names.
    pub node_ip: Ipv6Addr,
}

/// The names registered on a connection, whose refreshes stop with the connection.
#[derive(Default)]
struct Registrations(HashMap<String, tokio::task::AbortHandle>);

impl Registrations {
    fn register(
        &mut self,
        config: Option<&NameConfig>,
        sender: &mpsc::Sender<DebugEvent>,
        name: &str,
    ) -> Result<ControlResponse, String> {
        let Some(config) = config else {
            return Err("names are not resolved on this node (DNS disabled)".to_string());
        };
        #[cfg(feature = "dns")]
        {
            let fqdn =
                crate::dns::record::qualify(name, &config.zone).map_err(|e| e.to_string())?;
            if !self.0.contains_key(&fqdn) {
                log::info!(target: "control", "Registering {fqdn} -> {} for a local application", config.node_ip);
                let dht = crate::dht::DhtClient::new(sender.clone());
                let task = tokio::task::Builder::new()
                    .name("DNS registration (control)")
                    .spawn(crate::dns::register(dht, fqdn.clone(), config.node_ip))
                    .map_err(|e| e.to_string())?;
                self.0.insert(fqdn.clone(), task.abort_handle());
            }
            Ok(ControlResponse::NameRegistered {
                name: fqdn,
                node_ip: config.node_ip,
            })
        }
        #[cfg(not(feature = "dns"))]
        {
            let _ = (sender, name, config);
            Err("names are not supported by this build (feature `dns`)".to_string())
        }
    }

    fn deregister(
        &mut self,
        config: Option<&NameConfig>,
        name: &str,
    ) -> Result<ControlResponse, String> {
        let Some(config) = config else {
            return Err("names are not resolved on this node (DNS disabled)".to_string());
        };
        #[cfg(feature = "dns")]
        {
            let fqdn =
                crate::dns::record::qualify(name, &config.zone).map_err(|e| e.to_string())?;
            let task = self
                .0
                .remove(&fqdn)
                .ok_or_else(|| format!("{fqdn} is not registered on this connection"))?;
            task.abort();
            log::info!(target: "control", "No longer refreshing {fqdn}");
            Ok(ControlResponse::NameDeregistered { name: fqdn })
        }
        #[cfg(not(feature = "dns"))]
        {
            let _ = (name, config);
            Err("names are not supported by this build (feature `dns`)".to_string())
        }
    }
}

impl Drop for Registrations {
    fn drop(&mut self) {
        for (fqdn, task) in self.0.drain() {
            log::info!(target: "control", "No longer refreshing {fqdn}: connection closed");
            task.abort();
        }
    }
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
    let mut registrations = Registrations::default();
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
            ControlRequest::RegisterName { name } => {
                registrations.register(config.names.as_ref(), sender, &name)
            }
            ControlRequest::DeregisterName { name } => {
                registrations.deregister(config.names.as_ref(), &name)
            }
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
