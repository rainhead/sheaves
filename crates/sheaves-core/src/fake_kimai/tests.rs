//! The fake's `POST sheaves/changes`, which stands in for the Sheaves plugin's
//! endpoint. `tests/contract.rs` runs the same scenarios against the fake and a
//! real Kimai, so the two can't drift apart; these keep the fake honest where no
//! real server is at hand, and look inside it (the tags that exist, the number of
//! entries) as a client could not.

use std::sync::Arc;

use jiff::Timestamp;
use uuid::Uuid;

use super::FakeKimai;
use crate::kimai::{Applied, KimaiClient, NewTimesheet, ServerError, Timesheet, fields};
use crate::test_support::fixture::{self, DESIGN, DEVELOPMENT, WEBSITE, at};
use crate::transport::Transport;

struct Setup {
    fake: Arc<FakeKimai>,
    client: KimaiClient,
}

impl Setup {
    fn new() -> Self {
        let fake = fixture::server(fixture::clock(at(0.0)));
        let transport: Arc<dyn Transport> = fake.clone();
        let client = KimaiClient::new(Some(fixture::credentials()), transport, 0.0);
        Self { fake, client }
    }

    async fn create(
        &self,
        id: Uuid,
        begin: Timestamp,
        end: Option<Timestamp>,
        tags: &[&str],
    ) -> Result<(Timesheet, Applied), ServerError> {
        self.client
            .create_once(
                id,
                &NewTimesheet {
                    project: WEBSITE,
                    activity: DEVELOPMENT,
                    begin,
                    end,
                    description: None,
                    create_id: None,
                    tags,
                },
            )
            .await
    }

    async fn running_create(&self, begin: Timestamp) -> Result<(Timesheet, Applied), ServerError> {
        self.create(Uuid::new_v4(), begin, None, &[]).await
    }
}

/// Sheaves sent a create and never saw the answer, so it sent the same create
/// again. The server must make one entry, and say the second time that the entry
/// was made before.
#[tokio::test]
async fn the_same_id_twice_makes_one_entry() {
    let setup = Setup::new();
    let id = Uuid::new_v4();

    let (first, first_applied) = setup.create(id, at(0.0), None, &[]).await.unwrap();
    let (second, second_applied) = setup.create(id, at(5.0), None, &[]).await.unwrap();

    assert_eq!(first_applied, Applied::Now);
    assert_eq!(second_applied, Applied::Before);
    assert_eq!(first.id, second.id);
    assert_eq!(setup.fake.timesheets().len(), 1);
    // The repeat's own body is ignored: the entry is as the first attempt made it.
    assert_eq!(second.begin, at(0.0));
}

/// The user switched from one timer to another. The old timer ends where the new
/// one begins, and it stops being the entry that other machines see as present.
#[tokio::test]
async fn a_running_create_ends_an_earlier_running_entry_and_clears_its_presence() {
    let setup = Setup::new();
    let (earlier, _) = setup.running_create(at(-60.0)).await.unwrap();
    setup.fake.edit(earlier.id, |entry| {
        entry
            .meta
            .insert(fields::PRESENCE.to_string(), "mac".to_string());
    });

    let (created, _) = setup.running_create(at(0.0)).await.unwrap();

    let ended = setup.fake.timesheet(earlier.id).unwrap();
    assert_eq!(ended.end, Some(at(0.0)));
    assert_eq!(ended.meta(fields::PRESENCE), None);
    assert!(created.end.is_none());
    assert_eq!(setup.fake.running().len(), 1);
}

/// Another machine started a timer after this one began. The later start wins:
/// this create is saved already ended where that one begins, and the later timer
/// keeps running.
#[tokio::test]
async fn a_create_overtaken_by_a_later_running_entry_is_saved_ended_there() {
    let setup = Setup::new();
    let (later, _) = setup.running_create(at(10.0)).await.unwrap();

    let (created, _) = setup.running_create(at(0.0)).await.unwrap();

    assert_eq!(created.end, Some(at(10.0)));
    assert!(setup.fake.timesheet(later.id).unwrap().is_running());
}

/// Two timers begun in the same second: the one already running is taken to be
/// the earlier, and ends where the new one begins.
#[tokio::test]
async fn a_running_entry_begun_the_same_second_is_ended() {
    let setup = Setup::new();
    let (same, _) = setup.running_create(at(0.0)).await.unwrap();

    let (created, _) = setup.running_create(at(0.0)).await.unwrap();

    assert_eq!(setup.fake.timesheet(same.id).unwrap().end, Some(at(0.0)));
    assert!(created.end.is_none());
}

/// Logged time carries the `logged` tag, which Kimai's own API will not create.
/// The server makes it in the same request, so the time is not saved untagged.
#[tokio::test]
async fn the_logged_tag_is_made_when_it_is_missing() {
    let setup = Setup::new();
    assert!(setup.fake.tags().is_empty());

    let (created, _) = setup
        .create(Uuid::new_v4(), at(-120.0), Some(at(-60.0)), &["logged"])
        .await
        .unwrap();

    assert_eq!(created.tags, ["logged"]);
    assert_eq!(setup.fake.tags(), ["logged"]);
}

/// The server refuses a create for a project that does not exist. Nothing is
/// made: no entry, no tag, and the running entry is left running. Sent again, it
/// is refused again, since the refusal left no id behind.
#[tokio::test]
async fn a_refusal_makes_nothing_and_is_refused_again() {
    let setup = Setup::new();
    let (running, _) = setup.running_create(at(-60.0)).await.unwrap();
    let id = Uuid::new_v4();
    let attempt = || async {
        setup
            .client
            .create_once(
                id,
                &NewTimesheet {
                    project: 9999,
                    activity: DEVELOPMENT,
                    begin: at(0.0),
                    end: None,
                    description: None,
                    create_id: None,
                    tags: &["logged"],
                },
            )
            .await
    };

    let first = attempt().await;
    let second = attempt().await;

    assert!(
        matches!(first, Err(ServerError::Rejected { .. })),
        "{first:?}"
    );
    assert!(
        matches!(second, Err(ServerError::Rejected { .. })),
        "{second:?}"
    );
    assert_eq!(setup.fake.timesheets().len(), 1);
    assert!(setup.fake.timesheet(running.id).unwrap().is_running());
    assert!(setup.fake.tags().is_empty());
}

/// A create for another task on the same project is a different change with its
/// own id: ids, not content, decide whether it is a repeat.
#[tokio::test]
async fn two_creates_with_different_ids_make_two_entries() {
    let setup = Setup::new();
    setup
        .create(Uuid::new_v4(), at(0.0), Some(at(5.0)), &[])
        .await
        .unwrap();
    setup
        .client
        .create_once(
            Uuid::new_v4(),
            &NewTimesheet {
                project: WEBSITE,
                activity: DESIGN,
                begin: at(0.0),
                end: Some(at(5.0)),
                description: None,
                create_id: None,
                tags: &[],
            },
        )
        .await
        .unwrap();

    assert_eq!(setup.fake.timesheets().len(), 2);
}
