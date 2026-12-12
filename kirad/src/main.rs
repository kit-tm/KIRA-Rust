#[cfg(feature = "dns")]
use std::net::{
    Ipv6Addr,
    SocketAddrV6,
};
use std::{
    collections::HashSet,
    num::NonZeroU32,
    path::PathBuf,
};

use clap::{
    CommandFactory,
    Parser,
    error::ErrorKind,
};
use futures::StreamExt;
#[cfg(feature = "srv6")]
use kira_forwarding::{
    netlink::remove_routes,
    tables::srv6_tables::Srv6FwdTables,
};
use kira_forwarding::{
    netlink::{
        NETLINK_NETFILTER,
        NETLINK_ROUTE,
        NetfilterNetlinkHandle,
        RouteNetlinkHandle,
        new_connection,
        remove_forwarding_state,
    },
    nflog::listen_dropped_packets,
    tables::native_tables::NativeFwdTables,
};
#[cfg(feature = "dns")]
use kira_lib::dns;
use kira_lib::{
    Kira,
    dht::DhtClient,
    io::udp::async_channel,
    underlay::observe_underlay,
};
use kira_r2kad::{
    R2Kad,
    context::SyncContext,
    domain::{
        DEFAULT_KEY_IP_PREFIX,
        DEFAULT_NODE_IP_PREFIX,
        DEFAULT_PATH_IP_PREFIX,
        IpPrefixes,
        Ipv6Prefix16,
        NodeId,
        PathSegmentation,
        UnderlayNeighborUpdate,
    },
};
use kirad_lib::{
    ForwardingMode,
    R2KadMessageFormat,
};
use signal_hook::consts::{
    SIGHUP,
    SIGINT,
    SIGKILL,
    SIGQUIT,
    SIGTERM,
};
use signal_hook_tokio::Signals;

#[cfg(feature = "small_buckets")]
const BUCKET_SIZE: usize = 3;
#[cfg(not(feature = "small_buckets"))]
// for large networks the recommendation is 40
const BUCKET_SIZE: usize = 20;

/// Buffer of the packets the forwarding tier dropped because of an unknown PathIP, which
/// are discarded while it is full.
const DROPPED_PACKETS_BUFFER: usize = 64;

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
struct Args {
    #[clap(
        short,
        long,
        value_parser,
        env = "SOCKET_PORT",
        default_value = "19219"
    )]
    socket_port: u16,
    #[clap(short, long, value_parser, env = "NODE_ID")]
    root_id: Option<NodeId>,
    /// Path of a JSON file to write the R²/KAD message statistics to on shutdown.
    ///
    /// It contains the sent and received messages and bytes (UDP payload and on the wire
    /// incl. IPv6/UDP headers) in total and per message kind, also as averages per second.
    #[clap(short, long, value_parser, env = "BENCH_PATH")]
    benchmark_path: Option<std::path::PathBuf>,
    /// Interval in seconds for appending snapshots of the cumulative message statistics
    /// as JSON lines to `<BENCH_PATH>.jsonl` (0 disables it).
    ///
    /// Requires `--benchmark-path`.
    #[clap(long, value_parser, env = "STATS_INTERVAL", default_value_t = 0)]
    stats_interval: u64,
    #[clap(short, long, value_parser, value_delimiter = ',')]
    excluded_interfaces: Option<Vec<u32>>,
    /// IPv6 prefix of the addresses derived from NodeIds (NodeIPs).
    ///
    /// Must be a /16 prefix and the same on all nodes of the network.
    #[clap(long, value_parser, env = "NODE_IP_PREFIX", default_value_t = DEFAULT_NODE_IP_PREFIX)]
    node_ip_prefix: Ipv6Prefix16,
    /// IPv6 prefix of the addresses derived from PathIds (PathIPs).
    ///
    /// Must be a /16 prefix that differs from the NodeIP prefix
    /// and must be the same on all nodes of the network.
    #[clap(long, value_parser, env = "PATH_IP_PREFIX", default_value_t = DEFAULT_PATH_IP_PREFIX)]
    path_ip_prefix: Ipv6Prefix16,
    /// IPv6 prefix of the addresses derived from keys (KeyIPs).
    ///
    /// A packet to a KeyIP is delivered to the node owning the key (key-based routing),
    /// whereas a packet to a NodeIP is only delivered to the node with exactly this NodeId.
    /// Must be a /16 prefix that differs from the NodeIP and PathIP prefixes
    /// and must be the same on all nodes of the network.
    #[clap(long, value_parser, env = "KEY_IP_PREFIX", default_value_t = DEFAULT_KEY_IP_PREFIX)]
    key_ip_prefix: Ipv6Prefix16,
    /// Don't route packets to KeyIPs (key-based routing).
    ///
    /// Packets to KeyIPs are forwarded hop by hop, so nodes without key-based routing drop
    /// them, also those of other nodes. The KeLLy topology discovery (`kellyd`) needs it on
    /// all nodes and refuses to run on a node without it.
    #[clap(long, env = "KIRA_NO_KEY_ROUTING")]
    no_key_routing: bool,
    /// Path of the Unix domain socket of the local control interface.
    ///
    /// Local applications like the KeLLy topology discovery (`kellyd`) read the routing
    /// state through it.
    #[cfg(feature = "control-socket")]
    #[clap(
        long,
        value_parser,
        env = "KIRAD_CONTROL_SOCKET",
        default_value = "/run/kirad/kirad.sock"
    )]
    control_socket: PathBuf,
    /// Don't serve the local control interface.
    #[cfg(feature = "control-socket")]
    #[clap(long)]
    no_control_socket: bool,
    /// Enable [tokio console](https://github.com/tokio-rs/console/tree/main/tokio-console) support.
    ///
    /// This will enable the [console_subscriber] layer
    #[cfg(feature = "tokio-console")]
    #[cfg_attr(feature = "tokio-console", clap(long))]
    tokio_console: bool,

    /// Output structured JSON log instead
    #[clap(long, env = "RUST_JSON")]
    json: bool,

    /// Enable [OpenTelemetry] trace exports.
    ///
    /// This allows you to view traces with [Jaeger].
    /// or send it to an intermediate collector supporting OTLP collection.
    /// In the future this will also publish metrics and logs using OTLP.
    ///
    /// Currently traces only span the local node, so no distributed tracing
    /// is currently implemented.
    ///
    /// # Configuration
    ///
    /// To configure the OTLP exporter you can use environment variables
    /// which are explained in further detail at [OTLP Exporter Configuration].
    /// The data is always exported using gRPC.
    ///
    /// To change the endpoint you can use `OTEL_EXPORTER_OTLP_ENDPOINT`.
    ///
    /// [OpenTelemetry]: (https://opentelemetry.io/docs/what-is-opentelemetry/)
    /// [Jaeger]: (https://www.jaegertracing.io/)
    /// [OTLP Exporter Configuration]: (https://opentelemetry.io/docs/languages/sdk-configuration/otlp-exporter/)
    #[cfg(feature = "otel")]
    #[cfg_attr(feature = "otel", clap(long, env = "RUST_OTEL"))]
    open_telemetry: bool,

    #[arg(short, long, env = "KIRAD_FORMAT", value_enum, default_value_t)]
    format: R2KadMessageFormat,

    /// Varlink address of the northbound interface (`edu.kit.tm.telematics.kira`),
    /// e.g. `unix:/run/edu.kit.tm.telematics.kira` or `tcp:[::1]:12345`.
    /// Use `none` to disable the service.
    #[cfg(feature = "varlink")]
    #[arg(long, env = "KIRAD_VARLINK", default_value = kira_lib::varlink::DEFAULT_ADDRESS)]
    varlink: String,

    /// Encapsulation used by the fast forwarding of data packets.
    ///
    /// Must be the same on all nodes of the network.
    #[arg(long, env = "KIRA_FORWARDING", value_enum, default_value_t)]
    forwarding: ForwardingMode,

    /// Name (a single label) under which this node registers its NodeIP in the DHT.
    ///
    /// Defaults to the host name (up to the first dot).
    /// Other nodes resolve it as `<name>.<zone>`, e.g. `k11.kira.internal`.
    #[cfg(feature = "dns")]
    #[arg(long, env = "KIRA_DNS_NAME")]
    dns_name: Option<String>,

    /// Further names under which this node registers its NodeIP (comma-separated),
    /// e.g. service names that several nodes register (`xyz-service`).
    ///
    /// Relative to the zone or ending with it. Local applications can also register
    /// names while they run, via the control socket (`register_name`).
    #[cfg(feature = "dns")]
    #[arg(long, env = "KIRA_DNS_ALIASES", value_delimiter = ',')]
    dns_alias: Vec<String>,

    /// DNS zone of the names of KIRA nodes which are resolved via the DHT.
    #[cfg(feature = "dns")]
    #[arg(long, env = "KIRA_DNS_ZONE", default_value = dns::DEFAULT_ZONE)]
    dns_zone: String,

    /// IPv6 socket addresses the DNS resolver listens on (comma-separated).
    #[cfg(feature = "dns")]
    #[arg(
        long,
        env = "KIRA_DNS_LISTEN",
        value_delimiter = ',',
        default_value = dns::DEFAULT_LISTEN
    )]
    dns_listen: Vec<SocketAddrV6>,

    /// IPv6 socket address of a DNS server that queries for names outside the zone
    /// are relayed to, e.g. `[2001:db8::53]:53`.
    ///
    /// Without upstream server, these queries are refused.
    #[cfg(feature = "dns")]
    #[arg(long, env = "KIRA_DNS_UPSTREAM")]
    dns_upstream: Option<SocketAddrV6>,

    /// Disable the DNS resolver and the registration of the name in the DHT.
    #[cfg(feature = "dns")]
    #[arg(long, env = "KIRA_NO_DNS")]
    no_dns: bool,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let root_id: NodeId = args.root_id.unwrap_or_else(NodeId::random);
    let ip_prefixes =
        IpPrefixes::with_key_ip(args.node_ip_prefix, args.path_ip_prefix, args.key_ip_prefix)
            .unwrap_or_else(|e| Args::command().error(ErrorKind::ArgumentConflict, e).exit());
    #[cfg(feature = "dns")]
    let dns_names = (!args.no_dns).then(|| dns_names(&args));

    // Setup tracing environment
    {
        use tracing::Level;
        #[cfg(any(feature = "otel", feature = "tokio-console"))]
        use tracing_subscriber::filter::LevelFilter;
        #[cfg(feature = "tokio-console")]
        use tracing_subscriber::filter::Targets;
        use tracing_subscriber::{
            Layer,
            filter::{
                EnvFilter,
                FilterExt,
                filter_fn,
            },
            layer::SubscriberExt,
            util::SubscriberInitExt,
        };

        // disable noisy netlink_proto debug messages
        // https://github.com/rust-netlink/netlink-proto/issues/19
        let netlink_proto_filter = filter_fn(|metadata| {
            !metadata.target().starts_with("netlink_proto") || metadata.level() != &Level::DEBUG
        });

        let env_filter = EnvFilter::from_default_env().and(netlink_proto_filter.clone());
        #[cfg(feature = "otel")]
        let env_filter = if args.open_telemetry {
            // disabling debug and tracing logging if open telemetry export is active
            env_filter.and(LevelFilter::INFO).boxed()
        } else {
            env_filter.boxed()
        };

        // default output layer always present
        let reg = tracing_subscriber::registry().with(
            if args.json {
                tracing_subscriber::fmt::layer()
                    .json()
                    .flatten_event(true)
                    .boxed()
            } else {
                tracing_subscriber::fmt::layer().pretty().boxed()
            }
            .with_filter(env_filter),
        );

        // logging to tokio-console
        #[cfg(feature = "tokio-console")]
        let reg = reg.with(if args.tokio_console {
            Some(
                console_subscriber::spawn().with_filter(
                    // enable required targets for console layer
                    Targets::new()
                        .with_target("tokio", Level::TRACE)
                        .with_target("runtime", Level::TRACE)
                        .with_default(LevelFilter::OFF),
                ),
            )
        } else {
            None
        });

        // open telemetry export layer
        #[cfg(feature = "otel")]
        let reg = reg.with(if args.open_telemetry {
            use opentelemetry::{
                KeyValue,
                trace::TracerProvider,
            };
            use opentelemetry_sdk::{
                resource::Resource,
                trace::SdkTracerProvider,
            };
            use opentelemetry_semantic_conventions::{
                SCHEMA_URL,
                attribute::SERVICE_VERSION,
            };

            let resource = Resource::builder()
                .with_service_name(env!("CARGO_PKG_NAME"))
                .with_schema_url(
                    [
                        KeyValue::new("kira.node-id", format!("{root_id}")),
                        KeyValue::new(SERVICE_VERSION, env!("CARGO_PKG_VERSION")),
                    ],
                    SCHEMA_URL,
                )
                .build();
            let exporter = opentelemetry_otlp::SpanExporter::builder()
                .with_tonic()
                .build()
                .unwrap();

            let tracer_provider = SdkTracerProvider::builder()
                .with_resource(resource)
                .with_batch_exporter(exporter)
                .build();
            let tracer = tracer_provider.tracer("kirad");
            let env_filter = EnvFilter::from_default_env().and(netlink_proto_filter.clone());

            Some(
                tracing_opentelemetry::layer()
                    .with_tracer(tracer)
                    .with_filter(env_filter),
            )
        } else {
            None
        });

        reg.init();
    }

    tracing::info!(
        %root_id,
        node_ip_prefix = %ip_prefixes.node_ip_prefix(),
        path_ip_prefix = %ip_prefixes.path_ip_prefix(),
        key_ip_prefix = %ip_prefixes.key_ip_prefix(),
        key_routing = !args.no_key_routing,
        "Starting node..."
    );

    // Refuse to start before touching the system if another kirad already serves the
    // varlink address, e.g. a second instance on the same host.
    #[cfg(feature = "varlink")]
    if args.varlink != "none"
        && let Err(e) = kira_lib::varlink::Address::try_from(args.varlink.as_str())
            .map_err(Box::<dyn std::error::Error>::from)
            .and_then(|addr| addr.ensure_unused().map_err(Into::into))
    {
        tracing::error!(error = %e, "Refusing to start");
        std::process::exit(1);
    }

    let excluded_interfaces = args.excluded_interfaces.as_ref().map_or_else(
        // DEFAULT: ignore loopback
        || HashSet::from([NonZeroU32::new(1).unwrap().into()]),
        |vec| {
            HashSet::from_iter(
                vec.iter()
                    .map(|&id| NonZeroU32::new(id).expect("Valid InterfaceId > 0").into()),
            )
        },
    );

    // start underlay observation
    let (connection, handle, mut underlay_updates, _) =
        observe_underlay(excluded_interfaces.clone())
            .expect("observing underlay neighborhood failed");
    tokio::task::Builder::new()
        .name("Underlay Connection")
        .spawn(connection)
        .unwrap();

    // A netlink socket of its own for the forwarding tier: the kernel refuses a dump while
    // another one is running on the same socket (EBUSY), e.g., the initial dump of the links
    // by the underlay observer and the dump of the routes left behind by a previous instance.
    let (connection_rtnetlink, handle_rtnetlink, _) =
        new_connection(NETLINK_ROUTE).expect("netlink socket for the forwarding tier");
    tokio::task::Builder::new()
        .name("Forwarding Netlink Connection")
        .spawn(connection_rtnetlink)
        .unwrap();

    // create message sender and receiver
    let (pm_sender, pm_receiver) = async_channel(
        args.socket_port,
        args.format.into(),
        handle.clone(),
        excluded_interfaces,
        root_id,
        ip_prefixes,
    )
    .await
    .expect("socket creation failed");
    let addr = pm_sender.local_addr().expect("failed to get bind addr");
    tracing::info!(socket_address = %addr, "Bound to socket");

    // duplicate mpsc underlay updates channel for fwd_tables and R²/KAD
    let (tx1, underlay_updates1) = futures::channel::mpsc::unbounded();
    let (tx2, underlay_updates2) = futures::channel::mpsc::unbounded();
    // With SRv6 forwarding, R²/KAD gets the updates from the forwarding tables after they
    // prepared the interfaces (see Srv6FwdTables::new).
    let fork_to_r2kad = match args.forwarding {
        ForwardingMode::Gre => Some(tx2.clone()),
        #[cfg(feature = "srv6")]
        ForwardingMode::Srv6 => None,
    };
    // joins the multicast group on every interface that comes up
    let multicast_sender = pm_sender.clone();
    tokio::task::Builder::new()
        .name("fork underlay updates")
        .spawn(async move {
            while let Some(update) = underlay_updates.next().await {
                if let UnderlayNeighborUpdate::InterfaceUp(id) = update
                    && let Err(err) = multicast_sender.join_all_kira_nodes(id)
                {
                    tracing::error!(%err, interface = %id, "Joining ALL-KIRA-NODES failed");
                }
                if fork_to_r2kad
                    .as_ref()
                    .is_some_and(|tx2| tx2.unbounded_send(update.clone()).is_err())
                    || tx1.unbounded_send(update).is_err()
                {
                    break;
                }
            }

            log::debug!("fork underlay updates finished");
        })
        .unwrap();

    let stats = pm_sender.stats();
    let stats_format = format!("{:?}", args.format).to_lowercase();
    if let Some(path) = args.benchmark_path.as_ref()
        && args.stats_interval > 0
    {
        let mut jsonl = path.as_os_str().to_owned();
        jsonl.push(".jsonl");
        tokio::task::Builder::new()
            .name("Message statistics")
            .spawn(kirad_lib::stats::write_periodically(
                jsonl.into(),
                std::time::Duration::from_secs(args.stats_interval),
                stats.clone(),
                root_id.to_string(),
                stats_format.clone(),
            ))
            .unwrap();
    }

    // GRE carries a single PathID, SRv6 one per path segment
    let path_segmentation = match args.forwarding {
        ForwardingMode::Gre => PathSegmentation::OneSegment,
        #[cfg(feature = "srv6")]
        ForwardingMode::Srv6 => PathSegmentation::TwoSegments,
    };
    // where local applications register names via the control socket
    #[cfg(all(feature = "control-socket", feature = "dns"))]
    let control_names = dns_names
        .as_ref()
        .map(|names| kira_lib::control::NameConfig {
            zone: names.zone.clone(),
            node_ip: ip_prefixes.node_ip(&root_id),
        });
    #[cfg(all(feature = "control-socket", not(feature = "dns")))]
    let control_names = None;
    // bound before the daemon runs, so that clients can connect right away
    #[cfg(feature = "control-socket")]
    let mut control = (!args.no_control_socket)
        .then(|| match kira_lib::control::bind(&args.control_socket) {
            Ok(listener) => Some((
                listener,
                kira_lib::control::ControlConfig {
                    path: args.control_socket.clone(),
                    node_id: root_id,
                    bucket_size: BUCKET_SIZE,
                    node_ip_prefix: ip_prefixes.node_ip_prefix().to_string(),
                    key_ip_prefix: ip_prefixes.key_ip_prefix().to_string(),
                    key_routing: !args.no_key_routing,
                    names: control_names,
                },
            )),
            Err(e) => {
                tracing::error!(path = %args.control_socket.display(), error = %e, "Binding the control socket failed");
                None
            }
        })
        .flatten();
    #[cfg(not(feature = "control-socket"))]
    let mut control: Option<kira_lib::kira::ControlSocket> = None;

    let r2kad = R2Kad::<SyncContext<_, _, _, _, _>, BUCKET_SIZE>::builder()
        .root_id(root_id)
        .path_segmentation(path_segmentation)
        .key_routing(!args.no_key_routing)
        .current_time(std::time::Instant::now())
        .build();

    tracing::info!(forwarding = ?args.forwarding, "Setting up fast forwarding");
    // The forwarding tables and what is needed to remove the forwarding state on shutdown
    let (mut kira, cleanup, dht) = match args.forwarding {
        ForwardingMode::Gre => {
            let (connection_nfnetlink, handle_nfnetlink, _) =
                new_connection(NETLINK_NETFILTER).unwrap();
            tokio::task::Builder::new()
                .name("Netfilter Connection")
                .spawn(connection_nfnetlink)
                .unwrap();

            let cleanup = ForwardingCleanup::Gre {
                handle_rtnetlink: handle_rtnetlink.clone(),
                handle_nfnetlink: handle_nfnetlink.clone(),
            };
            let (fwd_tables, attach_ips) = NativeFwdTables::new(
                root_id,
                ip_prefixes,
                handle_rtnetlink,
                handle_nfnetlink,
                handle,
                underlay_updates1,
            )
            .await;

            tokio::task::Builder::new()
                .name("attach NodeIds to interfaces")
                .spawn(attach_ips)
                .unwrap();

            // packets the forwarding tier dropped because of an obsolete path
            let (dropped_tx, dropped_rx) = tokio::sync::mpsc::channel(DROPPED_PACKETS_BUFFER);
            tokio::task::Builder::new()
                .name("Dropped packets (NFLOG)")
                .spawn(async move {
                    if let Err(e) = listen_dropped_packets(ip_prefixes, dropped_tx).await {
                        log::warn!("No notification about packets with unknown PathIP: {e}");
                    }
                })
                .unwrap();

            let kira = Kira::with_components_and_control(
                r2kad,
                fwd_tables,
                underlay_updates2,
                pm_receiver,
                pm_sender,
                control.take(),
            )
            .with_dropped_packets(dropped_rx);
            #[cfg(feature = "varlink")]
            let kira = serve_varlink(kira, &args.varlink, ip_prefixes);
            let dht = kira.dht_client();
            let kira = tokio::task::Builder::new()
                .name("KIRA main loop")
                .spawn(kira.start())
                .unwrap();
            (kira, cleanup, dht)
        }
        #[cfg(feature = "srv6")]
        ForwardingMode::Srv6 => {
            // a previous instance using GRE may have left its state behind (best effort)
            if let Ok((connection_nfnetlink, handle_nfnetlink, _)) =
                new_connection(NETLINK_NETFILTER)
            {
                let connection = tokio::spawn(connection_nfnetlink);
                if let Err(e) =
                    remove_forwarding_state(&handle_rtnetlink, &handle_nfnetlink, &ip_prefixes)
                        .await
                {
                    log::debug!("Removing forwarding state of GRE forwarding failed: {e}");
                }
                connection.abort();
            }

            let (mut fwd_tables, attach) = Srv6FwdTables::new(
                root_id,
                ip_prefixes,
                handle_rtnetlink.clone(),
                handle,
                underlay_updates1,
                tx2,
            )
            .await
            .expect("SRv6 forwarding should successfully be set up");

            // the eBPF program is detached from the interfaces when this task ends
            let attach = tokio::task::Builder::new()
                .name("attach NodeIds and eBPF program to interfaces")
                .spawn(attach)
                .unwrap();
            let cleanup = ForwardingCleanup::Srv6 {
                handle_rtnetlink,
                attach,
            };

            // packets the eBPF program dropped because of an obsolete path
            let (dropped_tx, dropped_rx) = tokio::sync::mpsc::channel(DROPPED_PACKETS_BUFFER);
            let drop_events = fwd_tables
                .take_drop_events()
                .expect("drop events are taken only once");
            tokio::task::Builder::new()
                .name("Dropped packets (eBPF)")
                .spawn(async move {
                    if let Err(e) = drop_events.listen(ip_prefixes, dropped_tx).await {
                        log::warn!("No notification about packets with unknown PathIP: {e}");
                    }
                })
                .unwrap();

            let kira = Kira::with_components_and_control(
                r2kad,
                fwd_tables,
                underlay_updates2,
                pm_receiver,
                pm_sender,
                control.take(),
            )
            .with_dropped_packets(dropped_rx);
            #[cfg(feature = "varlink")]
            let kira = serve_varlink(kira, &args.varlink, ip_prefixes);
            let dht = kira.dht_client();
            let kira = tokio::task::Builder::new()
                .name("KIRA main loop")
                .spawn(kira.start())
                .unwrap();
            (kira, cleanup, dht)
        }
    };

    #[cfg(feature = "dns")]
    if let Some(names) = dns_names {
        start_dns(&args, names, dht, ip_prefixes.node_ip(&root_id));
    }
    #[cfg(not(feature = "dns"))]
    let _: Option<DhtClient> = dht;

    log::debug!("Waiting for stop signal");
    // not SIGPIPE: handling it replaces Rust's default of ignoring it, so every write to a
    // disconnected varlink client would stop kirad instead of failing with EPIPE
    let mut signals: Signals =
        Signals::new([SIGHUP, SIGTERM, SIGINT, SIGQUIT]).expect("failed to create signals");

    let signal = tokio::task::Builder::new()
        .name("Signal handler")
        .spawn(async move {
            while let Some(signal) = signals.next().await {
                match signal {
                    SIGHUP => println!("Received SIGHUP"),
                    SIGTERM => println!("Received SIGTERM"),
                    SIGINT => println!("Received SIGQUIT"),
                    SIGKILL => println!("Received SIGKILL"),
                    signal => {
                        log::debug!("Received unsupported signal: {signal}");
                        continue;
                    }
                }
                return;
            }
        })
        .unwrap();

    // we only await KIRA and not other tasks spawned
    // since KIRA should "finish" if task was crucial for its operation
    //   e. g.: API endpoint failure is not crucial for KIRA operation
    tokio::select! { _ = &mut kira => {}, _ = signal => {}}
    // no more forwarding updates during the cleanup
    kira.abort();

    if let Some(path) = args.benchmark_path.as_ref() {
        match kirad_lib::stats::write_summary(path, &stats, &root_id.to_string(), &stats_format) {
            Ok(()) => tracing::info!(path = %path.display(), "Wrote message statistics"),
            Err(err) => {
                tracing::error!(path = %path.display(), %err, "Writing message statistics failed")
            }
        }
    }

    // leave no stale forwarding state behind
    match cleanup {
        ForwardingCleanup::Gre {
            handle_rtnetlink,
            handle_nfnetlink,
        } => {
            if let Err(e) =
                remove_forwarding_state(&handle_rtnetlink, &handle_nfnetlink, &ip_prefixes).await
            {
                log::error!("Removing the forwarding state failed: {e}");
            }
        }
        #[cfg(feature = "srv6")]
        ForwardingCleanup::Srv6 {
            handle_rtnetlink,
            attach,
        } => {
            // detaches the eBPF program from all interfaces
            attach.abort();
            let _ = attach.await;
            if let Err(e) = remove_routes(&handle_rtnetlink, &ip_prefixes).await {
                log::error!("Removing the forwarding state failed: {e}");
            }
        }
    }
}

/// Serves the northbound interface of `kira` via varlink at `address`, unless it is `none`.
///
/// Exits the process if the varlink service cannot be started.
#[cfg(feature = "varlink")]
fn serve_varlink<C, const BUCKET_SIZE: usize, FT>(
    kira: Kira<C, BUCKET_SIZE, FT>,
    address: &str,
    ip_prefixes: IpPrefixes,
) -> Kira<C, BUCKET_SIZE, FT> {
    if address == "none" {
        return kira;
    }
    kira.serve_varlink(kira_lib::varlink::VarlinkConfig {
        address: address.to_owned(),
        ip_prefixes,
    })
    .unwrap_or_else(|e| {
        tracing::error!(error = %e, "Starting varlink service failed");
        std::process::exit(1);
    })
}

/// What is needed to remove the forwarding state on shutdown.
enum ForwardingCleanup {
    Gre {
        handle_rtnetlink: RouteNetlinkHandle,
        handle_nfnetlink: NetfilterNetlinkHandle,
    },
    #[cfg(feature = "srv6")]
    Srv6 {
        handle_rtnetlink: RouteNetlinkHandle,
        /// Task holding the eBPF program
        attach: tokio::task::JoinHandle<()>,
    },
}

/// The names of the node in the DNS zone of KIRA.
#[cfg(feature = "dns")]
struct DnsNames {
    zone: String,
    /// The fully qualified name of this node, if it has a usable one.
    fqdn: Option<String>,
    /// The fully qualified further names (`--dns-alias`).
    aliases: Vec<String>,
}

/// Returns the DNS zone and the names of this node.
///
/// Exits on invalid arguments.
#[cfg(feature = "dns")]
fn dns_names(args: &Args) -> DnsNames {
    let zone = dns::record::validate_name(&args.dns_zone)
        .unwrap_or_else(|e| Args::command().error(ErrorKind::InvalidValue, e).exit());

    // an explicitly configured name must be valid, the host name may not be usable
    let name = match &args.dns_name {
        Some(name) => Some(
            dns::record::validate_label(name)
                .unwrap_or_else(|e| Args::command().error(ErrorKind::InvalidValue, e).exit()),
        ),
        None => match host_name() {
            Ok(host) => match dns::record::validate_label(&host) {
                Ok(name) => Some(name),
                Err(e) => {
                    eprintln!("Host name not usable as DNS name, not registering a name: {e}");
                    None
                }
            },
            Err(e) => {
                eprintln!("Reading the host name failed, not registering a name: {e}");
                None
            }
        },
    };
    let fqdn = name.map(|name| format!("{name}.{zone}"));
    let mut aliases: Vec<String> = Vec::new();
    for alias in &args.dns_alias {
        let alias = dns::record::qualify(alias, &zone)
            .unwrap_or_else(|e| Args::command().error(ErrorKind::InvalidValue, e).exit());
        if Some(&alias) != fqdn.as_ref() && !aliases.contains(&alias) {
            aliases.push(alias);
        }
    }
    DnsNames {
        zone,
        fqdn,
        aliases,
    }
}

/// Starts the DNS resolver and registers the names of this node in the DHT.
#[cfg(feature = "dns")]
fn start_dns(args: &Args, names: DnsNames, dht: Option<DhtClient>, node_ip: Ipv6Addr) {
    let DnsNames {
        zone,
        fqdn,
        aliases,
    } = names;
    let Some(dht) = dht else {
        log::error!("No DHT access, DNS is disabled");
        return;
    };

    for fqdn in fqdn.iter().chain(&aliases) {
        tracing::info!(%fqdn, %node_ip, "Registering name in the DHT");
        tokio::task::Builder::new()
            .name("DNS registration")
            .spawn(dns::register(dht.clone(), fqdn.clone(), node_ip))
            .unwrap();
    }

    if args.dns_listen.is_empty() {
        return;
    }
    let config = dns::DnsServerConfig {
        zone,
        listen: args.dns_listen.clone(),
        upstream: args.dns_upstream,
        local: fqdn.map(|fqdn| (fqdn, node_ip)),
    };
    tokio::task::Builder::new()
        .name("DNS server")
        .spawn(dns::DnsServer::new(config, dht).run())
        .unwrap();
}

/// Returns the host name up to the first dot.
#[cfg(feature = "dns")]
fn host_name() -> std::io::Result<String> {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")?;
    Ok(host
        .trim()
        .split('.')
        .next()
        .unwrap_or_default()
        .to_string())
}
