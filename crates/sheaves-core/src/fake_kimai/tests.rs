//! The fake's `POST sheaves/changes`, which stands in for the Sheaves plugin's
//! endpoint. `tests/contract.rs` runs the same scenarios against the fake and a
//! real Kimai, so the two can't drift apart; these keep the fake honest where no
//! real server is at hand, and look inside it (the tags that exist, the number of
//! entries) as a client could not.

use std::sync::Arc;

use jiff::Timestamp;
use uuid::Uuid;

use super::FakeKimai;
use crate::kimai::{
    Change, KimaiClient, NewTimesheet, Outcome, ServerError, Timesheet, TimesheetUpdate, fields,
};
use crate::test_support::fixture::{self, DESIGN, DEVELOPMENT, WEBSITE, at};
use crate::transport::{Method, Request, Response, Transport};

const MACHINE: &str = "mac1";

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
    ) -> Result<(Timesheet, Outcome), ServerError> {
        self.client
            .create_once(
                id,
                MACHINE,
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

    async fn running_create(&self, begin: Timestamp) -> Result<(Timesheet, Outcome), ServerError> {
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

    assert_eq!(first_applied, Outcome::Now);
    assert_eq!(second_applied, Outcome::Before);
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
                MACHINE,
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
            MACHINE,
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

/// Sends one change as machine `mac1`.
async fn send(
    setup: &Setup,
    id: Uuid,
    change: &Change<'_>,
) -> Result<(Option<Timesheet>, Outcome), ServerError> {
    setup.client.apply_change(id, MACHINE, change).await
}

fn stop(timesheet: i64, end: Timestamp, end_was: Option<Timestamp>) -> Change<'static> {
    Change::Stop {
        timesheet,
        end,
        end_was,
    }
}

fn end_of(entry: &Timesheet) -> Option<(String, Timestamp)> {
    entry.sheaves_end()
}

/// A stop ends a running entry, records which machine ended it and when, and
/// clears what the machines shared about the timer.
#[tokio::test]
async fn a_stop_ends_the_entry_and_records_who_did() {
    let setup = Setup::new();
    let (running, _) = setup.running_create(at(0.0)).await.unwrap();
    setup.fake.edit(running.id, |entry| {
        entry
            .meta
            .insert(fields::PRESENCE.to_string(), "mac".to_string());
    });

    let (entry, outcome) = send(&setup, Uuid::new_v4(), &stop(running.id, at(60.0), None))
        .await
        .unwrap();

    let entry = entry.unwrap();
    assert_eq!(outcome, Outcome::Now);
    assert_eq!(entry.end, Some(at(60.0)));
    assert_eq!(end_of(&entry), Some((MACHINE.to_string(), at(60.0))));
    assert_eq!(entry.meta(fields::PRESENCE), None);
    assert_eq!(
        setup
            .fake
            .timesheet(running.id)
            .unwrap()
            .meta(fields::PRESENCE),
        None
    );
}

/// The same stop sent twice changes nothing the second time, and says so.
#[tokio::test]
async fn a_stop_sent_twice_applies_once() {
    let setup = Setup::new();
    let (running, _) = setup.running_create(at(0.0)).await.unwrap();
    let id = Uuid::new_v4();
    let change = stop(running.id, at(60.0), None);

    send(&setup, id, &change).await.unwrap();
    let (entry, outcome) = send(&setup, id, &change).await.unwrap();

    assert_eq!(outcome, Outcome::Before);
    assert_eq!(entry.unwrap().end, Some(at(60.0)));
}

/// A stop decided from a running entry, sent after someone ended it, is not
/// applied: the answer is a conflict with the entry as it is.
#[tokio::test]
async fn a_stop_whose_end_was_stale_conflicts_and_changes_nothing() {
    let setup = Setup::new();
    let (running, _) = setup.running_create(at(0.0)).await.unwrap();
    send(&setup, Uuid::new_v4(), &stop(running.id, at(660.0), None))
        .await
        .unwrap();

    let (entry, outcome) = send(&setup, Uuid::new_v4(), &stop(running.id, at(600.0), None))
        .await
        .unwrap();

    assert_eq!(outcome, Outcome::Conflict);
    assert_eq!(entry.unwrap().end, Some(at(660.0)));
    assert_eq!(
        setup.fake.timesheet(running.id).unwrap().end,
        Some(at(660.0))
    );
}

/// The end a stop expects is compared as an instant, whatever zone the text
/// was written in.
#[tokio::test]
async fn a_stop_that_names_the_current_end_replaces_it() {
    let setup = Setup::new();
    let (entry, _) = setup
        .create(Uuid::new_v4(), at(0.0), Some(at(60.0)), &[])
        .await
        .unwrap();

    let (moved, outcome) = send(
        &setup,
        Uuid::new_v4(),
        &stop(entry.id, at(30.0), Some(at(60.0))),
    )
    .await
    .unwrap();

    assert_eq!(outcome, Outcome::Now);
    assert_eq!(moved.unwrap().end, Some(at(30.0)));
}

/// An update changes what it names, and one that sets an end records the machine.
#[tokio::test]
async fn an_update_applies_once_and_records_an_end() {
    let setup = Setup::new();
    let (running, _) = setup.running_create(at(0.0)).await.unwrap();
    let id = Uuid::new_v4();
    let change = Change::Update {
        timesheet: running.id,
        update: TimesheetUpdate {
            end: Some(at(60.0)),
            description: Some("Done"),
            ..TimesheetUpdate::default()
        },
    };

    let (entry, first) = send(&setup, id, &change).await.unwrap();
    setup.fake.edit(running.id, |entry| {
        entry.description = "Elsewhere".to_string()
    });
    let (again, second) = send(&setup, id, &change).await.unwrap();

    assert_eq!((first, second), (Outcome::Now, Outcome::Before));
    let entry = entry.unwrap();
    assert_eq!(entry.description, "Done");
    assert_eq!(end_of(&entry), Some((MACHINE.to_string(), at(60.0))));
    // The repeat leaves what another client did since.
    assert_eq!(again.unwrap().description, "Elsewhere");
}

/// Only the last 100 change ids are kept on an entry.
#[tokio::test]
async fn an_entry_keeps_the_last_hundred_change_ids() {
    let setup = Setup::new();
    let (entry, _) = setup
        .create(Uuid::new_v4(), at(0.0), Some(at(60.0)), &[])
        .await
        .unwrap();
    let first = Uuid::new_v4();
    let rename = |text| Change::Update {
        timesheet: entry.id,
        update: TimesheetUpdate {
            description: Some(text),
            ..TimesheetUpdate::default()
        },
    };
    send(&setup, first, &rename("one")).await.unwrap();
    for _ in 0..100 {
        send(&setup, Uuid::new_v4(), &rename("more")).await.unwrap();
    }

    let (_, outcome) = send(&setup, first, &rename("one")).await.unwrap();

    // The id has been forgotten, so the update applies again.
    assert_eq!(outcome, Outcome::Now);
    let stored: Vec<String> = serde_json::from_str(
        setup
            .fake
            .timesheet(entry.id)
            .unwrap()
            .meta(fields::CHANGES)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stored.len(), 100);
}

/// A delete removes the entry; sent again, it finds it gone, answers 204 and
/// says it was done before.
#[tokio::test]
async fn a_delete_sent_twice_is_done_once() {
    let setup = Setup::new();
    let (entry, _) = setup
        .create(Uuid::new_v4(), at(0.0), Some(at(60.0)), &[])
        .await
        .unwrap();
    let change = Change::Delete {
        timesheet: entry.id,
    };

    let (gone, first) = send(&setup, Uuid::new_v4(), &change).await.unwrap();
    let (_, second) = send(&setup, Uuid::new_v4(), &change).await.unwrap();

    assert!(gone.is_none());
    assert_eq!((first, second), (Outcome::Now, Outcome::Before));
    assert!(setup.fake.timesheets().is_empty());
}

/// An invoiced entry may not be changed or deleted, and the refusal leaves no
/// change id behind.
#[tokio::test]
async fn an_invoiced_entry_is_refused_a_stop_an_update_and_a_delete() {
    let setup = Setup::new();
    let (entry, _) = setup.running_create(at(0.0)).await.unwrap();
    setup.fake.edit(entry.id, |entry| entry.exported = true);
    let update = Change::Update {
        timesheet: entry.id,
        update: TimesheetUpdate {
            description: Some("x"),
            ..TimesheetUpdate::default()
        },
    };

    for change in [
        stop(entry.id, at(60.0), None),
        update,
        Change::Delete {
            timesheet: entry.id,
        },
    ] {
        let result = send(&setup, Uuid::new_v4(), &change).await;
        assert_eq!(result.unwrap_err(), ServerError::Forbidden, "{change:?}");
    }

    let kept = setup.fake.timesheet(entry.id).unwrap();
    assert!(kept.is_running());
    assert_eq!(kept.meta(fields::CHANGES), None);
}

/// An entry a running create switched away from records the machine that
/// switched it, and where.
#[tokio::test]
async fn an_entry_a_switch_ended_records_who_ended_it() {
    let setup = Setup::new();
    let (earlier, _) = setup.running_create(at(-60.0)).await.unwrap();

    setup.running_create(at(0.0)).await.unwrap();

    let ended = setup.fake.timesheet(earlier.id).unwrap();
    let written: serde_json::Value =
        serde_json::from_str(ended.meta(fields::END).unwrap()).unwrap();
    assert_eq!(written["machine"], MACHINE);
    assert_eq!(written["end"], at(0.0).to_string());
}

/// A create saved with an end, sent or chosen because a later timer won,
/// records the machine and the end.
#[tokio::test]
async fn a_create_saved_ended_records_its_end() {
    let setup = Setup::new();
    let (later, _) = setup.running_create(at(10.0)).await.unwrap();

    let (created, _) = setup.running_create(at(0.0)).await.unwrap();

    assert_eq!(created.end, Some(at(10.0)));
    assert_eq!(end_of(&created), Some((MACHINE.to_string(), at(10.0))));
    assert!(setup.fake.timesheet(later.id).unwrap().is_running());
}

/// Text in `sheaves_end` that can't be read is no end at all.
#[test]
fn unreadable_end_text_is_absent() {
    let mut entry: Timesheet = serde_json::from_value(serde_json::json!({
        "id": 1, "begin": "2026-12-15T09:00:00+0000", "user": 1,
        "project": 1, "activity": 1,
        "metaFields": [{"name": "sheaves_end", "value": "not json"}],
    }))
    .unwrap();
    assert_eq!(entry.sheaves_end(), None);
    entry.meta_fields[0].value = Some(r#"{"machine":"ab12","end":"nonsense"}"#.to_string());
    assert_eq!(entry.sheaves_end(), None);
    entry.meta_fields[0].value =
        Some(r#"{"machine":"ab12","end":"2026-12-16T18:00:00Z"}"#.to_string());
    assert_eq!(
        entry.sheaves_end().map(|(machine, _)| machine),
        Some("ab12".to_string())
    );
}

// MARK: Parity with the plugin's controller

/// Posts `body` to the changes endpoint as the first user, as written, so a test
/// can send what the client never would.
async fn raw(setup: &Setup, body: serde_json::Value) -> Response {
    raw_as(setup, crate::fake_kimai::FAKE_TOKEN, body).await
}

async fn raw_as(setup: &Setup, token: &str, body: serde_json::Value) -> Response {
    setup
        .fake
        .send(Request {
            method: Method::Post,
            url: format!("{}/api/sheaves/changes", fixture::SERVER)
                .parse()
                .unwrap(),
            headers: vec![("Authorization".to_string(), format!("Bearer {token}"))],
            body: Some(serde_json::to_vec(&body).unwrap()),
        })
        .await
        .unwrap()
}

fn id() -> String {
    Uuid::new_v4().to_string()
}

/// Every answer of the endpoint carries its mark, refusals included.
#[tokio::test]
async fn every_answer_carries_the_endpoint_mark() {
    let setup = Setup::new();
    let refused = raw(&setup, serde_json::json!({"id": "nonsense"})).await;
    assert_eq!(refused.status, 400);
    assert_eq!(refused.header(crate::kimai::ENDPOINT_HEADER), Some("1"));
    let (entry, _) = setup.running_create(at(0.0)).await.unwrap();
    let answered = raw(
        &setup,
        serde_json::json!({"id": id(), "machine": MACHINE, "delete": {"timesheet": entry.id}}),
    )
    .await;
    assert_eq!(answered.status, 204);
    assert_eq!(answered.header(crate::kimai::ENDPOINT_HEADER), Some("1"));
}

/// A change that names no machine is refused, and nothing is made.
#[tokio::test]
async fn a_change_without_a_machine_is_refused() {
    let setup = Setup::new();
    let response = raw(
        &setup,
        serde_json::json!({"id": id(), "create": {"project": WEBSITE, "activity": DEVELOPMENT,
            "begin": "2026-12-15T17:00:00Z"}}),
    )
    .await;
    assert_eq!(response.status, 400);
    assert!(setup.fake.timesheets().is_empty());
}

/// A stop that doesn't say which end it read is refused, whatever else it has.
#[tokio::test]
async fn a_stop_without_end_was_is_refused() {
    let setup = Setup::new();
    let (running, _) = setup.running_create(at(0.0)).await.unwrap();
    let response = raw(
        &setup,
        serde_json::json!({"id": id(), "machine": MACHINE,
            "stop": {"timesheet": running.id, "end": "2026-12-15T18:00:00Z"}}),
    )
    .await;
    assert_eq!(response.status, 400);
    assert!(setup.fake.timesheet(running.id).unwrap().is_running());
}

/// A body with two changes in it is refused, and neither is applied.
#[tokio::test]
async fn a_body_with_two_kinds_of_change_is_refused() {
    let setup = Setup::new();
    let (running, _) = setup.running_create(at(0.0)).await.unwrap();
    let response = raw(
        &setup,
        serde_json::json!({"id": id(), "machine": MACHINE,
            "delete": {"timesheet": running.id},
            "update": {"timesheet": running.id, "description": "x"}}),
    )
    .await;
    assert_eq!(response.status, 400);
    assert_eq!(setup.fake.timesheets().len(), 1);
}

/// Another user's entry is not found, for every kind of change, and is left
/// alone. A delete is not answered as if the entry were gone.
#[tokio::test]
async fn another_users_entry_is_not_found_not_forbidden() {
    let setup = Setup::new();
    setup.fake.add_user(crate::fake_kimai::FakeUser {
        id: 3,
        username: "other".to_string(),
        alias: None,
        timezone: fixture::ZONE.to_string(),
        preferences: Vec::new(),
        token: "other-token".to_string(),
    });
    let (running, _) = setup.running_create(at(0.0)).await.unwrap();
    for body in [
        serde_json::json!({"update": {"timesheet": running.id, "description": "x"}}),
        serde_json::json!({"stop": {"timesheet": running.id, "end": "2026-12-15T18:00:00Z",
            "endWas": null}}),
        serde_json::json!({"delete": {"timesheet": running.id}}),
    ] {
        let mut body = body;
        body["id"] = id().into();
        body["machine"] = MACHINE.into();
        let response = raw_as(&setup, "other-token", body.clone()).await;
        assert_eq!(response.status, 404, "{body}");
    }
    assert!(setup.fake.timesheet(running.id).unwrap().is_running());
}

/// A delete of an entry that exists nowhere is done before (204, `no`).
#[tokio::test]
async fn a_delete_of_a_missing_entry_is_done_before() {
    let setup = Setup::new();
    let response = raw(
        &setup,
        serde_json::json!({"id": id(), "machine": MACHINE, "delete": {"timesheet": 999}}),
    )
    .await;
    assert_eq!(response.status, 204);
    assert_eq!(response.header(crate::kimai::APPLIED_HEADER), Some("no"));
}

/// An invoiced entry is refused a stop whose end changed since as a conflict,
/// not as forbidden: the conflict check comes first.
#[tokio::test]
async fn a_conflict_is_answered_before_an_invoiced_entry_is_refused() {
    let setup = Setup::new();
    let (entry, _) = setup
        .create(Uuid::new_v4(), at(0.0), Some(at(60.0)), &[])
        .await
        .unwrap();
    setup.fake.edit(entry.id, |entry| entry.exported = true);

    let (_, outcome) = send(&setup, Uuid::new_v4(), &stop(entry.id, at(30.0), None))
        .await
        .unwrap();

    assert_eq!(outcome, Outcome::Conflict);
}

/// A create whose end is empty text starts a running timer, as one without an end.
#[tokio::test]
async fn a_create_with_an_empty_end_is_running() {
    let setup = Setup::new();
    for end in [serde_json::json!(""), serde_json::json!(null)] {
        let response = raw(
            &setup,
            serde_json::json!({"id": id(), "machine": MACHINE,
                "create": {"project": WEBSITE, "activity": DEVELOPMENT,
                    "begin": "2026-12-15T17:00:00Z", "end": end}}),
        )
        .await;
        assert_eq!(response.status, 200, "{end}");
    }
    assert!(
        setup
            .fake
            .timesheets()
            .iter()
            .any(|entry| entry.is_running())
    );
}

/// An update or a stop whose end is null or empty is refused: an entry is never
/// reopened, and the entry stays as it was.
#[tokio::test]
async fn an_update_or_stop_with_an_empty_end_is_refused() {
    let setup = Setup::new();
    let (entry, _) = setup
        .create(Uuid::new_v4(), at(0.0), Some(at(60.0)), &[])
        .await
        .unwrap();
    for end in [serde_json::json!(null), serde_json::json!("")] {
        for body in [
            serde_json::json!({"update": {"timesheet": entry.id, "end": end}}),
            serde_json::json!({"stop": {"timesheet": entry.id, "end": end,
                "endWas": "2026-12-15T18:00:00Z"}}),
        ] {
            let mut body = body;
            body["id"] = id().into();
            body["machine"] = MACHINE.into();
            let response = raw(&setup, body.clone()).await;
            assert_eq!(response.status, 400, "{body}");
        }
    }
    assert_eq!(setup.fake.timesheet(entry.id).unwrap().end, Some(at(60.0)));
}

/// With the plugin not loaded the server answers the endpoint with a bare 404,
/// which the client must not take for a missing entry.
#[tokio::test]
async fn without_the_plugin_the_client_gets_missing_plugin() {
    let setup = Setup::new();
    setup.fake.set_plugin_loaded(false);
    let error = setup
        .running_create(at(0.0))
        .await
        .expect_err("no plugin, no create");
    assert_eq!(error, ServerError::MissingPlugin);
    assert!(error.is_transient());
}
