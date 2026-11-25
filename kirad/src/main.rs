use std::{
    collections::HashSet,
    num::NonZeroU32,
};

use clap::{
    CommandFactory,
    Parser,
    error::ErrorKind,
};
use futures::StreamExt;
use kira_forwarding::{
    netlink::{
        NETLINK_NETFILTER,
        new_connection,
        remove_forwarding_state,
    },
    tables::native_tables::NativeFwdTables,
};
use kira_lib::{
    Kira,
    io::udp::async_channel,
    underlay::observe_underlay,
};
use kira_r2kad::{
    R2Kad,
    context::SyncContext,
    domain::{
        DEFAULT_NODE_IP_PREFIX,
        DEFAULT_PATH_IP_PREFIX,
        IpPrefixes,
        Ipv6Prefix16,
        NodeId,
    },
};
use kirad_lib::R2KadMessageFormat;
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
    /// The path to print the benchmarks after execution.
    ///
    /// This also enables benchmarking mode which disables logging.
    #[clap(short, long, value_parser, env = "BENCH_PATH")]
    benchmark_path: Option<String>,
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
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let root_id: NodeId = args.root_id.unwrap_or_else(NodeId::random);
    let ip_prefixes = IpPrefixes::new(args.node_ip_prefix, args.path_ip_prefix)
        .unwrap_or_else(|e| Args::command().error(ErrorKind::ArgumentConflict, e).exit());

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

    let excluded_interfaces = args.excluded_interfaces.map_or_else(
        // DEFAULT: ignore loopback
        || HashSet::from([NonZeroU32::new(1).unwrap().into()]),
        |vec| {
            HashSet::from_iter(
                vec.into_iter()
                    .map(|id| NonZeroU32::new(id).expect("Valid InterfaceId > 0").into()),
            )
        },
    );

    // start underlay observation
    let (connection, handle, mut underlay_updates, handle_rtnetlink) =
        observe_underlay(excluded_interfaces.clone())
            .expect("observing underlay neighborhood failed");
    tokio::task::Builder::new()
        .name("Underlay Connection")
        .spawn(connection)
        .unwrap();

    // duplicate mpsc underlay updates channel for fwd_tables and R²/KAD
    let (tx1, underlay_updates1) = futures::channel::mpsc::unbounded();
    let (tx2, underlay_updates2) = futures::channel::mpsc::unbounded();
    tokio::task::Builder::new()
        .name("fork underlay updates")
        .spawn(async move {
            while let Some(update) = underlay_updates.next().await {
                if tx1.unbounded_send(update.clone()).is_err()
                    || tx2.unbounded_send(update).is_err()
                {
                    break;
                }
            }

            log::debug!("fork underlay updates finished");
        })
        .unwrap();

    let (connection_nfnetlink, handle_nfnetlink, _) = new_connection(NETLINK_NETFILTER).unwrap();
    tokio::task::Builder::new()
        .name("Netfilter Connection")
        .spawn(connection_nfnetlink)
        .unwrap();

    // kept to remove the forwarding state on shutdown
    let cleanup_handles = (handle_rtnetlink.clone(), handle_nfnetlink.clone());
    let (fwd_tables, attach_ips) = NativeFwdTables::new(
        root_id,
        ip_prefixes,
        handle_rtnetlink,
        handle_nfnetlink,
        handle.clone(),
        underlay_updates1,
    )
    .await;

    tokio::task::Builder::new()
        .name("attach NodeIds to interfaces")
        .spawn(attach_ips)
        .unwrap();

    // create message sender and receiver
    let (pm_sender, pm_receiver) = async_channel(
        args.socket_port,
        args.format.into(),
        handle,
        excluded_interfaces,
        root_id,
    )
    .await
    .expect("socket creation failed");
    let addr = pm_sender.local_addr().expect("failed to get bind addr");
    tracing::info!(socket_address = %addr, "Bound to socket");

    let r2kad = R2Kad::<SyncContext<_, _, _, _, _>, BUCKET_SIZE>::builder()
        .root_id(root_id)
        .current_time(std::time::Instant::now())
        .build();

    let kira = Kira::with_components(r2kad, fwd_tables, underlay_updates2, pm_receiver, pm_sender);
    #[cfg(feature = "varlink")]
    let kira = if args.varlink == "none" {
        kira
    } else {
        kira.serve_varlink(kira_lib::varlink::VarlinkConfig {
            address: args.varlink,
            ip_prefixes,
        })
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "Starting varlink service failed");
            std::process::exit(1);
        })
    };
    let mut kira = tokio::task::Builder::new()
        .name("KIRA main loop")
        .spawn(kira.start())
        .unwrap();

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

    // leave no stale forwarding state behind
    let (handle_rtnetlink, handle_nfnetlink) = cleanup_handles;
    if let Err(e) =
        remove_forwarding_state(&handle_rtnetlink, &handle_nfnetlink, &ip_prefixes).await
    {
        log::error!("Removing the forwarding state failed: {e}");
    }
}
