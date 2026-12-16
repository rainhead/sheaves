//! The tracker against a fake Kimai. Each test acts as the user would, on one
//! machine or two, and checks what the server holds afterwards as well as what
//! the apps are shown.

use std::sync::Arc;

use super::*;
use crate::fake_kimai::FakeKimai;
use crate::test_support::fixture::{
    self, Machine, at, support_meetings, today, website_design, website_development,
};

fn server() -> (Arc<FakeKimai>, Arc<crate::clock::ManualClock>) {
    let clock = fixture::clock(at(0.0));
    (fixture::server(clock.clone()), clock)
}

mod smoke {
    use super::*;

    #[tokio::test]
    async fn start_and_stop_make_one_entry() {
        let (fake, _) = server();
        let mac = Machine::new(fake.clone(), at(0.0));
        mac.tracker.sync().await;
        mac.tracker.start(&website_development(), None).await;
        mac.set(at(45.0));
        mac.tracker.stop_running().await;

        let saved = fake.timesheets();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].begin, at(0.0));
        assert_eq!(saved[0].end, Some(at(45.0)));
        let state = mac.tracker.state();
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].hours(at(45.0)), 0.75);
        assert_eq!(state.day, today());
    }
}
