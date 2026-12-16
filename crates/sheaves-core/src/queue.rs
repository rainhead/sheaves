//! Local changes waiting to reach the Kimai server, persisted and sent in order.
//!
//! `docs/kimai-port.md` (phase 3) is the design this follows. In short: each
//! change names one Kimai entry and carries the times the user acted at, so a
//! change sent hours late still says what happened. Neither the server nor the
//! client can make a change conditional on nobody having changed the entry since,
//! so where another machine may have acted in between, the queue reads the entry
//! back first and decides, and the day view marks what it can't settle (entries
//! that overlap) for the user. Compare-and-swap through the server's plugin would
//! settle it exactly; that is issue #69.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use jiff::civil::Time;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::calendar_date::CalendarDate;
use crate::clock::Clock;
use crate::kimai::{
    KimaiClient, NewTimesheet, ServerError, Timesheet, TimesheetQuery, TimesheetUpdate, fields,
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
    /// that leaves it unclear whether the server saved a create, the next attempt
    /// looks for it before posting a second one.
    #[serde(default)]
    attempted_at: Option<Timestamp>,
    /// What the last attempt sent, recorded before it went: the entry a stop
    /// ended, which can be another run of the row than the one it names, and the
    /// end it or a create carried. A retry after a lost reply reads these to
    /// recognise its own earlier attempt.
    #[serde(default)]
    sent_to: Option<i64>,
    #[serde(default)]
    sent_end: Option<Timestamp>,
}

impl Queued {
    fn new(mutation: Mutation) -> Self {
        Self {
            id: Uuid::new_v4(),
            mutation,
            attempted_at: None,
            sent_to: None,
            sent_end: None,
        }
    }
}

/// What delivering a create came to.
enum Created {
    /// The entry it made, or found from an earlier attempt, and a change that must
    /// follow it.
    Landed(Box<Timesheet>, Option<Mutation>),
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
    /// The end this queue last wrote to each entry, newest last. A stop that finds
    /// its entry ended reads this to tell its own earlier attempt, or a create it
    /// posted already ended, from another machine's stop.
    #[serde(default)]
    written_ends: Vec<WrittenEnd>,
    /// Whose work this is, or `None` for a queue nobody has claimed yet.
    #[serde(default)]
    owner: Option<Owner>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Resolution {
    local: Uuid,
    server_id: i64,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct WrittenEnd {
    server_id: i64,
    end: Timestamp,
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
                state.written_ends.clear();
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
                state.written_ends.clear();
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
    /// retryable failure. `zone` is the Kimai user's time zone, which the server
    /// reads its list's bounds in.
    pub async fn drain(&self, client: &KimaiClient, zone: &TimeZone) -> DrainReport {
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
                    match self.deliver_create(&head, client, zone).await {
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
                        Ok(Created::Landed(timesheet, follow_up)) => {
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
                                }
                            });
                            report.resolved.insert(local, timesheet.id);
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
                Mutation::Stop { id, stopped_at } => {
                    match self.deliver_stop(&head, *id, *stopped_at, client).await {
                        Ok(()) => {
                            self.remove_head(head.id);
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
                _ => match self.apply(&mutation, client).await {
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

    /// Records, before the request goes, that `head` is being sent, to which
    /// entry and with which end.
    fn mark_sent(&self, head: &Queued, to: Option<i64>, end: Option<Timestamp>) {
        let now = self.clock.now();
        self.change(|state| {
            if let Some(first) = state.pending.first_mut()
                && first.id == head.id
            {
                first.attempted_at = Some(now);
                first.sent_to = to;
                first.sent_end = end;
            }
        });
    }

    /// What the user did later to a create still queued: deleted it, or stopped
    /// it at the earliest of the stops queued for it.
    fn later_changes(&self, local: Uuid) -> (bool, Option<Timestamp>) {
        let state = self.state.lock().unwrap();
        let mut deleted = false;
        let mut stopped: Option<Timestamp> = None;
        for queued in state.pending.iter().skip(1) {
            match &queued.mutation {
                Mutation::Delete { id } if *id == EntryId::Local(local) => deleted = true,
                Mutation::Stop { id, stopped_at } if *id == EntryId::Local(local) => {
                    stopped = Some(stopped.map_or(*stopped_at, |at| at.min(*stopped_at)));
                }
                _ => {}
            }
        }
        (deleted, stopped)
    }

    /// Delivers the create at the head of the queue, once.
    ///
    /// A create sent before, whose fate is unknown, is looked for by the id it
    /// carried, which the server saved with it. A running create first ends the
    /// timer running on the server, at this create's start, which is when the user
    /// switched; Kimai would otherwise end it at its own clock, whenever the request
    /// arrives. A timer someone started after this one began wins from its start:
    /// this create is posted already ended there.
    async fn deliver_create(
        &self,
        head: &Queued,
        client: &KimaiClient,
        zone: &TimeZone,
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
        let begin = whole_second(*begin);
        if head.attempted_at.is_some() {
            let found = self
                .find_created(*local, begin, client, zone)
                .await
                .map_err(kept_for_later)?;
            if let Some(timesheet) = found {
                log::info!(
                    "found entry {} from an earlier attempt; not posting again",
                    timesheet.id
                );
                // Posted already ended, by this queue: a later stop must know that
                // end as its own, not as another machine's.
                if let Some(sent) = head.sent_end
                    && timesheet.end == Some(sent)
                {
                    self.remember_end(timesheet.id, sent);
                }
                // Wanted ended but found running: end it as the user did. Found
                // ended though wanted running: someone stopped it since, and that
                // stands.
                let follow_up = match end {
                    Some(end) if timesheet.is_running() => Some(Mutation::Stop {
                        id: EntryId::Server(timesheet.id),
                        stopped_at: *end,
                    }),
                    _ => None,
                };
                return Ok(Created::Landed(Box::new(timesheet), follow_up));
            }
        }

        let mut post_end = end.map(whole_second);
        // Deleted or stopped later in the queue, after an attempt that kept it from
        // being amended: posted running, it would end another machine's timer for
        // time the user then took back. Withdrawn, or posted already ended, it
        // touches nothing else, as it would had the stop been folded into it.
        let (deleted, stopped) = self.later_changes(*local);
        if deleted {
            log::info!("not posting a create the user deleted since");
            return Ok(Created::Withdrawn);
        }
        if post_end.is_none()
            && let Some(stopped) = stopped
        {
            post_end = Some(whole_second(stopped).max(begin));
        }
        if post_end.is_none() {
            for running in client.active_timesheets().await.map_err(kept_for_later)? {
                if running.begin < begin {
                    let update = TimesheetUpdate {
                        end: Some(begin),
                        ..TimesheetUpdate::default()
                    };
                    // Remembered before it is sent: if the reply is lost after
                    // the server saved it, a later stop must still know the end
                    // as this queue's own.
                    self.remember_end(running.id, begin);
                    match client.update_timesheet(running.id, &update).await {
                        Ok(_) => {}
                        // The server may refuse to end it (its project was hidden,
                        // say). Kimai then ends it at its own clock when this create
                        // lands, and the day view shows the overlap.
                        Err(error) if !error.is_transient() => log::info!(
                            "could not end entry {} where the user switched: {error}",
                            running.id
                        ),
                        Err(error) => return Err(error),
                    }
                } else if running.begin > begin {
                    post_end = Some(post_end.map_or(running.begin, |end| end.min(running.begin)));
                }
            }
        }
        // Without the tag, logged time is still the user's time: it is posted
        // untagged, and the day view marks an overlap it shouldn't, rather than
        // the entry being lost because a tag could not be made.
        let tagged = *logged
            && match client.ensure_tag(LOGGED_TAG).await {
                Ok(()) => true,
                Err(error)
                    if error.is_transient()
                        || matches!(
                            error,
                            ServerError::Unauthorized | ServerError::NotConfigured
                        ) =>
                {
                    return Err(error);
                }
                Err(error) => {
                    log::warn!("posting logged time without its tag: {error}");
                    false
                }
            };
        self.mark_sent(head, None, post_end);
        let tags: &[&str] = if tagged { &[LOGGED_TAG] } else { &[] };
        let timesheet = client
            .create_timesheet(&NewTimesheet {
                project: target.project.id,
                activity: target.task.id,
                begin,
                end: post_end,
                description: Some(notes.as_str()).filter(|notes| !notes.is_empty()),
                create_id: Some(*local),
                tags,
            })
            .await?;
        if let Some(end) = post_end {
            self.remember_end(timesheet.id, end);
        }
        Ok(Created::Landed(Box::new(timesheet), None))
    }

    /// The entry a create sent before saved, found by the id it carried. It is
    /// looked for from the day before the create's start to the day after, since
    /// another machine may have moved it since.
    async fn find_created(
        &self,
        local: Uuid,
        begin: Timestamp,
        client: &KimaiClient,
        zone: &TimeZone,
    ) -> Result<Option<Timesheet>, ServerError> {
        let day = CalendarDate::of(begin, zone);
        let query = TimesheetQuery {
            begin: Some(day.adding_days(-1).civil().to_datetime(Time::midnight())),
            end: Some(
                day.adding_days(1)
                    .civil()
                    .to_datetime(Time::constant(23, 59, 59, 0)),
            ),
            ..TimesheetQuery::default()
        };
        let wanted = local.to_string();
        Ok(client
            .timesheets(&query)
            .await?
            .into_iter()
            .find(|timesheet| timesheet.meta(fields::CREATE_ID) == Some(wanted.as_str())))
    }

    /// Delivers a stop, after reading the entry back. See the design for the
    /// cases; in short, the stop ends what the user stopped, unless something later
    /// than the stop has changed it.
    async fn deliver_stop(
        &self,
        head: &Queued,
        id: EntryId,
        stopped_at: Timestamp,
        client: &KimaiClient,
    ) -> Result<(), ServerError> {
        let server_id = self.server_id(id).ok_or(ServerError::NotFound)?;
        let stopped_at = whole_second(stopped_at);
        // An earlier attempt ended another run of the row and its reply was lost.
        // Found ended where it was sent, it landed; read as another machine's
        // stop, the retry would look for a running run and could end one the user
        // started since.
        if let Some(sent_to) = head.sent_to
            && sent_to != server_id
            && let Some(sent) = head.sent_end
        {
            match client.timesheet(sent_to).await {
                Ok(earlier) if earlier.end == Some(sent) => {
                    log::info!("the stop of entry {server_id} landed on entry {sent_to} before");
                    return Ok(());
                }
                Ok(_) | Err(ServerError::NotFound) => {}
                Err(error) => return Err(kept_for_later(error)),
            }
        }
        let timesheet = match client.timesheet(server_id).await {
            Ok(timesheet) => timesheet,
            // Deleted since: nothing to stop.
            Err(ServerError::NotFound) => {
                log::info!("not sending the stop of entry {server_id}: it was deleted");
                return Ok(());
            }
            Err(error) => return Err(kept_for_later(error)),
        };
        if timesheet.exported {
            log::info!("not sending the stop of entry {server_id}: it was invoiced");
            return Ok(());
        }
        let decision = match timesheet.end {
            None => end_for_running(&timesheet, stopped_at),
            Some(end) if self.wrote_end(server_id, end) => {
                // Ended where this queue ended it: by this stop's earlier attempt, or
                // by a create posted already ended at the start of a later timer. The
                // user's stop stands if it came first.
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
                        running.project.id == timesheet.project.id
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
            return Ok(());
        };
        self.mark_sent(head, Some(target), Some(end));
        // Remembered before it is sent, so that a retry after a lost reply finds
        // the end as its own rather than as another machine's stop. Taken for
        // another machine's, the retry would look for a running entry in the row
        // and could end one the user started since.
        self.remember_end(target, end);
        let update = TimesheetUpdate {
            end: Some(end),
            ..TimesheetUpdate::default()
        };
        let stopped = client.update_timesheet(target, &update).await;
        let had_presence = match &stopped {
            Ok(timesheet) => timesheet.meta(fields::PRESENCE).is_some(),
            Err(_) => false,
        };
        landed(stopped)?;
        // A finished entry carries nothing of presence: the stretches were only ever
        // about the timer while it ran. The stop has landed, so a failure here costs
        // only a stale field on the entry.
        if had_presence && let Err(error) = client.set_meta(target, fields::PRESENCE, "").await {
            log::info!("could not clear what was shared on entry {target}: {error}");
        }
        Ok(())
    }

    async fn apply(&self, mutation: &Mutation, client: &KimaiClient) -> Result<(), ServerError> {
        let server_id = self
            .server_id(mutation.subject())
            .ok_or(ServerError::NotFound)?;
        match mutation {
            Mutation::Create { .. } | Mutation::Stop { .. } => {
                unreachable!("creates and stops have their own delivery")
            }
            Mutation::Update {
                notes,
                target,
                begin,
                end,
                ..
            } => {
                let update = TimesheetUpdate {
                    project: target.as_ref().map(|target| target.project.id),
                    activity: target.as_ref().map(|target| target.task.id),
                    begin: begin.map(whole_second),
                    end: end.map(whole_second),
                    description: notes.as_deref(),
                };
                if let Some(end) = end {
                    self.remember_end(server_id, whole_second(*end));
                }
                landed(client.update_timesheet(server_id, &update).await)?;
            }
            Mutation::Delete { .. } => client.delete_timesheet(server_id).await?,
        }
        Ok(())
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

    /// Whether this queue has written `end` to the entry. Every end it wrote is
    /// kept, not only the latest: an end recorded for a write that then failed
    /// before the server applied it must not hide the one the server still holds.
    fn wrote_end(&self, server_id: i64, end: Timestamp) -> bool {
        self.state
            .lock()
            .unwrap()
            .written_ends
            .iter()
            .any(|written| written.server_id == server_id && written.end == end)
    }

    fn remember_end(&self, server_id: i64, end: Timestamp) {
        self.change(|state| {
            state
                .written_ends
                .retain(|written| !(written.server_id == server_id && written.end == end));
            state.written_ends.push(WrittenEnd { server_id, end });
            if state.written_ends.len() > HISTORY_LIMIT {
                let excess = state.written_ends.len() - HISTORY_LIMIT;
                state.written_ends.drain(..excess);
            }
        });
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
