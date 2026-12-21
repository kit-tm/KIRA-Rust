//! Publication and replication (docs/dht-proto.md, Sections 9 to 11): routing Publish
//! and Fetch by key, accepting publications at the root, answering fetches, and
//! replicating accepted publications to the replicas.

use std::{
    collections::BTreeMap,
    net::Ipv6Addr,
};

use super::{
    Dht,
    KeyRouted,
    Purpose,
    RetryPolicy,
    Routed,
};
use crate::{
    entry::{
        EntryType,
        Selector,
    },
    key::KeyId,
    rpc::{
        self,
        FetchMode,
        FetchReq,
        List,
        Origin,
        PublishReq,
        PublishRsp,
        PullReq,
        RpcError,
        StatRsp,
        SyncContent,
        ValuesRsp,
        WireElement,
        WireOption,
        received_entry,
    },
    store::{
        Publication,
        PublishMode,
        Target,
    },
    transport::RpcFailure,
    units::Units,
};

/// The publications of a key the root defers until it holds the base of the elements
/// they change: pulled from its closest contacts to the key, the replicas.
#[derive(Debug)]
pub(super) struct Deferral {
    /// Tells the pulls of this deferral from those of an earlier one of the key.
    generation: u64,
    /// The latest Publish of each origin, with its nonce; [`None`] for an operation of
    /// this node, which is resumed instead.
    publishes: BTreeMap<Ipv6Addr, (Option<u64>, PublishReq)>,
    /// Pulls not done yet.
    pulls: usize,
}

/// The publication a Publish asks for.
fn publication(request: &PublishReq) -> Result<Publication, RpcError> {
    Ok(Publication {
        key: request.key,
        target: Target::new(request.entry_type.into(), request.selector.clone().into())?,
        revision: request.revision,
        lifetime: request.lifetime.into(),
        token: request.token,
        mode: PublishMode::from(request.mode.clone()),
    })
}

impl Dht {
    /// Answers a Publish or Fetch here or forwards it to the next hop.
    pub(super) fn route(&mut self, request: KeyRouted) -> Routed {
        let key = request.key();

        // TODO: Figure out if we should answer Publish/Fetch RPCs while not connected to kirad
        if self.overlay.local().is_none() {
            tracing::warn!(?request, "Answering RPC while not connected to kirad");
        }

        // every node on the path answers a Fetch or Stat if it holds the selected element,
        // a value or a tombstone, as replica, otherwise it forwards it; a draining or
        // dislodged entry may be outdated, so it isn't used
        if let KeyRouted::Fetch(fetch) = &request
            && self.overlay.is_replica(&key, self.config.redundancy)
            && self.store.holds(
                &key,
                Option::<Selector>::from(fetch.selector.clone()).as_ref(),
                self.now,
            )
        {
            return Routed::Answer(self.fetched(fetch));
        }

        // the origin sends a Publish to the KeyIP of its key if this node supports key-based
        // routing: it reaches the node kirad considers closest without passing the DHT
        // modules in between. That node decides again on its own view and forwards to the
        // NodeIP of its next hop: a KeyIP would be delivered to itself again.
        let key_ip = self.overlay.local().and_then(|node| node.key_ip(&key));
        let next_hop = self
            .overlay
            .next_hop(&key)
            .map(|contact| match (&request, key_ip) {
                (KeyRouted::Publish(publish), Some(key_ip)) if publish.hops == 0 => key_ip,
                _ => contact.address,
            });
        match next_hop {
            Some(_) if request.hops() >= self.config.max_hops => {
                Routed::Answer(rpc::Response::Error(RpcError::HopLimit))
            }
            Some(next_hop) => Routed::Forward(next_hop, request.with_hop()),
            // this node is the root
            None => match request {
                KeyRouted::Publish(publish) if self.must_defer(&publish) => Routed::Defer(publish),
                request => Routed::Answer(self.answer_at_root(request)),
            },
        }
    }

    /// Whether this node, the root, defers `request`: it changes an element of an Array
    /// whose preceding revision this node lacks, and its contacts may hold it. Later
    /// publications of the key wait behind it.
    fn must_defer(&self, request: &PublishReq) -> bool {
        self.deferred.contains_key(&request.key) || self.lacks_base(request)
    }

    fn lacks_base(&self, request: &PublishReq) -> bool {
        // without contacts, nothing holds the base
        !self.overlay.closest(&request.key, 1).is_empty()
            && publication(request).is_ok_and(|request| self.store.lacks_base(&request, self.now))
    }

    /// Defers `request` until this node, the root, pulled the base of the element it
    /// changes from its closest contacts to the key, or all of them failed: then the base
    /// is gone, e.g. expired, and the element starts the Array anew.
    ///
    /// Answers to `nonce`, or resumes the operation of this node on the key.
    pub(super) fn defer(&mut self, request: PublishReq, nonce: Option<u64>) {
        let (key, origin) = (request.key, request.origin.address);
        if let Some(deferral) = self.deferred.get_mut(&key) {
            // a repeated Publish of the origin replaces the earlier one
            deferral.publishes.insert(origin, (nonce, request));
            return;
        }
        tracing::debug!(%key, "Pulling the base of an element before accepting it");
        let generation = self.deferrals;
        self.deferrals += 1;
        self.deferred.insert(
            key,
            Deferral {
                generation,
                publishes: BTreeMap::from([(origin, (nonce, request))]),
                pulls: 0,
            },
        );
        let holders: Vec<Origin> = self
            .overlay
            .closest(&key, self.config.redundancy)
            .into_iter()
            .map(|contact| Origin {
                id: contact.id,
                address: contact.address,
            })
            .collect();
        let (Some(own), false) = (self.origin(), holders.is_empty()) else {
            return self.undefer(key);
        };
        // done before the owner gives up, as a replica that doesn't answer may be gone; but
        // if all pulls got lost, the element would start the Array anew
        let policy = RetryPolicy {
            retries: self.config.direct_retry.retries.min(3),
            ..self.config.direct_retry
        };
        for from in holders {
            let request = rpc::Request::Pull(PullReq {
                origin: own,
                key,
                needed: PullReq::wire_needed(Units::All),
            });
            let purpose = Purpose::BasePull {
                from,
                key,
                generation,
            };
            match self
                .transport
                .request(from.address, request, policy, purpose, self.now)
            {
                Ok(()) => self.deferred.get_mut(&key).expect("deferred").pulls += 1,
                Err(e) => tracing::debug!(to = %from.address, %key, error = %e, "Pull failed"),
            }
        }
        if self.deferred[&key].pulls == 0 {
            self.undefer(key);
        }
    }

    /// Merges the base pulled from `from` for the deferral `generation` of `key`, and
    /// accepts the deferred publications once their base is here or all pulls are done.
    pub(super) fn base_pulled(
        &mut self,
        from: Origin,
        key: KeyId,
        generation: u64,
        result: Result<rpc::Response, RpcFailure>,
    ) {
        match result {
            Ok(rpc::Response::Pulled(response)) => {
                let content = SyncContent::Values(response.units);
                if let Some(entry) = received_entry(response.entry_type, content) {
                    let sender = self.sender(&key, &from.id);
                    if self
                        .store
                        .merge(key, entry, sender, self.now)
                        .taken
                        .is_some()
                    {
                        self.obtained_values(key);
                    }
                }
            }
            Ok(other) => tracing::debug!(%key, ?other, "Base not pulled"),
            Err(e) => tracing::debug!(to = %from.address, %key, error = %e, "Pull failed"),
        }
        let Some(deferral) = self
            .deferred
            .get_mut(&key)
            .filter(|deferral| deferral.generation == generation)
        else {
            return;
        };
        deferral.pulls -= 1;
        let deferral = &self.deferred[&key];
        let based = deferral
            .publishes
            .values()
            .all(|(_, request)| !self.lacks_base(request));
        if deferral.pulls == 0 || based {
            self.undefer(key);
        }
    }

    /// Accepts the publications deferred for `key` and answers them.
    fn undefer(&mut self, key: KeyId) {
        let Some(deferral) = self.deferred.remove(&key) else {
            return;
        };
        for (origin, (nonce, request)) in deferral.publishes {
            let response = self.publish_at_root(request);
            match nonce {
                Some(nonce) => self.respond_to(origin, nonce, response),
                None => self.resume_operation(key, Ok(response)),
            }
        }
    }

    /// Answers a Publish or Fetch as root of its key.
    pub(super) fn answer_at_root(&mut self, request: KeyRouted) -> rpc::Response {
        match request {
            KeyRouted::Publish(request) => self.publish_at_root(request),
            KeyRouted::Fetch(request) => self.fetched(&request),
        }
    }

    /// Validates and applies a Publish at the root and replicates the
    /// result to the other replicas.
    fn publish_at_root(&mut self, request: PublishReq) -> rpc::Response {
        let publication = match publication(&request) {
            Ok(publication) => publication,
            Err(e) => return rpc::Response::Error(e),
        };
        let units = match &publication.target {
            Target::Pair(id) => Units::Pairs([id.clone()].into()),
            _ => Units::All,
        };
        let refresh = matches!(request.mode, crate::rpc::WirePublishMode::Refresh);
        let result = self
            .store
            .accept(publication, self.config.max_lifetime, self.now);
        match result {
            Ok(stored) => {
                if refresh {
                    self.replicate_refresh(request.key, units);
                } else {
                    self.replicate(PublishReq {
                        lifetime: stored.lifetime().into(),
                        ..request
                    });
                }
                rpc::Response::Published(PublishRsp {
                    created: matches!(stored, crate::store::Accepted::Created(_)),
                    lifetime: stored.lifetime().into(),
                })
            }
            Err(e) => rpc::Response::Error(e),
        }
    }

    /// Answers a Fetch or Stat from the local store.
    fn fetched(&self, request: &FetchReq) -> rpc::Response {
        let entry_type = request.entry_type.0.map(EntryType::from);
        let selector: Option<Selector> = request.selector.clone().into();
        let result = match &request.mode {
            FetchMode::Values => self
                .store
                .fetch(&request.key, entry_type, selector.as_ref(), self.now)
                .map(|entry| {
                    rpc::Response::Values(ValuesRsp {
                        entry_type: entry.entry_type.into(),
                        elements: List(
                            entry
                                .elements
                                .into_iter()
                                .map(|element| WireElement {
                                    selector: element.selector.into(),
                                    lifetime: element.lifetime.into(),
                                    value: element.value.into(),
                                })
                                .collect(),
                        ),
                    })
                }),
            FetchMode::Stat(owner) => self
                .store
                .stat(&request.key, entry_type, selector.as_ref(), owner, self.now)
                .map(|stat| {
                    rpc::Response::Stat(StatRsp {
                        entry_type: stat.entry_type.into(),
                        exists: stat.exists,
                        revision: stat.revision,
                        lifetime: stat.lifetime.into(),
                        owned: stat.owned,
                        element: WireOption(stat.element.map(Into::into)),
                    })
                }),
        };
        result.unwrap_or_else(rpc::Response::Error)
    }

    /// The *k* closest contacts to `key`, if this node is a replica of `key`.
    fn other_replicas(&self, key: &KeyId) -> Vec<Ipv6Addr> {
        self.overlay
            .other_replicas(key, self.config.redundancy)
            .into_iter()
            .map(|contact| contact.address)
            .collect()
    }

    /// Replicates a Write or Delete the root accepted directly to the *k* closest contacts
    /// to the key, which store it without a digest round trip.
    ///
    /// `request` carries the granted lifetime.
    fn replicate(&mut self, request: PublishReq) {
        let replicas = self.other_replicas(&request.key);
        let Some(origin) = self.origin() else {
            return;
        };
        if replicas.is_empty() {
            return;
        }
        self.store.mark_synced(&request.key, self.now);
        let request = rpc::Request::Replicate(PublishReq { origin, ..request });
        for replica in replicas {
            if let Err(e) = self.transport.notify(replica, request.clone()) {
                tracing::warn!(to = %replica, error = %e, "Replicating failed");
            }
        }
    }

    /// Syncs the refreshed `units` of `key` at the *k* closest contacts to it with a
    /// digest: replicas with the current revision only take the new lifetime.
    fn replicate_refresh(&mut self, key: KeyId, units: Units) {
        let replicas = self.other_replicas(&key);
        if replicas.is_empty() {
            return;
        }
        self.store.mark_synced(&key, self.now);
        for replica in replicas {
            self.sync_one_way(replica, key, &units);
        }
    }

    /// Applies a Write or Delete replicated by the root.
    ///
    /// Authoritative if no valid contact is closer to the key than the sender; otherwise,
    /// e.g. while the overlay views differ, it is merged like a sync with values, so this
    /// node never extends a lifetime.
    pub(super) fn replicated(&mut self, request: PublishReq) {
        let sender = self.sender(&request.key, &request.origin.id);
        let (key, origin) = (request.key, request.origin);
        let target = match Target::new(request.entry_type.into(), request.selector.into()) {
            Ok(target) => target,
            Err(e) => {
                tracing::debug!(%key, error = ?e, "Replicated store not applied");
                return;
            }
        };
        let request = Publication {
            key,
            target,
            revision: request.revision,
            lifetime: request.lifetime.into(),
            token: request.token,
            mode: PublishMode::from(request.mode),
        };
        let outcome = self.store.replicate(&request, sender, self.now);
        if let Some(needed) = outcome.needed {
            // the element of an Array is no use without the elements of the root's revision
            tracing::debug!(%key, "Pulling the Array of a Replicate from the root");
            self.pull(origin, key, needed, None);
        }
        // a newer revision may reach a draining or dislodged entry
        if outcome.taken.is_some() {
            self.obtained_values(key);
        } else {
            tracing::debug!(%key, "Replicate not taken");
        }
    }
}
