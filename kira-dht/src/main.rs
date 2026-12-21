//! `kira-dht`: the DHT module of KIRA as a daemon next to kirad.
//!
//! Serves the varlink interface `edu.kit.tm.telematics.kira.dht`, talks to the DHT modules
//! of other nodes via UDP and follows the overlay of the local kirad via its northbound
//! interface, reconnecting whenever kirad (re)starts.

use std::{
    path::PathBuf,
    process::ExitCode,
    time::{
        Duration,
        Instant,
    },
};

use clap::Parser;
use futures::TryStreamExt;
use kira_dht::{
    driver::{
        self,
        UdpLink,
    },
    secret,
    varlink,
};
use kira_dht_core::{
    self as dht,
    Dht,
    dht::{
        Config,
        KiraEvent,
        RetryPolicy,
    },
};
use kira_northbound::client::{
    self as kira,
    KiraClient,
};
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

/// DHT module of KIRA.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Varlink address of the northbound interface of kirad (`unix:PATH` or `unix:@NAME`).
    #[arg(long, env = "KIRA_DHT_KIRAD", default_value = kira_northbound::DEFAULT_ADDRESS)]
    kirad: String,

    /// Varlink address to serve the DHT interface on (`unix:PATH` or `unix:@NAME`).
    ///
    /// Ignored if started by systemd socket activation, which passes the listening socket.
    #[arg(long, env = "KIRA_DHT_VARLINK", default_value = varlink::DEFAULT_ADDRESS)]
    varlink: String,

    /// UDP port of the DHT modules; must be the same on all nodes.
    #[arg(long, env = "KIRA_DHT_PORT", default_value_t = driver::DEFAULT_PORT)]
    port: u16,

    /// File holding the secret the ownership tokens are derived from; created if missing.
    ///
    /// Without it, a random secret is used and this node can't change its entries after a
    /// restart until they expire.
    #[arg(long, env = "KIRA_DHT_SECRET_FILE")]
    secret_file: Option<PathBuf>,

    /// Bucket size of kirad, which it has to match: a node decides by its this many closest
    /// contacts whether it is a replica.
    #[arg(long, env = "KIRA_DHT_BUCKET_SIZE", default_value_t = Config::default().bucket_size)]
    bucket_size: usize,

    /// Redundancy factor k: number of replicas storing an entry, excluding the root.
    ///
    /// Defaults to half the bucket size, at least 3.
    #[arg(long, env = "KIRA_DHT_REDUNDANCY")]
    redundancy: Option<usize>,

    /// Lifetime of entries whose put requests none, in seconds.
    #[arg(long, env = "KIRA_DHT_DEFAULT_LIFETIME", default_value_t = Config::default().default_lifetime.as_secs())]
    default_lifetime: u64,

    /// Maximum lifetime this node grants as root, in seconds.
    #[arg(long, env = "KIRA_DHT_MAX_LIFETIME", default_value_t = Config::default().max_lifetime.as_secs())]
    max_lifetime: u64,

    /// Interval of refreshes of entries kept alive, in seconds.
    #[arg(long, env = "KIRA_DHT_KEEPALIVE_INTERVAL", default_value_t = Config::default().keepalive_interval.as_secs())]
    keepalive_interval: u64,

    /// Interval of restores between replicas, in seconds.
    #[arg(long, env = "KIRA_DHT_RESTORE_INTERVAL", default_value_t = Config::default().restore_interval.as_secs())]
    restore_interval: u64,

    /// Interval of removing expired and dislodged entries, in seconds.
    #[arg(long, env = "KIRA_DHT_COLLECT_INTERVAL", default_value_t = Config::default().collect_interval.as_secs())]
    collect_interval: u64,

    /// Wait for the response to the first attempt of a Publish or Fetch routed by key, in
    /// milliseconds; doubled with each retry.
    #[arg(long, env = "KIRA_DHT_KEY_ROUTED_FIRST_WAIT", default_value_t = Config::default().key_routed_retry.first_wait.as_millis() as u64)]
    key_routed_first_wait_ms: u64,

    /// Retries of a Publish or Fetch routed by key without a response.
    #[arg(long, env = "KIRA_DHT_KEY_ROUTED_RETRIES", default_value_t = Config::default().key_routed_retry.retries)]
    key_routed_retries: u32,

    /// Wait for the response to the first attempt of a Sync or Pull to another holder, in
    /// milliseconds; doubled with each retry.
    #[arg(long, env = "KIRA_DHT_DIRECT_FIRST_WAIT", default_value_t = Config::default().direct_retry.first_wait.as_millis() as u64)]
    direct_first_wait_ms: u64,

    /// Retries of a Sync or Pull to another holder without a response.
    #[arg(long, env = "KIRA_DHT_DIRECT_RETRIES", default_value_t = Config::default().direct_retry.retries)]
    direct_retries: u32,
}

impl Args {
    fn config(&self) -> Config {
        Config {
            bucket_size: self.bucket_size.max(1),
            redundancy: self
                .redundancy
                .unwrap_or_else(|| Config::redundancy_for(self.bucket_size))
                .max(1),
            default_lifetime: Duration::from_secs(self.default_lifetime),
            max_lifetime: Duration::from_secs(self.max_lifetime),
            keepalive_interval: Duration::from_secs(self.keepalive_interval),
            restore_interval: Duration::from_secs(self.restore_interval),
            collect_interval: Duration::from_secs(self.collect_interval),
            key_routed_retry: RetryPolicy {
                first_wait: Duration::from_millis(self.key_routed_first_wait_ms),
                retries: self.key_routed_retries,
            },
            direct_retry: RetryPolicy {
                first_wait: Duration::from_millis(self.direct_first_wait_ms),
                retries: self.direct_retries,
            },
            ..Config::default()
        }
    }
}

/// Delay before reconnecting to kirad; doubled up to [MAX_RECONNECT_DELAY].
const MIN_RECONNECT_DELAY: Duration = Duration::from_millis(500);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

/// The varlink server of zlink isn't `Send`, so everything runs on one thread.
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let listener = match varlink::activated() {
        Ok(Some(listener)) => {
            tracing::info!("Serving {} on the socket from systemd", varlink::INTERFACE);
            listener
        }
        Ok(None) => match varlink::bind(&args.varlink) {
            Ok(listener) => {
                tracing::info!(address = args.varlink, "Serving {}", varlink::INTERFACE);
                listener
            }
            Err(e) => {
                tracing::error!(error = %e, address = args.varlink, "Refusing to start");
                return ExitCode::FAILURE;
            }
        },
        Err(e) => {
            tracing::error!(error = %e, "Invalid socket activation");
            return ExitCode::FAILURE;
        }
    };

    let config = args.config();
    let secret = match &args.secret_file {
        Some(path) => match secret::load_or_create(path) {
            Ok(secret) => secret,
            Err(e) => {
                tracing::error!(error = %e, path = %path.display(), "Reading the secret failed");
                return ExitCode::FAILURE;
            }
        },
        None => {
            tracing::warn!(
                "No --secret-file: entries can't be changed after a restart until they expire"
            );
            secret::random()
        }
    };
    let link = match UdpLink::bind(args.port) {
        Ok(link) => link,
        Err(e) => {
            tracing::error!(error = %e, port = args.port, "Binding the DHT port failed");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(
        port = args.port,
        k = config.redundancy,
        "Talking to other DHT modules"
    );

    let (calls, receiver) = driver::channel();
    let (kira_events, kira) = mpsc::unbounded_channel();
    let dht = Dht::new(config, secret, rand::random(), Instant::now());
    let dht = driver::run(dht, link, receiver, kira);

    tokio::select! {
        result = varlink::serve(listener, calls) => {
            if let Err(e) = result {
                tracing::error!(error = %e, "Varlink service failed");
            }
            ExitCode::FAILURE
        }
        () = dht => ExitCode::FAILURE,
        () = follow_kirad(&args.kirad, kira_events) => ExitCode::FAILURE,
        result = tokio::signal::ctrl_c() => {
            if let Err(e) = result {
                tracing::error!(error = %e, "Waiting for the stop signal failed");
                return ExitCode::FAILURE;
            }
            tracing::info!("Stopping");
            ExitCode::SUCCESS
        }
    }
}

/// Follows the overlay of kirad and tells the DHT core, reconnecting forever.
async fn follow_kirad(address: &str, core: mpsc::UnboundedSender<KiraEvent>) {
    let mut delay = MIN_RECONNECT_DELAY;
    loop {
        match connect_kirad(address).await {
            Ok((node, mut monitor)) => {
                tracing::info!(node_id = %node.id, address = %node.address, "Connected to kirad");
                delay = MIN_RECONNECT_DELAY;
                let _ = core.send(KiraEvent::Connected(self::node(node)));
                match watch_overlay(&mut monitor, &core).await {
                    Ok(()) => tracing::warn!(address, "Connection to kirad closed"),
                    Err(e) => tracing::warn!(address, error = %e, "Lost kirad"),
                }
                let _ = core.send(KiraEvent::Disconnected);
            }
            Err(e) => {
                tracing::warn!(address, error = %e, retry_in = ?delay, "Connecting to kirad failed");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_RECONNECT_DELAY);
            }
        }
    }
}

/// Connects to kirad: this node and a client for monitoring the contacts.
async fn connect_kirad(address: &str) -> Result<(kira::NodeInfo, KiraClient), kira::ClientError> {
    let node = KiraClient::connect(address)?.node_info().await?;
    Ok((node, KiraClient::connect(address)?))
}

/// Passes the contact events to the DHT core until the connection to kirad ends.
async fn watch_overlay(
    monitor: &mut KiraClient,
    core: &mpsc::UnboundedSender<KiraEvent>,
) -> Result<(), kira::ClientError> {
    let mut events = std::pin::pin!(monitor.monitor_contacts(true).await?);
    while let Some(event) = events.try_next().await? {
        tracing::trace!(?event, "Contact event");
        let _ = core.send(KiraEvent::Contact(contact_event(event)));
    }
    Ok(())
}

/// This node in the types of the DHT core, with the KeyIP prefix if its forwarding tier
/// routes KeyIPs.
fn node(node: kira::NodeInfo) -> dht::Node {
    dht::Node {
        id: node.id,
        address: node.address,
        key_ip_prefix: node.key_routing.then_some(node.key_ip_prefix),
    }
}

/// A contact notification in the types of the DHT core.
fn contact_event(event: kira::ContactEvent) -> dht::ContactEvent {
    fn contact(contact: kira::Contact) -> dht::Contact {
        dht::Contact {
            id: contact.id,
            address: contact.address,
            valid: contact.valid,
        }
    }
    match event {
        kira::ContactEvent::Valid(c) => dht::ContactEvent::Valid(contact(c)),
        kira::ContactEvent::Invalid(c) => dht::ContactEvent::Invalid(contact(c)),
        kira::ContactEvent::Removed(c) => dht::ContactEvent::Removed(contact(c)),
        kira::ContactEvent::Replaced { old, new } => dht::ContactEvent::Replaced {
            old: contact(old),
            new: contact(new),
        },
    }
}
