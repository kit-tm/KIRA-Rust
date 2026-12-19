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
mod components;
pub mod northbound;

use std::{
    collections::HashMap,
    fmt::Debug,
    ops::Deref,
    time::Instant,
};

use channels::{
    R2KadInputChannels,
    R2KadOutputChannels,
    Received,
};
pub use components::ChannelConfig;
pub use kira_forwarding::AsyncForwardingTables;
use kira_forwarding::tables::{
    AsyncKeyTable,
    AsyncNodeIdTable,
    AsyncPathIdTable,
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
        receiver::AsyncProtocolMessageReceiver,
        sender::AsyncProtocolMessageSender,
    },
    underlay::UnderlayNeighborUpdatesRx,
};

/// Main KIRA protocol instance.
///
/// The KIRA protocol instance is the orchestrator of the main KIRA components:
///
/// 1. sans i/o implementation of the [R²/KAD](R2Kad) routing protocol
/// 2. [forwarding layer](kira_forwarding::AsyncForwardingTables)
/// 3. [underlay observer](crate::underlay).
/// 4. i/o implementation for sending and receiving protocol messages: [io](crate::io).
#[derive(Debug)]
pub struct Kira<C, const BUCKET_SIZE: usize> {
    r2kad: R2Kad<C, BUCKET_SIZE>,

    rx_channels: R2KadInputChannels,
    tx_channels: R2KadOutputChannels,
    subscriptions: Subscriptions,
}

impl<C, const BUCKET_SIZE: usize> Kira<C, BUCKET_SIZE> {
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

    /// Creates a [Kira] instance driving its components.
    ///
    /// Spawns a [tokio] task per component, connected to R²/KAD by channels with the sizes of
    /// `buffers`, so it needs to be called inside a [tokio] runtime. Start the instance with
    /// [Kira::start].
    pub fn with_components<FT, FTE>(
        r2kad: R2Kad<C, BUCKET_SIZE>,
        forwarding_tables: FT,
        underlay_updates: UnderlayNeighborUpdatesRx,
        pm_receiver: impl AsyncProtocolMessageReceiver + Debug + 'static,
        pm_sender: impl AsyncProtocolMessageSender + Debug + 'static,
        buffers: ChannelConfig,
    ) -> Self
    where
        FT: AsyncForwardingTables + 'static,
        FT: AsyncNodeIdTable<Error = FTE>,
        FT: AsyncPathIdTable<Error = FTE>,
        FT: AsyncKeyTable<Error = FTE>,
        FTE: std::error::Error,
    {
        let inputs = R2KadInputChannels {
            protocol_input: components::spawn_message_receiver(pm_receiver, buffers.recv_message),
            underlay: underlay_updates,
            northbound: None,
            dropped_packets: None,
        };
        let outputs = R2KadOutputChannels {
            protocol: components::spawn_message_sender(pm_sender, buffers.send_message),
            forwarding: Some(components::spawn_forwarding_tables(
                forwarding_tables,
                buffers.forwarding,
            )),
        };
        Self::with_channels(r2kad, inputs, outputs)
    }

    /// Creates a [Kira] instance whose components are driven behind `rx_channels` and
    /// `tx_channels` by the caller, e.g. to connect test doubles.
    ///
    /// This instance can be started using [Kira::start].
    pub fn with_channels(
        r2kad: R2Kad<C, BUCKET_SIZE>,
        rx_channels: R2KadInputChannels,
        tx_channels: R2KadOutputChannels,
    ) -> Self {
        Self {
            r2kad,
            rx_channels,
            tx_channels,
            subscriptions: Subscriptions::default(),
        }
    }
}

impl<C, const BUCKET_SIZE: usize> Kira<C, BUCKET_SIZE>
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

        // the span of the last startup, input or timeout: the parent of the outputs it caused
        let mut cause = info_span!(target: "kira", "startup_r2kad");
        if let Err(e) = cause.in_scope(|| r2kad.startup(Instant::now())) {
            log::error!(target: "kira", "Error on startup of R²/KAD: {e}");
            return;
        }

        loop {
            // process output firstly to capture startup output
            // TRACE: a span for every iteration
            let collect_output = trace_span!(target: "kira", parent: &cause, "collect_output");
            let delivered = async {
                while let Some(output) = r2kad.poll_output() {
                    let output_processing = debug_span!(target: "kira", "process_output", ?output);
                    if channels::output_fan_out(output, tx_channels, subscriptions)
                        .instrument(output_processing)
                        .await
                        .is_none()
                    {
                        return false;
                    }
                }
                true
            }
            .instrument(collect_output)
            .await;
            if !delivered {
                log::debug!(target: "kira", "Stopping KIRA as output channel is closed");
                return;
            }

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
                cause = debug_span!(target: "kira", "process_input", ?received);
                if let Err(e) = cause.in_scope(|| Self::process(r2kad, subscriptions, received)) {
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
                    cause = debug_span!(target: "kira", "process_input", ?received);
                    if let Err(e) = cause.in_scope(|| Self::process(r2kad, subscriptions, received)) {
                        tracing::error!(target: "kira", error=%e, "Error on handle_input");
                        return;
                    }
                }
                _ = time::sleep_until(timer_due.into()) => {
                    cause = debug_span!(target: "kira", "process_timeout");
                    if let Err(e) = cause.in_scope(|| r2kad.handle_timeout(Instant::now())) {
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kira_r2kad::{
        context::SyncContext,
        domain::{
            InterfaceId,
            UnderlayNeighborUpdate,
        },
    };
    use tokio::sync::mpsc;

    use super::*;

    #[tokio::test]
    async fn stops_when_an_output_channel_is_closed() {
        let r2kad = R2Kad::<SyncContext<_, _, _, _, _>, 20>::builder()
            .current_time(Instant::now())
            .build();
        let (_messages_tx, messages_rx) = mpsc::channel(1);
        let (underlay_tx, underlay_rx) = mpsc::unbounded_channel();
        let (protocol_tx, protocol_rx) = mpsc::channel(1);
        drop(protocol_rx);
        let kira = Kira::with_channels(
            r2kad,
            R2KadInputChannels {
                protocol_input: messages_rx,
                underlay: underlay_rx,
                northbound: None,
                dropped_packets: None,
            },
            R2KadOutputChannels {
                protocol: protocol_tx,
                forwarding: None,
            },
        );
        // an interface coming up makes R²/KAD greet its underlay neighbors
        underlay_tx
            .send(UnderlayNeighborUpdate::InterfaceUp(
                InterfaceId::try_from(1).unwrap(),
            ))
            .unwrap();

        tokio::time::timeout(Duration::from_secs(10), kira.start())
            .await
            .expect("KIRA should stop as its messages can't be sent");
    }
}
