//! A Kimai server with a small account on it, and machines that use it.
//!
//! The server is a [`FakeKimai`]. Each [`Machine`] is one copy of Sheaves: a
//! tracker with its own clock, its own files, and its own connection to the
//! server, which a test can cut. Two machines on one server act out what happens
//! between the Mac and Hostess.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::calendar_date::CalendarDate;
use crate::clock::{Clock, ManualClock};
use crate::credentials::{Login, MemoryCredentialStore};
use crate::fake_kimai::{
    FAKE_TOKEN, FakeActivity, FakeCustomer, FakeKimai, FakeProject, FakeTimesheet,
};
use crate::kimai::{Credentials, KimaiClient, ServerError};
use crate::models::{Reference, offset_by};
use crate::queue::MutationQueue;
use crate::snapshot::SnapshotStore;
use crate::tracked_entry::TimerTarget;
use crate::tracker::TimeTracker;
use crate::transport::{Request, Response, Transport};

pub const SERVER: &str = "https://kimai.test";
pub const ZONE: &str = "America/Los_Angeles";

pub fn zone() -> TimeZone {
    TimeZone::get(ZONE).unwrap()
}

/// 09:00 on Tuesday 15 December 2026, in Los Angeles.
pub fn nine() -> Timestamp {
    "2026-12-15T17:00:00Z".parse().unwrap()
}

/// `minutes` after nine.
pub fn at(minutes: f64) -> Timestamp {
    offset_by(nine(), minutes * 60.0)
}

pub fn today() -> CalendarDate {
    CalendarDate::new(2026, 12, 15)
}

pub fn credentials() -> Credentials {
    Credentials::new(SERVER, FAKE_TOKEN)
}

pub fn clock(now: Timestamp) -> Arc<ManualClock> {
    Arc::new(ManualClock::new(now, zone()))
}

pub const WEBSITE: i64 = 1;
pub const SUPPORT: i64 = 2;
/// A project with nothing on it that a timer may start on.
pub const ARCHIVE: i64 = 3;
pub const DEVELOPMENT: i64 = 10;
pub const DESIGN: i64 = 11;
pub const MEETINGS: i64 = 20;

/// The account: customer "Acme" with projects Website (activities Development and
/// Design, a 100-hour budget) and Support (global activity Meetings, a monthly
/// budget of $1,000 at $100 an hour), and a hidden project Archive.
pub fn server(server_clock: Arc<ManualClock>) -> Arc<FakeKimai> {
    let fake = FakeKimai::new(server_clock);
    fake.add_customer(FakeCustomer {
        id: 1,
        name: "Acme".to_string(),
        currency: "USD".to_string(),
        visible: true,
    });
    for (id, name, visible, global, budget, time_budget, monthly) in [
        (WEBSITE, "Website", true, false, 0.0, 360_000, false),
        (SUPPORT, "Support", true, true, 1000.0, 0, true),
        (ARCHIVE, "Archive", false, true, 0.0, 0, false),
    ] {
        fake.add_project(FakeProject {
            id,
            name: name.to_string(),
            customer: 1,
            visible,
            global_activities: global,
            budget,
            time_budget,
            budget_type: monthly.then(|| "month".to_string()),
            hourly_rate: 100.0,
        });
    }
    for (id, name, project) in [
        (DEVELOPMENT, "Development", Some(WEBSITE)),
        (DESIGN, "Design", Some(WEBSITE)),
        (MEETINGS, "Meetings", None),
    ] {
        fake.add_activity(FakeActivity {
            id,
            name: name.to_string(),
            project,
            visible: true,
        });
    }
    fake
}

pub fn website_development() -> TimerTarget {
    TimerTarget {
        project: Reference::new(WEBSITE, "Website"),
        task: Reference::new(DEVELOPMENT, "Development"),
        client: Some(Reference::new(1, "Acme")),
    }
}

pub fn website_design() -> TimerTarget {
    TimerTarget {
        project: Reference::new(WEBSITE, "Website"),
        task: Reference::new(DESIGN, "Design"),
        client: Some(Reference::new(1, "Acme")),
    }
}

pub fn support_meetings() -> TimerTarget {
    TimerTarget {
        project: Reference::new(SUPPORT, "Support"),
        task: Reference::new(MEETINGS, "Meetings"),
        client: Some(Reference::new(1, "Acme")),
    }
}

/// An entry of the fake server's user on `target`, from `begin` to `end`, for
/// [`FakeKimai::insert`].
pub fn timesheet(
    fake: &FakeKimai,
    target: &TimerTarget,
    notes: &str,
    begin: Timestamp,
    end: Option<Timestamp>,
) -> FakeTimesheet {
    FakeTimesheet {
        id: 0,
        user: fake.user_id(),
        project: target.project.id,
        activity: target.task.id,
        begin,
        end,
        description: notes.to_string(),
        exported: false,
        billable: true,
        tags: Vec::new(),
        meta: Default::default(),
    }
}

/// One machine's connection to the server, which a test can cut.
pub struct Link {
    server: Arc<dyn Transport>,
    cut: AtomicBool,
}

impl Link {
    pub fn new(server: Arc<dyn Transport>) -> Arc<Self> {
        Arc::new(Self {
            server,
            cut: AtomicBool::new(false),
        })
    }

    pub fn cut(&self) {
        self.cut.store(true, Ordering::SeqCst);
    }

    pub fn mend(&self) {
        self.cut.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl Transport for Link {
    async fn send(&self, request: Request) -> Result<Response, ServerError> {
        if self.cut.load(Ordering::SeqCst) {
            return Err(ServerError::Network {
                reason: "The Internet connection appears to be offline.".to_string(),
            });
        }
        self.server.send(request).await
    }
}

/// One copy of Sheaves, signed in to the server.
pub struct Machine {
    pub tracker: TimeTracker,
    pub clock: Arc<ManualClock>,
    pub link: Arc<Link>,
    pub credentials: Arc<MemoryCredentialStore>,
    pub directory: tempfile::TempDir,
}

impl Machine {
    /// A machine signed in as the fake server's user, its clock at `now`.
    pub fn new(server: Arc<dyn Transport>, now: Timestamp) -> Self {
        let directory = tempfile::tempdir().unwrap();
        Self::in_directory(server, now, directory, Some(2))
    }

    /// A machine using the files in `directory`, as a relaunch would. `user_id`
    /// is the user the stored login names.
    pub fn in_directory(
        server: Arc<dyn Transport>,
        now: Timestamp,
        directory: tempfile::TempDir,
        user_id: Option<i64>,
    ) -> Self {
        let clock = clock(now);
        let link = Link::new(server);
        let credentials = Arc::new(MemoryCredentialStore::new(Some(Login {
            credentials: credentials(),
            user_id,
        })));
        let as_clock: Arc<dyn Clock> = clock.clone();
        let tracker = TimeTracker::new(
            KimaiClient::new(Some(self::credentials()), link.clone(), 0.0),
            credentials.clone(),
            SnapshotStore::new(directory.path().join("cache.json")),
            MutationQueue::open(directory.path().join("queue.json"), as_clock.clone()),
            as_clock,
        );
        Self {
            tracker,
            clock,
            link,
            credentials,
            directory,
        }
    }

    /// Reads the stored login and syncs, as a launch does.
    pub async fn launch(&self) {
        self.tracker.bootstrap().await;
    }

    /// The queue file, opened afresh, to see what was left unsent.
    pub fn queue(&self) -> MutationQueue {
        MutationQueue::open(
            self.directory.path().join("queue.json"),
            self.clock.clone() as Arc<dyn Clock>,
        )
    }

    /// Moves this machine's clock to `now`.
    pub fn set(&self, now: Timestamp) {
        self.clock.set(now);
    }
}
