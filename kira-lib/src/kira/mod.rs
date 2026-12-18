//! Provides interaction methods with the sans i/o implementation of the routing protocol of KIRA ([R²/KAD](kira_r2kad::R2Kad)).
//!
//! # Channels
//!
//! The [channels] module provide dedicated [Tokio](tokio) powered channels to
//! provide async communication in-between the different components
//! required by the routing protocol.
//!
//! For further information see the module documentation of [channels].

pub mod channels;
pub mod northbound;

use std::{
    collections::HashMap,
    fmt::Debug,
    marker::PhantomData,
    ops::Deref,
    sync::Mutex,
    time::Instant,
};

use channels::{
    R2KadInputChannels,
    R2KadOutputChannels,
    Received,
};
use futures::StreamExt;
pub use kira_forwarding::AsyncForwardingTables;
use kira_forwarding::{
    domain::r2kad::ForwardingTablesUpdate,
    tables::{
        AsyncKeyTable,
        AsyncNodeIdTable,
        AsyncPathIdTable,
        handle_r2kad_request,
    },
};
pub use kira_r2kad::r2kad::R2Kad;
use kira_r2kad::{
    Input,
    context::UseCaseContext,
    domain::{
        InsertionStrategy,
        NodeId,
        RoutingTable,
        ULNState,
        ULNTable,
        UnderlayNeighborId,
        VicinityGraph,
    },
    r2kad::Result,
    runtime::{
        R2KadRuntime,
        UseCaseRuntime,
    },
    use_cases::northbound::Subscription,
};
use northbound::{
    NorthboundRequest,
    Subscriptions,
};
use tokio::{
    sync::mpsc,
    task::yield_now,
    time,
};
use tracing::{
    Instrument,
    Level,
    debug_span,
    info_span,
    instrument,
    trace_span,
};

use crate::{
    io::{
        receiver::{
            AsyncProtocolMessageReceiver,
            error::RecvError,
        },
        sender::{
            AsyncProtocolMessageSender,
            error::SenderError,
        },
    },
    underlay::UnderlayNeighborUpdatesRx,
};

/// Buffer sizes of channels used to connect components.
mod buffer_size {
    /// Buffer size of received messages.
    pub const RECV_MESSAGE: usize = 16;

    /// Buffer size of messages to send.
    ///
    /// Kept small to induce back-pressure to R²/KAD if message sender can't
    /// cope with the amount.
    pub const SEND_MESSAGE: usize = 16;

    /// Buffer size of update to the forwarding tables.
    ///
    /// Large so we don't stall if e.g. a link-failure produces many updates.
    pub const FORWARDING: usize = 128;

    /// Buffer size of underlay updates.
    pub const UNDERLAY: usize = 16;
}

/// Main KIRA protocol instance.
///
/// The KIRA protocol instance is the orchestrator of the main KIRA components:
///
/// 1. sans i/o implementation of the [R²/KAD](R2Kad) routing protocol
/// 2. [forwarding layer](kira_forwarding::AsyncForwardingTables)
/// 3. [underlay observer](crate::underlay).
/// 4. i/o implementation for sending and receiving protocol messages: [io](crate::io).
#[derive(Debug)]
pub struct Kira<C, const BUCKET_SIZE: usize, FT> {
    r2kad: R2Kad<C, BUCKET_SIZE>,
    _forwarding_tables: PhantomData<FT>,

    rx_channels: R2KadInputChannels,
    tx_channels: R2KadOutputChannels,
    subscriptions: Subscriptions,
}

impl<C, const BUCKET_SIZE: usize, FT, FTE> Kira<C, BUCKET_SIZE, FT>
where
    FT: AsyncForwardingTables + 'static,
    FT: AsyncNodeIdTable<Error = FTE>,
    FT: AsyncPathIdTable<Error = FTE>,
    FT: AsyncKeyTable<Error = FTE>,
    FTE: std::error::Error,
    C: UseCaseContext, // root-id for API -- should probably be queried explicitly by API
{
    /// Create fully functional [Kira] instance.
    ///
    /// It sets up various [tasks][tokio::task] for driving progress
    /// of the individual components (fast forwarding table, R²/KAD instance, ...)
    /// individually in an async manner.
    /// This method needs to be spawned inside a [tokio] runtime or it will panic.
    ///
    /// If you want to connect custom components for debugging use [Self::with_channels]
    pub fn with_components(
        r2kad: R2Kad<C, BUCKET_SIZE>,
        mut forwarding_tables: FT,
        mut underlay_updates: UnderlayNeighborUpdatesRx,
        mut pm_receiver: impl AsyncProtocolMessageReceiver + Debug + 'static,
        mut pm_sender: impl AsyncProtocolMessageSender + Debug + 'static,
    ) -> Self {
        // forwarding tables
        let (fwtables_tx, mut fwtables_rx) = mpsc::channel(buffer_size::FORWARDING);
        tokio::task::Builder::new()
            .name("KIRA: Forwarding Tables Channel").spawn(async move {
            loop {
                let Some((req, kira_span)): Option<(ForwardingTablesUpdate, tracing::Span)> =
                    fwtables_rx.recv().await
                else {
                    break;
                };
                let update = req.to_string();
                if let Err(e) = handle_r2kad_request(&mut forwarding_tables, req).instrument(kira_span).await {
                    log::error!(target: "forwarding_tables", "Handling a ForwardingTablesUpdate failed: {e} [{update}]");
                }
            }
        }).unwrap();

        // underlay observer
        let (underlay_tx, underlay_rx) = mpsc::channel(buffer_size::UNDERLAY);
        // adapt stream
        tokio::task::Builder::new()
            .name("Underlay Observer channel")
            .spawn(async move {
                while let Some(update) = underlay_updates.next().await {
                    log::trace!(target: "underlay_observer::update", "Update: {update:?}");
                    if underlay_tx.send(update).await.is_err() {
                        break;
                    }
                }
            })
            .unwrap();

        let (pm_receiver_tx, pm_receiver_rx) = mpsc::channel(buffer_size::RECV_MESSAGE);
        tokio::task::Builder::new().name("KIRA: Protocol Message Receiver channel").spawn(async move {
            while let Some(recv) = pm_receiver.recv().await {
                match recv {
                    Ok(msg) => {
                        let _ = pm_receiver_tx.send(msg).await;
                    }
                    Err(RecvError::Closed) => {
                        log::debug!(target: "kira", "Protocol message receiver closed");
                        break;
                    }
                    Err(other_error) => {
                        log::error!(target: "kira", "Error on receiving protocol messages: {other_error}")
                    }
                }
            }
            log::debug!(target: "kira", "Protocol message receiver finished: {pm_receiver:?}");
        }).unwrap();

        let (pm_sender_tx, mut pm_sender_rx) = mpsc::channel(buffer_size::SEND_MESSAGE);
        tokio::task::Builder::new().name("KIRA: Protocol Message Sender channel").spawn(async move {
            while let Some((msg, dest, kira_span)) = pm_sender_rx.recv().await {
                match pm_sender.send_message(msg, dest).instrument(kira_span).await {
                    Ok(()) => {}
                    Err(SenderError::Closed) => {
                        log::debug!(target: "kira", "Protocol message sender closed: {}", SenderError::Closed);
                        break;
                    }
                    Err(other_error) => {
                        kira_r2kad::rate_limited!(|suppressed| log::error!(
                            target: "kira",
                            "Sending protocol message failed: {other_error} ({suppressed} similar messages suppressed)"
                        ))
                    }
                }
            }
            log::warn!(target: "kira", "Channel for sending protocol messages closed");
        }).unwrap();

        let rx_channels = R2KadInputChannels {
            protocol_input: pm_receiver_rx,
            underlay: underlay_rx,
            northbound: None,
            dropped_packets: None,
        };

        let tx_channels = R2KadOutputChannels {
            protocol: pm_sender_tx,
            forwarding: Some(fwtables_tx),
        };

        Self::with_channels(r2kad, rx_channels, tx_channels)
    }
}
impl<C, const BUCKET_SIZE: usize, FT> Kira<C, BUCKET_SIZE, FT> {
    /// Connects a receiver of [northbound interface](kira_r2kad::use_cases::northbound)
    /// requests of overlay applications (e.g. the DHT module).
    pub fn with_northbound(mut self, receiver: channels::NorthboundReceiver) -> Self {
        self.rx_channels.northbound = Some(receiver);
        self
    }

    /// Serves the [northbound interface](kira_r2kad::use_cases::northbound) via the
    /// [varlink service](crate::varlink) `edu.kit.tm.telematics.kira`.
    ///
    /// The service runs on a dedicated thread.
    #[cfg(feature = "varlink")]
    pub fn serve_varlink(self, config: crate::varlink::VarlinkConfig) -> std::io::Result<Self> {
        let (sender, receiver) = crate::varlink::channel();
        crate::varlink::spawn(config, sender)?;
        Ok(self.with_northbound(receiver))
    }

    /// Feeds the data packets the forwarding tier dropped because of an unknown PathIP into
    /// the routing protocol, e.g., from
    /// `kira_forwarding::nflog::listen_dropped_packets` (feature `nft` of kira-forwarding).
    pub fn with_dropped_packets(
        mut self,
        dropped_packets: channels::DroppedPacketReceiver,
    ) -> Self {
        self.rx_channels.dropped_packets = Some(dropped_packets);
        self
    }

    /// Create a new [Kira] instance.
    ///
    /// This instance can be started using [Kira::start].
    pub fn with_channels(
        r2kad: R2Kad<C, BUCKET_SIZE>,
        rx_channels: R2KadInputChannels,
        tx_channels: R2KadOutputChannels,
    ) -> Self {
        Self {
            r2kad,
            _forwarding_tables: Default::default(),
            rx_channels,
            tx_channels,
            subscriptions: Subscriptions::default(),
        }
    }
}

impl<C, const BUCKET_SIZE: usize, FT> Kira<C, BUCKET_SIZE, FT>
where
    C: UseCaseContext,
    C::Runtime: Deref<Target = R2KadRuntime>,
    C::Runtime: UseCaseRuntime,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>> + Debug,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE> + Debug,
    C::InsertionStrategy: InsertionStrategy<C::RoutingTable, C::UnderlayNeighborTable, BUCKET_SIZE>,
    C::VicinityGraph: VicinityGraph + Debug,
{
    /// Starts the R²/KAD routing protocol instance.
    #[instrument(level = Level::TRACE, target = "kira", name = "kira_loop", skip_all)]
    pub async fn start(mut self) {
        let Self {
            ref mut r2kad,
            ref mut rx_channels,
            ref mut tx_channels,
            ref mut subscriptions,
            ..
        } = self;

        let span = Mutex::new(info_span!(target: "kira", "startup_r2kad"));
        {
            let _startup = span.lock().unwrap();
            let _startup = _startup.enter();
            let now = Instant::now();
            if let Err(e) = r2kad.startup(now) {
                log::error!(target: "kira", "Error on startup of R²/KAD: {e}");
                return;
            }
        }

        loop {
            // process output firstly to capture startup output
            // TRACE: a span for every iteration
            let collect_output =
                trace_span!(target: "kira", parent: span.lock().unwrap().deref(), "collect_output");
            async {
                while let Some(output) = r2kad.poll_output() {
                    let output_processing = debug_span!(target: "kira", "process_output", ?output);
                    if channels::output_fan_out(output, tx_channels, subscriptions)
                        .instrument(output_processing)
                        .await
                        .is_none()
                    {
                        log::debug!(target: "kira", "Stopping KIRA as output channel is closed");
                        return;
                    }
                }
            }
            .instrument(collect_output)
            .await;

            for id in subscriptions.take_gone() {
                if let Err(e) = r2kad.handle_input(Input::Unsubscribe(id), Instant::now()) {
                    tracing::error!(target: "kira", error=%e, "Error on ending subscription {id}");
                    return;
                }
            }

            yield_now().await;

            // handle the rare case that the protocol instance does not utilize a single timer
            let Some(timer_due) = r2kad.poll_timeout() else {
                log::warn!(target: "kira", "R²/KAD has no timeout");
                log::trace!(target: "kira", "Waiting for new input events");

                // only process Input events then
                let Some(received) = channels::input_fan_in(rx_channels).await else {
                    log::info!(target: "kira", "Fan in channel closed and no timers left");
                    return;
                };
                *span.lock().unwrap() = debug_span!(target: "kira", "process_input", ?received);
                let span = span.lock().unwrap();
                let _process_input = span.enter();

                if let Err(e) = Self::process(r2kad, subscriptions, received) {
                    log::error!(target: "kira", "Error on handle_input: {e}");
                    return;
                }

                continue;
            };

            //time::sleep(Duration::from_secs(2)).await;
            log::trace!(target: "kira", "Waiting for new input events or timeout ({timer_due:?})");
            tokio::select! {
                biased; // poll in order since we check timers on handling input regardlessly

                Some(received) = channels::input_fan_in(rx_channels) => {
                    *span.lock().unwrap() = debug_span!(target: "kira", "process_input", ?received);
                    let span = span.lock().unwrap();
                    let _process_input = span.enter();

                    if let Err(e) = Self::process(r2kad, subscriptions, received) {
                        tracing::error!(target: "kira", error=%e, "Error on handle_input");
                        return;
                    }
                }
                _ = time::sleep_until(timer_due.into()) => {
                    *span.lock().unwrap() = debug_span!(target: "kira", "process_timeout");
                    let span = span.lock().unwrap();
                    let _process_timeout = span.enter();

                    let now = Instant::now();
                    if let Err(e) = r2kad.handle_timeout(now) {
                        tracing::error!(target: "kira", error=%e, "Error on handle_timeout");
                        return;
                    }
                }
                // no else required because timer MUST complete
            }
        }
    }

    /// Handles what [input_fan_in](channels::input_fan_in) received.
    fn process(
        r2kad: &mut R2Kad<C, BUCKET_SIZE>,
        subscriptions: &mut Subscriptions,
        received: Received,
    ) -> Result<()> {
        let now = Instant::now();
        let request = match received {
            Received::Input(input, received_at) => {
                return r2kad.handle_received(input, received_at, now);
            }
            Received::Northbound(request) => request,
        };
        // queries are answered from the state as of the last timeout
        r2kad.handle_timeout(now)?;
        // the requester may have given up waiting
        match request {
            NorthboundRequest::NodeId(responder) => {
                let _ = responder.send(r2kad.node_id());
            }
            NorthboundRequest::Closest { key, n, responder } => {
                let _ = responder.send(r2kad.closest(&key, n));
            }
            NorthboundRequest::NextHop { key, responder } => {
                let _ = responder.send(r2kad.next_hop(&key));
            }
            NorthboundRequest::Contact { id, responder } => {
                let _ = responder.send(r2kad.contact(&id));
            }
            NorthboundRequest::RoutingTable(responder) => {
                let _ = responder.send(r2kad.routing_table());
            }
            NorthboundRequest::UnderlayNeighborTable(responder) => {
                let _ = responder.send(r2kad.underlay_neighbor_table());
            }
            NorthboundRequest::VicinityGraph(responder) => {
                let _ = responder.send(r2kad.vicinity_graph());
            }
            NorthboundRequest::KeyRoute { key, responder } => {
                let _ = responder.send(r2kad.key_route(&key));
            }
            NorthboundRequest::MonitorRoutingTable {
                initial,
                selection,
                subscriber,
            } => {
                let id = subscriptions.subscribe(subscriber);
                let subscription = Subscription::MonitorRoutingTable { initial, selection };
                r2kad.handle_input(Input::Subscribe(id, subscription), now)?;
            }
        }
        Ok(())
    }
}
