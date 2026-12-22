//! Sending RPCs and matching their responses.
//!
//! [Transport] is generic over a *purpose*, which the caller stores with each request
//! and gets back with its response or failure: this is how the core continues after an
//! RPC without futures.
//!
//! * [Transport::request] sends a request under a fresh nonce and keeps it pending
//!   until a response with that nonce arrives or the wait of its [RetryPolicy] passes.
//!   Then the next attempt is sent at once under a new nonce, so a late response to an
//!   earlier attempt can't complete it; the waits double from attempt to attempt.
//! * [Transport::notify] sends a request that isn't answered: one-way Syncs and
//!   Replicates.
//! * [Transport::respond] answers a request under its nonce; [Transport::forward] passes
//!   one on towards its key under its nonce, so the response goes straight to the origin.
//! * [Transport::receive] hands requests to the caller and matches responses to pending
//!   RPCs; it drops malformed datagrams, unknown nonces, late responses and duplicates.

use std::{
    collections::{
        BTreeMap,
        VecDeque,
    },
    net::Ipv6Addr,
    time::{
        Duration,
        Instant,
    },
};

use derive_more::Display;
use rand::{
    Rng,
    RngExt as _,
    SeedableRng as _,
    rngs::StdRng,
};

use crate::{
    rpc::{
        Body,
        MAX_DATAGRAM,
        Message,
        Request,
        Response,
    },
    util::jitter,
};

/// Sends requests and responses, and matches responses to pending requests by nonce.
///
///
/// [Transport] encodes messages into datagrams the driver sends ([Transport::poll_datagram]).
/// It keeps the requests waiting for a response by nonce. Incoming datagrams
/// are handed to [Transport::receive], which returns either a request for the
/// [DHT core](crate::dht::Dht) or the response together with the purpose of its pending request.
/// A request without a response in time is sent again with a new nonce, or given up
/// ([Transport::handle_timeout]).
///
/// The time is provided by the caller. The nonces and the jitter of the waits come from a
/// seeded RNG.
/// `P` tells the caller what a response or failure belongs to.
#[derive(Debug)]
pub struct Transport<P> {
    rng: StdRng,
    /// Requests waiting for a response, by nonce.
    pending: BTreeMap<u64, Pending<P>>,
    /// Datagrams to send.
    outbox: VecDeque<(Ipv6Addr, Vec<u8>)>,
}

impl<P> Transport<P> {
    /// A transport drawing nonces and jitter from `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            rng: StdRng::seed_from_u64(seed),
            pending: BTreeMap::new(),
            outbox: VecDeque::new(),
        }
    }

    /// Sends the `response` to the request `nonce` to `to`.
    ///
    /// Fails if it can't be encoded into a datagram.
    pub fn respond(
        &mut self,
        to: Ipv6Addr,
        nonce: u64,
        response: Response,
    ) -> Result<(), RpcFailure> {
        self.send(to, &Message::new(nonce, response))
    }

    /// Sends `message` to `to`.
    fn send(&mut self, to: Ipv6Addr, message: &Message) -> Result<(), RpcFailure> {
        let datagram = message.encode().map_err(|_| RpcFailure::TooLarge)?;
        if datagram.len() > MAX_DATAGRAM {
            return Err(RpcFailure::TooLarge);
        }
        self.outbox.push_back((to, datagram));
        Ok(())
    }

    /// Sends a request without waiting for a response, e.g. a replication.
    pub fn notify(&mut self, to: Ipv6Addr, request: Request) -> Result<(), RpcFailure> {
        let nonce = self.rng.random();
        self.send(to, &Message::new(nonce, request))
    }

    /// Forwards a request towards its key with its original `nonce`: the response goes
    /// straight to its origin.
    pub fn forward(
        &mut self,
        to: Ipv6Addr,
        nonce: u64,
        request: Request,
    ) -> Result<(), RpcFailure> {
        self.send(to, &Message::new(nonce, request))
    }

    /// Sends a request and waits for its response, retrying by `policy`.
    ///
    /// Without a response in time, the request is sent again under a new nonce, up to
    /// `policy.retries` times. Its response is returned by [Transport::receive] with
    /// `purpose`, its final timeout by [Transport::handle_timeout].
    ///
    /// Fails right away if the request can't be encoded.
    pub fn request(
        &mut self,
        to: Ipv6Addr,
        request: Request,
        policy: RetryPolicy,
        purpose: P,
        now: Instant,
    ) -> Result<(), RpcFailure> {
        self.dispatch(
            Pending {
                to,
                request,
                policy,
                attempt: 0,
                deadline: now,
                sent: now,
                purpose,
            },
            now,
        )
        .map_err(|(_, e)| e)
    }

    /// Sends a pending request with a new nonce and waits for its response.
    fn dispatch(&mut self, mut pending: Pending<P>, now: Instant) -> Result<(), (P, RpcFailure)> {
        let nonce = loop {
            let nonce = self.rng.random();
            if !self.pending.contains_key(&nonce) {
                break nonce;
            }
        };
        let message = Message::new(nonce, pending.request.clone());
        if let Err(e) = self.send(pending.to, &message) {
            return Err((pending.purpose, e));
        }
        pending.deadline = now + pending.policy.wait(pending.attempt, &mut self.rng);
        pending.sent = now;
        self.pending.insert(nonce, pending);
        Ok(())
    }

    /// Hands an incoming datagram to the transport.
    ///
    /// Drops malformed datagrams and responses without a pending request, e.g. after
    /// their timeout.
    pub fn receive(&mut self, datagram: &[u8]) -> Option<Received<P>> {
        let message = match Message::decode(datagram) {
            Ok(message) => message,
            Err(e) => {
                tracing::debug!(error = %e, "Dropping malformed datagram");
                return None;
            }
        };
        let response = match message.body {
            Body::Request(request) => return Some(Received::Request(message.nonce, request)),
            Body::Response(response) => response,
        };
        match self.pending.remove(&message.nonce) {
            Some(pending) => Some(Received::Response(pending.purpose, response)),
            None => {
                tracing::debug!(nonce = message.nonce, "Dropping unexpected response");
                None
            }
        }
    }

    /// Sends the requests without a response in time again and returns the purposes of
    /// the requests that got no response after their last attempt.
    pub fn handle_timeout(&mut self, now: Instant) -> Vec<(P, RpcFailure)> {
        let mut failed = Vec::new();
        let expired: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(nonce, _)| *nonce)
            .collect();
        for nonce in expired {
            let mut pending = self.pending.remove(&nonce).expect("just found");
            if pending.attempt >= pending.policy.retries {
                failed.push((pending.purpose, RpcFailure::Timeout));
                continue;
            }
            // Datagrams may get lost on the way, and a new contact may be valid before its
            // DHT module or its path is up, e.g. right after it (re)started.
            pending.attempt += 1;
            pending
                .request
                .age(now.saturating_duration_since(pending.sent));
            if let Err(failure) = self.dispatch(pending, now) {
                failed.push(failure);
            }
        }
        failed
    }

    /// Next time [Transport::handle_timeout] has to be called.
    pub fn poll_timeout(&self) -> Option<Instant> {
        self.pending.values().map(|pending| pending.deadline).min()
    }

    /// The next datagram to send.
    pub fn poll_datagram(&mut self) -> Option<(Ipv6Addr, Vec<u8>)> {
        self.outbox.pop_front()
    }
}

/// A request waiting for its response.
#[derive(Debug)]
struct Pending<P> {
    to: Ipv6Addr,
    request: Request,
    policy: RetryPolicy,
    /// The current attempt, counted from 0.
    attempt: u32,
    /// When the current attempt times out.
    deadline: Instant,
    /// When the current attempt was sent.
    sent: Instant,
    purpose: P,
}

/// How a request is repeated without a response: attempt *i* (from 0) waits
/// `first_wait × 2^i`, jittered by 0.5–1.5×, and the next attempt is sent at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// How long the first attempt waits for the response.
    pub first_wait: Duration,
    /// Attempts after the first one.
    pub retries: u32,
}

impl RetryPolicy {
    /// The default of both policies: 0.5 s, then 1, 2, 4, 8 and 16 s.
    pub const DEFAULT: Self = Self {
        first_wait: Duration::from_millis(500),
        retries: 5,
    };

    /// The jittered wait of `attempt`.
    pub fn wait(&self, attempt: u32, rng: &mut (impl Rng + ?Sized)) -> Duration {
        jitter(rng, self.first_wait * 2u32.saturating_pow(attempt))
    }

    /// The longest unjittered wait, that of the last attempt.
    pub fn last_wait(&self) -> Duration {
        self.first_wait * 2u32.saturating_pow(self.retries)
    }
}

/// Why an RPC got no response.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq)]
pub enum RpcFailure {
    /// No response after the last retry.
    #[display("no response in time")]
    Timeout,
    /// The request can't be encoded, e.g. a value too large for a datagram.
    #[display("message too large")]
    TooLarge,
}

/// What an incoming datagram is.
#[derive(Debug, PartialEq, Eq)]
pub enum Received<P> {
    /// A request for the DHT core to handle, with its nonce.
    Request(u64, Request),
    /// The response to a pending request, with the purpose given to [Transport::request].
    Response(P, Response),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::RpcError;

    const A: Ipv6Addr = Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1);
    const B: Ipv6Addr = Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 2);
    const ONCE: RetryPolicy = RetryPolicy {
        first_wait: Duration::from_secs(5),
        retries: 0,
    };

    /// Number of requests waiting for a response.
    pub fn pending<P>(t: &Transport<P>) -> usize {
        t.pending.len()
    }

    fn sync(units: Vec<crate::rpc::WireUnit>) -> Request {
        Request::Sync(crate::rpc::SyncReq {
            origin: crate::rpc::Origin {
                id: 1.into(),
                address: A,
            },
            key: 1.into(),
            entry_type: crate::rpc::WireEntryType::Single,
            acknowledge: true,
            content: crate::rpc::SyncContent::Values(crate::rpc::List(units)),
        })
    }

    fn request() -> Request {
        sync(Vec::new())
    }

    fn sent(transport: &mut Transport<&'static str>) -> Vec<(Ipv6Addr, Message)> {
        std::iter::from_fn(|| transport.poll_datagram())
            .map(|(to, datagram)| (to, Message::decode(&datagram).unwrap()))
            .collect()
    }

    #[test]
    fn matches_responses_by_nonce() {
        let now = Instant::now();
        let mut a = Transport::new(1);
        let mut b = Transport::<()>::new(2);

        a.request(B, request(), ONCE, "sync", now).unwrap();
        let [(to, request)] = sent(&mut a).try_into().unwrap();
        assert_eq!(to, B);
        let Some(Received::Request(nonce, _)) = b.receive(&request.encode().unwrap()) else {
            panic!("a request");
        };

        // an unrelated response is dropped
        let unrelated = Message::new(nonce ^ 1, Response::Error(RpcError::NotFound));
        assert_eq!(a.receive(&unrelated.encode().unwrap()), None);
        let response = Message::new(nonce, Response::Error(RpcError::Token));
        assert_eq!(
            a.receive(&response.encode().unwrap()),
            Some(Received::Response("sync", Response::Error(RpcError::Token)))
        );
        assert_eq!(pending(&a), 0);
        // a duplicate is dropped
        assert_eq!(a.receive(&response.encode().unwrap()), None);
    }

    #[test]
    fn retries_at_once_with_doubling_waits_and_new_nonces() {
        let start = Instant::now();
        let policy = RetryPolicy {
            first_wait: Duration::from_secs(1),
            retries: 3,
        };
        let mut transport = Transport::new(1);
        transport
            .request(B, request(), policy, "sync", start)
            .unwrap();
        let mut nonces = vec![sent(&mut transport)[0].1.nonce];

        let mut sent_at = start;
        let failed = loop {
            let now = transport.poll_timeout().expect("waiting");
            let attempt = nonces.len() as u32 - 1;
            // each attempt waits 0.5–1.5 × first_wait × 2^attempt
            let wait = policy.first_wait * 2u32.pow(attempt);
            assert!(now - sent_at >= wait / 2 && now - sent_at <= wait * 3 / 2);
            let failed = transport.handle_timeout(now);
            let resent = sent(&mut transport);
            if !failed.is_empty() {
                assert!(resent.is_empty());
                break failed;
            }
            // the next attempt goes out right away
            let [(_, message)] = resent.try_into().unwrap();
            nonces.push(message.nonce);
            sent_at = now;
        };
        assert_eq!(failed, vec![("sync", RpcFailure::Timeout)]);
        assert_eq!(nonces.len(), 4);
        nonces.sort_unstable();
        nonces.dedup();
        assert_eq!(nonces.len(), 4);
        assert_eq!(pending(&transport), 0);
        assert_eq!(transport.poll_timeout(), None);
    }

    /// A repeated Sync carries the lifetimes remaining when it is repeated: one that
    /// carried those of the first attempt would extend them by the waits.
    #[test]
    fn repeated_syncs_carry_the_remaining_lifetimes() {
        let start = Instant::now();
        let unit = |remaining| crate::rpc::WireUnit {
            digest: crate::rpc::WireDigest {
                key: crate::rpc::WireOption(None),
                revision: 1,
                exists: true,
                remaining,
                token: crate::token::Token([0; 32]),
            },
            value: crate::rpc::WireUnitValue::Bytes(crate::rpc::Bytes(vec![1])),
        };
        let mut transport = Transport::new(1);
        let body = sync(vec![unit(crate::rpc::Millis(10_000))]);
        transport
            .request(B, body, RetryPolicy::DEFAULT, "sync", start)
            .unwrap();
        sent(&mut transport);

        let now = transport.poll_timeout().expect("waiting");
        transport.handle_timeout(now);
        let [(_, message)] = sent(&mut transport).try_into().unwrap();
        let remaining = Duration::from_secs(10).saturating_sub(now - start);
        assert_eq!(
            message.body,
            Body::Request(sync(vec![unit(remaining.into())]))
        );
    }

    #[test]
    fn late_responses_are_dropped() {
        let now = Instant::now();
        let mut transport = Transport::new(1);
        transport.request(B, request(), ONCE, "sync", now).unwrap();
        let nonce = sent(&mut transport)[0].1.nonce;
        assert_eq!(
            transport.handle_timeout(now + ONCE.first_wait * 3 / 2),
            vec![("sync", RpcFailure::Timeout)]
        );
        let response = Message::new(nonce, Response::SyncAck);
        assert_eq!(transport.receive(&response.encode().unwrap()), None);
    }

    #[test]
    fn refuses_oversized_messages() {
        let mut transport = Transport::<&str>::new(1);
        let unit = crate::rpc::WireUnit {
            digest: crate::rpc::WireDigest {
                key: crate::rpc::WireOption(None),
                revision: 1,
                exists: true,
                remaining: crate::rpc::Millis(1),
                token: crate::token::Token([0; 32]),
            },
            value: crate::rpc::WireUnitValue::Bytes(crate::rpc::Bytes(vec![0; 60_000])),
        };
        let body = sync(vec![unit.clone(), unit]);
        assert_eq!(transport.notify(B, body.clone()), Err(RpcFailure::TooLarge));
        assert_eq!(
            transport.request(B, body, RetryPolicy::DEFAULT, "sync", Instant::now()),
            Err(RpcFailure::TooLarge)
        );
        assert_eq!(transport.poll_datagram(), None);
        assert_eq!(pending(&transport), 0);
    }
}
