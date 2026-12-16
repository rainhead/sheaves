//! The queue against a fake Kimai: what reaches the server, in what order, and
//! what the server holds afterwards. The rules are phase 3's in
//! `docs/kimai-port.md`.

use std::sync::Arc;

use super::*;
use crate::fake_kimai::{FakeKimai, FaultKind};
use crate::kimai::Credentials;
use crate::test_support::fixture::{self, at, website_design, website_development};
use crate::transport::{Method, Transport};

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
        self.queue.drain(&self.client).await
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
    #[ignore = "bug: a retry that the server answers with an end it chose itself (`X-Sheaves-Applied: no`, end differs from the one sent) is not remembered as the queue's own, so the stop ends the other machine's timer; waits for `sheaves_end` in the plan's later phases"]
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
        harness.fake.fault(
            Method::Patch,
            &format!("timesheets/{id}"),
            FaultKind::LoseReply,
            1,
        );
        harness.drain().await;
        harness.fake.forget_calls();

        harness.drain().await;

        assert!(harness.queue.is_empty());
        assert!(harness.fake.writes().is_empty());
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
        harness.fake.fault(
            Method::Patch,
            &format!("timesheets/{id}"),
            FaultKind::LoseReply,
            1,
        );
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
        harness.fake.fault(
            Method::Patch,
            &format!("timesheets/{id}"),
            FaultKind::Refuse(401),
            1,
        );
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
        harness.fake.fault(
            Method::Patch,
            &format!("timesheets/{second}"),
            FaultKind::LoseReply,
            1,
        );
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
        harness.fake.fault(
            Method::Patch,
            &format!("timesheets/{id}"),
            FaultKind::LoseReply,
            1,
        );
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
