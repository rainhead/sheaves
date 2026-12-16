//! A typed client for Kimai 2.75's JSON API, the time-tracking server Sheaves is
//! moving to from Harvest. `docs/kimai-port.md` says how Sheaves uses it.
//!
//! The client shares its transport seam with the Harvest client
//! ([`crate::client::Transport`]), so tests answer requests without a server.

mod client;
mod models;

pub use client::{
    Change, Credentials, KimaiClient, NewTimesheet, ServerError, TimesheetQuery, TimesheetUpdate,
    server_key,
};
pub(crate) use models::parse_time;
pub use models::{
    Activity, Customer, EntryRef, MetaField, Preference, Project, Timesheet, TimesheetConfig, User,
    timer_targets,
};

/// The custom fields Sheaves keeps on a timesheet. The Sheaves plugin on the server
/// defines them.
pub mod fields {
    /// What the other machines are doing: the presence board of a running entry.
    pub const PRESENCE: &str = "sheaves_presence";
    /// The local id the app gave an entry before the server had one. The plugin
    /// fills it from the `X-Sheaves-Create-Id` request header.
    pub const CREATE_ID: &str = "sheaves_create_id";
    /// The ids of the last 100 updates and stops the changes endpoint applied to
    /// the entry, as a JSON array, oldest first. Only the server reads it.
    pub const CHANGES: &str = "sheaves_changes";
    /// Who set the entry's end, as `{"machine": "ab12", "end": "<UTC instant>"}`;
    /// read it with [`Timesheet::sheaves_end`](super::Timesheet::sheaves_end).
    pub const END: &str = "sheaves_end";
    /// The id the entry had in Harvest, for imported history.
    pub const HARVEST_ID: &str = "harvest_id";
}

/// The request header that carries a create's local id.
pub const CREATE_ID_HEADER: &str = "X-Sheaves-Create-Id";

/// The header the Sheaves plugin's changes endpoint answers with: `yes` when the
/// change was applied now, `no` when it had been applied before, and `conflict`
/// when a stop found the entry's end no longer what the stop was decided from.
pub const APPLIED_HEADER: &str = "X-Sheaves-Applied";

/// The header on every answer the Sheaves plugin's changes endpoint gives, refusals
/// included, with the value `1`. An answer without it came from something else,
/// such as Kimai's router when the plugin isn't loaded, and says nothing about the
/// change.
pub const ENDPOINT_HEADER: &str = "X-Sheaves-Endpoint";

/// What the changes endpoint did with a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// This request applied it.
    Now,
    /// An earlier request applied it; nothing changed now.
    Before,
    /// A stop that was not applied, because the entry's end is no longer the one
    /// the stop was decided from. Nothing changed; the reply is the entry as it is.
    Conflict,
}

#[cfg(test)]
mod tests;
