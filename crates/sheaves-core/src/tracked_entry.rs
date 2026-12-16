//! Time entries as Sheaves shows them, and the project and task pairs a timer can
//! run against.
//!
//! Kimai keeps each run of a timer as its own entry, with a start and an end. The
//! day view shows rows instead: the day's runs on one project and task with one
//! note, added up, as Harvest showed a day's entry. A [`Run`] is one Kimai entry
//! as the tracker holds it; a [`TrackedEntry`] is a row, built from runs by
//! [`rows`]. The queue and presence deal in runs; the apps in rows.

use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::calendar_date::CalendarDate;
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
                ran_over_a_day: members.iter().any(|run| run.seconds(now) > 24.0 * 3600.0),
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
