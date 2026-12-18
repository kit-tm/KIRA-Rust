use std::{
    collections::{
        HashMap,
        HashSet,
    },
    marker::PhantomData,
    net::Ipv6Addr,
    num::{
        NonZeroU32,
        NonZeroU64,
        NonZeroUsize,
    },
    ops::Deref,
    time::Duration,
};

use derive_more::derive::{
    Display,
    Error,
};
use tracing::{
    Level,
    instrument,
};

use crate::{
    domain::{
        Contact,
        ContactState,
        Link,
        NodeId,
        Nonce,
        NotVia,
        NotViaState,
        NotViaStateList,
        PathId,
        ProtocolMessage,
        ProtocolMessageKind,
        RoutingTable,
        SourceRoute,
        Timestamp,
        ULNState,
        ULNTable,
        UnderlayNeighborId,
        UnderlayNeighborUpdate,
        VicinityGraph,
        protocol_event::DroppedPacket,
        protocol_message::{
            CommonHeader,
            ErrorData,
            FindNodeReqData,
            ReqRspMessage,
            WireFormatMessage,
        },
    },
    use_cases::{
        ContactEvent,
        EventHandler,
        ReactiveUseCaseState,
        TimerId,
        UseCase,
        UseCaseContext,
        UseCaseEvent,
        UseCaseRuntime,
        VicinityEvent,
    },
    utils::{
        ExponentialBackoff,
        InflightReqMap,
        errors::InsertionError,
        rediscovery_timeout_interval::RediscoveryTimeoutInterval,
    },
};

const REDISCOVERY_WAITTIME_RATELIMIT: Duration = Duration::from_millis(100);
/// Minimum interval between two notifications of the same node about the same obsolete path.
const DROPPED_PACKET_NOTIFICATION_INTERVAL: Duration = Duration::from_secs(1);

const REDISCOVERY_WAITTIME_ULN: Duration = Duration::from_millis(100);
const REDISCOVERY_WAITTIME_CLOSEST_NEIGHBORS: Duration = Duration::from_millis(500);
const REDISCOVERY_WAITTIME_CONTACT_WITH_ULN: Duration = Duration::from_millis(1000);
const REDISCOVERY_WAITTIME_OTHER: Duration = Duration::from_millis(2000);
/// Wait time for the contact rediscovered first of a bucket without valid contacts.
///
/// Its subtree is unreachable until a contact is valid again. The other invalidated contacts
/// keep their wait time: the new path into the subtree usually repairs them meanwhile.
const REDISCOVERY_WAITTIME_UNREACHABLE_BUCKET: Duration = Duration::from_millis(100);
const REDISCOVERY_TIMEOUT_MAX: Duration = Duration::from_millis(250);
const VICINITY_ALTERNATIVE_TIMEOUT: Duration = Duration::from_millis(100);

/// Configuration for use case [FailureHandling].
///
/// From the draft: The actual rediscovery messages are sent after different
/// randomly chosen waiting times from an interval [0.5tp, 1.5tp]. The mean
/// value t_p is set as follows: for invalidated ULNs 100ms, affected ID-wise
/// near contacts (in the deepest buckets) 500ms, for contacts affected by the
/// failure of a link to a ULN 1s and for all other affected contacts 2s.
///
/// Defaults:
///
/// - Number of Bits grouped for calculation of closeness for overlay neighbors: 1 Bit.
/// - Interval used for calculation of random timeout: `[0.5 t, 1.5 t]`,
///   t = 100ms (direct underlay neighbor)
///   t = 500ms (closest id-wise overlay neighbors),
///   t = 1s (contact affected by ULN failure),
///   t = 2s (all other contacts).
/// - Max retries for exponential backoff: 5.
/// - Time to wait for the validation of a fast vicinity alternative before the rediscovery
///   starts: 100ms.
#[derive(Debug)]
pub struct FailureHandlingConfig {
    /// Number of contacts to try for rediscovery (normally same as bucket size)
    pub number_via_contacts: NonZeroUsize,
    /// Interval used to generate random timeout durations based on distance to failing contact
    /// for exponential backoff.
    pub backoff_timeout_interval: RediscoveryTimeoutInterval,
    /// Number of times the rediscovery sends `FindNodeReq`s for a single failed contact.
    pub max_retry_rounds: NonZeroU32,
    /// Number of parallel rediscoveries
    pub rediscovery_parallelism: NonZeroUsize,
    /// Minimum time to wait for the validation of a fast vicinity alternative
    /// (proposed path via the vicinity graph) before the rediscovery starts.
    pub vicinity_alternative_timeout: Duration,
}

impl Default for FailureHandlingConfig {
    fn default() -> Self {
        Self {
            number_via_contacts: NonZeroUsize::new(20).unwrap(),
            backoff_timeout_interval: RediscoveryTimeoutInterval::default(),
            max_retry_rounds: NonZeroU32::new(5).unwrap(),
            rediscovery_parallelism: NonZeroUsize::new(2).unwrap(),
            vicinity_alternative_timeout: VICINITY_ALTERNATIVE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Eq, Display, PartialEq)]
#[display("NotViaStateList {notviastate_list:#?} backoff: {backoff}")]
pub struct RediscoveryState {
    notviastate_list: NotViaStateList, // any broken links within the active path
    rev_via_contact_list: Vec<NodeId>, // a list of NodeIds for contact (stored reversed so that we can pop)
    pub backoff: ExponentialBackoff,
}

impl RediscoveryState {
    pub fn new(
        notviastate_list: NotViaStateList,
        via_contact_list: Vec<NodeId>,
        max_retries: u32,
        start_duration: Duration,
    ) -> Self {
        Self {
            notviastate_list,
            rev_via_contact_list: via_contact_list.into_iter().rev().collect(),
            backoff: ExponentialBackoff::new_random(2, max_retries, start_duration),
        }
    }

    // adds a notvia link to the list
    pub fn add_notvia(&mut self, not_via: NotVia) -> bool {
        self.notviastate_list.nvs_list.insert(not_via.into())
    }

    pub fn get_notviastate_list(&self) -> &NotViaStateList {
        &self.notviastate_list
    }

    // returns the via contact list in correct order (first element is next contact to try)
    pub fn get_via_contact_list(&self) -> Vec<NodeId> {
        self.rev_via_contact_list.iter().rev().cloned().collect()
    }

    // returns the via contact in XOR sorted order
    pub fn get_next_via_contact_id(&mut self) -> Option<NodeId> {
        self.rev_via_contact_list.pop()
    }

    // drops the "first" len elements (equivalent to calling len times pop())
    pub fn drop_from_next_via_contact_id(&mut self, len: usize) {
        if len <= self.rev_via_contact_list.len() {
            self.rev_via_contact_list
                .truncate(self.rev_via_contact_list.len() - len);
        }
    }

    pub fn set_via_contact_list(&mut self, via_contact_list: Vec<NodeId>) {
        assert!(self.rev_via_contact_list.is_empty());
        self.rev_via_contact_list = via_contact_list.into_iter().rev().collect();
    }
}

/// Use case which handles every type of node failure or link failure.
///
/// ## Tasks
///
/// - Listens to [UnderlayNeighborUpdate]s and invalidates all affected contacts in the routing table.
/// - Proposes fast vicinity alternatives for invalidated contacts:
///   a path via the vicinity graph that avoids the failed links becomes the proposed path,
///   which path probing validates. A successful validation sets the contact valid again,
///   so the rediscovery, which is postponed until then, is skipped.
/// - Doesn't rediscover contacts that have lost all their links (their failed links are at
///   least as many as their degree, see [Contact::has_lost_all_links]), and stops their
///   rediscovery once further failures show this: they stay invalid until the node is heard
///   of again.
#[derive(Debug)]
pub struct FailureHandling<C, const BUCKET_SIZE: usize> {
    _pd: PhantomData<C>,
    state: ReactiveUseCaseState,
    config: FailureHandlingConfig,
    inflight_rediscoveries: InflightReqMap,
    scheduled_rediscoveries: HashMap<TimerId, NodeId>,
    rate_limit_rediscoveries: HashMap<TimerId, NodeId>,
    /// Contacts with a proposed vicinity alternative and their postponed rediscovery timer
    pending_vicinity_alternatives: HashMap<NodeId, TimerId>,
    /// Last notification about a dropped packet per encapsulator and PathIP
    dropped_packet_notifications: HashMap<(NodeId, Ipv6Addr), Timestamp>,
}

impl<C, const BUCKET_SIZE: usize> FailureHandling<C, BUCKET_SIZE> {
    pub fn new(config: FailureHandlingConfig) -> Self {
        Self {
            _pd: Default::default(),
            state: ReactiveUseCaseState::Idle,
            config,
            inflight_rediscoveries: InflightReqMap::default(),
            scheduled_rediscoveries: HashMap::new(),
            rate_limit_rediscoveries: HashMap::new(),
            pending_vicinity_alternatives: HashMap::new(),
            dropped_packet_notifications: HashMap::new(),
        }
    }
}

impl<C, const BUCKET_SIZE: usize> FailureHandling<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    C::VicinityGraph: VicinityGraph,
{
    // returns the default rediscovery wait times according to different contacts types
    fn get_rediscovery_wait_time(&self, context: &C, contact: &Contact) -> Duration {
        match contact {
            contact if contact.is_uln() => REDISCOVERY_WAITTIME_ULN,
            contact if Self::is_first_of_unreachable_bucket(context, contact) => {
                REDISCOVERY_WAITTIME_UNREACHABLE_BUCKET
            }
            contact if context.routing_table().is_close_contact(contact.id()) => {
                REDISCOVERY_WAITTIME_CLOSEST_NEIGHBORS
            }
            contact if contact.has_broken_first_hop() => REDISCOVERY_WAITTIME_CONTACT_WITH_ULN,
            _ => REDISCOVERY_WAITTIME_OTHER,
        }
    }

    /// Returns if the bucket of the contact has no valid contact and the contact has the
    /// shortest path of its contacts (ties broken by the smaller NodeId), so that exactly one
    /// of them is rediscovered quickly.
    fn is_first_of_unreachable_bucket(context: &C, contact: &Contact) -> bool {
        let rt = context.routing_table();
        let bucket = rt.bucket(contact.id());
        if bucket.iter().any(|other| other.is_valid()) {
            return false;
        }
        let key = |c: &Contact| (c.path().map_or(usize::MAX, |path| path.size()), *c.id());
        bucket
            .iter()
            .filter(|other| other.path().is_some())
            .min_by_key(|other| key(other))
            .is_some_and(|first| first.id() == contact.id())
    }

    // this should be called only from immediate error msgs, because the NotVia is using the current time
    fn invalidate_contacts_containing_link(&self, context: &C, failedlink: &Link) {
        for mut contact in context.routing_table_mut().iter_mut() {
            if contact.path().is_some() && contact.path().unwrap().contains_link(failedlink) {
                contact.set_invalid(NotViaStateList::from(NotViaState::new(
                    failedlink.clone(),
                    Timestamp::now(),
                )));

                log::trace!(target: "failure_handling", "Invalidated {} whose path contains {}", contact.id(), failedlink);
            }
        }
    }

    /// extracts the next [no_of_via_contacts] eligible via contacts from the Rediscovery state of the given [contact_id]
    /// returns None if contact is not in the expected Resdicovery state or the via contact list is empty or no usable via contact found
    fn extract_eligible_via_contacts(
        &mut self,
        context: &C,
        contact_id: &NodeId,
        no_of_via_contacts: usize,
    ) -> Option<Vec<NodeId>> {
        // extract the next via contacts
        // find next useful via contact from the list
        let mut next_via_contact_ids: Vec<NodeId> = Vec::new();
        let mut processed_via_contacts: usize = 0;
        // get contact for rediscovery state
        // if contact does not exist anymore then terminate Rediscovery
        // if contact state is still rediscovering get next via contacts to try
        if let ContactState::Rediscovering(rds) =
            context.routing_table().contact(contact_id)?.state()
        {
            // contact is still in rediscovering
            // get next via contacts from list that exists and is valid (note that this is then removed from the list in rds)
            let via_contact_list = rds.get_via_contact_list();
            let via_contact_list_iter = via_contact_list.iter().enumerate();
            for (idx, next_via_contact_id) in via_contact_list_iter {
                processed_via_contacts = idx + 1;
                if context
                    .routing_table()
                    .contains_with(next_via_contact_id, |c| c.is_valid())
                {
                    next_via_contact_ids.push(*next_via_contact_id);
                }
                if next_via_contact_ids.len() == no_of_via_contacts {
                    break;
                }
            }
        } else {
            // contact exists but is not in rediscovery state anymore, so simply ignore this timeout or message
            return None;
        }
        // now we need to delete the processed entries from the via contact list in a separate pass
        // due to mutable borrow
        if processed_via_contacts > 0
            && let ContactState::Rediscovering(rds_mut) = context
                .routing_table_mut()
                .contact_mut(contact_id)
                .unwrap() // is safe heredue to code above
                .state_mut()
        {
            rds_mut.drop_from_next_via_contact_id(processed_via_contacts);
        }

        if !next_via_contact_ids.is_empty() {
            return Some(next_via_contact_ids);
        }

        None
    }

    /// Stops the rediscovery of a contact that has lost all its links meanwhile, e.g., due to
    /// reported failures of further links: it stays invalid (see
    /// [Contact::has_lost_all_links]).
    ///
    /// Returns if the rediscovery was stopped. Its pending timers find the contact not
    /// rediscovering anymore and are ignored.
    fn stop_rediscovery_if_isolated(&mut self, context: &C, contact_id: &NodeId) -> bool {
        {
            let mut rt = context.routing_table_mut();
            let Some(mut contact) = rt.contact_mut(contact_id) else {
                return false;
            };
            let ContactState::Rediscovering(rds) = contact.state() else {
                return false;
            };
            if !contact.has_lost_all_links() {
                return false;
            }
            let notviastate_list = rds.get_notviastate_list().clone();
            contact.set_state(ContactState::Invalid(notviastate_list));
            tracing::debug!(
                target: "failure_handling",
                node = %contact_id,
                degree = ?contact.degree(),
                "stopped rediscovery: contact has lost all its links"
            );
        }
        self.inflight_rediscoveries.remove_by_id(contact_id);
        self.pending_vicinity_alternatives.remove(contact_id);
        true
    }

    fn send_rediscovery_for_contact(&mut self, context: &C, contact_id: &NodeId) {
        if self.stop_rediscovery_if_isolated(context, contact_id) {
            return;
        }
        // extracts up to (usually) two via contacts from the Rediscovery State
        let Some(closest_via_contacts) = self.extract_eligible_via_contacts(
            context,
            contact_id,
            self.config.rediscovery_parallelism.get(),
        ) else {
            // if we have no via contacts for whatever reason, we cannot send anything
            // however, we start a timer to not get stuck forever in Rediscovering state
            // the timer will trigger a call to handle_rediscovery_failure() that will
            // start several rounds of retries with exponential backoff. Maybe we are lucky
            // and other usable contacts recover meanwhile
            let new_timer_id = context.runtime().register_timer(REDISCOVERY_TIMEOUT_MAX);
            self.rate_limit_rediscoveries
                .insert(new_timer_id, *contact_id);

            return;
        };

        // extract notviastate list from contact state
        let notviastate_list = match context.routing_table().contact(contact_id).unwrap().state() {
            ContactState::Rediscovering(rds) => rds.get_notviastate_list().clone(),
            _ => NotViaStateList::default(),
        };

        // send two rediscovery requests in parallel
        for via_contact_id in closest_via_contacts.iter() {
            // Add rediscovery state before sending find node in case of error
            let nonce = {
                let mut nonce = Nonce::random();
                let mut timer_id = context
                    .runtime()
                    .register_request_timer(REDISCOVERY_TIMEOUT_MAX);

                // TODO this should use the state in the Rediscovering state
                while let Err(e) =
                    self.inflight_rediscoveries
                        .insert((*contact_id, timer_id, nonce))
                {
                    match e {
                        InsertionError::DuplicateNonce => nonce = Nonce::random(),
                        InsertionError::DuplicateTimer => {
                            log::warn!(target: "failure_handling", "runtime emitted duplicate timer id {} [{:?}]", timer_id, self.inflight_rediscoveries);
                            timer_id = context
                                .runtime()
                                .register_request_timer(REDISCOVERY_TIMEOUT_MAX);
                        }
                    }
                }

                log::trace!(target: "failure_handling", "Created rediscovery entry for {} [timeout: {:#?}, nonce: {}]", contact_id, REDISCOVERY_TIMEOUT_MAX, nonce);

                nonce
            };

            let rtable = context.routing_table();
            let via_contact = rtable
                .contact(via_contact_id)
                .expect("Contact should still be present in Routingtable");

            // send a findNodeReq for rediscovery to the via contact with target of the contact to be rediscovered
            let mut find_node_request = ReqRspMessage {
                common_header: CommonHeader::new(
                    ProtocolMessageKind::FindNodeReq,
                    *context.root_id(),
                    *contact_id,
                    Some(nonce),
                    *context.uln_table().state_seq_nr(),
                    context.uln_table().size(),
                ),
                data: FindNodeReqData {
                    neighborhood: NonZeroU64::new(BUCKET_SIZE as u64).unwrap(),
                },
                not_via: From::from(notviastate_list.clone()),
                source_route: SourceRoute::new(
                    *context.root_id(),
                    via_contact.path().unwrap().clone(),
                ),
            };
            find_node_request.set_exact();

            // send FindNodeReq message
            context.runtime().send_message(
                find_node_request,
                context.uln_table().deref(),
                context.root_id(),
            );

            log::trace!(target: "failure_handling", "Sent rediscovery find node for {} to {}", contact_id, via_contact.id());
        }
    }

    // schedule rediscovery for contact
    fn schedule_rediscovery(
        &mut self,
        context: &C,
        contact: &Contact,
        wait_time: Duration,
    ) -> TimerId {
        let timer_id = context.runtime().register_timer(wait_time);
        self.scheduled_rediscoveries.insert(timer_id, *contact.id());
        timer_id
    }

    /// Fast vicinity alternative: proposes a path to the contact via the
    /// vicinity graph that avoids the failed links of the contact.
    /// The vicinity graph is typically quite up-to-date due to the
    ///  synchronization of the 2-hop neighbors using the ULNHellos and sequence numbers.
    ///
    /// Path probing validates the proposed path, which sets the contact valid again.
    ///
    /// Returns whether the alternative became the proposed path of the contact.
    fn propose_vicinity_alternative(
        &self,
        context: &C,
        contact: &Contact,
        notviastatelist: &NotViaStateList,
    ) -> bool {
        let failed_links: HashSet<Link> = notviastatelist
            .nvs_list
            .iter()
            .map(|nvs| nvs.link.clone())
            .collect();
        let Some(mut alternative) = context
            .vicinity_graph()
            .vicinity_alternative_to(*contact.id(), &failed_links)
        else {
            return false;
        };
        // a direct path is no alternative (underlay neighbors aren't probed directly),
        // and the first hop must be a current underlay neighbor
        if alternative.size() < 2
            || contact
                .path()
                .is_some_and(|path| path.is_same_path_as(&alternative))
            || !context.uln_table().contains_key(alternative.first())
        {
            return false;
        }
        alternative.set_notvalidated();

        let mut rt = context.routing_table_mut();
        let Some(mut contact) = rt.contact_mut(contact.id()) else {
            return false;
        };
        // a proposed path via a failed link is useless and would prevent proposing the alternative
        if contact
            .proposed_path()
            .is_some_and(|path| failed_links.iter().any(|link| path.contains_link(link)))
        {
            contact.clear_proposed_path();
        }
        let proposed = contact.assess_path_candidate_and_update(&alternative)
            && contact
                .proposed_path()
                .is_some_and(|path| path.is_same_path_as(&alternative));
        if proposed {
            tracing::debug!(
                target: "failure_handling",
                node = %contact.id(),
                path = %alternative,
                "proposed fast vicinity alternative"
            );
        }
        proposed
    }

    /// Starts the rediscovery of the contact right away if it is postponed
    /// for a fast vicinity alternative.
    fn start_postponed_rediscovery(&mut self, context: &C, contact_id: &NodeId) {
        let Some(timer_id) = self.pending_vicinity_alternatives.remove(contact_id) else {
            return;
        };
        if self.scheduled_rediscoveries.remove(&timer_id).is_some() {
            context.runtime().remove_timer(timer_id);
            log::trace!(target: "failure_handling", "Vicinity alternative of {contact_id} failed, starting rediscovery");
            self.send_rediscovery_for_contact(context, contact_id);
        }
    }

    /// Sends UpdateRouteReq to own closest overlay neighbors,
    /// initializes RediscoveryState and sends first FindNodeReq
    fn start_rediscovery(
        &mut self,
        context: &C,
        contact: Contact,
    ) -> Result<(), FailureHandlingError> {
        let ContactState::Invalid(notviastatelist) = contact.state() else {
            log::error!(target: "failure_handling:", "start_rediscovery called but contact state is not invalid");
            return Err(FailureHandlingError::WrongContactState);
        };

        // a node without links can't be rediscovered: once a link is repaired, the node
        // announces itself and gets valid again
        if contact.has_lost_all_links() {
            tracing::debug!(
                target: "failure_handling",
                node = %contact.id(),
                degree = ?contact.degree(),
                "no rediscovery: contact has lost all its links"
            );
            return Ok(());
        }

        // the bad news about a failed direct link to a ULN (Unreachable with NotVia) is sent by
        // HandleContactUpdate, aggregated with other updates after the urgent hold time

        // in isolation or drastic failure scenarios it may be the case that no via contacts can be found
        let closest_via_contacts = context
            .routing_table()
            .closest(contact.id(), self.config.number_via_contacts.get());

        let initial_wait_time = self.get_rediscovery_wait_time(context, &contact);
        // if the alternative is validated in time, the contact gets valid and no rediscovery is necessary
        let has_vicinity_alternative =
            self.propose_vicinity_alternative(context, &contact, notviastatelist);
        let first_wait_time = if has_vicinity_alternative {
            initial_wait_time.max(self.config.vicinity_alternative_timeout)
        } else {
            initial_wait_time
        };
        // contact state changes to Rediscovering
        context
            .routing_table_mut()
            .contact_mut(contact.id())
            .expect("contact should still be present in RT")
            .start_rediscovering(
                notviastatelist.clone(),
                closest_via_contacts.iter().map(|(_, x)| *x.id()).collect(),
                self.config.max_retry_rounds.get(),
                initial_wait_time,
            );

        let timer_id = self.schedule_rediscovery(context, &contact, first_wait_time);
        if has_vicinity_alternative {
            self.pending_vicinity_alternatives
                .insert(*contact.id(), timer_id);
        }

        Ok(())
    }

    /// This method is typically called either by an error message or a timeout for the corresponding request
    /// If the exponential backoff has not reached max retries yet a new find node will be sent
    /// (or a new round of rediscoveries will be scheduled), otherwise the contact gets removed.
    fn handle_rediscovery_failure(
        &mut self,
        context: &C,
        msg_id: Option<Nonce>,
        timer_id: Option<TimerId>,
    ) -> Result<(), FailureHandlingError> {
        // we remove the entry from inflight requests
        let node_id = match (msg_id, timer_id) {
            (None, None) => panic!(
                "internal error: handle_rediscovery_failure must be called either with message msg_id or timer timeout"
            ),
            (Some(msg_id), None) | (Some(msg_id), Some(_)) => {
                if self.inflight_rediscoveries.nonce_exists(&msg_id) {
                    let node_id = self.inflight_rediscoveries.remove_by_nonce(msg_id).expect("internal error: handle_rediscovery_failure: inflight rediscoveries entry should be present").0;
                    // in case the error message came back immediately, we limit the rate of the rediscoveries
                    let new_timer_id = context
                        .runtime()
                        .register_timer(REDISCOVERY_WAITTIME_RATELIMIT);
                    self.rate_limit_rediscoveries.insert(new_timer_id, node_id);
                    return Ok(());
                } else {
                    // unknown msg_id for us, just return
                    return Ok(());
                }
            }
            (None, Some(timer_id)) => {
                if self.inflight_rediscoveries.timer_exists(&timer_id) {
                    self.inflight_rediscoveries.remove_by_timer(&timer_id).expect("internal error: handle_rediscovery_failure: inflight rediscoveries entry should be present").0
                } else if self.rate_limit_rediscoveries.contains_key(&timer_id) {
                    let node_id= self.rate_limit_rediscoveries.remove(&timer_id).expect("internal error: handle_rediscovery_failure: rate limit entry should be present");
                    log::debug!(target: "failure_handling", "Rediscovery of {node_id} failed. Rate limit was enforced.");
                    node_id
                } else {
                    // unknown timer for us, just return
                    return Ok(());
                }
            }
        };

        // it may be the case that the node has been removed from the routing table
        if !context.routing_table().contains(&node_id) {
            return Ok(());
        }
        if self.stop_rediscovery_if_isolated(context, &node_id) {
            return Ok(());
        }

        let next_via_contact_id: Option<NodeId>;
        // find next useful via contact from the list
        // we only need to send one more out since this is the reaction to a previous rediscovery
        // extracts up to (usually) two via contacts from the Rediscovery State
        match self.extract_eligible_via_contacts(context, &node_id, 1) {
            Some(mut closest_via_contacts) => {
                next_via_contact_id = closest_via_contacts.pop();
            }
            None => {
                // nothing more to probe or contact in wrong state etc.
                // refill via contact list for another round
                // note that this list may be actually empty
                let new_via_contact_list = context
                    .routing_table()
                    .closest(&node_id, self.config.number_via_contacts.get())
                    .iter()
                    .map(|(_, x)| *x.id())
                    .collect();

                let schedule_next_round_duration: Option<Duration>;
                if let Some(mut contact) = context.routing_table_mut().contact_mut(&node_id)
                    && let ContactState::Rediscovering(rds) = contact.state_mut()
                {
                    // no usable contact found, probably try another round

                    // if there is another rediscovery msg inflight we do nothing and
                    // just return as the next msg or timeout will define the fate of the next round
                    // we need to check this before increasing the backoff counter
                    if self.inflight_rediscoveries.exists(&node_id)
                        || self
                            .rate_limit_rediscoveries
                            .values()
                            .find(|x| *x == &node_id)
                            .is_some()
                    {
                        return Ok(());
                    }

                    schedule_next_round_duration = rds.backoff.next();
                    if schedule_next_round_duration.is_some() {
                        // in case this is the last inflight rediscovery msg, refill and reschedule
                        // refill not via contacts
                        rds.set_via_contact_list(new_via_contact_list);
                        // scheduling a new round will be done after the outer if block
                    } else {
                        // retry counter reached maximum value
                        // set contact state to dead if there is no other rediscovery in flight
                        if !self.inflight_rediscoveries.exists(&node_id) {
                            log::debug!(target: "failure_handling", "Rediscovery of {node_id} failed. Setting its state to: Dead");
                            contact.set_state(ContactState::Dead);
                        }
                        return Ok(());
                    }
                } else {
                    // contact not in state rediscovering, nothing to do here
                    return Ok(());
                };

                // schedule_next_round_duration will only be set in case the round was finished
                if schedule_next_round_duration.is_some()
                    && let Some(contact) = context.routing_table_mut().contact(&node_id)
                {
                    log::debug!(target: "failure_handling", "Rediscovery of {node_id} finished round. Waiting for {:?} to start next round", schedule_next_round_duration.unwrap());
                    self.schedule_rediscovery(
                        context,
                        contact,
                        schedule_next_round_duration.unwrap(),
                    );
                    return Ok(());
                }

                if let Some(mut next_via_contact_vec) =
                    self.extract_eligible_via_contacts(context, &node_id, 1)
                {
                    next_via_contact_id = next_via_contact_vec.pop();
                } else {
                    return Ok(());
                }
            }
        }

        // if there is no usable next via contact, we'll stop
        if next_via_contact_id.is_none() {
            return Ok(());
        }
        // now that we are sure that the id exists, reuse name as value
        let next_via_contact_id = next_via_contact_id.unwrap();

        // Start new find node

        // set timer for timeout
        let timer_id = context
            .runtime()
            .register_request_timer(REDISCOVERY_TIMEOUT_MAX);

        let msg_id = {
            let mut msg_id = Nonce::random();

            while let Err(e) = self
                .inflight_rediscoveries
                .insert((node_id, timer_id, msg_id))
            {
                match e {
                    InsertionError::DuplicateTimer => {
                        log::warn!(target: "failure_handling", "runtime emitted duplicate timer id {} [{:#?}]", timer_id, self.inflight_rediscoveries);
                        self.state = ReactiveUseCaseState::Error;
                        return Err(FailureHandlingError::DuplicateTimerId);
                    }
                    InsertionError::DuplicateNonce => msg_id = Nonce::random(),
                }
            }

            msg_id
        };

        // extract notviastate list from contact state
        let notviastate_list = match context.routing_table().contact(&node_id).unwrap().state() {
            ContactState::Rediscovering(rds) => rds.get_notviastate_list().clone(),
            _ => NotViaStateList::default(),
        };

        let mut find_node_request = ReqRspMessage {
            common_header: CommonHeader::new(
                ProtocolMessageKind::FindNodeReq,
                *context.root_id(),
                node_id,
                Some(msg_id),
                *context.uln_table().state_seq_nr(),
                context.uln_table().size(),
            ),
            data: FindNodeReqData {
                neighborhood: NonZeroU64::new(BUCKET_SIZE as u64).unwrap(),
            },
            not_via: From::from(notviastate_list.clone()),
            source_route: SourceRoute::new(
                *context.root_id(),
                context
                    .routing_table()
                    .contact(&next_via_contact_id)
                    .as_ref()
                    .unwrap()
                    .path()
                    .expect("valid via contact must have valid path")
                    .clone(),
            ),
        };
        find_node_request.set_exact();

        context.runtime().send_message(
            find_node_request,
            context.uln_table().deref(),
            context.root_id(),
        );

        // only for logging, which must not fail
        let current_retries = context
            .routing_table()
            .contact(&node_id)
            .and_then(|contact| match contact.state() {
                ContactState::Rediscovering(rds) => Some(rds.backoff.current_retries),
                _ => None,
            });
        log::trace!(target: "failure_handling", "handle rediscovery failure: Sent rediscovery find node for {} to {} [round {:?} of {}]", node_id, next_via_contact_id, current_retries, self.config.max_retry_rounds.get());

        Ok(())
    }

    /// Find all contacts whose paths start with underlay neighbors affected by the outage of an interface
    /// (there may be several ULNs behind a single interface)
    /// Remembers the incoming PathIds of the entries forwarding via the lost underlay
    /// neighbor, before they are removed (see
    /// [PrecomputePathIds](super::precompute_paths_and_path_ids::PrecomputePathIds)).
    ///
    /// Only if the connection leads to a single neighbor, the failed link is known.
    fn remember_lost_paths(
        &mut self,
        context: &C,
        ulnid: &UnderlayNeighborId,
        neighbors: &HashSet<NodeId>,
    ) {
        let [neighbor] = neighbors.iter().collect::<Vec<_>>()[..] else {
            return;
        };
        let lost: Vec<PathId> = context
            .fwd_state()
            .iter()
            .filter(|(_, entry)| entry.next_hop() == Some(ulnid))
            .map(|(in_path_id, _)| in_path_id.clone())
            .collect();
        let failed_link = Link::new(*context.root_id(), *neighbor);
        let mut fwd_state = context.fwd_state_mut();
        for in_path_id in lost {
            fwd_state.record_lost_path(in_path_id, failed_link.clone());
        }
    }

    /// Notifies the node that encapsulated a packet dropped by the forwarding tier about the
    /// failed link of its obsolete path, so that it doesn't wait for a probe to fail.
    ///
    /// The [ErrorData::SegmentFailure] is sent over the path to the node, if it is a contact,
    /// or towards it via the closest contact. It is lost if it encounters a failed link
    /// itself, and it is not sent if the failed link is unknown, e.g., the entry expired.
    fn notify_dropped_packet(&mut self, context: &C, dropped: DroppedPacket) {
        let key = (dropped.encapsulator, dropped.path_ip);
        if self
            .dropped_packet_notifications
            .get(&key)
            .is_some_and(|last| last.to_age_duration() < DROPPED_PACKET_NOTIFICATION_INTERVAL)
        {
            return;
        }
        self.dropped_packet_notifications
            .retain(|_, last| last.to_age_duration() < DROPPED_PACKET_NOTIFICATION_INTERVAL);

        let Some(failed_link) = context.fwd_state().lost_link(&dropped.path_ip).cloned() else {
            log::debug!(target: "failure_handling", "Dropped packet of {} with PathIP {}: failed link unknown, no notification", dropped.encapsulator, dropped.path_ip);
            return;
        };

        let root_id = *context.root_id();
        if dropped.encapsulator == root_id {
            return;
        }
        let path = {
            let rt = context.routing_table();
            rt.contact(&dropped.encapsulator)
                .filter(|contact| contact.is_valid())
                .cloned()
                .or_else(|| rt.next_hop(&dropped.encapsulator))
                .and_then(|contact| contact.path().cloned())
        };
        let Some(path) = path else {
            log::debug!(target: "failure_handling", "No route to {} to notify it about failed link {failed_link}", dropped.encapsulator);
            return;
        };

        log::debug!(target: "failure_handling", "Notifying {} about failed link {failed_link} of its obsolete path (PathIP {}) via {path}", dropped.encapsulator, dropped.path_ip);
        let message = ReqRspMessage {
            common_header: CommonHeader::new(
                ProtocolMessageKind::Error,
                root_id,
                dropped.encapsulator,
                Some(Nonce::random()),
                *context.uln_table().state_seq_nr(),
                context.uln_table().size(),
            ),
            data: ErrorData::SegmentFailure {
                failed_link,
                source: root_id,
            },
            not_via: None,
            source_route: SourceRoute::new(root_id, path),
        };
        self.dropped_packet_notifications
            .insert(key, Timestamp::now());
        context
            .runtime()
            .send_message(message, context.uln_table().deref(), context.root_id());
    }

    fn invalidate_affected_contacts(&mut self, context: &C, ulnid: UnderlayNeighborId) {
        let affected_underlay_neighbors = context
            .uln_table()
            .iter()
            .filter_map(|(id, (via, _))| if via == &ulnid { Some(*id) } else { None })
            .collect::<HashSet<_>>();
        self.remember_lost_paths(context, &ulnid, &affected_underlay_neighbors);

        let mut rt = context.routing_table_mut();

        log::trace!(target: "failure_handling", "Underlay neighbors affected by interface {ulnid:?} down: {affected_underlay_neighbors:?}");

        // find contacts whose path contain affected underlay neighbors as first hop
        for node_id in rt.invalidate_contacts_via(&affected_underlay_neighbors) {
            log::trace!(target: "failure_handling", "Invalidated contact {node_id} as it starts with a failed underlay neighbor");
        }

        // update vicinity graph
        let root_id = context.root_id();
        let mut vg_lock = context.vicinity_graph_mut();
        for neighbor in affected_underlay_neighbors.iter() {
            context.uln_table_mut().remove(neighbor);
            if vg_lock.remove_edge(root_id, neighbor) {
                tracing::debug!(
                    target: "failure_handling",
                    node = %neighbor,
                    %ulnid,
                    reason = "uln_down",
                    "removed node from vicinity graph"
                );
            }
        }
        for removed_node in vg_lock.retain_vicinity() {
            tracing::debug!(
                target: "failure_handling",
                node = %removed_node,
                reason = "outside_vicinity",
                "removed node from vicinity graph"
            );
        }

        // let pre_compute_paths_and_pathids remove the now invalid paths
        if vg_lock.vicinity_changed() {
            context.runtime().broadcast_event(VicinityEvent::Changed);
        }
    }
}

impl<C, const BUCKET_SIZE: usize> EventHandler for FailureHandling<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    C::VicinityGraph: VicinityGraph,
{
    type Context = C;
    type Error = FailureHandlingError;
    type Value = ();

    #[instrument(
        // the state is formatted for every event: only when tracing
        level = Level::TRACE,
        target = "failure_handling",
        "failure_handling",
        skip(self, context, event),
        fields(
            state = ?self.state,
            config = ?self.config
        )
    )]
    fn handle_event(
        &mut self,
        context: &C,
        event: UseCaseEvent,
    ) -> Result<Self::Value, Self::Error> {
        match event {
            UseCaseEvent::Contact(contact_event) => {
                match *contact_event {
                    ContactEvent::Updated { new, old } if new.id() == old.id() => {
                        // Events are processed after the input that caused them, so the contact
                        // may have changed since: e.g., a message reports a failed link of its
                        // path (invalid) and revalidates it over another path (valid again).
                        // Only act on the current state of the contact.
                        let current = context.routing_table().contact(new.id()).cloned();
                        // contact is dead: remove from routing table
                        if new.is_dead() {
                            if current.as_ref().is_some_and(Contact::is_dead) {
                                log::trace!(target: "failure_handling", "Contact {} is Dead, remove from routing table", new.id());
                                // this should trigger ContactEvent::Removed
                                context.routing_table_mut().remove(new.id());
                            }
                            return Ok(());
                        }
                        // contact was invalidated
                        if new.is_invalid() && old.is_valid() {
                            match current {
                                Some(current) if current.is_invalid() => {
                                    self.start_rediscovery(context, current)?;
                                }
                                _ => {
                                    log::trace!(target: "failure_handling", "Contact {} is no longer invalid or was removed, no rediscovery", new.id());
                                }
                            }
                        } else if old.proposed_path().is_some()
                            && new.proposed_path().is_none()
                            && matches!(new.state(), ContactState::Rediscovering(_))
                        {
                            // path probing removes a proposed path whose validation failed
                            self.start_postponed_rediscovery(context, new.id());
                        }
                    }
                    ContactEvent::Removed(contact) => {
                        // a contact may be removed by being replaced by a better contact while in rediscovery
                        self.inflight_rediscoveries.remove_by_id(contact.id());
                        self.pending_vicinity_alternatives.remove(contact.id());
                        log::trace!(target: "failure_handling", "Removed rediscovery for {} as it got removed from routing table", contact.id());
                    }
                    _ => {}
                }
            }
            UseCaseEvent::Message(ProtocolMessage::FindNodeRsp(rsp), _) => {
                if let Some(contact) = context.routing_table().contact(rsp.source())
                    && contact.is_valid()
                {
                    //  since the contact state has changed to Valid, the rediscovery process will stop automatically
                    if let Some((_, timer)) =
                        self.inflight_rediscoveries.remove_by_nonce(rsp.msg_id())
                    {
                        log::trace!(target: "failure_handling", "Removed rediscovery for {} as it got a successful answer [timer: {:?}, nonce: {:?}]", rsp.source_route.source(), timer, rsp.msg_id());
                        // only answers to rediscovery requests; other FindNodeRsps (e.g., to
                        // joins or random exploration) come from valid contacts all the time
                        log::debug!(target: "failure_handling", "Rediscovery of {} was successful!", rsp.source());
                    }
                } else {
                    // in pathological cases the FindNodeRsp may not validate the contact
                    // (e.g., with lower sequence number after node restart) and we should keep on
                    // rediscovering (this function can also deal with removed contacts)
                    self.handle_rediscovery_failure(context, Some(rsp.msg_id()), None)?;
                }
            }
            UseCaseEvent::Message(ProtocolMessage::Error(rsp), _) => {
                // NotVia Data has to be added for failed link and contacts need to be invalidated
                if let ReqRspMessage {
                    data:
                        ErrorData::SegmentFailure {
                            ref failed_link, ..
                        },
                    ..
                } = rsp
                {
                    log::trace!(target: "failure_handling", "checking for affected contacts with failed link {failed_link:?}");
                    self.invalidate_contacts_containing_link(context, failed_link);
                }

                self.handle_rediscovery_failure(context, Some(rsp.msg_id()), None)?;
            }
            UseCaseEvent::Timer(id) => {
                if let Some(contact_id) = self.scheduled_rediscoveries.remove(&id) {
                    if self.pending_vicinity_alternatives.get(&contact_id) == Some(&id) {
                        self.pending_vicinity_alternatives.remove(&contact_id);
                    }
                    let rediscovering = context.routing_table().contains_with(&contact_id, |c| {
                        matches!(c.state(), ContactState::Rediscovering(_))
                    });
                    if rediscovering {
                        // start sending the first rediscovery messages in parallel
                        self.send_rediscovery_for_contact(context, &contact_id);
                    } else {
                        // e.g., a vicinity alternative was validated meanwhile
                        log::trace!(target: "failure_handling", "Skipping rediscovery of {contact_id} as it is not rediscovering anymore");
                    }
                } else {
                    // it is potentially a timeout
                    self.handle_rediscovery_failure(context, None, Some(id))?;
                }
            }
            UseCaseEvent::UnderlayUpdate(UnderlayNeighborUpdate::UnderlayNeighborDown(ulnid)) => {
                self.invalidate_affected_contacts(context, ulnid);
            }
            UseCaseEvent::DroppedPacket(dropped) => {
                log::debug!(target: "failure_handling", "Forwarding tier dropped a packet with unknown PathIP {} of {} (destination {:?})", dropped.path_ip, dropped.encapsulator, dropped.destination);
                self.notify_dropped_packet(context, dropped);
            }
            _ => {}
        }

        Ok(())
    }
}

impl<C, const BUCKET_SIZE: usize> UseCase for FailureHandling<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    C::VicinityGraph: VicinityGraph,
{
    type State = ReactiveUseCaseState;

    fn start(&mut self, _context: &C) -> Result<(), Self::Error> {
        Ok(())
    }

    fn state(&self) -> &Self::State {
        &self.state
    }
}

#[derive(Debug, Display, Error)]
pub enum FailureHandlingError {
    #[display("Runtime returned duplicate timer-id")]
    DuplicateTimerId,
    #[display("Wrong contact state")]
    WrongContactState,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Output,
        context::{
            ContextConfig,
            SyncContext,
        },
        domain::{
            ConnectionId,
            InterfaceId,
            NodeNumberEstimate,
            Path,
            SafeStateSeqNr,
            routing_table::SingleBucketRT,
            underlay_neighbor_table::InMemoryULNTable,
            vicinity::vicinity_graph::PetVicinityGraph,
        },
        runtime::testing::TestingUseCaseRuntime,
    };

    const BUCKET_SIZE: usize = 20;
    type Ctx = SyncContext<
        SingleBucketRT<BUCKET_SIZE>,
        TestingUseCaseRuntime,
        (),
        InMemoryULNTable,
        PetVicinityGraph,
    >;
    type FH = FailureHandling<Ctx, BUCKET_SIZE>;

    fn root() -> NodeId {
        NodeId::with_msb(1)
    }
    /// underlay neighbor that stays reachable
    fn a() -> NodeId {
        NodeId::with_msb(2)
    }
    /// underlay neighbor whose link fails
    fn b() -> NodeId {
        NodeId::with_msb(3)
    }
    /// overlay contact behind [a] or [b]
    fn x() -> NodeId {
        NodeId::with_msb(4)
    }
    fn ulnid(id: u32) -> UnderlayNeighborId {
        UnderlayNeighborId {
            interface_id: InterfaceId::try_from(id).unwrap(),
            connection_id: ConnectionId(id),
        }
    }
    fn ssn() -> SafeStateSeqNr {
        SafeStateSeqNr::try_from(1).unwrap()
    }
    fn path(nodes: &[NodeId]) -> Path {
        Path::try_from(nodes).unwrap()
    }

    /// Context with the underlay neighbors [a] and [b] as contacts and in the vicinity graph.
    /// If `a_links_b`, [b] can also be reached via [a] (triangle).
    fn setup(a_links_b: bool) -> (FH, Ctx) {
        crate::tests::init();

        let ctx = Ctx::new(ContextConfig {
            root_id: root(),
            node_number_estimate: NodeNumberEstimate::new(),
            routing_table: SingleBucketRT::<BUCKET_SIZE>::new(root()),
            runtime: TestingUseCaseRuntime::with_unique_timer_ids(),
            insertion_strategy: (),
            uln_table: InMemoryULNTable::new(),
            vicinity_graph: PetVicinityGraph::new(root()),
        });
        ctx.uln_table_mut().insert(a(), ulnid(1));
        ctx.uln_table_mut().insert(b(), ulnid(2));
        {
            let mut vg = ctx.vicinity_graph_mut();
            vg.insert(a(), &root(), ssn()).unwrap();
            vg.insert(b(), &root(), ssn()).unwrap();
            if a_links_b {
                vg.insert(b(), &a(), ssn()).unwrap();
            }
        }
        for node in [a(), b()] {
            ctx.routing_table_mut()
                .add(Contact::new(path(&[node]), ssn()))
                .unwrap();
        }

        let mut fh = FH::new(FailureHandlingConfig::default());
        fh.start(&ctx).unwrap();
        (fh, ctx)
    }

    fn contact(ctx: &Ctx, node: NodeId) -> Contact {
        ctx.routing_table().contact(&node).unwrap().clone()
    }

    /// Hands the change of the contact by `change` to failure handling,
    /// as the test routing table doesn't emit contact events.
    fn change_contact(fh: &mut FH, ctx: &Ctx, node: NodeId, change: impl FnOnce(&mut Contact)) {
        let old = contact(ctx, node);
        change(ctx.routing_table_mut().contact_mut(&node).unwrap());
        let new = contact(ctx, node);
        fh.handle_event(
            ctx,
            UseCaseEvent::Contact(Box::new(ContactEvent::Updated {
                new: Box::new(new),
                old: Box::new(old),
            })),
        )
        .unwrap();
    }

    /// Fails the link to [b] and returns the timer of the scheduled rediscovery of [b].
    fn fail_link_to_b(fh: &mut FH, ctx: &Ctx) -> TimerId {
        let old = contact(ctx, b());
        fh.handle_event(
            ctx,
            UseCaseEvent::UnderlayUpdate(UnderlayNeighborUpdate::UnderlayNeighborDown(ulnid(2))),
        )
        .unwrap();
        let new = contact(ctx, b());
        assert!(new.is_invalid(), "contact of b invalidated");
        fh.handle_event(
            ctx,
            UseCaseEvent::Contact(Box::new(ContactEvent::Updated {
                new: Box::new(new),
                old: Box::new(old),
            })),
        )
        .unwrap();

        assert!(matches!(
            contact(ctx, b()).state(),
            ContactState::Rediscovering(_)
        ));
        fh.scheduled_rediscoveries
            .iter()
            .find_map(|(timer, node)| (node == &b()).then_some(*timer))
            .expect("rediscovery of b scheduled")
    }

    fn timer_duration(ctx: &Ctx, timer_id: TimerId) -> Duration {
        ctx.runtime()
            .registered_timers()
            .into_iter()
            .find_map(|(id, duration)| (id == timer_id).then_some(duration))
            .expect("timer registered")
    }

    /// Searched nodes (destination ids) of the FindNodeReqs sent since the last call
    fn sent_find_node_reqs(ctx: &Ctx) -> Vec<NodeId> {
        ctx.runtime()
            .output()
            .filter_map(|output| match output {
                Output::SendProtocolMessage(ProtocolMessage::FindNodeReq(req), _) => {
                    Some(*req.common_header.dest_id())
                }
                _ => None,
            })
            .collect()
    }

    /// Contact [x] over [a]: returns the event snapshots of its invalidation by a failed link.
    fn invalidate_x_over_a(ctx: &Ctx) -> (Contact, Contact) {
        let mut over_a = path(&[a(), x()]);
        over_a.set_valid();
        ctx.routing_table_mut()
            .add(Contact::new(over_a, ssn()))
            .unwrap();
        let old = contact(ctx, x());
        ctx.routing_table_mut()
            .contact_mut(&x())
            .unwrap()
            .set_invalid(NotViaStateList::from(NotViaState::from(NotVia::from((
                Link::new(a(), x()),
                crate::domain::Age::from(0),
            )))));
        let new = contact(ctx, x());
        assert!(old.is_valid() && new.is_invalid());
        (old, new)
    }

    fn contact_updated(fh: &mut FH, ctx: &Ctx, old: Contact, new: Contact) {
        fh.handle_event(
            ctx,
            UseCaseEvent::Contact(Box::new(ContactEvent::Updated {
                new: Box::new(new),
                old: Box::new(old),
            })),
        )
        .unwrap();
    }

    #[test]
    fn outdated_invalidation_of_revalidated_contact_starts_no_rediscovery() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(false);
        let (old, new) = invalidate_x_over_a(&ctx);
        // the same message revalidates x over b before the event is processed
        let mut over_b = path(&[b(), x()]);
        over_b.set_valid();
        assert!(
            ctx.routing_table_mut()
                .contact_mut(&x())
                .unwrap()
                .assess_path_candidate_and_update(&over_b)
        );

        contact_updated(&mut fh, &ctx, old, new);

        assert!(contact(&ctx, x()).is_valid());
        assert!(fh.scheduled_rediscoveries.is_empty());
    }

    #[test]
    fn outdated_invalidation_of_removed_contact_is_ignored() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(false);
        let (old, new) = invalidate_x_over_a(&ctx);
        ctx.routing_table_mut().remove(&x());

        contact_updated(&mut fh, &ctx, old, new);

        assert!(fh.scheduled_rediscoveries.is_empty());
    }

    fn vicinity_change_announced(ctx: &Ctx) -> bool {
        ctx.runtime()
            .broadcast()
            .any(|event| matches!(event, UseCaseEvent::Vicinity(VicinityEvent::Changed)))
    }

    /// Takes down the underlay link `ulnid` after the setup's changes of the vicinity graph
    /// have been processed.
    fn uln_down(fh: &mut FH, ctx: &Ctx, ulnid: UnderlayNeighborId) {
        ctx.vicinity_graph_mut().vicinity_processed();
        ctx.runtime().broadcast().for_each(drop);
        fh.handle_event(
            ctx,
            UseCaseEvent::UnderlayUpdate(UnderlayNeighborUpdate::UnderlayNeighborDown(ulnid)),
        )
        .unwrap();
    }

    #[test]
    fn uln_down_removes_the_neighbor_from_the_vicinity_and_announces_the_change() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(false);

        uln_down(&mut fh, &ctx, ulnid(2));

        assert!(!ctx.uln_table().contains(&b()));
        assert!(ctx.vicinity_graph().entry(&b()).is_none());
        assert!(
            vicinity_change_announced(&ctx),
            "precomputed PathIDs over the lost ULN must be recomputed"
        );
    }

    #[test]
    fn uln_down_announces_the_removed_edge_of_a_neighbor_still_in_the_vicinity() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(true);

        uln_down(&mut fh, &ctx, ulnid(2));

        assert_eq!(
            ctx.vicinity_graph().root_distance(&b()),
            Some(2),
            "b is reached via a"
        );
        assert!(vicinity_change_announced(&ctx));
    }

    #[test]
    fn down_of_an_unknown_uln_announces_no_vicinity_change() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(false);

        uln_down(&mut fh, &ctx, ulnid(9));

        assert!(!vicinity_change_announced(&ctx));
    }

    #[test]
    fn invalidation_starts_rediscovery() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(false);
        let (old, new) = invalidate_x_over_a(&ctx);

        contact_updated(&mut fh, &ctx, old, new);

        assert!(matches!(
            contact(&ctx, x()).state(),
            ContactState::Rediscovering(_)
        ));
        assert_eq!(fh.scheduled_rediscoveries.len(), 1);
    }

    #[test]
    fn vicinity_alternative_is_proposed_and_postpones_rediscovery() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(true);
        let timer = fail_link_to_b(&mut fh, &ctx);

        let b_contact = contact(&ctx, b());
        let proposed = b_contact.proposed_path().expect("alternative proposed");
        assert_eq!(proposed.as_ref(), [a(), b()]);
        assert!(!proposed.is_valid(), "alternative must be validated first");
        assert_eq!(
            timer_duration(&ctx, timer),
            FailureHandlingConfig::default().vicinity_alternative_timeout,
            "rediscovery waits for the validation"
        );
        assert!(sent_find_node_reqs(&ctx).is_empty());
    }

    #[test]
    fn validated_vicinity_alternative_skips_rediscovery() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(true);
        let timer = fail_link_to_b(&mut fh, &ctx);

        // the ProbeRsp along the alternative validates it
        let mut validated = path(&[a(), b()]);
        validated.set_valid();
        change_contact(&mut fh, &ctx, b(), |contact| {
            assert!(contact.assess_path_candidate_and_update(&validated));
        });
        assert!(contact(&ctx, b()).is_valid());

        fh.handle_event(&ctx, UseCaseEvent::Timer(timer)).unwrap();
        assert!(sent_find_node_reqs(&ctx).is_empty(), "no rediscovery");
        assert!(fh.pending_vicinity_alternatives.is_empty());
        assert_eq!(contact(&ctx, b()).path().unwrap().as_ref(), [a(), b()]);
    }

    #[test]
    fn failed_vicinity_alternative_starts_rediscovery_immediately() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(true);
        let timer = fail_link_to_b(&mut fh, &ctx);
        assert!(sent_find_node_reqs(&ctx).is_empty());

        // path probing removes the proposed path after a SegmentFailure
        change_contact(&mut fh, &ctx, b(), Contact::clear_proposed_path);

        assert_eq!(sent_find_node_reqs(&ctx), vec![b()]);
        assert_eq!(ctx.runtime().removed_timers(), vec![timer]);
        assert!(fh.pending_vicinity_alternatives.is_empty());
        assert!(!fh.scheduled_rediscoveries.contains_key(&timer));
    }

    /// Context with the underlay neighbor [a] and the remote contacts `y` (via a, c) and `z`
    /// (via a, c, d) in the only bucket, plus the remote contact `w` (via a, e) if `with_w`.
    /// Returns the ids of y, z and w.
    fn setup_remote_contacts(with_w: bool) -> (FH, Ctx, [NodeId; 3]) {
        crate::tests::init();
        let ctx = Ctx::new(ContextConfig {
            root_id: root(),
            node_number_estimate: NodeNumberEstimate::new(),
            routing_table: SingleBucketRT::<BUCKET_SIZE>::new(root()),
            runtime: TestingUseCaseRuntime::with_unique_timer_ids(),
            insertion_strategy: (),
            uln_table: InMemoryULNTable::new(),
            vicinity_graph: PetVicinityGraph::new(root()),
        });
        ctx.uln_table_mut().insert(a(), ulnid(1));
        ctx.vicinity_graph_mut()
            .insert(a(), &root(), ssn())
            .unwrap();
        let [c, d, e, y, z, w] = [6, 7, 8, 9, 10, 11].map(NodeId::with_msb);
        let mut paths = vec![path(&[a(), c, y]), path(&[a(), c, d, z])];
        if with_w {
            paths.push(path(&[a(), e, w]));
        }
        for path in paths {
            let contact = Contact::new(path, ssn());
            assert!(contact.is_valid());
            ctx.routing_table_mut().add(contact).unwrap();
        }
        let mut fh = FH::new(FailureHandlingConfig::default());
        fh.start(&ctx).unwrap();
        (fh, ctx, [y, z, w])
    }

    /// Invalidates the contacts with the failed link (c, d) or (a, c) at once and only then
    /// hands the changes to failure handling, as the routing table events are queued.
    /// Returns the wait times of the scheduled rediscoveries.
    fn invalidate_at_once(fh: &mut FH, ctx: &Ctx, nodes: &[NodeId]) -> Vec<Duration> {
        let failed_link = Link::new(a(), NodeId::with_msb(6));
        let old: Vec<_> = nodes.iter().map(|node| contact(ctx, *node)).collect();
        for node in nodes {
            ctx.routing_table_mut()
                .contact_mut(node)
                .unwrap()
                .set_invalid(NotViaStateList::from(NotViaState::new(
                    failed_link.clone(),
                    Timestamp::now(),
                )));
        }
        for (node, old) in nodes.iter().zip(old) {
            let new = contact(ctx, *node);
            fh.handle_event(
                ctx,
                UseCaseEvent::Contact(Box::new(ContactEvent::Updated {
                    new: Box::new(new),
                    old: Box::new(old),
                })),
            )
            .unwrap();
        }
        nodes
            .iter()
            .map(|node| {
                let (timer, _) = fh
                    .scheduled_rediscoveries
                    .iter()
                    .find(|(_, contact)| *contact == node)
                    .expect("rediscovery scheduled");
                timer_duration(ctx, *timer)
            })
            .collect()
    }

    #[test]
    fn first_contact_of_unreachable_bucket_is_rediscovered_quickly() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx, [y, z, _]) = setup_remote_contacts(false);

        let waits = invalidate_at_once(&mut fh, &ctx, &[z, y]);
        // y has the shorter path, z waits for its repair by the new path into the subtree
        assert_eq!(waits[1], REDISCOVERY_WAITTIME_UNREACHABLE_BUCKET);
        assert!(
            waits[0] > REDISCOVERY_WAITTIME_UNREACHABLE_BUCKET,
            "{waits:?}"
        );
    }

    #[test]
    fn bucket_with_valid_contact_keeps_wait_times() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx, [y, z, _]) = setup_remote_contacts(true);

        // w (via a, e) stays valid
        let waits = invalidate_at_once(&mut fh, &ctx, &[z, y]);
        assert!(
            waits
                .iter()
                .all(|wait| *wait > REDISCOVERY_WAITTIME_UNREACHABLE_BUCKET),
            "{waits:?}"
        );
    }

    #[test]
    fn without_vicinity_alternative_rediscovery_is_not_postponed() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(false);
        let timer = fail_link_to_b(&mut fh, &ctx);

        assert!(contact(&ctx, b()).proposed_path().is_none());
        assert_eq!(timer_duration(&ctx, timer), REDISCOVERY_WAITTIME_ULN);
        assert!(fh.pending_vicinity_alternatives.is_empty());

        fh.handle_event(&ctx, UseCaseEvent::Timer(timer)).unwrap();
        assert_eq!(sent_find_node_reqs(&ctx), vec![b()]);
    }

    fn set_degree(ctx: &Ctx, node: NodeId, degree: u16) {
        ctx.routing_table_mut()
            .contact_mut(&node)
            .unwrap()
            .set_degree(Some(degree));
    }

    #[test]
    fn underlay_neighbor_that_lost_its_only_link_is_not_rediscovered() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(true);
        set_degree(&ctx, b(), 1);
        let old = contact(&ctx, b());

        uln_down(&mut fh, &ctx, ulnid(2));
        let new = contact(&ctx, b());
        contact_updated(&mut fh, &ctx, old, new);

        let b_contact = contact(&ctx, b());
        assert!(b_contact.is_invalid(), "b stays invalid: {b_contact}");
        assert!(fh.scheduled_rediscoveries.is_empty());
        assert!(fh.pending_vicinity_alternatives.is_empty());
        assert!(
            b_contact.proposed_path().is_none(),
            "no vicinity alternative either"
        );
        assert!(sent_find_node_reqs(&ctx).is_empty());
    }

    #[test]
    fn underlay_neighbor_with_further_links_is_rediscovered() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(false);
        set_degree(&ctx, b(), 2);

        let timer = fail_link_to_b(&mut fh, &ctx);

        fh.handle_event(&ctx, UseCaseEvent::Timer(timer)).unwrap();
        assert_eq!(sent_find_node_reqs(&ctx), vec![b()]);
    }

    #[test]
    fn rediscovery_stops_when_the_last_link_of_the_contact_fails() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx) = setup(false);
        let (old, new) = invalidate_x_over_a(&ctx);
        set_degree(&ctx, x(), 2);
        contact_updated(&mut fh, &ctx, old, new);
        assert!(matches!(
            contact(&ctx, x()).state(),
            ContactState::Rediscovering(_)
        ));
        let timer = *fh.scheduled_rediscoveries.keys().next().unwrap();

        // the other link of x is reported to have failed meanwhile
        ctx.routing_table_mut()
            .contact_mut(&x())
            .unwrap()
            .set_invalid(NotViaStateList::from(NotViaState::from(NotVia::from((
                Link::new(x(), b()),
                crate::domain::Age::from(0),
            )))));

        fh.handle_event(&ctx, UseCaseEvent::Timer(timer)).unwrap();
        assert!(sent_find_node_reqs(&ctx).is_empty(), "no rediscovery sent");
        assert!(contact(&ctx, x()).is_invalid(), "x is invalid again");
    }

    /// Encapsulating node of dropped packets, a contact via [a]
    fn encapsulator() -> NodeId {
        NodeId::with_msb(5)
    }

    /// Setup where [root] forwards the path of `in_path_id` via [b], and [encapsulator] is a
    /// contact via [a]; then the link to [b] fails.
    fn setup_lost_path() -> (FH, Ctx, PathId) {
        let (mut fh, ctx) = setup(false);
        let in_path_id = PathId::from_shake256(&[root(), b(), x()]);
        let _ = ctx
            .fwd_state_mut()
            .add_precalc(crate::domain::forwarding::PathIdEntry::Forward(
                crate::domain::forwarding::PathIdForwardingEntry {
                    in_path_id: in_path_id.clone(),
                    out_path_id: PathId::from_shake256(&[b(), x()]),
                    next_hop: ulnid(2),
                },
            ));
        ctx.routing_table_mut()
            .add(Contact::new(path(&[a(), encapsulator()]), ssn()))
            .unwrap();
        fh.handle_event(
            &ctx,
            UseCaseEvent::UnderlayUpdate(UnderlayNeighborUpdate::UnderlayNeighborDown(ulnid(2))),
        )
        .unwrap();
        let _ = ctx.runtime().output().count();
        (fh, ctx, in_path_id)
    }

    fn dropped(path_id: &PathId) -> UseCaseEvent {
        UseCaseEvent::DroppedPacket(DroppedPacket {
            encapsulator: encapsulator(),
            path_ip: crate::domain::IpPrefixes::default().path_ip(path_id),
            destination: Some(x()),
        })
    }

    /// SegmentFailures sent since the last call with their destination and route
    fn sent_segment_failures(ctx: &Ctx) -> Vec<(NodeId, Link, Vec<NodeId>)> {
        ctx.runtime()
            .output()
            .filter_map(|output| match output {
                Output::SendProtocolMessage(ProtocolMessage::Error(error), _) => {
                    match &error.data {
                        ErrorData::SegmentFailure { failed_link, .. } => Some((
                            *error.common_header.dest_id(),
                            failed_link.clone(),
                            Path::from(error.source_route.clone()).as_ref().to_vec(),
                        )),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn dropped_packet_on_lost_path_notifies_encapsulator() {
        let mut clock = crate::tests::TestClock::new();
        let (mut fh, ctx, in_path_id) = setup_lost_path();

        fh.handle_event(&ctx, dropped(&in_path_id)).unwrap();
        assert_eq!(
            sent_segment_failures(&ctx),
            [(
                encapsulator(),
                Link::new(root(), b()),
                vec![root(), a(), encapsulator()]
            )],
            "the failed link is named to the encapsulator over its path"
        );

        // further packets of the same path within the interval are not reported again
        fh.handle_event(&ctx, dropped(&in_path_id)).unwrap();
        assert!(sent_segment_failures(&ctx).is_empty());
        clock.advance(DROPPED_PACKET_NOTIFICATION_INTERVAL);
        fh.handle_event(&ctx, dropped(&in_path_id)).unwrap();
        assert_eq!(sent_segment_failures(&ctx).len(), 1);
    }

    #[test]
    fn dropped_packet_with_unknown_failed_link_is_not_reported() {
        let _clock = crate::tests::TestClock::new();
        let (mut fh, ctx, _) = setup_lost_path();

        // e.g., the entry expired
        fh.handle_event(&ctx, dropped(&PathId::from_shake256(&[root(), a(), x()])))
            .unwrap();

        assert!(sent_segment_failures(&ctx).is_empty());
    }

    #[test]
    fn lost_paths_are_forgotten() {
        let mut clock = crate::tests::TestClock::new();
        let (mut fh, ctx, in_path_id) = setup_lost_path();
        clock.advance(crate::domain::fwd_state::LOST_PATH_MEMORY + Duration::from_secs(1));

        fh.handle_event(&ctx, dropped(&in_path_id)).unwrap();

        assert!(sent_segment_failures(&ctx).is_empty());
    }
}
