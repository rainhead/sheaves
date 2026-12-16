//! What the Sheaves plugin's `POST /api/sheaves/changes` must do, written once
//! against a `KimaiClient` and run two ways: always against the in-memory fake,
//! and also against a real Kimai when `SHEAVES_CONTRACT_SERVER` names one (for
//! example `http://127.0.0.1:8020`), so that the fake and the PHP can't drift
//! apart unseen. Run them against a throwaway server before every Kimai upgrade,
//! since the plugin calls Kimai's own classes:
//!
//! ```sh
//! SHEAVES_CONTRACT_SERVER=http://127.0.0.1:8020 \
//! SHEAVES_CONTRACT_TOKEN_FILE=/path/to/token \
//!   cargo test -p sheaves-core --test contract
//! ```
//!
//! `SHEAVES_CONTRACT_TOKEN_FILE` names a file whose first non-empty line is the
//! API token. The token is never printed.
//!
//! Against a real server each scenario makes its own entries on a day in 2001,
//! chosen at random for each run, and deletes every entry on that day when it
//! ends, whether or not it passed. The scenarios run one at a time, because a
//! running create ends any earlier running entry on the same account. The
//! account must have no timer running, or the scenarios about running timers
//! would meet it.

#[allow(dead_code)]
mod support;

use std::sync::Arc;

use jiff::Timestamp;
use jiff::civil::{self, Date};
use jiff::tz::TimeZone;
use tokio::sync::{Mutex, MutexGuard};
use uuid::Uuid;

use sheaves_core::clock::ManualClock;
use sheaves_core::fake_kimai::FakeKimai;
use sheaves_core::kimai::{
    Change, Credentials, KimaiClient, NewTimesheet, Outcome, ServerError, Timesheet,
    TimesheetQuery, TimesheetUpdate, fields,
};
use sheaves_core::transport::{HttpTransport, Method, Request, Transport};

const LOGGED: &str = "logged";
/// The machine id the scenarios send as, and another machine's.
const MACHINE: &str = "mac1";
const OTHER_MACHINE: &str = "hos1";

/// Real servers take one scenario at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::const_new(());

/// A server to run a scenario against, and the quiet day it may use.
struct World {
    label: &'static str,
    client: Arc<KimaiClient>,
    project: i64,
    activity: i64,
    zone: TimeZone,
    day: Date,
    /// Set for the fake, whose insides a scenario may also look at.
    fake: Option<Arc<FakeKimai>>,
    /// Set for a real server: how to delete the day's entries afterwards.
    _sweep: Option<Sweep>,
    // Last, so dropped last: the sweep above runs before the next scenario starts.
    _turn: Option<MutexGuard<'static, ()>>,
}

struct Sweep {
    server: String,
    token: String,
    from: civil::DateTime,
    to: civil::DateTime,
}

/// The day's entries, as the query the client makes takes them.
fn day_query(from: civil::DateTime, to: civil::DateTime) -> TimesheetQuery {
    TimesheetQuery {
        begin: Some(from),
        end: Some(to),
        ..TimesheetQuery::default()
    }
}

impl Drop for Sweep {
    /// Deletes every entry on the scenario's day. It runs on a thread of its own
    /// with its own runtime, because a drop can't wait on the test's runtime, and
    /// it runs while an assertion is unwinding too.
    fn drop(&mut self) {
        let server = self.server.clone();
        let token = self.token.clone();
        let (from, to) = (self.from, self.to);
        let swept = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            runtime.block_on(async {
                let client = KimaiClient::new(
                    Some(Credentials::new(server, token)),
                    Arc::new(HttpTransport::new()),
                    1.0,
                );
                let mut left = Vec::new();
                for entry in client.timesheets(&day_query(from, to)).await? {
                    if client.delete_timesheet(entry.id).await.is_err() {
                        left.push(entry.id);
                    }
                }
                Ok::<_, ServerError>(left)
            })
        })
        .join();
        match swept {
            Ok(Ok(left)) if left.is_empty() => {}
            other => eprintln!("the contract tests left entries on {from}: {other:?}"),
        }
    }
}

/// Entries a scenario made outside the day the sweep clears (a restart begins
/// now). Dropped, it ends the ones still running and then deletes them all, even
/// while an assertion is unwinding. Declare it after the `World`, so it is
/// dropped first, before the next scenario can take the server.
struct Copies {
    server: String,
    token: String,
    ids: Vec<i64>,
}

impl Copies {
    fn of(world: &World) -> Self {
        let sweep = world
            ._sweep
            .as_ref()
            .expect("copies are only made on a real server");
        Self {
            server: sweep.server.clone(),
            token: sweep.token.clone(),
            ids: Vec::new(),
        }
    }

    fn add(&mut self, id: i64) {
        self.ids.push(id);
    }
}

impl Drop for Copies {
    fn drop(&mut self) {
        let (server, token, ids) = (self.server.clone(), self.token.clone(), self.ids.clone());
        let cleaned = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            runtime.block_on(async {
                let client = KimaiClient::new(
                    Some(Credentials::new(server, token)),
                    Arc::new(HttpTransport::new()),
                    1.0,
                );
                let mut left = Vec::new();
                // A running entry is ended before it is deleted.
                if let Ok(running) = client.active_timesheets().await {
                    for entry in running.iter().filter(|entry| ids.contains(&entry.id)) {
                        let end = entry.begin + jiff::SignedDuration::from_secs(1);
                        let _ = client
                            .update_timesheet(
                                entry.id,
                                &TimesheetUpdate {
                                    end: Some(end),
                                    ..TimesheetUpdate::default()
                                },
                            )
                            .await;
                    }
                }
                for id in ids {
                    if client.delete_timesheet(id).await.is_err() {
                        left.push(id);
                    }
                }
                left
            })
        })
        .join();
        match cleaned {
            Ok(left) if left.is_empty() => {}
            other => eprintln!("the contract tests left entries behind: {other:?}"),
        }
    }
}

/// The first non-empty line of the file, which is the token.
fn read_token(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("can't read the token file {path}: {error}"))
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_else(|| panic!("the token file {path} is empty"))
        .to_string()
}

/// A day in 2001, different on every run, that no real entry is on.
fn quiet_day() -> Date {
    let bytes = Uuid::new_v4().into_bytes();
    civil::date(2001, 1 + (bytes[0] % 12) as i8, 1 + (bytes[1] % 28) as i8)
}

impl World {
    /// The worlds to run against: the fake, and a real server if one is named.
    async fn all() -> Vec<World> {
        let mut worlds = vec![Self::fake().await];
        if let Some(world) = Self::real().await {
            worlds.push(world);
        }
        worlds
    }

    async fn fake() -> World {
        let clock = Arc::new(ManualClock::new(
            "2026-12-15T09:00:00-08:00".parse().unwrap(),
            TimeZone::get("America/Los_Angeles").unwrap(),
        ));
        let fake = support::server(clock);
        let transport: Arc<dyn Transport> = fake.clone();
        let client = Arc::new(KimaiClient::new(
            Some(support::credentials()),
            transport,
            0.0,
        ));
        let zone = zone_of(&client).await;
        let target = support::target();
        World {
            label: "the fake",
            client,
            project: target.project.id,
            activity: target.task.id,
            zone,
            day: quiet_day(),
            fake: Some(fake),
            _sweep: None,
            _turn: None,
        }
    }

    async fn real() -> Option<World> {
        let server = std::env::var("SHEAVES_CONTRACT_SERVER").ok()?;
        let token_file = std::env::var("SHEAVES_CONTRACT_TOKEN_FILE")
            .expect("SHEAVES_CONTRACT_TOKEN_FILE names the file holding the API token");
        let token = read_token(&token_file);
        let turn = ONE_AT_A_TIME.lock().await;
        let client = Arc::new(KimaiClient::new(
            Some(Credentials::new(&server, &token)),
            Arc::new(HttpTransport::new()),
            1.0,
        ));
        let zone = zone_of(&client).await;
        let (project, activity) = find_target(&client).await;
        let running = client.active_timesheets().await.unwrap();
        assert!(
            running.is_empty(),
            "stop the timer running on the test account first: the scenarios about \
             running timers would meet it"
        );
        let day = quiet_day();
        let from = day.at(0, 0, 0, 0);
        let to = day.at(23, 59, 59, 0);
        assert!(
            client
                .timesheets(&day_query(from, to))
                .await
                .unwrap()
                .is_empty(),
            "{day} isn't quiet"
        );
        Some(World {
            label: "the real server",
            client,
            project,
            activity,
            zone,
            day,
            fake: None,
            _sweep: Some(Sweep {
                server,
                token,
                from,
                to,
            }),
            _turn: Some(turn),
        })
    }

    /// `hour:minute` on the world's day, in the user's time zone.
    fn at(&self, hour: i8, minute: i8) -> Timestamp {
        self.day
            .at(hour, minute, 0, 0)
            .to_zoned(self.zone.clone())
            .unwrap()
            .timestamp()
    }

    async fn create(
        &self,
        id: Uuid,
        begin: Timestamp,
        end: Option<Timestamp>,
        tags: &[&str],
    ) -> Result<(Timesheet, Outcome), ServerError> {
        self.create_in(self.project, id, begin, end, tags).await
    }

    async fn create_in(
        &self,
        project: i64,
        id: Uuid,
        begin: Timestamp,
        end: Option<Timestamp>,
        tags: &[&str],
    ) -> Result<(Timesheet, Outcome), ServerError> {
        create_in(&self.client, project, self.activity, id, begin, end, tags).await
    }

    /// Starts a timer at `begin` under a fresh id.
    async fn running(&self, begin: Timestamp) -> Timesheet {
        self.create(Uuid::new_v4(), begin, None, &[])
            .await
            .unwrap()
            .0
    }

    /// Sends `change` under `id` as this machine.
    async fn change(
        &self,
        id: Uuid,
        change: &Change<'_>,
    ) -> Result<(Option<Timesheet>, Outcome), ServerError> {
        self.client.apply_change(id, MACHINE, change).await
    }

    /// Stops `entry` at `end`, from the end the caller says it read.
    async fn stop(
        &self,
        id: Uuid,
        entry: i64,
        end: Timestamp,
        end_was: Option<Timestamp>,
    ) -> Result<(Option<Timesheet>, Outcome), ServerError> {
        let change = Change::Stop {
            timesheet: entry,
            end,
            end_was,
        };
        self.change(id, &change).await
    }

    async fn read(&self, id: i64) -> Timesheet {
        self.client.timesheet(id).await.unwrap()
    }

    /// Every entry on the day.
    async fn entries(&self) -> Vec<Timesheet> {
        let query = day_query(self.day.at(0, 0, 0, 0), self.day.at(23, 59, 59, 0));
        self.client.timesheets(&query).await.unwrap()
    }
}

async fn create_in(
    client: &KimaiClient,
    project: i64,
    activity: i64,
    id: Uuid,
    begin: Timestamp,
    end: Option<Timestamp>,
    tags: &[&str],
) -> Result<(Timesheet, Outcome), ServerError> {
    client
        .create_once(
            id,
            MACHINE,
            &NewTimesheet {
                project,
                activity,
                begin,
                end,
                description: None,
                create_id: None,
                tags,
            },
        )
        .await
}

async fn zone_of(client: &KimaiClient) -> TimeZone {
    let user = client.current_user().await.unwrap();
    TimeZone::get(&user.timezone).unwrap_or_else(|_| panic!("a zone: {:?}", user.timezone))
}

/// A project the user can start a timer on, and an activity that goes with it,
/// found on the server rather than assumed.
async fn find_target(client: &KimaiClient) -> (i64, i64) {
    let customers = client.customers().await.unwrap();
    let activities = client.activities().await.unwrap();
    for project in client.projects().await.unwrap() {
        let customer_visible = customers
            .iter()
            .any(|customer| customer.id == project.customer && customer.visible);
        if !project.visible || !customer_visible {
            continue;
        }
        let activity = activities.iter().find(|activity| {
            activity.visible
                && (activity.project == Some(project.id)
                    || (activity.project.is_none() && project.global_activities))
        });
        if let Some(activity) = activity {
            return (project.id, activity.id);
        }
    }
    panic!("the test account has no project with an activity to start a timer on");
}

/// Runs `scenario` against each world, saying which one it is on if it fails.
macro_rules! contract {
    ($name:ident) => {
        #[tokio::test]
        async fn $name() {
            for world in World::all().await {
                eprintln!("{} on {}", stringify!($name), world.label);
                scenarios::$name(&world).await;
            }
        }
    };
}

contract!(a_create_makes_the_entry);
contract!(the_same_id_twice_makes_one_entry);
contract!(a_running_create_ends_an_earlier_running_entry_and_clears_its_presence);
contract!(a_create_overtaken_by_a_later_running_entry_is_saved_ended_there);
contract!(a_running_entry_begun_the_same_second_is_ended);
contract!(a_finished_create_ends_no_running_entry);
contract!(the_logged_tag_is_on_the_entry);
contract!(a_refusal_makes_nothing_and_is_refused_again);
contract!(a_stop_ends_the_entry_records_who_and_clears_presence);
contract!(a_repeated_stop_changes_nothing_more);
contract!(a_stop_of_an_entry_ended_meanwhile_conflicts);
contract!(an_update_applies_once);
contract!(a_delete_sent_twice_is_done_once);
contract!(an_invoiced_entry_refuses_every_change);
contract!(a_refused_update_leaves_no_id_behind);
contract!(a_create_whose_entry_was_deleted_makes_a_new_one_when_sent_again);

/// A request to Kimai's own API as a real server's account, for the calls the
/// client has no method for.
async fn kimai_patch(world: &World, path: &str, body: &str) -> serde_json::Value {
    let sweep = world
        ._sweep
        .as_ref()
        .expect("only a real server is asked this");
    let url = format!("{}/api/{path}", sweep.server.trim_end_matches('/'));
    let response = HttpTransport::new()
        .send(Request {
            method: Method::Patch,
            url: url.parse().unwrap(),
            headers: vec![
                (
                    "Authorization".to_string(),
                    format!("Bearer {}", sweep.token),
                ),
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Accept".to_string(), "application/json".to_string()),
            ],
            body: Some(body.as_bytes().to_vec()),
        })
        .await
        .unwrap_or_else(|error| panic!("{path}: {error}"));
    assert_eq!(response.status, 200, "{path}");
    serde_json::from_slice(&response.body).expect("Kimai answers with JSON")
}

/// Kimai's restart and duplicate copy every custom field of the entry. The copy
/// is a different entry that no change of Sheaves' made, so it must carry none of
/// the fields that name changes and ends: otherwise a create id on the copy would
/// make a later create with that id find the copy and not make its own entry.
/// Only a real server has the plugin's subscriber that clears them.
#[tokio::test]
async fn a_restarted_or_duplicated_entry_carries_none_of_sheaves_fields() {
    let Some(world) = World::real().await else {
        eprintln!("no SHEAVES_CONTRACT_SERVER: skipped");
        return;
    };
    let (source, _) = world
        .create(Uuid::new_v4(), world.at(9, 0), Some(world.at(10, 0)), &[])
        .await
        .unwrap();
    world
        .change(
            Uuid::new_v4(),
            &Change::Update {
                timesheet: source.id,
                update: TimesheetUpdate {
                    description: Some("Source"),
                    ..TimesheetUpdate::default()
                },
            },
        )
        .await
        .unwrap();
    world
        .client
        .set_meta(source.id, fields::PRESENCE, "the mac")
        .await
        .unwrap();
    let source = world.read(source.id).await;
    let names = [
        fields::CREATE_ID,
        fields::CHANGES,
        fields::END,
        fields::PRESENCE,
    ];
    // Without all four on the source the check below would prove nothing.
    for name in names {
        assert!(source.meta(name).is_some(), "the source has no {name}");
    }

    // The copies are registered with the cleanup as soon as their ids are known,
    // before any request that can fail. It is declared after `world`, so it runs
    // first, while the real server is still ours.
    let mut copies = Copies::of(&world);
    let restarted = kimai_patch(
        &world,
        &format!("timesheets/{}/restart", source.id),
        r#"{"copy":"all"}"#,
    )
    .await["id"]
        .as_i64()
        .expect("the restart's id");
    copies.add(restarted);
    let duplicated = kimai_patch(&world, &format!("timesheets/{}/duplicate", source.id), "{}")
        .await["id"]
        .as_i64()
        .expect("the duplicate's id");
    copies.add(duplicated);

    let restarted_entry = world.read(restarted).await;
    let duplicated_entry = world.read(duplicated).await;

    for (what, entry) in [
        ("restart", restarted_entry),
        ("duplicate", duplicated_entry),
    ] {
        for name in names {
            assert_eq!(entry.meta(name), None, "the {what} carries {name}");
        }
    }
}

/// Only a real server has the lock the plugin takes on the user's row, so only a
/// real server can show that it holds.
#[tokio::test]
async fn the_same_create_sent_five_times_at_once_makes_one_entry() {
    let Some(world) = World::real().await else {
        eprintln!("no SHEAVES_CONTRACT_SERVER: skipped");
        return;
    };
    let id = Uuid::new_v4();
    let begin = world.at(9, 0);
    let attempts: Vec<_> = (0..5)
        .map(|_| {
            let client = world.client.clone();
            let (project, activity) = (world.project, world.activity);
            tokio::spawn(async move {
                create_in(&client, project, activity, id, begin, None, &[]).await
            })
        })
        .collect();
    let mut answers = Vec::new();
    for attempt in attempts {
        answers.push(attempt.await.unwrap());
    }

    let entries = world.entries().await;
    let answers: Vec<(Timesheet, Outcome)> = answers
        .into_iter()
        .map(|answer| answer.expect("every copy gets an answer"))
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(answers.iter().all(|(entry, _)| entry.id == entries[0].id));
    assert_eq!(
        answers
            .iter()
            .filter(|(_, applied)| *applied == Outcome::Now)
            .count(),
        1
    );
}

mod scenarios {
    use super::*;

    /// A plain create: the entry is as asked, and the server says it made it.
    pub async fn a_create_makes_the_entry(world: &World) {
        let id = Uuid::new_v4();
        let (entry, applied) = world
            .create(id, world.at(9, 0), Some(world.at(10, 0)), &[])
            .await
            .unwrap();

        assert_eq!(applied, Outcome::Now);
        assert_eq!(entry.begin, world.at(9, 0));
        assert_eq!(entry.end, Some(world.at(10, 0)));
        assert_eq!(entry.project.id, world.project);
        assert_eq!(entry.activity.id, world.activity);
        assert_eq!(world.entries().await.len(), 1);
    }

    /// Sheaves sent a create and never saw the answer, so it sent the same create
    /// again, perhaps with other times. The server makes one entry, and says the
    /// second time that the entry was made before.
    pub async fn the_same_id_twice_makes_one_entry(world: &World) {
        let id = Uuid::new_v4();

        let (first, first_applied) = world
            .create(id, world.at(9, 0), Some(world.at(10, 0)), &[])
            .await
            .unwrap();
        let (second, second_applied) = world
            .create(id, world.at(11, 0), Some(world.at(12, 0)), &[])
            .await
            .unwrap();

        assert_eq!(first_applied, Outcome::Now);
        assert_eq!(second_applied, Outcome::Before);
        assert_eq!(first.id, second.id);
        assert_eq!(second.begin, world.at(9, 0));
        assert_eq!(second.end, Some(world.at(10, 0)));
        assert_eq!(world.entries().await.len(), 1);
    }

    /// The user switched from one timer to another. The old timer ends where the
    /// new one begins, and it stops being the entry that other machines see as
    /// present.
    pub async fn a_running_create_ends_an_earlier_running_entry_and_clears_its_presence(
        world: &World,
    ) {
        let earlier = world.running(world.at(9, 0)).await;
        world
            .client
            .set_meta(earlier.id, fields::PRESENCE, "the mac")
            .await
            .unwrap();
        assert_eq!(
            world.read(earlier.id).await.meta(fields::PRESENCE),
            Some("the mac")
        );

        let created = world.running(world.at(10, 0)).await;

        let ended = world.read(earlier.id).await;
        assert_eq!(ended.end, Some(world.at(10, 0)));
        assert_eq!(ended.meta(fields::PRESENCE), None);
        assert!(created.end.is_none());
        assert_eq!(world.client.active_timesheets().await.unwrap().len(), 1);
    }

    /// Another machine started a timer after this one began. The later start
    /// wins: this create is saved already ended where that one begins, and the
    /// later timer keeps running.
    pub async fn a_create_overtaken_by_a_later_running_entry_is_saved_ended_there(world: &World) {
        let later = world.running(world.at(11, 0)).await;

        let created = world.running(world.at(9, 0)).await;

        assert_eq!(created.end, Some(world.at(11, 0)));
        assert!(world.read(later.id).await.end.is_none());
    }

    /// Two timers begun in the same second: the one already running is taken to
    /// be the earlier, and ends where the new one begins.
    pub async fn a_running_entry_begun_the_same_second_is_ended(world: &World) {
        let same = world.running(world.at(9, 0)).await;

        let created = world.running(world.at(9, 0)).await;

        assert_eq!(world.read(same.id).await.end, Some(world.at(9, 0)));
        assert!(created.end.is_none());
        assert!(world.read(created.id).await.end.is_none());
    }

    /// Time logged after the fact, with an end, does not touch the timer that is
    /// running.
    pub async fn a_finished_create_ends_no_running_entry(world: &World) {
        let running = world.running(world.at(9, 0)).await;

        world
            .create(Uuid::new_v4(), world.at(10, 0), Some(world.at(10, 30)), &[])
            .await
            .unwrap();

        assert!(world.read(running.id).await.end.is_none());
    }

    /// Logged time carries the `logged` tag, which Kimai's own API will not
    /// create. The server makes it if it is missing, in the same request, so the
    /// time is not saved untagged.
    pub async fn the_logged_tag_is_on_the_entry(world: &World) {
        let (entry, _) = world
            .create(
                Uuid::new_v4(),
                world.at(9, 0),
                Some(world.at(10, 0)),
                &[LOGGED],
            )
            .await
            .unwrap();

        assert_eq!(entry.tags, [LOGGED]);
        assert_eq!(world.read(entry.id).await.tags, [LOGGED]);
        if let Some(fake) = &world.fake {
            assert!(fake.tags().iter().any(|tag| tag == LOGGED));
        }
    }

    /// A create for a project that does not exist is refused. It makes no entry
    /// and ends no running timer, and sent again it is refused again, since the
    /// refusal left no id behind.
    pub async fn a_refusal_makes_nothing_and_is_refused_again(world: &World) {
        let running = world.running(world.at(9, 0)).await;
        let id = Uuid::new_v4();
        let unknown = 987_654_321;

        let first = world
            .create_in(unknown, id, world.at(10, 0), None, &[LOGGED])
            .await;
        let second = world
            .create_in(unknown, id, world.at(10, 0), None, &[LOGGED])
            .await;

        assert!(
            matches!(first, Err(ServerError::Rejected { .. })),
            "{first:?}"
        );
        assert!(
            matches!(second, Err(ServerError::Rejected { .. })),
            "{second:?}"
        );
        let entries = world.entries().await;
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert!(world.read(running.id).await.end.is_none());
        // The same id, sent properly, still makes its entry: nothing was recorded.
        let (made, applied) = world
            .create(id, world.at(10, 0), Some(world.at(11, 0)), &[])
            .await
            .unwrap();
        assert_eq!(applied, Outcome::Now);
        assert_eq!(made.begin, world.at(10, 0));
    }

    /// A stop ends the running entry. The server records which machine set the
    /// end, and the entry no longer carries what the machines shared while it ran.
    pub async fn a_stop_ends_the_entry_records_who_and_clears_presence(world: &World) {
        let running = world.running(world.at(9, 0)).await;
        world
            .client
            .set_meta(running.id, fields::PRESENCE, "the mac")
            .await
            .unwrap();

        let (entry, outcome) = world
            .stop(Uuid::new_v4(), running.id, world.at(10, 0), None)
            .await
            .unwrap();

        let entry = entry.unwrap();
        assert_eq!(outcome, Outcome::Now);
        assert_eq!(entry.end, Some(world.at(10, 0)));
        let read = world.read(running.id).await;
        assert_eq!(read.end, Some(world.at(10, 0)));
        assert_eq!(read.meta(fields::PRESENCE), None);
        assert_eq!(
            read.sheaves_end(),
            Some((MACHINE.to_string(), world.at(10, 0)))
        );
    }

    /// The reply to a stop was lost, so the same stop is sent again. The entry
    /// ends once, and the second answer says it was applied before.
    pub async fn a_repeated_stop_changes_nothing_more(world: &World) {
        let running = world.running(world.at(9, 0)).await;
        let id = Uuid::new_v4();

        let (_, first) = world
            .stop(id, running.id, world.at(10, 0), None)
            .await
            .unwrap();
        let (entry, second) = world
            .stop(id, running.id, world.at(10, 0), None)
            .await
            .unwrap();

        assert_eq!((first, second), (Outcome::Now, Outcome::Before));
        assert_eq!(entry.unwrap().end, Some(world.at(10, 0)));
    }

    /// A stop decided when the entry was running, sent after another machine
    /// stopped it, is not applied: the answer is a conflict carrying the entry
    /// as it is, and the other machine's end stands. A stop that names the
    /// current end does apply.
    pub async fn a_stop_of_an_entry_ended_meanwhile_conflicts(world: &World) {
        let running = world.running(world.at(9, 0)).await;
        world
            .client
            .apply_change(
                Uuid::new_v4(),
                OTHER_MACHINE,
                &Change::Stop {
                    timesheet: running.id,
                    end: world.at(11, 0),
                    end_was: None,
                },
            )
            .await
            .unwrap();

        let (entry, outcome) = world
            .stop(Uuid::new_v4(), running.id, world.at(10, 0), None)
            .await
            .unwrap();

        assert_eq!(outcome, Outcome::Conflict);
        assert_eq!(entry.unwrap().end, Some(world.at(11, 0)));
        let read = world.read(running.id).await;
        assert_eq!(read.end, Some(world.at(11, 0)));
        assert_eq!(
            read.sheaves_end(),
            Some((OTHER_MACHINE.to_string(), world.at(11, 0)))
        );

        let (entry, outcome) = world
            .stop(
                Uuid::new_v4(),
                running.id,
                world.at(10, 0),
                Some(world.at(11, 0)),
            )
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Now);
        assert_eq!(entry.unwrap().end, Some(world.at(10, 0)));
    }

    /// An update changes what it names. Sent again under the same id after
    /// another client changed the entry, it is not applied again.
    pub async fn an_update_applies_once(world: &World) {
        let (entry, _) = world
            .create(Uuid::new_v4(), world.at(9, 0), Some(world.at(10, 0)), &[])
            .await
            .unwrap();
        let id = Uuid::new_v4();
        let change = Change::Update {
            timesheet: entry.id,
            update: TimesheetUpdate {
                end: Some(world.at(11, 0)),
                description: Some("Done"),
                ..TimesheetUpdate::default()
            },
        };

        let (updated, first) = world.change(id, &change).await.unwrap();
        world
            .client
            .update_timesheet(
                entry.id,
                &TimesheetUpdate {
                    description: Some("Elsewhere"),
                    ..TimesheetUpdate::default()
                },
            )
            .await
            .unwrap();
        let (again, second) = world.change(id, &change).await.unwrap();

        assert_eq!((first, second), (Outcome::Now, Outcome::Before));
        let updated = updated.unwrap();
        assert_eq!(updated.end, Some(world.at(11, 0)));
        assert_eq!(updated.description, "Done");
        assert_eq!(
            world.read(entry.id).await.sheaves_end(),
            Some((MACHINE.to_string(), world.at(11, 0)))
        );
        assert_eq!(again.unwrap().description, "Elsewhere");
    }

    /// A delete removes the entry. Sent again, it finds the entry gone and
    /// answers that it was done before.
    pub async fn a_delete_sent_twice_is_done_once(world: &World) {
        let (entry, _) = world
            .create(Uuid::new_v4(), world.at(9, 0), Some(world.at(10, 0)), &[])
            .await
            .unwrap();
        let change = Change::Delete {
            timesheet: entry.id,
        };

        let (gone, first) = world.change(Uuid::new_v4(), &change).await.unwrap();
        let (_, second) = world.change(Uuid::new_v4(), &change).await.unwrap();

        assert!(gone.is_none());
        assert_eq!((first, second), (Outcome::Now, Outcome::Before));
        assert!(world.entries().await.is_empty());
    }

    /// An invoiced entry may not be stopped, updated or deleted: 403, and
    /// nothing is recorded. Only the fake can invoice an entry from here.
    pub async fn an_invoiced_entry_refuses_every_change(world: &World) {
        let Some(fake) = &world.fake else {
            return;
        };
        let running = world.running(world.at(9, 0)).await;
        fake.edit(running.id, |entry| entry.exported = true);
        let update = Change::Update {
            timesheet: running.id,
            update: TimesheetUpdate {
                description: Some("x"),
                ..TimesheetUpdate::default()
            },
        };

        let stopped = world
            .stop(Uuid::new_v4(), running.id, world.at(10, 0), None)
            .await;
        let updated = world.change(Uuid::new_v4(), &update).await;
        let deleted = world
            .change(
                Uuid::new_v4(),
                &Change::Delete {
                    timesheet: running.id,
                },
            )
            .await;

        for result in [stopped, updated, deleted] {
            assert_eq!(result.unwrap_err(), ServerError::Forbidden);
        }
        assert!(world.read(running.id).await.end.is_none());
    }

    /// An update Kimai refuses (an end before the begin) is refused again when
    /// sent again, and leaves no id behind: the same id with a valid body then
    /// applies.
    pub async fn a_refused_update_leaves_no_id_behind(world: &World) {
        let (entry, _) = world
            .create(Uuid::new_v4(), world.at(9, 0), Some(world.at(10, 0)), &[])
            .await
            .unwrap();
        let id = Uuid::new_v4();
        let refused = Change::Update {
            timesheet: entry.id,
            update: TimesheetUpdate {
                end: Some(world.at(8, 0)),
                ..TimesheetUpdate::default()
            },
        };
        let valid = Change::Update {
            timesheet: entry.id,
            update: TimesheetUpdate {
                end: Some(world.at(11, 0)),
                ..TimesheetUpdate::default()
            },
        };

        for _ in 0..2 {
            let result = world.change(id, &refused).await;
            assert!(
                matches!(result, Err(ServerError::Rejected { status: 400, .. })),
                "{result:?}"
            );
        }
        let (updated, outcome) = world.change(id, &valid).await.unwrap();

        assert_eq!(outcome, Outcome::Now);
        assert_eq!(updated.unwrap().end, Some(world.at(11, 0)));
        assert_eq!(world.read(entry.id).await.end, Some(world.at(11, 0)));
    }

    /// The accepted gap in the design: a create is remembered by the entry it
    /// made. If the user deleted that entry and the create is sent again, nothing
    /// remembers it, and a new entry is made. (The queue avoids it by sending a
    /// create that was deleted since already ended, and the queued delete then
    /// removes it.)
    pub async fn a_create_whose_entry_was_deleted_makes_a_new_one_when_sent_again(world: &World) {
        let id = Uuid::new_v4();
        let (first, _) = world
            .create(id, world.at(9, 0), Some(world.at(10, 0)), &[])
            .await
            .unwrap();
        world.client.delete_timesheet(first.id).await.unwrap();

        let (second, outcome) = world
            .create(id, world.at(9, 0), Some(world.at(10, 0)), &[])
            .await
            .unwrap();

        assert_eq!(outcome, Outcome::Now);
        assert_ne!(second.id, first.id);
        assert_eq!(world.entries().await.len(), 1);
    }
}
