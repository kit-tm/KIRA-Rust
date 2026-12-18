//! Acknowledged syncs (docs/dht-proto.md, Sections 12.2 and 13.1): the Syncs of a
//! seeding or handover, each repeated with backoff until it is acknowledged.

use std::{
    collections::VecDeque,
    net::Ipv6Addr,
    time::Duration,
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
    util::jitter,
};

/// Attempts of a seeding without an acknowledgement.
const SEEDING_ATTEMPTS: u32 = 5;

/// Attempts of a handover Sync of a draining entry without an acknowledgement; the next
/// re-replication round tries again.
const HANDOVER_ATTEMPTS: u32 = 3;

/// How long the first attempt of an acknowledged sync waits for its acknowledgement;
/// doubled for each further attempt.
const ACK_WAIT: Duration = Duration::from_secs(3);

/// Why this node sends an acknowledged sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncReason {
    /// The values for a contact that appeared among the replicas.
    Seeding,
    /// The handover Sync `generation` of a draining entry to the closest contact, whose
    /// acknowledgement confirms the draining: a digest, or the `values` if this node was
    /// ROOT right before.
    Handover { generation: u64, values: bool },
}

impl SyncReason {
    /// What the sync carries.
    fn form(self) -> Form {
        match self {
            // the contact is expected to lack the entry
            Self::Seeding | Self::Handover { values: true, .. } => Form::Values,
            Self::Handover { values: false, .. } => Form::Digest,
        }
    }

    /// Attempts of each Sync without an acknowledgement.
    fn attempts(self) -> u32 {
        match self {
            // the contact's DHT module may not be up yet
            Self::Seeding => SEEDING_ATTEMPTS,
            Self::Handover { .. } => HANDOVER_ATTEMPTS,
        }
    }
}

/// One attempt of an acknowledged sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Attempt {
    to: Ipv6Addr,
    key: KeyId,
    reason: SyncReason,
    /// Counted from 0.
    number: u32,
}

/// The pending part of an acknowledged sync: the Sync of the current attempt and the
/// ones that follow it, one per datagram.
#[derive(Debug)]
pub(super) struct AckedSync {
    attempt: Attempt,
    current: rpc::Request,
    remaining: VecDeque<rpc::Request>,
}

impl Dht {
    /// Sends `key` to `to` for `reason` and waits for each Sync to be acknowledged,
    /// repeating it with backoff.
    pub(super) fn sync_acknowledged(&mut self, to: Ipv6Addr, key: KeyId, reason: SyncReason) {
        let mut syncs: VecDeque<rpc::Request> =
            self.syncs(key, &Units::All, reason.form(), true).into();
        let attempt = Attempt {
            to,
            key,
            reason,
            number: 0,
        };
        match syncs.pop_front() {
            Some(current) => self.send_attempt(AckedSync {
                attempt,
                current,
                remaining: syncs,
            }),
            None => tracing::debug!(%to, %key, "Nothing to sync"),
        }
    }

    /// Sends one attempt of the current Sync of `sync`.
    ///
    /// The attempt waits `jitter(ACK_WAIT × 2^attempt)` plus the churn delay
    /// for the acknowledgement.
    fn send_attempt(&mut self, sync: AckedSync) {
        let attempt = sync.attempt;
        let backoff = ACK_WAIT * 2u32.saturating_pow(attempt.number);
        let wait = jitter(&mut self.rng, backoff) + self.churn.delay(self.now);
        let request = sync.current.clone();
        if let Err(e) =
            self.transport
                .request_within(attempt.to, request, wait, Purpose::Sync(sync), self.now)
        {
            tracing::debug!(to = %attempt.to, key = %attempt.key, error = %e, "Sync failed");
        }
    }

    /// The acknowledgement of an attempt arrived, or none in time.
    pub(super) fn sync_attempt_done(
        &mut self,
        mut sync: AckedSync,
        result: Result<rpc::Response, RpcFailure>,
    ) {
        let Attempt {
            to,
            key,
            reason,
            number,
        } = sync.attempt;
        match result {
            Ok(rpc::Response::SyncAck) => match sync.remaining.pop_front() {
                Some(next) => self.send_attempt(AckedSync {
                    attempt: Attempt {
                        number: 0,
                        ..sync.attempt
                    },
                    current: next,
                    remaining: sync.remaining,
                }),
                None => {
                    // an acknowledged sync counts as a sync once it is acknowledged
                    self.store.mark_synced(&key, self.now);
                    if let SyncReason::Handover { generation, .. } = reason {
                        self.confirmed(key, to, generation);
                    }
                }
            },
            Err(RpcFailure::Timeout) if number + 1 < reason.attempts() => {
                sync.attempt.number += 1;
                self.send_attempt(sync);
            }
            // a failed handover is repeated by the next re-replication round; a failed
            // seeding is repaired by re-replication
            Ok(other) => {
                tracing::debug!(%to, %key, ?other, "Unexpected response to a sync");
            }
            Err(e) => {
                tracing::debug!(%to, %key, attempts = number + 1, error = %e, "Sync failed");
            }
        }
    }
}
