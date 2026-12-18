//! Publication and replication (docs/dht-proto.md, Sections 9 to 11): routing Publish
//! and Fetch by key, accepting publications at the root, answering fetches, and
//! replicating accepted publications to the replicas.

use std::net::Ipv6Addr;

use super::{
    Dht,
    KeyRouted,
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
        PublishReq,
        PublishRsp,
        RpcError,
        StatRsp,
        ValuesRsp,
        WireElement,
        WireOption,
    },
    store::{
        Publication,
        PublishMode,
        Sender,
        Target,
    },
    units::Units,
};

impl Dht {
    /// Answers a Publish or Fetch here or forwards it to the next hop.
    pub(super) fn route(&mut self, request: KeyRouted) -> Routed {
        let key = request.key();

        // TODO: Figure out if we should answer Publish/Fetch RPCs while not connected to kirad
        if self.overlay.as_ref().is_none() {
            tracing::warn!(?request, "Answering RPC while not connected to kirad");
        }

        // every node on the path answers a Fetch or Stat if it holds the selected element,
        // a value or a tombstone, as replica, otherwise it forwards it; a draining or
        // dislodged entry may be outdated, so it isn't used
        if let KeyRouted::Fetch(fetch) = &request
            && self
                .overlay
                .as_ref()
                .is_none_or(|overlay| overlay.is_replica(&key, self.config.redundancy))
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
        let next_hop = self.overlay.as_ref().and_then(|overlay| {
            let contact = overlay.next_hop(&key)?;
            let key_ip = overlay.local().key_ip(&key);
            Some(match (&request, key_ip) {
                (KeyRouted::Publish(publish), Some(key_ip)) if publish.hops == 0 => key_ip,
                _ => contact.address,
            })
        });
        match next_hop {
            Some(_) if request.hops() >= self.config.max_hops => {
                Routed::Answer(rpc::Response::Error(RpcError::HopLimit))
            }
            Some(next_hop) => Routed::Forward(next_hop, request.with_hop()),
            // this node is the root
            None => Routed::Answer(self.answer_at_root(request)),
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
        let target = match Target::new(request.entry_type.into(), request.selector.clone().into()) {
            Ok(target) => target,
            Err(e) => return rpc::Response::Error(e.into()),
        };
        let units = match &target {
            Target::Pair(id) => Units::Pairs([id.clone()].into()),
            _ => Units::All,
        };
        let refresh = matches!(request.mode, crate::rpc::WirePublishMode::Refresh);
        let result = self.store.accept(
            Publication {
                key: request.key,
                target,
                revision: request.revision,
                lifetime: request.lifetime.into(),
                token: request.token,
                mode: PublishMode::from(request.mode.clone()),
            },
            self.config.max_lifetime,
            self.now,
        );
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
            Err(e) => rpc::Response::Error(e.into()),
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
        result.unwrap_or_else(|e| rpc::Response::Error(e.into()))
    }

    /// The *k* closest contacts to `key`, if this node is a replica of `key`.
    fn other_replicas(&self, key: &KeyId) -> Vec<Ipv6Addr> {
        match &self.overlay {
            Some(overlay) => overlay
                .other_replicas(key, self.config.redundancy)
                .into_iter()
                .map(|contact| contact.address)
                .collect(),
            None => Vec::new(),
        }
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
        let key = request.key;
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
        let taken = match sender {
            Sender::Authoritative => match self.store.apply_replicate(request, self.now) {
                Ok(()) => true,
                Err(e) => {
                    tracing::debug!(%key, error = ?e, "Replicate not applied");
                    false
                }
            },
            Sender::Peer => self
                .store
                .replicated_entry(&request, self.now)
                .and_then(|entry| self.store.merge(key, entry, sender, self.now).taken)
                .is_some(),
        };
        // a newer revision may reach a draining or dislodged entry
        if taken {
            self.obtained_values(key);
        }
    }
}
