//! Local changes waiting to reach the Kimai server, persisted and sent in order.
//!
//! `docs/kimai-port.md` (phases 3 and 4b) is the design this follows. In short:
//! each change names one Kimai entry and carries the times the user acted at, so a
//! change sent hours late still says what happened. Every change goes through the
//! Sheaves plugin's changes endpoint under its own id, which the server applies at
//! most once, so a retry after a lost reply is safe. A stop is the one change
//! decided from what the queue reads, so it is sent only while the entry's end is
//! still the one that was read; where another machine acted in between, the queue
//! reads the entry back and decides again, and the day view marks what it can't
//! settle (entries that overlap) for the user.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::calendar_date::CalendarDate;
use crate::clock::Clock;
use crate::kimai::{
    Change, KimaiClient, NewTimesheet, Outcome, ServerError, Timesheet, TimesheetUpdate,
};
use crate::models::seconds_between;
use crate::persistence;
use crate::tracked_entry::{EntryId, TimerTarget};

/// The tag an entry logged without a timer carries, so the day view doesn't mark
/// it as overlapping the timer that ran meanwhile.
pub const LOGGED_TAG: &str = "logged";

/// How far apart this machine's clock and another's may be. A start that falls
/// within this of a stop, after it, is taken for the same moment.
pub const CLOCK_SLACK: f64 = 120.0;

/// A change the user made locally that the server has not accepted yet.
///
/// Every change that affects time carries the moment the user acted, so however
/// late it lands it records what happened, not when the network came back.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Mutation {
    /// A new entry. `end == None` means the timer was still running when this was
    /// queued. `logged` marks time logged without a timer.
    Create {
        local: Uuid,
        target: TimerTarget,
        notes: String,
        begin: Timestamp,
        end: Option<Timestamp>,
        #[serde(default)]
        logged: bool,
    },
    /// The user stopped entry `id`'s timer at `stopped_at`.
    Stop {
        id: EntryId,
        stopped_at: Timestamp,
    },
    /// Changes the fields that are set.
    Update {
        id: EntryId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notes: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<TimerTarget>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        begin: Option<Timestamp>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end: Option<Timestamp>,
    },
    Delete {
        id: EntryId,
    },
}

impl Mutation {
    /// The entry this mutation acts on, so the queue can rewrite local ids once the
    /// create that minted them has landed.
    pub fn subject(&self) -> EntryId {
        match self {
            Mutation::Create { local, .. } => EntryId::Local(*local),
            Mutation::Stop { id, .. } | Mutation::Update { id, .. } | Mutation::Delete { id } => {
                *id
            }
        }
    }

    /// What the change is and which entry it acts on, for a log line. Never the
    /// notes or anything else the user wrote, which the log must not carry.
    pub fn summary(&self) -> String {
        let kind = match self {
            Mutation::Create { .. } => "create",
            Mutation::Stop { .. } => "stop",
            Mutation::Update { .. } => "update",
            Mutation::Delete { .. } => "delete",
        };
        match self.subject() {
            EntryId::Server(id) => format!("{kind} of entry {id}"),
            EntryId::Local(local) => format!("{kind} of unsent entry {local}"),
        }
    }
}

#[derive(Debug, Default)]
pub struct DrainReport {
    /// Mutations the server accepted, or that turned out to need no request.
    pub applied: usize,
    /// Local ids that earned a server id during this drain, so the tracker can
    /// adopt them without waiting for a refetch.
    pub resolved: HashMap<Uuid, i64>,
    /// Mutations the server refused outright; these were dropped from the queue.
    pub discarded: Vec<(Mutation, ServerError)>,
    /// Set when the queue stopped early because the failure looked temporary.
    pub stopped_with: Option<ServerError>,
}

impl DrainReport {
    pub fn is_empty(&self) -> bool {
        self.applied == 0 && self.discarded.is_empty() && self.stopped_with.is_none()
    }
}

/// The server a queue's mutations were made on, and by whom.
///
/// Queued mutations name entries, projects and tasks by ids that mean something
/// only on the server that minted them, and only the user who made them may be
/// assumed to want them sent.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Owner {
    pub server: String,
    pub user_id: i64,
}

impl Owner {
    pub fn new(server: &str, user_id: i64) -> Self {
        Self {
            server: crate::kimai::server_key(server),
            user_id,
        }
    }
}

/// A mutation as the queue holds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Queued {
    /// Minted when the change is enqueued, and how the drain recognises the change
    /// it sent, however it was amended meanwhile.
    id: Uuid,
    mutation: Mutation,
    /// When it was last sent. Set before the request goes, so that after a failure
    /// that leaves it unclear whether the server saved a create, a later stop
    /// can't fold into it (see `amend_create`).
    #[serde(default)]
    attempted_at: Option<Timestamp>,
    /// For a stop: the stop it decided on, recorded before it was sent. A retry
    /// after a lost reply sends this same stop under the same change id, and the
    /// server, which remembers the id, applies it once.
    #[serde(default)]
    sent_stop: Option<SentStop>,
}

/// A stop the queue decided on after reading the entry: end `timesheet` at `end`,
/// provided its end is still `end_was` (`None`: running).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SentStop {
    change_id: Uuid,
    timesheet: i64,
    end: Timestamp,
    end_was: Option<Timestamp>,
}

impl Queued {
    fn new(mutation: Mutation) -> Self {
        Self {
            id: Uuid::new_v4(),
            mutation,
            attempted_at: None,
            sent_stop: None,
        }
    }
}

/// What the user did to a queued create after queueing it.
#[derive(Default)]
struct LaterChanges {
    deleted: bool,
    stopped: Option<Timestamp>,
    /// Whether a stop has been passed, so later updates are not collected.
    stop_seen: bool,
    /// Updates queued before the first stop (only kept when there is one).
    updates: Vec<(Uuid, Mutation)>,
}

/// What delivering a create came to.
enum Created {
    /// The entry it made, or found from an earlier attempt, a change that must
    /// follow it, and the queued updates the create carried in its own request,
    /// which are done.
    Landed(Box<(Timesheet, Option<Mutation>, Vec<Uuid>)>),
    /// Deleted by the user before it was sent: nothing was posted, and the delete
    /// and any other change to it go too.
    Withdrawn,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    pending: Vec<Queued>,
    /// Local ids that have earned a server id, newest last: the one place a change
    /// queued against a local id learns which entry it means. A change can be queued
    /// after its create drained but before the tracker adopted the real id, so the
    /// mapping has to outlive the create.
    #[serde(default)]
    resolved: Vec<Resolution>,
    /// Whose work this is, or `None` for a queue nobody has claimed yet.
    #[serde(default)]
    owner: Option<Owner>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Resolution {
    local: Uuid,
    server_id: i64,
}

/// An ordered, persisted list of local changes waiting to reach the server.
///
/// It drains strictly in order and stops at the first failure a retry could fix.
/// A failure a retry could *not* fix, such as an invoiced entry or a hidden
/// project, drops that one mutation and lets the rest through, because otherwise a
/// single bad change would hold up every later one forever.
///
/// The state is locked only between requests, never across one, so the queue can
/// be changed while a drain waits on the network: a mutation enqueued meanwhile is
/// sent in the same drain, and `remove_all` on disconnect empties it for good.
pub struct MutationQueue {
    state: Mutex<Stored>,
    is_draining: AtomicBool,
    path: PathBuf,
    clock: Arc<dyn Clock>,
}

/// How many times one drain reads an entry and decides a stop again, after the
/// server found the entry's end changed since the last decision.
const MAX_DECISIONS: usize = 3;

/// Enough history to cover any plausible in-flight mutation without growing forever.
const HISTORY_LIMIT: usize = 200;

impl MutationQueue {
    /// Opens the queue persisted at `path`, or an empty one when there is none or it
    /// cannot be read.
    pub fn open(path: impl Into<PathBuf>, clock: Arc<dyn Clock>) -> Self {
        let path = path.into();
        let mut state: Stored = persistence::read_json_or_set_aside(&path).unwrap_or_default();
        // Saved before the address was spelled one way.
        if let Some(owner) = &mut state.owner {
            owner.server = crate::kimai::server_key(&owner.server);
        }
        Self {
            state: Mutex::new(state),
            is_draining: AtomicBool::new(false),
            path,
            clock,
        }
    }

    pub fn count(&self) -> usize {
        self.state.lock().unwrap().pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    pub fn owner(&self) -> Option<Owner> {
        self.state.lock().unwrap().owner.clone()
    }

    pub fn pending(&self) -> Vec<Mutation> {
        self.state
            .lock()
            .unwrap()
            .pending
            .iter()
            .map(|queued| queued.mutation.clone())
            .collect()
    }

    /// The entries that queued changes name, by their local ids and by the
    /// server ids those earned.
    pub fn unsent_subjects(&self) -> std::collections::HashSet<EntryId> {
        let state = self.state.lock().unwrap();
        let mut subjects = std::collections::HashSet::new();
        for queued in &state.pending {
            let subject = queued.mutation.subject();
            subjects.insert(subject);
            if let EntryId::Local(local) = subject
                && let Some(resolution) = state.resolved.iter().rev().find(|r| r.local == local)
            {
                subjects.insert(EntryId::Server(resolution.server_id));
            }
        }
        subjects
    }

    pub fn enqueue(&self, mutation: Mutation) {
        self.change(|state| state.pending.push(Queued::new(mutation)));
    }

    pub fn remove_all(&self) {
        self.change(|state| *state = Stored::default());
    }

    /// How many queued mutations `owner` must not send: all of them when the queue
    /// is someone else's, none when it is theirs or nobody's.
    pub fn stranded_count(&self, owner: &Owner) -> usize {
        let state = self.state.lock().unwrap();
        match &state.owner {
            Some(current) if current != owner => state.pending.len(),
            _ => 0,
        }
    }

    /// Makes the queue `owner`'s. Their own work, and work nobody has claimed, is
    /// kept; anyone else's is discarded, so ask `stranded_count` first and let the
    /// user decide.
    pub fn claim(&self, owner: Owner) {
        self.change(|state| {
            if state
                .owner
                .as_ref()
                .is_some_and(|current| *current != owner)
            {
                state.pending.clear();
                state.resolved.clear();
            }
            state.owner = Some(owner);
        });
    }

    /// Makes the queue `owner`'s if nobody's work is in it: it has no owner, or it
    /// is empty. Checked and claimed under one lock, so a change enqueued meanwhile
    /// cannot be handed to the wrong person.
    pub fn claim_if_free(&self, owner: Owner) {
        self.change(|state| {
            if state.owner.as_ref() == Some(&owner) {
                return;
            }
            if state.owner.is_none() || state.pending.is_empty() {
                state.resolved.clear();
                state.owner = Some(owner);
            }
        });
    }

    /// Ends a queued create at `end` without adding a second mutation, for a timer
    /// stopped before its create was sent. Returns false when the create can't be
    /// amended, and the caller queues a stop instead.
    ///
    /// It only ever adds or brings forward an end: one Kimai entry can't hold a
    /// gap, so a create is never reopened. It is refused:
    ///
    /// - when the create is not pending;
    /// - when it is the head of a queue that is draining, since it may already be on
    ///   its way. Amended in flight, the drain would no longer recognise the copy it
    ///   sent, and would send it again: two entries for one timer;
    /// - when it has been attempted, since the server may hold it already, and an
    ///   end amended here would be lost when the retry adopts that entry.
    pub fn amend_create(&self, local: Uuid, end: Timestamp) -> bool {
        let mut amended = false;
        self.change(|state| {
            let Some(index) = state.pending.iter().position(|queued| {
                matches!(queued.mutation, Mutation::Create { local: id, .. } if id == local)
            }) else {
                return;
            };
            // Read under the lock the drain takes to copy the head, so the two
            // cannot interleave.
            if index == 0 && self.is_draining.load(Ordering::SeqCst) {
                return;
            }
            if state.pending[index].attempted_at.is_some() {
                return;
            }
            // The user also moved its start after queueing it. Folded in here, the
            // end could land before the start the update then sets, which Kimai
            // refuses. The stop stays a change of its own, after the update, and
            // `deliver_create` sends the create with the update and the stop
            // already applied.
            if moves_begin(&state.pending, local) {
                return;
            }
            let Mutation::Create {
                begin,
                end: current,
                ..
            } = &mut state.pending[index].mutation
            else {
                unreachable!("found as a create");
            };
            let end = end.max(*begin);
            if current.is_some_and(|current| current <= end) {
                return;
            }
            *current = Some(end);
            amended = true;
        });
        amended
    }

    /// Sends queued mutations to the server in order, stopping at the first
    /// retryable failure. `machine` is this machine's id, which the server
    /// records as the one that set any end these changes set.
    ///
    /// `zone` is the account's time zone, which says what counts as one day when a
    /// stop looks for the timer that replaced the one it was meant to end.
    pub async fn drain(&self, client: &KimaiClient, machine: &str, zone: &TimeZone) -> DrainReport {
        // The loop awaits the network, so a second caller can arrive partway
        // through. Two drains would read the same first mutation, send it twice, and
        // then each remove one, duplicating a mutation and losing its successor.
        if self
            .is_draining
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return DrainReport::default();
        }
        let _guard = DrainGuard(&self.is_draining);
        let mut report = DrainReport::default();

        loop {
            let Some(head) = self.state.lock().unwrap().pending.first().cloned() else {
                break;
            };
            let mutation = head.mutation.clone();
            let outcome = match &mutation {
                Mutation::Create { local, .. } => {
                    // A create can need a second request, a stop. Sending both
                    // inside one mutation meant a transient failure of the second
                    // repeated the first, so the create is committed to the queue
                    // the moment it lands, and the stop takes its place as an
                    // ordinary mutation with ordinary retries.
                    let local = *local;
                    match self.deliver_create(&head, client, machine).await {
                        Ok(Created::Withdrawn) => {
                            self.change(|state| {
                                if state.pending.first().map(|queued| queued.id) == Some(head.id) {
                                    state.pending.retain(|queued| {
                                        queued.mutation.subject() != EntryId::Local(local)
                                    });
                                }
                            });
                            Ok(())
                        }
                        Ok(Created::Landed(landed)) => {
                            let (timesheet, follow_up, carried) = *landed;
                            self.change(|state| {
                                remember(&mut state.resolved, local, timesheet.id);
                                // The queue can have been emptied while the request
                                // was in flight, by `remove_all` on disconnect.
                                // Touch it only where the drained change stands.
                                if state.pending.first().map(|queued| queued.id) == Some(head.id) {
                                    match follow_up {
                                        Some(follow_up) => {
                                            state.pending[0] = Queued::new(follow_up)
                                        }
                                        None => {
                                            state.pending.remove(0);
                                        }
                                    }
                                    state.pending.retain(|queued| !carried.contains(&queued.id));
                                }
                            });
                            report.resolved.insert(local, timesheet.id);
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
                Mutation::Stop { id, stopped_at } => {
                    match self
                        .deliver_stop(&head, *id, *stopped_at, client, machine, zone)
                        .await
                    {
                        Ok(()) => {
                            self.remove_head(head.id);
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
                _ => match self.apply(&head, client, machine).await {
                    Ok(()) => {
                        self.remove_head(head.id);
                        Ok(())
                    }
                    Err(error) => Err(error),
                },
            };
            match outcome {
                Ok(()) => report.applied += 1,
                // A rejected token fails every request alike. Treated as a refusal
                // of this one change, it would discard the whole queue in one drain.
                // A create whose reply would not decode may well have been saved; it
                // waits for the next drain, which looks for it before posting again.
                Err(error)
                    if error.is_transient()
                        || matches!(
                            error,
                            ServerError::Unauthorized | ServerError::NotConfigured
                        )
                        || (matches!(mutation, Mutation::Create { .. })
                            && matches!(error, ServerError::Decoding { .. })) =>
                {
                    report.stopped_with = Some(error);
                    break;
                }
                Err(error) => {
                    self.remove_head(head.id);
                    report.discarded.push((mutation, error));
                }
            }
        }
        report
    }

    fn remove_head(&self, id: Uuid) {
        self.change(|state| {
            if state.pending.first().map(|queued| queued.id) == Some(id) {
                state.pending.remove(0);
            }
        });
    }

    /// Records, before the request goes, that `head` is being sent.
    fn mark_sent(&self, head: &Queued) {
        let now = self.clock.now();
        self.change(|state| {
            if let Some(first) = state.pending.first_mut()
                && first.id == head.id
            {
                first.attempted_at = Some(now);
            }
        });
    }

    /// Records the stop `head` decided on (or, with `None`, forgets it), before it
    /// is sent, so that a retry sends the same one.
    fn record_stop(&self, head: &Queued, stop: Option<SentStop>) {
        self.change(|state| {
            if let Some(first) = state.pending.first_mut()
                && first.id == head.id
            {
                first.sent_stop = stop;
            }
        });
    }

    /// What the user did later to a create still queued: deleted it, or stopped
    /// it at the earliest of the stops queued for it. With a stop, also the
    /// updates the user made to it before that stop, in order, each with the id
    /// it is queued under.
    fn later_changes(&self, local: Uuid) -> LaterChanges {
        let state = self.state.lock().unwrap();
        let mut later = LaterChanges::default();
        for queued in state.pending.iter().skip(1) {
            match &queued.mutation {
                Mutation::Delete { id } if *id == EntryId::Local(local) => later.deleted = true,
                Mutation::Stop { id, stopped_at } if *id == EntryId::Local(local) => {
                    later.stopped =
                        Some(later.stopped.map_or(*stopped_at, |at| at.min(*stopped_at)));
                    later.stop_seen = true;
                }
                Mutation::Update { id, .. } if *id == EntryId::Local(local) && !later.stop_seen => {
                    later.updates.push((queued.id, queued.mutation.clone()));
                }
                _ => {}
            }
        }
        if later.stopped.is_none() {
            later.updates.clear();
        }
        later
    }

    /// Delivers the create at the head of the queue, once, through the Sheaves
    /// plugin's changes endpoint (phase 4b in `docs/kimai-port.md`).
    ///
    /// The create's local id names it to the server, which applies it at most
    /// once: sent again after a lost reply, it returns the entry the first
    /// attempt made. A running create switches the timer on the server in the
    /// same step: a timer running since before it ends at its start, which is when
    /// the user switched, and one started after it wins from its start, so this
    /// one is saved already ended there.
    async fn deliver_create(
        &self,
        head: &Queued,
        client: &KimaiClient,
        machine: &str,
    ) -> Result<Created, ServerError> {
        let Mutation::Create {
            local,
            target,
            notes,
            begin,
            end,
            logged,
        } = &head.mutation
        else {
            unreachable!("deliver_create takes a create");
        };
        let (mut target, mut notes, mut begin, mut end) =
            (target.clone(), notes.clone(), *begin, *end);
        let later = self.later_changes(*local);
        // The user changed the entry before stopping it: it is sent as the user
        // left it, begun where the last edit put the start, and ended at the
        // stop. Sent running with its first start, it would end another
        // machine's timer at a moment the user never switched. The updates are
        // then done; they are removed once the create lands.
        let mut carried = Vec::new();
        if !later.deleted {
            for (queued_id, update) in &later.updates {
                let Mutation::Update {
                    notes: new_notes,
                    target: new_target,
                    begin: new_begin,
                    end: new_end,
                    ..
                } = update
                else {
                    continue;
                };
                if let Some(new_notes) = new_notes {
                    notes = new_notes.clone();
                }
                if let Some(new_target) = new_target {
                    target = new_target.clone();
                }
                if let Some(new_begin) = new_begin {
                    begin = *new_begin;
                }
                if new_end.is_some() {
                    end = *new_end;
                }
                carried.push(*queued_id);
            }
        }
        let begin = whole_second(begin);
        let mut post_end = end.map(whole_second);
        // Deleted or stopped later in the queue, after an attempt that kept it from
        // being amended. Posted running, it would end another machine's timer for
        // time the user then took back; posted already ended, it touches nothing
        // else, as it would had the stop been folded into it. Never ended before
        // it begins.
        if later.deleted {
            if head.attempted_at.is_none() {
                log::info!("not posting a create the user deleted since");
                return Ok(Created::Withdrawn);
            }
            // It may have landed. Sent again, ended where it began, it either
            // returns the entry the first attempt made or makes one that ends no
            // other timer; the queued delete then removes it.
            post_end = Some(begin);
        } else if post_end.is_none()
            && let Some(stopped) = later.stopped
        {
            post_end = Some(whole_second(stopped).max(begin));
        }
        let (target, notes) = (&target, &notes);
        self.mark_sent(head);
        let tags: &[&str] = if *logged { &[LOGGED_TAG] } else { &[] };
        let (timesheet, applied) = client
            .create_once(
                *local,
                machine,
                &NewTimesheet {
                    project: target.project.id,
                    activity: target.task.id,
                    begin,
                    end: post_end,
                    description: Some(notes.as_str()).filter(|notes| !notes.is_empty()),
                    create_id: None,
                    tags,
                },
            )
            .await?;
        if applied == Outcome::Before {
            log::info!(
                "entry {} was made by an earlier attempt; not made again",
                timesheet.id
            );
        }
        // Made running by an earlier attempt, though the user has since ended it:
        // end it as they did. Found ended though wanted running: someone stopped
        // it since, and that stands.
        let follow_up = match post_end {
            Some(post_end) if timesheet.is_running() => Some(Mutation::Stop {
                id: EntryId::Server(timesheet.id),
                stopped_at: post_end,
            }),
            _ => None,
        };
        // Found made by an earlier attempt, it may not carry what was composed
        // now, so the updates stay queued and are sent as the changes they are.
        if applied == Outcome::Before {
            carried.clear();
        }
        Ok(Created::Landed(Box::new((timesheet, follow_up, carried))))
    }

    /// Delivers a stop. The first time, it reads the entry back and decides what
    /// to end and when (see `decide_stop`), records that decision, and sends it as
    /// a conditional stop: the server applies it only while the entry's end is still
    /// the one that was read. After a lost reply, the same stop goes again under
    /// the same change id, so it applies once. If the end changed in between, the
    /// server says so, and the queue reads and decides again, at most
    /// `MAX_DECISIONS` times in one drain.
    async fn deliver_stop(
        &self,
        head: &Queued,
        id: EntryId,
        stopped_at: Timestamp,
        client: &KimaiClient,
        machine: &str,
        zone: &TimeZone,
    ) -> Result<(), ServerError> {
        let server_id = self.server_id(id).ok_or(ServerError::NotFound)?;
        let stopped_at = whole_second(stopped_at);
        let mut decided = head.sent_stop.clone();
        for _ in 0..MAX_DECISIONS {
            let mut replayed = false;
            let stop = match decided.take() {
                Some(stop) => {
                    replayed = true;
                    stop
                }
                None => {
                    let Some(stop) = self
                        .decide_stop(server_id, stopped_at, client, machine, zone)
                        .await?
                    else {
                        return Ok(());
                    };
                    self.record_stop(head, Some(stop.clone()));
                    stop
                }
            };
            self.mark_sent(head);
            let change = Change::Stop {
                timesheet: stop.timesheet,
                end: stop.end,
                end_was: stop.end_was,
            };
            match client.apply_change(stop.change_id, machine, &change).await {
                Ok((_, Outcome::Conflict)) => {
                    log::info!(
                        "the end of entry {} changed since the stop was decided; deciding again",
                        stop.timesheet
                    );
                    self.record_stop(head, None);
                }
                Ok((_, Outcome::Before)) => {
                    log::info!("the stop of entry {} had landed before", stop.timesheet);
                    return Ok(());
                }
                Ok((_, Outcome::Now)) => return Ok(()),
                // Deleted since it was read: nothing is left to stop.
                Err(ServerError::NotFound) => {
                    log::info!("not stopping entry {}: it was deleted", stop.timesheet);
                    return Ok(());
                }
                // The server now refuses a stop it never saw, though it was decided
                // from a good reading: the entry's start moved past the stop's end,
                // say. Decided again from the entry as it is, it takes the rules
                // for that. A stop decided just now and refused is the user's
                // problem, and is dropped.
                Err(ServerError::Rejected { status: 400, .. }) if replayed => {
                    log::info!(
                        "the server refused the recorded stop of entry {}; deciding again",
                        stop.timesheet
                    );
                    self.record_stop(head, None);
                }
                Err(error) => return landed::<()>(Err(error)),
            }
        }
        Err(ServerError::Network {
            reason: format!("entry {server_id} kept changing while it was being stopped"),
        })
    }

    /// Reads the entry and decides which entry to end, and at what time: what the
    /// user stopped, unless something later than the stop has changed it. `None`
    /// when nothing is to be sent.
    async fn decide_stop(
        &self,
        server_id: i64,
        stopped_at: Timestamp,
        client: &KimaiClient,
        machine: &str,
        zone: &TimeZone,
    ) -> Result<Option<SentStop>, ServerError> {
        let timesheet = match client.timesheet(server_id).await {
            Ok(timesheet) => timesheet,
            // Deleted since: nothing to stop.
            Err(ServerError::NotFound) => {
                log::info!("not sending the stop of entry {server_id}: it was deleted");
                return Ok(None);
            }
            Err(error) => return Err(kept_for_later(error)),
        };
        if timesheet.exported {
            log::info!("not sending the stop of entry {server_id}: it was invoiced");
            return Ok(None);
        }
        let decision = match timesheet.end {
            None => end_for_running(&timesheet, stopped_at),
            Some(end)
                if timesheet
                    .sheaves_end()
                    // A machine with no id never claims an end, and an end recorded
                    // without one is nobody's in particular.
                    .is_some_and(|(by, set)| {
                        !machine.is_empty() && !by.is_empty() && by == machine && set == end
                    }) =>
            {
                // Ended by this machine through the server: by an earlier stop, or
                // by a create saved already ended at the start of a later timer.
                // The user's stop stands if it came first.
                (stopped_at < end).then(|| (server_id, stopped_at.max(timesheet.begin)))
            }
            Some(_) => {
                // Someone else ended it. A trim on another machine ends the entry
                // and starts a new one in the same row, so the stop looks for that
                // run and ends it instead.
                client
                    .active_timesheets()
                    .await
                    .map_err(kept_for_later)?
                    .iter()
                    .find(|running| {
                        // The same day, so that an independent timer started
                        // later for the same work isn't ended by a stale stop.
                        CalendarDate::of(running.begin, zone)
                            == CalendarDate::of(timesheet.begin, zone)
                            && running.project.id == timesheet.project.id
                            && running.activity.id == timesheet.activity.id
                            && running.description == timesheet.description
                            && !running.exported
                    })
                    .and_then(|running| end_for_running(running, stopped_at))
            }
        };
        let Some((target, end)) = decision else {
            log::info!(
                "not sending the stop of entry {server_id}: another client stopped or changed it since"
            );
            return Ok(None);
        };
        // The end the stop will replace: the entry's own, or none for the running
        // run it found in the row.
        let end_was = if target == server_id {
            timesheet.end
        } else {
            None
        };
        Ok(Some(SentStop {
            change_id: Uuid::new_v4(),
            timesheet: target,
            end,
            end_was,
        }))
    }

    /// Sends an update or a delete under the queued change's own id, so a retry
    /// after a lost reply applies once.
    async fn apply(
        &self,
        head: &Queued,
        client: &KimaiClient,
        machine: &str,
    ) -> Result<(), ServerError> {
        let mutation = &head.mutation;
        let server_id = self
            .server_id(mutation.subject())
            .ok_or(ServerError::NotFound)?;
        let change = match mutation {
            Mutation::Create { .. } | Mutation::Stop { .. } => {
                unreachable!("creates and stops have their own delivery")
            }
            Mutation::Update {
                notes,
                target,
                begin,
                end,
                ..
            } => Change::Update {
                timesheet: server_id,
                update: TimesheetUpdate {
                    project: target.as_ref().map(|target| target.project.id),
                    activity: target.as_ref().map(|target| target.task.id),
                    begin: begin.map(whole_second),
                    end: end.map(whole_second),
                    description: notes.as_deref(),
                },
            },
            Mutation::Delete { .. } => Change::Delete {
                timesheet: server_id,
            },
        };
        landed(client.apply_change(head.id, machine, &change).await)
    }

    /// The server id `id` stands for: its own, or the one its create earned.
    pub fn server_id(&self, id: EntryId) -> Option<i64> {
        match id {
            EntryId::Server(id) => Some(id),
            EntryId::Local(local) => self
                .state
                .lock()
                .unwrap()
                .resolved
                .iter()
                .rev()
                .find(|resolution| resolution.local == local)
                .map(|resolution| resolution.server_id),
        }
    }

    /// Applies `change` to the state and persists the result.
    fn change(&self, change: impl FnOnce(&mut Stored)) {
        let mut state = self.state.lock().unwrap();
        change(&mut state);
        if let Err(error) = persistence::write_json(&self.path, &*state) {
            log::error!("could not save the queue: {error}");
        }
    }
}

/// Whether an update queued for the create `local` sets its start.
fn moves_begin(pending: &[Queued], local: Uuid) -> bool {
    pending.iter().any(|queued| {
        matches!(
            &queued.mutation,
            Mutation::Update { id, begin: Some(_), .. } if *id == EntryId::Local(local)
        )
    })
}

/// Where to end `running`, which is still running, for a stop the user made at
/// `stopped_at`, or `None` when something later than the stop moved its start.
fn end_for_running(running: &Timesheet, stopped_at: Timestamp) -> Option<(i64, Timestamp)> {
    if running.begin <= stopped_at {
        Some((running.id, stopped_at))
    } else if seconds_between(stopped_at, running.begin) <= CLOCK_SLACK {
        // Begun a moment after the stop by another machine's clock: the clocks
        // disagree, and the stop ends it where it began.
        Some((running.id, running.begin))
    } else {
        None
    }
}

/// Kimai keeps whole seconds, so times are compared and sent that way.
pub(crate) fn whole_second(time: Timestamp) -> Timestamp {
    Timestamp::from_second(time.as_second()).expect("a whole second of a valid time")
}

/// A read made before a change, failing, says nothing about the change. Taken as
/// its refusal, the drain would discard what the user did; it waits for the next
/// drain instead, unless the token itself was refused.
fn kept_for_later(error: ServerError) -> ServerError {
    match error {
        ServerError::Unauthorized | ServerError::NotConfigured => error,
        error if error.is_transient() => error,
        other => ServerError::Network {
            reason: format!("could not read the entry before changing it: {other}"),
        },
    }
}

/// A write's outcome, with a reply that would not decode counted as the write
/// having landed: the server answered with success, and only reading the answer
/// failed.
fn landed<T>(result: Result<T, ServerError>) -> Result<(), ServerError> {
    match result {
        Ok(_) | Err(ServerError::Decoding { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

fn remember(resolved: &mut Vec<Resolution>, local: Uuid, server_id: i64) {
    resolved.push(Resolution { local, server_id });
    if resolved.len() > HISTORY_LIMIT {
        let excess = resolved.len() - HISTORY_LIMIT;
        resolved.drain(..excess);
    }
}

/// Clears `is_draining` however the drain ends, including when its future is
/// dropped partway through.
struct DrainGuard<'a>(&'a AtomicBool);

impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests;
