//! Acknowledged syncs (docs/dht-proto.md, Sections 12.2, 12.3 and 13.1): the Syncs of a
//! seeding, forward or handover, each repeated by the direct retry policy until it is
//! acknowledged.

use std::{
    collections::VecDeque,
    net::Ipv6Addr,
};

use super::{
    Dht,
    Purpose,
    sync::Form,
};
use crate::{
    key::KeyId,
    rpc,
    transport::RpcFailure,
    units::Units,
};

/// Why this node sends an acknowledged sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncReason {
    /// The values for a contact that appeared among the replicas.
    Seeding,
    /// The handover Sync `generation` of a draining entry to the closest contact, whose
    /// acknowledgement confirms the draining: a digest, or the `values` if this node was
    /// ROOT right before.
    Handover { generation: u64, values: bool },
    /// A digest of received values for the closest contact, on the way to the root.
    Forward,
}

impl SyncReason {
    /// What the sync carries.
    fn form(self) -> Form {
        match self {
            // the contact is expected to lack the entry
            Self::Seeding | Self::Handover { values: true, .. } => Form::Values,
            Self::Handover { values: false, .. } | Self::Forward => Form::Digest,
        }
    }
}

/// The pending part of an acknowledged sync: the Syncs that follow the one waiting for
/// its acknowledgement, one per datagram.
#[derive(Debug)]
pub(super) struct AckedSync {
    to: Ipv6Addr,
    key: KeyId,
    reason: SyncReason,
    remaining: VecDeque<rpc::Request>,
}

impl Dht {
    /// Sends `key` to `to` for `reason`, one Sync after another, each once the previous
    /// one is acknowledged.
    ///
    /// The churn delay applies before, when the seeding or handover is scheduled, not to
    /// the retries.
    pub(super) fn sync_acknowledged(&mut self, to: Ipv6Addr, key: KeyId, reason: SyncReason) {
        self.sync_units_acknowledged(to, key, &Units::All, reason);
    }

    /// Sends the `units` of `key` to `to` for `reason` like [Dht::sync_acknowledged].
    pub(super) fn sync_units_acknowledged(
        &mut self,
        to: Ipv6Addr,
        key: KeyId,
        units: &Units,
        reason: SyncReason,
    ) {
        let mut remaining: VecDeque<rpc::Request> =
            self.syncs(key, units, reason.form(), true).into();
        match remaining.pop_front() {
            Some(first) => self.send_acked(
                first,
                AckedSync {
                    to,
                    key,
                    reason,
                    remaining,
                },
            ),
            None => tracing::debug!(%to, %key, "Nothing to sync"),
        }
    }

    /// Sends the Sync `request` of `sync`, retried by the direct retry policy.
    fn send_acked(&mut self, request: rpc::Request, sync: AckedSync) {
        let (to, key) = (sync.to, sync.key);
        if let Err(e) = self.request_direct(to, request, Purpose::Sync(sync)) {
            tracing::debug!(%to, %key, error = %e, "Sync failed");
        }
    }

    /// The acknowledgement of a Sync arrived, or none after all its retries.
    pub(super) fn sync_attempt_done(
        &mut self,
        mut sync: AckedSync,
        result: Result<rpc::Response, RpcFailure>,
    ) {
        let (to, key, reason) = (sync.to, sync.key, sync.reason);
        match result {
            Ok(rpc::Response::SyncAck) => match sync.remaining.pop_front() {
                Some(next) => self.send_acked(next, sync),
                None => {
                    // an acknowledged sync counts as a sync once it is acknowledged
                    self.store.mark_synced(&key, self.now);
                    if let SyncReason::Handover { generation, .. } = reason {
                        self.confirmed(key, to, generation);
                    }
                }
            },
            // a failed handover is repeated by the next re-replication round; a failed
            // seeding is repaired by re-replication
            Ok(other) => {
                tracing::debug!(%to, %key, ?other, "Unexpected response to a sync");
            }
            Err(e) => tracing::debug!(%to, %key, error = %e, "Sync failed"),
        }
    }
}
