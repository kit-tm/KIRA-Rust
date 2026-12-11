//! `kira-dns`: the DNS resolver of KIRA (see `docs/dns.md`).
//!
//! Resolves the names of the zone `kira.internal` via the DHT, so that applications that
//! know nothing about KIRA use the names of nodes and services:
//!
//! ```text
//!   Application ──DNS query / UPDATE (RFC 2136)──▶ kira-dns ([::1]:53)
//!                                                     │ varlink edu.kit.tm.telematics.kira.dht
//!                                                     ▼
//!                                                  kira-dht ──▶ DHT
//! ```
//!
//! - [server]: answers queries for names of the zone and accepts updates of local
//!   applications registering names of this node.
//! - [registration]: registers the name of this node and its aliases.
//! - [store]: the names in the DHT, via the varlink interface of the DHT module.
//! - [record]: the encoding of names and addresses in the DHT.
//! - [wire]: the DNS wire format.
//!
//! The NodeID and NodeIP of this node come from kirad's northbound interface.

#![forbid(unsafe_code)]

use std::{
    cell::Cell,
    net::SocketAddrV6,
    process::ExitCode,
    rc::Rc,
};

use clap::{
    CommandFactory as _,
    Parser,
    error::ErrorKind,
};
use kira_northbound::Address;
use tokio::{
    signal::unix::{
        SignalKind,
        signal,
    },
    task::LocalSet,
};
use tracing_subscriber::EnvFilter;

mod record;
mod registration;
mod server;
mod store;
mod wire;

use crate::{
    server::{
        DnsServer,
        DnsServerConfig,
    },
    store::Dht,
};

/// Default zone of the names of KIRA nodes.
const DEFAULT_ZONE: &str = "kira.internal";
/// Default address the DNS server listens on.
const DEFAULT_LISTEN: &str = "[::1]:53";

/// DNS resolver of KIRA: resolves the names of nodes and services via the DHT.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Name (a single label) under which this node registers its NodeIP.
    ///
    /// Defaults to the host name (up to the first dot).
    /// Other nodes resolve it as `<name>.<zone>`, e.g. `k11.kira.internal`.
    #[arg(long, env = "KIRA_DNS_NAME")]
    name: Option<String>,

    /// Further names under which this node registers its NodeIP (comma-separated),
    /// e.g. service names that several nodes register (`xyz-service`).
    ///
    /// Relative to the zone or ending with it. Local applications can also register
    /// names while they run, with DNS UPDATE (see `docs/dns.md`).
    #[arg(long, env = "KIRA_DNS_ALIASES", value_delimiter = ',')]
    alias: Vec<String>,

    /// DNS zone of the names of KIRA nodes which are resolved via the DHT.
    #[arg(long, env = "KIRA_DNS_ZONE", default_value = DEFAULT_ZONE)]
    zone: String,

    /// IPv6 socket addresses the DNS server listens on (comma-separated).
    #[arg(
        long,
        env = "KIRA_DNS_LISTEN",
        value_delimiter = ',',
        default_value = DEFAULT_LISTEN
    )]
    listen: Vec<SocketAddrV6>,

    /// IPv6 socket address of a DNS server that queries for names outside the zone
    /// are relayed to, e.g. `[2001:db8::53]:53`.
    ///
    /// Without upstream server, these queries are refused.
    #[arg(long, env = "KIRA_DNS_UPSTREAM")]
    upstream: Option<SocketAddrV6>,

    /// Varlink address of the DHT module (`unix:PATH` or `unix:@NAME`).
    #[arg(long, env = "KIRA_DNS_DHT", default_value = kira_dht::varlink::DEFAULT_ADDRESS)]
    dht: String,

    /// Varlink address of the northbound interface of kirad (`unix:PATH` or `unix:@NAME`).
    #[arg(long, env = "KIRA_DNS_KIRAD", default_value = kira_northbound::DEFAULT_ADDRESS)]
    kirad: String,
}

/// The names of this node in the zone.
struct Names {
    zone: String,
    /// The fully qualified name of this node, if it has a usable one.
    fqdn: Option<String>,
    /// The fully qualified further names (`--alias`).
    aliases: Vec<String>,
}

impl Names {
    /// All names `kira-dns` registers itself.
    fn all(&self) -> Vec<String> {
        self.fqdn.iter().chain(&self.aliases).cloned().collect()
    }
}

/// The zone and the names of this node. Exits on invalid arguments.
fn names(args: &Args) -> Names {
    let invalid = |e: record::InvalidName| Args::command().error(ErrorKind::InvalidValue, e).exit();
    let zone = record::validate_name(&args.zone).unwrap_or_else(invalid);

    // an explicitly configured name must be valid, the host name may not be usable
    let name = match &args.name {
        Some(name) => Some(record::validate_label(name).unwrap_or_else(invalid)),
        None => match host_name() {
            Ok(host) => match record::validate_label(&host) {
                Ok(name) => Some(name),
                Err(e) => {
                    tracing::warn!(error = %e, "Host name not usable as DNS name, not registering a name");
                    None
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "Reading the host name failed, not registering a name");
                None
            }
        },
    };
    let fqdn = name.map(|name| format!("{name}.{zone}"));
    let mut aliases: Vec<String> = Vec::new();
    for alias in &args.alias {
        let alias = record::qualify(alias, &zone).unwrap_or_else(invalid);
        if Some(&alias) != fqdn.as_ref() && !aliases.contains(&alias) {
            aliases.push(alias);
        }
    }
    Names {
        zone,
        fqdn,
        aliases,
    }
}

/// Returns the host name up to the first dot.
fn host_name() -> std::io::Result<String> {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")?;
    Ok(host
        .trim()
        .split('.')
        .next()
        .unwrap_or_default()
        .to_string())
}

/// The varlink connections aren't `Send`, so everything runs on one thread.
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    for (option, address) in [("--dht", &args.dht), ("--kirad", &args.kirad)] {
        if let Err(e) = Address::try_from(address.as_str()) {
            Args::command()
                .error(ErrorKind::InvalidValue, format!("{option}: {e}"))
                .exit();
        }
    }
    let names = names(&args);
    let static_names = names.all();
    let config = DnsServerConfig {
        zone: names.zone.clone(),
        listen: args.listen.clone(),
        upstream: args.upstream,
        own_name: names.fqdn.clone(),
        static_names: static_names.clone(),
    };
    let identity: server::Identity = Rc::new(Cell::new(None));
    let store = Dht::new(args.dht.clone());

    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(terminate) => terminate,
        Err(e) => {
            tracing::error!(error = %e, "Waiting for SIGTERM failed");
            return ExitCode::FAILURE;
        }
    };

    let local = LocalSet::new();
    let code = local
        .run_until(async {
            let server = DnsServer::new(config, store.clone(), Rc::clone(&identity));
            tokio::select! {
                () = server.run() => {
                    tracing::error!("DNS server stopped");
                    ExitCode::FAILURE
                }
                () = registration::maintain(&store, &args.kirad, &identity, &static_names) => {
                    ExitCode::FAILURE
                }
                result = tokio::signal::ctrl_c() => match result {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        tracing::error!(error = %e, "Waiting for the stop signal failed");
                        ExitCode::FAILURE
                    }
                },
                _ = terminate.recv() => ExitCode::SUCCESS,
            }
        })
        .await;

    tracing::info!("Stopping");
    if let Some(node) = identity.get() {
        registration::withdraw(&store, node, &static_names).await;
    }
    code
}
