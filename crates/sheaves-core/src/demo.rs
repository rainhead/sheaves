//! A made-up Kimai account, for the documentation images and for a demo instance
//! that can be photographed without touching anyone's timesheet.
//!
//! It is a [`FakeKimai`] filled with entries made relative to now, so it also
//! takes changes: starting and stopping timers works, until the app quits.
//!
//! Deliberately richer than any test fixture: one picture has to carry every state
//! at once, so there is a running row with an earlier run in it, a project with
//! room in its budget, one over its budget, and one that budgets nothing.

use std::sync::Arc;

use crate::calendar_date::CalendarDate;
use crate::clock::{Clock, SystemClock};
use crate::fake_kimai::{
    FAKE_TOKEN, FakeActivity, FakeCustomer, FakeKimai, FakeProject, FakeTimesheet,
};
use crate::kimai::Credentials;
use crate::models::{offset_by, seconds_between};

/// The address the demo account is signed in at. Nothing is ever sent there.
pub const SERVER: &str = "https://demo.invalid";

/// The credentials that open the demo account.
pub fn credentials() -> Credentials {
    Credentials::new(SERVER, FAKE_TOKEN)
}

/// The demo account, as of now, in this machine's time zone.
pub fn server() -> Arc<FakeKimai> {
    server_at(Arc::new(SystemClock))
}

/// The demo account as of `clock`'s now, in its time zone.
fn server_at(clock: Arc<dyn Clock>) -> Arc<FakeKimai> {
    let now = clock.now();
    let zone = clock.time_zone();
    let fake = FakeKimai::new(clock);
    fake.set_time_zone(zone.iana_name().unwrap_or("UTC"));
    let user = fake.user_id();

    for (id, name) in [(1, "123 Industries"), (2, "ABC Corp")] {
        fake.add_customer(FakeCustomer {
            id,
            name: name.to_string(),
            currency: "USD".to_string(),
            visible: true,
        });
    }
    let project = |id, name: &str, customer, budget, budget_type: Option<&str>| FakeProject {
        id,
        name: name.to_string(),
        customer,
        visible: true,
        global_activities: false,
        budget,
        time_budget: 0,
        budget_type: budget_type.map(str::to_string),
        hourly_rate: 100.0,
    };
    // Room in one budget, an overrun in another, and a project that budgets
    // nothing: the three outcomes the panel draws differently.
    fake.add_project(project(101, "Online Store - Phase 1", 1, 5000.0, None));
    fake.add_project(project(102, "Internal Tools", 1, 0.0, None));
    // Budgets for all time, not by the month, and spent last month: today's
    // entries shrink early in the day, and the budgets must come out the same at
    // any hour.
    fake.add_project(project(103, "Marketing Website", 2, 200.0, None));
    let activities: [(i64, &[(i64, &str)]); 3] = [
        (
            101,
            &[
                (201, "Programming"),
                (202, "Design"),
                (203, "Research"),
                (204, "Meetings"),
            ],
        ),
        (102, &[(211, "Programming"), (212, "Design")]),
        (
            103,
            &[(231, "Copywriting"), (232, "SEO"), (233, "Graphic Design")],
        ),
    ];
    for (project, activities) in activities {
        for (id, name) in activities {
            fake.add_activity(FakeActivity {
                id: *id,
                name: name.to_string(),
                project: Some(project),
                visible: true,
            });
        }
    }

    // Today's entries span five and a half hours before now. Early in the day
    // they are squeezed in proportion, so they all still fall on today: the
    // pictures, and the tests drawn from them, need today's rows.
    let midnight = CalendarDate::of(now, &zone).start_of_day(&zone);
    let squeeze = (seconds_between(midnight, now) / (5.5 * 3600.0)).min(1.0);
    // Hours before now that an entry began and ended.
    let entry = |project, activity, from: f64, to: Option<f64>, notes: &str| FakeTimesheet {
        id: 0,
        user,
        project,
        activity,
        begin: offset_by(now, -from * 3600.0 * squeeze),
        end: to.map(|to| offset_by(now, -to * 3600.0 * squeeze)),
        description: notes.to_string(),
        exported: false,
        billable: true,
        tags: Vec::new(),
        meta: Default::default(),
    };
    // Last month's work: on the store, which spends most of its budget, and on
    // the marketing site, which spends all of its budget and more.
    let last_month = offset_by(midnight, -30.0 * 24.0 * 3600.0);
    fake.insert(FakeTimesheet {
        begin: last_month,
        end: Some(offset_by(last_month, 38.93 * 3600.0)),
        ..entry(101, 201, 0.0, Some(0.0), "Product pages")
    });
    let marketing = offset_by(last_month, 2.0 * 24.0 * 3600.0);
    fake.insert(FakeTimesheet {
        begin: marketing,
        end: Some(offset_by(marketing, 2.25 * 3600.0)),
        ..entry(103, 233, 0.0, Some(0.0), "Homepage banner, first round")
    });
    fake.insert(entry(
        103,
        233,
        5.0,
        Some(2.75),
        "Homepage banner and footer, second round of changes after the client's review",
    ));
    fake.insert(entry(101, 201, 2.0, Some(1.0), "Checkout flow"));
    // Half an hour ago, so a running timer renders as a plausible duration.
    fake.insert(entry(101, 201, 0.5, None, "Checkout flow"));
    fake
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::MemoryCredentialStore;
    use crate::kimai::KimaiClient;
    use crate::queue::MutationQueue;
    use crate::snapshot::SnapshotStore;
    use crate::test_support::fixture;
    use crate::tracker::{Connection, TimeTracker};

    /// The images are drawn from whatever this account syncs to, so it has to sync,
    /// and to every state a picture needs, at any hour: just after midnight, when
    /// today's entries are squeezed into half an hour, as well as mid-afternoon.
    #[tokio::test]
    async fn syncs_to_every_state_the_images_show() {
        for local in ["2026-12-15T00:30", "2026-12-15T14:00"] {
            let now = local
                .parse::<jiff::civil::DateTime>()
                .unwrap()
                .to_zoned(fixture::zone())
                .unwrap()
                .timestamp();
            syncs_at(now).await;
        }
    }

    async fn syncs_at(now: jiff::Timestamp) {
        let directory = tempfile::tempdir().unwrap();
        let clock = fixture::clock(now);
        let tracker = TimeTracker::new(
            KimaiClient::new(Some(credentials()), server_at(clock.clone()), 0.0),
            Arc::new(MemoryCredentialStore::default()),
            SnapshotStore::new(directory.path().join("snapshot.json")),
            MutationQueue::open(directory.path().join("queue.json"), clock.clone()),
            clock,
        );

        tracker.sync().await;

        let state = tracker.state();
        assert_eq!(state.connection, Connection::Online);
        assert_eq!(state.entries.len(), 2);
        assert_eq!(
            state.running_entry().and_then(|row| row.notes.as_deref()),
            Some("Checkout flow")
        );
        assert_eq!(state.running_entry().unwrap().runs.len(), 2);
        assert_eq!(state.ordered_projects().len(), 3);
        assert!(state.budgets.values().any(|budget| budget.is_over_budget()));
        assert!(
            state
                .budgets
                .values()
                .any(|budget| !budget.is_over_budget())
        );
    }
}
