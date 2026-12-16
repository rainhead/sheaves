//! The application's model: what is on the clock, what happened today, and what
//! Sheaves still owes the Kimai server.
//!
//! Kimai keeps each run of a timer as an entry of its own. The tracker holds the
//! visible day's runs, and the rows the apps show are built from them by
//! [`rows`]: each action an app takes on a row becomes changes to its runs.
//! `docs/kimai-port.md` (phase 3) is the design.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use jiff::Timestamp;
use jiff::civil::Time;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::absence::{Absence, AbsenceResolution};
use crate::budget::{BudgetBasis, ProjectBudget};
use crate::calendar_date::{CalendarDate, Weekday};
use crate::clock::Clock;
use crate::credentials::{CredentialError, CredentialStore, Login};
use crate::kimai::{
    self, Credentials, Customer, KimaiClient, Project, ServerError, Timesheet, TimesheetQuery,
    User, fields, server_key,
};
use crate::models::{Reference, offset_by, seconds_between};
use crate::peers::board::Board;
use crate::peers::{Interval, Noticeboard, Peers, Posted};
use crate::queue::{LOGGED_TAG, Mutation, MutationQueue, Owner, whole_second};
use crate::snapshot::{CachedSnapshot, SnapshotStore};
use crate::tracked_entry::{
    EntryId, ProjectTargets, Run, TimerTarget, TrackedEntry, group_by_project, rows,
};

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Connection {
    NeedsCredentials,
    Connecting,
    Online,
    /// Showing cached data; `reason` explains why the last sync failed.
    Offline {
        reason: String,
    },
}

impl Connection {
    pub fn is_configured(&self) -> bool {
        *self != Connection::NeedsCredentials
    }
}

/// What the menu bar should offer: a timer to stop, one to resume, or nothing.
#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum Activity {
    Idle,
    Running(TrackedEntry),
    /// Stopped, but recently enough that resuming it is the likely next action.
    Recent(TrackedEntry),
}

impl Activity {
    pub fn entry(&self) -> Option<&TrackedEntry> {
        match self {
            Activity::Idle => None,
            Activity::Running(entry) | Activity::Recent(entry) => Some(entry),
        }
    }
}

/// How the machine is powered, as far as polite background traffic cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PowerState {
    PluggedIn,
    Battery,
    /// The user has asked the whole machine to conserve, so ambient network activity
    /// should stop rather than merely slow.
    LowPower,
}

/// Who is signed in, on which server, and the settings Sheaves takes from them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, uniffi::Record)]
pub struct Account {
    pub user_id: i64,
    /// What to call the user: their alias in Kimai, or their user name.
    pub name: String,
    /// The server's address, as signed in with.
    pub server: String,
    /// The user's time zone in Kimai, an IANA name. Kimai files an entry under the
    /// day it starts on in this zone, so "today" is today there.
    pub time_zone: String,
    pub week_start: Weekday,
    /// The hours the user means to work in a week, or 0 when Kimai doesn't say.
    pub weekly_capacity_hours: f64,
}

impl Account {
    pub fn of(user: &User, server: &str) -> Self {
        Self {
            user_id: user.id,
            name: user.display_name().to_string(),
            server: server.to_string(),
            time_zone: user.timezone.clone(),
            week_start: user.first_weekday().unwrap_or(Weekday::Monday),
            weekly_capacity_hours: user.weekly_capacity_seconds() as f64 / 3600.0,
        }
    }

    /// The account's zone, or `fallback` when Kimai names one this machine
    /// doesn't know.
    pub fn zone(&self, fallback: TimeZone) -> TimeZone {
        TimeZone::get(&self.time_zone).unwrap_or(fallback)
    }
}

/// Everything a shell draws, as one value. A shell receives a fresh copy each time
/// anything in it changes.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct TrackerState {
    /// Counts changes, so a shell receiving states out of order can keep the newest.
    pub revision: u64,
    pub connection: Connection,
    pub account: Option<Account>,
    pub targets: Vec<TimerTarget>,
    /// The visible day's rows, with a running timer's row whatever its day.
    pub entries: Vec<TrackedEntry>,
    pub recent_targets: Vec<TimerTarget>,
    /// Ranked by what the user has actually logged, best first.
    pub frequent_targets: Vec<TimerTarget>,
    pub day: CalendarDate,
    pub today: CalendarDate,
    pub last_synced_at: Option<Timestamp>,
    pub pending_count: u32,
    /// Budgets for the projects that have one, keyed by project id.
    pub budgets: HashMap<i64, ProjectBudget>,
    /// Advances while the tracker ticks, so durations stay live.
    pub now: Timestamp,
    /// The last thing worked on today, whether or not it is still running.
    ///
    /// Held separately from `entries` because the panel can browse other days, and
    /// what the menu bar shows should not change just because the user looked at
    /// last Tuesday.
    pub last_active_today: Option<TrackedEntry>,
    /// When the user's other machines saw them, or were told they were here, as
    /// written on the running entry at the last sync. A question about an
    /// absence these overlap no longer applies.
    pub seen_elsewhere: Vec<Interval>,
}

/// How much of an absence another machine may turn out to have seen before the
/// question about it is withdrawn. Machines write once a minute, rounded out to
/// the minute, so the stretch one last saw the user in can land a minute late and
/// reach a minute into a real absence.
pub const LATE_EVIDENCE_SLACK: f64 = 2.0 * crate::peers::POST_EVERY;

/// Seconds of `absence` that `seen` covers, overlaps counted once.
pub fn covered_elsewhere(absence: &Absence, seen: &[Interval]) -> f64 {
    let mut overlaps: Vec<(Timestamp, Timestamp)> = seen
        .iter()
        .map(|stretch| {
            (
                stretch.start.max(absence.began),
                stretch.end.min(absence.ended),
            )
        })
        .filter(|(start, end)| start < end)
        .collect();
    overlaps.sort();
    let mut covered = 0.0;
    let mut reached = absence.began;
    for (start, end) in overlaps {
        let start = start.max(reached);
        if end > start {
            covered += seconds_between(start, end);
            reached = end;
        }
    }
    covered
}

/// How long a stopped timer stays one click away before the menu bar collapses back
/// to a bare icon.
pub const RECENT_ACTIVITY_WINDOW: f64 = 90.0 * 60.0;

impl TrackerState {
    pub fn running_entry(&self) -> Option<&TrackedEntry> {
        self.entries.iter().find(|entry| entry.is_running)
    }

    pub fn activity(&self) -> Activity {
        if let Some(running) = self.running_entry() {
            return Activity::Running(running.clone());
        }
        match &self.last_active_today {
            Some(recent)
                if !recent.is_running
                    && seconds_between(recent.updated_at, self.now) <= RECENT_ACTIVITY_WINDOW =>
            {
                Activity::Recent(recent.clone())
            }
            _ => Activity::Idle,
        }
    }

    pub fn is_today(&self) -> bool {
        self.day == self.today
    }

    /// Whether the question about `absence` still stands: a timer is running that
    /// it could be trimmed from. A prompt stays open for as long as the user leaves
    /// it, and meanwhile another machine may have answered the same question, or
    /// the timer may have been stopped somewhere else. Either way the running
    /// timer, if any, no longer ran through the absence, and the prompt can go.
    pub fn absence_applies(&self, absence: &Absence) -> bool {
        self.running_entry()
            .is_some_and(|entry| absence.trimmed_hours(entry).is_some())
            // Another machine turned out to have seen the user during it, or was
            // told they were here: answered Keep there, say. Then the question
            // is withdrawn, rather than narrowed to what is left, so no answer
            // can trim time another machine saw worked.
            && covered_elsewhere(absence, &self.seen_elsewhere) <= LATE_EVIDENCE_SLACK
    }

    /// The budget to show beside `entry`, or `None` when there is nothing to show.
    pub fn budget_for(&self, entry: &TrackedEntry) -> Option<&ProjectBudget> {
        self.budgets.get(&entry.project.id)
    }

    /// Total hours for the visible day, counting a running timer up to `now`.
    pub fn total_hours(&self) -> f64 {
        self.entries.iter().map(|entry| entry.hours(self.now)).sum()
    }

    /// Targets in the order worth offering them: what was started in this app most
    /// recently, then what the user actually logs, then the rest.
    ///
    /// The server lists every activity of every project, which buries the two or
    /// three things someone does daily under ones they have never touched.
    pub fn ordered_targets(&self) -> Vec<TimerTarget> {
        // Only offer pairs a timer may still start on; history outlives projects.
        let mut available: HashMap<String, &TimerTarget> = HashMap::new();
        for target in &self.targets {
            available.entry(target.id()).or_insert(target);
        }
        let mut seen = HashSet::new();
        self.recent_targets
            .iter()
            .chain(&self.frequent_targets)
            .chain(&self.targets)
            .filter_map(|candidate| available.get(&candidate.id()).copied())
            .filter(|target| seen.insert(target.id()))
            .cloned()
            .collect()
    }

    /// The same ranking, one row per project.
    pub fn ordered_projects(&self) -> Vec<ProjectTargets> {
        group_by_project(&self.ordered_targets())
    }
}

/// How long the visible day may go unchecked before the tracker asks the server
/// uninvited, in seconds, or `None` when it should not ask at all.
///
/// Every user action already syncs on the spot; the probe exists to catch changes
/// made elsewhere, the web timesheet or another machine. Its cadence follows what the
/// request costs: someone mid-workday sees outside edits land within a minute, a
/// machine idle for hours checks occasionally, a battery slows both, and Low Power
/// Mode is the user saying to spend nothing, so the probe stops and syncing goes
/// back to being purely event-driven.
pub fn probe_interval(activity: &Activity, power: PowerState) -> Option<f64> {
    let idle = matches!(activity, Activity::Idle);
    match (power, idle) {
        (PowerState::LowPower, _) => None,
        (PowerState::PluggedIn, true) => Some(10.0 * 60.0),
        (PowerState::PluggedIn, false) => Some(60.0),
        (PowerState::Battery, true) => Some(30.0 * 60.0),
        (PowerState::Battery, false) => Some(5.0 * 60.0),
    }
}

/// Why `connect` did not connect.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum ConnectError {
    #[error(transparent)]
    Server(#[from] ServerError),
    /// The queue still holds changes made on another server or by another user.
    /// Sending them is not an option, see [`Owner`], so the choice is the user's: go
    /// back to the credentials that made them, or connect again discarding them.
    #[error("{count} unsent change{} made under a different Kimai account.", if *.count == 1 { " was" } else { "s were" })]
    UnsentChangesBelongElsewhere { count: usize },
    #[error(transparent)]
    Credentials(#[from] CredentialError),
}

/// What the last budget refresh learned, and when.
///
/// Only a refusal is final. A server that budgets nothing today may budget
/// something next week, and a menu bar app opened at login can run for weeks, so
/// "none" is a slow question rather than a closed one.
#[derive(Clone, Copy, Debug)]
enum BudgetAvailability {
    Unknown,
    Some { as_of: Timestamp },
    None { as_of: Timestamp },
    Refused,
}

/// The server's customers, projects and activities, hidden ones included, so an
/// entry on a hidden project still shows its name.
#[derive(Clone, Debug, Default)]
struct Catalog {
    customers: HashMap<i64, Customer>,
    projects: HashMap<i64, Project>,
    activities: HashMap<i64, String>,
}

impl Catalog {
    /// `timesheet` as the tracker holds it. A list names the project and activity
    /// by id only, so the names come from here; `/active` names them itself.
    fn run_of(&self, timesheet: &Timesheet) -> Run {
        let project = self.projects.get(&timesheet.project.id);
        let project_name = timesheet
            .project
            .name
            .clone()
            .or_else(|| project.map(|project| project.name.clone()))
            .unwrap_or_else(|| format!("Project {}", timesheet.project.id));
        let task_name = timesheet
            .activity
            .name
            .clone()
            .or_else(|| self.activities.get(&timesheet.activity.id).cloned())
            .unwrap_or_else(|| format!("Activity {}", timesheet.activity.id));
        let client = project
            .and_then(|project| self.customers.get(&project.customer))
            .map(|customer| Reference::new(customer.id, customer.name.clone()));
        Run {
            id: EntryId::Server(timesheet.id),
            project: Reference::new(timesheet.project.id, project_name),
            task: Reference::new(timesheet.activity.id, task_name),
            client,
            notes: timesheet.description.clone(),
            begin: timesheet.begin,
            end: timesheet.end,
            is_locked: timesheet.exported,
            is_billable: timesheet.billable,
            is_logged: timesheet.tags.iter().any(|tag| tag == LOGGED_TAG),
            is_pending: false,
            // Kimai keeps no time of last change. When a run ended, or began if it
            // still runs, is what decides how recent it is.
            updated_at: timesheet.end.unwrap_or(timesheet.begin),
        }
    }
}

struct State {
    connection: Connection,
    account: Option<Account>,
    /// The account's zone, or this machine's until an account is known.
    zone: TimeZone,
    targets: Vec<TimerTarget>,
    /// The visible day's runs, and a running one whatever its day.
    runs: Vec<Run>,
    /// Runs of the day before, which may overlap the visible day's but make no
    /// rows.
    context: Vec<Run>,
    /// Built from `runs` after every change.
    entries: Vec<TrackedEntry>,
    recent_targets: Vec<TimerTarget>,
    frequent_targets: Vec<TimerTarget>,
    day: CalendarDate,
    last_synced_at: Option<Timestamp>,
    pending_count: u32,
    budgets: HashMap<i64, ProjectBudget>,
    now: Timestamp,
    last_active_today: Option<TrackedEntry>,
    seen_elsewhere: Vec<Interval>,
    /// When the last sync *began*, however it was triggered and however it ended.
    /// The probe paces itself by this rather than `last_synced_at` so a failing
    /// connection is retried on the probe's cadence, not on every tick.
    last_sync_started_at: Option<Timestamp>,
    account_data_fetched_at: Option<Timestamp>,
    budget_availability: BudgetAvailability,
    catalog: Catalog,
    /// Set once the user navigates away from today, so the tracker stops following
    /// the calendar. Without this, a menu bar app left running for days keeps
    /// logging to whichever day it happened to launch on.
    is_pinned_to_day: bool,
}

impl State {
    fn today(&self, now: Timestamp) -> CalendarDate {
        CalendarDate::of(now, &self.zone)
    }

    /// Rebuilds the rows from the runs.
    fn rebuild(&mut self) {
        self.entries = rows(&self.runs, &self.context, &self.zone, self.now);
    }

    /// The row `entry` names now: the copy an app holds can be out of date, and
    /// its id can be a run's that has since been deleted, invoiced or given a
    /// server id. `queue` maps local ids to the server ids they earned.
    fn row(&self, entry: &TrackedEntry, queue: &MutationQueue) -> Option<TrackedEntry> {
        let mut names = vec![entry.id];
        names.extend(entry.runs.iter().copied());
        let earned: Vec<EntryId> = names
            .iter()
            .filter_map(|id| queue.server_id(*id).map(EntryId::Server))
            .collect();
        names.extend(earned);
        // Only a row of the same day, target, note and invoiced state. When the
        // run the copy is named by was invoiced since, the copy means the open runs
        // left, not the locked row that now holds its id; when a run moved to
        // another row since, the copy means the runs that stayed, and an action
        // must not reach the runs of the row it joined.
        let same_state = |row: &&TrackedEntry| {
            row.is_locked == entry.is_locked
                && row.spent_date == entry.spent_date
                && row.project.id == entry.project.id
                && row.task.id == entry.task.id
                && row.notes == entry.notes
        };
        // The row's own id first: a run that moved to another row since takes the
        // row with it only when nothing else names it.
        self.entries
            .iter()
            .filter(same_state)
            .find(|row| row.is_named_by(entry.id))
            .or_else(|| {
                self.entries
                    .iter()
                    .filter(same_state)
                    .find(|row| names.iter().any(|id| row.is_named_by(*id)))
            })
            .cloned()
    }

    fn runs_of(&self, row: &TrackedEntry) -> Vec<Run> {
        let mut runs: Vec<Run> = self
            .runs
            .iter()
            .filter(|run| row.runs.contains(&run.id))
            .cloned()
            .collect();
        runs.sort_by_key(|run| run.begin);
        runs
    }

    fn running_run(&self) -> Option<&Run> {
        self.runs.iter().find(|run| run.is_running())
    }
}

const MAX_RECENTS: usize = 12;
/// More hours than any entry holds. A number past it, typed by mistake, would
/// move a time past the end of the calendar.
const MAX_HOURS: f64 = 24.0 * 366.0;
const ACCOUNT_DATA_LIFETIME: f64 = 600.0;
/// Budgets cost a request for each project that has one, so they are not
/// recounted on every start and stop.
const BUDGET_LIFETIME: f64 = 300.0;
/// How long an account with nothing to show is left alone. Long, because the answer
/// rarely changes; finite, because it can.
const EMPTY_BUDGET_LIFETIME: f64 = 3600.0;
/// How far back to look when working out what the user actually works on.
const HISTORY_WINDOW_DAYS: i32 = 90;
const HALF_LIFE_DAYS: f64 = 21.0;

type Observer = Arc<dyn Fn(TrackerState) + Send + Sync>;
type PowerProbe = Arc<dyn Fn() -> PowerState + Send + Sync>;

struct Inner {
    client: KimaiClient,
    credentials: Arc<dyn CredentialStore>,
    snapshots: SnapshotStore,
    queue: MutationQueue,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
    /// Syncs run one at a time, in the order they were asked for. A burst of clicks
    /// each enqueue a mutation, and tearing down a drain half way through would
    /// report a failure that never happened; two drains at once would send the same
    /// mutation twice.
    sync_gate: tokio::sync::Mutex<()>,
    syncs_in_flight: AtomicUsize,
    /// Set while `connect` is between installing credentials and claiming the queue
    /// for them; no sync may drain in that window.
    is_changing_credentials: AtomicBool,
    observer: Mutex<Option<Observer>>,
    power: Mutex<PowerProbe>,
    ticker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    revision: AtomicU64,
    /// Counts the changes that make an answer still on its way the wrong one: a
    /// connect, a disconnect, and a move to another day. A request that began
    /// under an earlier count was made for an account or a day the user has
    /// since left, so what it fetched is dropped, and the sync that the change
    /// started fetches it again for the new one.
    scope: AtomicU64,
    /// The Kimai user the stored login says the installed credentials belong to,
    /// or `None` when that is not known yet. The queue's owner and the cached
    /// account are checked against this, never the other way round.
    known_user: Mutex<Option<i64>>,
    /// This machine's presence log, shared through the running entry.
    peers: Mutex<Option<Arc<Peers>>>,
}

/// The application's model.
///
/// Every user action lands in local state first and reaches the server afterwards,
/// through the [`MutationQueue`]. That is what makes the menu bar feel instant and
/// what keeps it working on a dropped connection; the cost is that local state is
/// the truth until a sync succeeds, at which point the server's answer replaces it
/// wholesale.
#[derive(Clone)]
pub struct TimeTracker {
    inner: Arc<Inner>,
}

impl TimeTracker {
    pub fn new(
        client: KimaiClient,
        credentials: Arc<dyn CredentialStore>,
        snapshots: SnapshotStore,
        queue: MutationQueue,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let zone = clock.time_zone();
        let now = clock.now();
        let today = CalendarDate::of(now, &zone);
        let pending_count = queue.count() as u32;
        Self {
            inner: Arc::new(Inner {
                client,
                credentials,
                snapshots,
                queue,
                state: Mutex::new(State {
                    // Not yet known: `bootstrap` reads the login and says. Starting
                    // on "needs credentials" showed a signed-in user, for the moment
                    // the keyring took to answer, a prompt to connect.
                    connection: Connection::Connecting,
                    account: None,
                    zone,
                    targets: Vec::new(),
                    runs: Vec::new(),
                    context: Vec::new(),
                    entries: Vec::new(),
                    recent_targets: Vec::new(),
                    frequent_targets: Vec::new(),
                    day: today,
                    last_synced_at: None,
                    pending_count,
                    budgets: HashMap::new(),
                    now,
                    last_active_today: None,
                    seen_elsewhere: Vec::new(),
                    last_sync_started_at: None,
                    account_data_fetched_at: None,
                    budget_availability: BudgetAvailability::Unknown,
                    catalog: Catalog::default(),
                    is_pinned_to_day: false,
                }),
                clock,
                sync_gate: tokio::sync::Mutex::new(()),
                syncs_in_flight: AtomicUsize::new(0),
                is_changing_credentials: AtomicBool::new(false),
                observer: Mutex::new(None),
                power: Mutex::new(Arc::new(|| PowerState::PluggedIn)),
                ticker: Mutex::new(None),
                revision: AtomicU64::new(0),
                scope: AtomicU64::new(0),
                known_user: Mutex::new(None),
                peers: Mutex::new(None),
            }),
        }
    }

    /// The whole observable state, as it is now.
    pub fn state(&self) -> TrackerState {
        let state = self.inner.state.lock().unwrap();
        self.inner.snapshot_of(&state)
    }

    /// Calls `observer` with the whole state after every change.
    pub fn observe(&self, observer: impl Fn(TrackerState) + Send + Sync + 'static) {
        *self.inner.observer.lock().unwrap() = Some(Arc::new(observer));
        self.inner.changed();
    }

    /// Where the probe learns how the machine is powered. Until a shell says
    /// otherwise, the machine is treated as plugged in.
    pub fn set_power_source(&self, probe: impl Fn() -> PowerState + Send + Sync + 'static) {
        *self.inner.power.lock().unwrap() = Arc::new(probe);
    }

    /// Shares this machine's presence through this tracker's server: on the
    /// user's running entry, where the other machines read it.
    pub fn join(&self, peers: Arc<Peers>) {
        peers.share_on(Arc::new(RunningEntry {
            inner: Arc::downgrade(&self.inner),
        }));
        *self.inner.peers.lock().unwrap() = Some(peers);
        // Tells the peers whose machine this is.
        self.inner.changed();
    }

    // MARK: Lifecycle

    /// Restores cached state, then syncs. Safe to call more than once.
    pub async fn bootstrap(&self) {
        // The login first, so the cache is restored only if it is the login's.
        let login = self
            .inner
            .credentials
            .read()
            .ok()
            .flatten()
            .filter(|login| login.credentials.is_complete());
        *self.inner.known_user.lock().unwrap() = login.as_ref().and_then(|login| login.user_id);
        match login {
            None => {
                self.inner.apply_cached_snapshot(None);
                self.inner
                    .update(|state| state.connection = Connection::NeedsCredentials);
            }
            Some(login) => {
                self.inner
                    .client
                    .set_credentials(Some(login.credentials.clone()));
                // A login saved without its user vouches for nobody, so the server
                // is asked before any cache is believed. Offline, that launch
                // starts without the cache; the login is completed on the first
                // sync that reaches the server.
                if login.user_id.is_none()
                    && let Ok(user) = self.inner.client.current_user().await
                {
                    self.learn_user(user.id);
                }
                self.inner.apply_cached_snapshot(Some(&login.credentials));
                self.sync().await;
                self.start_ticking();
            }
        }
    }

    /// Verifies credentials against the server before storing them, so a typo is
    /// caught at the point the user can still see what they pasted.
    ///
    /// Reconnecting is mostly the *same* person after a token expired, and the queue
    /// exists so their offline work survives exactly that, so it is kept whenever
    /// the server and user match whoever queued it. Otherwise nothing is dropped
    /// without `discarding_unsent_changes`: a silent discard is the data loss this
    /// guards against, merely moved earlier.
    ///
    /// A connect that fails changes nothing: whatever credentials and connection
    /// were in place before are in place after.
    pub async fn connect(
        &self,
        credentials: Credentials,
        discarding_unsent_changes: bool,
    ) -> Result<(), ConnectError> {
        // Whitespace pasted around either value is trimmed here, so every shell gets
        // the same rule.
        let credentials = Credentials::new(&credentials.server, &credentials.token);
        credentials.api_base()?;
        let inner = &self.inner;
        let previous_connection = inner.state.lock().unwrap().connection.clone();
        inner.update(|state| state.connection = Connection::Connecting);
        // Puts everything back unless the connect succeeds, including when the
        // caller drops this future part way through.
        let mut change = CredentialChange {
            inner,
            previous_connection,
            previous_credentials: None,
            succeeded: false,
        };
        // The client is about to speak for someone new while the queue still speaks
        // for whoever came before. Let a sync already in flight finish under the
        // credentials it started with, and hold off any other until the queue has
        // been claimed: a probe or a click in this window would otherwise deliver
        // the old account's work with the new token.
        inner.is_changing_credentials.store(true, Ordering::SeqCst);
        drop(inner.sync_gate.lock().await);
        change.previous_credentials = Some(inner.client.installed_credentials());
        inner.client.set_credentials(Some(credentials.clone()));
        inner.scope.fetch_add(1, Ordering::SeqCst);

        let result = async {
            let user = inner.client.current_user().await?;
            let owner = Owner::new(&credentials.server, user.id);
            let stranded = inner.queue.stranded_count(&owner);
            if stranded > 0 && !discarding_unsent_changes {
                return Err(ConnectError::UnsentChangesBelongElsewhere { count: stranded });
            }
            // The cache describes whoever was connected before. Gone before the new
            // credentials are saved, a crash between the two cannot leave the next
            // launch restoring the old user beside the new token.
            inner.snapshots.clear();
            // The login records the user it was verified to belong to, in the same
            // write as the token, so nothing can later read one without the other.
            inner.credentials.write(Login {
                credentials: credentials.clone(),
                user_id: Some(user.id),
            })?;
            inner.queue.claim(owner);
            Ok(user)
        }
        .await;

        match result {
            Ok(user) => {
                change.succeeded = true;
                drop(change);
                *inner.known_user.lock().unwrap() = Some(user.id);
                let pending = inner.queue.count() as u32;
                let account = Account::of(&user, &credentials.server);
                let fallback = inner.clock.time_zone();
                inner.update(|state| {
                    state.pending_count = pending;
                    inner.forget_account_data(state);
                    state.zone = account.zone(fallback);
                    state.day = state.today(inner.clock.now());
                    state.account = Some(account);
                });
                inner.scope.fetch_add(1, Ordering::SeqCst);
                inner.is_changing_credentials.store(false, Ordering::SeqCst);
                // Ticking starts before the first sync, and the settings check
                // comes last: the caller may drop this future during either, and
                // a connected session must not be left `Connecting` with no
                // ticker because it did.
                self.start_ticking();
                self.sync().await;
                self.check_server_settings().await;
                Ok(())
            }
            // `change` puts the old credentials and connection back as it drops.
            Err(error) => Err(error),
        }
    }

    /// Logs a warning when the server's settings differ from what the sync
    /// depends on. Kimai's settings page overrides `local.yaml`, so a value saved
    /// there can undo it; see `deploy/kimai/README.md`.
    async fn check_server_settings(&self) {
        match self.inner.client.timesheet_config().await {
            Ok(config) => {
                if config.active_entries_hard_limit != 1 {
                    log::warn!(
                        "the server allows {} running entries at once; Sheaves expects 1",
                        config.active_entries_hard_limit
                    );
                }
                if !config.is_allow_future_times {
                    log::warn!("the server refuses entries that end in the future");
                }
                if !config.is_allow_overlapping {
                    log::warn!("the server refuses entries that overlap");
                }
            }
            Err(error) => log::info!("could not read the server's timesheet settings: {error}"),
        }
    }

    pub async fn disconnect(&self) {
        self.stop_ticking();
        // Wait out a sync already in flight, holding its turn, or its refresh lands
        // after the teardown: the old account's entries back on screen and back in
        // the cache the next launch restores. Syncs queued behind this find no
        // credentials.
        let _turn = self.inner.sync_gate.lock().await;
        *self.inner.known_user.lock().unwrap() = None;
        if let Err(error) = self.inner.credentials.delete() {
            log::error!("could not delete the stored credentials: {error}");
        }
        self.inner.queue.remove_all();
        self.inner.client.set_credentials(None);
        self.inner.scope.fetch_add(1, Ordering::SeqCst);
        self.inner.update(|state| {
            self.inner.forget_account_data(state);
            state.pending_count = 0;
            state.connection = Connection::NeedsCredentials;
        });
    }

    // MARK: Syncing

    /// Flushes queued changes, then reloads the visible day from the server.
    ///
    /// Syncs are serialised rather than cancelled, in the order they were asked for.
    pub async fn sync(&self) {
        // Counted down as the guard drops, so a caller that abandons the sync cannot
        // leave the probe believing one is still running.
        let _in_flight = InFlight::enter(&self.inner.syncs_in_flight);
        let _turn = self.inner.sync_gate.lock().await;
        self.perform_sync().await;
    }

    async fn perform_sync(&self) {
        let inner = &self.inner;
        if inner.is_changing_credentials.load(Ordering::SeqCst) {
            return;
        }
        if !inner.client.is_configured() {
            inner.update(|state| state.connection = Connection::NeedsCredentials);
            return;
        }
        let now = inner.clock.now();
        inner.update(|state| {
            state.last_sync_started_at = Some(now);
            let today = state.today(now);
            // Rolls the visible day over at midnight, unless the user is
            // deliberately looking at another day.
            if !state.is_pinned_to_day && state.day != today {
                state.day = today;
                // A running timer belongs in the menu bar whatever its day, and
                // only a refresh that succeeds replaces it: offline, clearing it
                // would leave nothing to stop, and the next start would queue no
                // measured stop for it.
                state.runs.retain(Run::is_running);
                state.context.clear();
                state.last_active_today = None;
            }
        });

        // `connect` is what normally settles whose queue this is, but it writes the
        // credentials before it claims the queue, and a launch after dying in
        // between arrives here with new credentials and the old owner's work.
        // Checked at the drain so that no route to it can deliver someone else's
        // changes.
        match self.queue_belongs_elsewhere().await {
            Ok(true) => {
                log::error!("queued changes belong to another server or user; not sending them");
                let pending = inner.queue.count() as u32;
                // Settings is where this gets resolved: connecting there offers the
                // choice between going back to their owner and discarding them.
                inner.update(|state| {
                    state.pending_count = pending;
                    state.connection = Connection::NeedsCredentials;
                });
                return;
            }
            Ok(false) => {}
            Err(error) => {
                inner.note_sync_failure(&error);
                return;
            }
        }

        // A queue nobody has claimed yet is claimed before anything is sent.
        if inner.queue.owner().is_none()
            && !inner.queue.is_empty()
            && let Some(credentials) = inner.client.installed_credentials()
        {
            match self.current_account().await {
                Ok(account) => inner
                    .queue
                    .claim_if_free(Owner::new(&credentials.server, account.user_id)),
                Err(error) => {
                    inner.note_sync_failure(&error);
                    return;
                }
            }
        }

        let machine = inner
            .peers
            .lock()
            .unwrap()
            .as_ref()
            .map(|peers| peers.machine().to_string())
            .unwrap_or_default();
        let zone = inner.state.lock().unwrap().zone.clone();
        let report = inner.queue.drain(&inner.client, &machine, &zone).await;
        let pending = inner.queue.count() as u32;
        inner.update(|state| {
            adopt(state, &report.resolved);
            state.pending_count = pending;
        });
        if let Some(blocker) = &report.stopped_with {
            // A rejected token stops the drain too, and asks for new credentials.
            inner.note_sync_failure(blocker);
            return;
        }
        for (mutation, error) in &report.discarded {
            log::error!("dropped refused {}: {error}", mutation.summary());
        }
        // A refused change is dropped rather than retried forever; say so, but carry
        // on: the refresh below will show what the server actually holds. Said after
        // the refresh, which would otherwise mark the connection online over it.
        let refused = report.discarded.last().map(|(_, error)| error.to_string());

        match self.refresh().await {
            Err(error) => inner.note_sync_failure(&error),
            Ok(()) => {
                if let Some(reason) = refused {
                    inner.update(|state| state.connection = Connection::Offline { reason });
                }
            }
        }
    }

    async fn refresh(&self) -> Result<(), ServerError> {
        let inner = &self.inner;
        let scope = inner.scope.load(Ordering::SeqCst);
        let account = self.current_account().await?;
        if inner.scope.load(Ordering::SeqCst) != scope {
            return Ok(());
        }
        if let Some(credentials) = inner.client.installed_credentials() {
            // A queue filled before the first sync ever succeeded, or an empty one
            // still naming whoever was connected before, belongs to whoever is
            // connected now.
            inner
                .queue
                .claim_if_free(Owner::new(&credentials.server, account.user_id));
        }
        // The names of projects and activities first: a list gives only their ids.
        self.refresh_account_data_if_stale().await?;
        if inner.scope.load(Ordering::SeqCst) != scope {
            return Ok(());
        }
        let (day, zone) = {
            let state = inner.state.lock().unwrap();
            (state.day, state.zone.clone())
        };
        let query = day_query(day.adding_days(-1), day);
        let (listed, active) = tokio::try_join!(
            inner.client.timesheets(&query),
            inner.client.active_timesheets(),
        )?;
        if active.len() > 1 {
            log::warn!(
                "the server has {} running entries; Sheaves expects one at most",
                active.len()
            );
        }
        // The other machines' parts of what is written on the running entry. This
        // machine's own are left out: rounded out to the minute, they would narrow
        // its own absences, and it needs no telling when it saw the user.
        let machine = inner
            .peers
            .lock()
            .unwrap()
            .as_ref()
            .map(|peers| peers.machine().to_string());
        let seen_elsewhere = active
            .first()
            .map(|running| {
                Board::of(running.meta(fields::PRESENCE)).others(machine.as_deref().unwrap_or(""))
            })
            .unwrap_or_default();
        let now = inner.clock.now();
        let queue = &inner.queue;
        let is_current = inner.update(|state| {
            // The user went to another day, or another account, while the list
            // was coming in. It is not theirs to see, and the sync their move
            // started is fetching the right one.
            if inner.scope.load(Ordering::SeqCst) != scope {
                return false;
            }
            // Runs changed while the list was being fetched, which the next sync
            // will send: the local copy stands, whether changed, added or deleted,
            // until the server has them. Read under the lock the actions change
            // the runs under.
            let unsent = queue.unsent_subjects();
            let unsent_here = |run: &Run| unsent.contains(&run.id);
            let catalog = &state.catalog;
            let mut runs = Vec::new();
            let mut context = Vec::new();
            for timesheet in &listed {
                let run = catalog.run_of(timesheet);
                if run.day(&zone) == day {
                    runs.push(run);
                } else {
                    context.push(run);
                }
            }
            for timesheet in &active {
                if !runs
                    .iter()
                    .any(|run| run.id == EntryId::Server(timesheet.id))
                {
                    context.retain(|run| run.id != EntryId::Server(timesheet.id));
                    runs.push(catalog.run_of(timesheet));
                }
            }
            runs.retain(|run| !unsent_here(run));
            context.retain(|run| !unsent_here(run));
            runs.extend(state.runs.iter().filter(|run| unsent_here(run)).cloned());
            context.extend(state.context.iter().filter(|run| unsent_here(run)).cloned());
            state.runs = runs;
            state.context = context;
            state.seen_elsewhere = seen_elsewhere;
            note_last_activity(state, state.today(now));
            true
        });
        if !is_current {
            return Ok(());
        }
        self.refresh_budgets_if_stale().await;
        let now = inner.clock.now();
        inner.update(|state| {
            // So the rows count a running run up to now, not to the last tick.
            state.now = now;
            state.last_synced_at = Some(now);
            state.connection = Connection::Online;
            prune_recents(state);
        });
        inner.save_snapshot();
        let state = self.state();
        log::info!(
            "sync ok: {} rows, {} targets on {}",
            state.entries.len(),
            state.targets.len(),
            state.day
        );
        Ok(())
    }

    /// The signed-in account, asked of the server when nothing on hand says, and
    /// again with the projects and activities: the user can change their time
    /// zone, first weekday and weekly hours in Kimai, and the zone decides which
    /// day every entry falls on.
    async fn current_account(&self) -> Result<Account, ServerError> {
        let inner = &self.inner;
        let known = *inner.known_user.lock().unwrap();
        let now = inner.clock.now();
        let cached = {
            let state = inner.state.lock().unwrap();
            state
                .account_data_fetched_at
                .is_some_and(|fetched| seconds_between(fetched, now) <= ACCOUNT_DATA_LIFETIME)
                .then(|| state.account.clone())
                .flatten()
        };
        let server = inner
            .client
            .installed_credentials()
            .map(|credentials| credentials.server)
            .unwrap_or_default();
        if let Some(account) = cached
            && known.is_none_or(|known| known == account.user_id)
            && server_key(&account.server) == server_key(&server)
        {
            return Ok(account);
        }
        let scope = inner.scope.load(Ordering::SeqCst);
        let user = inner.client.current_user().await?;
        let account = Account::of(&user, &server);
        let fallback = inner.clock.time_zone();
        let now = inner.clock.now();
        let is_current = inner.update(|state| {
            if inner.scope.load(Ordering::SeqCst) != scope {
                return false;
            }
            state.zone = account.zone(fallback);
            if !state.is_pinned_to_day {
                state.day = state.today(now);
            }
            state.account = Some(account.clone());
            true
        });
        // Whose login this is was learned from the credentials that asked; after
        // a change they are not the installed ones.
        if is_current {
            self.learn_user(user.id);
        }
        Ok(account)
    }

    /// Records who the installed credentials were found to belong to, and saves it
    /// with a stored login that lacks it.
    fn learn_user(&self, user_id: i64) {
        let inner = &self.inner;
        *inner.known_user.lock().unwrap() = Some(user_id);
        let Ok(Some(login)) = inner.credentials.read() else {
            return;
        };
        if login.user_id.is_none()
            && Some(&login.credentials) == inner.client.installed_credentials().as_ref()
        {
            let upgraded = Login {
                user_id: Some(user_id),
                ..login
            };
            if let Err(error) = inner.credentials.write(upgraded) {
                log::error!("could not record the user with the stored login: {error}");
            }
        }
    }

    /// Whether the queue was filled on a server or by a user other than the one the
    /// installed credentials speak for. The server settles most cases without a
    /// request; only a matching server needs the user.
    async fn queue_belongs_elsewhere(&self) -> Result<bool, ServerError> {
        let inner = &self.inner;
        let (Some(owner), Some(credentials)) =
            (inner.queue.owner(), inner.client.installed_credentials())
        else {
            return Ok(false);
        };
        if inner.queue.is_empty() {
            return Ok(false);
        }
        if owner.server != server_key(&credentials.server) {
            return Ok(true);
        }
        // The stored login says whose the credentials are. Only a login saved
        // without its user needs the server asked, once; never the cached account,
        // which can come from a snapshot written under other credentials.
        let known = *inner.known_user.lock().unwrap();
        let user_id = match known {
            Some(user_id) => user_id,
            None => {
                let user = inner.client.current_user().await?;
                self.learn_user(user.id);
                user.id
            }
        };
        Ok(owner.user_id != user_id)
    }

    /// Projects, activities and what the user works on change rarely and cost
    /// several requests, so they are not refetched on every start and stop.
    async fn refresh_account_data_if_stale(&self) -> Result<(), ServerError> {
        let inner = &self.inner;
        let now = inner.clock.now();
        let (is_stale, zone) = {
            let state = inner.state.lock().unwrap();
            let expired = state
                .account_data_fetched_at
                .is_none_or(|fetched| seconds_between(fetched, now) > ACCOUNT_DATA_LIFETIME);
            (expired || state.targets.is_empty(), state.zone.clone())
        };
        if !is_stale {
            return Ok(());
        }
        let scope = inner.scope.load(Ordering::SeqCst);
        let today = CalendarDate::of(now, &zone);
        let history_query = day_query(today.adding_days(-HISTORY_WINDOW_DAYS), today);
        let (customers, projects, activities, history) = tokio::try_join!(
            inner.client.customers(),
            inner.client.projects(),
            inner.client.activities(),
            inner.client.timesheets(&history_query),
        )?;
        let targets = kimai::timer_targets(&customers, &projects, &activities);
        let catalog = Catalog {
            customers: customers
                .into_iter()
                .map(|customer| (customer.id, customer))
                .collect(),
            projects: projects
                .into_iter()
                .map(|project| (project.id, project))
                .collect(),
            activities: activities
                .into_iter()
                .map(|activity| (activity.id, activity.name))
                .collect(),
        };
        let history: Vec<Run> = history
            .iter()
            .map(|timesheet| catalog.run_of(timesheet))
            .collect();
        let frequent = rank_by_usage(&history, today, &zone);
        log::info!(
            "account data: {} targets, {} used in the last {HISTORY_WINDOW_DAYS} days",
            targets.len(),
            frequent.len()
        );
        inner.update(|state| {
            // For an account or a day the user has left since asking: dropped.
            if inner.scope.load(Ordering::SeqCst) != scope {
                return;
            }
            state.catalog = catalog;
            state.targets = targets;
            state.frequent_targets = frequent;
            state.account_data_fetched_at = Some(now);
        });
        Ok(())
    }

    /// Budgets, on a clock of their own.
    ///
    /// Kimai's API reports a project's budget but not how much of it is spent, so
    /// the tracker adds up the project's entries: for the month, when the budget
    /// is monthly, or for all time. That is a request for each project with a
    /// budget, so budgets refresh on a slow timer instead of riding every start
    /// and stop. A budget is a decoration, so nothing here can fail a sync, which
    /// is why it neither returns an error nor touches the connection.
    async fn refresh_budgets_if_stale(&self) {
        let inner = &self.inner;
        let scope = inner.scope.load(Ordering::SeqCst);
        let now = inner.clock.now();
        let (availability, budgeted, zone, customers) = {
            let state = inner.state.lock().unwrap();
            let budgeted: Vec<Project> = state
                .catalog
                .projects
                .values()
                .filter(|project| {
                    project.visible && (project.time_budget > 0 || project.budget > 0.0)
                })
                .cloned()
                .collect();
            (
                state.budget_availability,
                budgeted,
                state.zone.clone(),
                state.catalog.customers.clone(),
            )
        };
        match availability {
            BudgetAvailability::Refused => return,
            BudgetAvailability::Some { as_of } if seconds_between(as_of, now) < BUDGET_LIFETIME => {
                return;
            }
            BudgetAvailability::None { as_of }
                if seconds_between(as_of, now) < EMPTY_BUDGET_LIFETIME =>
            {
                return;
            }
            _ => {}
        }

        let today = CalendarDate::of(now, &zone);
        let first_of_month = jiff::civil::Date::new(today.civil().year(), today.civil().month(), 1)
            .expect("the first of a real month");
        let mut budgets = Vec::new();
        for project in &budgeted {
            let is_monthly = project.budget_type.as_deref() == Some("month");
            let query = TimesheetQuery {
                project: Some(project.id),
                begin: is_monthly.then(|| first_of_month.to_datetime(Time::midnight())),
                ..TimesheetQuery::default()
            };
            match inner.client.timesheets(&query).await {
                Ok(timesheets) => budgets.push(project_budget(
                    project,
                    customers.get(&project.customer),
                    &timesheets,
                    now,
                )),
                Err(ServerError::Unauthorized | ServerError::Forbidden) => {
                    log::info!(
                        "budgets: this token may not read them; the budget display stays off"
                    );
                    inner.update(|state| {
                        if inner.scope.load(Ordering::SeqCst) != scope {
                            return;
                        }
                        state.budgets.clear();
                        state.budget_availability = BudgetAvailability::Refused;
                    });
                    return;
                }
                Err(error) => {
                    // Transient. Leave the last known budgets on screen and ask
                    // again on the next sync.
                    log::error!("budgets: {error}");
                    return;
                }
            }
        }
        log::info!("budgets: {} projects have one to show", budgets.len());
        let as_of = inner.clock.now();
        inner.update(|state| {
            if inner.scope.load(Ordering::SeqCst) != scope {
                return;
            }
            state.budget_availability = if budgets.is_empty() {
                BudgetAvailability::None { as_of }
            } else {
                BudgetAvailability::Some { as_of }
            };
            state.budgets = budgets
                .into_iter()
                .map(|budget| (budget.project_id, budget))
                .collect();
        });
    }

    pub async fn select_day(&self, new_day: CalendarDate) {
        let now = self.inner.clock.now();
        let changed = self.inner.update(|state| {
            state.is_pinned_to_day = new_day != state.today(now);
            if new_day == state.day {
                return false;
            }
            state.day = new_day;
            // Under the state lock, so a refresh that began on the old day finds
            // this before it applies what it fetched.
            self.inner.scope.fetch_add(1, Ordering::SeqCst);
            // As at midnight: a running timer stays until a refresh replaces it.
            state.runs.retain(Run::is_running);
            state.context.clear();
            true
        });
        if changed {
            self.sync().await;
        }
    }

    pub async fn go_to_today(&self) {
        let today = self.today();
        self.select_day(today).await;
    }

    pub async fn shift_day(&self, days: i32) {
        let day = self.inner.state.lock().unwrap().day;
        self.select_day(day.adding_days(days)).await;
    }

    /// Today in the account's zone.
    fn today(&self) -> CalendarDate {
        self.inner.today()
    }

    // MARK: Timer actions

    /// Starts a timer for `target` today, whatever day is shown: Kimai files an
    /// entry under the day it starts. With `notes`, a row today with the same
    /// target and note carries on; without, the latest row today on the target
    /// does, whatever its note.
    ///
    /// Carrying on a row and starting a new one both create an entry from now;
    /// they differ only in the note it gets.
    pub async fn start(&self, target: &TimerTarget, notes: Option<&str>) {
        let inner = &self.inner;
        let today = self.today();
        let notes = notes.map(str::trim);
        let matches = |row: &TrackedEntry| {
            row.spent_date == today
                && !row.is_locked
                && row.target().id() == target.id()
                && notes.is_none_or(|notes| row.notes.as_deref().unwrap_or("") == notes)
        };
        let existing = {
            let state = inner.state.lock().unwrap();
            state
                .entries
                .iter()
                .filter(|row| matches(row))
                .max_by_key(|row| row.updated_at)
                .cloned()
                // The visible day may not be today, and a failed load leaves the
                // list empty, so fall back on the one row the tracker always
                // remembers.
                .or_else(|| state.last_active_today.clone().filter(|row| matches(row)))
        };
        match existing {
            Some(row) if row.is_running => {}
            Some(row) => {
                self.begin_run(&row.target(), row.notes.as_deref().unwrap_or(""))
                    .await
            }
            None => self.begin_run(target, notes.unwrap_or("")).await,
        }
    }

    /// Carries on `entry`'s row: a new entry from now, with its project, task and
    /// note. Kimai's restart endpoint isn't used, since calling it twice makes two
    /// entries.
    pub async fn resume(&self, entry: &TrackedEntry) {
        if entry.is_running || entry.is_locked {
            return;
        }
        let row = {
            let state = self.inner.state.lock().unwrap();
            state.row(entry, &self.inner.queue)
        };
        let row = row.unwrap_or_else(|| entry.clone());
        if row.is_running || row.is_locked {
            return;
        }
        self.begin_run(&row.target(), row.notes.as_deref().unwrap_or(""))
            .await;
    }

    /// Stops whatever runs, then starts a run on `target` from now.
    async fn begin_run(&self, target: &TimerTarget, notes: &str) {
        let inner = &self.inner;
        let local = Uuid::new_v4();
        let now = inner.clock.now();
        // The stop, the new run and both mutations go in under one hold of the
        // state, so a refresh never sees the run without its create.
        inner.update_queued(|state, queued| {
            if let Some(running) = state.running_run().map(|run| run.id) {
                queued.extend(inner.stop_run(state, running, now));
            }
            state.runs.push(Run {
                id: EntryId::Local(local),
                project: target.project.clone(),
                task: target.task.clone(),
                client: target.client.clone(),
                notes: notes.to_string(),
                begin: now,
                end: None,
                is_locked: false,
                is_billable: true,
                is_logged: false,
                is_pending: true,
                updated_at: now,
            });
            note_recent(state, target);
            note_last_activity(state, state.today(now));
            queued.push(Mutation::Create {
                local,
                target: target.clone(),
                notes: notes.to_string(),
                begin: now,
                end: None,
                logged: false,
            });
        });
        self.restart_clock();
        self.queue_changed().await;
    }

    pub async fn stop(&self, entry: &TrackedEntry) {
        if !entry.is_running {
            return;
        }
        let running = {
            let state = self.inner.state.lock().unwrap();
            state
                .row(entry, &self.inner.queue)
                .and_then(|row| state.runs_of(&row).into_iter().find(Run::is_running))
                // Its note or target changed elsewhere since the app drew it: the
                // timer it showed running is still the one to stop.
                .or_else(|| {
                    state
                        .running_run()
                        .filter(|run| run.id == entry.id || entry.runs.contains(&run.id))
                        .cloned()
                })
        };
        let Some(running) = running else {
            return;
        };
        let now = self.inner.clock.now();
        self.inner.update_queued(|state, queued| {
            // `None`: the stop was folded into a still-queued create.
            queued.extend(self.inner.stop_run(state, running.id, now));
            note_last_activity(state, state.today(now));
        });
        self.restart_clock();
        self.queue_changed().await;
    }

    pub async fn toggle(&self, entry: &TrackedEntry) {
        if entry.is_running {
            self.stop(entry).await;
        } else {
            self.resume(entry).await;
        }
    }

    /// Stops whatever is running, wherever it is.
    pub async fn stop_running(&self) {
        let running = self.state().running_entry().cloned();
        if let Some(running) = running {
            self.stop(&running).await;
        }
    }

    /// Sets the note of every run in `entry`'s row. A note edited to match another
    /// row's merges the two.
    pub async fn update_notes(&self, entry: &TrackedEntry, notes: &str) {
        let notes = notes.trim().to_string();
        self.change_each_run(entry, |run| {
            run.notes = notes.clone();
            Mutation::Update {
                id: run.id,
                notes: Some(notes.clone()),
                target: None,
                begin: None,
                end: None,
            }
        })
        .await;
    }

    /// Moves `entry`'s row to another project and task, keeping its times and
    /// notes.
    pub async fn retarget(&self, entry: &TrackedEntry, target: &TimerTarget) {
        if entry.target().id() == target.id() {
            return;
        }
        self.inner.update(|state| note_recent(state, target));
        self.change_each_run(entry, |run| {
            run.project = target.project.clone();
            run.task = target.task.clone();
            run.client = target.client.clone();
            Mutation::Update {
                id: run.id,
                notes: None,
                target: Some(target.clone()),
                begin: None,
                end: None,
            }
        })
        .await;
    }

    /// Applies `change` to each run of `entry`'s row and queues the mutation it
    /// returns. If the server refuses one of them, the others still land, and the
    /// next sync shows the row split, which is what the server holds.
    async fn change_each_run(
        &self,
        entry: &TrackedEntry,
        mut change: impl FnMut(&mut Run) -> Mutation,
    ) {
        if entry.is_locked {
            return;
        }
        let now = self.inner.clock.now();
        let queued_any = self.inner.update_queued(|state, queued| {
            let Some(row) = state.row(entry, &self.inner.queue) else {
                return false;
            };
            if row.is_locked {
                return false;
            }
            for id in &row.runs {
                change_run(state, *id, now, |run| {
                    run.is_pending = true;
                    queued.push(change(run));
                });
            }
            !queued.is_empty()
        });
        if queued_any {
            self.queue_changed().await;
        }
    }

    /// Records `hours` of work on `target` on `day`, with no timer: time done
    /// away from the machine, or on a day already over.
    ///
    /// For today the entry ends now and starts that many hours earlier, but not
    /// before midnight, where it starts instead. For another day it starts where
    /// that day's last entry ends, or at nine when the day is empty, and never
    /// after the day's last second, since Kimai files an entry under the day it
    /// starts. The entry carries the tag `logged`, so the timer that ran meanwhile
    /// isn't marked as overlapping it.
    pub async fn log_time(
        &self,
        target: &TimerTarget,
        day: CalendarDate,
        hours: f64,
        notes: Option<&str>,
    ) {
        if !hours.is_finite() || hours > MAX_HOURS {
            return;
        }
        let seconds = (hours * 3600.0).round();
        if seconds <= 0.0 {
            return;
        }
        let inner = &self.inner;
        let now = whole_second(inner.clock.now());
        let (zone, visible_day) = {
            let state = inner.state.lock().unwrap();
            (state.zone.clone(), state.day)
        };
        let today = CalendarDate::of(now, &zone);
        let midnight = day.start_of_day(&zone);
        let begin = if day == today {
            let from_now = offset_by(now, -seconds);
            from_now.max(midnight)
        } else {
            let last_end = if day == visible_day {
                let state = inner.state.lock().unwrap();
                state
                    .runs
                    .iter()
                    .filter(|run| run.day(&zone) == day)
                    .map(|run| run.end.unwrap_or(now))
                    .max()
            } else {
                // A day the tracker hasn't loaded is read first. Offline, the entry
                // starts at nine and may overlap; it was logged, so it isn't marked.
                let asked_as = inner.client.installed_credentials();
                let read = inner.client.timesheets(&day_query(day, day)).await;
                // The user connected to another account, or left this one, while
                // the day was being read. What they asked to log was meant for
                // the account they left; logging it into the new one would put
                // time on the wrong server, so it is not logged. Read again, it
                // would only place the entry among a stranger's.
                if inner.client.installed_credentials() != asked_as {
                    return;
                }
                match read {
                    Ok(timesheets) => timesheets
                        .iter()
                        .filter(|timesheet| CalendarDate::of(timesheet.begin, &zone) == day)
                        .map(|timesheet| timesheet.end.unwrap_or(now))
                        .max(),
                    Err(error) => {
                        log::info!("could not read {day} to place logged time: {error}");
                        None
                    }
                }
            };
            let last_second = offset_by(day.adding_days(1).start_of_day(&zone), -1.0);
            last_end
                .unwrap_or_else(|| offset_by(midnight, 9.0 * 3600.0))
                .min(last_second)
        };
        let end = offset_by(begin, seconds);
        let notes = notes.map(str::trim).unwrap_or("").to_string();
        let local = Uuid::new_v4();
        inner.update_queued(|state, queued| {
            if day == state.day {
                state.runs.push(Run {
                    id: EntryId::Local(local),
                    project: target.project.clone(),
                    task: target.task.clone(),
                    client: target.client.clone(),
                    notes: notes.clone(),
                    begin,
                    end: Some(end),
                    is_locked: false,
                    is_billable: true,
                    is_logged: true,
                    is_pending: true,
                    updated_at: now,
                });
            }
            note_recent(state, target);
            queued.push(Mutation::Create {
                local,
                target: target.clone(),
                notes,
                begin,
                end: Some(end),
                logged: true,
            });
        });
        self.queue_changed().await;
    }

    /// Sets `entry`'s row to `hours` by changing only its latest run: a stopped
    /// one's end moves, a running one's start moves, so the row adds up to `hours`
    /// now. The row can't be made shorter than its older runs: the latest stops at
    /// zero length. A start that would move before the row's midnight stops there,
    /// and the rest is logged as a finished entry from midnight, so the row stays
    /// on its day.
    pub async fn update_hours(&self, entry: &TrackedEntry, hours: f64) {
        if entry.is_locked || !hours.is_finite() || !(0.0..=MAX_HOURS).contains(&hours) {
            return;
        }
        let inner = &self.inner;
        let now = whole_second(inner.clock.now());
        let (row, runs, zone) = {
            let state = inner.state.lock().unwrap();
            let Some(row) = state.row(entry, &inner.queue) else {
                return;
            };
            let runs = state.runs_of(&row);
            (row, runs, state.zone.clone())
        };
        if row.is_locked {
            return;
        }
        // The latest run is the one that began last, and of two that began
        // together, the one still running or else the one listed last.
        let Some(latest) = runs
            .iter()
            .max_by(|lhs, rhs| {
                lhs.begin
                    .cmp(&rhs.begin)
                    .then(rhs.end.is_some().cmp(&lhs.end.is_some()))
            })
            .cloned()
        else {
            return;
        };
        let older: f64 = runs
            .iter()
            .filter(|run| run.id != latest.id)
            .map(|run| run.seconds(now))
            .sum();
        let mut older = older;
        let mut wanted = (hours * 3600.0 - older).max(0.0).round();
        // The row the run will be in. A running run that began on an earlier day
        // can be moved by this very change into a later one, where it adds to
        // that day's row, not to the row it left: its banked time is that day's
        // other runs of the same row.
        let mut row_day = row.spent_date;
        if latest.is_running() {
            let landing = CalendarDate::of(
                offset_by(now, -wanted).max(row_day.start_of_day(&zone)),
                &zone,
            );
            if landing != row_day {
                let state = inner.state.lock().unwrap();
                older = state
                    .runs
                    .iter()
                    .chain(&state.context)
                    .filter(|run| {
                        run.id != latest.id && run.same_row_as(&latest) && run.day(&zone) == landing
                    })
                    .map(|run| run.seconds(now))
                    .sum();
                wanted = (hours * 3600.0 - older).max(0.0).round();
                row_day = landing;
            }
        }
        let mut mutations = Vec::new();
        let mut logged = None;
        if latest.is_running() {
            let midnight = row_day.start_of_day(&zone);
            let from_now = offset_by(now, -wanted);
            let begin = from_now.max(midnight);
            mutations.push(Mutation::Update {
                id: latest.id,
                notes: None,
                target: None,
                begin: Some(begin),
                end: None,
            });
            if from_now < midnight {
                let rest = seconds_between(from_now, midnight);
                let local = Uuid::new_v4();
                logged = Some((local, midnight, offset_by(midnight, rest)));
                mutations.push(Mutation::Create {
                    local,
                    target: latest.target(),
                    notes: latest.notes.clone(),
                    begin: midnight,
                    end: Some(offset_by(midnight, rest)),
                    logged: true,
                });
            }
            inner.update_queued(|state, queued| {
                queued.extend(mutations);
                change_run(state, latest.id, now, |run| {
                    run.begin = begin;
                    run.is_pending = true;
                });
                if let Some((local, begin, end)) = logged {
                    state.runs.push(Run {
                        id: EntryId::Local(local),
                        begin,
                        end: Some(end),
                        is_logged: true,
                        is_pending: true,
                        updated_at: now,
                        ..latest.clone()
                    });
                }
                note_last_activity(state, state.today(now));
            });
            self.restart_clock();
        } else {
            let end = offset_by(latest.begin, wanted);
            mutations.push(Mutation::Update {
                id: latest.id,
                notes: None,
                target: None,
                begin: None,
                end: Some(end),
            });
            inner.update_queued(|state, queued| {
                queued.extend(mutations);
                change_run(state, latest.id, now, |run| {
                    run.end = Some(end);
                    run.is_pending = true;
                })
            });
        }
        self.queue_changed().await;
    }

    /// Deletes every run of `entry`'s row.
    pub async fn delete(&self, entry: &TrackedEntry) {
        if entry.is_locked {
            return;
        }
        let inner = &self.inner;
        let now = inner.clock.now();
        let deleted = inner.update_queued(|state, queued| {
            let Some(row) = state.row(entry, &inner.queue) else {
                return false;
            };
            if row.is_locked {
                return false;
            }
            state.runs.retain(|run| !row.runs.contains(&run.id));
            // The menu bar's memory of today goes too, or "start on today" would
            // carry on the deleted row instead of starting one.
            if state
                .last_active_today
                .as_ref()
                .is_some_and(|recent| recent.id == row.id || recent.runs.contains(&row.id))
            {
                state.last_active_today = None;
            }
            note_last_activity(state, state.today(now));
            queued.extend(row.runs.iter().map(|id| Mutation::Delete { id: *id }));
            !row.runs.is_empty()
        });
        if deleted {
            self.queue_changed().await;
        }
    }

    // MARK: Absences

    /// Applies what the user chose about a timer that ran while nobody was here.
    ///
    /// Each outcome ends the running entry where the user left, and carrying on
    /// starts a new one where they came back: Kimai keeps runs, so the absence
    /// simply isn't in either.
    pub async fn resolve(
        &self,
        absence: &Absence,
        entry: &TrackedEntry,
        resolution: &AbsenceResolution,
    ) {
        // The question can sit on screen for hours, and in that time the entry can
        // be stopped elsewhere, edited on the web, or deleted. Answer for the row
        // as it is now: the captured copy is only a record of what was asked
        // about. A row that is gone, or no longer running, is no longer ours to
        // trim.
        let (row, seen_elsewhere) = {
            let state = self.inner.state.lock().unwrap();
            (
                state.row(entry, &self.inner.queue),
                state.seen_elsewhere.clone(),
            )
        };
        let Some(row) = row else {
            return;
        };
        // Withdrawn since it was asked, because another machine turned out to have
        // seen the user during it, the question has no answer: answered before
        // the window caught up, it must not trim time that machine saw worked.
        if covered_elsewhere(absence, &seen_elsewhere) > LATE_EVIDENCE_SLACK {
            log::info!("not answering: another machine saw the user during this absence");
            return;
        }
        if row.is_locked {
            return;
        }
        // `None` means this machine has no standing to speak for the row.
        if absence.trimmed_hours(&row).is_none() {
            return;
        }

        match resolution {
            // Keep says the user worked through it, so the other machines are told,
            // and a question they have open about the same stretch stops applying.
            AbsenceResolution::Keep => {
                let peers = self.inner.peers.lock().unwrap().clone();
                if let Some(peers) = peers {
                    peers.vouch(*absence, self.inner.clock.now()).await;
                }
            }
            AbsenceResolution::TrimAndContinue => {
                self.trim(&row, absence.began, Some(absence.ended), None)
                    .await;
            }
            AbsenceResolution::TrimAndStop => {
                self.trim(&row, absence.began, None, None).await;
            }
            AbsenceResolution::TrimAndLog(target) => {
                self.trim(
                    &row,
                    absence.began,
                    Some(absence.ended),
                    Some((absence, target)),
                )
                .await;
            }
        }
    }

    /// Ends `row`'s running run at `left_at`, and when `resuming_at` is given,
    /// starts a new run in the row from then. `logging` records the absence
    /// itself (see `log_absence`), queued last, with them.
    async fn trim(
        &self,
        row: &TrackedEntry,
        left_at: Timestamp,
        resuming_at: Option<Timestamp>,
        logging: Option<(&Absence, &TimerTarget)>,
    ) {
        let inner = &self.inner;
        let now = inner.clock.now();
        // Everything goes in under one hold of the state, queued together, then
        // sent: enqueueing one at a time syncs in between, so a quit in that
        // window would persist a stop with no start behind it, and leave a timer
        // the user asked to keep running stopped, or the absence they asked to
        // log unlogged.
        inner.update_queued(|state, queued| {
            if let Some(running) = state.runs_of(row).into_iter().find(Run::is_running) {
                queued.extend(inner.stop_run(state, running.id, left_at));
                if let Some(resumed_at) = resuming_at {
                    let local = Uuid::new_v4();
                    state.runs.push(Run {
                        id: EntryId::Local(local),
                        begin: resumed_at,
                        end: None,
                        is_pending: true,
                        is_logged: false,
                        updated_at: now,
                        ..running.clone()
                    });
                    queued.push(Mutation::Create {
                        local,
                        target: running.target(),
                        notes: running.notes.clone(),
                        begin: resumed_at,
                        end: None,
                        logged: false,
                    });
                }
                note_last_activity(state, state.today(now));
            }
            if let Some((absence, target)) = logging {
                queued.push(log_absence(state, now, absence, target));
            }
        });
        self.restart_clock();
        self.queue_changed().await;
    }

    // MARK: Local bookkeeping

    async fn queue_changed(&self) {
        let pending = self.inner.queue.count() as u32;
        self.inner.update(|state| state.pending_count = pending);
        self.inner.save_snapshot();
        self.sync().await;
    }

    // MARK: Clock

    fn start_ticking(&self) {
        let weak = Arc::downgrade(&self.inner);
        let handle = tokio::spawn(tick(weak));
        if let Some(previous) = self.inner.ticker.lock().unwrap().replace(handle) {
            previous.abort();
        }
    }

    fn stop_ticking(&self) {
        if let Some(previous) = self.inner.ticker.lock().unwrap().take() {
            previous.abort();
        }
    }

    /// Advances the clock now and re-picks the tick interval.
    fn restart_clock(&self) {
        let now = self.inner.clock.now();
        self.inner.update(|state| state.now = now);
        if self.inner.ticker.lock().unwrap().is_some() {
            self.start_ticking();
        }
    }
}

/// The list query for the entries that began from the start of `first` to the end
/// of `last`, as wall-clock times in the user's zone.
fn day_query(first: CalendarDate, last: CalendarDate) -> TimesheetQuery {
    TimesheetQuery {
        begin: Some(first.civil().to_datetime(Time::midnight())),
        end: Some(last.civil().to_datetime(Time::constant(23, 59, 59, 0))),
        ..TimesheetQuery::default()
    }
}

/// `project`'s budget, with what `timesheets` spent of it at `now`. A time budget
/// counts every entry, a running one up to now; a money budget counts what the
/// billable entries earn. When a project has both, the time budget is shown.
fn project_budget(
    project: &Project,
    customer: Option<&Customer>,
    timesheets: &[Timesheet],
    now: Timestamp,
) -> ProjectBudget {
    let (basis, total, spent) = if project.time_budget > 0 {
        let seconds: f64 = timesheets
            .iter()
            .map(|timesheet| {
                seconds_between(timesheet.begin, timesheet.end.unwrap_or(now)).max(0.0)
            })
            .sum();
        (
            BudgetBasis::Project,
            project.time_budget as f64 / 3600.0,
            seconds / 3600.0,
        )
    } else {
        let earned: f64 = timesheets
            .iter()
            .filter(|timesheet| timesheet.billable)
            .filter_map(|timesheet| timesheet.rate)
            .sum();
        (BudgetBasis::ProjectCost, project.budget, earned)
    };
    ProjectBudget {
        client_id: customer.map(|customer| customer.id),
        client_name: customer.map(|customer| customer.name.clone()),
        budget_is_monthly: project.budget_type.as_deref() == Some("month"),
        currency_code: customer.and_then(|customer| customer.currency.clone()),
        ..ProjectBudget::new(
            project.id,
            project.name.clone(),
            basis,
            Some(total),
            Some(spent),
            Some(total - spent),
        )
    }
}

/// Counts one sync in flight for as long as it lives.
struct InFlight<'a>(&'a AtomicUsize);

/// Records the absence itself against another target, with its real start and
/// end: the meeting you were actually in while the timer sat on something else.
/// Returns the create, for the caller to queue with the trim.
fn log_absence(
    state: &mut State,
    now: Timestamp,
    absence: &Absence,
    target: &TimerTarget,
) -> Mutation {
    let local = Uuid::new_v4();
    if absence.day(&state.zone) == state.day {
        state.runs.push(Run {
            id: EntryId::Local(local),
            project: target.project.clone(),
            task: target.task.clone(),
            client: target.client.clone(),
            notes: String::new(),
            begin: absence.began,
            end: Some(absence.ended),
            is_locked: false,
            is_billable: true,
            is_logged: true,
            is_pending: true,
            updated_at: now,
        });
    }
    note_recent(state, target);
    Mutation::Create {
        local,
        target: target.clone(),
        notes: String::new(),
        begin: absence.began,
        end: Some(absence.ended),
        logged: true,
    }
}

impl<'a> InFlight<'a> {
    fn enter(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Undoes a `connect` that does not succeed, however it ends.
struct CredentialChange<'a> {
    inner: &'a Inner,
    previous_connection: Connection,
    /// `None` until the new credentials are installed.
    previous_credentials: Option<Option<Credentials>>,
    succeeded: bool,
}

impl Drop for CredentialChange<'_> {
    fn drop(&mut self) {
        if !self.succeeded {
            // The old credentials go back before syncs are let through again, or one
            // could drain under the token just refused.
            if let Some(previous) = self.previous_credentials.take() {
                self.inner.client.set_credentials(previous);
                self.inner.scope.fetch_add(1, Ordering::SeqCst);
            }
            let previous_connection = self.previous_connection.clone();
            self.inner
                .update(|state| state.connection = previous_connection);
        }
        self.inner
            .is_changing_credentials
            .store(false, Ordering::SeqCst);
    }
}

/// The ticker: advances `now` so durations stay live, rolls the day over, and syncs
/// when the probe is due. It holds the tracker weakly, so dropping the last
/// `TimeTracker` ends it.
async fn tick(weak: Weak<Inner>) {
    loop {
        // Durations are shown to the minute, so a five-second tick is enough to turn
        // one over promptly. Idle, `now` only drives the "synced N minutes ago"
        // label, and redrawing the menu bar all day for that is waste.
        // `restart_clock` re-picks this the instant a timer changes, so starting one
        // never waits out the idle interval.
        let interval = match weak.upgrade() {
            Some(inner)
                if inner
                    .state
                    .lock()
                    .unwrap()
                    .entries
                    .iter()
                    .any(|e| e.is_running) =>
            {
                5
            }
            Some(_) => 30,
            None => return,
        };
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let Some(inner) = weak.upgrade() else { return };
        let now = inner.clock.now();
        let today = inner.today();
        let rolled_over = inner.update(|state| {
            state.now = now;
            !state.is_pinned_to_day && state.day != today
        });
        if rolled_over || inner.is_probe_due() {
            let tracker = TimeTracker { inner };
            tokio::spawn(async move { tracker.sync().await });
        }
    }
}

impl Inner {
    /// Today in the account's zone.
    fn today(&self) -> CalendarDate {
        self.state.lock().unwrap().today(self.clock.now())
    }

    fn snapshot_of(&self, state: &State) -> TrackerState {
        TrackerState {
            revision: self.revision.load(Ordering::SeqCst),
            connection: state.connection.clone(),
            account: state.account.clone(),
            targets: state.targets.clone(),
            entries: state.entries.clone(),
            recent_targets: state.recent_targets.clone(),
            frequent_targets: state.frequent_targets.clone(),
            day: state.day,
            today: state.today(self.clock.now()),
            last_synced_at: state.last_synced_at,
            pending_count: state.pending_count,
            budgets: state.budgets.clone(),
            now: state.now,
            last_active_today: state.last_active_today.clone(),
            seen_elsewhere: state.seen_elsewhere.clone(),
        }
    }

    /// Applies `change` to the state, rebuilds the rows, then tells the observer.
    fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let result = {
            let mut state = self.state.lock().unwrap();
            let result = change(&mut state);
            state.rebuild();
            // Under the lock, so revisions advance in the order changes were made.
            self.revision.fetch_add(1, Ordering::SeqCst);
            result
        };
        self.changed();
        result
    }

    /// Applies `change` to the state and queues the mutations it pushes, both
    /// under the state's lock, in that order of locks everywhere: state, then
    /// queue. A refresh merging the server's list reads the queue under the
    /// state lock to tell which local runs the server has yet to hear of. Were a
    /// run put in the state and its mutation queued in two steps, the merge could
    /// run between them and drop the run. The caller then calls `queue_changed`.
    fn update_queued<T>(&self, change: impl FnOnce(&mut State, &mut Vec<Mutation>) -> T) -> T {
        self.update(|state| {
            let mut mutations = Vec::new();
            let result = change(state, &mut mutations);
            for mutation in mutations {
                self.queue.enqueue(mutation);
            }
            result
        })
    }

    /// Ends run `id` locally at `stopped_at` and returns the mutation that records
    /// it, or `None` when a still-queued create absorbed the stop instead. Called
    /// inside `update_queued`.
    ///
    /// The time measured here is what counts; Kimai's own stop of a running entry,
    /// when another is created, uses the server's clock whenever the request lands.
    /// That is why switching timers queues this rather than leaning on it.
    fn stop_run(&self, state: &mut State, id: EntryId, stopped_at: Timestamp) -> Option<Mutation> {
        let now = self.clock.now();
        change_run(state, id, now, |run| {
            run.end = Some(stopped_at.max(run.begin));
            run.is_pending = true;
        });
        if let EntryId::Local(local) = id
            && self.queue.amend_create(local, stopped_at)
        {
            return None;
        }
        Some(Mutation::Stop { id, stopped_at })
    }

    fn changed(&self) {
        let peers = self.peers.lock().unwrap().clone();
        if let Some(peers) = peers {
            // Read first: saving the log under the state's lock would hold every
            // other caller up for a disk write.
            let user = self
                .state
                .lock()
                .unwrap()
                .account
                .as_ref()
                .map(|account| account.user_id);
            peers.set_user(user);
        }
        let observer = self.observer.lock().unwrap().clone();
        if let Some(observer) = observer {
            let snapshot = self.snapshot_of(&self.state.lock().unwrap());
            observer(snapshot);
        }
    }

    fn note_sync_failure(&self, error: &ServerError) {
        log::error!("sync failed: {error}");
        self.update(|state| {
            state.connection = if *error == ServerError::Unauthorized {
                Connection::NeedsCredentials
            } else {
                Connection::Offline {
                    reason: error.to_string(),
                }
            }
        });
    }

    /// Everything that describes whichever account was connected a moment ago.
    ///
    /// Shared by `disconnect` and `connect`, because credentials changing means the
    /// same thing in both directions: nothing already on screen is known to describe
    /// the new ones. The cache goes too, or the same stale data returns at the next
    /// launch.
    fn forget_account_data(&self, state: &mut State) {
        self.snapshots.clear();
        state.account = None;
        state.zone = self.clock.time_zone();
        state.targets.clear();
        state.runs.clear();
        state.context.clear();
        state.recent_targets.clear();
        state.frequent_targets.clear();
        state.budgets.clear();
        state.catalog = Catalog::default();
        state.last_active_today = None;
        state.account_data_fetched_at = None;
        state.budget_availability = BudgetAvailability::Unknown;
        state.is_pinned_to_day = false;
        state.last_synced_at = None;
    }

    /// Whether the day has gone unverified long enough, given power and recent
    /// usage, to be worth a request nobody asked for.
    fn is_probe_due(&self) -> bool {
        // Not while one is in flight: syncs queue rather than cancel, so a slow one
        // would bank a queue of ticks to replay back to back on recovery.
        if self.syncs_in_flight.load(Ordering::SeqCst) > 0 {
            return false;
        }
        let power = (self.power.lock().unwrap().clone())();
        let (activity, configured, last_started) = {
            let state = self.state.lock().unwrap();
            let snapshot = self.snapshot_of(&state);
            (
                snapshot.activity(),
                state.connection.is_configured(),
                state.last_sync_started_at,
            )
        };
        if !configured {
            return false;
        }
        let Some(interval) = probe_interval(&activity, power) else {
            return false;
        };
        last_started.is_none_or(|started| seconds_between(started, self.clock.now()) >= interval)
    }

    /// Restores the cache, if it belongs to the login's user on the login's
    /// server. `login` is the stored login's credentials: one whose user is not
    /// known yet vouches for no cache.
    fn apply_cached_snapshot(&self, login: Option<&Credentials>) {
        let Some(snapshot) = self.snapshots.load() else {
            return;
        };
        // A cache written for anyone but the login's user describes someone else's
        // timesheet, however it came to be left behind. With credentials whose user
        // is not known, no cache can be vouched for.
        let vouched = match (*self.known_user.lock().unwrap(), login) {
            (Some(known), Some(login)) => snapshot.account.as_ref().is_some_and(|account| {
                account.user_id == known && server_key(&account.server) == server_key(&login.server)
            }),
            (_, None) => true,
            (None, Some(_)) => false,
        };
        if !vouched {
            log::info!("the cache is not the stored login's; starting without it");
            self.snapshots.clear();
            return;
        }
        let fallback = self.clock.time_zone();
        let now = self.clock.now();
        self.update(|state| {
            let by_id: HashMap<String, &TimerTarget> = snapshot
                .targets
                .iter()
                .map(|target| (target.id(), target))
                .collect();
            state.recent_targets = snapshot
                .recent_target_ids
                .iter()
                .filter_map(|id| by_id.get(id).map(|target| (*target).clone()))
                .collect();
            state.frequent_targets = snapshot
                .frequent_target_ids
                .iter()
                .filter_map(|id| by_id.get(id).map(|target| (*target).clone()))
                .collect();
            if let Some(account) = &snapshot.account {
                state.zone = account.zone(fallback);
            }
            state.account = snapshot.account.clone();
            state.day = state.today(now);
            state.targets = snapshot.targets.clone();
            let day = state.day;
            let zone = state.zone.clone();
            state.runs = snapshot
                .runs
                .iter()
                .filter(|run| run.day(&zone) == day || run.is_running())
                .cloned()
                .collect();
            // Restored so the panel draws a budget immediately, but deliberately
            // without restoring the refresh's clock: an empty cache cannot tell
            // "this account has none" from "not asked yet", so the next sync asks
            // again.
            state.budgets = snapshot
                .budgets
                .iter()
                .map(|budget| (budget.project_id, budget.clone()))
                .collect();
            state.last_synced_at = snapshot.saved_at;
            note_last_activity(state, state.today(now));
        });
    }

    fn save_snapshot(&self) {
        let snapshot = {
            let state = self.state.lock().unwrap();
            CachedSnapshot {
                account: state.account.clone(),
                targets: state.targets.clone(),
                runs: state.runs.clone(),
                recent_target_ids: state.recent_targets.iter().map(TimerTarget::id).collect(),
                frequent_target_ids: state.frequent_targets.iter().map(TimerTarget::id).collect(),
                budgets: state.budgets.values().cloned().collect(),
                saved_at: Some(state.last_synced_at.unwrap_or_else(|| self.clock.now())),
            }
        };
        if let Err(error) = self.snapshots.save(&snapshot) {
            log::error!("could not save the snapshot: {error}");
        }
    }
}

/// Applies `change` to run `id`, if the tracker holds it.
fn change_run(state: &mut State, id: EntryId, now: Timestamp, change: impl FnOnce(&mut Run)) {
    let Some(run) = state.runs.iter_mut().find(|run| run.id == id) else {
        return;
    };
    change(run);
    // A local change is an update, and recency decides what the menu bar offers:
    // without this, stopping a long-running timer offline reads as hours-old
    // activity and the resume button vanishes.
    run.updated_at = now;
}

fn note_recent(state: &mut State, target: &TimerTarget) {
    state
        .recent_targets
        .retain(|recent| recent.id() != target.id());
    state.recent_targets.insert(0, target.clone());
    state.recent_targets.truncate(MAX_RECENTS);
}

/// The board the machines share: the user's running entry, read fresh each time,
/// since the point is to see what the other machines wrote since.
struct RunningEntry {
    inner: Weak<Inner>,
}

#[async_trait::async_trait]
impl Noticeboard for RunningEntry {
    async fn running(&self) -> Result<Option<Posted>, String> {
        let inner = self.inner.upgrade().ok_or("the tracker has gone")?;
        let is_running = inner.state.lock().unwrap().running_run().is_some();
        // Nothing running as far as this machine knows: no request. A timer
        // started elsewhere shows up at the next probe, within a minute or five,
        // and is shared from then on.
        if !is_running {
            return Ok(None);
        }
        let active = inner
            .client
            .active_timesheets()
            .await
            .map_err(|error| error.to_string())?;
        Ok(active.into_iter().next().map(|entry| Posted {
            entry_id: entry.id,
            timer_started_at: entry.begin,
            presence: entry.meta(fields::PRESENCE).map(str::to_string),
        }))
    }

    async fn post(&self, entry_id: i64, presence: &str) -> Result<(), String> {
        let inner = self.inner.upgrade().ok_or("the tracker has gone")?;
        let entry = inner
            .client
            .set_meta(entry_id, fields::PRESENCE, presence)
            .await
            .map_err(|error| error.to_string())?;
        // Stopped between the read and the write: a finished entry carries
        // nothing, so the write is undone.
        if !entry.is_running() {
            inner
                .client
                .set_meta(entry_id, fields::PRESENCE, "")
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn may_post(&self) -> bool {
        let Some(inner) = self.inner.upgrade() else {
            return false;
        };
        let power = inner.power.lock().unwrap().clone();
        power() != PowerState::LowPower
    }
}

/// Swaps local ids for the server ids their creates earned, without waiting for
/// the refetch: otherwise a stop in that window targets an id the server has
/// never heard of.
fn adopt(state: &mut State, resolved: &HashMap<Uuid, i64>) {
    if resolved.is_empty() {
        return;
    }
    let swap = |id: &mut EntryId| {
        if let EntryId::Local(local) = *id
            && let Some(&server_id) = resolved.get(&local)
        {
            *id = EntryId::Server(server_id);
            true
        } else {
            false
        }
    };
    for run in &mut state.runs {
        if swap(&mut run.id) {
            run.is_pending = false;
        }
    }
    if let Some(recent) = &mut state.last_active_today {
        swap(&mut recent.id);
        for id in &mut recent.runs {
            swap(id);
        }
    }
}

/// Remembers the most recent thing worked on today, for the menu bar.
fn note_last_activity(state: &mut State, today: CalendarDate) {
    state.rebuild();
    // Only today's running timer is today's activity: a past day's row must not
    // evict what the menu bar knows about today.
    if let Some(running) = state.entries.iter().find(|entry| entry.is_running)
        && running.spent_date == today
    {
        state.last_active_today = Some(running.clone());
        return;
    }
    let stopped = state
        .entries
        .iter()
        .filter(|entry| !entry.is_running && entry.spent_date == today)
        .max_by_key(|entry| entry.updated_at)
        .cloned();
    if state.day == today {
        // Today's list is authoritative, even about there being nothing.
        state.last_active_today = stopped;
    } else if stopped.is_some() {
        // A past day's list can only add what it happens to know about today.
        state.last_active_today = stopped;
    }
}

/// Drops recents for targets a timer may no longer start on.
fn prune_recents(state: &mut State) {
    if state.targets.is_empty() {
        return;
    }
    let available: HashSet<String> = state.targets.iter().map(TimerTarget::id).collect();
    state
        .recent_targets
        .retain(|recent| available.contains(&recent.id()));
}

/// Ranks project and task pairs by how much the user really works on them.
///
/// Frequency alone would pin last quarter's project to the top for weeks after it
/// ended; recency alone would let one stray entry outrank a daily habit. Each run
/// contributes a weight that falls off with its age, so the ordering follows what
/// someone is working on now without forgetting the whole quarter.
pub fn rank_by_usage(runs: &[Run], today: CalendarDate, zone: &TimeZone) -> Vec<TimerTarget> {
    let mut scores: HashMap<String, f64> = HashMap::new();
    let mut targets: HashMap<String, TimerTarget> = HashMap::new();
    for run in runs {
        let target = run.target();
        let days_ago = f64::from(today.days_since(run.day(zone)).max(0));
        *scores.entry(target.id()).or_default() += (-days_ago / HALF_LIFE_DAYS).exp();
        targets.insert(target.id(), target);
    }
    let mut ranked: Vec<(String, f64)> = scores.into_iter().collect();
    // Ties sort by id so the order never shuffles between syncs.
    ranked.sort_by(|(lhs_id, lhs), (rhs_id, rhs)| {
        rhs.partial_cmp(lhs)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| lhs_id.cmp(rhs_id))
    });
    ranked
        .into_iter()
        .filter_map(|(id, _)| targets.remove(&id))
        .collect()
}

#[cfg(test)]
mod tests;
