//! Synchronization between holders (docs/dht-proto.md, Section 12.1): sending a Sync,
//! merging a received one, pulling the values it lacks, acknowledging it, and repeating
//! an acknowledged Sync with backoff until it is acknowledged.

use std::{
    collections::{
        BTreeSet,
        VecDeque,
    },
    net::Ipv6Addr,
    time::Duration,
};

use super::{
    Dht,
    Purpose,
};
use crate::{
    key::KeyId,
    rpc::{
        self,
        List,
        Origin,
        PullReq,
        PulledRsp,
        RpcError,
        SyncContent,
        SyncReq,
        WireDigest,
        WireUnit,
        WireUnitValue,
        received_entry,
        wire_digests,
        wire_units,
    },
    store::{
        SyncEntry,
        Units,
    },
    transport::RpcFailure,
    util::jitter,
};

/// Attempts of a Pull without a response.
const PULL_ATTEMPTS: usize = 3;

/// Attempts of a seeding or transfer without an acknowledgement (DHT-13).
const SEEDING_ATTEMPTS: u32 = 5;

/// Attempts of the acknowledged fallback sync of a draining entry (DHT-24); the next
/// re-replication round tries again.
const FALLBACK_ATTEMPTS: u32 = 3;

/// How long the first attempt of an acknowledged sync waits for its acknowledgement;
/// doubled for each further attempt (DHT-13).
const ACK_WAIT: Duration = Duration::from_secs(3);

/// Budget for the units of one Sync or Pulled datagram, below
/// [MAX_DATAGRAM](crate::rpc::MAX_DATAGRAM).
const SYNC_BUDGET: usize = 48 * 1024;

/// Why this node sends an acknowledged sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncReason {
    /// The values for a contact that appeared among the replicas (DHT-13).
    Seeding,
    /// The values for a closer contact that appeared, the new root: the transfer of a
    /// draining entry (DHT-24).
    Transfer,
    /// A digest for the closest contact, whose acknowledgement confirms a draining entry
    /// whose transfer failed or that drains as no replica (DHT-24).
    Fallback,
}

impl SyncReason {
    /// What the sync carries.
    fn form(self) -> Form {
        match self {
            // the contact is expected to lack the entry
            Self::Seeding | Self::Transfer => Form::Values,
            Self::Fallback => Form::Digest,
        }
    }

    /// Attempts of each Sync without an acknowledgement.
    fn attempts(self) -> u32 {
        match self {
            // the contact's DHT module may not be up yet
            Self::Seeding | Self::Transfer => SEEDING_ATTEMPTS,
            Self::Fallback => FALLBACK_ATTEMPTS,
        }
    }
}

/// What a Sync carries of the units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// Their metadata; the receiver pulls the values it lacks.
    Digest,
    /// Their values.
    Values,
}

/// The acknowledgement a received Sync asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Acknowledge {
    pub(super) to: Ipv6Addr,
    pub(super) nonce: u64,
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
    /// Merges a received Sync and pulls the values this node needs from its sender
    /// (DHT-15).
    ///
    /// A Sync asking for an acknowledgement is acknowledged once this node holds the units
    /// it takes: right away, or after pulling the values it lacks.
    pub(super) fn synced(&mut self, request: SyncReq, acknowledge: Option<Acknowledge>) {
        let sender = self.sender(&request.key, &request.origin.id);
        let values = match &request.content {
            SyncContent::Digest(_) => None,
            SyncContent::Values(units) => Some(units_of(&units.0)),
        };
        let needed = received_entry(request.entry_type, request.content)
            .and_then(|entry| self.store.merge(request.key, entry, sender, self.now));
        match (needed, acknowledge) {
            (Some(needed), _) => self.pull(request.origin, request.key, needed, acknowledge),
            (None, Some(acknowledge)) => self.acknowledge(acknowledge),
            (None, None) => {}
        }
        if let Some(units) = values {
            self.obtained(request.origin, request.key, &units);
        }
    }

    /// This node obtained the values of `units` of `key` from `from`: a dislodged entry
    /// drains again, and a replica forwards them (DHT-22, DHT-24).
    fn obtained(&mut self, from: Origin, key: KeyId, units: &Units) {
        self.obtained_values(key);
        self.forward_received(from, key, units);
    }

    /// Answers a Pull with the needed units of the entry, as many as fit into one
    /// datagram.
    pub(super) fn pulled(&self, request: PullReq) -> rpc::Response {
        let key = request.key;
        let Some(needed) = request.needed() else {
            return rpc::Response::Error(RpcError::Invalid);
        };
        let Some(entry) = self.store.sync_entry(&key, &needed, self.now) else {
            return rpc::Response::Error(RpcError::NotFound);
        };
        let (entry_type, units) = wire_units(entry);
        rpc::Response::Pulled(PulledRsp {
            entry_type,
            units: List(
                chunks(units, unit_size)
                    .into_iter()
                    .next()
                    .unwrap_or_default(),
            ),
        })
    }

    /// Sends a one-way digest of the `units` of `key` to `to`, which pulls the values it
    /// needs.
    pub(super) fn sync_one_way(&mut self, to: Ipv6Addr, key: KeyId, units: &Units) {
        for request in self.syncs(key, units, Form::Digest, false) {
            if let Err(e) = self.transport.notify(to, request) {
                tracing::warn!(%to, %key, error = %e, "Sync failed");
            }
        }
    }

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
            None => self.sync_failed(attempt),
        }
    }

    /// Sends one attempt of the current Sync of `sync`.
    ///
    /// The attempt waits `jitter(ACK_WAIT × 2^attempt)` plus the churn delay (DHT-23)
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
            self.sync_failed(attempt);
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
                None => match reason {
                    SyncReason::Seeding => {}
                    SyncReason::Transfer | SyncReason::Fallback => self.confirmed(key, to),
                },
            },
            Err(RpcFailure::Timeout) if number + 1 < reason.attempts() => {
                sync.attempt.number += 1;
                self.send_attempt(sync);
            }
            Ok(other) => {
                tracing::debug!(%to, %key, ?other, "Unexpected response to a sync");
                self.sync_failed(sync.attempt);
            }
            Err(e) => {
                tracing::debug!(%to, %key, attempts = number + 1, error = %e, "Sync failed");
                self.sync_failed(sync.attempt);
            }
        }
    }

    /// An acknowledged sync failed for good: a transfer falls back to re-replication
    /// (DHT-24).
    fn sync_failed(&mut self, attempt: Attempt) {
        if attempt.reason == SyncReason::Transfer {
            self.transfer_failed(attempt.key, attempt.to);
        }
    }

    /// Sends the acknowledgement a Sync asked for.
    fn acknowledge(&mut self, acknowledge: Acknowledge) {
        self.respond_to(acknowledge.to, acknowledge.nonce, rpc::Response::SyncAck);
    }

    /// The Syncs carrying the `units` of `key` in `form`, one per datagram.
    ///
    /// Empty without kirad or without a live entry.
    fn syncs(&self, key: KeyId, units: &Units, form: Form, acknowledge: bool) -> Vec<rpc::Request> {
        let Some(origin) = self.origin() else {
            return Vec::new();
        };
        let Some(entry) = self.store.sync_entry(&key, units, self.now) else {
            return Vec::new();
        };
        let (entry_type, units) = wire_units(entry);
        let contents: Vec<SyncContent> = match form {
            Form::Digest => chunks(wire_digests(units), digest_size)
                .into_iter()
                .map(|chunk| SyncContent::Digest(List(chunk)))
                .collect(),
            Form::Values => chunks(units, unit_size)
                .into_iter()
                .map(|chunk| SyncContent::Values(List(chunk)))
                .collect(),
        };
        contents
            .into_iter()
            .map(|content| {
                rpc::Request::Sync(SyncReq {
                    origin,
                    key,
                    entry_type,
                    acknowledge,
                    content,
                })
            })
            .collect()
    }

    /// Pulls the `needed` units of `key` from `from`, the sender of a Sync, and merges
    /// them (DHT-15).
    ///
    /// A response holds as many units as fit into one datagram, so the remaining pairs are
    /// pulled again as long as some arrive ([Dht::pull_done]).
    fn pull(&mut self, from: Origin, key: KeyId, needed: Units, acknowledge: Option<Acknowledge>) {
        let Some(origin) = self.origin() else {
            return;
        };
        let request = rpc::Request::Pull(PullReq {
            origin,
            key,
            needed: PullReq::wire_needed(needed.clone()),
        });
        let purpose = Purpose::Pull {
            from,
            key,
            needed,
            acknowledge,
        };
        if let Err(e) =
            self.transport
                .request(from.address, request, PULL_ATTEMPTS, purpose, self.now)
        {
            tracing::debug!(to = %from.address, %key, error = %e, "Pull failed");
        }
    }

    /// Merges the values of a Pull and pulls the remaining ones.
    ///
    /// The Sync the pull is for is acknowledged once all needed units arrived.
    pub(super) fn pull_done(
        &mut self,
        from: Origin,
        key: KeyId,
        needed: Units,
        acknowledge: Option<Acknowledge>,
        result: Result<rpc::Response, RpcFailure>,
    ) {
        let response = match result {
            Ok(rpc::Response::Pulled(response)) => response,
            Ok(other) => {
                tracing::debug!(%key, ?other, "Pull not answered with values");
                return;
            }
            Err(e) => {
                tracing::debug!(to = %from.address, %key, error = %e, "Pull failed");
                return;
            }
        };
        let Some(entry) = received_entry(response.entry_type, SyncContent::Values(response.units))
        else {
            return;
        };
        let received: BTreeSet<String> = match &entry {
            SyncEntry::Dictionary(pairs) => pairs.keys().cloned().collect(),
            SyncEntry::Single(_) | SyncEntry::Array(_) => BTreeSet::new(),
        };
        let sender = self.sender(&key, &from.id);
        self.store.merge(key, entry, sender, self.now);
        let units = if received.is_empty() {
            Units::All
        } else {
            Units::Pairs(received.clone())
        };
        self.obtained(from, key, &units);
        let complete = match needed {
            Units::Pairs(ids) if !received.is_empty() => {
                let remaining: BTreeSet<String> = ids.difference(&received).cloned().collect();
                let complete = remaining.is_empty();
                if !complete {
                    self.pull(from, key, Units::Pairs(remaining), acknowledge);
                }
                complete
            }
            // no progress ends the pull
            Units::Pairs(_) => false,
            // Single and Array entries are one unit
            Units::All => true,
        };
        if complete && let Some(acknowledge) = acknowledge {
            self.acknowledge(acknowledge);
        }
    }
}

/// The units of the wire `units`: their pairs, or all units of a Single or Array entry.
fn units_of(units: &[WireUnit]) -> Units {
    let pairs: BTreeSet<String> = units
        .iter()
        .filter_map(|unit| unit.digest.key.0.as_ref().map(|id| id.0.clone()))
        .collect();
    if pairs.is_empty() {
        Units::All
    } else {
        Units::Pairs(pairs)
    }
}

/// Splits `items` into chunks that fit into one sync datagram, by their `size`.
pub(super) fn chunks<T>(items: Vec<T>, size: impl Fn(&T) -> usize) -> Vec<Vec<T>> {
    let mut chunks = vec![Vec::new()];
    let mut total = 0;
    for item in items {
        let item_size = size(&item);
        let chunk = chunks.last_mut().expect("never empty");
        if !chunk.is_empty() && total + item_size > SYNC_BUDGET {
            chunks.push(Vec::new());
            total = 0;
        }
        total += item_size;
        chunks.last_mut().expect("never empty").push(item);
    }
    chunks.retain(|chunk| !chunk.is_empty());
    chunks
}

/// Size of the metadata and key of a unit on the wire with its length fields, generously.
fn digest_size(digest: &WireDigest) -> usize {
    96 + digest.key.0.as_ref().map_or(0, |key| key.0.len())
}

/// Size of a unit with its value on the wire, generously.
pub(super) fn unit_size(unit: &WireUnit) -> usize {
    digest_size(&unit.digest)
        + match &unit.value {
            WireUnitValue::Bytes(value) => value.0.len(),
            WireUnitValue::Array(elements) => elements
                .0
                .iter()
                .map(|element| 6 + element.value.0.len())
                .sum(),
        }
}
