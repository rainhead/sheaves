//! Time entries as Sheaves shows them, and the project and task pairs a timer can
//! run against.
//!
//! Kimai keeps each run of a timer as its own entry, with a start and an end. The
//! day view shows rows instead: the day's runs on one project and task with one
//! note, added up, as the time tracker this one replaced showed a day's entry. A [`Run`] is one Kimai entry
//! as the tracker holds it; a [`TrackedEntry`] is a row, built from runs by
//! [`rows`]. The queue and presence deal in runs; the apps in rows.

use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::calendar_date::CalendarDate;
use crate::kimai::server_key;
use crate::models::{Reference, hours_between, seconds_between};

/// An entry's identity: the server's id, or one minted here for an entry started
/// while offline, which is swapped for the server's once the create lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum EntryId {
    Server(i64),
    Local(Uuid),
}

impl EntryId {
    pub fn server_id(self) -> Option<i64> {
        match self {
            EntryId::Server(id) => Some(id),
            EntryId::Local(_) => None,
        }
    }
}

/// One run of a timer: one Kimai entry, as the tracker holds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub id: EntryId,
    pub project: Reference,
    pub task: Reference,
    pub client: Option<Reference>,
    /// Kimai's description. Empty for none.
    pub notes: String,
    pub begin: Timestamp,
    /// `None` while the timer runs.
    pub end: Option<Timestamp>,
    /// Invoiced, so Kimai refuses changes to it.
    pub is_locked: bool,
    pub is_billable: bool,
    /// Logged without a timer, as a length of time. Such an entry overlapping a
    /// timer is ordinary (an hour of a meeting logged while a timer ran), so it is
    /// never marked as overlapping.
    pub is_logged: bool,
    /// A local change to it hasn't reached the server yet.
    pub is_pending: bool,
    /// When it last changed, here or on the server, which decides what the menu
    /// bar offers to resume.
    pub updated_at: Timestamp,
}

impl Run {
    pub fn is_running(&self) -> bool {
        self.end.is_none()
    }

    /// Seconds on the clock at `now`; a running timer counts up to `now`.
    pub fn seconds(&self, now: Timestamp) -> f64 {
        seconds_between(self.begin, self.end.unwrap_or(now)).max(0.0)
    }

    pub fn target(&self) -> TimerTarget {
        TimerTarget {
            project: self.project.clone(),
            task: self.task.clone(),
            client: self.client.clone(),
        }
    }

    /// The day Kimai files it under: the day of its start, in the user's zone.
    pub fn day(&self, zone: &TimeZone) -> CalendarDate {
        CalendarDate::of(self.begin, zone)
    }

    /// Whether `other` belongs in the same row: the same project, task and note,
    /// both invoiced or both not. The day is checked by the caller where it matters.
    pub fn same_row_as(&self, other: &Run) -> bool {
        self.project.id == other.project.id
            && self.task.id == other.task.id
            && self.notes == other.notes
            && self.is_locked == other.is_locked
    }
}

/// A row of the day view: a day's runs on one project and task with one note,
/// added up.
///
/// Its `id` is its oldest run's, so it keeps its identity as runs are added. It
/// changes when that run is deleted or invoiced; the tracker then finds the row by
/// any of the ids in `runs`, which the copy the app holds still lists.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, uniffi::Record)]
pub struct TrackedEntry {
    pub id: EntryId,
    pub project: Reference,
    pub task: Reference,
    pub client: Option<Reference>,
    pub notes: Option<String>,
    pub spent_date: CalendarDate,
    /// Hours of its finished runs. A running row adds live elapsed time on top.
    pub banked_hours: f64,
    pub is_running: bool,
    /// When its running run started.
    pub timer_started_at: Option<Timestamp>,
    pub is_locked: bool,
    pub is_billable: bool,
    /// True while a local change has not yet been accepted by the server.
    pub is_pending: bool,
    pub updated_at: Timestamp,
    /// Its runs, oldest first.
    #[serde(default)]
    pub runs: Vec<EntryId>,
    /// One of its timer runs overlaps another of the user's timer runs, which
    /// usually means two machines recorded the same time while one was offline.
    #[serde(default)]
    pub overlaps: bool,
    /// One of its runs is longer than a day: most likely a timer left running.
    #[serde(default)]
    pub ran_over_a_day: bool,
    /// The run to fix first when the row overlaps or ran over a day: the first of
    /// its runs, in begin order, that overlaps another timer run or is longer than
    /// a day. `None` when nothing is wrong with the row.
    #[serde(default)]
    pub run_to_fix: Option<EntryId>,
}

impl TrackedEntry {
    /// Hours on the clock at `now`: banked time plus whatever the running timer has
    /// added.
    pub fn hours(&self, now: Timestamp) -> f64 {
        match (self.is_running, self.timer_started_at) {
            (true, Some(started)) => self.banked_hours + hours_between(started, now),
            _ => self.banked_hours,
        }
    }

    pub fn target(&self) -> TimerTarget {
        TimerTarget {
            project: self.project.clone(),
            task: self.task.clone(),
            client: self.client.clone(),
        }
    }

    /// What is wrong with the row, in words for a tooltip, or `None` when nothing
    /// is. Both shells show it as it is.
    pub fn warning(&self) -> Option<&'static str> {
        match (self.overlaps, self.ran_over_a_day) {
            (false, false) => None,
            (true, false) => Some("Overlaps another timer"),
            (false, true) => Some("Ran longer than a day"),
            (true, true) => Some("Overlaps another timer and ran longer than a day"),
        }
    }

    /// The address of the edit form, in Kimai's web pages, for the run to fix:
    /// `{server}/en/timesheet/{id}/edit`. `server` is the address the user signed
    /// in with. `None` when nothing needs fixing, or when the run has no Kimai id
    /// yet because it hasn't been sent.
    pub fn fix_address(&self, server: &str) -> Option<String> {
        let id = self.run_to_fix?.server_id()?;
        let server = server_key(server);
        let server = server.strip_suffix("/api").unwrap_or(&server);
        Some(format!("{server}/en/timesheet/{id}/edit"))
    }

    /// Whether `id` names this row: its own id or one of its runs'.
    pub fn is_named_by(&self, id: EntryId) -> bool {
        self.id == id || self.runs.contains(&id)
    }
}

/// Groups `runs` into rows, newest activity first with a running row at the top.
///
/// `context` holds the user's other runs that could overlap these, such as the day
/// before's: they are looked at for overlaps but make no rows. A run longer than a
/// day is marked on its own, so an overlap with something further back is still
/// noticed.
pub fn rows(runs: &[Run], context: &[Run], zone: &TimeZone, now: Timestamp) -> Vec<TrackedEntry> {
    let mut groups: BTreeMap<(CalendarDate, i64, i64, String, bool), Vec<&Run>> = BTreeMap::new();
    for run in runs {
        groups
            .entry((
                run.day(zone),
                run.project.id,
                run.task.id,
                run.notes.clone(),
                run.is_locked,
            ))
            .or_default()
            .push(run);
    }
    let everything: Vec<&Run> = runs.iter().chain(context.iter()).collect();
    let mut rows: Vec<TrackedEntry> = groups
        .into_iter()
        .map(|((day, ..), mut members)| {
            members.sort_by_key(|run| run.begin);
            let first = members[0];
            let running = members.iter().find(|run| run.is_running());
            let banked: f64 = members
                .iter()
                .filter(|run| !run.is_running())
                .map(|run| run.seconds(now))
                .sum::<f64>()
                / 3600.0;
            TrackedEntry {
                id: first.id,
                project: first.project.clone(),
                task: first.task.clone(),
                client: first.client.clone(),
                notes: (!first.notes.is_empty()).then(|| first.notes.clone()),
                spent_date: day,
                banked_hours: banked,
                is_running: running.is_some(),
                timer_started_at: running.map(|run| run.begin),
                is_locked: first.is_locked,
                is_billable: members.iter().any(|run| run.is_billable),
                is_pending: members.iter().any(|run| run.is_pending),
                updated_at: members
                    .iter()
                    .map(|run| run.updated_at)
                    .max()
                    .expect("a row has a run"),
                runs: members.iter().map(|run| run.id).collect(),
                overlaps: members
                    .iter()
                    .any(|run| overlaps_another(run, &everything, now)),
                ran_over_a_day: members.iter().any(|run| ran_over_a_day(run, now)),
                run_to_fix: members
                    .iter()
                    .find(|run| overlaps_another(run, &everything, now) || ran_over_a_day(run, now))
                    .map(|run| run.id),
            }
        })
        .collect();
    rows.sort_by(|lhs, rhs| {
        rhs.is_running
            .cmp(&lhs.is_running)
            .then(rhs.updated_at.cmp(&lhs.updated_at))
    });
    rows
}

fn ran_over_a_day(run: &Run, now: Timestamp) -> bool {
    run.seconds(now) > 24.0 * 3600.0
}

/// Whether timer run `run` shares any time with another of `all`'s timer runs.
fn overlaps_another(run: &Run, all: &[&Run], now: Timestamp) -> bool {
    if run.is_logged {
        return false;
    }
    let end = run.end.unwrap_or(now);
    all.iter().any(|other| {
        other.id != run.id
            && !other.is_logged
            && other.begin < end
            && run.begin < other.end.unwrap_or(now)
    })
}

/// A project and task pair a timer can be started against: what the picker
/// searches and what "resume" resumes.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, uniffi::Record)]
pub struct TimerTarget {
    pub project: Reference,
    pub task: Reference,
    pub client: Option<Reference>,
}

impl TimerTarget {
    pub fn id(&self) -> String {
        format!("{}:{}", self.project.id, self.task.id)
    }

    /// "Client · Project": the project alone is often ambiguous across clients.
    pub fn project_label(&self) -> String {
        project_label(&self.project, self.client.as_ref())
    }
}

fn project_label(project: &Reference, client: Option<&Reference>) -> String {
    match client {
        Some(client) if !client.name.is_empty() => format!("{} · {}", client.name, project.name),
        _ => project.name.clone(),
    }
}

/// A project a timer can be started against, with the tasks available on it.
///
/// The picker lists projects rather than project and task pairs. A project with six
/// tasks was six rows carrying the same second line, which buried how few projects
/// there really are; the task is a choice made within the row instead.
#[derive(Clone, Debug, PartialEq, Eq, Hash, uniffi::Record)]
pub struct ProjectTargets {
    pub project: Reference,
    pub client: Option<Reference>,
    /// Best first, by the same ranking that decides the order of the projects.
    pub tasks: Vec<Reference>,
}

impl ProjectTargets {
    pub fn id(&self) -> i64 {
        self.project.id
    }

    /// "Client · Project", as a timer on it would be labelled.
    pub fn label(&self) -> String {
        project_label(&self.project, self.client.as_ref())
    }

    /// Whether every word of `query` appears, in any case, somewhere in the
    /// project's name, its client's name or one of its tasks' names. A query with
    /// no words matches everything. The apps' search fields share this rule.
    pub fn matches_query(&self, query: &str) -> bool {
        let mut haystack = self.project.name.to_lowercase();
        if let Some(client) = &self.client {
            haystack.push(' ');
            haystack.push_str(&client.name.to_lowercase());
        }
        for task in &self.tasks {
            haystack.push(' ');
            haystack.push_str(&task.name.to_lowercase());
        }
        query
            .to_lowercase()
            .split_whitespace()
            .all(|word| haystack.contains(word))
    }

    /// The pair to start, given whichever task the row is showing.
    pub fn target(&self, task: Reference) -> TimerTarget {
        TimerTarget {
            project: self.project.clone(),
            task,
            client: self.client.clone(),
        }
    }
}

/// Collapses ranked pairs into one entry per project.
///
/// Order is taken from the input on both axes: a project appears where its
/// best-ranked task put it, and its tasks keep the order they were ranked in. So
/// filtering pairs by a query and grouping afterwards leaves the task that matched
/// at the head of its project's list, which is what lets typing a task name still
/// choose that task.
pub fn group_by_project<'a>(
    targets: impl IntoIterator<Item = &'a TimerTarget>,
) -> Vec<ProjectTargets> {
    let mut grouped: Vec<ProjectTargets> = Vec::new();
    for target in targets {
        let index = match grouped
            .iter()
            .position(|group| group.project.id == target.project.id)
        {
            Some(index) => index,
            None => {
                grouped.push(ProjectTargets {
                    project: target.project.clone(),
                    client: target.client.clone(),
                    tasks: Vec::new(),
                });
                grouped.len() - 1
            }
        };
        let tasks = &mut grouped[index].tasks;
        if !tasks.iter().any(|task| task.id == target.task.id) {
            tasks.push(target.task.clone());
        }
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::offset_by;
    use crate::test_support::fixture::{self, at, zone};

    /// A finished timer run on Website and Development with no note, from `from`
    /// to `to` minutes after nine.
    fn run(id: i64, from: f64, to: f64) -> Run {
        Run {
            id: EntryId::Server(id),
            project: Reference::new(fixture::WEBSITE, "Website"),
            task: Reference::new(fixture::DEVELOPMENT, "Development"),
            client: Some(Reference::new(1, "Acme")),
            notes: String::new(),
            begin: at(from),
            end: Some(at(to)),
            is_locked: false,
            is_billable: true,
            is_logged: false,
            is_pending: false,
            updated_at: at(to),
        }
    }

    fn running(id: i64, from: f64) -> Run {
        Run {
            end: None,
            updated_at: at(from),
            ..run(id, from, from)
        }
    }

    /// The same run on another note.
    fn noted(run: Run, notes: &str) -> Run {
        Run {
            notes: notes.to_string(),
            ..run
        }
    }

    fn build(runs: &[Run], context: &[Run], now: f64) -> Vec<TrackedEntry> {
        rows(runs, context, &zone(), at(now))
    }

    mod running_time {
        use super::*;

        fn row(banked: f64, started_at: Option<Timestamp>) -> TrackedEntry {
            let mut row = build(&[run(1, 0.0, 30.0)], &[], 60.0).remove(0);
            row.banked_hours = banked;
            row.is_running = started_at.is_some();
            row.timer_started_at = started_at;
            row
        }

        #[test]
        fn a_running_row_counts_up_from_what_it_banked() {
            let started = at(0.0);
            assert_eq!(
                row(1.0, Some(started)).hours(offset_by(started, 1800.0)),
                1.5
            );
        }

        #[test]
        fn a_stopped_row_holds_still() {
            assert_eq!(row(2.25, None).hours(at(600.0)), 2.25);
        }

        /// Clock changes can put `now` behind the start of the run; a negative
        /// duration in the menu bar would be worse than a stalled one.
        #[test]
        fn a_clock_that_steps_backwards_takes_nothing_off() {
            let started = at(0.0);
            assert_eq!(
                row(1.0, Some(started)).hours(offset_by(started, -600.0)),
                1.0
            );
        }
    }

    mod grouping {
        use super::*;

        #[test]
        fn runs_on_one_project_task_and_note_make_one_row() {
            let found = build(&[run(1, 0.0, 30.0), run(2, 60.0, 90.0)], &[], 120.0);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].runs, [EntryId::Server(1), EntryId::Server(2)]);
            assert_eq!(found[0].banked_hours, 1.0);
        }

        #[test]
        fn another_note_makes_another_row() {
            let found = build(
                &[run(1, 0.0, 30.0), noted(run(2, 60.0, 90.0), "Checkout")],
                &[],
                120.0,
            );
            assert_eq!(found.len(), 2);
            assert!(found.iter().all(|row| row.runs.len() == 1));
        }

        #[test]
        fn another_task_or_project_makes_another_row() {
            let other_task = Run {
                task: Reference::new(fixture::DESIGN, "Design"),
                ..run(2, 60.0, 90.0)
            };
            let other_project = Run {
                project: Reference::new(fixture::SUPPORT, "Support"),
                ..run(3, 100.0, 110.0)
            };
            let found = build(&[run(1, 0.0, 30.0), other_task, other_project], &[], 120.0);
            assert_eq!(found.len(), 3);
        }

        #[test]
        fn another_day_makes_another_row() {
            let yesterday = Run {
                begin: at(-24.0 * 60.0),
                end: Some(at(-23.0 * 60.0)),
                ..run(2, 0.0, 0.0)
            };
            let found = build(&[run(1, 0.0, 30.0), yesterday], &[], 120.0);
            assert_eq!(found.len(), 2);
            let days: Vec<CalendarDate> = found.iter().map(|row| row.spent_date).collect();
            assert!(days.contains(&fixture::today()));
            assert!(days.contains(&fixture::today().adding_days(-1)));
        }

        /// An invoiced run can't be changed, so a new run with the same note is a
        /// row of its own: an action on it never touches what Kimai would refuse.
        #[test]
        fn invoiced_and_open_runs_are_separate_rows() {
            let invoiced = Run {
                is_locked: true,
                ..run(1, 0.0, 30.0)
            };
            let found = build(&[invoiced, run(2, 60.0, 90.0)], &[], 120.0);
            assert_eq!(found.len(), 2);
            let locked: Vec<bool> = found.iter().map(|row| row.is_locked).collect();
            assert!(locked.contains(&true) && locked.contains(&false));
        }

        #[test]
        fn a_row_takes_its_notes_from_its_runs_and_none_when_empty() {
            let found = build(&[noted(run(1, 0.0, 30.0), "Checkout")], &[], 60.0);
            assert_eq!(found[0].notes.as_deref(), Some("Checkout"));
            let found = build(&[run(1, 0.0, 30.0)], &[], 60.0);
            assert_eq!(found[0].notes, None);
        }

        /// The row keeps its identity as runs are added, so an app holding it by id
        /// still finds it.
        #[test]
        fn the_row_id_is_the_oldest_runs_whatever_the_order_given() {
            let found = build(&[run(9, 60.0, 90.0), run(5, 0.0, 30.0)], &[], 120.0);
            assert_eq!(found[0].id, EntryId::Server(5));
            assert_eq!(found[0].runs, [EntryId::Server(5), EntryId::Server(9)]);
        }

        #[test]
        fn a_row_is_named_by_any_of_its_runs() {
            let found = build(&[run(1, 0.0, 30.0), run(2, 60.0, 90.0)], &[], 120.0);
            assert!(found[0].is_named_by(EntryId::Server(1)));
            assert!(found[0].is_named_by(EntryId::Server(2)));
            assert!(!found[0].is_named_by(EntryId::Server(3)));
        }

        #[test]
        fn a_row_is_pending_when_any_run_is() {
            let pending = Run {
                is_pending: true,
                ..run(2, 60.0, 90.0)
            };
            let found = build(&[run(1, 0.0, 30.0), pending], &[], 120.0);
            assert!(found[0].is_pending);
        }

        #[test]
        fn a_running_row_comes_first_then_the_most_recent() {
            let design = Run {
                task: Reference::new(fixture::DESIGN, "Design"),
                ..run(2, 60.0, 90.0)
            };
            let meetings = Run {
                task: Reference::new(fixture::MEETINGS, "Meetings"),
                ..running(3, 100.0)
            };
            let found = build(&[run(1, 0.0, 30.0), design, meetings], &[], 120.0);
            let ids: Vec<EntryId> = found.iter().map(|row| row.id).collect();
            assert_eq!(
                ids,
                [EntryId::Server(3), EntryId::Server(2), EntryId::Server(1)]
            );
        }
    }

    mod hours {
        use super::*;

        /// A finished run is banked; the running one is not, since a running row
        /// adds live elapsed time on top of its banked hours.
        #[test]
        fn banked_hours_count_finished_runs_only() {
            let found = build(&[run(1, 0.0, 30.0), running(2, 60.0)], &[], 120.0);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].banked_hours, 0.5);
            assert!(found[0].is_running);
            assert_eq!(found[0].timer_started_at, Some(at(60.0)));
            assert_eq!(found[0].hours(at(120.0)), 1.5);
        }

        #[test]
        fn a_row_with_no_running_run_has_no_start() {
            let found = build(&[run(1, 0.0, 30.0)], &[], 120.0);
            assert!(!found[0].is_running);
            assert_eq!(found[0].timer_started_at, None);
        }

        /// Kimai files an entry under the day it starts, as a Harvest timer did.
        #[test]
        fn a_run_across_midnight_stays_on_the_day_it_began() {
            // 23:30 to 00:30 in Los Angeles.
            let late = Run {
                begin: at(14.0 * 60.0 + 30.0),
                end: Some(at(15.0 * 60.0 + 30.0)),
                ..run(1, 0.0, 0.0)
            };
            let found = build(&[late], &[], 20.0 * 60.0);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].spent_date, fixture::today());
            assert_eq!(found[0].banked_hours, 1.0);
        }
    }

    mod overlaps {
        use super::*;

        #[test]
        fn runs_that_share_time_are_marked() {
            let found = build(
                &[
                    run(1, 0.0, 60.0),
                    Run {
                        task: Reference::new(fixture::DESIGN, "Design"),
                        ..run(2, 30.0, 90.0)
                    },
                ],
                &[],
                120.0,
            );
            assert!(found.iter().all(|row| row.overlaps));
        }

        #[test]
        fn runs_that_only_touch_are_not() {
            let found = build(&[run(1, 0.0, 30.0), run(2, 30.0, 60.0)], &[], 120.0);
            assert!(!found[0].overlaps);
        }

        #[test]
        fn a_running_run_overlaps_up_to_now() {
            let found = build(&[run(1, 0.0, 60.0), running(2, 30.0)], &[], 120.0);
            assert!(found[0].overlaps);
        }

        #[test]
        fn a_run_alone_does_not_overlap_itself() {
            let found = build(&[run(1, 0.0, 60.0)], &[], 120.0);
            assert!(!found[0].overlaps);
        }

        /// Logging an hour of a meeting while a timer ran is ordinary, so such an
        /// entry is never marked, and doesn't mark the timer either.
        #[test]
        fn time_logged_without_a_timer_is_never_marked() {
            let logged = Run {
                is_logged: true,
                task: Reference::new(fixture::MEETINGS, "Meetings"),
                ..run(2, 15.0, 45.0)
            };
            let found = build(&[run(1, 0.0, 60.0), logged], &[], 120.0);
            assert_eq!(found.len(), 2);
            assert!(found.iter().all(|row| !row.overlaps));
        }

        /// A run from the evening before can reach into this morning. It makes no
        /// row on today's list, but it is looked at.
        #[test]
        fn the_day_before_is_looked_at_but_makes_no_rows() {
            // 23:00 the evening before until half past nine.
            let late = Run {
                begin: at(-10.0 * 60.0),
                end: Some(at(30.0)),
                ..run(2, 0.0, 0.0)
            };
            let found = build(&[run(1, 0.0, 60.0)], &[late], 120.0);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].runs, [EntryId::Server(1)]);
            assert!(found[0].overlaps);
        }

        #[test]
        fn context_that_ends_before_the_day_marks_nothing() {
            let early = Run {
                begin: at(-120.0),
                end: Some(at(-60.0)),
                ..run(2, 0.0, 0.0)
            };
            let found = build(&[run(1, 0.0, 60.0)], &[early], 120.0);
            assert!(!found[0].overlaps);
        }

        /// One row's runs overlap one another when a second machine recorded the
        /// same time; the row is marked, since it is the row to fix.
        #[test]
        fn runs_of_one_row_can_overlap_each_other() {
            let found = build(&[run(1, 0.0, 60.0), run(2, 30.0, 90.0)], &[], 120.0);
            assert_eq!(found.len(), 1);
            assert!(found[0].overlaps);
        }

        #[test]
        fn a_row_with_nothing_wrong_has_no_run_to_fix() {
            let found = build(&[run(1, 0.0, 60.0), run(2, 70.0, 90.0)], &[], 120.0);
            assert_eq!(found[0].run_to_fix, None);
            assert_eq!(found[0].fix_address("https://kimai.example"), None);
        }

        /// The first run in begin order that overlaps something, whatever order
        /// the runs arrive in.
        #[test]
        fn the_run_to_fix_is_the_first_overlapping_one_in_begin_order() {
            let found = build(
                &[
                    run(3, 80.0, 100.0),
                    run(2, 30.0, 90.0),
                    run(1, 0.0, 60.0),
                    run(4, 110.0, 115.0),
                ],
                &[],
                120.0,
            );
            assert_eq!(found[0].run_to_fix, Some(EntryId::Server(1)));
        }

        #[test]
        fn a_run_over_a_day_is_the_one_to_fix_when_nothing_overlaps() {
            let found = build(
                &[run(1, 0.0, 10.0), run(2, 60.0, 26.0 * 60.0 + 60.0)],
                &[],
                30.0 * 60.0,
            );
            assert!(found[0].ran_over_a_day);
            assert_eq!(found[0].run_to_fix, Some(EntryId::Server(2)));
        }

        #[test]
        fn the_warning_says_which_problem() {
            let overlapping = build(&[run(1, 0.0, 60.0), run(2, 30.0, 90.0)], &[], 120.0);
            assert_eq!(overlapping[0].warning(), Some("Overlaps another timer"));
            let long = build(&[run(1, 0.0, 26.0 * 60.0)], &[], 30.0 * 60.0);
            assert_eq!(long[0].warning(), Some("Ran longer than a day"));
            let both = build(
                &[run(1, 0.0, 26.0 * 60.0), run(2, 60.0, 90.0)],
                &[],
                30.0 * 60.0,
            );
            assert_eq!(
                both[0].warning(),
                Some("Overlaps another timer and ran longer than a day")
            );
            assert_eq!(build(&[run(1, 0.0, 60.0)], &[], 120.0)[0].warning(), None);
        }

        #[test]
        fn the_fix_address_is_the_edit_form_of_that_run() {
            let found = build(&[run(7, 0.0, 60.0), run(9, 30.0, 90.0)], &[], 120.0);
            assert_eq!(
                found[0]
                    .fix_address("https://kimai.example:8447/")
                    .as_deref(),
                Some("https://kimai.example:8447/en/timesheet/7/edit")
            );
        }

        /// A run made offline has only a local id, so Kimai has no form for it.
        #[test]
        fn a_run_not_yet_sent_has_no_address() {
            let local = Run {
                id: EntryId::Local(Uuid::nil()),
                ..run(1, 0.0, 60.0)
            };
            let found = build(&[local, run(2, 30.0, 90.0)], &[], 120.0);
            assert_eq!(found[0].run_to_fix, Some(EntryId::Local(Uuid::nil())));
            assert_eq!(found[0].fix_address("https://kimai.example"), None);
        }
    }

    mod forgotten_timers {
        use super::*;

        #[test]
        fn a_run_longer_than_a_day_is_marked() {
            let found = build(&[run(1, 0.0, 25.0 * 60.0)], &[], 26.0 * 60.0);
            assert!(found[0].ran_over_a_day);
        }

        #[test]
        fn a_running_run_is_counted_up_to_now() {
            assert!(!build(&[running(1, 0.0)], &[], 23.0 * 60.0)[0].ran_over_a_day);
            assert!(build(&[running(1, 0.0)], &[], 25.0 * 60.0)[0].ran_over_a_day);
        }

        #[test]
        fn an_ordinary_run_is_not() {
            assert!(!build(&[run(1, 0.0, 8.0 * 60.0)], &[], 600.0)[0].ran_over_a_day);
        }
    }

    mod project_search {
        use super::*;

        fn project(name: &str, client: &str, tasks: &[&str]) -> ProjectTargets {
            ProjectTargets {
                project: Reference::new(1, name),
                client: Some(Reference::new(2, client)),
                tasks: tasks
                    .iter()
                    .enumerate()
                    .map(|(id, task)| Reference::new(id as i64, *task))
                    .collect(),
            }
        }

        #[test]
        fn finds_a_project_by_any_of_its_words() {
            let store = project("Online Store", "123 Industries", &["Programming"]);
            assert!(store.matches_query(""));
            assert!(store.matches_query("store"));
            assert!(store.matches_query("Industries prog"));
            assert!(!store.matches_query("design"));
        }
    }

    mod project_grouping {
        use super::*;

        fn target(project: i64, project_name: &str, task: i64, task_name: &str) -> TimerTarget {
            TimerTarget {
                project: Reference::new(project, project_name),
                task: Reference::new(task, task_name),
                client: Some(Reference::new(900 + project, format!("Client {project}"))),
            }
        }

        fn names(references: &[Reference]) -> Vec<&str> {
            references
                .iter()
                .map(|reference| reference.name.as_str())
                .collect()
        }

        /// The picker shows one row per project, so the pairs have to collapse
        /// without losing the ranking that put them in this order.
        #[test]
        fn groups_in_ranked_order() {
            let targets = [
                target(2, "Second", 20, "Programming"),
                target(1, "First", 10, "Design"),
                target(2, "Second", 21, "QA"),
                target(1, "First", 11, "Research"),
            ];
            let grouped = group_by_project(&targets);
            let projects: Vec<&str> = grouped
                .iter()
                .map(|group| group.project.name.as_str())
                .collect();
            assert_eq!(projects, ["Second", "First"]);
            assert_eq!(names(&grouped[0].tasks), ["Programming", "QA"]);
            assert_eq!(names(&grouped[1].tasks), ["Design", "Research"]);
            assert_eq!(grouped[0].client.as_ref().unwrap().name, "Client 2");
        }

        #[test]
        fn dedupes_tasks() {
            let targets = [
                target(1, "First", 10, "Design"),
                target(1, "First", 10, "Design"),
                target(1, "First", 11, "Research"),
            ];
            let grouped = group_by_project(&targets);
            assert_eq!(grouped.len(), 1);
            assert_eq!(names(&grouped[0].tasks), ["Design", "Research"]);
        }

        #[test]
        fn identified_by_project() {
            let grouped = group_by_project(&[target(1, "First", 10, "Design")]);
            assert_eq!(grouped[0].id(), 1);
            assert_eq!(grouped[0].target(Reference::new(10, "Design")).id(), "1:10");
        }
    }
}
