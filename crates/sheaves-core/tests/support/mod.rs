//! A Kimai server with one small account on it, that several trackers can share,
//! as two machines share the real one.

use std::sync::Arc;

use jiff::Timestamp;

use sheaves_core::clock::Clock;
use sheaves_core::fake_kimai::{
    FAKE_TOKEN, FakeActivity, FakeCustomer, FakeKimai, FakeProject, FakeTimesheet,
};
use sheaves_core::kimai::{Credentials, fields};
use sheaves_core::models::Reference;
use sheaves_core::tracked_entry::TimerTarget;

pub const SERVER: &str = "https://kimai.test";
/// The id of the fake server's only user.
pub const USER_ID: i64 = 2;

const PROJECT: i64 = 101;
const ACTIVITY: i64 = 201;

/// The one project and task the user works on.
pub fn target() -> TimerTarget {
    TimerTarget {
        project: Reference::new(PROJECT, "Online Store"),
        task: Reference::new(ACTIVITY, "Programming"),
        client: Some(Reference::new(1, "123 Industries")),
    }
}

pub fn credentials() -> Credentials {
    Credentials::new(SERVER, FAKE_TOKEN)
}

/// A server with the user's one project and task on it, running on `clock`.
pub fn server(clock: Arc<dyn Clock>) -> Arc<FakeKimai> {
    let fake = FakeKimai::new(clock);
    fake.add_customer(FakeCustomer {
        id: 1,
        name: "123 Industries".to_string(),
        currency: "USD".to_string(),
        visible: true,
    });
    fake.add_project(FakeProject {
        id: PROJECT,
        name: "Online Store".to_string(),
        customer: 1,
        visible: true,
        global_activities: true,
        budget: 0.0,
        time_budget: 0,
        budget_type: None,
        hourly_rate: 100.0,
    });
    fake.add_activity(FakeActivity {
        id: ACTIVITY,
        name: "Programming".to_string(),
        project: None,
        visible: true,
    });
    fake
}

pub fn hours_between(from: Timestamp, to: Timestamp) -> f64 {
    ((to.as_nanosecond() - from.as_nanosecond()) as f64 / 1e9).max(0.0) / 3600.0
}

/// What the server holds, with each machine's part of the presence board.
pub trait Held {
    /// The one entry on the server.
    fn only_entry(&self) -> FakeTimesheet;
    /// The text of the running entry's presence field.
    fn presence(&self) -> Option<String>;
    /// How many times a machine wrote the presence field.
    fn presence_writes(&self) -> usize;
    /// How many times a machine asked for the running entry.
    fn running_reads(&self) -> usize;
}

impl Held for FakeKimai {
    fn only_entry(&self) -> FakeTimesheet {
        let entries = self.timesheets();
        assert_eq!(entries.len(), 1, "{entries:?}");
        entries[0].clone()
    }

    fn presence(&self) -> Option<String> {
        self.only_entry().meta(fields::PRESENCE).map(str::to_string)
    }

    fn presence_writes(&self) -> usize {
        self.writes()
            .iter()
            .filter(|call| call.path.ends_with("/meta"))
            .count()
    }

    fn running_reads(&self) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.path == "timesheets/active")
            .count()
    }
}
