//! A typed client for Kimai 2.75's JSON API, the time-tracking server Sheaves is
//! moving to from Harvest. `docs/kimai-port.md` says how Sheaves uses it.
//!
//! The client shares its transport seam with the Harvest client
//! ([`crate::client::Transport`]), so tests answer requests without a server.

mod client;
mod models;

pub use client::{
    Credentials, KimaiClient, NewTimesheet, ServerError, TimesheetQuery, TimesheetUpdate,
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
    /// The id the entry had in Harvest, for imported history.
    pub const HARVEST_ID: &str = "harvest_id";
}

/// The request header that carries a create's local id.
pub const CREATE_ID_HEADER: &str = "X-Sheaves-Create-Id";

/// The header the Sheaves plugin's changes endpoint answers with: `yes` when the
/// change was applied now, `no` when it had been applied before.
pub const APPLIED_HEADER: &str = "X-Sheaves-Applied";

/// Whether a change sent to the Sheaves plugin was applied by this request or
/// by an earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Now,
    Before,
}

#[cfg(test)]
mod tests;
