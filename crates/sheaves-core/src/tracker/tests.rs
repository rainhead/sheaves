//! The tracker against a fake Kimai. Each test acts as the user would, on one
//! machine or two, and checks what the server holds afterwards as well as what
//! the apps are shown. Assertions are on the method and body of a request, never
//! on how many requests were made: a change the tracker threw away would look
//! the same as one it delivered.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use super::*;
use crate::clock::ManualClock;
use crate::credentials::MemoryCredentialStore;
use crate::fake_kimai::{FakeCall, FakeKimai, FakeTimesheet, FakeUser, FaultKind};
use crate::test_support::fixture::{
    self, ARCHIVE, DEVELOPMENT, Machine, SERVER, SUPPORT, WEBSITE, at, support_meetings, today,
    website_design, website_development, zone,
};
use crate::test_support::{Held, Scripted, StubTransport};
use crate::transport::{Method, Request, Response, Transport};

// MARK: Helpers

/// A fake server whose clock is the second value, which a test moves to say what
/// time the server thinks it is.
/// Waits until `ready` holds, and fails the test, naming `what`, if it doesn't
/// within five seconds. A test that waits on an event it staged would otherwise
/// hang the whole run when the event never comes.
async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let waiting = async {
        while !ready() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    };
    if tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
        .await
        .is_err()
    {
        panic!("timed out after 5 seconds waiting for {what}");
    }
}

fn server() -> (Arc<FakeKimai>, Arc<ManualClock>) {
    let clock = fixture::clock(at(0.0));
    (fixture::server(clock.clone()), clock)
}

/// A machine signed in, its clock at nine, that has synced.
async fn machine(fake: &Arc<FakeKimai>) -> Machine {
    machine_at(fake, 0.0).await
}

async fn machine_at(fake: &Arc<FakeKimai>, minutes: f64) -> Machine {
    let machine = Machine::new(fake.clone(), at(minutes));
    machine.tracker.sync().await;
    machine
}

/// A finished entry on `target` from `from` to `to` minutes after nine, with no
/// note, put on the server as another client would.
fn insert(fake: &FakeKimai, target: &TimerTarget, from: f64, to: f64) -> i64 {
    insert_noted(fake, target, "", from, to)
}

fn insert_noted(fake: &FakeKimai, target: &TimerTarget, notes: &str, from: f64, to: f64) -> i64 {
    fake.insert(fixture::timesheet(
        fake,
        target,
        notes,
        at(from),
        Some(at(to)),
    ))
}

fn insert_running(fake: &FakeKimai, target: &TimerTarget, notes: &str, from: f64) -> i64 {
    fake.insert(fixture::timesheet(fake, target, notes, at(from), None))
}

/// The row on the machine's day view with `notes`.
fn row(machine: &Machine, notes: &str) -> TrackedEntry {
    let state = machine.tracker.state();
    state
        .entries
        .iter()
        .find(|row| row.notes.as_deref().unwrap_or("") == notes)
        .unwrap_or_else(|| panic!("no row with notes {notes:?} in {:#?}", state.entries))
        .clone()
}

/// What the fake was asked to change, with each update, stop and delete that went
/// through the changes endpoint shown as the request Kimai's own API would have
/// taken for it: a `PATCH` or `DELETE` of `timesheets/{id}`, whose body holds the
/// fields the change set (a stop sets only `end`). Creates stay as they were sent,
/// to `sheaves/changes`.
fn changes_as_requests(fake: &FakeKimai) -> Vec<FakeCall> {
    fake.writes()
        .into_iter()
        .map(|mut call| {
            if !call.is(Method::Post, "sheaves/changes") {
                return call;
            }
            let body = call.body.clone();
            if let Some(update) = body.get("update") {
                let mut fields = update.clone();
                let id = fields.as_object_mut().and_then(|f| f.remove("timesheet"));
                call.method = Method::Patch;
                call.path = format!("timesheets/{}", id.unwrap_or_default());
                call.body = fields;
            } else if let Some(stop) = body.get("stop") {
                call.method = Method::Patch;
                call.path = format!("timesheets/{}", stop["timesheet"]);
                call.body = serde_json::json!({"end": stop["end"]});
            } else if let Some(delete) = body.get("delete") {
                call.method = Method::Delete;
                call.path = format!("timesheets/{}", delete["timesheet"]);
                call.body = serde_json::Value::Null;
            }
            call
        })
        .collect()
}

/// The requests of `method` to `path`.
fn writes(fake: &FakeKimai, method: Method, path: &str) -> Vec<FakeCall> {
    changes_as_requests(fake)
        .into_iter()
        .filter(|call| call.is(method, path))
        .collect()
}

fn gets(fake: &FakeKimai, path: &str) -> Vec<FakeCall> {
    fake.calls()
        .into_iter()
        .filter(|call| call.is(Method::Get, path))
        .collect()
}

fn instant(value: &Value) -> Timestamp {
    crate::kimai::parse_time(
        value
            .as_str()
            .unwrap_or_else(|| panic!("no time in {value}")),
    )
    .unwrap()
}

/// What the server holds for each entry: its start and its end in minutes after
/// nine, in the order of their ids. `None` for a running one.
fn spans(fake: &FakeKimai) -> Vec<(f64, Option<f64>)> {
    let minutes = |time: Timestamp| crate::models::seconds_between(at(0.0), time) / 60.0;
    fake.timesheets()
        .iter()
        .map(|entry| (minutes(entry.begin), entry.end.map(minutes)))
        .collect()
}

/// A transport that passes everything to the fake server except the requests for
/// a project's entries, which are how budgets are added up. Those answer with
/// `status` while it is set, and are counted either way.
struct BudgetGate {
    fake: Arc<FakeKimai>,
    status: std::sync::Mutex<Option<u16>>,
    asked: std::sync::atomic::AtomicUsize,
}

impl BudgetGate {
    fn new(fake: &Arc<FakeKimai>, status: Option<u16>) -> Arc<Self> {
        Arc::new(Self {
            fake: fake.clone(),
            status: std::sync::Mutex::new(status),
            asked: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn answer_with(&self, status: Option<u16>) {
        *self.status.lock().unwrap() = status;
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Transport for BudgetGate {
    async fn send(&self, request: Request) -> Result<Response, ServerError> {
        let is_budget_read = request.method == Method::Get
            && request.url.path().ends_with("/timesheets")
            && request.url.query_pairs().any(|(key, _)| key == "project");
        if is_budget_read {
            self.asked.fetch_add(1, Ordering::SeqCst);
            if let Some(status) = *self.status.lock().unwrap() {
                return Ok(Response {
                    status,
                    headers: Vec::new(),
                    body: br#"{"message":"No"}"#.to_vec(),
                });
            }
        }
        self.fake.send(request).await
    }
}

/// A tracker made by hand, for tests of the stored login.
fn tracker_with_login(
    transport: Arc<dyn Transport>,
    directory: &Path,
    login: Login,
    now: Timestamp,
) -> (TimeTracker, Arc<MemoryCredentialStore>) {
    tracker_on(transport, directory, Some(login), None, now)
}

/// A tracker made by hand: with `login` in its store, or none, and `installed`
/// credentials already given to its client, or none.
fn tracker_on(
    transport: Arc<dyn Transport>,
    directory: &Path,
    login: Option<Login>,
    installed: Option<Credentials>,
    now: Timestamp,
) -> (TimeTracker, Arc<MemoryCredentialStore>) {
    let store = Arc::new(MemoryCredentialStore::new(login));
    let clock: Arc<dyn Clock> = fixture::clock(now);
    let tracker = TimeTracker::new(
        KimaiClient::new(installed, transport, 0.0),
        store.clone(),
        SnapshotStore::new(directory.join("cache.json")),
        MutationQueue::open(directory.join("queue.json"), clock.clone()),
        clock,
    );
    (tracker, store)
}

const COLLEAGUE_TOKEN: &str = "colleague-token";
const COLLEAGUE: i64 = 4242;

/// Gives the server a second user, whose entries nobody here may touch.
fn add_colleague(fake: &FakeKimai) {
    fake.add_user(FakeUser {
        id: COLLEAGUE,
        username: "kim".to_string(),
        alias: None,
        timezone: "America/Los_Angeles".to_string(),
        preferences: Vec::new(),
        token: COLLEAGUE_TOKEN.to_string(),
    });
}

// MARK: Syncing and what is shown

mod syncing {
    use super::*;

    #[tokio::test]
    async fn sync_populates_state() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -120.0, -60.0);
        let mac = Machine::new(fake.clone(), at(0.0));

        mac.tracker.sync().await;

        let state = mac.tracker.state();
        assert_eq!(state.connection, Connection::Online);
        let account = state.account.unwrap();
        assert_eq!(account.name, "Pat Example");
        assert_eq!(account.server, SERVER);
        assert_eq!(account.week_start, Weekday::Monday);
        assert_eq!(account.weekly_capacity_hours, 35.0);
        assert_eq!(state.entries.len(), 1);
        // Website's two activities and Support's global one; Archive is hidden.
        assert_eq!(state.targets.len(), 3);
        assert!(
            state
                .targets
                .iter()
                .all(|target| target.project.id != ARCHIVE)
        );
        assert!(state.last_synced_at.is_some());
        assert_eq!(state.day, today());
    }

    /// Projects, activities and history cost several requests and change about
    /// never; a burst of clicks should not download them again.
    #[tokio::test]
    async fn caches_account_data() {
        let (fake, _) = server();
        let mac = Machine::new(fake.clone(), at(0.0));

        mac.tracker.sync().await;
        mac.tracker.sync().await;
        mac.tracker.sync().await;

        assert_eq!(gets(&fake, "projects").len(), 1);
        assert_eq!(gets(&fake, "customers").len(), 1);
        assert_eq!(gets(&fake, "activities").len(), 1);
        assert_eq!(gets(&fake, "users/me").len(), 1);
        // The day's list and the running entry, on every sync.
        assert_eq!(gets(&fake, "timesheets/active").len(), 3);
    }

    #[tokio::test]
    async fn stays_usable_offline() {
        let (fake, _) = server();
        fake.go_offline();
        let mac = Machine::new(fake.clone(), at(0.0));

        mac.tracker.sync().await;

        assert!(matches!(
            mac.tracker.state().connection,
            Connection::Offline { .. }
        ));
    }

    #[tokio::test]
    async fn select_day_reloads() {
        let (fake, _) = server();
        let yesterday = insert(&fake, &website_development(), -24.0 * 60.0, -23.0 * 60.0);
        let mac = machine(&fake).await;
        assert!(mac.tracker.state().entries.is_empty());

        mac.tracker.shift_day(-1).await;

        let state = mac.tracker.state();
        assert_eq!(state.day, today().adding_days(-1));
        assert!(!state.is_today());
        assert_eq!(state.entries[0].id, EntryId::Server(yesterday));
        mac.tracker.go_to_today().await;
        assert!(mac.tracker.state().is_today());
        assert!(mac.tracker.state().entries.is_empty());
    }

    #[tokio::test]
    async fn totals_the_day() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -180.0, -90.0);
        insert(&fake, &support_meetings(), -60.0, -15.0);
        let mac = machine(&fake).await;

        assert_eq!(mac.tracker.state().total_hours(), 2.25);
    }

    /// Kimai files an entry under the day it starts, in the user's own zone, so
    /// "today" is today there, not on the machine.
    #[tokio::test]
    async fn today_is_the_day_in_the_users_zone() {
        let (fake, _) = server();
        // 09:00 in Los Angeles is already the next morning in Auckland.
        fake.set_time_zone("Pacific/Auckland");
        let mac = machine(&fake).await;

        let state = mac.tracker.state();
        assert_eq!(state.today, today().adding_days(1));
        assert_eq!(state.day, today().adding_days(1));
    }

    /// An entry on a project that has since been hidden still shows with its
    /// name, since the day's list names only ids.
    #[tokio::test]
    async fn an_entry_on_a_hidden_project_keeps_its_name() {
        let (fake, _) = server();
        let archived = TimerTarget {
            project: Reference::new(ARCHIVE, "Archive"),
            task: Reference::new(fixture::MEETINGS, "Meetings"),
            client: None,
        };
        insert(&fake, &archived, -120.0, -60.0);
        let mac = machine(&fake).await;

        let rows = mac.tracker.state().entries;
        assert_eq!(rows[0].project.name, "Archive");
        assert_eq!(rows[0].task.name, "Meetings");
    }

    #[tokio::test]
    async fn reports_decoding_failures() {
        let stub = StubTransport::new(vec![Scripted::ok(r#"{"id": 1}"#)]);
        let directory = tempfile::tempdir().unwrap();
        let (tracker, _) = tracker_with_login(
            stub,
            directory.path(),
            Login {
                credentials: fixture::credentials(),
                user_id: Some(2),
            },
            at(0.0),
        );

        tracker.bootstrap().await;

        let Connection::Offline { reason } = tracker.state().connection else {
            panic!("expected an offline connection, got {:?}", tracker.state());
        };
        assert!(reason.contains("users/me"), "{reason}");
    }

    /// The user starts a timer while a sync is waiting for the server's list. The
    /// list was asked for before the server heard of the new timer, so it lacks
    /// it; the timer must still be on screen in every state published from the
    /// moment it started.
    #[tokio::test]
    async fn a_timer_started_during_a_sync_never_vanishes() {
        let (fake, _) = server();
        let held = Held::new(fake.clone(), "timesheets");
        let mac = Machine::new(held.clone(), at(0.0));
        mac.tracker.sync().await;
        // Whether a timer has been shown running yet, and the revisions published
        // without it afterwards.
        let record: Arc<std::sync::Mutex<(bool, Vec<u64>)>> = Arc::default();
        let sink = record.clone();
        mac.tracker.observe(move |state| {
            let mut record = sink.lock().unwrap();
            if state.running_entry().is_some() {
                record.0 = true;
            } else if record.0 {
                record.1.push(state.revision);
            }
        });

        held.hold();
        let syncing = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.sync().await })
        };
        wait_for("the held request to arrive", || held.held() > 0).await;
        let starting = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.start(&website_development(), None).await })
        };
        // The start shows at once, and then waits its turn behind the sync.
        wait_for("the started timer to show", || {
            mac.tracker.state().running_entry().is_some()
        })
        .await;
        held.release();
        syncing.await.unwrap();
        starting.await.unwrap();

        assert_eq!(record.lock().unwrap().1, Vec::<u64>::new());
        assert!(mac.tracker.state().running_entry().is_some());
        assert_eq!(fake.running().len(), 1);
    }

    /// The user starts a timer while a sync is waiting for the server's list. A
    /// refresh keeps a local run only while the queue names it, so the run and
    /// its create must appear together: a state published with the new run on
    /// screen and nothing queued for it is one a refresh could drop the run from.
    /// The run must also still be there after the held refresh is let go.
    #[tokio::test]
    async fn a_new_run_is_never_shown_before_its_mutation_is_queued() {
        let (fake, _) = server();
        let held = Held::new(fake.clone(), "timesheets");
        let mac = Machine::new(held.clone(), at(0.0));
        mac.tracker.sync().await;
        let inner = mac.tracker.inner.clone();
        let unqueued: Arc<std::sync::Mutex<Vec<u64>>> = Arc::default();
        let sink = unqueued.clone();
        mac.tracker.observe(move |state| {
            let local = state
                .entries
                .iter()
                .flat_map(|row| row.runs.iter())
                .any(|id| matches!(id, EntryId::Local(_)));
            if local && inner.queue.is_empty() {
                sink.lock().unwrap().push(state.revision);
            }
        });

        held.hold();
        let syncing = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.sync().await })
        };
        wait_for("the held request to arrive", || held.held() > 0).await;
        let starting = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.start(&website_development(), None).await })
        };
        wait_for("the started timer to show", || {
            mac.tracker.state().running_entry().is_some()
        })
        .await;
        held.release();
        syncing.await.unwrap();
        starting.await.unwrap();

        assert_eq!(unqueued.lock().unwrap().clone(), Vec::<u64>::new());
        assert!(mac.tracker.state().running_entry().is_some());
        assert_eq!(fake.running().len(), 1);
    }

    /// The user changes their time zone in Kimai. The account is read again with
    /// the projects, ten minutes on, and the day follows the new zone.
    #[tokio::test]
    async fn the_account_is_read_again_after_ten_minutes() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        assert_eq!(
            mac.tracker.state().account.unwrap().time_zone,
            fixture::ZONE
        );
        fake.set_time_zone("Pacific/Auckland");
        mac.tracker.sync().await;
        assert_eq!(
            mac.tracker.state().account.unwrap().time_zone,
            fixture::ZONE
        );

        // Eleven minutes past nine in Los Angeles is the next morning in Auckland.
        mac.set(at(11.0));
        mac.tracker.sync().await;

        let state = mac.tracker.state();
        assert_eq!(state.account.unwrap().time_zone, "Pacific/Auckland");
        assert_eq!(state.today, today().adding_days(1));
    }
}

/// The shells draw from these snapshots alone, so every change has to reach them.
mod observing {
    use super::*;
    use std::sync::Mutex;

    #[tokio::test]
    async fn delivers_each_change_as_a_whole_state() {
        let (fake, _) = server();
        let mac = Machine::new(fake.clone(), at(0.0));
        let seen: Arc<Mutex<Vec<TrackerState>>> = Arc::default();
        let sink = seen.clone();
        mac.tracker
            .observe(move |state| sink.lock().unwrap().push(state));

        mac.tracker.sync().await;

        let seen = seen.lock().unwrap();
        // The current state arrives at once, before anything changes: not yet
        // known, since nothing has looked for a login.
        assert_eq!(seen[0].connection, Connection::Connecting);
        // And the last one delivered is the state the tracker ended in.
        assert_eq!(seen.last(), Some(&mac.tracker.state()));
        assert_eq!(seen.last().unwrap().connection, Connection::Online);
    }
}

// MARK: Budgets

/// Kimai doesn't say how much of a budget is spent, so the tracker adds up the
/// project's entries.
mod budgets {
    use super::*;

    const DAY: f64 = 24.0 * 60.0;

    /// Website has a 100-hour budget and Support a monthly one of $1,000 at $100
    /// an hour.
    async fn with_history() -> (Arc<FakeKimai>, Machine) {
        let (fake, _) = server();
        // An hour and a half on Website today, and two hours a month ago.
        insert(&fake, &website_development(), -180.0, -120.0);
        insert(&fake, &website_design(), -60.0, -30.0);
        insert(
            &fake,
            &website_development(),
            -30.0 * DAY,
            -30.0 * DAY + 120.0,
        );
        // An hour on Support today, and two hours in November.
        insert(&fake, &support_meetings(), -120.0, -60.0);
        insert(&fake, &support_meetings(), -40.0 * DAY, -40.0 * DAY + 120.0);
        let mac = machine(&fake).await;
        (fake, mac)
    }

    #[tokio::test]
    async fn a_time_budget_adds_up_every_entry_of_the_project() {
        let (_, mac) = with_history().await;

        let state = mac.tracker.state();
        let budget = &state.budgets[&WEBSITE];
        assert_eq!(budget.budget_by, BudgetBasis::Project);
        assert!(!budget.budget_is_monthly);
        assert_eq!(budget.budget, Some(100.0));
        assert_eq!(budget.budget_spent, Some(3.5));
        assert_eq!(budget.budget_remaining, Some(96.5));
        let website = state
            .entries
            .iter()
            .find(|row| row.project.id == WEBSITE)
            .unwrap();
        assert_eq!(state.budget_for(website), Some(budget));
    }

    /// A monthly budget counts this month's entries, and money counts what the
    /// entries earn at the project's rate.
    #[tokio::test]
    async fn a_monthly_money_budget_counts_this_months_earnings() {
        let (_, mac) = with_history().await;

        let state = mac.tracker.state();
        let budget = &state.budgets[&SUPPORT];
        assert_eq!(budget.budget_by, BudgetBasis::ProjectCost);
        assert!(budget.budget_is_monthly);
        assert_eq!(budget.budget, Some(1000.0));
        assert_eq!(budget.budget_spent, Some(100.0));
        assert_eq!(budget.budget_remaining, Some(900.0));
    }

    /// Time that isn't billable earns nothing, so it doesn't count against money.
    #[tokio::test]
    async fn time_that_is_not_billable_does_not_count_against_money() {
        let (fake, _) = server();
        insert(&fake, &support_meetings(), -120.0, -60.0);
        let unpaid = insert(&fake, &support_meetings(), -50.0, -20.0);
        fake.edit(unpaid, |entry| entry.billable = false);

        let mac = machine(&fake).await;

        assert_eq!(
            mac.tracker.state().budgets[&SUPPORT].budget_spent,
            Some(100.0)
        );
    }

    /// A time budget counts a running entry up to now, since the server reports
    /// no length for it.
    #[tokio::test]
    async fn a_running_entry_counts_up_to_now_against_a_time_budget() {
        let (fake, _) = server();
        insert_running(&fake, &website_development(), "", -60.0);

        let mac = machine(&fake).await;

        assert_eq!(
            mac.tracker.state().budgets[&WEBSITE].budget_spent,
            Some(1.0)
        );
    }

    #[tokio::test]
    async fn the_currency_comes_from_the_customer() {
        let (_, mac) = with_history().await;

        let budget = &mac.tracker.state().budgets[&SUPPORT];
        assert_eq!(budget.currency_code.as_deref(), Some("USD"));
        assert_eq!(budget.client_name.as_deref(), Some("Acme"));
    }

    /// Adding up a project's entries costs a request each, and a burst of starts
    /// and stops must not repeat them.
    #[tokio::test]
    async fn budgets_are_not_recounted_on_every_sync() {
        let (fake, _) = server();
        let gate = BudgetGate::new(&fake, None);
        let mac = Machine::new(gate.clone(), at(0.0));

        mac.tracker.sync().await;
        mac.tracker.sync().await;
        mac.tracker.sync().await;

        // One for each of the two projects with a budget.
        assert_eq!(gate.asked(), 2);
        assert_eq!(mac.tracker.state().budgets.len(), 2);
    }

    /// There is no lesser version of a budget display, so a token that may not
    /// read the entries switches the feature off rather than leaving an empty
    /// frame. A refusal is the one settled answer: unlike an account that merely
    /// budgets nothing yet, it is never asked again.
    #[tokio::test]
    async fn a_refusal_switches_budgets_off_and_is_not_asked_again() {
        let (fake, _) = server();
        let gate = BudgetGate::new(&fake, Some(403));
        let mac = Machine::new(gate.clone(), at(0.0));

        mac.tracker.sync().await;
        mac.tracker.sync().await;
        mac.tracker.sync().await;

        assert_eq!(gate.asked(), 1);
        assert!(mac.tracker.state().budgets.is_empty());
        // A refused budget is not a broken sync.
        assert_eq!(mac.tracker.state().connection, Connection::Online);
    }

    /// A budget is a decoration. Failing to load one must not tell the user their
    /// time tracking is offline, and must not stop Sheaves trying again.
    #[tokio::test]
    async fn a_failure_is_harmless_and_retried() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -60.0, -30.0);
        let gate = BudgetGate::new(&fake, Some(500));
        let mac = Machine::new(gate.clone(), at(0.0));

        mac.tracker.sync().await;
        let state = mac.tracker.state();
        assert_eq!(state.connection, Connection::Online);
        assert!(state.budgets.is_empty());
        assert_eq!(state.entries.len(), 1);

        // Transient, so unlike a refusal it is asked again, and then it shows.
        gate.answer_with(None);
        mac.tracker.sync().await;
        assert_eq!(mac.tracker.state().budgets.len(), 2);
    }

    #[tokio::test]
    async fn an_account_without_budgets_shows_none() {
        let clock = fixture::clock(at(0.0));
        let fake = FakeKimai::new(clock);
        fake.add_customer(crate::fake_kimai::FakeCustomer {
            id: 1,
            name: "Acme".to_string(),
            currency: "USD".to_string(),
            visible: true,
        });
        fake.add_project(crate::fake_kimai::FakeProject {
            id: WEBSITE,
            name: "Website".to_string(),
            customer: 1,
            visible: true,
            global_activities: true,
            budget: 0.0,
            time_budget: 0,
            budget_type: None,
            hourly_rate: 0.0,
        });
        fake.add_activity(crate::fake_kimai::FakeActivity {
            id: DEVELOPMENT,
            name: "Development".to_string(),
            project: None,
            visible: true,
        });
        insert(&fake, &website_development(), -60.0, -30.0);

        let mac = machine(&fake).await;

        let state = mac.tracker.state();
        assert!(state.budgets.is_empty());
        assert!(state.budget_for(&state.entries[0]).is_none());
        assert_eq!(state.connection, Connection::Online);
    }

    /// A launch with no connection still draws the budgets it saw last.
    #[tokio::test]
    async fn budgets_are_restored_from_the_cache() {
        let (fake, _) = server();
        let first = machine(&fake).await;
        assert_eq!(first.tracker.state().budgets.len(), 2);
        let Machine { directory, .. } = first;
        fake.go_offline();

        let second = Machine::in_directory(fake.clone(), at(0.0), directory, Some(2));
        second.launch().await;

        let state = second.tracker.state();
        assert_eq!(state.budgets[&WEBSITE].budget, Some(100.0));
        assert!(matches!(state.connection, Connection::Offline { .. }));
    }
}

// MARK: Starting, stopping and resuming

mod timers {
    use super::*;

    /// The whole point of the local-first model: the timer shows up even though
    /// the server never hears about it.
    #[tokio::test]
    async fn start_is_optimistic() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        mac.link.cut();

        mac.tracker
            .start(&website_development(), Some("spike"))
            .await;

        let state = mac.tracker.state();
        let running = state.running_entry().unwrap();
        assert_eq!(running.task.name, "Development");
        assert_eq!(running.notes.as_deref(), Some("spike"));
        assert_eq!(running.timer_started_at, Some(at(0.0)));
        assert!(running.is_pending);
        assert_eq!(running.id.server_id(), None);
        assert_eq!(state.recent_targets[0].id(), website_development().id());
        assert_eq!(state.pending_count, 1);
        assert!(fake.timesheets().is_empty());
    }

    #[tokio::test]
    async fn start_reaches_the_server_as_a_running_create() {
        let (fake, _) = server();
        let mac = machine(&fake).await;

        mac.tracker
            .start(&website_development(), Some("  spike "))
            .await;

        // Nothing is left owing, and no local placeholder survives the refresh.
        let state = mac.tracker.state();
        assert_eq!(state.pending_count, 0);
        assert!(state.entries.iter().all(|row| row.id.server_id().is_some()));
        // The request itself, not a count of requests: a discarded create would
        // leave the same number of reads behind.
        let creates = fake.creates();
        assert_eq!(creates.len(), 1);
        let body = &creates[0].body;
        assert_eq!(body["project"], WEBSITE);
        assert_eq!(body["activity"], DEVELOPMENT);
        assert_eq!(body["description"], "spike");
        assert_eq!(instant(&body["begin"]), at(0.0));
        assert!(body.get("end").is_none(), "{body}");
        assert!(body["id"].as_str().is_some(), "{body}");
        let saved = fake.timesheets();
        assert_eq!(saved.len(), 1);
        assert!(saved[0].is_running());
        assert_eq!(saved[0].description, "spike");
    }

    /// Kimai ends the running entry at the server's clock when another starts,
    /// which is whenever the request lands. The user switched at the moment they
    /// clicked, so that is the end the entry gets.
    #[tokio::test]
    async fn starting_another_timer_ends_the_first_where_the_user_switched() {
        let (fake, server_clock) = server();
        let first = insert_running(&fake, &website_design(), "", -60.0);
        let mac = machine(&fake).await;
        mac.link.cut();

        mac.tracker.start(&website_development(), None).await;

        let state = mac.tracker.state();
        assert_eq!(state.entries.iter().filter(|row| row.is_running).count(), 1);
        assert_eq!(state.running_entry().unwrap().task.name, "Development");
        // Half an hour passes before the connection comes back.
        server_clock.set(at(30.0));
        mac.link.mend();
        mac.tracker.sync().await;

        assert_eq!(fake.timesheet(first).unwrap().end, Some(at(0.0)));
        let running = fake.running();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].begin, at(0.0));
        assert_eq!(running[0].activity, DEVELOPMENT);
    }

    /// Switching sends the old timer's measured end ahead of the new create. The
    /// create would also end the old timer at its own begin, but the explicit end
    /// does not wait on the create landing.
    #[tokio::test]
    async fn a_switch_ends_the_old_entry_before_it_creates_the_new_one() {
        let (fake, server_clock) = server();
        let first = insert_running(&fake, &website_design(), "", -60.0);
        let mac = machine(&fake).await;
        server_clock.set(at(30.0));
        fake.forget_calls();

        mac.tracker.start(&website_development(), None).await;

        let writes = changes_as_requests(&fake);
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert!(writes[0].is(Method::Patch, &format!("timesheets/{first}")));
        assert_eq!(instant(&writes[0].body["end"]), at(0.0));
        let creates = fake.creates();
        assert_eq!(creates.len(), 1);
        assert_eq!(instant(&creates[0].body["begin"]), at(0.0));
        assert_eq!(fake.timesheet(first).unwrap().end, Some(at(0.0)));
        assert_eq!(fake.running().len(), 1);
    }

    #[tokio::test]
    async fn stop_banks_elapsed_time_and_queues_the_moment_it_was_pressed() {
        let (fake, _) = server();
        let id = insert_running(&fake, &website_development(), "", -60.0);
        let mac = machine(&fake).await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        mac.link.cut();

        mac.tracker.stop(&running).await;

        let state = mac.tracker.state();
        let stopped = &state.entries[0];
        assert!(!stopped.is_running);
        assert_eq!(stopped.timer_started_at, None);
        assert_eq!(stopped.banked_hours, 1.0);
        assert!(stopped.is_pending);
        assert_eq!(
            mac.queue().pending(),
            [Mutation::Stop {
                id: EntryId::Server(id),
                stopped_at: at(0.0)
            }]
        );
    }

    #[tokio::test]
    async fn a_stop_patches_the_end_and_nothing_else() {
        let (fake, _) = server();
        let id = insert_running(&fake, &website_development(), "Checkout", -60.0);
        let mac = machine(&fake).await;
        mac.set(at(15.0));
        fake.forget_calls();

        mac.tracker.stop_running().await;

        let patches = writes(&fake, Method::Patch, &format!("timesheets/{id}"));
        assert_eq!(patches.len(), 1);
        let body = patches[0].body.as_object().unwrap();
        assert_eq!(body.keys().collect::<Vec<_>>(), ["end"]);
        assert_eq!(instant(&body["end"]), at(15.0));
        assert_eq!(fake.timesheet(id).unwrap().end, Some(at(15.0)));
    }

    /// Stopping a timer the server hasn't heard of ends the create instead of
    /// queueing a stop behind it, so the server never sees a running entry.
    #[tokio::test]
    async fn a_stop_folds_into_a_create_not_yet_sent() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        mac.link.cut();
        mac.tracker.start(&website_development(), None).await;
        mac.set(at(45.0));

        mac.tracker.stop_running().await;

        mac.link.mend();
        mac.tracker.sync().await;
        // The server heard of it once, already ended where the user stopped.
        assert_eq!(spans(&fake), [(0.0, Some(45.0))]);
        let creates = fake.creates();
        assert_eq!(creates.len(), 1);
        assert_eq!(instant(&creates[0].body["end"]), at(45.0));
        assert_eq!(mac.tracker.state().entries[0].hours(at(45.0)), 0.75);
    }

    /// Started, stopped and started again before the queue drained. The pause
    /// between is never billed: the first create keeps its own end.
    #[tokio::test]
    async fn a_pause_before_the_first_send_is_not_billed() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        mac.link.cut();

        mac.tracker.start(&website_development(), None).await;
        mac.set(at(30.0));
        mac.tracker.stop_running().await;
        mac.set(at(60.0));
        let stopped = mac.tracker.state().entries[0].clone();
        mac.tracker.resume(&stopped).await;

        mac.set(at(90.0));
        mac.link.mend();
        mac.tracker.sync().await;
        assert_eq!(spans(&fake), [(0.0, Some(30.0)), (60.0, None)]);
        // The first create went out already ended at the pause, and the second
        // from the time of the resume.
        let creates = fake.creates();
        assert_eq!(creates.len(), 2);
        assert_eq!(instant(&creates[0].body["end"]), at(30.0));
        assert!(creates[1].body.get("end").is_none_or(Value::is_null));
        // One row, with half an hour banked and the new run on top.
        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hours(at(90.0)), 1.0);
    }

    /// A stop queued after a create whose reply was lost: the create can't be
    /// amended, since the server may hold it, so the stop is a change of its own,
    /// and it ends the entry that landed.
    #[tokio::test]
    async fn a_stop_after_a_lost_reply_ends_the_entry_that_landed() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        fake.fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        mac.tracker.start(&website_development(), None).await;
        assert_eq!(fake.timesheets().len(), 1);
        assert_eq!(mac.tracker.state().pending_count, 1);
        mac.set(at(20.0));

        mac.tracker.stop_running().await;

        assert_eq!(mac.tracker.state().pending_count, 0);
        assert_eq!(spans(&fake), [(0.0, Some(20.0))]);
        // Sent once and lost, then once more with the same id.
        let creates = fake.creates();
        assert_eq!(creates.len(), 2);
        assert_eq!(creates[0].body["id"], creates[1].body["id"]);
    }

    /// Resume starts a new run in the row from now. Kimai's restart endpoint isn't
    /// used: calling it twice makes two entries.
    #[tokio::test]
    async fn resume_creates_a_new_run_and_leaves_the_old_one_alone() {
        let (fake, _) = server();
        let first = insert_noted(&fake, &website_development(), "Checkout", -120.0, -60.0);
        let mac = machine(&fake).await;
        let stopped = row(&mac, "Checkout");
        fake.forget_calls();

        mac.tracker.resume(&stopped).await;

        assert!(
            fake.calls()
                .iter()
                .all(|call| !call.path.contains("restart")),
            "{:?}",
            fake.calls()
        );
        let creates = fake.creates();
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0].body["project"], WEBSITE);
        assert_eq!(creates[0].body["activity"], DEVELOPMENT);
        assert_eq!(creates[0].body["description"], "Checkout");
        assert_eq!(instant(&creates[0].body["begin"]), at(0.0));
        assert!(writes(&fake, Method::Patch, &format!("timesheets/{first}")).is_empty());
        assert_eq!(fake.timesheet(first).unwrap().end, Some(at(-60.0)));
        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_running);
        assert_eq!(rows[0].id, EntryId::Server(first));
        assert_eq!(rows[0].runs.len(), 2);
        assert_eq!(rows[0].banked_hours, 1.0);
    }

    #[tokio::test]
    async fn a_running_or_invoiced_row_is_not_resumed() {
        let (fake, _) = server();
        let invoiced = insert_noted(&fake, &website_development(), "Billed", -240.0, -180.0);
        fake.edit(invoiced, |entry| entry.exported = true);
        insert_running(&fake, &website_design(), "", -60.0);
        let mac = machine(&fake).await;
        fake.forget_calls();

        mac.tracker.resume(&row(&mac, "Billed")).await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        mac.tracker.resume(&running).await;

        assert!(
            changes_as_requests(&fake).is_empty(),
            "{:?}",
            changes_as_requests(&fake)
        );
    }

    #[tokio::test]
    async fn start_on_a_target_with_a_row_carries_on_that_row() {
        let (fake, _) = server();
        let first = insert_noted(&fake, &website_development(), "Checkout", -120.0, -60.0);
        let mac = machine(&fake).await;
        mac.link.cut();

        mac.tracker.start(&website_development(), None).await;

        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, EntryId::Server(first));
        assert!(rows[0].is_running);
        assert!(matches!(
            &mac.queue().pending()[..],
            [Mutation::Create { notes, .. }] if notes == "Checkout"
        ));
    }

    #[tokio::test]
    async fn start_with_another_note_makes_another_row() {
        let (fake, _) = server();
        insert_noted(&fake, &website_development(), "Checkout", -120.0, -60.0);
        let mac = machine(&fake).await;

        mac.tracker
            .start(&website_development(), Some("Search"))
            .await;

        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 2);
        assert_eq!(row(&mac, "Search").runs.len(), 1);
        assert_eq!(row(&mac, "Checkout").runs.len(), 1);
    }

    /// Starting what is already running does nothing, rather than make a second
    /// run beside it.
    #[tokio::test]
    async fn start_on_a_running_row_does_nothing() {
        let (fake, _) = server();
        insert_running(&fake, &website_development(), "", -60.0);
        let mac = machine(&fake).await;
        fake.forget_calls();

        mac.tracker.start(&website_development(), None).await;

        assert!(changes_as_requests(&fake).is_empty());
    }

    /// The day offered in "Start on Today" is not today, and the entry the user
    /// already has today must carry on, not get a twin.
    #[tokio::test]
    async fn the_offer_to_start_today_carries_on_todays_row() {
        let (fake, _) = server();
        let first = insert_noted(&fake, &website_development(), "carried over", -120.0, -60.0);
        let mac = machine(&fake).await;
        mac.tracker.select_day(today().adding_days(-1)).await;

        // The dialog's action: to today first, then start.
        mac.tracker.go_to_today().await;
        mac.tracker
            .start(&website_development(), Some("carried over"))
            .await;

        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, EntryId::Server(first));
        assert_eq!(rows[0].runs.len(), 2);
        assert_eq!(fake.timesheets().len(), 2);
    }

    /// The offer's weak spot: offline, going to today leaves the list empty, so
    /// the tracker can't see the row. It still remembers today's last row, and
    /// that is enough to carry on rather than start a twin.
    #[tokio::test]
    async fn the_offer_falls_back_on_the_row_it_remembers_offline() {
        let (fake, _) = server();
        let first = insert_noted(&fake, &website_development(), "carried over", -120.0, -60.0);
        let mac = machine(&fake).await;
        mac.tracker.select_day(today().adding_days(-1)).await;
        mac.link.cut();

        mac.tracker.go_to_today().await;
        mac.tracker.start(&website_development(), None).await;

        let running = mac.tracker.state().running_entry().cloned().unwrap();
        // The earlier run isn't loaded offline, so for now the row holds only the
        // new run; it joins the row once the day loads.
        assert_eq!(running.notes.as_deref(), Some("carried over"));
        mac.link.mend();
        mac.tracker.sync().await;
        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, EntryId::Server(first));
        assert_eq!(rows[0].runs.len(), 2);
    }

    /// Kimai files an entry under the day it starts, so resuming yesterday's row
    /// makes a row today. Yesterday's stays as it was.
    #[tokio::test]
    async fn resuming_a_past_days_row_starts_a_row_today() {
        let (fake, _) = server();
        let old = insert_noted(
            &fake,
            &website_development(),
            "Checkout",
            -24.0 * 60.0,
            -23.0 * 60.0,
        );
        let mac = machine(&fake).await;
        mac.tracker.select_day(today().adding_days(-1)).await;
        let past = row(&mac, "Checkout");

        mac.tracker.resume(&past).await;

        let running = mac.tracker.state().running_entry().cloned().unwrap();
        assert_eq!(running.spent_date, today());
        assert_eq!(running.runs.len(), 1);
        assert_ne!(running.id, EntryId::Server(old));
        assert_eq!(fake.timesheet(old).unwrap().end, Some(at(-23.0 * 60.0)));
        // Stopped from there, it is what the menu bar offers for today; the
        // yesterday's row it came from is not.
        mac.tracker.stop(&running).await;
        let Activity::Recent(recent) = mac.tracker.state().activity() else {
            panic!("expected a recent activity, got {:?}", mac.tracker.state());
        };
        assert_eq!(recent.spent_date, today());
        assert!(!recent.is_running);
    }

    /// Stopping a timer from today while looking at a past day must leave it one
    /// click away in the menu bar, not strand a stale running copy.
    #[tokio::test]
    async fn stopping_from_another_day_leaves_it_recent() {
        let (fake, _) = server();
        insert_running(&fake, &website_development(), "", -10.0);
        let mac = machine(&fake).await;
        mac.tracker.select_day(today().adding_days(-1)).await;
        mac.link.cut();
        let running = mac.tracker.state().running_entry().cloned().unwrap();

        mac.tracker.stop(&running).await;

        let Activity::Recent(entry) = mac.tracker.state().activity() else {
            panic!("expected a recent activity, got {:?}", mac.tracker.state());
        };
        assert_eq!(entry.spent_date, today());
        assert!(!entry.is_running);
    }

    /// Starting something else ends the running timer implicitly. That end is an
    /// update: a timer that ran for hours must not drop out of the recency window
    /// the moment something else starts.
    #[tokio::test]
    async fn the_implicit_stop_of_a_long_run_counts_as_recent() {
        let (fake, _) = server();
        // Started five hours ago, far outside the recency window.
        insert_running(&fake, &website_design(), "", -300.0);
        let mac = machine(&fake).await;
        mac.link.cut();

        mac.tracker.start(&support_meetings(), None).await;

        let design = mac
            .tracker
            .state()
            .entries
            .into_iter()
            .find(|row| row.task.id == fixture::DESIGN)
            .unwrap();
        assert!(!design.is_running);
        assert_eq!(design.updated_at, at(0.0));
        // And once the new timer stops, the one before is the next offer only if
        // it is the latest; here the new one is.
        mac.set(at(5.0));
        mac.tracker.stop_running().await;
        let Activity::Recent(recent) = mac.tracker.state().activity() else {
            panic!("expected a recent activity, got {:?}", mac.tracker.state());
        };
        assert_eq!(recent.task.id, fixture::MEETINGS);
    }

    /// Browsing to another day offline cannot load it, so the running timer must
    /// not go with the old day's list: it would be left with nothing to stop it.
    #[tokio::test]
    async fn changing_day_offline_keeps_the_running_timer() {
        let (fake, _) = server();
        insert_running(&fake, &website_development(), "", -10.0);
        let mac = machine(&fake).await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        mac.link.cut();

        mac.tracker.shift_day(-1).await;

        assert_eq!(
            mac.tracker.state().running_entry().map(|row| row.id),
            Some(running.id)
        );
    }

    /// Found by the timesheet model test. Starting a target whose row was just
    /// deleted must start a new row, not carry on the deleted one's note from the
    /// menu bar's memory of today.
    #[tokio::test]
    async fn a_deleted_row_is_not_carried_on() {
        let (fake, _) = server();
        let gone = insert_noted(&fake, &website_development(), "spike", -120.0, -60.0);
        let mac = machine(&fake).await;
        let existing = row(&mac, "spike");
        mac.link.cut();

        mac.tracker.delete(&existing).await;
        mac.tracker.start(&website_development(), None).await;

        let pending = mac.queue().pending();
        assert!(matches!(
            &pending[..],
            [
                Mutation::Delete { id },
                Mutation::Create { notes, .. }
            ] if *id == EntryId::Server(gone) && notes.is_empty()
        ));
    }

    #[tokio::test]
    async fn toggle_stops_what_runs_and_resumes_what_does_not() {
        let (fake, _) = server();
        let stopped = insert_noted(&fake, &website_development(), "Checkout", -120.0, -60.0);
        let mac = machine(&fake).await;

        mac.tracker.toggle(&row(&mac, "Checkout")).await;
        assert!(mac.tracker.state().running_entry().is_some());
        mac.set(at(10.0));
        mac.tracker
            .toggle(&mac.tracker.state().running_entry().cloned().unwrap())
            .await;

        assert!(mac.tracker.state().running_entry().is_none());
        let saved = fake.timesheets();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].id, stopped);
        assert_eq!((saved[1].begin, saved[1].end), (at(0.0), Some(at(10.0))));
    }
}

// MARK: Editing

mod editing {
    use super::*;

    /// A row of two runs on Website and Development, noted "Checkout": an hour
    /// from 07:00 and half an hour from 08:00.
    async fn two_runs() -> (Arc<FakeKimai>, Machine, i64, i64) {
        let (fake, _) = server();
        let first = insert_noted(&fake, &website_development(), "Checkout", -120.0, -60.0);
        let second = insert_noted(&fake, &website_development(), "Checkout", -60.0, -30.0);
        let mac = machine(&fake).await;
        (fake, mac, first, second)
    }

    /// Moving a row to another project and task sends both for each run, and
    /// nothing else: its times and notes stay as they are.
    #[tokio::test]
    async fn retarget_sends_the_new_project_and_task_for_every_run() {
        let (fake, mac, first, second) = two_runs().await;
        let other = support_meetings();
        fake.forget_calls();

        mac.tracker.retarget(&row(&mac, "Checkout"), &other).await;

        for id in [first, second] {
            let patches = writes(&fake, Method::Patch, &format!("timesheets/{id}"));
            assert_eq!(patches.len(), 1);
            let body = patches[0].body.as_object().unwrap();
            assert_eq!(body["project"], SUPPORT);
            assert_eq!(body["activity"], fixture::MEETINGS);
            assert_eq!(body.len(), 2, "{body:?}");
            let saved = fake.timesheet(id).unwrap();
            assert_eq!(saved.project, SUPPORT);
            assert_eq!(saved.description, "Checkout");
        }
        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target().id(), other.id());
        assert_eq!(rows[0].runs.len(), 2);
    }

    /// Offline, the row moves at once and the move waits in the queue.
    #[tokio::test]
    async fn retarget_moves_the_row_at_once() {
        let (fake, mac, first, _) = two_runs().await;
        let before = row(&mac, "Checkout");
        mac.link.cut();

        mac.tracker.retarget(&before, &website_design()).await;

        let moved = row(&mac, "Checkout");
        assert_eq!(moved.target().id(), website_design().id());
        assert_eq!(moved.banked_hours, before.banked_hours);
        assert!(moved.is_pending);
        assert!(mac.queue().pending().iter().all(|change| matches!(
            change,
            Mutation::Update { target: Some(target), notes: None, begin: None, end: None, .. }
                if target.id() == website_design().id()
        )));
        assert_eq!(mac.queue().count(), 2);
        assert_eq!(fake.timesheet(first).unwrap().activity, DEVELOPMENT);
    }

    #[tokio::test]
    async fn retarget_to_the_same_target_sends_nothing() {
        let (fake, mac, _, _) = two_runs().await;
        fake.forget_calls();

        mac.tracker
            .retarget(&row(&mac, "Checkout"), &website_development())
            .await;

        assert!(changes_as_requests(&fake).is_empty());
    }

    /// Editing the note sends one update for each run in the row.
    #[tokio::test]
    async fn a_note_edit_reaches_every_run() {
        let (fake, mac, first, second) = two_runs().await;
        fake.forget_calls();

        mac.tracker
            .update_notes(&row(&mac, "Checkout"), "  Checkout flow ")
            .await;

        for id in [first, second] {
            assert_eq!(fake.timesheet(id).unwrap().description, "Checkout flow");
            let patches = writes(&fake, Method::Patch, &format!("timesheets/{id}"));
            assert_eq!(patches.len(), 1);
            assert_eq!(patches[0].body["description"], "Checkout flow");
        }
        assert_eq!(mac.tracker.state().entries.len(), 1);
    }

    /// If the server refuses the edit to one run, the others still land, and the
    /// next sync shows the row split, which is what the server holds.
    #[tokio::test]
    async fn a_refused_edit_to_one_run_splits_the_row() {
        let (fake, mac, first, second) = two_runs().await;
        fake.edit(first, |entry| entry.exported = true);

        mac.tracker
            .update_notes(&row(&mac, "Checkout"), "Checkout flow")
            .await;

        assert_eq!(fake.timesheet(first).unwrap().description, "Checkout");
        assert_eq!(fake.timesheet(second).unwrap().description, "Checkout flow");
        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.is_locked));
    }

    /// A note edited to match another row merges the two.
    #[tokio::test]
    async fn a_note_edited_to_match_another_row_merges_them() {
        let (fake, _) = server();
        insert_noted(&fake, &website_development(), "Checkout", -120.0, -90.0);
        insert_noted(&fake, &website_development(), "Search", -60.0, -30.0);
        let mac = machine(&fake).await;
        assert_eq!(mac.tracker.state().entries.len(), 2);

        mac.tracker
            .update_notes(&row(&mac, "Search"), "Checkout")
            .await;

        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].runs.len(), 2);
        assert_eq!(rows[0].banked_hours, 1.0);
    }

    #[tokio::test]
    async fn an_invoiced_row_cannot_be_changed() {
        let (fake, _) = server();
        let id = insert_noted(&fake, &website_development(), "Billed", -120.0, -60.0);
        fake.edit(id, |entry| entry.exported = true);
        let mac = machine(&fake).await;
        let locked = row(&mac, "Billed");
        assert!(locked.is_locked);
        fake.forget_calls();

        mac.tracker.update_notes(&locked, "Other").await;
        mac.tracker.retarget(&locked, &support_meetings()).await;
        mac.tracker.update_hours(&locked, 3.0).await;
        mac.tracker.delete(&locked).await;

        assert!(
            changes_as_requests(&fake).is_empty(),
            "{:?}",
            changes_as_requests(&fake)
        );
        assert_eq!(mac.tracker.state().entries.len(), 1);
    }

    /// A stopped row's total changes only its latest run, by moving its end.
    #[tokio::test]
    async fn the_total_of_a_stopped_row_moves_its_latest_runs_end() {
        let (fake, mac, first, second) = two_runs().await;
        fake.forget_calls();

        // Two hours in all: the first run's hour, and an hour of the second.
        mac.tracker.update_hours(&row(&mac, "Checkout"), 2.0).await;

        assert!(writes(&fake, Method::Patch, &format!("timesheets/{first}")).is_empty());
        let patches = writes(&fake, Method::Patch, &format!("timesheets/{second}"));
        assert_eq!(patches.len(), 1);
        let body = patches[0].body.as_object().unwrap();
        assert_eq!(body.keys().collect::<Vec<_>>(), ["end"]);
        // The older run is an hour, so the latest, from 08:00, is an hour long.
        assert_eq!(instant(&body["end"]), at(0.0));
        assert_eq!(row(&mac, "Checkout").banked_hours, 2.0);
    }

    /// The row can't be made shorter than its older runs: the latest stops at zero
    /// length, and the day view shows what resulted.
    #[tokio::test]
    async fn a_total_below_the_older_runs_leaves_the_latest_at_zero() {
        let (fake, mac, first, second) = two_runs().await;

        mac.tracker.update_hours(&row(&mac, "Checkout"), 0.25).await;

        let latest = fake.timesheet(second).unwrap();
        assert_eq!(latest.end, Some(latest.begin));
        assert_eq!(fake.timesheet(first).unwrap().end, Some(at(-60.0)));
        assert_eq!(row(&mac, "Checkout").banked_hours, 1.0);
    }

    /// A running row adds up to the new total now, so its start moves.
    #[tokio::test]
    async fn the_total_of_a_running_row_moves_its_start() {
        let (fake, _) = server();
        let first = insert_noted(&fake, &website_development(), "Checkout", -120.0, -60.0);
        let running = insert_running(&fake, &website_development(), "Checkout", -15.0);
        let mac = machine(&fake).await;
        fake.forget_calls();

        // Two hours: the first run's hour, and an hour of this one.
        mac.tracker.update_hours(&row(&mac, "Checkout"), 2.0).await;

        assert!(writes(&fake, Method::Patch, &format!("timesheets/{first}")).is_empty());
        let patches = writes(&fake, Method::Patch, &format!("timesheets/{running}"));
        assert_eq!(patches.len(), 1);
        let body = patches[0].body.as_object().unwrap();
        assert_eq!(body.keys().collect::<Vec<_>>(), ["begin"]);
        assert_eq!(fake.timesheet(running).unwrap().begin, at(-60.0));
        assert!(fake.timesheet(running).unwrap().is_running());
        assert_eq!(row(&mac, "Checkout").hours(at(0.0)), 2.0);
    }

    /// A start that would move before midnight stops at midnight, and the rest is
    /// logged as a finished entry from midnight, so the row stays on today.
    #[tokio::test]
    async fn a_running_total_that_reaches_before_midnight_logs_the_rest() {
        let (fake, _) = server();
        let running = insert_running(&fake, &website_development(), "", -60.0);
        let mac = machine(&fake).await;
        let midnight = today().start_of_day(&zone());

        // Ten hours at nine in the morning is one hour before midnight.
        mac.tracker.update_hours(&row(&mac, ""), 10.0).await;

        let moved = fake.timesheet(running).unwrap();
        assert_eq!(moved.begin, midnight);
        assert!(moved.is_running());
        let others: Vec<FakeTimesheet> = fake
            .timesheets()
            .into_iter()
            .filter(|entry| entry.id != running)
            .collect();
        assert_eq!(others.len(), 1);
        assert_eq!(others[0].begin, midnight);
        assert_eq!(
            others[0].end,
            Some(crate::models::offset_by(midnight, 3600.0))
        );
        assert_eq!(others[0].tags, ["logged"]);
        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].spent_date, today());
        assert_eq!(rows[0].hours(at(0.0)), 10.0);
    }

    /// A timer running since 22:00 yesterday, set at 09:00 to two hours: the run
    /// now holds 07:00 to now, which is today's time, so the row moves to today.
    /// Keeping it on yesterday would mean it could not hold the total typed. The
    /// midnight clamp only matters when the start moves earlier.
    #[tokio::test]
    async fn a_total_typed_on_a_run_from_yesterday_moves_it_to_today() {
        let (fake, _) = server();
        // Since 22:00 yesterday.
        let id = insert_running(&fake, &website_development(), "", -11.0 * 60.0);
        let mac = machine(&fake).await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        assert_eq!(running.spent_date, today().adding_days(-1));

        mac.tracker.update_hours(&running, 2.0).await;

        let moved = fake.timesheet(id).unwrap();
        assert_eq!(moved.begin, at(-120.0));
        assert_eq!(CalendarDate::of(moved.begin, &zone()), today());
    }

    /// The run moves into today's row, so the hours typed are today's row's, not
    /// the row it left: yesterday's other hour is not banked there.
    #[tokio::test]
    async fn a_total_typed_on_a_run_from_yesterday_counts_only_the_row_it_lands_in() {
        let (fake, _) = server();
        // An hour yesterday evening, and the timer started after it.
        insert(&fake, &website_development(), -13.0 * 60.0, -12.0 * 60.0);
        let id = insert_running(&fake, &website_development(), "", -11.0 * 60.0);
        let mac = machine(&fake).await;
        // Looking at yesterday, where the hour is on the same row.
        mac.tracker.shift_day(-1).await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        assert_eq!(running.spent_date, today().adding_days(-1));
        assert_eq!(running.hours(at(0.0)), 12.0);

        mac.tracker.update_hours(&running, 2.0).await;

        assert_eq!(fake.timesheet(id).unwrap().begin, at(-120.0));
        mac.tracker.go_to_today().await;
        assert_eq!(mac.tracker.state().entries[0].hours(at(0.0)), 2.0);
    }

    /// Time already on today's row counts toward the total typed.
    #[tokio::test]
    async fn a_total_typed_on_a_run_from_yesterday_counts_what_today_already_has() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -13.0 * 60.0, -12.0 * 60.0);
        // An hour after midnight today, on the same project, task and note.
        insert(&fake, &website_development(), -8.0 * 60.0, -7.0 * 60.0);
        let id = insert_running(&fake, &website_development(), "", -11.0 * 60.0);
        let mac = machine(&fake).await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        assert_eq!(running.spent_date, today().adding_days(-1));

        mac.tracker.update_hours(&running, 2.0).await;

        assert_eq!(fake.timesheet(id).unwrap().begin, at(-60.0));
        let today_row = mac
            .tracker
            .state()
            .entries
            .iter()
            .find(|row| row.spent_date == today())
            .cloned()
            .unwrap();
        assert_eq!(today_row.hours(at(0.0)), 2.0);
    }

    #[tokio::test]
    async fn a_row_that_is_not_a_number_of_hours_is_left_alone() {
        let (fake, mac, _, _) = two_runs().await;
        fake.forget_calls();

        mac.tracker
            .update_hours(&row(&mac, "Checkout"), f64::NAN)
            .await;
        mac.tracker.update_hours(&row(&mac, "Checkout"), -1.0).await;

        assert!(changes_as_requests(&fake).is_empty());
    }

    #[tokio::test]
    async fn deleting_a_row_deletes_each_run() {
        let (fake, mac, first, second) = two_runs().await;
        let other = insert_noted(&fake, &website_development(), "Search", -20.0, -10.0);
        mac.tracker.sync().await;
        fake.forget_calls();

        mac.tracker.delete(&row(&mac, "Checkout")).await;

        let deleted: Vec<String> = writes_by(&fake, Method::Delete);
        assert_eq!(
            deleted,
            [
                format!("timesheets/{first}"),
                format!("timesheets/{second}")
            ]
        );
        assert_eq!(
            fake.timesheets()
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [other]
        );
        assert_eq!(mac.tracker.state().entries.len(), 1);
    }

    /// The paths of the requests that used `method`, in order.
    fn writes_by(fake: &FakeKimai, method: Method) -> Vec<String> {
        changes_as_requests(fake)
            .into_iter()
            .filter(|call| call.method == method)
            .map(|call| call.path)
            .collect()
    }

    /// An app can hold a row by the id of a run that has since been deleted
    /// elsewhere. The row is found by its other runs.
    #[tokio::test]
    async fn a_row_is_found_by_another_run_when_its_own_id_is_gone() {
        let (fake, mac, first, second) = two_runs().await;
        let held = row(&mac, "Checkout");
        assert_eq!(held.id, EntryId::Server(first));
        // Deleted on the web, and the tracker has seen that.
        let delete = Request {
            method: Method::Delete,
            url: format!("{SERVER}/api/timesheets/{first}").parse().unwrap(),
            headers: vec![(
                "Authorization".to_string(),
                format!("Bearer {}", crate::fake_kimai::FAKE_TOKEN),
            )],
            body: None,
        };
        fake.send(delete).await.unwrap();
        mac.tracker.sync().await;
        assert_eq!(row(&mac, "Checkout").id, EntryId::Server(second));
        fake.forget_calls();

        mac.tracker.update_notes(&held, "Renamed").await;

        assert_eq!(fake.timesheet(second).unwrap().description, "Renamed");
    }

    /// A number of hours typed by mistake, far past what a day or a year holds,
    /// changes nothing and does not crash.
    #[tokio::test]
    async fn an_enormous_number_of_hours_is_ignored() {
        let (fake, _) = server();
        insert_noted(&fake, &website_development(), "Checkout", -120.0, -60.0);
        let mac = machine(&fake).await;
        let before = mac.tracker.state().entries;
        let target = website_development();
        fake.forget_calls();

        mac.tracker.update_hours(&before[0], 1e12).await;
        mac.tracker.log_time(&target, today(), 1e12, None).await;
        mac.tracker
            .log_time(&target, today().adding_days(-1), 1e12, Some("Old"))
            .await;

        assert!(changes_as_requests(&fake).is_empty());
        assert_eq!(fake.timesheets().len(), 1);
        assert_eq!(mac.tracker.state().entries, before);
        assert_eq!(mac.tracker.state().pending_count, 0);
    }
}

// MARK: Logging time without a timer

mod logging_time {
    use super::*;

    /// Time logged without a timer is a finished entry of exactly that length,
    /// carrying the tag `logged`, on the day it was logged to, even one that is
    /// not the day on screen.
    #[tokio::test]
    async fn a_past_day_gets_an_entry_from_nine_of_that_length() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        let yesterday = today().adding_days(-1);
        let nine = crate::models::offset_by(yesterday.start_of_day(&zone()), 9.0 * 3600.0);

        mac.tracker
            .log_time(
                &website_development(),
                yesterday,
                1.25,
                Some("  Planning  "),
            )
            .await;

        let creates = fake.creates();
        assert_eq!(creates.len(), 1);
        let body = &creates[0].body;
        assert_eq!(body["project"], WEBSITE);
        assert_eq!(body["activity"], DEVELOPMENT);
        assert_eq!(body["description"], "Planning");
        assert_eq!(body["tags"], "logged");
        assert_eq!(instant(&body["begin"]), nine);
        assert_eq!(
            instant(&body["end"]),
            crate::models::offset_by(nine, 4500.0)
        );
        // Not the day on screen, so nothing new appears in the list.
        assert!(mac.tracker.state().entries.is_empty());
    }

    /// The next entry on a day starts where that day's last one ends.
    #[tokio::test]
    async fn it_starts_where_the_days_last_entry_ends() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -24.0 * 60.0, -22.0 * 60.0);
        let mac = machine(&fake).await;

        mac.tracker
            .log_time(&support_meetings(), today().adding_days(-1), 0.5, None)
            .await;

        let logged = fake.timesheets().pop().unwrap();
        assert_eq!(logged.begin, at(-22.0 * 60.0));
        assert_eq!(logged.end, Some(at(-22.0 * 60.0 + 30.0)));
    }

    /// Kimai files an entry under the day it starts, and the last entry of a day
    /// can run past midnight, so the next starts in the day's last second.
    #[tokio::test]
    async fn it_never_starts_after_the_days_last_second() {
        let (fake, _) = server();
        // From 22:00 yesterday until 01:00 today.
        insert(&fake, &website_development(), -11.0 * 60.0, -8.0 * 60.0);
        let mac = machine(&fake).await;
        let last_second = crate::models::offset_by(today().start_of_day(&zone()), -1.0);

        mac.tracker
            .log_time(&support_meetings(), today().adding_days(-1), 1.0, None)
            .await;

        let logged = fake.timesheets().pop().unwrap();
        assert_eq!(logged.begin, last_second);
        assert_eq!(
            CalendarDate::of(logged.begin, &zone()),
            today().adding_days(-1)
        );
    }

    /// For today the entry ends now and starts that many hours earlier.
    #[tokio::test]
    async fn today_ends_now() {
        let (fake, _) = server();
        let mac = machine(&fake).await;

        mac.tracker
            .log_time(&support_meetings(), today(), 1.5, None)
            .await;

        let logged = fake.timesheets().pop().unwrap();
        assert_eq!(logged.end, Some(at(0.0)));
        assert_eq!(logged.begin, at(-90.0));
        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].banked_hours, 1.5);
    }

    /// Not before midnight: it starts there and ends that many hours later.
    #[tokio::test]
    async fn today_starts_at_midnight_when_it_would_start_before() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        let midnight = today().start_of_day(&zone());

        mac.tracker
            .log_time(&support_meetings(), today(), 12.0, None)
            .await;

        let logged = fake.timesheets().pop().unwrap();
        assert_eq!(logged.begin, midnight);
        assert_eq!(
            logged.end,
            Some(crate::models::offset_by(midnight, 12.0 * 3600.0))
        );
    }

    /// Logged on the day on screen, it appears there at once, before the server
    /// has answered; and a time that is no time at all logs nothing.
    #[tokio::test]
    async fn it_shows_at_once_and_refuses_nothing() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        mac.link.cut();
        let target = website_development();

        mac.tracker.log_time(&target, today(), 0.0, None).await;
        mac.tracker.log_time(&target, today(), f64::NAN, None).await;
        mac.tracker.log_time(&target, today(), -1.0, None).await;
        assert!(mac.tracker.state().entries.is_empty());
        assert!(mac.queue().is_empty());

        mac.tracker.log_time(&target, today(), 0.5, None).await;
        let logged = mac.tracker.state().entries[0].clone();
        assert!(logged.is_pending && !logged.is_running);
        assert_eq!(logged.banked_hours, 0.5);
        assert!(matches!(
            &mac.queue().pending()[..],
            [Mutation::Create {
                end: Some(_),
                logged: true,
                ..
            }]
        ));
    }

    /// An hour of a meeting logged while a timer ran is ordinary, so neither is
    /// marked as overlapping.
    #[tokio::test]
    async fn logged_time_overlapping_a_timer_is_not_marked() {
        let (fake, _) = server();
        insert_running(&fake, &website_development(), "", -90.0);
        let mac = machine(&fake).await;

        mac.tracker
            .log_time(&support_meetings(), today(), 1.0, None)
            .await;

        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| !row.overlaps), "{rows:#?}");
    }
}

// MARK: Ranking and the probe

/// The background probe exists to catch changes made outside this app; these pin
/// how its cadence follows power and recent usage rather than the exact numbers,
/// which are tuning.
mod probe_cadence {
    use super::*;

    fn entry(running: bool) -> TrackedEntry {
        TrackedEntry {
            id: EntryId::Server(1),
            project: Reference::new(1, "P"),
            task: Reference::new(2, "T"),
            client: None,
            notes: None,
            spent_date: today(),
            banked_hours: if running { 0.0 } else { 0.5 },
            is_running: running,
            timer_started_at: running.then(|| at(0.0)),
            is_locked: false,
            is_billable: true,
            is_pending: false,
            updated_at: at(0.0),
            runs: vec![EntryId::Server(1)],
            overlaps: false,
            ran_over_a_day: false,
            run_to_fix: None,
        }
    }

    fn running() -> Activity {
        Activity::Running(entry(true))
    }

    #[test]
    fn low_power_stops_probing() {
        assert_eq!(probe_interval(&running(), PowerState::LowPower), None);
        assert_eq!(probe_interval(&Activity::Idle, PowerState::LowPower), None);
    }

    #[test]
    fn battery_slows_but_keeps_probing() {
        let active_mains = probe_interval(&running(), PowerState::PluggedIn).unwrap();
        let active_battery = probe_interval(&running(), PowerState::Battery).unwrap();
        let idle_mains = probe_interval(&Activity::Idle, PowerState::PluggedIn).unwrap();
        let idle_battery = probe_interval(&Activity::Idle, PowerState::Battery).unwrap();
        assert!(active_battery > active_mains);
        assert!(idle_battery > idle_mains);
    }

    #[test]
    fn recent_usage_quickens_probing() {
        for power in [PowerState::PluggedIn, PowerState::Battery] {
            let active = probe_interval(&running(), power).unwrap();
            let idle = probe_interval(&Activity::Idle, power).unwrap();
            assert!(active < idle);
        }
    }

    #[test]
    fn recent_timer_counts_as_usage() {
        let recent = Activity::Recent(entry(false));
        let interval = probe_interval(&recent, PowerState::PluggedIn).unwrap();
        let idle = probe_interval(&Activity::Idle, PowerState::PluggedIn).unwrap();
        assert!(interval < idle);
    }
}

mod target_ranking {
    use super::*;

    fn day() -> CalendarDate {
        CalendarDate::new(2026, 8, 29)
    }

    /// Ids are derived from the names, as the Swift test derives them from hashes:
    /// distinct names give distinct projects and tasks.
    fn id_of(name: &str) -> i64 {
        name.bytes().fold(7i64, |hash, byte| {
            hash.wrapping_mul(31).wrapping_add(i64::from(byte))
        }) & 0xFFFF
    }

    /// A run on `project` and `task`, `days_ago` before the day, at noon.
    fn entry(project: &str, task: &str, days_ago: i32) -> Run {
        let noon = day().adding_days(-days_ago).start_of_day(&zone());
        let begin = crate::models::offset_by(noon, 12.0 * 3600.0);
        Run {
            id: EntryId::Server(id_of(&format!("{project}{task}{days_ago}"))),
            project: Reference::new(id_of(project), project),
            task: Reference::new(id_of(task), task),
            client: Some(Reference::new(1, "A Client")),
            notes: String::new(),
            begin,
            end: Some(crate::models::offset_by(begin, 3600.0)),
            is_locked: false,
            is_billable: true,
            is_logged: false,
            is_pending: false,
            updated_at: begin,
        }
    }

    fn ranked(runs: &[Run]) -> Vec<TimerTarget> {
        rank_by_usage(runs, day(), &zone())
    }

    #[test]
    fn only_includes_used_targets() {
        let found = ranked(&[entry("Acme", "Programming", 1)]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].task.name, "Programming");
    }

    /// The complaint that prompted this: an alphabetical list puts Business
    /// Development above the thing you do every day.
    #[test]
    fn habit_beats_one_offs() {
        let mut runs: Vec<Run> = (0..10)
            .map(|days| entry("Acme", "Programming", days))
            .collect();
        runs.push(entry("Acme", "Business Development", 80));
        let found = ranked(&runs);
        assert_eq!(found.first().unwrap().task.name, "Programming");
        assert_eq!(found.last().unwrap().task.name, "Business Development");
    }

    /// Frequency alone would keep a finished project pinned for weeks.
    #[test]
    fn recency_beats_raw_frequency() {
        let runs: Vec<Run> = (60..90)
            .map(|days| entry("Old", "Programming", days))
            .chain((0..5).map(|days| entry("Current", "Programming", days)))
            .collect();
        assert_eq!(ranked(&runs)[0].project.name, "Current");
    }

    /// Recency alone would let one stray entry outrank months of real work.
    #[test]
    fn one_stray_entry_does_not_win() {
        let mut runs: Vec<Run> = (0..20)
            .map(|days| entry("Steady", "Programming", days + 2))
            .collect();
        runs.push(entry("Stray", "Meeting", 0));
        assert_eq!(ranked(&runs)[0].project.name, "Steady");
    }

    #[test]
    fn is_stable() {
        let runs = vec![entry("A", "One", 3), entry("B", "Two", 3)];
        let reversed: Vec<Run> = runs.iter().rev().cloned().collect();
        let first: Vec<String> = ranked(&runs).iter().map(TimerTarget::id).collect();
        let second: Vec<String> = ranked(&reversed).iter().map(TimerTarget::id).collect();
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn ordered_targets_merges_sources() {
        let (fake, _) = server();
        insert(&fake, &support_meetings(), -120.0, -60.0);
        let mac = machine(&fake).await;

        let state = mac.tracker.state();
        let ordered = state.ordered_targets();
        assert_eq!(ordered.len(), state.targets.len());
        let unique: HashSet<String> = ordered.iter().map(TimerTarget::id).collect();
        assert_eq!(unique.len(), ordered.len());
        // What the user logs comes first.
        assert_eq!(ordered[0].id(), support_meetings().id());
    }
}

// MARK: The connection

mod disconnecting {
    use super::*;

    /// A sync whose refresh is still in flight when the user disconnects must not
    /// land afterwards: it would put the old account's entries back on screen, and
    /// into the cache the next launch restores.
    #[tokio::test]
    async fn waits_out_a_sync_in_flight() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -60.0, -30.0);
        let held = Held::new(fake.clone(), "timesheets");
        let mac = Machine::new(held.clone(), at(0.0));
        mac.tracker.sync().await;
        assert_eq!(mac.tracker.state().entries.len(), 1);

        held.hold();
        let syncing = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.sync().await })
        };
        wait_for("the held request to arrive", || held.held() > 0).await;
        let disconnecting = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.disconnect().await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        held.release();
        syncing.await.unwrap();
        disconnecting.await.unwrap();

        let state = mac.tracker.state();
        assert_eq!(state.connection, Connection::NeedsCredentials);
        assert!(state.entries.is_empty());
        assert!(state.account.is_none());
        assert!(
            SnapshotStore::new(mac.directory.path().join("cache.json"))
                .load()
                .is_none()
        );
        assert!(mac.credentials.read().unwrap().is_none());
    }
}

/// A token revoked while changes wait offline: the tracker asks for new
/// credentials, and keeps the changes for them.
mod rejected_token {
    use super::*;

    #[tokio::test]
    async fn asks_for_credentials_and_keeps_the_queue() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        mac.link.cut();
        mac.tracker.start(&website_development(), None).await;
        let Machine { directory, .. } = mac;

        fake.fault(Method::Post, "sheaves/changes", FaultKind::Refuse(401), 1);
        let reopened = Machine::in_directory(fake.clone(), at(0.0), directory, Some(2));
        reopened.launch().await;

        let state = reopened.tracker.state();
        assert_eq!(state.connection, Connection::NeedsCredentials);
        assert_eq!(state.pending_count, 1);
        assert_eq!(reopened.queue().count(), 1);
        assert!(fake.timesheets().is_empty());
    }
}

/// A shell may abandon a call part way, through a timeout or a cancelled task, and
/// nothing it began may be left half done.
mod abandoned_calls {
    use super::*;

    #[tokio::test]
    async fn an_abandoned_connect_puts_everything_back() {
        let (fake, _) = server();
        let held = Held::new(fake.clone(), "users/me");
        let mac = Machine::new(held.clone(), at(0.0));
        mac.tracker.sync().await;
        assert_eq!(mac.tracker.state().connection, Connection::Online);

        held.hold();
        let connecting = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move {
                tracker
                    .connect(Credentials::new("https://other.test", "other"), false)
                    .await
            })
        };
        wait_for("the held request to arrive", || held.held() > 0).await;
        connecting.abort();
        let _ = connecting.await;
        held.release();

        assert_eq!(mac.tracker.state().connection, Connection::Online);
        assert_eq!(
            mac.tracker.inner.client.installed_credentials(),
            Some(fixture::credentials())
        );
        // And syncs are let through again.
        mac.tracker.sync().await;
        assert_eq!(mac.tracker.state().connection, Connection::Online);
        assert_eq!(mac.tracker.inner.syncs_in_flight.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_abandoned_sync_does_not_stop_the_probe() {
        let (fake, _) = server();
        let held = Held::new(fake.clone(), "timesheets");
        let mac = Machine::new(held.clone(), at(0.0));

        held.hold();
        let syncing = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.sync().await })
        };
        wait_for("the held request to arrive", || held.held() > 0).await;
        syncing.abort();
        let _ = syncing.await;
        held.release();

        assert_eq!(mac.tracker.inner.syncs_in_flight.load(Ordering::SeqCst), 0);
    }
}

/// The user moves on while a request is still on its way. What comes back was
/// fetched for a day or an account they have left, and must not be shown.
mod answers_that_arrive_late {
    use super::*;

    /// Starts a sync that parks on `fragment`, then moves to `day` the way a click
    /// on the day arrows does, without letting the sync that move starts run, so
    /// that what the parked sync applied is all there is to see. Returns the
    /// machine with the parked sync finished.
    async fn move_to_another_day_during_a_sync(mac: Machine, held: Arc<Held>) -> Machine {
        held.hold();
        let syncing = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.sync().await })
        };
        wait_for("the held request to arrive", || held.held() > 0).await;
        let day = today().adding_days(-1);
        let moving = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.select_day(day).await })
        };
        wait_for("the selected day to show", || {
            mac.tracker.state().day == day
        })
        .await;
        // Its sync is queued behind the parked one; leave it out of the picture.
        moving.abort();
        let _ = moving.await;
        held.release();
        syncing.await.unwrap();
        mac
    }

    #[tokio::test]
    async fn a_day_list_fetched_for_the_day_left_is_dropped() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -60.0, -30.0);
        let held = Held::new(fake.clone(), "timesheets");
        let mac = Machine::new(held.clone(), at(0.0));
        mac.tracker.sync().await;
        assert_eq!(mac.tracker.state().entries.len(), 1);

        let mac = move_to_another_day_during_a_sync(mac, held).await;

        assert_eq!(mac.tracker.state().day, today().adding_days(-1));
        assert!(mac.tracker.inner.state.lock().unwrap().runs.is_empty());
    }

    #[tokio::test]
    async fn account_data_fetched_for_the_day_left_is_dropped() {
        let (fake, _) = server();
        let held = Held::new(fake.clone(), "customers");
        let mac = Machine::new(held.clone(), at(0.0));

        let mac = move_to_another_day_during_a_sync(mac, held).await;

        assert!(mac.tracker.state().targets.is_empty());
        assert_ne!(mac.tracker.state().connection, Connection::Online);
    }

    #[tokio::test]
    async fn budgets_added_up_for_the_day_left_are_dropped() {
        let (fake, _) = server();
        let held = Held::new(fake.clone(), "project=");
        let mac = Machine::new(held.clone(), at(0.0));

        let mac = move_to_another_day_during_a_sync(mac, held).await;

        assert!(mac.tracker.state().budgets.is_empty());
    }

    /// The account is asked for when none is known, and answers late.
    #[tokio::test]
    async fn an_account_fetched_for_the_day_left_is_dropped() {
        let (fake, _) = server();
        let held = Held::new(fake.clone(), "users/me");
        let mac = Machine::new(held.clone(), at(0.0));

        let mac = move_to_another_day_during_a_sync(mac, held).await;

        assert!(mac.tracker.state().account.is_none());
    }

    /// Logging time on a day that isn't loaded reads that day first. If the user
    /// connects to another account meanwhile, the entry they asked for was meant
    /// for the account they left, and is not logged.
    #[tokio::test]
    async fn time_is_not_logged_into_an_account_connected_during_the_read() {
        let (fake, _) = server();
        let held = Held::new(fake.clone(), "timesheets");
        let mac = Machine::new(held.clone(), at(0.0));
        mac.tracker.sync().await;

        held.hold();
        let logging = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move {
                tracker
                    .log_time(&support_meetings(), today().adding_days(-3), 1.0, None)
                    .await
            })
        };
        wait_for("the held request to arrive", || held.held() > 0).await;
        mac.tracker
            .inner
            .client
            .set_credentials(Some(Credentials::new("https://other.test", "other")));
        held.release();
        logging.await.unwrap();

        assert_eq!(mac.tracker.inner.queue.count(), 0);
        assert!(fake.timesheets().is_empty());
    }

    /// A caller that gives up on `connect` while it checks the server's settings
    /// has still connected: the tracker must be online and ticking, not stuck
    /// `Connecting`.
    #[tokio::test]
    async fn an_abandoned_settings_check_leaves_a_working_session() {
        let (fake, _) = server();
        let held = Held::new(fake.clone(), "config/timesheet");
        let mac = Machine::new(held.clone(), at(0.0));
        mac.tracker.disconnect().await;

        held.hold();
        let connecting = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move { tracker.connect(fixture::credentials(), false).await })
        };
        wait_for("the held request to arrive", || held.held() > 0).await;
        connecting.abort();
        let _ = connecting.await;
        held.release();

        assert_eq!(mac.tracker.state().connection, Connection::Online);
        assert!(mac.tracker.inner.ticker.lock().unwrap().is_some());
        assert!(mac.credentials.read().unwrap().is_some());
    }
}

mod refused_changes {
    use super::*;

    /// The server refused the change and it was dropped, so the user must be told,
    /// even though the refresh after it succeeded.
    #[tokio::test]
    async fn the_refusal_outlasts_the_refresh() {
        let (fake, _) = server();
        let id = insert_noted(&fake, &website_development(), "Billed", -120.0, -60.0);
        let mac = machine(&fake).await;
        let before = row(&mac, "Billed");
        // Invoiced on the web after this machine last looked.
        fake.edit(id, |entry| entry.exported = true);

        mac.tracker.delete(&before).await;

        let state = mac.tracker.state();
        assert!(
            matches!(&state.connection, Connection::Offline { reason } if !reason.is_empty()),
            "{:?}",
            state.connection
        );
        assert_eq!(state.pending_count, 0);
        // Nothing was lost: the entry is still there, and now shown as invoiced.
        assert!(fake.timesheet(id).is_some());
        assert!(row(&mac, "Billed").is_locked);
    }
}

/// One durable record of who is connected: the stored login. A crash between any
/// two writes leaves the queue's owner or the cache disagreeing with it, and the
/// login wins.
mod one_record_of_the_connection {
    use super::*;

    fn colleague_login() -> Login {
        Login {
            credentials: Credentials::new(SERVER, COLLEAGUE_TOKEN),
            user_id: Some(COLLEAGUE),
        }
    }

    /// Fills the queue and the cache as the fake server's user, offline.
    async fn leave_work_queued(fake: &Arc<FakeKimai>) -> Machine {
        let mac = machine(fake).await;
        mac.link.cut();
        mac.tracker.start(&website_development(), None).await;
        mac
    }

    /// The app died after saving a colleague's login and before claiming the
    /// queue. The login says whose the token is, so the queue is refused without
    /// asking the server, and without trusting the cached previous user.
    #[tokio::test]
    async fn the_login_decides_whose_queue_it_is() {
        let (fake, _) = server();
        add_colleague(&fake);
        let mac = leave_work_queued(&fake).await;
        fake.forget_calls();

        let (tracker, _) = tracker_with_login(
            fake.clone(),
            mac.directory.path(),
            colleague_login(),
            at(0.0),
        );
        tracker.bootstrap().await;

        assert_eq!(tracker.state().connection, Connection::NeedsCredentials);
        assert!(fake.creates().is_empty());
        assert!(gets(&fake, "users/me").is_empty());
        assert_eq!(mac.queue().count(), 1);
    }

    /// A cache left by someone else is not shown, even before any sync.
    #[tokio::test]
    async fn a_cache_of_someone_else_is_not_restored() {
        let (fake, _) = server();
        add_colleague(&fake);
        let mac = leave_work_queued(&fake).await;
        assert!(
            SnapshotStore::new(mac.directory.path().join("cache.json"))
                .load()
                .is_some()
        );
        fake.go_offline();

        let (tracker, _) = tracker_with_login(
            fake.clone(),
            mac.directory.path(),
            colleague_login(),
            at(0.0),
        );
        tracker.bootstrap().await;

        let state = tracker.state();
        assert!(state.account.is_none());
        assert!(state.entries.is_empty());
        assert!(state.targets.is_empty());
    }

    /// A login saved without its user vouches for nobody: its cache is shown only
    /// once the server has said whose the token is, so not on a launch that
    /// cannot reach the server.
    #[tokio::test]
    async fn an_old_login_shows_no_cache_it_cannot_vouch_for() {
        let (fake, _) = server();
        let mac = leave_work_queued(&fake).await;
        fake.go_offline();

        let old = Login {
            credentials: fixture::credentials(),
            user_id: None,
        };
        let (tracker, _) = tracker_with_login(fake.clone(), mac.directory.path(), old, at(0.0));
        tracker.bootstrap().await;

        assert!(tracker.state().entries.is_empty());
        assert!(tracker.state().targets.is_empty());
    }

    /// A login saved without its user is completed the first time the server is
    /// asked, and not asked again.
    #[tokio::test]
    async fn an_old_login_learns_its_user_once() {
        let (fake, _) = server();
        let mac = leave_work_queued(&fake).await;
        fake.forget_calls();

        let old = Login {
            credentials: fixture::credentials(),
            user_id: None,
        };
        let (tracker, store) = tracker_with_login(fake.clone(), mac.directory.path(), old, at(0.0));
        tracker.bootstrap().await;

        assert_eq!(store.read().unwrap().unwrap().user_id, Some(fake.user_id()));
        assert_eq!(fake.creates().len(), 1);
        // Two reads in the launch: the bootstrap's, to learn the user, and the
        // first sync's, which asks for the account itself because the cached one
        // is older than the account data's lifetime says it may be. The next sync
        // asks neither.
        assert_eq!(gets(&fake, "users/me").len(), 2);
        tracker.sync().await;
        assert_eq!(gets(&fake, "users/me").len(), 2);
    }
}

mod reconnecting {
    use super::*;

    /// A refusal to read budgets is treated as final, which is right for one token
    /// and wrong across two. An expired token drops the connection to "needs
    /// credentials" without `disconnect` being called, so a session could
    /// reconnect with a better token and still never ask again.
    #[tokio::test]
    async fn connect_resets_refusals() {
        let (fake, _) = server();
        let gate = BudgetGate::new(&fake, Some(403));
        let mac = Machine::new(gate.clone(), at(0.0));
        mac.tracker.sync().await;
        mac.tracker.sync().await;
        assert!(mac.tracker.state().budgets.is_empty());
        assert_eq!(gate.asked(), 1);

        mac.tracker
            .connect(fixture::credentials(), false)
            .await
            .unwrap();

        // The same gate still refuses, but the budgets were asked for again rather
        // than being written off with the previous token.
        assert_eq!(gate.asked(), 2);
    }

    /// Resetting the probe without clearing what it gates was the worse half of a
    /// fix: a budget refresh only overwrites on success, so a transient failure
    /// after connecting left the previous account's figures on screen under the
    /// new token.
    #[tokio::test]
    async fn connect_clears_budgets() {
        let (fake, _) = server();
        let gate = BudgetGate::new(&fake, Some(500));
        let directory = tempfile::tempdir().unwrap();
        // A cache standing in for the previous account, so there is something to
        // inherit.
        SnapshotStore::new(directory.path().join("cache.json"))
            .save(&CachedSnapshot {
                account: Some(Account {
                    user_id: fake.user_id(),
                    name: "Pat".to_string(),
                    server: SERVER.to_string(),
                    time_zone: fixture::ZONE.to_string(),
                    week_start: Weekday::Monday,
                    weekly_capacity_hours: 0.0,
                }),
                budgets: vec![ProjectBudget {
                    currency_code: Some("GBP".to_string()),
                    ..ProjectBudget::new(
                        WEBSITE,
                        "Stale project",
                        BudgetBasis::ProjectCost,
                        Some(5000.0),
                        Some(100.0),
                        Some(4900.0),
                    )
                }],
                ..CachedSnapshot::default()
            })
            .unwrap();
        let mac = Machine::in_directory(gate.clone(), at(0.0), directory, Some(2));
        mac.launch().await;
        assert_eq!(
            mac.tracker.state().budgets[&WEBSITE]
                .currency_code
                .as_deref(),
            Some("GBP"),
            "the cache should have been restored"
        );

        mac.tracker
            .connect(fixture::credentials(), false)
            .await
            .unwrap();

        assert!(mac.tracker.state().budgets.is_empty());
        assert_eq!(mac.tracker.state().connection, Connection::Online);
    }
}

/// An expired token drops the connection without `disconnect` running, so whatever
/// was queued offline is still there when the next credentials arrive. Whose they
/// are decides everything: the same person must not lose their work, and anyone
/// else must not send it.
mod queue_ownership {
    use super::*;

    /// The same server under another address, which is another account as far as
    /// a queue is concerned.
    fn other_server() -> Credentials {
        Credentials::new("https://other.test", crate::fake_kimai::FAKE_TOKEN)
    }

    /// Syncs as the fake server's user, then starts a timer with the network gone,
    /// so one create is left queued under that server and user. The directory
    /// holds the queue.
    async fn queue_one_start_offline(fake: &Arc<FakeKimai>) -> tempfile::TempDir {
        let mac = machine(fake).await;
        mac.link.cut();
        mac.tracker.start(&website_development(), None).await;
        assert_eq!(mac.tracker.state().pending_count, 1);
        mac.directory
    }

    #[tokio::test]
    async fn the_same_owner_keeps_the_queue() {
        let (fake, _) = server();
        fake.add_user(FakeUser {
            id: fake.user_id(),
            username: "pat".to_string(),
            alias: None,
            timezone: fixture::ZONE.to_string(),
            preferences: Vec::new(),
            token: "renewed".to_string(),
        });
        let directory = queue_one_start_offline(&fake).await;
        let mac = Machine::in_directory(fake.clone(), at(0.0), directory, Some(2));

        // A new token for the same server and user: only those identify the owner.
        mac.tracker
            .connect(Credentials::new(SERVER, "renewed"), false)
            .await
            .unwrap();

        assert_eq!(mac.tracker.state().pending_count, 0);
        assert_eq!(fake.creates().len(), 1);
        assert_eq!(fake.running().len(), 1);
    }

    /// Pasted credentials often carry a newline; the core trims them, whichever
    /// shell they came from.
    #[tokio::test]
    async fn connect_trims_what_was_pasted() {
        let (fake, _) = server();
        let directory = tempfile::tempdir().unwrap();
        let (tracker, store) = tracker_on(fake.clone(), directory.path(), None, None, at(0.0));
        let pasted = Credentials {
            server: format!(" {SERVER}\n"),
            token: format!("{} \n", crate::fake_kimai::FAKE_TOKEN),
        };

        tracker.connect(pasted, false).await.unwrap();

        let login = store.read().unwrap().unwrap();
        assert_eq!(login.credentials, fixture::credentials());
        // The login records whose credentials they are, in the same write.
        assert_eq!(login.user_id, Some(fake.user_id()));
    }

    #[tokio::test]
    async fn another_server_is_refused() {
        let (fake, _) = server();
        let directory = queue_one_start_offline(&fake).await;
        fake.forget_calls();
        let (tracker, _) = tracker_on(fake.clone(), directory.path(), None, None, at(0.0));
        // Launched as the apps launch: with no login, it asks for one.
        tracker.bootstrap().await;
        assert_eq!(tracker.state().connection, Connection::NeedsCredentials);

        let result = tracker.connect(other_server(), false).await;

        assert_eq!(
            result,
            Err(ConnectError::UnsentChangesBelongElsewhere { count: 1 })
        );
        assert_eq!(tracker.state().connection, Connection::NeedsCredentials);
        assert!(fake.creates().is_empty());
        // Still on disk for the account that made it to come back to.
        assert_eq!(
            MutationQueue::open(directory.path().join("queue.json"), fixture::clock(at(0.0)))
                .count(),
            1
        );
    }

    /// One server holds many people, and an administrator's token can write to a
    /// colleague's entries: the case where a stale change succeeds.
    #[tokio::test]
    async fn another_user_is_refused() {
        let (fake, _) = server();
        add_colleague(&fake);
        let directory = queue_one_start_offline(&fake).await;
        fake.forget_calls();
        let (tracker, _) = tracker_on(fake.clone(), directory.path(), None, None, at(0.0));

        let result = tracker
            .connect(Credentials::new(SERVER, COLLEAGUE_TOKEN), false)
            .await;

        assert_eq!(
            result,
            Err(ConnectError::UnsentChangesBelongElsewhere { count: 1 })
        );
        assert!(fake.creates().is_empty());
        assert!(fake.timesheets().is_empty());
    }

    #[tokio::test]
    async fn discarding_connects() {
        let (fake, _) = server();
        let directory = queue_one_start_offline(&fake).await;
        fake.forget_calls();
        let (tracker, _) = tracker_on(fake.clone(), directory.path(), None, None, at(0.0));

        tracker.connect(other_server(), true).await.unwrap();

        assert_eq!(tracker.state().connection, Connection::Online);
        assert_eq!(tracker.state().pending_count, 0);
        assert!(fake.creates().is_empty());
        let queue =
            MutationQueue::open(directory.path().join("queue.json"), fixture::clock(at(0.0)));
        assert_eq!(
            queue.owner().map(|owner| owner.server),
            Some("https://other.test".to_string())
        );
    }

    /// Clearing the client on the way out turned a declined switch into a
    /// sign-out: the session that was working a moment ago could no longer sync
    /// at all.
    #[tokio::test]
    async fn a_refused_connect_changes_nothing() {
        let (fake, _) = server();
        let directory = queue_one_start_offline(&fake).await;
        let mac = Machine::in_directory(fake.clone(), at(0.0), directory, Some(2));

        let result = mac.tracker.connect(other_server(), false).await;
        assert!(matches!(
            result,
            Err(ConnectError::UnsentChangesBelongElsewhere { .. })
        ));
        mac.tracker.sync().await;

        // The queued start went out after all, under the account that made it.
        let creates = fake.creates();
        assert_eq!(creates.len(), 1);
        assert_eq!(mac.tracker.state().connection, Connection::Online);
        assert_eq!(
            mac.tracker.inner.client.installed_credentials(),
            Some(fixture::credentials())
        );
    }

    /// `connect` is not the only way to a drain: a launch that finds new
    /// credentials in the store beside a queue nobody claimed for them syncs
    /// straight away.
    #[tokio::test]
    async fn sync_refuses_another_servers_queue() {
        let (fake, _) = server();
        let directory = queue_one_start_offline(&fake).await;
        fake.forget_calls();
        let login = Login {
            credentials: other_server(),
            user_id: Some(fake.user_id()),
        };
        let (tracker, _) = tracker_with_login(fake.clone(), directory.path(), login, at(0.0));

        tracker.bootstrap().await;

        assert!(fake.creates().is_empty());
        assert_eq!(tracker.state().connection, Connection::NeedsCredentials);
        assert_eq!(tracker.state().pending_count, 1);
    }

    /// With no cache to name the user, the sync has to ask the server who it is
    /// speaking for.
    #[tokio::test]
    async fn sync_refuses_another_users_queue() {
        let (fake, _) = server();
        add_colleague(&fake);
        let directory = queue_one_start_offline(&fake).await;
        std::fs::remove_file(directory.path().join("cache.json")).ok();
        fake.forget_calls();
        let login = Login {
            credentials: Credentials::new(SERVER, COLLEAGUE_TOKEN),
            user_id: None,
        };
        let (tracker, _) = tracker_with_login(fake.clone(), directory.path(), login, at(0.0));

        tracker.bootstrap().await;

        assert!(fake.creates().is_empty());
        assert_eq!(tracker.state().connection, Connection::NeedsCredentials);
    }

    /// The same, with the previous user still in the cache: a launch after dying
    /// between saving new credentials and claiming the queue.
    #[tokio::test]
    async fn sync_refuses_another_users_queue_despite_the_cache() {
        let (fake, _) = server();
        add_colleague(&fake);
        let directory = queue_one_start_offline(&fake).await;
        assert!(
            SnapshotStore::new(directory.path().join("cache.json"))
                .load()
                .unwrap()
                .account
                .is_some()
        );
        fake.forget_calls();
        // The store holds no login, so `bootstrap` syncs nothing itself; the
        // client was given the colleague's token directly.
        let (tracker, _) = tracker_on(
            fake.clone(),
            directory.path(),
            None,
            Some(Credentials::new(SERVER, COLLEAGUE_TOKEN)),
            at(0.0),
        );
        tracker.bootstrap().await;
        assert_eq!(
            tracker.state().account.map(|account| account.user_id),
            Some(fake.user_id())
        );

        tracker.sync().await;

        assert!(fake.creates().is_empty());
        assert_eq!(tracker.state().connection, Connection::NeedsCredentials);
    }

    /// A queue is claimed before its first change is sent, so a retried create can
    /// always look among its owner's entries rather than post again.
    #[tokio::test]
    async fn an_unowned_queue_is_claimed_before_it_drains() {
        let (fake, _) = server();
        let directory = tempfile::tempdir().unwrap();
        unowned_create(directory.path());
        fake.fault(Method::Post, "sheaves/changes", FaultKind::Refuse(500), 1);
        let mac = Machine::in_directory(fake.clone(), at(0.0), directory, Some(2));

        mac.tracker.sync().await;

        assert_eq!(
            mac.queue().owner().map(|owner| owner.user_id),
            Some(fake.user_id())
        );
        assert_eq!(mac.queue().count(), 1);
    }

    #[tokio::test]
    async fn an_unowned_queue_is_kept_and_sent() {
        let (fake, _) = server();
        let directory = tempfile::tempdir().unwrap();
        unowned_create(directory.path());
        let mac = Machine::in_directory(fake.clone(), at(0.0), directory, Some(2));

        mac.tracker
            .connect(fixture::credentials(), false)
            .await
            .unwrap();

        assert_eq!(mac.tracker.state().pending_count, 0);
        assert_eq!(fake.creates().len(), 1);
        assert_eq!(
            mac.queue().owner().map(|owner| owner.user_id),
            Some(fake.user_id())
        );
    }

    /// A finished create in a queue no one has claimed.
    fn unowned_create(directory: &Path) {
        MutationQueue::open(directory.join("queue.json"), fixture::clock(at(0.0))).enqueue(
            Mutation::Create {
                local: Uuid::new_v4(),
                target: website_development(),
                notes: String::new(),
                begin: at(-60.0),
                end: Some(at(-30.0)),
                logged: false,
            },
        );
    }

    /// Changes queued on one spelling of a server's address stay the user's when
    /// they sign in again with another spelling of it: it is the same server.
    async fn keeps_the_queue_when_signing_in_as(spelling: &str) {
        let (fake, _) = server();
        fake.add_user(FakeUser {
            id: fake.user_id(),
            username: "pat".to_string(),
            alias: None,
            timezone: fixture::ZONE.to_string(),
            preferences: Vec::new(),
            token: "renewed".to_string(),
        });
        let directory = queue_one_start_offline(&fake).await;
        let mac = Machine::in_directory(fake.clone(), at(0.0), directory, Some(2));

        let result = mac
            .tracker
            .connect(Credentials::new(spelling, "renewed"), false)
            .await;

        assert_eq!(result, Ok(()));
        assert_eq!(mac.tracker.state().pending_count, 0);
        assert_eq!(fake.creates().len(), 1);
        assert_eq!(fake.running().len(), 1);
    }

    #[tokio::test]
    async fn a_trailing_slash_is_the_same_server() {
        keeps_the_queue_when_signing_in_as(&format!("{SERVER}/")).await;
    }

    #[tokio::test]
    async fn an_upper_case_host_is_the_same_server() {
        keeps_the_queue_when_signing_in_as("HTTPS://KIMAI.TEST").await;
    }
}

// MARK: Answering a question about an absence

/// The timer began at nine with an hour already on the row from the evening
/// before's start of the day, so an absence from half past nine leaves exactly an
/// hour and a half worked. Fixed instants keep the arithmetic out of the
/// assertions.
mod resolving_an_absence {
    use super::*;
    use crate::peers::board::Board as PresenceBoard;

    fn absence() -> Absence {
        Absence {
            began: at(30.0),
            ended: at(60.0),
        }
    }

    /// An hour on Website and Development earlier today, and a run of the same row
    /// that began at nine and still runs. Returns the server, a machine that has
    /// synced at 10:15, the running row, and the running entry's id.
    async fn with_running_timer() -> (Arc<FakeKimai>, Machine, TrackedEntry, i64) {
        let (fake, _) = server();
        insert(&fake, &website_development(), -120.0, -60.0);
        let id = insert_running(&fake, &website_development(), "", 0.0);
        let mac = machine_at(&fake, 75.0).await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        fake.forget_calls();
        (fake, mac, running, id)
    }

    fn meeting() -> TimerTarget {
        support_meetings()
    }

    #[tokio::test]
    async fn keep_is_silent() {
        let (fake, mac, running, _) = with_running_timer().await;

        mac.tracker
            .resolve(&absence(), &running, &AbsenceResolution::Keep)
            .await;

        assert!(changes_as_requests(&fake).is_empty());
    }

    /// The end goes to the moment the user left, and nothing else is created.
    #[tokio::test]
    async fn trim_and_stop_ends_the_run_where_the_user_left() {
        let (fake, mac, running, id) = with_running_timer().await;

        mac.tracker
            .resolve(&absence(), &running, &AbsenceResolution::TrimAndStop)
            .await;

        let writes = changes_as_requests(&fake);
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert!(writes[0].is(Method::Patch, &format!("timesheets/{id}")));
        assert_eq!(instant(&writes[0].body["end"]), at(30.0));
        assert_eq!(fake.timesheet(id).unwrap().end, Some(at(30.0)));
        let row = mac.tracker.state().entries[0].clone();
        assert!(!row.is_running);
        assert_eq!(row.banked_hours, 1.5);
    }

    /// The running entry on the server is still counting the absence, so carrying
    /// on ends it where the user left and starts another from where they came
    /// back.
    #[tokio::test]
    async fn trim_and_continue_ends_the_run_and_starts_another_when_they_returned() {
        let (fake, mac, running, id) = with_running_timer().await;

        mac.tracker
            .resolve(&absence(), &running, &AbsenceResolution::TrimAndContinue)
            .await;

        let writes = changes_as_requests(&fake);
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert!(writes[0].is(Method::Patch, &format!("timesheets/{id}")));
        assert_eq!(instant(&writes[0].body["end"]), at(30.0));
        let creates = fake.creates();
        assert_eq!(creates.len(), 1);
        assert_eq!(instant(&creates[0].body["begin"]), at(60.0));
        assert!(creates[0].body.get("end").is_none_or(Value::is_null));
        assert_eq!(creates[0].body["project"], WEBSITE);
        assert_eq!(creates[0].body["activity"], DEVELOPMENT);
        assert_eq!(
            spans(&fake),
            [(-120.0, Some(-60.0)), (0.0, Some(30.0)), (60.0, None)]
        );
        // One row, an hour and a half banked and the new run on top.
        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].banked_hours, 1.5);
        assert_eq!(rows[0].hours(at(75.0)), 1.75);
    }

    #[tokio::test]
    async fn trim_and_log_records_the_absence_against_another_target() {
        let (fake, mac, running, _) = with_running_timer().await;

        mac.tracker
            .resolve(
                &absence(),
                &running,
                &AbsenceResolution::TrimAndLog(meeting()),
            )
            .await;

        let logged: Vec<FakeTimesheet> = fake
            .timesheets()
            .into_iter()
            .filter(|entry| entry.project == SUPPORT)
            .collect();
        assert_eq!(logged.len(), 1);
        // With the absence's own start and end, not just its length.
        assert_eq!(logged[0].begin, at(30.0));
        assert_eq!(logged[0].end, Some(at(60.0)));
        assert_eq!(logged[0].tags, ["logged"]);
        // The timer it was taken from carries on from when the user came back.
        assert_eq!(fake.running().len(), 1);
        assert_eq!(fake.running()[0].begin, at(60.0));
        assert_eq!(fake.running()[0].project, WEBSITE);
        // Logged time is no timer, so it isn't marked as overlapping.
        assert!(mac.tracker.state().entries.iter().all(|row| !row.overlaps));
    }

    /// A timer this machine has never seen running while anyone was here, started
    /// on the web or a phone, must be left alone entirely.
    #[tokio::test]
    async fn a_timer_started_elsewhere_is_left_alone() {
        let (fake, mac, running, _) = with_running_timer().await;
        let earlier = Absence {
            began: at(-30.0),
            ended: at(60.0),
        };

        mac.tracker
            .resolve(&earlier, &running, &AbsenceResolution::TrimAndStop)
            .await;

        assert!(changes_as_requests(&fake).is_empty());
    }

    /// Asked about while its create was still queued, answered once it had landed:
    /// the answer still reaches the entry, which by then is known by its server id.
    #[tokio::test]
    async fn an_answer_finds_an_entry_whose_create_landed_since() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -120.0, -60.0);
        let id = insert_running(&fake, &website_development(), "", 0.0);
        let local = Uuid::new_v4();
        let directory = tempfile::tempdir().unwrap();
        // The user's own queue, which remembers what its creates earned.
        std::fs::write(
            directory.path().join("queue.json"),
            format!(
                r#"{{"pending":[],"resolved":[{{"local":"{local}","server_id":{id}}}],"owner":{{"server":"{SERVER}","user_id":{}}}}}"#,
                fake.user_id()
            ),
        )
        .unwrap();
        let mac = Machine::in_directory(fake.clone(), at(75.0), directory, Some(2));
        mac.tracker.sync().await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        let as_asked = TrackedEntry {
            id: EntryId::Local(local),
            runs: vec![EntryId::Local(local)],
            ..running
        };

        mac.tracker
            .resolve(&absence(), &as_asked, &AbsenceResolution::TrimAndStop)
            .await;

        assert_eq!(fake.timesheet(id).unwrap().end, Some(at(30.0)));
    }

    /// The running entry, carrying a stretch another machine wrote from twenty to
    /// ten past nine until `until` minutes after nine.
    async fn with_stretch_seen_elsewhere(
        until: f64,
    ) -> (Arc<FakeKimai>, Machine, TrackedEntry, i64) {
        let (fake, _) = server();
        insert(&fake, &website_development(), -120.0, -60.0);
        let id = insert_running(&fake, &website_development(), "", 0.0);
        let board = PresenceBoard {
            parts: [(
                "zzzz".to_string(),
                vec![Interval {
                    start: at(20.0),
                    end: at(until),
                }],
            )]
            .into(),
        };
        fake.edit(id, |entry| {
            entry
                .meta
                .insert(fields::PRESENCE.to_string(), board.encode());
        });
        let mac = machine_at(&fake, 75.0).await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        fake.forget_calls();
        (fake, mac, running, id)
    }

    /// Another machine wrote, after the question was asked, that it saw the user
    /// for the first twelve minutes of the half hour away. The question is
    /// withdrawn, and an answer given before the window caught up does nothing,
    /// rather than trim time that machine saw worked.
    #[tokio::test]
    async fn a_question_covered_in_part_since_is_withdrawn() {
        let (fake, mac, running, _) = with_stretch_seen_elsewhere(42.0).await;
        assert_eq!(
            mac.tracker.state().seen_elsewhere,
            [Interval {
                start: at(20.0),
                end: at(42.0)
            }]
        );
        assert!(!mac.tracker.state().absence_applies(&absence()));

        mac.tracker
            .resolve(&absence(), &running, &AbsenceResolution::TrimAndStop)
            .await;

        assert!(changes_as_requests(&fake).is_empty());
    }

    /// The stretch another machine last saw the user in can land a minute late and
    /// reach a minute into a real absence. That leaves the question standing.
    #[tokio::test]
    async fn a_minute_seen_elsewhere_leaves_the_question() {
        let (fake, mac, running, id) = with_stretch_seen_elsewhere(31.0).await;
        assert!(mac.tracker.state().absence_applies(&absence()));

        mac.tracker
            .resolve(&absence(), &running, &AbsenceResolution::TrimAndStop)
            .await;

        assert_eq!(fake.timesheet(id).unwrap().end, Some(at(30.0)));
    }

    /// Covered whole by another machine since it was asked, the absence is
    /// nobody's to trim.
    #[tokio::test]
    async fn a_trim_of_an_absence_covered_since_does_nothing() {
        let (fake, mac, running, _) = with_stretch_seen_elsewhere(65.0).await;
        assert!(!mac.tracker.state().absence_applies(&absence()));

        mac.tracker
            .resolve(&absence(), &running, &AbsenceResolution::TrimAndStop)
            .await;

        assert!(changes_as_requests(&fake).is_empty());
    }

    /// Trimming an absence and logging it is one change: the stop, the new run and
    /// the logged time are all saved on disk before the tracker waits for the
    /// network, so a quit in between cannot keep one without the others.
    #[tokio::test]
    async fn trim_and_log_queues_all_three_changes_before_the_network_is_asked() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -120.0, -60.0);
        let id = insert_running(&fake, &website_development(), "", 0.0);
        let held = Held::new(fake.clone(), "timesheets");
        let mac = Machine::new(held.clone(), at(75.0));
        mac.tracker.sync().await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();

        held.hold();
        let resolving = {
            let tracker = mac.tracker.clone();
            tokio::spawn(async move {
                tracker
                    .resolve(
                        &absence(),
                        &running,
                        &AbsenceResolution::TrimAndLog(meeting()),
                    )
                    .await
            })
        };
        wait_for("the held request to arrive", || held.held() > 0).await;
        let queued = mac.queue().pending();
        held.release();
        resolving.await.unwrap();

        assert_eq!(queued.len(), 3, "{queued:?}");
        assert!(matches!(
            &queued[0],
            Mutation::Stop { id: EntryId::Server(stopped), stopped_at }
                if *stopped == id && *stopped_at == at(30.0)
        ));
        assert!(matches!(
            &queued[1],
            Mutation::Create { begin, end: None, logged: false, .. } if *begin == at(60.0)
        ));
        assert!(matches!(
            &queued[2],
            Mutation::Create { begin, end: Some(end), logged: true, .. }
                if *begin == at(30.0) && *end == at(60.0)
        ));
    }
}

/// A timer the server has never heard of is trimmed in the queue, where the
/// create carries the end the user chose, so a pause taken before the queue
/// drained is never billed.
mod trimming_a_create_not_yet_sent {
    use super::*;

    fn absence(from: f64, to: f64) -> Absence {
        Absence {
            began: at(from),
            ended: at(to),
        }
    }

    #[tokio::test]
    async fn trim_and_stop_ends_the_create_where_the_user_left() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        mac.link.cut();
        mac.tracker.start(&website_development(), None).await;
        mac.set(at(45.0));
        let running = mac.tracker.state().running_entry().cloned().unwrap();

        mac.tracker
            .resolve(
                &absence(20.0, 40.0),
                &running,
                &AbsenceResolution::TrimAndStop,
            )
            .await;

        mac.link.mend();
        mac.tracker.sync().await;
        assert_eq!(spans(&fake), [(0.0, Some(20.0))]);
        let creates = fake.creates();
        assert_eq!(creates.len(), 1);
        assert_eq!(instant(&creates[0].body["end"]), at(20.0));
    }

    #[tokio::test]
    async fn trim_and_continue_queues_a_second_create_from_when_they_returned() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        mac.link.cut();
        mac.tracker.start(&website_development(), None).await;
        mac.set(at(45.0));
        let running = mac.tracker.state().running_entry().cloned().unwrap();

        mac.tracker
            .resolve(
                &absence(20.0, 40.0),
                &running,
                &AbsenceResolution::TrimAndContinue,
            )
            .await;

        mac.link.mend();
        mac.tracker.sync().await;
        assert_eq!(spans(&fake), [(0.0, Some(20.0)), (40.0, None)]);
        assert!((mac.tracker.state().entries[0].hours(at(45.0)) - 25.0 / 60.0).abs() < 1e-9);
    }

    /// Worked from nine to half past, paused, back at ten, away from twenty past:
    /// fifty minutes, whatever the span from the first start.
    #[tokio::test]
    async fn a_pause_and_an_absence_before_the_first_send_cost_nothing() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        mac.link.cut();
        mac.tracker.start(&website_development(), None).await;
        mac.set(at(30.0));
        mac.tracker.stop_running().await;
        mac.set(at(60.0));
        let stopped = mac.tracker.state().entries[0].clone();
        mac.tracker.resume(&stopped).await;
        mac.set(at(100.0));
        let running = mac.tracker.state().running_entry().cloned().unwrap();

        mac.tracker
            .resolve(
                &absence(80.0, 95.0),
                &running,
                &AbsenceResolution::TrimAndStop,
            )
            .await;

        mac.link.mend();
        mac.tracker.sync().await;
        assert_eq!(spans(&fake), [(0.0, Some(30.0)), (60.0, Some(80.0))]);
        assert_eq!(mac.tracker.state().entries[0].banked_hours, 50.0 / 60.0);
    }
}

// MARK: Two machines

/// The Mac and Hostess on one server, each with its own clock and files, acting
/// out what the design calls changes made on two machines while one was offline:
/// neither the server nor the client can make a change conditional on nobody
/// having changed the entry since, so a machine back online replays what the user
/// did against a server that has moved on. Each scenario checks what the server
/// holds, and whether the day view marks what the sync could not settle.
mod two_machines {
    use super::*;

    struct Desk {
        fake: Arc<FakeKimai>,
        server_clock: Arc<ManualClock>,
        mac: Machine,
        hostess: Machine,
    }

    impl Desk {
        /// Both machines synced at nine, on a server holding `setup`'s entries.
        async fn new(setup: impl FnOnce(&FakeKimai)) -> Self {
            let (fake, server_clock) = server();
            setup(&fake);
            let mac = machine(&fake).await;
            let hostess = machine(&fake).await;
            // Each machine sends its own id, which the server records on the ends
            // it sets: a stop reads it to tell its machine's ends from the other's.
            mac.tracker
                .join(Arc::new(crate::peers::Peers::new(300.0, "mac1")));
            hostess
                .tracker
                .join(Arc::new(crate::peers::Peers::new(300.0, "hos1")));
            Self {
                fake,
                server_clock,
                mac,
                hostess,
            }
        }

        /// Moves the server's clock and `machine`'s to `time`.
        fn tick(&self, machine: &Machine, time: Timestamp) {
            self.server_clock.set(time);
            machine.set(time);
        }
    }

    /// The Mac resumes a row at nine and loses its connection before the create
    /// is sent. Hostess resumes and stops the same row from eleven to half past.
    /// When the Mac is back at noon its create lands: nothing was running, so it
    /// is posted running from nine, and the two entries overlap. Neither machine
    /// settles that for the user; the day view marks it.
    #[tokio::test]
    async fn a_resume_made_offline_overlaps_one_made_elsewhere_meanwhile() {
        let desk = Desk::new(|fake| {
            insert_noted(fake, &website_development(), "Checkout", -120.0, -60.0);
        })
        .await;
        desk.mac.link.cut();
        desk.mac.tracker.resume(&row(&desk.mac, "Checkout")).await;

        desk.tick(&desk.hostess, at(120.0));
        desk.hostess.tracker.sync().await;
        desk.hostess
            .tracker
            .resume(&row(&desk.hostess, "Checkout"))
            .await;
        desk.tick(&desk.hostess, at(150.0));
        desk.hostess.tracker.stop_running().await;
        assert_eq!(
            spans(&desk.fake),
            [(-120.0, Some(-60.0)), (120.0, Some(150.0))]
        );

        desk.tick(&desk.mac, at(180.0));
        desk.mac.link.mend();
        desk.mac.tracker.sync().await;

        // The Mac's create posts running from nine, where it began.
        assert_eq!(
            spans(&desk.fake),
            [(-120.0, Some(-60.0)), (120.0, Some(150.0)), (0.0, None)]
        );
        let created = desk.fake.creates().pop().unwrap();
        assert_eq!(instant(&created.body["begin"]), at(0.0));
        assert!(created.body.get("end").is_none());
        // Hostess's half hour is untouched.
        assert_eq!(desk.fake.timesheets()[1].end, Some(at(150.0)));
        // Both day views show one row, running, marked as overlapping.
        desk.hostess.tracker.sync().await;
        for machine in [&desk.mac, &desk.hostess] {
            // The ticker, which the tests don't run, keeps the state's clock up
            // to date; a run that began at nine overlaps another only up to it.
            machine.tracker.restart_clock();
            let rows = machine.tracker.state().entries;
            assert_eq!(rows.len(), 1);
            assert!(rows[0].is_running);
            assert!(rows[0].overlaps, "{rows:#?}");
            assert_eq!(rows[0].runs.len(), 3);
        }
    }

    /// The Mac was running A from nine, and the user switched to B at ten with the
    /// connection down. At half past, with the server's clock at half past too,
    /// the Mac catches up. Kimai's own stop of A would be at half past; the user
    /// switched at ten.
    #[tokio::test]
    async fn a_switch_made_offline_ends_the_first_timer_where_the_user_switched() {
        let desk = Desk::new(|_| {}).await;
        desk.mac.tracker.start(&website_design(), None).await;
        let a = desk.fake.running()[0].id;
        desk.mac.link.cut();

        desk.tick(&desk.mac, at(60.0));
        desk.mac.tracker.start(&website_development(), None).await;
        desk.tick(&desk.mac, at(90.0));
        desk.mac.link.mend();
        desk.mac.tracker.sync().await;

        let a = desk.fake.timesheet(a).unwrap();
        assert_eq!(a.end, Some(at(60.0)));
        let running = desk.fake.running();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].begin, at(60.0));
        assert_eq!(running[0].activity, DEVELOPMENT);
        assert_eq!(
            desk.mac.tracker.state().running_entry().unwrap().task.name,
            "Development"
        );
        assert!(
            desk.mac
                .tracker
                .state()
                .entries
                .iter()
                .all(|row| !row.overlaps)
        );
    }

    /// The Mac, offline, starts B at ten. Hostess, online, starts C at a quarter
    /// past. When the Mac comes back at half past, C started later, so it wins:
    /// B is posted already ended at a quarter past, and C keeps running.
    #[tokio::test]
    async fn a_timer_started_later_elsewhere_wins_over_one_started_offline() {
        let desk = Desk::new(|_| {}).await;
        desk.mac.link.cut();
        desk.tick(&desk.mac, at(60.0));
        desk.mac.tracker.start(&website_development(), None).await;

        desk.tick(&desk.hostess, at(75.0));
        desk.hostess.tracker.start(&website_design(), None).await;

        desk.tick(&desk.mac, at(90.0));
        desk.mac.link.mend();
        desk.mac.tracker.sync().await;

        let saved = desk.fake.timesheets();
        assert_eq!(saved.len(), 2);
        let b = saved
            .iter()
            .find(|entry| entry.activity == DEVELOPMENT)
            .unwrap();
        let c = saved
            .iter()
            .find(|entry| entry.activity == fixture::DESIGN)
            .unwrap();
        assert_eq!((b.begin, b.end), (at(60.0), Some(at(75.0))));
        assert!(c.is_running());
        assert_eq!(c.begin, at(75.0));
        // The Mac now shows C running, and no running B.
        let state = desk.mac.tracker.state();
        assert_eq!(state.running_entry().unwrap().task.name, "Design");
        assert_eq!(state.entries.iter().filter(|row| row.is_running).count(), 1);
        assert!(state.entries.iter().all(|row| !row.overlaps));
        assert_eq!(state.pending_count, 0);
    }

    /// The Mac stopped the run at ten, offline. Hostess's clock runs a minute
    /// ahead: its user stopped and resumed the same row a few seconds later, which
    /// that clock calls a minute and a half after the Mac's stop. A run that began
    /// within two minutes after the stop is taken for the same moment, so the
    /// Mac's stop ends it where it began.
    #[tokio::test]
    async fn a_run_begun_within_two_minutes_after_the_stop_is_ended_at_its_start() {
        let (desk, stop_at) = clocks_disagree(60.0).await;

        let saved = desk.fake.timesheets();
        assert_eq!(saved.len(), 2);
        // Hostess's own stop ended the first run, a few seconds on Hostess's clock.
        assert_eq!(saved[0].end, Some(crate::models::offset_by(stop_at, 80.0)));
        // The second run began at 85 seconds, and the Mac's stop ended it there.
        let second = crate::models::offset_by(stop_at, 85.0);
        assert_eq!((saved[1].begin, saved[1].end), (second, Some(second)));
        assert!(desk.fake.running().is_empty());
    }

    /// With the clocks further apart than that, the run began after the user
    /// pressed stop by more than a slip of the clock could explain, so it was
    /// changed later and the later action wins: the Mac's stop is dropped.
    #[tokio::test]
    async fn a_run_begun_later_than_that_keeps_running_and_the_stop_is_dropped() {
        let (desk, stop_at) = clocks_disagree(180.0).await;

        let saved = desk.fake.timesheets();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].end, Some(crate::models::offset_by(stop_at, 200.0)));
        assert_eq!(saved[1].begin, crate::models::offset_by(stop_at, 205.0));
        assert!(saved[1].is_running());
        let state = desk.mac.tracker.state();
        assert_eq!(
            state.running_entry().unwrap().timer_started_at,
            Some(saved[1].begin)
        );
        assert_eq!(state.pending_count, 0);
    }

    /// A run of "Checkout" has been going since eight. The Mac, offline, stops it
    /// at half past nine. Twenty seconds later by the user's watch, Hostess, whose
    /// clock is `skew` seconds ahead of the Mac's, still shows it running: the
    /// user stops it there and, five seconds on, resumes the row. Then the Mac
    /// comes back. Returns the desk and the moment of the Mac's stop.
    async fn clocks_disagree(skew: f64) -> (Desk, Timestamp) {
        let desk = Desk::new(|fake| {
            insert_running(fake, &website_development(), "Checkout", -60.0);
        })
        .await;
        let stop_at = at(30.0);
        desk.mac.link.cut();
        desk.tick(&desk.mac, stop_at);
        desk.mac.tracker.stop_running().await;

        let hostess_time = |seconds: f64| crate::models::offset_by(stop_at, skew + seconds);
        desk.hostess.set(hostess_time(20.0));
        desk.server_clock.set(hostess_time(20.0));
        desk.hostess.tracker.stop_running().await;
        desk.hostess.set(hostess_time(25.0));
        desk.server_clock.set(hostess_time(25.0));
        desk.hostess
            .tracker
            .resume(&row(&desk.hostess, "Checkout"))
            .await;

        desk.tick(&desk.mac, at(60.0));
        desk.mac.link.mend();
        desk.mac.tracker.sync().await;
        (desk, stop_at)
    }

    /// The run began at nine on both machines. The Mac answers an absence from
    /// half past nine to ten with Trim and continue: the run ends at half past,
    /// and a new one starts at ten. Hostess, offline, had stopped the original
    /// run at eleven. Back online, its stop finds the run ended by the trim, and
    /// ends the run that replaced it, at eleven.
    #[tokio::test]
    async fn a_stop_made_offline_ends_the_run_that_a_trim_started() {
        let desk = Desk::new(|fake| {
            insert_running(fake, &website_development(), "Checkout", 0.0);
        })
        .await;
        desk.hostess.link.cut();

        desk.tick(&desk.mac, at(75.0));
        let running = desk.mac.tracker.state().running_entry().cloned().unwrap();
        let absence = Absence {
            began: at(30.0),
            ended: at(60.0),
        };
        desk.mac
            .tracker
            .resolve(&absence, &running, &AbsenceResolution::TrimAndContinue)
            .await;
        assert_eq!(spans(&desk.fake), [(0.0, Some(30.0)), (60.0, None)]);

        // Hostess still believes the run goes on since nine, and the user stops it
        // at eleven.
        desk.hostess.set(at(120.0));
        desk.hostess.tracker.stop_running().await;
        desk.tick(&desk.hostess, at(130.0));
        desk.hostess.link.mend();
        desk.hostess.tracker.sync().await;

        assert_eq!(spans(&desk.fake), [(0.0, Some(30.0)), (60.0, Some(120.0))]);
        assert!(desk.fake.running().is_empty());
        for machine in [&desk.mac, &desk.hostess] {
            machine.tracker.sync().await;
            let state = machine.tracker.state();
            assert!(state.running_entry().is_none());
            assert_eq!(state.entries.len(), 1);
            assert!(!state.entries[0].overlaps);
        }
    }

    /// The server saved the create and the reply was lost. However many times the
    /// Mac syncs afterwards, the server answers a repeat of the create with the
    /// entry it made, and never makes a second.
    #[tokio::test]
    async fn a_create_whose_reply_was_lost_makes_one_entry() {
        let desk = Desk::new(|_| {}).await;
        desk.fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);

        desk.mac
            .tracker
            .start(&website_development(), Some("Checkout"))
            .await;
        assert_eq!(desk.fake.timesheets().len(), 1);
        assert_eq!(desk.mac.tracker.state().pending_count, 1);
        desk.mac.tracker.sync().await;
        desk.mac.tracker.sync().await;
        desk.hostess.tracker.sync().await;

        assert_eq!(desk.fake.timesheets().len(), 1);
        // The create went out twice with one id, and made one entry.
        let sent = desk.fake.creates();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body["id"], sent[1].body["id"]);
        for machine in [&desk.mac, &desk.hostess] {
            let state = machine.tracker.state();
            assert_eq!(state.pending_count, 0);
            assert_eq!(state.entries.len(), 1);
            assert!(state.entries[0].is_running);
            assert_eq!(state.entries[0].runs.len(), 1);
        }
        assert_eq!(
            desk.mac.tracker.state().entries[0].id,
            desk.hostess.tracker.state().entries[0].id
        );
    }

    /// Timers that the user starts on the second machine are shown on the first at
    /// its next sync, as the one running timer.
    #[tokio::test]
    async fn a_timer_started_on_one_machine_shows_on_the_other() {
        let desk = Desk::new(|_| {}).await;

        desk.tick(&desk.hostess, at(10.0));
        desk.hostess
            .tracker
            .start(&website_design(), Some("Mockups"))
            .await;
        desk.tick(&desk.mac, at(11.0));
        desk.mac.tracker.sync().await;

        let running = desk.mac.tracker.state().running_entry().cloned().unwrap();
        assert_eq!(running.notes.as_deref(), Some("Mockups"));
        assert_eq!(running.timer_started_at, Some(at(10.0)));
        assert!(!running.is_pending);
    }

    /// The app holds a row of two runs. Another machine then moves the first run
    /// to a different row, which the app syncs. Deleting the app's old copy of the
    /// row deletes the run that stayed, and nothing of the row the other run
    /// joined.
    #[tokio::test]
    async fn deleting_a_stale_row_leaves_the_runs_that_moved_away() {
        let (fake, _) = server();
        let moved = insert_noted(&fake, &website_development(), "Checkout", -180.0, -150.0);
        let stayed = insert_noted(&fake, &website_development(), "Checkout", -120.0, -90.0);
        let other = insert_noted(&fake, &website_development(), "Review", -60.0, -30.0);
        let mac = machine(&fake).await;
        let stale = row(&mac, "Checkout");
        assert_eq!(stale.runs.len(), 2);
        fake.edit(moved, |entry| entry.description = "Review".to_string());
        mac.tracker.sync().await;

        mac.tracker.delete(&stale).await;

        assert!(fake.timesheet(stayed).is_none());
        assert!(fake.timesheet(moved).is_some());
        assert!(fake.timesheet(other).is_some());
        assert_eq!(row(&mac, "Review").runs.len(), 2);
    }

    /// Another machine renamed the running timer's note, and the app synced that
    /// but still draws the old copy of the row. Stopping from the old copy stops
    /// the timer the user saw running.
    #[tokio::test]
    async fn stopping_from_a_stale_copy_still_stops_the_timer() {
        let (fake, _) = server();
        let id = insert_running(&fake, &website_development(), "Checkout", -30.0);
        let mac = machine(&fake).await;
        let stale = row(&mac, "Checkout");
        assert!(stale.is_running);
        fake.edit(id, |entry| entry.description = "Renamed".to_string());
        mac.tracker.sync().await;

        mac.tracker.stop(&stale).await;

        assert_eq!(fake.timesheet(id).unwrap().end, Some(at(0.0)));
        assert!(fake.running().is_empty());
        assert!(mac.tracker.state().running_entry().is_none());
    }
}

// MARK: Rows, days and what is shown

mod rows_on_screen {
    use super::*;

    /// An app holds a row by the id of its oldest run. If that run is invoiced
    /// meanwhile, the row it names is now the locked one, but the user means the
    /// rest of what they were looking at, which isn't invoiced: the action goes
    /// to those runs.
    #[tokio::test]
    async fn a_row_whose_oldest_run_was_invoiced_since_means_the_rest() {
        let (fake, _) = server();
        let first = insert_noted(&fake, &website_development(), "Checkout", -120.0, -90.0);
        let second = insert_noted(&fake, &website_development(), "Checkout", -60.0, -30.0);
        let mac = machine(&fake).await;
        let held = row(&mac, "Checkout");
        assert_eq!(held.runs.len(), 2);
        assert!(!held.is_locked);
        // Invoiced on the web after this machine looked, and seen at the next sync.
        fake.edit(first, |entry| entry.exported = true);
        mac.tracker.sync().await;
        assert_eq!(mac.tracker.state().entries.len(), 2);
        fake.forget_calls();

        mac.tracker.update_notes(&held, "Renamed").await;

        assert_eq!(fake.timesheet(second).unwrap().description, "Renamed");
        assert_eq!(fake.timesheet(first).unwrap().description, "Checkout");
        assert!(writes(&fake, Method::Patch, &format!("timesheets/{first}")).is_empty());
    }

    /// An id that was always in an invoiced row names that row, and the action is
    /// refused there, not carried to an open row with the same note.
    #[tokio::test]
    async fn a_locked_row_stays_locked_whatever_else_shares_its_note() {
        let (fake, _) = server();
        let billed = insert_noted(&fake, &website_development(), "Checkout", -120.0, -90.0);
        fake.edit(billed, |entry| entry.exported = true);
        let open = insert_noted(&fake, &website_development(), "Checkout", -60.0, -30.0);
        let mac = machine(&fake).await;
        let locked = mac
            .tracker
            .state()
            .entries
            .into_iter()
            .find(|row| row.is_locked)
            .unwrap();
        fake.forget_calls();

        mac.tracker.update_notes(&locked, "Renamed").await;
        mac.tracker.delete(&locked).await;

        assert!(changes_as_requests(&fake).is_empty());
        assert_eq!(fake.timesheet(open).unwrap().description, "Checkout");
    }

    /// A run that began in the evening and ran into the morning is listed under
    /// the day it began, and makes no row today, but an entry of this morning that
    /// overlaps it is marked.
    #[tokio::test]
    async fn a_run_from_the_evening_before_marks_an_overlap_this_morning() {
        let (fake, _) = server();
        // 22:00 yesterday until half past nine today.
        let late = insert(&fake, &website_design(), -11.0 * 60.0, 30.0);
        // Eight until nine today, inside it.
        insert(&fake, &website_development(), -60.0, 0.0);
        let mac = machine_at(&fake, 60.0).await;

        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task.id, DEVELOPMENT);
        assert!(rows[0].overlaps);
        assert!(!rows[0].runs.contains(&EntryId::Server(late)));
    }

    #[tokio::test]
    async fn overlapping_timer_entries_are_marked_in_the_day_view() {
        let (fake, _) = server();
        insert(&fake, &website_development(), -120.0, -60.0);
        insert(&fake, &website_design(), -90.0, -30.0);
        insert(&fake, &support_meetings(), -20.0, -10.0);
        let mac = machine(&fake).await;

        let rows = mac.tracker.state().entries;
        let marked: Vec<i64> = rows
            .iter()
            .filter(|row| row.overlaps)
            .map(|row| row.task.id)
            .collect();
        assert_eq!(marked.len(), 2);
        assert!(marked.contains(&DEVELOPMENT) && marked.contains(&fixture::DESIGN));
    }

    /// A timer left running for a day is marked on its own, so an overlap with
    /// something further back is still seen.
    #[tokio::test]
    async fn a_timer_left_running_over_a_day_is_marked() {
        let (fake, _) = server();
        insert_running(&fake, &website_development(), "", -26.0 * 60.0);
        let mac = machine(&fake).await;

        let rows = mac.tracker.state().entries;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].ran_over_a_day);
    }

    /// An edit to a timer that is still unsent changes the create waiting in the
    /// queue's place, since the server has no entry to change yet.
    #[tokio::test]
    async fn a_note_edited_before_the_create_lands_reaches_the_entry() {
        let (fake, _) = server();
        let mac = machine(&fake).await;
        mac.link.cut();
        mac.tracker
            .start(&website_development(), Some("draft"))
            .await;
        mac.tracker.update_notes(&row(&mac, "draft"), "final").await;

        mac.link.mend();
        mac.tracker.sync().await;

        let saved = fake.timesheets();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].description, "final");
        assert!(saved[0].is_running());
        assert_eq!(mac.tracker.state().pending_count, 0);
    }

    /// The tracker rolls over at midnight in the user's zone, but a timer that was
    /// running stays in the list so there is still something to stop.
    #[tokio::test]
    async fn a_running_timer_stays_on_the_list_after_midnight() {
        let (fake, server_clock) = server();
        // Running since half past ten at night.
        insert_running(&fake, &website_development(), "", 13.0 * 60.0 + 30.0);
        let mac = machine_at(&fake, 14.0 * 60.0).await;
        assert_eq!(mac.tracker.state().entries.len(), 1);

        // Half past midnight.
        server_clock.set(at(15.0 * 60.0 + 30.0));
        mac.set(at(15.0 * 60.0 + 30.0));
        mac.tracker.sync().await;

        let state = mac.tracker.state();
        assert_eq!(state.day, today().adding_days(1));
        assert_eq!(state.entries.len(), 1);
        assert!(state.entries[0].is_running);
        assert_eq!(state.entries[0].spent_date, today());
    }

    /// Across midnight a trim is now right: the run ends where the user left, and
    /// the new run lands on the day it starts.
    #[tokio::test]
    async fn an_absence_across_midnight_continues_on_the_new_day() {
        let (fake, _) = server();
        // Since 22:00 yesterday, with nobody at the machine from 23:00 until 07:00.
        let id = insert_running(&fake, &website_development(), "", -11.0 * 60.0);
        let mac = machine(&fake).await;
        let running = mac.tracker.state().running_entry().cloned().unwrap();
        assert_eq!(running.spent_date, today().adding_days(-1));
        let absence = Absence {
            began: at(-10.0 * 60.0),
            ended: at(-2.0 * 60.0),
        };

        mac.tracker
            .resolve(&absence, &running, &AbsenceResolution::TrimAndContinue)
            .await;

        assert_eq!(fake.timesheet(id).unwrap().end, Some(at(-10.0 * 60.0)));
        let running = fake.running();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].begin, at(-2.0 * 60.0));
        let row = mac.tracker.state().running_entry().cloned().unwrap();
        assert_eq!(row.spent_date, today());
    }
}
