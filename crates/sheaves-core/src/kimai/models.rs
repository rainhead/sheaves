//! What Kimai's API returns, decoded into the parts Sheaves uses.

use jiff::Timestamp;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

use crate::calendar_date::Weekday;
use crate::models::Reference;
use crate::tracked_entry::TimerTarget;

// MARK: Times

/// Kimai writes a time as `2026-12-15T09:00:00-0800`: the offset has no colon, which
/// RFC 3339 would require. Both spellings are accepted, and only the instant is kept.
pub(crate) fn parse_time(text: &str) -> Result<Timestamp, String> {
    if let Ok(timestamp) = text.parse::<Timestamp>() {
        return Ok(timestamp);
    }
    jiff::fmt::strtime::parse("%Y-%m-%dT%H:%M:%S%z", text)
        .and_then(|parsed| parsed.to_timestamp())
        .map_err(|error| format!("‘{text}’ is not a time: {error}"))
}

/// A time as the API accepts it for a write: a UTC instant with `Z` and whole
/// seconds, such as `2026-12-15T17:00:00Z`. Kimai keeps no fractions of a second.
pub(crate) fn format_time(time: Timestamp) -> String {
    // `as_second` truncates toward zero, so before 1970 a fraction needs one more
    // second taken off to drop it rather than round up.
    let whole = time.as_second() - i64::from(time.subsec_nanosecond() < 0);
    Timestamp::from_second(whole)
        .expect("a whole second of a valid timestamp is valid")
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn time_field<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_time(&text).map_err(D::Error::custom)
}

fn optional_time_field<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Timestamp>, D::Error> {
    match Option::<String>::deserialize(deserializer)? {
        Some(text) => parse_time(&text).map(Some).map_err(D::Error::custom),
        None => Ok(None),
    }
}

// MARK: Lenient fields

/// A record that Kimai names by id in a list and spells out in full elsewhere (for
/// example `GET timesheets` against `GET timesheets/active`). Whichever form came,
/// the id is kept, and the name when the record was spelled out.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EntryRef {
    pub id: i64,
    pub name: Option<String>,
}

impl<'de> Deserialize<'de> for EntryRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Either {
            Id(i64),
            Full { id: i64, name: Option<String> },
        }
        Ok(match Either::deserialize(deserializer)? {
            Either::Id(id) => EntryRef { id, name: None },
            Either::Full { id, name } => EntryRef { id, name },
        })
    }
}

fn id_field<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    Ok(EntryRef::deserialize(deserializer)?.id)
}

fn optional_id_field<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    Ok(Option::<EntryRef>::deserialize(deserializer)?.map(|entry| entry.id))
}

/// A text field where Kimai may send null; null reads as empty.
fn text_or_empty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// Kimai sends preference values as text, or null; read a number or a flag as its
/// text too, rather than fail the whole user.
fn lenient_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(text) => Some(text),
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    })
}

fn yes() -> bool {
    true
}

// MARK: The user

/// A name and value pair from the user's preferences.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Preference {
    pub name: String,
    #[serde(default, deserialize_with = "lenient_text")]
    pub value: Option<String>,
}

/// The signed-in user, from `GET users/me`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct User {
    pub id: i64,
    pub username: String,
    #[serde(default)]
    pub alias: Option<String>,
    /// An IANA zone name such as `America/Los_Angeles`. Kimai files an entry under
    /// the day it starts on in this zone.
    #[serde(default)]
    pub timezone: String,
    #[serde(default)]
    pub preferences: Vec<Preference>,
}

impl User {
    /// What to call the user: the alias when they set one.
    pub fn display_name(&self) -> &str {
        self.alias
            .as_deref()
            .filter(|alias| !alias.is_empty())
            .unwrap_or(&self.username)
    }

    /// The text of the named preference, if the user has it and it isn't null.
    pub fn preference(&self, name: &str) -> Option<&str> {
        self.preferences
            .iter()
            .find(|preference| preference.name == name)
            .and_then(|preference| preference.value.as_deref())
    }

    /// The `first_weekday` preference, read as one of the days the core's calendar
    /// can start a week on. `None` for any other day, or when the preference is
    /// missing: the caller picks a default.
    pub fn first_weekday(&self) -> Option<Weekday> {
        match self
            .preference("first_weekday")?
            .to_ascii_lowercase()
            .as_str()
        {
            "monday" => Some(Weekday::Monday),
            "sunday" => Some(Weekday::Sunday),
            "saturday" => Some(Weekday::Saturday),
            _ => None,
        }
    }

    /// The hours the user is expected to work in a week, in seconds: the seven
    /// `work_monday` to `work_sunday` preferences added together. A missing or
    /// non-numeric day counts as zero. Kimai leaves these out unless the user may
    /// read their own contract (the permission `contract_other_profile`).
    pub fn weekly_capacity_seconds(&self) -> i64 {
        [
            "work_monday",
            "work_tuesday",
            "work_wednesday",
            "work_thursday",
            "work_friday",
            "work_saturday",
            "work_sunday",
        ]
        .iter()
        .filter_map(|name| self.preference(name))
        .filter_map(|text| text.trim().parse::<i64>().ok())
        .sum()
    }
}

/// The server's timesheet settings, from `GET config/timesheet`. Sheaves needs one
/// running entry at most, entries that end in the future, and overlapping entries.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimesheetConfig {
    #[serde(default)]
    pub tracking_mode: String,
    /// How many entries may run at once; zero means no limit.
    #[serde(default)]
    pub active_entries_hard_limit: i64,
    #[serde(default)]
    pub is_allow_future_times: bool,
    #[serde(default)]
    pub is_allow_overlapping: bool,
}

// MARK: What a timer runs against

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Customer {
    pub id: i64,
    pub name: String,
    /// An ISO 4217 code such as `USD`.
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default = "yes")]
    pub visible: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: i64,
    pub name: String,
    /// The customer's id.
    #[serde(deserialize_with = "id_field")]
    pub customer: i64,
    #[serde(default = "yes")]
    pub visible: bool,
    /// Whether activities that belong to no project can be used here too.
    #[serde(default)]
    pub global_activities: bool,
    /// The money budget, in the customer's currency; zero means none. Left out of
    /// the response unless the user may read budgets (`budget_project`).
    #[serde(default)]
    pub budget: f64,
    /// The time budget in seconds; zero means none. Left out unless the user may
    /// read it (`time_project`).
    #[serde(default)]
    pub time_budget: i64,
    /// `None` for a budget for all time, `Some("month")` for one that renews monthly.
    #[serde(default)]
    pub budget_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Activity {
    pub id: i64,
    pub name: String,
    /// The project's id, or `None` for a global activity.
    #[serde(default, deserialize_with = "optional_id_field")]
    pub project: Option<i64>,
    #[serde(default = "yes")]
    pub visible: bool,
}

/// Everything a timer can run against, as the core's [`TimerTarget`]s. Kimai's
/// activity is Sheaves' task, and Kimai's customer is Sheaves' client.
///
/// A project under a hidden customer is left out even when the project and its
/// activity are visible, because Kimai refuses a new entry there. The hidden
/// records stay in the catalog, which names old entries.
///
/// Each visible project gets its own visible activities first, then, when it
/// allows them, every visible global activity. Projects and activities keep the
/// order Kimai listed them in.
pub fn timer_targets(
    customers: &[Customer],
    projects: &[Project],
    activities: &[Activity],
) -> Vec<TimerTarget> {
    let mut targets = Vec::new();
    for project in projects.iter().filter(|project| project.visible) {
        let customer = customers
            .iter()
            .find(|customer| customer.id == project.customer);
        if customer.is_some_and(|customer| !customer.visible) {
            continue;
        }
        let client = customer.map(|customer| Reference::new(customer.id, customer.name.clone()));
        let own = activities
            .iter()
            .filter(|activity| activity.visible && activity.project == Some(project.id));
        let global = activities
            .iter()
            .filter(|activity| activity.visible && activity.project.is_none())
            .filter(|_| project.global_activities);
        for activity in own.chain(global) {
            targets.push(TimerTarget {
                project: Reference::new(project.id, project.name.clone()),
                task: Reference::new(activity.id, activity.name.clone()),
                client: client.clone(),
            });
        }
    }
    targets
}

// MARK: Timesheets

/// One of a timesheet's custom fields.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct MetaField {
    pub name: String,
    #[serde(default, deserialize_with = "lenient_text")]
    pub value: Option<String>,
}

/// One run of a timer. Sheaves' day view adds the day's entries into rows.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Timesheet {
    pub id: i64,
    #[serde(deserialize_with = "time_field")]
    pub begin: Timestamp,
    /// `None` while the timer runs.
    #[serde(default, deserialize_with = "optional_time_field")]
    pub end: Option<Timestamp>,
    /// Seconds; zero while the timer runs.
    #[serde(default)]
    pub duration: i64,
    #[serde(default, deserialize_with = "text_or_empty")]
    pub description: String,
    /// The user's id.
    #[serde(deserialize_with = "id_field")]
    pub user: i64,
    pub project: EntryRef,
    pub activity: EntryRef,
    /// True once the entry is invoiced (Kimai calls this exported). Kimai then
    /// refuses to change it.
    #[serde(default)]
    pub exported: bool,
    #[serde(default)]
    pub billable: bool,
    /// What the entry earns. Left out unless the user may read it
    /// (`view_rate_own_timesheet`).
    #[serde(default)]
    pub rate: Option<f64>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, rename = "metaFields")]
    pub meta_fields: Vec<MetaField>,
}

impl Timesheet {
    pub fn is_running(&self) -> bool {
        self.end.is_none()
    }

    /// The value of the custom field `name`. `None` when the entry has no such
    /// field, or its value is null or empty: an empty value is how a field is
    /// cleared (see [`crate::kimai::KimaiClient::set_meta`]).
    pub fn meta(&self, name: &str) -> Option<&str> {
        self.meta_fields
            .iter()
            .find(|field| field.name == name)
            .and_then(|field| field.value.as_deref())
            .filter(|value| !value.is_empty())
    }

    /// Who last set this entry's end through the changes endpoint, and what end
    /// they set: the machine id and the end. `None` when the field is absent, or
    /// its text can't be read, which is taken as nobody having recorded one.
    /// Compare the end with [`Timesheet::end`]: a later edit elsewhere leaves
    /// the field behind, and the two then differ.
    pub fn sheaves_end(&self) -> Option<(String, Timestamp)> {
        let value: serde_json::Value = serde_json::from_str(self.meta(super::fields::END)?).ok()?;
        let machine = value.get("machine")?.as_str()?.to_string();
        let end = parse_time(value.get("end")?.as_str()?).ok()?;
        Some((machine, end))
    }
}
