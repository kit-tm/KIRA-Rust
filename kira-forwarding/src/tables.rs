//! Type definitions for the forwarding layer interface.

pub mod in_memory_tables;
#[cfg(feature = "nft")]
pub mod native_tables;
#[cfg(feature = "srv6")]
pub mod srv6_tables;

use crate::domain::{
    KeySubnet,
    NodeIdSubnet,
    PathId,
    r2kad::{
        self,
        ForwardingTablesUpdate::{
            KeyTableUpdate,
            NodeIdTableUpdate,
            PathIdTableUpdate,
        },
        KeyEntry,
        NodeIdEntry,
        PathIdEntry,
    },
};

/// Whether an entry of the tables forwards packets via the route to the PathIP of
/// `out_path_id`: each out PathId of an entry needs such a via route.
#[cfg(feature = "nft")]
fn uses_via_route(
    node_id_table: &std::collections::HashMap<NodeIdSubnet, NodeIdEntry>,
    path_id_table: &std::collections::HashMap<PathId, PathIdEntry>,
    key_table: &std::collections::HashMap<KeySubnet, KeyEntry>,
    out_path_id: &PathId,
) -> bool {
    let node_ids = node_id_table.values().filter_map(NodeIdEntry::out_path_id);
    let path_ids = path_id_table.values().filter_map(PathIdEntry::out_path_id);
    let keys = key_table.values().filter_map(KeyEntry::out_path_id);
    node_ids
        .chain(path_ids)
        .chain(keys)
        .any(|used| used == out_path_id)
}

/// CRUD access interface to the forwarding table based on [NodeIds](crate::domain::NodeId).
#[trait_variant::make(AsyncNodeIdTable: Send)]
pub trait LocalAsyncNodeIdTable {
    #[allow(missing_docs)]
    type Error: std::fmt::Debug;

    /// Creates the given [NodeIdEntry].
    ///
    /// Emits an error if an entry with the entries `destination` already exists.
    async fn create(&mut self, entry: NodeIdEntry) -> Result<(), Self::Error>;
    /// Updates an existing [NodeIdEntry].
    ///
    /// Emits an error if the entries destination [NodeId](crate::domain::NodeId) doesn't yet exist.
    async fn update(&mut self, entry: NodeIdEntry) -> Result<(), Self::Error>;
    /// Creates the given [NodeIdEntry] if it doesn't exist yet, otherwise updates it.
    async fn create_or_update(&mut self, entry: NodeIdEntry) -> Result<(), Self::Error>;
    /// Removes a [NodeIdEntry].
    ///
    /// Doesn't emit an error if the entries destination [NodeId](crate::domain::NodeId) doesn't exist.
    ///
    /// Returns the removed [NodeIdEntry].
    async fn remove(&mut self, node_id: &NodeIdSubnet) -> Result<Option<NodeIdEntry>, Self::Error>;
}

/// CRUD access interface to the forwarding table based on [PathId]s.
#[trait_variant::make(AsyncPathIdTable: Send)]
pub trait LocalAsyncPathIdTable {
    #[allow(missing_docs)]
    type Error: std::fmt::Debug;

    /// Creates the given [PathIdEntry].
    ///
    /// Emits an error if an entry with the entries `in_path_id` already exists.
    async fn create(&mut self, entry: PathIdEntry) -> Result<(), Self::Error>;
    /// Updates an existing [PathIdEntry].
    ///
    /// Emits an error if the entries `in_path_id` doesn't yet exist.
    async fn update(&mut self, entry: PathIdEntry) -> Result<(), Self::Error>;
    /// Creates the given [PathIdEntry] if it doesn't exist yet, otherwise updates it.
    async fn create_or_update(&mut self, entry: PathIdEntry) -> Result<(), Self::Error>;
    /// Removes a [PathIdEntry].
    ///
    /// **Doesn't** emit an error if the entries `in_path_id` doesn't exist.
    ///
    /// Returns the removed [PathIdEntry].
    async fn remove(&mut self, path_id: &PathId) -> Result<Option<PathIdEntry>, Self::Error>;
}

/// Access interface to the forwarding table of key-based routing.
///
/// Its entries partition the key space, see [key_routing](kira_r2kad::domain::key_routing).
#[trait_variant::make(AsyncKeyTable: Send)]
pub trait LocalAsyncKeyTable {
    #[allow(missing_docs)]
    type Error: std::fmt::Debug;

    /// Creates the given [KeyEntry] or replaces the entry with the same destination.
    async fn replace(&mut self, entry: KeyEntry) -> Result<(), Self::Error>;

    /// Removes the [KeyEntry] of the [KeySubnet].
    ///
    /// Doesn't emit an error if no such entry exists.
    ///
    /// Returns the removed [KeyEntry].
    async fn remove(&mut self, subnet: &KeySubnet) -> Result<Option<KeyEntry>, Self::Error>;
}

/// CRUD access interface to the whole forwarding layer and its forwarding tables.
pub trait LocalAsyncForwardingTables:
    LocalAsyncNodeIdTable + LocalAsyncPathIdTable + LocalAsyncKeyTable
{
}
/// CRUD access interface to the whole forwarding layer and its forwarding tables.
pub trait AsyncForwardingTables: AsyncNodeIdTable + AsyncPathIdTable + AsyncKeyTable {}

/// Handle an [ForwardingTablesUpdate](r2kad::ForwardingTablesUpdate) by
/// delegating it to the `table`.
///
/// # Note
///
/// The results of [AsyncNodeIdTable::remove], [AsyncPathIdTable::remove] and
/// [AsyncKeyTable::remove] are ignored.
pub async fn handle_r2kad_request<FT, E>(
    tables: &mut FT,
    req: r2kad::ForwardingTablesUpdate,
) -> Result<(), E>
where
    // ForwardingTables with common error type
    FT: AsyncForwardingTables,
    FT: AsyncNodeIdTable<Error = E>,
    FT: AsyncPathIdTable<Error = E>,
    FT: AsyncKeyTable<Error = E>,
{
    match req {
        NodeIdTableUpdate(update) => {
            use r2kad::NodeIdTableUpdate::*;

            match update {
                Create(entry) => AsyncNodeIdTable::create(tables, entry).await,
                Update(entry) => AsyncNodeIdTable::update(tables, entry).await,
                CreateOrUpdate(entry) => AsyncNodeIdTable::create_or_update(tables, entry).await,
                Remove(subnet) => AsyncNodeIdTable::remove(tables, &subnet).await.map(|_| ()),
            }
        }
        PathIdTableUpdate(update) => {
            use r2kad::PathIdTableUpdate::*;

            match update {
                Create(entry) => AsyncPathIdTable::create(tables, entry).await,
                Update(entry) => AsyncPathIdTable::update(tables, entry).await,
                CreateOrUpdate(entry) => AsyncPathIdTable::create_or_update(tables, entry).await,
                Remove(path_id) => AsyncPathIdTable::remove(tables, &path_id).await.map(|_| ()),
            }
        }
        KeyTableUpdate(update) => {
            use r2kad::KeyTableUpdate::*;
            match update {
                Replace(entry) => AsyncKeyTable::replace(tables, entry).await,
                Remove(subnet) => AsyncKeyTable::remove(tables, &subnet).await.map(|_| ()),
            }
        }
    }
}
