use std::{
    fmt::Debug,
    num::NonZeroUsize,
    time::Duration,
};

use derive_more::From;

use crate::{
    domain::{
        NodeId,
        Nonce,
        Path,
        RoutingTable,
        SourceRoute,
        ULNTable,
        protocol_message::{
            CommonHeader,
            ProtocolMessage,
            ProtocolMessageKind,
            ReqRspMessage,
        },
    },
    use_cases::{
        UseCaseContext,
        UseCaseRuntime,
    },
};

mod hash_table;
pub use hash_table::*;

/// Default timeout duration of RPCs by the DHT use cases.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// The lower bound of nodes storing a key-value pair with [RedundancyFactor::HalfBucketSize].
pub const MIN_REDUNDANCY: NonZeroUsize = NonZeroUsize::new(4).unwrap();

#[derive(Debug, Default, PartialEq, Eq, From, Clone, Copy)]
/// The redundancy factor ensures that data is stored at multiple locations to prevent loss if nodes
/// go offline.
///
/// The replicas are stored at the key-wise closest nodes.
/// You can resolve the concrete number of nodes using [RedundancyFactor::resolve].
///
/// The redundancy factor *includes* the key-wise closest node.
pub enum RedundancyFactor {
    /// Half the bucket size *k*, but at least [MIN_REDUNDANCY] nodes, which suffices for
    /// redundancy and halves the replication traffic compared to [RedundancyFactor::BucketSize].
    ///
    /// Fewer nodes store a key-value pair if fewer are known.
    #[default]
    HalfBucketSize,
    /// The bucket size *k*.
    BucketSize,
    /// A fixed number of nodes.
    #[from]
    Fixed(NonZeroUsize),
}

impl RedundancyFactor {
    /// Resolve the concrete [RedundancyFactor] factor.
    ///
    /// # Examples
    ///
    /// ```
    /// # use kira_r2kad::domain::dht::RedundancyFactor;
    ///
    /// let bucket_size = 20;
    /// let fixed = 42;
    ///
    /// // When set to BucketSize it should return the provided bucket size.
    /// let bucket_redundancy = RedundancyFactor::BucketSize;
    /// assert_eq!(bucket_redundancy.resolve(bucket_size).get(), bucket_size);
    /// // The default RedundancyFactor is HalfBucketSize, at least four nodes.
    /// assert_eq!(RedundancyFactor::default().resolve(bucket_size).get(), bucket_size / 2);
    /// assert_eq!(RedundancyFactor::HalfBucketSize.resolve(6).get(), 4);
    /// assert_eq!(RedundancyFactor::HalfBucketSize.resolve(1).get(), 4);
    ///
    /// // When set to a fixed value it should return the fixed value.
    /// let fixed_redundancy = RedundancyFactor::Fixed(fixed.try_into().unwrap());
    /// assert_eq!(fixed_redundancy.resolve(bucket_size).get(), fixed);
    /// ```
    pub fn resolve(&self, bucket_size: usize) -> NonZeroUsize {
        match self {
            Self::HalfBucketSize => (bucket_size / 2)
                .max(MIN_REDUNDANCY.get())
                .try_into()
                .expect("at least MIN_REDUNDANCY"),
            Self::BucketSize => bucket_size.try_into().expect("bucket size > 0"),
            Self::Fixed(redundancy) => *redundancy,
        }
    }
}

/// Returns the next overlay hop towards the `target` (key or [NodeId]) by key-based routing:
/// the contact closest to the `target` that is closer than this node, or this node itself.
pub(crate) fn next_overlay_hop<C, const BUCKET_SIZE: usize>(context: &C, target: &NodeId) -> NodeId
where
    C: UseCaseContext,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
{
    context
        .routing_table()
        .next_hop(target)
        .map_or(*context.root_id(), |contact| *contact.id())
}

/// Constructs a DHT message of this node to the `destination` (key or [NodeId]).
///
/// The source route is set when sending it ([send_to_node]).
pub(crate) fn construct_dht_msg<C, T>(
    context: &C,
    kind: ProtocolMessageKind,
    nonce: Nonce,
    destination: NodeId,
    data: T,
) -> ReqRspMessage<T>
where
    C: UseCaseContext,
    C::UnderlayNeighborTable: ULNTable,
    T: std::fmt::Debug,
{
    ReqRspMessage {
        common_header: CommonHeader::new(
            kind,
            *context.root_id(),
            destination,
            Some(nonce),
            *context.uln_table().state_seq_nr(),
            context.uln_table().size(),
        ),
        not_via: None,
        data,
        source_route: SourceRoute::new(*context.root_id(), Path::from(*context.root_id())),
    }
}

/// Sends a DHT message to the NodeIP of the `node` (an overlay hop) via the forwarding tier.
///
/// DHT messages don't follow source routes: the source route only consists of this node and
/// the `node`, which keeps the messages small. A message to this node is delivered locally.
pub(crate) fn send_to_node<C, T>(context: &C, mut message: ReqRspMessage<T>, node: NodeId)
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    T: std::fmt::Debug,
    ReqRspMessage<T>: Into<ProtocolMessage>,
{
    message.source_route = SourceRoute::new(*context.root_id(), Path::from(node));
    context
        .runtime()
        .send_message_to_node(message, &node, context.root_id());
}
