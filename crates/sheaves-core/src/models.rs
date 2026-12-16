//! Small types and helpers the rest of the core shares.

use jiff::Timestamp;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// A record named by its id and name: a project, a task (Kimai's activity) or a
/// client (Kimai's customer).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, uniffi::Record)]
pub struct Reference {
    pub id: i64,
    pub name: String,
}

impl Reference {
    pub fn new(id: i64, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
        }
    }
}

/// Hours from `from` to `to`, never negative, so a clock that steps backwards
/// cannot take time off an entry.
pub(crate) fn hours_between(from: Timestamp, to: Timestamp) -> f64 {
    seconds_between(from, to).max(0.0) / 3600.0
}

/// Signed seconds from `from` to `to`.
pub(crate) fn seconds_between(from: Timestamp, to: Timestamp) -> f64 {
    (to.as_nanosecond() - from.as_nanosecond()) as f64 / 1e9
}

/// `instant` moved by `seconds`, which may be fractional or negative.
pub(crate) fn offset_by(instant: Timestamp, seconds: f64) -> Timestamp {
    let nanos = instant
        .as_nanosecond()
        .saturating_add((seconds * 1e9).round() as i128);
    // Past the end of the calendar, the latest time there is, not a panic: the
    // callers clamp to a day.
    Timestamp::from_nanosecond(nanos).unwrap_or(if seconds > 0.0 {
        Timestamp::MAX
    } else {
        Timestamp::MIN
    })
}

/// Decodes `data`, describing a failure by the path to the field that caused it.
/// serde's own message omits the path, which is the useful part.
pub(crate) fn decode_described<T: DeserializeOwned>(data: &[u8]) -> Result<T, String> {
    let mut deserializer = serde_json::Deserializer::from_slice(data);
    serde_path_to_error::deserialize(&mut deserializer)
        .map_err(|error| describe(error.path().to_string(), error.inner(), None))
}

fn describe(path: String, error: &serde_json::Error, prefix: Option<&str>) -> String {
    let path = match (prefix, path.as_str()) {
        (Some(prefix), ".") => prefix.to_string(),
        (Some(prefix), path) if path.starts_with('[') => format!("{prefix}{path}"),
        (Some(prefix), path) => format!("{prefix}.{path}"),
        (None, ".") => "the top level".to_string(),
        (None, path) => path.to_string(),
    };
    // serde_json appends " at line L column C", which says nothing to a reader.
    let message = error.to_string();
    let message = message
        .split(" at line ")
        .next()
        .unwrap_or(&message)
        .to_string();
    format!("{message} at {path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wildly large number of seconds, such as a hand-typed duration, must give
    /// the end of the calendar and not overflow while adding.
    #[test]
    fn offset_by_clamps_to_the_ends_of_the_calendar() {
        let now: Timestamp = "2026-08-29T08:00:00Z".parse().unwrap();
        assert_eq!(offset_by(now, 1e30), Timestamp::MAX);
        assert_eq!(offset_by(now, -1e30), Timestamp::MIN);
        assert_eq!(offset_by(Timestamp::MAX, 1e30), Timestamp::MAX);
    }
}
