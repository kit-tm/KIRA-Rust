//! RPCs between the DHT modules and their binary encoding.
//!
//! Every message is one UDP datagram sent via the fast-forwarding tier to the IPv6
//! address of a node. It starts with the magic `KDHT`, the version and a nonce that the
//! response echoes.
//!
//! Integers are big-endian. Byte strings and lists carry a 16 bit length.
//!
//! Requests carry their [Origin], the response goes straight to its address.
//! Key-based routed requests (Store, Fetch) also count their overlay hops.
//! The root replicates accepted writes and deletes directly to the replicas
//! ([Request::Replicate]).
//!
//! Holders synchronize entries ([Request::Sync]) with a digest or with the values; a sync
//! is only answered ([Response::SyncAck]) if it asks for an acknowledgement. The receiver
//! pulls the values it lacks or holds in an older revision from the sender
//! ([Request::Pull], answered by [Response::Pulled]).

use std::{
    io::{
        Cursor,
        Read,
        Seek,
        Write,
    },
    net::Ipv6Addr,
    time::Duration,
};

use binrw::{
    BinRead,
    BinResult,
    BinWrite,
    Endian,
    binrw,
};
use derive_more::From;
use kira_r2kad::domain::NodeId;

use crate::{
    entry::{
        EntryType,
        Selector,
    },
    store::{
        PublishMode,
        UnitStat,
    },
    token::{
        Fingerprint,
        Token,
    },
    units::{
        Content,
        Elements,
        SyncEntry,
        SyncUnit,
        Units,
    },
};

/// Version of the encoding.
pub const VERSION: u8 = 1;

/// Largest payload of a UDP datagram over IPv6 without jumbograms.
pub const MAX_DATAGRAM: usize = 65_527;

/// A DHT message: A request or the response to one.
#[binrw]
#[brw(big, magic = b"KDHT")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Version of the encoding.
    ///
    /// Messages of other versions are dropped.
    #[br(assert(version == VERSION))]
    pub version: u8,
    /// Identifies a request-response pair.
    pub nonce: u64,
    /// The request or response.
    pub body: Body,
}

impl Message {
    /// A message of the current version.
    pub fn new(nonce: u64, body: impl Into<Body>) -> Self {
        Self {
            version: VERSION,
            nonce,
            body: body.into(),
        }
    }

    /// Encodes the message.
    ///
    /// Fails if a byte string or list exceeds 16 bit lengths.
    pub fn encode(&self) -> BinResult<Vec<u8>> {
        let mut buffer = Cursor::new(Vec::new());
        self.write(&mut buffer)?;
        Ok(buffer.into_inner())
    }

    /// Decodes a message.
    ///
    /// Trailing bytes are an error.
    pub fn decode(datagram: &[u8]) -> BinResult<Self> {
        let mut reader = Cursor::new(datagram);
        let message = Self::read(&mut reader)?;
        if reader.position() != datagram.len() as u64 {
            return Err(binrw::Error::AssertFail {
                pos: reader.position(),
                message: "trailing bytes".to_string(),
            });
        }
        Ok(message)
    }
}

/// Body of a [Message]: a request or the response to one.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq, From)]
pub enum Body {
    /// A request.
    #[brw(magic = 1u8)]
    Request(Request),
    /// The response to a request.
    #[brw(magic = 2u8)]
    Response(Response),
}

/// A request to another DHT module.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Write, Delete or Refresh of the data owner, routed to the root by key.
    ///
    /// Answered by [Response::Published].
    #[brw(magic = 1u8)]
    Publish(PublishReq),
    /// A Write or Delete the root accepted, sent directly to the replicas with the
    /// granted lifetime. The origin is the root. Not answered.
    #[brw(magic = 2u8)]
    Replicate(PublishReq),
    /// Fetch or Stat of a requester, routed by key to the first holder or the root.
    ///
    /// Answered by [Response::Values] or [Response::Stat].
    #[brw(magic = 3u8)]
    Fetch(FetchReq),
    /// State of an entry, sent directly to another holder.
    ///
    /// Answered by [Response::SyncAck] only if it asks for an acknowledgement.
    #[brw(magic = 4u8)]
    Sync(SyncReq),
    /// Values needed after a [Request::Sync], requested from its sender.
    ///
    /// Answered by [Response::Pulled].
    #[brw(magic = 5u8)]
    Pull(PullReq),
}

/// The response to a [Request].
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    /// The root accepted a [Request::Publish].
    #[brw(magic = 1u8)]
    Published(PublishRsp),
    /// Values of an entry, the response to a Fetch.
    #[brw(magic = 2u8)]
    Values(ValuesRsp),
    /// Metadata of an entry, the response to a Stat.
    #[brw(magic = 3u8)]
    Stat(StatRsp),
    /// The receiver holds the units of a [Request::Sync] that asked for it.
    #[brw(magic = 4u8)]
    SyncAck,
    /// The pulled values, the response to a [Request::Pull].
    #[brw(magic = 5u8)]
    Pulled(PulledRsp),
    /// The request failed.
    #[brw(magic = 6u8)]
    Error(RpcError),
}

/// The node that sent a request.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Origin {
    /// NodeID of the node.
    #[br(map = |bytes: [u8; NodeId::SIZE]| NodeId::from(bytes))]
    #[bw(map = |id: &NodeId| id.to_be_bytes())]
    pub id: NodeId,
    /// IPv6 address of the node.
    #[br(map = |bytes: [u8; 16]| Ipv6Addr::from(bytes))]
    #[bw(map = |address: &Ipv6Addr| address.octets())]
    pub address: Ipv6Addr,
}

/// Write, Delete or Refresh at the root.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReq {
    /// The data owner.
    pub origin: Origin,
    /// Overlay hops so far.
    pub hops: u8,
    /// The entry.
    #[br(map = |bytes: [u8; NodeId::SIZE]| NodeId::from(bytes))]
    #[bw(map = |id: &NodeId| id.to_be_bytes())]
    pub key: NodeId,
    /// Type of the entry.
    pub entry_type: WireEntryType,
    /// The element.
    pub selector: WireSelector,
    /// Revision of the data owner.
    pub revision: u64,
    /// Requested lifetime.
    pub lifetime: Millis,
    /// Token of the data owner.
    #[br(map = Token)]
    #[bw(map = |token: &Token| token.0)]
    pub token: Token,
    /// What to do.
    pub mode: WirePublishMode,
}

/// Mode of a [PublishReq].
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WirePublishMode {
    /// Write the value.
    #[brw(magic = 0u8)]
    Write(Bytes),
    /// Replace the value with a tombstone.
    #[brw(magic = 1u8)]
    Delete,
    /// Extend the lifetime.
    #[brw(magic = 2u8)]
    Refresh,
}

impl From<WirePublishMode> for PublishMode {
    fn from(mode: WirePublishMode) -> Self {
        match mode {
            WirePublishMode::Write(value) => Self::Write(value.0),
            WirePublishMode::Delete => Self::Delete,
            WirePublishMode::Refresh => Self::Refresh,
        }
    }
}

impl From<PublishMode> for WirePublishMode {
    fn from(mode: PublishMode) -> Self {
        match mode {
            PublishMode::Write(value) => Self::Write(Bytes(value)),
            PublishMode::Delete => Self::Delete,
            PublishMode::Refresh => Self::Refresh,
        }
    }
}

/// Successful [PublishReq].
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishRsp {
    /// Created a new entry, pair or index rather than updating one.
    #[br(map = |created: u8| created != 0)]
    #[bw(map = |created: &bool| u8::from(*created))]
    pub created: bool,
    /// The granted lifetime.
    pub lifetime: Millis,
}

/// Fetch or Stat.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchReq {
    /// The requester.
    pub origin: Origin,
    /// Overlay hops so far.
    pub hops: u8,
    /// The entry.
    #[br(map = |bytes: [u8; NodeId::SIZE]| NodeId::from(bytes))]
    #[bw(map = |id: &NodeId| id.to_be_bytes())]
    pub key: NodeId,
    /// Expected type of the entry, if known.
    pub entry_type: WireOption<WireEntryType>,
    /// The element, or all elements.
    pub selector: WireSelector,
    /// Values or metadata.
    pub mode: FetchMode,
}

/// Mode of a [FetchReq].
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchMode {
    /// The values.
    #[brw(magic = 0u8)]
    Values,
    /// The metadata, with the fingerprint of the requester's token to tell
    /// whether it owns the entry.
    #[brw(magic = 1u8)]
    Stat(
        #[br(map = Fingerprint)]
        #[bw(map = |fingerprint: &Fingerprint| fingerprint.0)]
        Fingerprint,
    ),
}

/// Values of an entry.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValuesRsp {
    /// Type of the entry.
    pub entry_type: WireEntryType,
    /// The selected element, or all elements.
    pub elements: List<WireElement>,
}

/// An element of a [ValuesRsp].
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireElement {
    /// Selector of the element.
    pub selector: WireSelector,
    /// Remaining lifetime.
    pub lifetime: Millis,
    /// The value.
    pub value: Bytes,
}

/// Metadata of an entry.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatRsp {
    /// Type of the entry.
    pub entry_type: WireEntryType,
    /// False if all units are tombstones.
    #[br(map = |exists: u8| exists != 0)]
    #[bw(map = |exists: &bool| u8::from(*exists))]
    pub exists: bool,
    /// Highest revision.
    pub revision: u64,
    /// Highest remaining lifetime.
    pub lifetime: Millis,
    /// Whether the requester owns the entry or the selected pair.
    #[br(map = |owned: u8| owned != 0)]
    #[bw(map = |owned: &bool| u8::from(*owned))]
    pub owned: bool,
    /// Metadata of the selected pair of a Dictionary.
    pub element: WireOption<WireUnitStat>,
}

/// Metadata of a pair.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireUnitStat {
    /// False for a tombstone.
    #[br(map = |exists: u8| exists != 0)]
    #[bw(map = |exists: &bool| u8::from(*exists))]
    pub exists: bool,
    /// Revision of the pair.
    pub revision: u64,
    /// Remaining lifetime.
    pub lifetime: Millis,
}

impl From<UnitStat> for WireUnitStat {
    fn from(stat: UnitStat) -> Self {
        Self {
            exists: stat.exists,
            revision: stat.revision,
            lifetime: stat.lifetime.into(),
        }
    }
}

impl From<WireUnitStat> for UnitStat {
    fn from(stat: WireUnitStat) -> Self {
        Self {
            exists: stat.exists,
            revision: stat.revision,
            lifetime: stat.lifetime.into(),
        }
    }
}

/// State of an entry sent to another holder.
///
/// Whether it is authoritative is decided by the receiver.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReq {
    /// The sending holder.
    pub origin: Origin,
    /// The entry.
    #[br(map = |bytes: [u8; NodeId::SIZE]| NodeId::from(bytes))]
    #[bw(map = |id: &NodeId| id.to_be_bytes())]
    pub key: NodeId,
    /// Type of the entry.
    pub entry_type: WireEntryType,
    /// Whether the receiver answers with [Response::SyncAck] once it holds the units.
    ///
    /// Otherwise the sync is one-way.
    #[br(map = |acknowledge: u8| acknowledge != 0)]
    #[bw(map = |acknowledge: &bool| u8::from(*acknowledge))]
    pub acknowledge: bool,
    /// The units.
    pub content: SyncContent,
}

/// The units of a [SyncReq].
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncContent {
    /// Metadata only; the receiver pulls the values it needs.
    #[brw(magic = 1u8)]
    Digest(List<WireDigest>),
    /// With their values.
    #[brw(magic = 2u8)]
    Values(List<WireUnit>),
}

/// Metadata of a unit in a digest.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireDigest {
    /// Identifier of a pair.
    ///
    /// `None` for Single and Array entries.
    pub key: WireOption<Text>,
    /// Revision of the unit.
    pub revision: u64,
    /// False for a tombstone.
    #[br(map = |exists: u8| exists != 0)]
    #[bw(map = |exists: &bool| u8::from(*exists))]
    pub exists: bool,
    /// Remaining lifetime at the sender.
    pub remaining: Millis,
    /// Token of the data owner.
    #[br(map = Token)]
    #[bw(map = |token: &Token| token.0)]
    pub token: Token,
}

/// A unit with its value, in a [SyncContent::Values] or [PulledRsp].
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireUnit {
    /// The metadata.
    pub digest: WireDigest,
    /// The value; the empty value of the type for a tombstone.
    pub value: WireUnitValue,
}

/// The units of `entry` with their values, for a [SyncContent::Values] or [PulledRsp].
pub fn wire_units(entry: SyncEntry) -> (WireEntryType, Vec<WireUnit>) {
    let bytes = |value: Vec<u8>| WireUnitValue::Bytes(Bytes(value));
    let array = |elements: Elements| {
        WireUnitValue::Array(List(
            elements
                .into_iter()
                .map(|(index, value)| WireIndexed {
                    index,
                    value: Bytes(value),
                })
                .collect(),
        ))
    };
    let entry_type = entry.entry_type().into();
    let units = match entry {
        SyncEntry::Single(unit) => vec![wire_unit(None, unit, bytes)],
        SyncEntry::Array(unit) => vec![wire_unit(None, unit, array)],
        SyncEntry::Dictionary(pairs) => pairs
            .into_iter()
            .map(|(id, unit)| wire_unit(Some(id), unit, bytes))
            .collect(),
    };
    (entry_type, units)
}

/// The digest of `units`: their metadata without values.
pub fn wire_digests(units: Vec<WireUnit>) -> Vec<WireDigest> {
    units.into_iter().map(|unit| unit.digest).collect()
}

/// `unit` on the wire, `wire` encodes its value.
fn wire_unit<V: Default>(
    key: Option<String>,
    unit: SyncUnit<V>,
    wire: impl Fn(V) -> WireUnitValue,
) -> WireUnit {
    let (exists, value) = match unit.content {
        Content::Digest { exists } => (exists, V::default()),
        // a tombstone carries the empty value of its type
        Content::Value(value) => (value.is_some(), value.unwrap_or_default()),
    };
    WireUnit {
        digest: WireDigest {
            key: WireOption(key.map(Text)),
            revision: unit.revision,
            exists,
            remaining: unit.remaining.into(),
            token: unit.token,
        },
        value: wire(value),
    }
}

/// The entry carried by a [SyncContent] or the units of a [PulledRsp] of `entry_type`.
///
/// Units that don't fit the type are left out.
/// [`None`] if a Single entry or an Array has no unit left.
pub fn received_entry(entry_type: WireEntryType, content: SyncContent) -> Option<SyncEntry> {
    let bytes = |value| match value {
        WireUnitValue::Bytes(value) => Some(value.0),
        WireUnitValue::Array(_) => None,
    };
    let array = |value| match value {
        WireUnitValue::Array(elements) => Some(
            elements
                .0
                .into_iter()
                .map(|element| (element.index, element.value.0))
                .collect(),
        ),
        WireUnitValue::Bytes(_) => None,
    };
    let units: Vec<(WireDigest, Option<WireUnitValue>)> = match content {
        SyncContent::Digest(digests) => digests.0.into_iter().map(|d| (d, None)).collect(),
        SyncContent::Values(units) => units
            .0
            .into_iter()
            .map(|unit| (unit.digest, Some(unit.value)))
            .collect(),
    };
    let units = units.into_iter();
    match EntryType::from(entry_type) {
        EntryType::Single => units
            .filter(|(digest, _)| digest.key.0.is_none())
            .find_map(|(digest, value)| received_unit(digest, value, bytes))
            .map(SyncEntry::Single),
        EntryType::Array => units
            .filter(|(digest, _)| digest.key.0.is_none())
            .find_map(|(digest, value)| received_unit(digest, value, array))
            .map(SyncEntry::Array),
        EntryType::Dictionary => Some(SyncEntry::Dictionary(
            units
                .filter_map(|(mut digest, value)| {
                    let id = digest.key.0.take()?.0;
                    Some((id, received_unit(digest, value, bytes)?))
                })
                .collect(),
        )),
    }
}

/// The state of a received unit: a digest without `value`.
///
/// [`None`] if `decode` can't decode its value.
fn received_unit<V>(
    digest: WireDigest,
    value: Option<WireUnitValue>,
    decode: impl Fn(WireUnitValue) -> Option<V>,
) -> Option<SyncUnit<V>> {
    let content = match value {
        None => Content::Digest {
            exists: digest.exists,
        },
        Some(wire) => {
            let value = decode(wire)?;
            Content::Value(digest.exists.then_some(value))
        }
    };
    Some(SyncUnit {
        revision: digest.revision,
        remaining: digest.remaining.into(),
        token: digest.token,
        content,
    })
}

/// Value of a [WireUnit].
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireUnitValue {
    /// Value of a Single entry or of a pair.
    #[brw(magic = 0u8)]
    Bytes(Bytes),
    /// Elements of an Array by index.
    #[brw(magic = 1u8)]
    Array(List<WireIndexed>),
}

/// An element of an Array in a [WireUnitValue].
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireIndexed {
    /// Index of the element.
    pub index: u32,
    /// The value.
    pub value: Bytes,
}

/// Values needed after a [SyncReq], requested from its sender.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullReq {
    /// The pulling replica.
    pub origin: Origin,
    /// The entry.
    #[br(map = |bytes: [u8; NodeId::SIZE]| NodeId::from(bytes))]
    #[bw(map = |id: &NodeId| id.to_be_bytes())]
    pub key: NodeId,
    /// The needed units: identifiers of pairs, `None` for Single and Array entries.
    pub needed: List<WireOption<Text>>,
}

impl PullReq {
    /// The `needed` units on the wire.
    pub fn wire_needed(needed: Units) -> List<WireOption<Text>> {
        List(match needed {
            Units::All => vec![WireOption(None)],
            Units::Pairs(ids) => ids
                .into_iter()
                .map(|id| WireOption(Some(Text(id))))
                .collect(),
        })
    }

    /// The needed units; `None` if none are.
    pub fn needed(self) -> Option<Units> {
        if self.needed.0.is_empty() {
            None
        } else if self.needed.0.iter().any(|unit| unit.0.is_none()) {
            Some(Units::All)
        } else {
            Some(Units::Pairs(
                self.needed
                    .0
                    .into_iter()
                    .filter_map(|unit| Some(unit.0?.0))
                    .collect(),
            ))
        }
    }
}

/// The pulled values, the response to a [PullReq].
///
/// Holds as many of the needed units as fit into one datagram; the others are pulled
/// again.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledRsp {
    /// Type of the entry.
    pub entry_type: WireEntryType,
    /// The units with their values.
    pub units: List<WireUnit>,
}

/// Errors of RPCs (docs/dht-proto.md, Section 8), also the rejections of the store.
///
/// The application sees them mapped by Section 6.3.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcError {
    /// The entry has another type, or the selector doesn't fit it.
    #[brw(magic = 1u8)]
    Unsupported,
    /// The token differs from the stored one.
    #[brw(magic = 2u8)]
    Token,
    /// The revision is outdated.
    #[brw(magic = 3u8)]
    Outdated {
        /// The stored revision.
        revision: u64,
    },
    /// No live entry, pair or index.
    #[brw(magic = 4u8)]
    NotFound,
    /// The value exceeds a limit of the root.
    #[brw(magic = 5u8)]
    TooLarge,
    /// The request is malformed.
    #[brw(magic = 6u8)]
    Invalid,
    /// The request exceeded the hop limit.
    #[brw(magic = 7u8)]
    HopLimit,
}

/// Type of an entry on the wire.
#[binrw]
#[brw(big, repr = u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireEntryType {
    /// [EntryType::Single].
    Single = 0,
    /// [EntryType::Array].
    Array = 1,
    /// [EntryType::Dictionary].
    Dictionary = 2,
}

impl From<EntryType> for WireEntryType {
    fn from(entry_type: EntryType) -> Self {
        match entry_type {
            EntryType::Single => Self::Single,
            EntryType::Array => Self::Array,
            EntryType::Dictionary => Self::Dictionary,
        }
    }
}

impl From<WireEntryType> for EntryType {
    fn from(entry_type: WireEntryType) -> Self {
        match entry_type {
            WireEntryType::Single => Self::Single,
            WireEntryType::Array => Self::Array,
            WireEntryType::Dictionary => Self::Dictionary,
        }
    }
}

/// An optional [Selector] on the wire.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireSelector {
    /// No selector.
    #[brw(magic = 0u8)]
    None,
    /// [Selector::Index].
    #[brw(magic = 1u8)]
    Index(u32),
    /// [Selector::Identifier].
    #[brw(magic = 2u8)]
    Identifier(Text),
}

impl From<Option<Selector>> for WireSelector {
    fn from(selector: Option<Selector>) -> Self {
        match selector {
            None => Self::None,
            Some(Selector::Index(index)) => Self::Index(index),
            Some(Selector::Identifier(id)) => Self::Identifier(Text(id)),
        }
    }
}

impl From<WireSelector> for Option<Selector> {
    fn from(selector: WireSelector) -> Self {
        match selector {
            WireSelector::None => None,
            WireSelector::Index(index) => Some(Selector::Index(index)),
            WireSelector::Identifier(id) => Some(Selector::Identifier(id.0)),
        }
    }
}

/// A duration in milliseconds.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Millis(pub u64);

impl From<Duration> for Millis {
    fn from(duration: Duration) -> Self {
        Self(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
    }
}

impl From<Millis> for Duration {
    fn from(millis: Millis) -> Self {
        Duration::from_millis(millis.0)
    }
}

/// A byte string with a 16 bit length.
#[derive(Debug, Clone, PartialEq, Eq, Default, From)]
pub struct Bytes(pub Vec<u8>);

impl BinRead for Bytes {
    type Args<'a> = ();

    fn read_options<R: Read + Seek>(reader: &mut R, endian: Endian, (): ()) -> BinResult<Self> {
        let len = u16::read_options(reader, endian, ())?;
        let mut bytes = vec![0; usize::from(len)];
        reader.read_exact(&mut bytes)?;
        Ok(Self(bytes))
    }
}

impl BinWrite for Bytes {
    type Args<'a> = ();

    fn write_options<W: Write + Seek>(
        &self,
        writer: &mut W,
        endian: Endian,
        (): (),
    ) -> BinResult<()> {
        write_len(writer, endian, self.0.len())?;
        writer.write_all(&self.0)?;
        Ok(())
    }
}

/// A UTF-8 string with a 16 bit length.
#[derive(Debug, Clone, PartialEq, Eq, Default, From)]
pub struct Text(pub String);

impl BinRead for Text {
    type Args<'a> = ();

    fn read_options<R: Read + Seek>(reader: &mut R, endian: Endian, (): ()) -> BinResult<Self> {
        let pos = reader.stream_position()?;
        let bytes = Bytes::read_options(reader, endian, ())?;
        String::from_utf8(bytes.0)
            .map(Self)
            .map_err(|e| binrw::Error::Custom {
                pos,
                err: Box::new(e),
            })
    }
}

impl BinWrite for Text {
    type Args<'a> = ();

    fn write_options<W: Write + Seek>(
        &self,
        writer: &mut W,
        endian: Endian,
        (): (),
    ) -> BinResult<()> {
        write_len(writer, endian, self.0.len())?;
        writer.write_all(self.0.as_bytes())?;
        Ok(())
    }
}

/// A list with a 16 bit length.
#[derive(Debug, Clone, PartialEq, Eq, Default, From)]
pub struct List<T>(pub Vec<T>);

impl<T> BinRead for List<T>
where
    T: for<'a> BinRead<Args<'a> = ()>,
{
    type Args<'a> = ();

    fn read_options<R: Read + Seek>(reader: &mut R, endian: Endian, (): ()) -> BinResult<Self> {
        let len = u16::read_options(reader, endian, ())?;
        (0..len)
            .map(|_| T::read_options(reader, endian, ()))
            .collect::<BinResult<_>>()
            .map(Self)
    }
}

impl<T> BinWrite for List<T>
where
    T: for<'a> BinWrite<Args<'a> = ()>,
{
    type Args<'a> = ();

    fn write_options<W: Write + Seek>(
        &self,
        writer: &mut W,
        endian: Endian,
        (): (),
    ) -> BinResult<()> {
        write_len(writer, endian, self.0.len())?;
        for item in &self.0 {
            item.write_options(writer, endian, ())?;
        }
        Ok(())
    }
}

/// An optional value: A flag byte, then the value if present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, From)]
pub struct WireOption<T>(pub Option<T>);

impl<T> BinRead for WireOption<T>
where
    T: for<'a> BinRead<Args<'a> = ()>,
{
    type Args<'a> = ();

    fn read_options<R: Read + Seek>(reader: &mut R, endian: Endian, (): ()) -> BinResult<Self> {
        let pos = reader.stream_position()?;
        match u8::read_options(reader, endian, ())? {
            0 => Ok(Self(None)),
            1 => T::read_options(reader, endian, ()).map(|value| Self(Some(value))),
            flag => Err(binrw::Error::AssertFail {
                pos,
                message: format!("invalid option flag {flag}"),
            }),
        }
    }
}

impl<T> BinWrite for WireOption<T>
where
    T: for<'a> BinWrite<Args<'a> = ()>,
{
    type Args<'a> = ();

    fn write_options<W: Write + Seek>(
        &self,
        writer: &mut W,
        endian: Endian,
        (): (),
    ) -> BinResult<()> {
        match &self.0 {
            None => 0u8.write_options(writer, endian, ()),
            Some(value) => {
                1u8.write_options(writer, endian, ())?;
                value.write_options(writer, endian, ())
            }
        }
    }
}

/// Writes a 16 bit length.
///
/// Longer data can't be encoded.
fn write_len<W: Write + Seek>(writer: &mut W, endian: Endian, len: usize) -> BinResult<()> {
    let pos = writer.stream_position()?;
    let len = u16::try_from(len).map_err(|_| binrw::Error::AssertFail {
        pos,
        message: format!("length {len} exceeds 16 bit"),
    })?;
    len.write_options(writer, endian, ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> Origin {
        Origin {
            id: NodeId::from(0x1234),
            address: "fc00::1234".parse().unwrap(),
        }
    }

    fn roundtrip(body: Body) -> Vec<u8> {
        let message = Message::new(0xdead_beef, body);
        let encoded = message.encode().unwrap();
        assert_eq!(Message::decode(&encoded).unwrap(), message);
        encoded
    }

    fn digest(key: Option<&str>, revision: u64, exists: bool) -> WireDigest {
        WireDigest {
            key: WireOption(key.map(|key| Text(key.to_string()))),
            revision,
            exists,
            remaining: Millis(1000),
            token: Token([7; 32]),
        }
    }

    #[test]
    fn requests_roundtrip() {
        let token = Token([7; 32]);
        let publish = PublishReq {
            origin: origin(),
            hops: 3,
            key: NodeId::from(42),
            entry_type: WireEntryType::Dictionary,
            selector: Some(Selector::Identifier("näme".to_string())).into(),
            revision: 9,
            lifetime: Duration::from_secs(60).into(),
            token,
            mode: WirePublishMode::Write(Bytes(b"value".to_vec())),
        };
        let encoded = roundtrip(Request::Publish(publish.clone()).into());
        assert_eq!(&encoded[..5], b"KDHT\x01");
        assert_eq!(&encoded[5..13], &0xdead_beef_u64.to_be_bytes());
        // a request, a Publish
        assert_eq!(encoded[13..15], [1, 1]);

        roundtrip(
            Request::Replicate(PublishReq {
                mode: WirePublishMode::Delete,
                ..publish
            })
            .into(),
        );
        roundtrip(
            Request::Fetch(FetchReq {
                origin: origin(),
                hops: 0,
                key: NodeId::from(42),
                entry_type: WireOption(None),
                selector: WireSelector::Index(7),
                mode: FetchMode::Stat(token.fingerprint()),
            })
            .into(),
        );
        roundtrip(
            Request::Sync(SyncReq {
                origin: origin(),
                key: NodeId::from(42),
                entry_type: WireEntryType::Array,
                acknowledge: true,
                content: SyncContent::Values(List(vec![WireUnit {
                    digest: digest(None, 1, true),
                    value: WireUnitValue::Array(List(vec![
                        WireIndexed {
                            index: 1,
                            value: Bytes(b"a".to_vec()),
                        },
                        WireIndexed {
                            index: 5,
                            value: Bytes(b"b".to_vec()),
                        },
                    ])),
                }])),
            })
            .into(),
        );
        roundtrip(
            Request::Sync(SyncReq {
                origin: origin(),
                key: NodeId::from(42),
                entry_type: WireEntryType::Dictionary,
                acknowledge: false,
                content: SyncContent::Digest(List(vec![
                    digest(Some("x"), 2, false),
                    digest(Some("y"), 3, true),
                ])),
            })
            .into(),
        );
        roundtrip(
            Request::Pull(PullReq {
                origin: origin(),
                key: NodeId::from(1),
                needed: List(vec![
                    WireOption(None),
                    WireOption(Some(Text("a".to_string()))),
                ]),
            })
            .into(),
        );
    }

    #[test]
    fn received_entries_roundtrip() {
        fn unit<V>(content: Content<V>) -> SyncUnit<V> {
            SyncUnit {
                revision: 3,
                remaining: Duration::from_secs(1),
                token: Token([7; 32]),
                content,
            }
        }
        let single = SyncEntry::Single(unit(Content::Value(Some(b"v".to_vec()))));
        let entries = [
            single.clone(),
            SyncEntry::Single(unit(Content::Value(None))),
            SyncEntry::Array(unit(Content::Value(Some(Elements::from([(
                1,
                b"a".to_vec(),
            )]))))),
            SyncEntry::Array(unit(Content::Value(None))),
            SyncEntry::Dictionary(
                [
                    ("a".to_string(), unit(Content::Value(None))),
                    ("b".to_string(), unit(Content::Value(Some(b"x".to_vec())))),
                ]
                .into(),
            ),
        ];
        for entry in entries {
            let (entry_type, units) = wire_units(entry.clone());
            let values = SyncContent::Values(List(units));
            assert_eq!(received_entry(entry_type, values), Some(entry));
        }

        // a digest carries the existence of a unit, not its value
        let dictionary = SyncEntry::Dictionary(
            [
                ("a".to_string(), unit(Content::Value(None))),
                ("b".to_string(), unit(Content::Value(Some(b"x".to_vec())))),
            ]
            .into(),
        );
        let (entry_type, units) = wire_units(dictionary);
        let digest = SyncContent::Digest(List(wire_digests(units)));
        assert_eq!(
            received_entry(entry_type, digest),
            Some(SyncEntry::Dictionary(
                [
                    ("a".to_string(), unit(Content::Digest { exists: false })),
                    ("b".to_string(), unit(Content::Digest { exists: true })),
                ]
                .into(),
            ))
        );

        // units that don't fit the type are left out
        let (_, units) = wire_units(single);
        let values = || SyncContent::Values(List(units.clone()));
        assert_eq!(received_entry(WireEntryType::Array, values()), None);
        assert_eq!(
            received_entry(WireEntryType::Dictionary, values()),
            Some(SyncEntry::Dictionary(Default::default()))
        );

        for needed in [Units::All, Units::Pairs(["a".to_string()].into())] {
            let request = PullReq {
                origin: origin(),
                key: NodeId::from(42),
                needed: PullReq::wire_needed(needed.clone()),
            };
            assert_eq!(request.needed(), Some(needed));
        }
        let nothing = PullReq {
            origin: origin(),
            key: NodeId::from(42),
            needed: List(Vec::new()),
        };
        assert_eq!(nothing.needed(), None);
    }

    #[test]
    fn responses_roundtrip() {
        roundtrip(
            Response::Published(PublishRsp {
                created: true,
                lifetime: Millis(100),
            })
            .into(),
        );
        roundtrip(
            Response::Values(ValuesRsp {
                entry_type: WireEntryType::Single,
                elements: List(vec![WireElement {
                    selector: WireSelector::None,
                    lifetime: Millis(1),
                    value: Bytes(vec![0; 1000]),
                }]),
            })
            .into(),
        );
        roundtrip(
            Response::Stat(StatRsp {
                entry_type: WireEntryType::Dictionary,
                exists: true,
                revision: u64::MAX,
                lifetime: Millis(2),
                owned: false,
                element: WireOption(Some(WireUnitStat {
                    exists: false,
                    revision: 3,
                    lifetime: Millis(4),
                })),
            })
            .into(),
        );
        roundtrip(
            Response::Pulled(PulledRsp {
                entry_type: WireEntryType::Single,
                units: List(vec![WireUnit {
                    digest: digest(None, 1, true),
                    value: WireUnitValue::Bytes(Bytes(b"v".to_vec())),
                }]),
            })
            .into(),
        );
        roundtrip(Response::SyncAck.into());
        roundtrip(Response::Error(RpcError::Outdated { revision: 17 }).into());
        roundtrip(Response::Error(RpcError::HopLimit).into());
    }

    #[test]
    fn rejects_malformed_datagrams() {
        let encoded = Message::new(1, Response::Error(RpcError::NotFound))
            .encode()
            .unwrap();
        assert!(Message::decode(&encoded[..encoded.len() - 1]).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(Message::decode(&trailing).is_err());
        let mut other_version = encoded.clone();
        other_version[4] = 2;
        assert!(Message::decode(&other_version).is_err());
        assert!(Message::decode(b"HTTP/1.1 200 OK").is_err());

        let invalid_utf8 = Message::new(
            1,
            Request::Pull(PullReq {
                origin: origin(),
                key: NodeId::from(1),
                needed: List(vec![WireOption(Some(Text("é".to_string())))]),
            }),
        )
        .encode()
        .unwrap();
        let mut broken = invalid_utf8.clone();
        let last = broken.len() - 1;
        broken[last] = 0xff;
        assert!(Message::decode(&broken).is_err());
    }

    #[test]
    fn refuses_to_encode_overlong_values() {
        let message = Message::new(
            1,
            Response::Values(ValuesRsp {
                entry_type: WireEntryType::Single,
                elements: List(vec![WireElement {
                    selector: WireSelector::None,
                    lifetime: Millis(1),
                    value: Bytes(vec![0; 70_000]),
                }]),
            }),
        );
        assert!(message.encode().is_err());
    }
}
