use super::*;
use crate::token::Secret;

const MAX: Duration = Duration::from_secs(1000);
const HOUR: Duration = Duration::from_secs(3600);

struct Owner {
    token: Token,
}

impl Owner {
    fn new() -> Self {
        Self {
            token: Secret::from(rand::random::<[u8; crate::token::SIZE]>()).token(&KEY),
        }
    }

    fn request(&self, target: Target, revision: u64, mode: PublishMode) -> Publication {
        Publication {
            key: KEY,
            target,
            revision,
            lifetime: Duration::from_secs(100),
            token: self.token,
            mode,
        }
    }

    fn write(&self, target: Target, revision: u64, value: &[u8]) -> Publication {
        self.request(target, revision, PublishMode::Write(value.to_vec()))
    }
}

const KEY: KeyId = KeyId::from_const(42);

fn id(id: &str) -> Option<Selector> {
    Some(Selector::Identifier(id.to_string()))
}

fn pair(id: &str) -> Target {
    Target::Pair(id.to_string())
}

fn index(index: u32) -> Option<Selector> {
    Some(Selector::Index(index))
}

fn values(entry: Entry) -> Vec<(Option<Selector>, Vec<u8>)> {
    entry
        .elements
        .into_iter()
        .map(|element| (element.selector, element.value))
        .collect()
}

#[test]
fn single_write_update_and_read() {
    let mut store = Store::new(100);
    let owner = Owner::new();
    let now = Instant::now();

    let stored = store.accept(owner.write(Target::Single, 1, b"a"), MAX, now);
    assert_eq!(stored, Ok(Accepted::Created(Duration::from_secs(100))));
    let stored = store.accept(owner.write(Target::Single, 2, b"b"), MAX, now);
    assert_eq!(stored, Ok(Accepted::Updated(Duration::from_secs(100))));

    let entry = store.fetch(&KEY, None, None, now).unwrap();
    assert_eq!(entry.entry_type, EntryType::Single);
    assert_eq!(values(entry), vec![(None, b"b".to_vec())]);
    assert_eq!(
        store.fetch(&KEY, Some(EntryType::Array), None, now),
        Err(RpcError::Unsupported)
    );
    assert_eq!(
        store.fetch(&KeyId::from(1), None, None, now),
        Err(RpcError::NotFound)
    );
}

#[test]
fn validation_order_of_store() {
    let mut store = Store::new(100);
    let owner = Owner::new();
    let other = Owner::new();
    let now = Instant::now();
    store
        .accept(owner.write(Target::Single, 5, b"a"), MAX, now)
        .unwrap();

    // 1. type differs (checked before the token)
    assert_eq!(
        store.accept(other.write(Target::Index(0), 9, b"x"), MAX, now),
        Err(RpcError::Unsupported)
    );
    // 2. token differs
    assert_eq!(
        store.accept(other.write(Target::Single, 9, b"x"), MAX, now),
        Err(RpcError::Token)
    );
    // 3. lower revision
    assert_eq!(
        store.accept(owner.write(Target::Single, 4, b"x"), MAX, now),
        Err(RpcError::Outdated { revision: 5 })
    );
    // 4. same revision, other value
    assert_eq!(
        store.accept(owner.write(Target::Single, 5, b"x"), MAX, now),
        Err(RpcError::Outdated { revision: 5 })
    );
    // same revision and value: a retransmission
    assert_eq!(
        store.accept(owner.write(Target::Single, 5, b"a"), MAX, now),
        Ok(Accepted::Updated(Duration::from_secs(100)))
    );
}

#[test]
fn lifetime_policy_and_expiry() {
    let mut store = Store::new(100);
    let owner = Owner::new();
    let now = Instant::now();
    let mut request = owner.write(Target::Single, 1, b"a");
    request.lifetime = HOUR;

    let granted = store.accept(request, Duration::from_secs(10), now).unwrap();
    assert_eq!(granted.lifetime(), Duration::from_secs(10));

    let later = now + Duration::from_secs(4);
    let entry = store.fetch(&KEY, None, None, later).unwrap();
    assert_eq!(entry.elements[0].lifetime, Duration::from_secs(6));
    // reads don't extend the lifetime
    assert_eq!(
        store.fetch(&KEY, None, None, later).unwrap().elements[0].lifetime,
        Duration::from_secs(6)
    );

    // no stale answers before cleanup
    let expired = now + Duration::from_secs(10);
    assert_eq!(
        store.fetch(&KEY, None, None, expired),
        Err(RpcError::NotFound)
    );
    assert_eq!(store.len(), 1);
    assert_eq!(store.collect(expired), 1);
    assert!(store.is_empty());

    // others can create the key once it expired
    let other = Owner::new();
    assert!(matches!(
        store.accept(other.write(Target::Index(1), 1, b"x"), MAX, expired),
        Ok(Accepted::Created(_))
    ));
}

#[test]
fn refresh_only_extends_the_lifetime() {
    let mut store = Store::new(100);
    let owner = Owner::new();
    let now = Instant::now();
    store
        .accept(owner.write(Target::Single, 3, b"a"), MAX, now)
        .unwrap();

    let later = now + Duration::from_secs(50);
    let refresh = owner.request(Target::Single, 3, PublishMode::Refresh);
    assert_eq!(
        store.accept(refresh.clone(), MAX, later),
        Ok(Accepted::Updated(Duration::from_secs(100)))
    );
    let entry = store.fetch(&KEY, None, None, later).unwrap();
    assert_eq!(entry.elements[0].lifetime, Duration::from_secs(100));
    assert_eq!(entry.elements[0].value, b"a");

    let outdated = owner.request(Target::Single, 2, PublishMode::Refresh);
    assert_eq!(
        store.accept(outdated, MAX, later),
        Err(RpcError::Outdated { revision: 3 })
    );
    let missing = Publication {
        key: KeyId::from(7),
        ..refresh
    };
    assert_eq!(store.accept(missing, MAX, later), Err(RpcError::NotFound));
}

#[test]
fn delete_leaves_a_tombstone() {
    let mut store = Store::new(100);
    let owner = Owner::new();
    let other = Owner::new();
    let now = Instant::now();
    store
        .accept(owner.write(Target::Single, 1, b"a"), MAX, now)
        .unwrap();

    // the revision must be higher
    let delete = |revision| owner.request(Target::Single, revision, PublishMode::Delete);
    assert_eq!(
        store.accept(delete(1), MAX, now),
        Err(RpcError::Outdated { revision: 1 })
    );
    let later = now + Duration::from_secs(30);
    assert_eq!(
        store.accept(delete(2), MAX, later),
        Ok(Accepted::Updated(Duration::from_secs(70)))
    );
    assert_eq!(
        store.fetch(&KEY, None, None, later),
        Err(RpcError::NotFound)
    );

    // the tombstone keeps the key for its owner
    let stat = store
        .stat(&KEY, None, None, &owner.token.fingerprint(), later)
        .unwrap();
    assert!(!stat.exists && stat.owned);
    assert_eq!(stat.revision, 2);
    assert_eq!(stat.lifetime, Duration::from_secs(70));
    assert_eq!(
        store.accept(other.write(Target::Single, 9, b"x"), MAX, later),
        Err(RpcError::Token)
    );
    assert_eq!(
        store.accept(owner.write(Target::Single, 3, b"b"), MAX, later),
        Ok(Accepted::Created(Duration::from_secs(100)))
    );
}

#[test]
fn array_elements_share_metadata() {
    let mut store = Store::new(100);
    let owner = Owner::new();
    let now = Instant::now();

    assert!(matches!(
        store.accept(owner.write(Target::Index(3), 1, b"c"), MAX, now),
        Ok(Accepted::Created(_))
    ));
    assert!(matches!(
        store.accept(owner.write(Target::Index(1), 2, b"a"), MAX, now),
        Ok(Accepted::Created(_))
    ));
    assert!(matches!(
        store.accept(owner.write(Target::Index(1), 3, b"b"), MAX, now),
        Ok(Accepted::Updated(_))
    ));
    // a write needs an index
    assert_eq!(
        store.accept(owner.write(Target::WholeArray, 4, b"x"), MAX, now),
        Err(RpcError::Invalid)
    );

    let entry = store.fetch(&KEY, None, None, now).unwrap();
    assert_eq!(
        values(entry),
        vec![(index(1), b"b".to_vec()), (index(3), b"c".to_vec())]
    );
    let entry = store.fetch(&KEY, None, index(3).as_ref(), now).unwrap();
    assert_eq!(values(entry), vec![(index(3), b"c".to_vec())]);
    assert_eq!(
        store.fetch(&KEY, None, index(2).as_ref(), now),
        Err(RpcError::NotFound)
    );
    assert_eq!(
        store.fetch(&KEY, None, id("a").as_ref(), now),
        Err(RpcError::Unsupported)
    );

    // deleting an index keeps the array
    let delete = owner.request(Target::Index(1), 4, PublishMode::Delete);
    store.accept(delete, MAX, now).unwrap();
    let entry = store.fetch(&KEY, None, None, now).unwrap();
    assert_eq!(values(entry), vec![(index(3), b"c".to_vec())]);
    let delete = owner.request(Target::Index(1), 5, PublishMode::Delete);
    assert_eq!(store.accept(delete, MAX, now), Err(RpcError::NotFound));

    // the size limit holds for the whole array
    assert_eq!(
        store.accept(owner.write(Target::Index(2), 6, &[0; 100]), MAX, now),
        Err(RpcError::TooLarge)
    );
    assert_eq!(
        store.accept(owner.write(Target::Index(2), 6, &[0; 101]), MAX, now),
        Err(RpcError::TooLarge)
    );

    // deleting the whole array
    let delete = owner.request(Target::WholeArray, 7, PublishMode::Delete);
    store.accept(delete, MAX, now).unwrap();
    assert_eq!(store.fetch(&KEY, None, None, now), Err(RpcError::NotFound));
    let local = store.local_elements(&KEY, now);
    assert_eq!(local.len(), 1);
    assert!(!local[0].exists);
}

#[test]
fn a_delete_of_a_missing_unit_creates_a_tombstone() {
    let owner = Owner::new();
    let squatter = Owner::new();
    let now = Instant::now();
    for target in [Target::Single, pair("a"), Target::WholeArray] {
        let mut store = Store::new(100);
        let delete = owner.request(target.clone(), 1, PublishMode::Delete);
        assert_eq!(
            store.accept(delete, MAX, now),
            Ok(Accepted::Updated(Duration::from_secs(100)))
        );
        let selector = match &target {
            Target::Pair(id) => Some(Selector::Identifier(id.clone())),
            _ => None,
        };
        assert_eq!(
            store.fetch(&KEY, None, selector.as_ref(), now),
            Err(RpcError::NotFound)
        );
        // the element is reserved for its owner
        assert_eq!(
            store
                .accept(squatter.write(target.clone(), 2, b"x"), MAX, now)
                .map(|_| ()),
            match target {
                Target::WholeArray => Err(RpcError::Invalid),
                _ => Err(RpcError::Token),
            }
        );
        // a refresh extends the tombstone, a delete and a write with a higher revision
        // replace it
        let refresh = owner.request(target.clone(), 1, PublishMode::Refresh);
        assert!(store.accept(refresh, MAX, now).is_ok());
        let delete = owner.request(target.clone(), 2, PublishMode::Delete);
        assert!(store.accept(delete, MAX, now).is_ok());
        if target != Target::WholeArray {
            assert!(store.accept(owner.write(target, 3, b"v"), MAX, now).is_ok());
        }
    }

    // nothing to keep deleted
    let mut store = Store::new(100);
    for target in [Target::Index(0), Target::AllPairs] {
        let delete = owner.request(target, 1, PublishMode::Delete);
        assert_eq!(store.accept(delete, MAX, now), Err(RpcError::NotFound));
    }
    let refresh = owner.request(Target::Single, 1, PublishMode::Refresh);
    assert_eq!(store.accept(refresh, MAX, now), Err(RpcError::NotFound));
    assert!(store.is_empty());
}

#[test]
fn deleting_the_last_array_element_leaves_a_tombstone() {
    let mut store = Store::new(100);
    let owner = Owner::new();
    let now = Instant::now();
    store
        .accept(owner.write(Target::Index(1), 1, b"a"), MAX, now)
        .unwrap();
    let delete = owner.request(Target::Index(1), 2, PublishMode::Delete);
    store.accept(delete, MAX, now).unwrap();
    assert_eq!(store.fetch(&KEY, None, None, now), Err(RpcError::NotFound));
    let local = store.local_elements(&KEY, now);
    assert_eq!(local.len(), 1);
    assert!(!local[0].exists);
}

#[test]
fn stat_of_an_array_index_describes_that_element() {
    let mut store = Store::new(100);
    let owner = Owner::new();
    let now = Instant::now();
    store
        .accept(owner.write(Target::Index(3), 1, b"c"), MAX, now)
        .unwrap();
    let fingerprint = owner.token.fingerprint();
    let stat = store
        .stat(&KEY, None, index(3).as_ref(), &fingerprint, now)
        .unwrap();
    assert!(stat.owned);
    assert_eq!(stat.element.map(|element| element.exists), Some(true));
    assert_eq!(
        store.stat(&KEY, None, index(2).as_ref(), &fingerprint, now),
        Err(RpcError::NotFound)
    );
}

#[test]
fn dictionary_pairs_have_their_own_owner() {
    let mut store = Store::new(100);
    let alice = Owner::new();
    let bob = Owner::new();
    let now = Instant::now();

    store
        .accept(alice.write(pair("a"), 1, b"1"), MAX, now)
        .unwrap();
    store
        .accept(alice.write(pair("b"), 2, b"2"), MAX, now)
        .unwrap();
    store
        .accept(bob.write(pair("c"), 1, b"3"), MAX, now)
        .unwrap();
    assert_eq!(
        store.accept(bob.write(pair("a"), 9, b"x"), MAX, now),
        Err(RpcError::Token)
    );
    // pairs need an identifier
    assert_eq!(
        store.accept(alice.write(Target::AllPairs, 3, b"x"), MAX, now),
        Err(RpcError::Invalid)
    );

    let entry = store
        .fetch(&KEY, Some(EntryType::Dictionary), None, now)
        .unwrap();
    assert_eq!(values(entry).len(), 3);

    let stat = store
        .stat(
            &KEY,
            None,
            id("c").as_ref(),
            &alice.token.fingerprint(),
            now,
        )
        .unwrap();
    assert!(!stat.owned);
    assert_eq!(stat.element.unwrap().revision, 1);
    let stat = store
        .stat(&KEY, None, None, &alice.token.fingerprint(), now)
        .unwrap();
    assert!(stat.owned && stat.exists);
    assert_eq!(stat.revision, 2);

    // deleting the whole dictionary only deletes the own pairs
    let delete = alice.request(Target::AllPairs, 2, PublishMode::Delete);
    assert_eq!(
        store.accept(delete, MAX, now),
        Err(RpcError::Outdated { revision: 2 })
    );
    let delete = alice.request(Target::AllPairs, 3, PublishMode::Delete);
    store.accept(delete, MAX, now).unwrap();
    let entry = store.fetch(&KEY, None, None, now).unwrap();
    assert_eq!(values(entry), vec![(id("c"), b"3".to_vec())]);

    let carol = Owner::new();
    let delete = carol.request(Target::AllPairs, 1, PublishMode::Delete);
    assert_eq!(store.accept(delete, MAX, now), Err(RpcError::Token));
}

#[test]
fn selectors_must_fit_the_type() {
    assert_eq!(
        Target::new(EntryType::Single, id("a")),
        Err(RpcError::Invalid)
    );
    assert_eq!(
        Target::new(EntryType::Array, id("a")),
        Err(RpcError::Unsupported)
    );
    assert_eq!(
        Target::new(EntryType::Dictionary, index(0)),
        Err(RpcError::Unsupported)
    );
    assert_eq!(Target::new(EntryType::Dictionary, id("a")), Ok(pair("a")));
    assert_eq!(Target::new(EntryType::Array, None), Ok(Target::WholeArray));

    let mut store = Store::new(100);
    let owner = Owner::new();
    let now = Instant::now();
    store
        .accept(owner.write(Target::Single, 1, b"x"), MAX, now)
        .unwrap();
    assert_eq!(
        store.fetch(&KEY, None, index(0).as_ref(), now),
        Err(RpcError::Invalid)
    );
}

#[test]
fn authoritative_replicate_ignores_token_and_revision() {
    let owner = Owner::new();
    let squatter = Owner::new();
    let now = Instant::now();
    let mut replica = Store::new(100);
    replica
        .accept(squatter.write(Target::Single, 9, b"old"), MAX, now)
        .unwrap();

    // a lower revision with another token, and a lifetime above the policy
    let mut write = owner.write(Target::Single, 1, b"new");
    write.lifetime = HOUR;
    assert_eq!(
        replica.replicate(&write, Sender::Authoritative, now).taken,
        Some(Units::All)
    );
    let entry = replica.fetch(&KEY, None, None, now).unwrap();
    assert_eq!(entry.elements[0].value, b"new");
    assert_eq!(entry.elements[0].lifetime, HOUR);
    let stat = replica
        .stat(&KEY, None, None, &owner.token.fingerprint(), now)
        .unwrap();
    assert!(stat.owned);
    assert_eq!(stat.revision, 1);
    // the replica is in sync: no re-replication needed right away
    assert!(replica.synced_within(&KEY, Duration::from_secs(1), now));

    // a tombstone takes the root's remaining lifetime
    let later = now + Duration::from_secs(10);
    let mut delete = owner.request(Target::Single, 2, PublishMode::Delete);
    delete.lifetime = HOUR - Duration::from_secs(10);
    replica.replicate(&delete, Sender::Authoritative, later);
    let stat = replica
        .stat(&KEY, None, None, &owner.token.fingerprint(), later)
        .unwrap();
    assert!(!stat.exists);
    assert_eq!(stat.lifetime, HOUR - Duration::from_secs(10));

    // refreshes are replicated as digests
    let refresh = owner.request(Target::Single, 2, PublishMode::Refresh);
    assert_eq!(
        replica.replicate(&refresh, Sender::Authoritative, later),
        MergeOutcome::default()
    );
}

#[test]
fn late_replicates_are_ignored() {
    let owner = Owner::new();
    let now = Instant::now();
    let mut replica = Store::new(100);
    for (target, older) in [
        (Target::Single, owner.write(Target::Single, 1, b"old")),
        (pair("a"), owner.write(pair("a"), 1, b"old")),
        (
            pair("a"),
            owner.request(Target::AllPairs, 1, PublishMode::Delete),
        ),
    ] {
        let newer = owner.write(target, 2, b"new");
        replica.replicate(&newer, Sender::Authoritative, now);
        assert_eq!(
            replica.replicate(&older, Sender::Authoritative, now),
            MergeOutcome::default()
        );
        let entry = replica.fetch(&KEY, None, None, now).unwrap();
        assert_eq!(entry.elements[0].value, b"new");
        replica.remove(&KEY);
    }
}

#[test]
fn authoritative_replicate_of_elements() {
    let alice = Owner::new();
    let bob = Owner::new();
    let now = Instant::now();
    let mut replica = Store::new(100);
    let mut replicate =
        |request: Publication| replica.replicate(&request, Sender::Authoritative, now);

    // a missing tombstone is created with the root's remaining lifetime
    let mut delete = alice.request(pair("a"), 3, PublishMode::Delete);
    delete.lifetime = Duration::from_secs(50);
    assert!(replicate(delete).taken.is_some());
    assert!(replicate(alice.write(pair("b"), 4, b"1")).taken.is_some());
    assert!(replicate(bob.write(pair("c"), 1, b"2")).taken.is_some());
    assert!(
        replicate(alice.request(Target::AllPairs, 5, PublishMode::Delete))
            .taken
            .is_some()
    );

    // an element of an Array needs the rest of the root's Array
    let needed = MergeOutcome {
        needed: Some(Units::All),
        ..MergeOutcome::default()
    };
    assert_eq!(replicate(alice.write(Target::Index(2), 6, b"x")), needed);
    assert_eq!(
        replica.fetch(&KEY, None, None, now).unwrap().entry_type,
        EntryType::Dictionary
    );
}

/// An element of an authoritative Replicate is the change from the preceding revision
/// of the Array: it is taken on that revision only. Otherwise the replica would hold the
/// root's revision without the elements it missed.
#[test]
fn elements_are_replicated_on_the_preceding_revision() {
    let alice = Owner::new();
    let bob = Owner::new();
    let now = Instant::now();
    let later = now + Duration::from_secs(10);
    let mut replica = Store::new(100);
    let replicate = |replica: &mut Store, request: Publication, now| {
        let outcome = replica.replicate(&request, Sender::Authoritative, now);
        let held = replica.fetch(&KEY, None, None, now).ok().map(values);
        (outcome, held)
    };
    let taken = MergeOutcome {
        taken: Some(Units::All),
        ..MergeOutcome::default()
    };
    let needed = MergeOutcome {
        needed: Some(Units::All),
        ..MergeOutcome::default()
    };
    let elements = |elements: &[(u32, &[u8])]| {
        Some(
            elements
                .iter()
                .map(|(i, value)| (index(*i), value.to_vec()))
                .collect::<Vec<_>>(),
        )
    };

    // without the Array, only the first revision is complete
    assert_eq!(
        replicate(&mut replica, alice.write(Target::Index(1), 2, b"b"), now),
        (needed.clone(), None)
    );
    assert_eq!(
        replicate(&mut replica, alice.write(Target::Index(0), 1, b"a"), now),
        (taken.clone(), elements(&[(0, b"a")]))
    );
    assert_eq!(
        replicate(&mut replica, alice.write(Target::Index(1), 2, b"b"), now),
        (taken.clone(), elements(&[(0, b"a"), (1, b"b")]))
    );
    // a missed revision
    assert_eq!(
        replicate(&mut replica, alice.write(Target::Index(3), 4, b"d"), now),
        (needed.clone(), elements(&[(0, b"a"), (1, b"b")]))
    );
    // a late or repeated Replicate changes no element
    assert_eq!(
        replicate(&mut replica, alice.write(Target::Index(0), 1, b"a"), now),
        (MergeOutcome::default(), elements(&[(0, b"a"), (1, b"b")]))
    );
    let mut repeated = alice.write(Target::Index(1), 2, b"b");
    repeated.lifetime = HOUR;
    assert_eq!(
        replicate(&mut replica, repeated, later),
        (MergeOutcome::default(), elements(&[(0, b"a"), (1, b"b")]))
    );
    assert_eq!(
        replica.fetch(&KEY, None, None, later).unwrap().elements[0].lifetime,
        HOUR
    );
    // deletions follow the same rule
    assert_eq!(
        replicate(
            &mut replica,
            alice.request(Target::Index(0), 3, PublishMode::Delete),
            later
        ),
        (taken.clone(), elements(&[(1, b"b")]))
    );
    // an element over the size limit isn't taken
    assert_eq!(
        replicate(
            &mut replica,
            alice.write(Target::Index(3), 4, &[0; 100]),
            later
        ),
        (MergeOutcome::default(), elements(&[(1, b"b")]))
    );
    // another owner's Array lacks everything
    assert_eq!(
        replicate(&mut replica, bob.write(Target::Index(5), 4, b"x"), later),
        (needed, elements(&[(1, b"b")]))
    );
}

#[test]
fn authoritative_replicate_of_pairs() {
    let alice = Owner::new();
    let bob = Owner::new();
    let now = Instant::now();
    let mut replica = Store::new(100);

    let mut delete = alice.request(pair("a"), 3, PublishMode::Delete);
    delete.lifetime = Duration::from_secs(50);
    replica.replicate(&delete, Sender::Authoritative, now);
    let stat = replica
        .stat(
            &KEY,
            None,
            id("a").as_ref(),
            &alice.token.fingerprint(),
            now,
        )
        .unwrap();
    assert_eq!(
        stat.element,
        Some(UnitStat {
            exists: false,
            revision: 3,
            lifetime: Duration::from_secs(50),
        })
    );

    for (owner, id, revision, value) in [(&alice, "b", 4, b"1"), (&bob, "c", 1, b"2")] {
        let write = owner.write(pair(id), revision, value);
        replica.replicate(&write, Sender::Authoritative, now);
    }
    let delete = alice.request(Target::AllPairs, 5, PublishMode::Delete);
    replica.replicate(&delete, Sender::Authoritative, now);
    assert_eq!(
        values(replica.fetch(&KEY, None, None, now).unwrap()),
        vec![(id("c"), b"2".to_vec())]
    );
}

/// The digest of `entry`: its units without values.
fn digest_of(entry: SyncEntry) -> SyncEntry {
    fn unit<V>(unit: SyncUnit<V>) -> SyncUnit<V> {
        let exists = match &unit.content {
            Content::Value(value) => value.is_some(),
            Content::Digest { exists } => *exists,
        };
        SyncUnit {
            content: Content::Digest { exists },
            ..unit
        }
    }
    match entry {
        SyncEntry::Single(u) => SyncEntry::Single(unit(u)),
        SyncEntry::Array(u) => SyncEntry::Array(unit(u)),
        SyncEntry::Dictionary(pairs) => {
            SyncEntry::Dictionary(pairs.into_iter().map(|(id, u)| (id, unit(u))).collect())
        }
    }
}

/// The unit of a Single entry.
fn single(entry: SyncEntry) -> SyncUnit<Vec<u8>> {
    match entry {
        SyncEntry::Single(unit) => unit,
        other => panic!("not a Single entry: {other:?}"),
    }
}

#[test]
fn merge_by_revision() {
    let owner = Owner::new();
    let now = Instant::now();
    let mut root = Store::new(100);
    let mut replica = Store::new(100);
    root.accept(owner.write(Target::Single, 1, b"a"), MAX, now)
        .unwrap();

    // a digest of an unknown entry asks for the value
    let digest = digest_of(root.sync_entry(&KEY, &Units::All, now).unwrap());
    assert!(matches!(
        single(digest.clone()).content,
        Content::Digest { exists: true }
    ));
    assert_eq!(
        replica.merge(KEY, digest.clone(), Sender::Peer, now).needed,
        Some(Units::All)
    );
    assert!(replica.is_empty());

    let full = root.sync_entry(&KEY, &Units::All, now).unwrap();
    let outcome = replica.merge(KEY, full.clone(), Sender::Peer, now);
    assert_eq!(outcome.needed, None);
    assert_eq!(outcome.taken, Some(Units::All));
    assert_eq!(
        values(replica.fetch(&KEY, None, None, now).unwrap()),
        vec![(None, b"a".to_vec())]
    );
    // the current revision: nothing needed or taken
    assert_eq!(
        replica.merge(KEY, digest, Sender::Peer, now),
        MergeOutcome::default()
    );

    // a newer revision is needed and taken
    root.accept(owner.write(Target::Single, 2, b"b"), MAX, now)
        .unwrap();
    let newer = digest_of(root.sync_entry(&KEY, &Units::All, now).unwrap());
    assert_eq!(
        replica.merge(KEY, newer, Sender::Peer, now).needed,
        Some(Units::All)
    );
    let newer = root.sync_entry(&KEY, &Units::All, now).unwrap();
    replica.merge(KEY, newer, Sender::Peer, now);
    assert_eq!(
        values(replica.fetch(&KEY, None, None, now).unwrap()),
        vec![(None, b"b".to_vec())]
    );

    // an older revision is ignored, and its sender told
    assert_eq!(
        replica.merge(KEY, full, Sender::Peer, now),
        MergeOutcome {
            outdated: Some(Units::All),
            ..MergeOutcome::default()
        }
    );
    assert_eq!(
        values(replica.fetch(&KEY, None, None, now).unwrap()),
        vec![(None, b"b".to_vec())]
    );
}

#[test]
fn peers_never_extend_lifetimes_or_change_owners() {
    let owner = Owner::new();
    let squatter = Owner::new();
    let now = Instant::now();
    let mut root = Store::new(100);
    let mut replica = Store::new(100);
    root.accept(owner.write(Target::Single, 1, b"a"), MAX, now)
        .unwrap();
    let unit = single(root.sync_entry(&KEY, &Units::All, now).unwrap());
    replica.merge(KEY, SyncEntry::Single(unit.clone()), Sender::Peer, now);

    // same revision with a longer lifetime
    let longer = SyncEntry::Single(SyncUnit {
        remaining: HOUR,
        ..unit.clone()
    });
    replica.merge(KEY, longer.clone(), Sender::Peer, now);
    let lifetime = |store: &Store| store.fetch(&KEY, None, None, now).unwrap().elements[0].lifetime;
    assert_eq!(lifetime(&replica), Duration::from_secs(100));

    // another owner with a higher revision
    let foreign = SyncEntry::Single(SyncUnit {
        token: squatter.token,
        revision: 9,
        content: Content::Value(Some(b"x".to_vec())),
        ..unit
    });
    replica.merge(KEY, foreign.clone(), Sender::Peer, now);
    assert_eq!(
        values(replica.fetch(&KEY, None, None, now).unwrap()),
        vec![(None, b"a".to_vec())]
    );
    // another type
    replica.merge(
        KEY,
        SyncEntry::Dictionary(BTreeMap::new()),
        Sender::Peer,
        now,
    );
    assert_eq!(
        replica.fetch(&KEY, None, None, now).unwrap().entry_type,
        EntryType::Single
    );

    // an authoritative sender prevails
    replica.merge(KEY, longer, Sender::Authoritative, now);
    assert_eq!(lifetime(&replica), HOUR);
    replica.merge(KEY, foreign, Sender::Authoritative, now);
    assert_eq!(
        values(replica.fetch(&KEY, None, None, now).unwrap()),
        vec![(None, b"x".to_vec())]
    );
}

#[test]
fn authoritative_digest_of_another_type_keeps_the_entry_until_its_values() {
    let owner = Owner::new();
    let now = Instant::now();
    let mut root = Store::new(100);
    let mut replica = Store::new(100);
    replica
        .accept(owner.write(Target::Single, 1, b"old"), MAX, now)
        .unwrap();
    root.accept(owner.write(pair("a"), 1, b"new"), MAX, now)
        .unwrap();

    let full = root.sync_entry(&KEY, &Units::All, now).unwrap();
    let outcome = replica.merge(KEY, digest_of(full.clone()), Sender::Authoritative, now);
    assert_eq!(
        outcome.needed,
        Some(Units::Pairs(BTreeSet::from(["a".to_string()])))
    );
    assert_eq!(
        values(replica.fetch(&KEY, None, None, now).unwrap()),
        vec![(None, b"old".to_vec())]
    );

    replica.merge(KEY, full, Sender::Authoritative, now);
    assert_eq!(
        values(replica.fetch(&KEY, None, None, now).unwrap()),
        vec![(id("a"), b"new".to_vec())]
    );
}

#[test]
fn replicates_of_peers_are_merged() {
    let owner = Owner::new();
    let now = Instant::now();
    let mut replica = Store::new(100);
    let write = owner.write(Target::Single, 1, b"a");
    assert_eq!(
        replica.replicate(&write, Sender::Peer, now).taken,
        Some(Units::All)
    );

    // a repeated update doesn't extend the lifetime at a peer
    let repeated = Publication {
        lifetime: HOUR,
        ..owner.write(Target::Single, 1, b"a")
    };
    assert_eq!(
        replica.replicate(&repeated, Sender::Peer, now),
        MergeOutcome::default()
    );
    let lifetime = replica.fetch(&KEY, None, None, now).unwrap().elements[0].lifetime;
    assert_eq!(lifetime, Duration::from_secs(100));

    // an element of an Array is only part of its unit
    let element = owner.write(Target::Index(0), 2, b"x");
    assert_eq!(
        replica.replicate(&element, Sender::Peer, now),
        MergeOutcome::default()
    );
}

#[test]
fn dictionaries_merge_per_pair() {
    let alice = Owner::new();
    let now = Instant::now();
    let mut root = Store::new(100);
    let mut replica = Store::new(100);
    root.accept(alice.write(pair("a"), 1, b"1"), MAX, now)
        .unwrap();
    root.accept(alice.write(pair("b"), 2, b"2"), MAX, now)
        .unwrap();
    let full = root.sync_entry(&KEY, &Units::All, now).unwrap();
    replica.merge(KEY, full, Sender::Peer, now);

    root.accept(alice.write(pair("b"), 3, b"3"), MAX, now)
        .unwrap();
    let digest = digest_of(root.sync_entry(&KEY, &Units::All, now).unwrap());
    let needed = replica
        .merge(KEY, digest, Sender::Peer, now)
        .needed
        .unwrap();
    assert_eq!(needed, Units::Pairs(BTreeSet::from(["b".to_string()])));

    let full = root.sync_entry(&KEY, &needed, now).unwrap();
    let SyncEntry::Dictionary(pairs) = &full else {
        panic!("not a Dictionary: {full:?}");
    };
    assert_eq!(pairs.len(), 1);
    assert_eq!(replica.merge(KEY, full, Sender::Peer, now).needed, None);
    assert_eq!(
        values(replica.fetch(&KEY, None, None, now).unwrap()),
        vec![(id("a"), b"1".to_vec()), (id("b"), b"3".to_vec())]
    );
}

#[test]
fn syncs_suppress_re_replication() {
    let owner = Owner::new();
    let now = Instant::now();
    let mut store = Store::new(100);
    store
        .accept(owner.write(Target::Single, 1, b"a"), MAX, now)
        .unwrap();
    let interval = Duration::from_secs(10);
    assert!(!store.synced_within(&KEY, interval, now));
    store.mark_synced(&KEY, now);
    assert!(store.synced_within(&KEY, interval, now + Duration::from_secs(9)));
    assert!(!store.synced_within(&KEY, interval, now + Duration::from_secs(10)));
    // a new revision needs a sync
    store
        .accept(owner.write(Target::Single, 2, b"b"), MAX, now)
        .unwrap();
    assert!(!store.synced_within(&KEY, interval, now));
}
