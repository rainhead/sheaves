//! The queue against a fake Kimai: what reaches the server, in what order, and
//! what the server holds afterwards. The rules are phase 3's in
//! `docs/kimai-port.md`.

use std::sync::Arc;

use super::*;
use crate::fake_kimai::{FakeKimai, FaultKind};
use crate::kimai::{Change, Credentials, Outcome, fields};
use crate::test_support::fixture::{self, at, website_design, website_development};
use crate::transport::{Method, Transport};

/// The machine id the queue under test sends with its changes.
const MACHINE: &str = "mac1";
/// Another machine, whose changes the tests make through the server directly.
const OTHER_MACHINE: &str = "hos1";

struct Harness {
    fake: Arc<FakeKimai>,
    server_clock: Arc<crate::clock::ManualClock>,
    clock: Arc<crate::clock::ManualClock>,
    queue: MutationQueue,
    client: KimaiClient,
    _directory: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        let server_clock = fixture::clock(at(0.0));
        let fake = fixture::server(server_clock.clone());
        let clock = fixture::clock(at(0.0));
        let directory = tempfile::tempdir().unwrap();
        let queue = MutationQueue::open(directory.path().join("queue.json"), clock.clone());
        let transport: Arc<dyn Transport> = fake.clone();
        let client = KimaiClient::new(Some(fixture::credentials()), transport, 0.0);
        Self {
            fake,
            server_clock,
            clock,
            queue,
            client,
            _directory: directory,
        }
    }

    async fn drain(&self) -> DrainReport {
        self.queue
            .drain(&self.client, MACHINE, &fixture::zone())
            .await
    }

    fn insert(&self, target: &TimerTarget, begin: Timestamp, end: Option<Timestamp>) -> i64 {
        self.fake
            .insert(fixture::timesheet(&self.fake, target, "", begin, end))
    }

    fn reopened(&self) -> MutationQueue {
        MutationQueue::open(
            self._directory.path().join("queue.json"),
            self.clock.clone(),
        )
    }
}

fn create(local: Uuid, begin: Timestamp, end: Option<Timestamp>) -> Mutation {
    Mutation::Create {
        local,
        target: website_development(),
        notes: "Checkout".to_string(),
        begin,
        end,
        logged: false,
    }
}

mod creates {
    use super::*;

    #[tokio::test]
    async fn a_running_create_carries_its_id_and_its_own_start() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.server_clock.set(at(30.0));
        harness.queue.enqueue(create(local, at(0.0), None));

        let report = harness.drain().await;

        assert_eq!(report.applied, 1);
        let id = report.resolved[&local];
        let saved = harness.fake.timesheet(id).unwrap();
        assert_eq!(saved.begin, at(0.0));
        assert!(saved.is_running());
        assert_eq!(
            saved.meta(fields::CREATE_ID),
            Some(local.to_string().as_str())
        );
        assert_eq!(harness.queue.server_id(EntryId::Local(local)), Some(id));
        assert!(harness.queue.is_empty());
    }

    /// Kimai would end the running entry at its own clock, whenever the create
    /// arrives: half an hour late here. The switch happened at the create's start.
    #[tokio::test]
    async fn a_running_create_ends_the_running_entry_where_the_user_switched() {
        let harness = Harness::new();
        let earlier = harness.insert(&website_design(), at(-60.0), None);
        harness.server_clock.set(at(30.0));
        harness.queue.enqueue(create(Uuid::new_v4(), at(0.0), None));

        harness.drain().await;

        assert_eq!(harness.fake.timesheet(earlier).unwrap().end, Some(at(0.0)));
        assert_eq!(harness.fake.running().len(), 1);
        // The switch happens in the one request, not in a separate one first.
        assert_eq!(harness.fake.writes().len(), 1);
        assert_eq!(harness.fake.creates().len(), 1);
    }

    /// The entry the user switched away from stops being the one other machines
    /// see as present: its presence goes when it ends.
    #[tokio::test]
    async fn the_entry_switched_away_from_loses_its_presence() {
        let harness = Harness::new();
        let earlier = harness.insert(&website_design(), at(-60.0), None);
        harness.fake.edit(earlier, |entry| {
            entry
                .meta
                .insert(fields::PRESENCE.to_string(), "mac".to_string());
        });
        harness.queue.enqueue(create(Uuid::new_v4(), at(0.0), None));

        harness.drain().await;

        let ended = harness.fake.timesheet(earlier).unwrap();
        assert_eq!(ended.end, Some(at(0.0)));
        assert_eq!(ended.meta(fields::PRESENCE), None);
    }

    /// Someone started a timer after this one began: the later start wins, and
    /// this create lands already ended where it began.
    #[tokio::test]
    async fn a_timer_started_later_elsewhere_wins() {
        let harness = Harness::new();
        let later = harness.insert(&website_design(), at(10.0), None);
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));

        let report = harness.drain().await;

        let created = harness.fake.timesheet(report.resolved[&local]).unwrap();
        assert_eq!(created.end, Some(at(10.0)));
        assert!(harness.fake.timesheet(later).unwrap().is_running());
    }

    #[tokio::test]
    async fn a_finished_create_stops_nothing() {
        let harness = Harness::new();
        let running = harness.insert(&website_design(), at(-60.0), None);
        harness
            .queue
            .enqueue(create(Uuid::new_v4(), at(-30.0), Some(at(-20.0))));

        harness.drain().await;

        assert!(harness.fake.timesheet(running).unwrap().is_running());
        assert_eq!(harness.fake.writes().len(), 1);
    }

    /// The server saved the entry but the answer never arrived. The next drain
    /// finds it by the id it carried rather than posting a second.
    #[tokio::test]
    async fn a_create_whose_answer_was_lost_is_found_not_repeated() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);

        let first = harness.drain().await;
        assert!(first.stopped_with.is_some());
        assert_eq!(harness.queue.count(), 1);

        let second = harness.drain().await;
        assert_eq!(harness.fake.timesheets().len(), 1);
        let id = harness.fake.timesheets()[0].id;
        assert_eq!(second.resolved[&local], id);
        // Sent twice with the one id; the server made one entry from them.
        let sent = harness.fake.creates();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body["id"], sent[1].body["id"]);
        assert_eq!(sent[0].body["id"], local.to_string());
    }

    /// Found by its id even after another machine moved it to another task and
    /// changed its note.
    #[tokio::test]
    async fn a_lost_create_is_found_however_it_was_changed_since() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        harness.drain().await;
        let id = harness.fake.timesheets()[0].id;
        harness.fake.edit(id, |entry| {
            entry.activity = fixture::DESIGN;
            entry.description = "Something else".to_string();
        });

        let report = harness.drain().await;

        assert_eq!(report.resolved[&local], id);
        assert_eq!(harness.fake.timesheets().len(), 1);
    }

    /// The request never reached the server: the next drain sends it again, and
    /// the server makes the entry.
    #[tokio::test]
    async fn a_create_that_never_landed_is_posted_again() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::Unreachable, 1);
        harness.drain().await;

        let report = harness.drain().await;

        assert!(report.resolved.contains_key(&local));
        assert_eq!(harness.fake.timesheets().len(), 1);
    }

    /// Wanted ended, found running: the stop that was folded into it is sent.
    #[tokio::test]
    async fn a_lost_create_found_running_is_ended_as_the_user_did() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        harness.drain().await;
        // Attempted, so the stop can't fold into it.
        assert!(!harness.queue.amend_create(local, at(20.0)));
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Local(local),
            stopped_at: at(20.0),
        });

        harness.drain().await;

        let saved = &harness.fake.timesheets()[0];
        assert_eq!(saved.end, Some(at(20.0)));
        assert!(harness.queue.is_empty());
    }

    #[tokio::test]
    async fn logged_time_carries_the_logged_tag() {
        let harness = Harness::new();
        harness.queue.enqueue(Mutation::Create {
            local: Uuid::new_v4(),
            target: website_development(),
            notes: String::new(),
            begin: at(-120.0),
            end: Some(at(-60.0)),
            logged: true,
        });

        harness.drain().await;

        assert_eq!(harness.fake.timesheets()[0].tags, [LOGGED_TAG]);
    }

    /// Kimai keeps whole seconds; a fraction sent would make the end the queue
    /// remembers differ from the one the server holds.
    #[tokio::test]
    async fn times_go_as_whole_seconds() {
        let harness = Harness::new();
        let begin = offset_by_fraction(at(0.0));
        harness.queue.enqueue(create(
            Uuid::new_v4(),
            begin,
            Some(offset_by_fraction(at(5.0))),
        ));
        harness.drain().await;
        assert_eq!(harness.fake.timesheets()[0].begin, at(0.0));
    }

    /// A create posted already ended, because another machine's later timer won,
    /// whose reply was lost. The retry adopts it, and the user's stop made at a
    /// later time must not be taken for another machine's: it would end the other
    /// machine's timer, which is in the same row.
    #[tokio::test]
    async fn a_stop_after_an_adopted_ended_create_leaves_the_other_timer_running() {
        let harness = Harness::new();
        let other = harness.fake.insert(fixture::timesheet(
            &harness.fake,
            &website_development(),
            "Checkout",
            at(10.0),
            None,
        ));
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        harness.drain().await;
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Local(local),
            stopped_at: at(20.0),
        });

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert!(harness.fake.timesheet(other).unwrap().is_running());
        let created = harness
            .fake
            .timesheets()
            .into_iter()
            .find(|entry| entry.id != other)
            .unwrap();
        assert_eq!(created.end, Some(at(10.0)));
    }

    /// The user started a timer and deleted it before it was ever sent. Nothing
    /// is posted, so the timer another machine is running is not ended for time
    /// the user took back.
    #[tokio::test]
    async fn a_create_deleted_before_it_was_sent_posts_nothing() {
        let harness = Harness::new();
        let running = harness.insert(&website_design(), at(-60.0), None);
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness.queue.enqueue(Mutation::Delete {
            id: EntryId::Local(local),
        });

        harness.drain().await;

        assert!(harness.fake.writes().is_empty());
        assert!(harness.fake.timesheet(running).unwrap().is_running());
        assert_eq!(harness.fake.timesheets().len(), 1);
        assert!(harness.queue.is_empty());
    }

    /// The user started a timer and stopped it before it was ever sent (the stop
    /// could not fold into the create). It is posted already ended at the stop,
    /// so it does not end the timer another machine is running.
    #[tokio::test]
    async fn a_create_stopped_before_it_was_sent_is_posted_ended() {
        let harness = Harness::new();
        let running = harness.insert(&website_design(), at(-60.0), None);
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Local(local),
            stopped_at: at(20.0),
        });

        harness.drain().await;

        assert!(harness.fake.timesheet(running).unwrap().is_running());
        let writes = harness.fake.writes();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(harness.fake.creates().len(), 1);
        let created = harness
            .fake
            .timesheets()
            .into_iter()
            .find(|entry| entry.id != running)
            .unwrap();
        assert_eq!(created.begin, at(0.0));
        assert_eq!(created.end, Some(at(20.0)));
        assert!(harness.queue.is_empty());
    }

    /// Logged time is saved with its tag even on a server that has no such tag
    /// yet: the server makes the tag as part of the same request, so the user's
    /// time is neither lost nor saved untagged.
    #[tokio::test]
    async fn logged_time_makes_the_tag_in_the_same_request() {
        let harness = Harness::new();
        assert!(harness.fake.tags().is_empty());
        harness.queue.enqueue(Mutation::Create {
            local: Uuid::new_v4(),
            target: website_development(),
            notes: String::new(),
            begin: at(-120.0),
            end: Some(at(-60.0)),
            logged: true,
        });

        let report = harness.drain().await;

        assert!(report.discarded.is_empty());
        assert!(harness.queue.is_empty());
        assert_eq!(harness.fake.writes().len(), 1);
        assert_eq!(harness.fake.timesheets()[0].tags, [LOGGED_TAG]);
        assert_eq!(harness.fake.tags(), [LOGGED_TAG]);
    }

    fn offset_by_fraction(time: Timestamp) -> Timestamp {
        crate::models::offset_by(time, 0.4)
    }
}

mod stops {
    use super::*;

    #[tokio::test]
    async fn a_stop_ends_the_entry_when_the_user_pressed_stop() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.server_clock.set(at(90.0));
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });

        harness.drain().await;

        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(45.0)));
    }

    /// Begun a moment after the stop by another machine's clock: the clocks
    /// disagree, and the stop ends it where it began.
    #[tokio::test]
    async fn a_start_within_two_minutes_after_the_stop_ends_at_its_start() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(46.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });

        harness.drain().await;

        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(46.0)));
    }

    /// Someone moved its start after the user pressed stop: the later action
    /// wins.
    #[tokio::test]
    async fn a_start_moved_later_than_that_drops_the_stop() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(50.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });

        let report = harness.drain().await;

        assert!(harness.fake.timesheet(id).unwrap().is_running());
        assert_eq!(report.applied, 1);
        assert!(harness.fake.writes().is_empty());
    }

    /// The answer to the first attempt was lost; the second finds the end it
    /// wrote and is done.
    #[tokio::test]
    async fn a_repeated_stop_finds_its_own_end() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        harness.drain().await;
        harness.fake.forget_calls();

        harness.drain().await;

        // The retry repeats the stop it decided, and the server, which had
        // applied it, answers that it did so before.
        assert!(harness.queue.is_empty());
        assert_eq!(harness.fake.writes().len(), 1);
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(45.0)));
    }

    /// The reply to a stop was lost after the server saved it, and the user then
    /// carried on the same row a minute later. The retry must know the end as its
    /// own; taken for another machine's stop, it would end the new run where it
    /// began.
    #[tokio::test]
    async fn a_retried_stop_leaves_a_run_started_since_alone() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        harness.drain().await;
        let resumed = harness.insert(&website_development(), at(46.0), None);

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert!(harness.fake.timesheet(resumed).unwrap().is_running());
    }

    /// A create posted already ended, because a later timer won, then the user's
    /// own stop, made earlier than that: the stop stands.
    #[tokio::test]
    async fn a_stop_earlier_than_the_end_this_queue_wrote_moves_it() {
        let harness = Harness::new();
        harness.insert(&website_design(), at(30.0), None);
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness.drain().await;
        let id = harness.queue.server_id(EntryId::Local(local)).unwrap();
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(30.0)));
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Local(local),
            stopped_at: at(20.0),
        });

        harness.drain().await;

        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(20.0)));
    }

    /// The stop was decided and sent, but the server was briefly unavailable; by
    /// the retry the entry had been deleted elsewhere. Nothing is left to stop,
    /// so the stop is done, not reported as a change the server refused.
    #[tokio::test]
    async fn a_stop_whose_entry_was_deleted_before_the_retry_is_done() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::Refuse(503), 1);
        let first = harness.drain().await;
        assert!(first.stopped_with.is_some());
        harness.client.delete_timesheet(id).await.unwrap();

        let second = harness.drain().await;

        assert!(harness.queue.is_empty());
        assert!(second.discarded.is_empty());
    }

    /// As above, but the first attempt at the stop is turned away before the
    /// server applies it (the token was refused for a while). The entry still
    /// holds the end the create was posted with, which this queue wrote, so the
    /// retry still moves it to the user's earlier stop.
    #[tokio::test]
    async fn a_stop_turned_away_once_still_moves_the_end_this_queue_wrote() {
        let harness = Harness::new();
        harness.insert(&website_design(), at(30.0), None);
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness.drain().await;
        let id = harness.queue.server_id(EntryId::Local(local)).unwrap();
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Local(local),
            stopped_at: at(20.0),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::Refuse(401), 1);
        harness.drain().await;
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(30.0)));

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(20.0)));
    }

    /// Another machine ended the entry and is running another run of the same
    /// row, which this stop therefore ends, and the reply was lost. The user then
    /// started a new run of the row a minute after the stop. The retry knows its
    /// own earlier end and leaves the new run running.
    #[tokio::test]
    async fn a_retried_stop_that_ended_another_run_leaves_a_newer_run_alone() {
        let harness = Harness::new();
        let first = harness.insert(&website_development(), at(0.0), Some(at(20.0)));
        let second = harness.insert(&website_development(), at(20.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(first),
            stopped_at: at(60.0),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        harness.drain().await;
        assert_eq!(harness.fake.timesheet(second).unwrap().end, Some(at(60.0)));
        let resumed = harness.insert(&website_development(), at(61.0), None);

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert!(harness.fake.timesheet(resumed).unwrap().is_running());
    }

    /// The server failing the create for now (here, with a 500) says nothing
    /// against it. It must wait for the next drain, not be thrown away.
    #[tokio::test]
    async fn a_create_the_server_refuses_for_now_waits_for_the_next_drain() {
        let harness = Harness::new();
        harness.queue.enqueue(create(Uuid::new_v4(), at(0.0), None));
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::Refuse(500), 1);

        let first = harness.drain().await;

        assert!(first.discarded.is_empty());
        assert!(first.stopped_with.is_some());
        assert_eq!(harness.queue.count(), 1);
        assert!(harness.fake.timesheets().is_empty());

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert_eq!(harness.fake.timesheets().len(), 1);
    }

    /// Kimai refuses to read the entry back, with an error that says nothing
    /// about the stop. The stop waits for the next drain instead of being thrown
    /// away.
    #[tokio::test]
    async fn a_stop_whose_read_back_is_refused_waits_for_the_next_drain() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });
        harness.fake.fault(
            Method::Get,
            &format!("timesheets/{id}"),
            FaultKind::Refuse(403),
            1,
        );

        let first = harness.drain().await;

        assert!(first.discarded.is_empty());
        assert!(first.stopped_with.is_some());
        assert_eq!(harness.queue.count(), 1);
        assert!(harness.fake.timesheet(id).unwrap().is_running());

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(45.0)));
    }

    /// The user stopped at a moment with a fraction of a second. Kimai keeps
    /// whole seconds, so the entry ends at the whole second, and after a lost
    /// reply the retry knows that end as its own and leaves a run the user started
    /// since alone.
    #[tokio::test]
    async fn a_stop_at_a_fraction_of_a_second_ends_at_the_whole_second() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: crate::models::offset_by(at(45.0), 0.4),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        harness.drain().await;
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(45.0)));
        let resumed = harness.insert(&website_development(), at(46.0), None);

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(45.0)));
        assert!(harness.fake.timesheet(resumed).unwrap().is_running());
    }

    #[tokio::test]
    async fn an_invoiced_entry_is_left_alone() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.fake.edit(id, |entry| entry.exported = true);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });

        let report = harness.drain().await;

        assert!(report.discarded.is_empty());
        assert!(harness.fake.writes().is_empty());
    }

    #[tokio::test]
    async fn a_deleted_entry_needs_no_stop() {
        let harness = Harness::new();
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(999),
            stopped_at: at(45.0),
        });

        let report = harness.drain().await;

        assert_eq!(report.applied, 1);
        assert!(harness.queue.is_empty());
    }

    /// Another machine trimmed an absence from the timer: it ended the entry and
    /// started a new one in the same row. The user's stop ends the new one.
    #[tokio::test]
    async fn a_stop_follows_a_trim_made_elsewhere() {
        let harness = Harness::new();
        let first = harness.insert(&website_development(), at(0.0), Some(at(20.0)));
        let second = harness.insert(&website_development(), at(40.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(first),
            stopped_at: at(60.0),
        });

        harness.drain().await;

        assert_eq!(harness.fake.timesheet(first).unwrap().end, Some(at(20.0)));
        assert_eq!(harness.fake.timesheet(second).unwrap().end, Some(at(60.0)));
    }

    /// Stopped elsewhere, and what runs now is another row: that stop stands, and
    /// this one touches nothing.
    #[tokio::test]
    async fn a_stop_made_elsewhere_stands() {
        let harness = Harness::new();
        let first = harness.insert(&website_development(), at(0.0), Some(at(20.0)));
        let other = harness.insert(&website_design(), at(20.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(first),
            stopped_at: at(60.0),
        });

        harness.drain().await;

        assert_eq!(harness.fake.timesheet(first).unwrap().end, Some(at(20.0)));
        assert!(harness.fake.timesheet(other).unwrap().is_running());
    }

    /// A finished entry carries nothing of presence.
    #[tokio::test]
    async fn a_stop_clears_what_was_shared_on_the_entry() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.fake.edit(id, |entry| {
            entry
                .meta
                .insert(fields::PRESENCE.to_string(), "1;0;mac:0-1".to_string());
        });
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });

        harness.drain().await;

        assert_eq!(
            harness.fake.timesheet(id).unwrap().meta(fields::PRESENCE),
            None
        );
    }
}

mod drains {
    use super::*;

    #[tokio::test]
    async fn a_refused_change_is_dropped_and_the_rest_go_through() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), Some(at(30.0)));
        harness.queue.enqueue(Mutation::Update {
            id: EntryId::Server(id),
            notes: None,
            target: None,
            begin: None,
            end: Some(at(-10.0)),
        });
        harness.queue.enqueue(Mutation::Update {
            id: EntryId::Server(id),
            notes: Some("Kept".to_string()),
            target: None,
            begin: None,
            end: None,
        });

        let report = harness.drain().await;

        assert_eq!(report.discarded.len(), 1);
        assert_eq!(harness.fake.timesheet(id).unwrap().description, "Kept");
        assert!(harness.queue.is_empty());
    }

    #[tokio::test]
    async fn offline_keeps_everything_in_order() {
        let harness = Harness::new();
        harness.fake.go_offline();
        harness.queue.enqueue(create(Uuid::new_v4(), at(0.0), None));
        harness.queue.enqueue(Mutation::Delete {
            id: EntryId::Server(5),
        });

        let report = harness.drain().await;

        assert!(report.stopped_with.unwrap().is_transient());
        assert_eq!(harness.queue.count(), 2);
        assert!(matches!(
            harness.queue.pending()[0],
            Mutation::Create { .. }
        ));
    }

    /// A rejected token fails every request alike; read as a refusal of each
    /// change, it would empty the queue in one drain.
    #[tokio::test]
    async fn a_rejected_token_keeps_the_queue() {
        let harness = Harness::new();
        harness
            .client
            .set_credentials(Some(Credentials::new(fixture::SERVER, "wrong")));
        harness.queue.enqueue(create(Uuid::new_v4(), at(0.0), None));

        let report = harness.drain().await;

        assert_eq!(report.stopped_with, Some(ServerError::Unauthorized));
        assert_eq!(harness.queue.count(), 1);
    }

    #[tokio::test]
    async fn a_change_to_an_unsent_entry_waits_for_its_create() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness
            .queue
            .enqueue(create(local, at(0.0), Some(at(10.0))));
        harness.queue.enqueue(Mutation::Update {
            id: EntryId::Local(local),
            notes: Some("Renamed".to_string()),
            target: Some(website_design()),
            begin: None,
            end: None,
        });

        harness.drain().await;

        let saved = &harness.fake.timesheets()[0];
        assert_eq!(saved.description, "Renamed");
        assert_eq!(saved.activity, fixture::DESIGN);
    }

    #[tokio::test]
    async fn a_running_entry_on_a_hidden_project_refuses_changes() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.fake.set_project_visible(fixture::WEBSITE, false);
        harness.queue.enqueue(Mutation::Update {
            id: EntryId::Server(id),
            notes: Some("x".to_string()),
            target: None,
            begin: None,
            end: None,
        });

        let report = harness.drain().await;

        assert_eq!(report.discarded.len(), 1);
    }

    #[tokio::test]
    async fn the_queue_survives_a_relaunch() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness.drain().await;
        harness.queue.enqueue(Mutation::Delete {
            id: EntryId::Local(local),
        });

        let reopened = harness.reopened();

        assert_eq!(reopened.count(), 1);
        assert!(reopened.server_id(EntryId::Local(local)).is_some());
    }
}

mod amending {
    use super::*;

    #[tokio::test]
    async fn a_stop_folds_into_its_unsent_create_whatever_follows() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness
            .queue
            .enqueue(create(Uuid::new_v4(), at(30.0), None));

        assert!(harness.queue.amend_create(local, at(30.0)));
        assert!(matches!(
            harness.queue.pending()[0],
            Mutation::Create { end: Some(end), .. } if end == at(30.0)
        ));
    }

    /// One entry can't hold a gap: an end only ever moves earlier.
    #[tokio::test]
    async fn an_amend_never_moves_an_end_later() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness
            .queue
            .enqueue(create(local, at(0.0), Some(at(10.0))));
        assert!(!harness.queue.amend_create(local, at(20.0)));
        assert!(harness.queue.amend_create(local, at(5.0)));
    }

    #[tokio::test]
    async fn an_amend_is_refused_once_the_create_was_attempted() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::Unreachable, 1);
        harness.drain().await;

        assert!(!harness.queue.amend_create(local, at(10.0)));
    }
}

mod owners {
    use super::*;

    fn owner(server: &str, user_id: i64) -> Owner {
        Owner {
            server: server.to_string(),
            user_id,
        }
    }

    #[tokio::test]
    async fn another_owners_work_is_stranded_until_discarded() {
        let harness = Harness::new();
        harness.queue.claim(owner(fixture::SERVER, 2));
        harness.queue.enqueue(create(Uuid::new_v4(), at(0.0), None));

        assert_eq!(harness.queue.stranded_count(&owner(fixture::SERVER, 2)), 0);
        assert_eq!(harness.queue.stranded_count(&owner(fixture::SERVER, 3)), 1);
        assert_eq!(
            harness
                .queue
                .stranded_count(&owner("https://other.test", 2)),
            1
        );

        harness.queue.claim_if_free(owner(fixture::SERVER, 3));
        assert_eq!(harness.queue.owner(), Some(owner(fixture::SERVER, 2)));

        harness.queue.claim(owner(fixture::SERVER, 3));
        assert!(harness.queue.is_empty());
    }
}

/// Stops, updates and deletes go through the changes endpoint under one change
/// id, and the server remembers it, so a retry after a lost reply changes
/// nothing more.
mod once {
    use super::*;
    use crate::fake_kimai::FakeCall;

    /// The stops the server was sent, oldest first.
    fn stops_sent(harness: &Harness) -> Vec<FakeCall> {
        harness
            .fake
            .writes()
            .into_iter()
            .filter(|call| {
                call.is(Method::Post, "sheaves/changes") && call.body.get("stop").is_some()
            })
            .collect()
    }

    fn sent_with(harness: &Harness, kind: &str) -> Vec<FakeCall> {
        harness
            .fake
            .writes()
            .into_iter()
            .filter(|call| {
                call.is(Method::Post, "sheaves/changes") && call.body.get(kind).is_some()
            })
            .collect()
    }

    /// The user stopped the timer and the answer was lost. The retry sends the
    /// stop it decided the first time, under the same change id, and the entry
    /// ends once, where the user stopped it.
    #[tokio::test]
    async fn a_stop_retried_after_a_lost_reply_sends_the_same_change_id() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        let first = harness.drain().await;
        assert!(first.stopped_with.is_some());
        assert_eq!(harness.queue.count(), 1);

        harness.drain().await;

        let sent = stops_sent(&harness);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body["id"], sent[1].body["id"]);
        assert_eq!(sent[0].body["stop"], sent[1].body["stop"]);
        assert!(harness.queue.is_empty());
        let entry = harness.fake.timesheet(id).unwrap();
        assert_eq!(entry.end, Some(at(45.0)));
        // The retry did not read the entry again to decide: it only repeated.
        assert_eq!(
            harness
                .fake
                .calls()
                .iter()
                .filter(|call| call.is(Method::Get, &format!("timesheets/{id}")))
                .count(),
            1
        );
    }

    /// The Mac read the entry running and decided to end it at 10:00, and lost
    /// the connection. Hostess then stopped it at 11:00. The Mac's retry is told
    /// the end changed, reads the entry again and finds an end it did not write.
    /// The 11:00 end stands.
    #[tokio::test]
    async fn a_stop_whose_entry_was_ended_meanwhile_decides_again_and_respects_the_other_stop() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(600.0),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::Unreachable, 1);
        harness.drain().await;
        assert!(harness.fake.timesheet(id).unwrap().is_running());
        // Hostess stops it at 11:00 through the endpoint.
        let (_, outcome) = harness
            .client
            .apply_change(
                Uuid::new_v4(),
                OTHER_MACHINE,
                &Change::Stop {
                    timesheet: id,
                    end: at(660.0),
                    end_was: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Now);

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(660.0)));
        let sent = stops_sent(&harness);
        // The other machine's, the Mac's refused one (never reached), and the Mac's
        // retry, which the server answered with a conflict and which was not
        // followed by another stop.
        assert_eq!(sent.len(), 3);
    }

    /// An end another machine set through the server is not this machine's, so a
    /// stop made earlier does not move it earlier.
    #[tokio::test]
    async fn an_end_written_by_another_machine_is_not_moved_earlier() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness
            .client
            .apply_change(
                Uuid::new_v4(),
                OTHER_MACHINE,
                &Change::Stop {
                    timesheet: id,
                    end: at(60.0),
                    end_was: None,
                },
            )
            .await
            .unwrap();
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(30.0),
        });

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(60.0)));
        assert!(stops_sent(&harness).len() == 1, "only the other machine's");
    }

    /// An end this machine set earlier (the server recorded its id) is the
    /// queue's own, so an earlier stop moves it.
    #[tokio::test]
    async fn an_end_written_by_this_machine_is_moved_earlier() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness
            .client
            .apply_change(
                Uuid::new_v4(),
                MACHINE,
                &Change::Stop {
                    timesheet: id,
                    end: at(60.0),
                    end_was: None,
                },
            )
            .await
            .unwrap();
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(30.0),
        });

        harness.drain().await;

        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(30.0)));
    }

    /// Another client that ends the entry just after each read of it, and reopens
    /// it just after each stop the server turned away, so that every stop the
    /// queue decides finds the entry changed.
    struct Meddler {
        fake: Arc<FakeKimai>,
        id: i64,
    }

    #[async_trait::async_trait]
    impl Transport for Meddler {
        async fn send(
            &self,
            request: crate::transport::Request,
        ) -> Result<crate::transport::Response, ServerError> {
            let is_read = request.method == Method::Get
                && request
                    .url
                    .path()
                    .ends_with(&format!("timesheets/{}", self.id));
            let response = self.fake.send(request).await?;
            if is_read {
                self.fake.edit(self.id, |entry| entry.end = Some(at(500.0)));
            } else if response.header(crate::kimai::APPLIED_HEADER) == Some("conflict") {
                self.fake.edit(self.id, |entry| entry.end = None);
            }
            Ok(response)
        }
    }

    /// An entry whose end keeps changing under the stop is not stopped forever in
    /// one drain: after three decisions the stop waits for the next drain.
    #[tokio::test]
    async fn a_stop_that_keeps_conflicting_waits_for_the_next_drain() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(45.0),
        });
        let meddler: Arc<dyn Transport> = Arc::new(Meddler {
            fake: harness.fake.clone(),
            id,
        });
        let client = KimaiClient::new(Some(fixture::credentials()), meddler, 0.0);

        let report = harness
            .queue
            .drain(&client, MACHINE, &fixture::zone())
            .await;
        assert!(report.stopped_with.is_some());
        assert_eq!(harness.queue.count(), 1);
        assert_eq!(stops_sent(&harness).len(), MAX_DECISIONS);
    }

    /// An update whose answer was lost is sent again under the same change id,
    /// and applies once: another client's change made between is not undone.
    #[tokio::test]
    async fn an_update_retried_after_a_lost_reply_applies_once() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), Some(at(60.0)));
        harness.queue.enqueue(Mutation::Update {
            id: EntryId::Server(id),
            notes: Some("Checkout".to_string()),
            target: None,
            begin: None,
            end: None,
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        harness.drain().await;
        harness.fake.edit(id, |entry| {
            entry.description = "Edited elsewhere".to_string()
        });

        harness.drain().await;

        assert!(harness.queue.is_empty());
        let sent = sent_with(&harness, "update");
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body["id"], sent[1].body["id"]);
        assert_eq!(
            harness.fake.timesheet(id).unwrap().description,
            "Edited elsewhere"
        );
    }

    /// A queued update that sets an end is a single request, and the server
    /// records this machine as the one that set it.
    #[tokio::test]
    async fn an_update_that_sets_an_end_records_this_machine() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Update {
            id: EntryId::Server(id),
            notes: None,
            target: None,
            begin: None,
            end: Some(at(60.0)),
        });

        harness.drain().await;

        assert_eq!(harness.fake.writes().len(), 1);
        let entry = harness.fake.timesheet(id).unwrap();
        assert_eq!(entry.end, Some(at(60.0)));
        let written: serde_json::Value =
            serde_json::from_str(entry.meta(fields::END).unwrap()).unwrap();
        assert_eq!(written["machine"], MACHINE);
    }

    /// A delete whose reply was lost, sent again, finds the entry gone and is
    /// done.
    #[tokio::test]
    async fn a_delete_retried_after_a_lost_reply_is_done() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), Some(at(60.0)));
        harness.queue.enqueue(Mutation::Delete {
            id: EntryId::Server(id),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::LoseReply, 1);
        harness.drain().await;
        assert!(harness.fake.timesheet(id).is_none());

        let report = harness.drain().await;

        assert!(report.discarded.is_empty());
        assert!(harness.queue.is_empty());
    }

    /// A queue file written before stops were conditional has fields that no
    /// longer exist. It must still load.
    #[test]
    fn an_old_queue_file_still_loads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("queue.json");
        let id = Uuid::new_v4();
        let old = serde_json::json!({
            "pending": [{
                "id": id,
                "mutation": {"kind": "delete", "id": {"server": 7}},
                "attempted_at": null,
                "sent_to": 7,
                "sent_end": "2026-12-15T17:00:00Z",
            }],
            "resolved": [],
            "written_ends": [{"server_id": 7, "end": "2026-12-15T17:00:00Z"}],
            "owner": null,
        });
        std::fs::write(&path, old.to_string()).unwrap();

        let queue = MutationQueue::open(&path, fixture::clock(at(0.0)));

        assert_eq!(queue.count(), 1);
    }
}

/// What the drain does with answers that aren't the plugin's, and the decisions
/// a stop makes again when the server refuses or the entry has moved on.
mod after_review {
    use super::*;

    fn update_of(id: i64, begin: Timestamp) -> Mutation {
        Mutation::Update {
            id: EntryId::Server(id),
            notes: Some("Changed".to_string()),
            target: None,
            begin: Some(begin),
            end: None,
        }
    }

    /// The server has no Sheaves plugin, so Kimai's router answers every call to
    /// the endpoint with a bare 404. Whatever the user queued (a create, a stop,
    /// an update, a delete) stays queued, and goes through once the plugin is
    /// back. A 404 must not be read as "the entry is gone", nor a create as
    /// refused.
    #[tokio::test]
    async fn every_kind_of_change_is_kept_while_the_plugin_is_missing() {
        for kind in ["create", "stop", "update", "delete"] {
            let harness = Harness::new();
            let id = harness.insert(&website_development(), at(0.0), None);
            let mutation = match kind {
                "create" => create(Uuid::new_v4(), at(30.0), None),
                "stop" => Mutation::Stop {
                    id: EntryId::Server(id),
                    stopped_at: at(45.0),
                },
                "update" => update_of(id, at(5.0)),
                _ => Mutation::Delete {
                    id: EntryId::Server(id),
                },
            };
            harness.queue.enqueue(mutation);
            harness.fake.set_plugin_loaded(false);

            let report = harness.drain().await;

            assert_eq!(
                report.stopped_with,
                Some(ServerError::MissingPlugin),
                "{kind}"
            );
            assert!(report.discarded.is_empty(), "{kind}");
            assert_eq!(harness.queue.count(), 1, "{kind}");

            harness.fake.set_plugin_loaded(true);
            let report = harness.drain().await;

            assert_eq!(report.applied, 1, "{kind}");
            assert!(harness.queue.is_empty(), "{kind}");
        }
    }

    /// The Mac decided to end the entry at 10:00 and the send was lost before it
    /// landed. Meanwhile the entry's start was moved to 10:01. The server refuses
    /// the recorded stop, since it would end before the start. The queue must not
    /// drop the user's stop: it decides again, and the two-minute rule ends the
    /// entry where it begins.
    #[tokio::test]
    async fn a_recorded_stop_the_server_now_refuses_is_decided_again() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(60.0),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::Unreachable, 1);
        let first = harness.drain().await;
        assert!(first.stopped_with.is_some());
        harness.fake.edit(id, |entry| entry.begin = at(61.0));

        let report = harness.drain().await;

        assert!(report.discarded.is_empty(), "{:?}", report.discarded);
        assert!(harness.queue.is_empty());
        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(61.0)));
    }

    /// A stop that the server refuses the first time it is decided is the user's
    /// problem, and is dropped, as before.
    #[tokio::test]
    async fn a_stop_refused_the_first_time_is_dropped() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(60.0),
        });
        harness
            .fake
            .fault(Method::Post, "sheaves/changes", FaultKind::Refuse(400), 1);

        let report = harness.drain().await;

        assert_eq!(report.discarded.len(), 1);
        assert!(harness.queue.is_empty());
    }

    /// Monday's entry was ended on another machine. An independent timer for the
    /// same project, activity and notes began on Tuesday and still runs. A stop
    /// of Monday's entry that reaches the server late, on Tuesday, looks for the
    /// run a trim started in the same row, and must not take Tuesday's timer for
    /// it.
    #[tokio::test]
    async fn a_stale_stop_leaves_the_next_days_timer_running() {
        let harness = Harness::new();
        let monday = harness.insert(&website_development(), at(0.0), Some(at(60.0)));
        let tuesday = harness.insert(&website_development(), at(24.0 * 60.0), None);
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(monday),
            stopped_at: at(24.0 * 60.0 + 30.0),
        });

        harness.drain().await;

        assert_eq!(harness.fake.timesheet(monday).unwrap().end, Some(at(60.0)));
        assert!(harness.fake.timesheet(tuesday).unwrap().is_running());
        assert!(harness.queue.is_empty());
    }

    /// The user started offline at 09:00, set the timer to 30 minutes at 10:00
    /// (which moves its start to 09:30), then stopped it a minute before that
    /// start. The stop must not be folded into the create: the entry would then
    /// end before the start the update sets, and the server would refuse the
    /// update. It is queued as a stop of its own; the create is then sent with
    /// the edit and the stop applied, ended where it begins.
    #[tokio::test]
    async fn a_stop_is_not_folded_into_a_create_whose_start_moves_later() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness.queue.enqueue(Mutation::Update {
            id: EntryId::Local(local),
            notes: None,
            target: None,
            begin: Some(at(30.0)),
            end: None,
        });

        assert!(!harness.queue.amend_create(local, at(29.0)));
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Local(local),
            stopped_at: at(29.0),
        });
        harness.server_clock.set(at(120.0));
        let report = harness.drain().await;

        assert!(report.discarded.is_empty(), "{:?}", report.discarded);
        assert!(harness.queue.is_empty());
        let entry = harness.fake.timesheet(report.resolved[&local]).unwrap();
        assert_eq!(entry.begin, at(30.0));
        assert_eq!(entry.end, Some(at(30.0)));
    }

    fn start_edit(local: Uuid, begin: Timestamp) -> Mutation {
        Mutation::Update {
            id: EntryId::Local(local),
            notes: None,
            target: None,
            begin: Some(begin),
            end: None,
        }
    }

    /// Offline, the user started a timer at 09:00, edited its start to 08:45 and
    /// stopped it at 10:00. Another machine's timer has run since 08:50. The
    /// server must get one create, already finished as 08:45 to 10:00, and the
    /// other machine's timer must keep running: the create never switches it.
    /// The edit is done, so nothing is sent against the new entry afterwards.
    #[tokio::test]
    async fn a_start_edited_then_stopped_offline_is_sent_finished_as_edited() {
        let harness = Harness::new();
        let other = harness.insert(&website_design(), at(-10.0), None);
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness.queue.enqueue(start_edit(local, at(-15.0)));
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Local(local),
            stopped_at: at(60.0),
        });
        harness.server_clock.set(at(120.0));

        let report = harness.drain().await;

        assert!(report.discarded.is_empty(), "{:?}", report.discarded);
        assert!(harness.queue.is_empty());
        let created = harness.fake.creates();
        assert_eq!(created.len(), 1);
        assert!(!created[0].body["end"].is_null());
        let entry = harness.fake.timesheet(report.resolved[&local]).unwrap();
        assert_eq!(entry.begin, at(-15.0));
        assert_eq!(entry.end, Some(at(60.0)));
        assert!(harness.fake.timesheet(other).unwrap().is_running());
        // Only the create reached the server: no update followed it.
        assert_eq!(harness.fake.writes().len(), 1);
    }

    /// The user started a timer, stopped it at 09:29, and (in that order of
    /// queueing) the edit of its start to 09:30 came first. The create must never
    /// be sent ended before it begins.
    #[tokio::test]
    async fn a_stop_earlier_than_the_edited_start_never_ends_before_it_begins() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness.queue.enqueue(start_edit(local, at(30.0)));
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Local(local),
            stopped_at: at(29.0),
        });

        let report = harness.drain().await;

        assert!(report.discarded.is_empty(), "{:?}", report.discarded);
        let created = harness.fake.creates();
        assert!(!created[0].body["end"].is_null());
        let entry = harness.fake.timesheet(report.resolved[&local]).unwrap();
        assert_eq!(entry.begin, at(30.0));
        assert_eq!(entry.end, Some(at(30.0)));
    }

    /// The user stopped the timer and then edited it. The edit made after the stop
    /// still goes after the create, and the entry ends up as edited.
    #[tokio::test]
    async fn an_edit_made_after_the_stop_still_applies() {
        let harness = Harness::new();
        let local = Uuid::new_v4();
        harness.queue.enqueue(create(local, at(0.0), None));
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Local(local),
            stopped_at: at(60.0),
        });
        harness.queue.enqueue(Mutation::Update {
            id: EntryId::Local(local),
            notes: Some("After".to_string()),
            target: None,
            begin: Some(at(5.0)),
            end: None,
        });

        let report = harness.drain().await;

        assert!(report.discarded.is_empty(), "{:?}", report.discarded);
        assert!(harness.queue.is_empty());
        let entry = harness.fake.timesheet(report.resolved[&local]).unwrap();
        assert_eq!(entry.begin, at(5.0));
        assert_eq!(entry.end, Some(at(60.0)));
        assert_eq!(entry.description, "After");
    }

    /// A machine with no id sends changes whose ends the server records under
    /// the empty id. An end recorded that way is nobody's in particular, so a
    /// stop from a machine with no id does not take it for its own and move it.
    #[tokio::test]
    async fn an_end_recorded_with_no_machine_is_never_claimed() {
        let harness = Harness::new();
        let id = harness.insert(&website_development(), at(0.0), None);
        harness
            .client
            .apply_change(
                Uuid::new_v4(),
                "",
                &Change::Stop {
                    timesheet: id,
                    end: at(60.0),
                    end_was: None,
                },
            )
            .await
            .unwrap();
        harness.queue.enqueue(Mutation::Stop {
            id: EntryId::Server(id),
            stopped_at: at(30.0),
        });

        harness
            .queue
            .drain(&harness.client, "", &fixture::zone())
            .await;

        assert_eq!(harness.fake.timesheet(id).unwrap().end, Some(at(60.0)));
    }
}
