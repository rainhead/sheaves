//! A Kimai server held in memory, answering the part of the API Sheaves uses.
//!
//! The sync's correctness depends on how the server behaves, not only on what the
//! client sends: Kimai stops the running timer at its own clock when another
//! starts, refuses an end before its start, and refuses changes to invoiced
//! entries. So the tests run against this rather than against scripted replies,
//! and two trackers can share one to act out what happens between two machines.
//! The demo account serves from it too.
//!
//! It copies Kimai 2.75 where Sheaves depends on it, and nothing more. Its record
//! of each request lets a test assert what was sent as well as what the server
//! ended up holding.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde_json::{Value, json};

use crate::clock::Clock;
use crate::kimai::ServerError;
use crate::kimai::{CREATE_ID_HEADER, fields};
use crate::transport::{Method, Request, Response, Transport};

/// A timesheet as the fake server keeps it.
#[derive(Clone, Debug, PartialEq)]
pub struct FakeTimesheet {
    pub id: i64,
    pub user: i64,
    pub project: i64,
    pub activity: i64,
    pub begin: Timestamp,
    pub end: Option<Timestamp>,
    pub description: String,
    pub exported: bool,
    pub billable: bool,
    pub tags: Vec<String>,
    /// Custom fields by name.
    pub meta: BTreeMap<String, String>,
}

impl FakeTimesheet {
    pub fn is_running(&self) -> bool {
        self.end.is_none()
    }

    pub fn meta(&self, name: &str) -> Option<&str> {
        self.meta
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }
}

#[derive(Clone, Debug)]
pub struct FakeUser {
    pub id: i64,
    pub username: String,
    pub alias: Option<String>,
    pub timezone: String,
    /// Kimai's preferences, by name, as text.
    pub preferences: Vec<(String, String)>,
    pub token: String,
}

#[derive(Clone, Debug)]
pub struct FakeCustomer {
    pub id: i64,
    pub name: String,
    pub currency: String,
    pub visible: bool,
}

#[derive(Clone, Debug)]
pub struct FakeProject {
    pub id: i64,
    pub name: String,
    pub customer: i64,
    pub visible: bool,
    pub global_activities: bool,
    /// Money.
    pub budget: f64,
    /// Seconds.
    pub time_budget: i64,
    /// `None` for a budget over the project's life, or `"month"`.
    pub budget_type: Option<String>,
    pub hourly_rate: f64,
}

#[derive(Clone, Debug)]
pub struct FakeActivity {
    pub id: i64,
    pub name: String,
    /// `None` for an activity every project with global activities offers.
    pub project: Option<i64>,
    pub visible: bool,
}

/// A request as the fake server received it.
#[derive(Clone, Debug)]
pub struct FakeCall {
    pub method: Method,
    /// The path under `/api/`, such as `timesheets/12`.
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Value,
    pub create_id: Option<String>,
}

impl FakeCall {
    pub fn is(&self, method: Method, path: &str) -> bool {
        self.method == method && self.path == path
    }

    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// What the fake server does with a request that matches a [`Fault`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultKind {
    /// Does nothing and answers with this status.
    Refuse(u16),
    /// Carries the request out, then fails as a dropped connection would: the
    /// client can't tell whether it landed.
    LoseReply,
    /// Fails as a dropped connection would, without carrying it out.
    Unreachable,
}

#[derive(Clone, Debug)]
struct Fault {
    method: Method,
    /// Matched against the start of the path.
    path_prefix: String,
    kind: FaultKind,
    /// How many more requests this applies to.
    remaining: usize,
}

#[derive(Default)]
struct FakeState {
    users: Vec<FakeUser>,
    customers: Vec<FakeCustomer>,
    projects: Vec<FakeProject>,
    activities: Vec<FakeActivity>,
    timesheets: BTreeMap<i64, FakeTimesheet>,
    tags: Vec<String>,
    next_id: i64,
    calls: Vec<FakeCall>,
    faults: Vec<Fault>,
    /// Set to make the server answer as one without the Sheaves plugin.
    plugin_missing: bool,
}

pub struct FakeKimai {
    state: Mutex<FakeState>,
    clock: Arc<dyn Clock>,
    offline: AtomicBool,
}

/// The token of the user a fresh fake server is made with.
pub const FAKE_TOKEN: &str = "fake-token-for-tests";

impl FakeKimai {
    /// An empty server with one user, `pat`, in Los Angeles, working seven hours a
    /// day Monday to Friday, whose token is [`FAKE_TOKEN`].
    pub fn new(clock: Arc<dyn Clock>) -> Arc<Self> {
        let work_day = "25200".to_string();
        let mut preferences = vec![("first_weekday".to_string(), "monday".to_string())];
        for day in ["monday", "tuesday", "wednesday", "thursday", "friday"] {
            preferences.push((format!("work_{day}"), work_day.clone()));
        }
        for day in ["saturday", "sunday"] {
            preferences.push((format!("work_{day}"), "0".to_string()));
        }
        let state = FakeState {
            users: vec![FakeUser {
                id: 2,
                username: "pat".to_string(),
                alias: Some("Pat Example".to_string()),
                timezone: "America/Los_Angeles".to_string(),
                preferences,
                token: FAKE_TOKEN.to_string(),
            }],
            next_id: 1,
            ..FakeState::default()
        };
        Arc::new(Self {
            state: Mutex::new(state),
            clock,
            offline: AtomicBool::new(false),
        })
    }

    /// Moves the first user to time zone `zone`, an IANA name.
    pub fn set_time_zone(&self, zone: &str) {
        self.state.lock().unwrap().users[0].timezone = zone.to_string();
    }

    pub fn user_id(&self) -> i64 {
        self.state.lock().unwrap().users[0].id
    }

    pub fn add_user(&self, user: FakeUser) {
        self.state.lock().unwrap().users.push(user);
    }

    pub fn add_customer(&self, customer: FakeCustomer) {
        self.state.lock().unwrap().customers.push(customer);
    }

    pub fn add_project(&self, project: FakeProject) {
        self.state.lock().unwrap().projects.push(project);
    }

    pub fn add_activity(&self, activity: FakeActivity) {
        self.state.lock().unwrap().activities.push(activity);
    }

    pub fn set_project_visible(&self, project: i64, visible: bool) {
        let mut state = self.state.lock().unwrap();
        if let Some(found) = state
            .projects
            .iter_mut()
            .find(|candidate| candidate.id == project)
        {
            found.visible = visible;
        }
    }

    /// Adds a timesheet directly, as another client or the web UI would have, and
    /// returns its id. Nothing else is stopped.
    pub fn insert(&self, mut timesheet: FakeTimesheet) -> i64 {
        let mut state = self.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        timesheet.id = id;
        state.timesheets.insert(id, timesheet);
        id
    }

    /// Changes a timesheet directly, as the web UI would.
    pub fn edit(&self, id: i64, change: impl FnOnce(&mut FakeTimesheet)) {
        let mut state = self.state.lock().unwrap();
        if let Some(timesheet) = state.timesheets.get_mut(&id) {
            change(timesheet);
        }
    }

    pub fn timesheet(&self, id: i64) -> Option<FakeTimesheet> {
        self.state.lock().unwrap().timesheets.get(&id).cloned()
    }

    pub fn timesheets(&self) -> Vec<FakeTimesheet> {
        self.state
            .lock()
            .unwrap()
            .timesheets
            .values()
            .cloned()
            .collect()
    }

    pub fn running(&self) -> Vec<FakeTimesheet> {
        self.timesheets()
            .into_iter()
            .filter(FakeTimesheet::is_running)
            .collect()
    }

    /// The names of the tags that exist on the server.
    pub fn tags(&self) -> Vec<String> {
        self.state.lock().unwrap().tags.clone()
    }

    pub fn calls(&self) -> Vec<FakeCall> {
        self.state.lock().unwrap().calls.clone()
    }

    /// The requests that changed something: every method but GET.
    pub fn writes(&self) -> Vec<FakeCall> {
        self.calls()
            .into_iter()
            .filter(|call| call.method != Method::Get)
            .collect()
    }

    /// The creates sent through `POST sheaves/changes`, in order. Each call's body
    /// is the create's own fields (project, activity, begin, end, description,
    /// tags) with the change's `id` added.
    pub fn creates(&self) -> Vec<FakeCall> {
        self.writes()
            .into_iter()
            .filter(|call| call.is(Method::Post, "sheaves/changes"))
            .filter_map(|mut call| {
                let mut fields = call.body.get("create")?.clone();
                fields["id"] = call.body["id"].clone();
                call.body = fields;
                Some(call)
            })
            .collect()
    }

    pub fn forget_calls(&self) {
        self.state.lock().unwrap().calls.clear();
    }

    pub fn go_offline(&self) {
        self.offline.store(true, Ordering::SeqCst);
    }

    pub fn come_online(&self) {
        self.offline.store(false, Ordering::SeqCst);
    }

    /// Makes the next `times` requests of `method` whose path starts with
    /// `path_prefix` fail as `kind` says.
    pub fn fault(&self, method: Method, path_prefix: &str, kind: FaultKind, times: usize) {
        self.state.lock().unwrap().faults.push(Fault {
            method,
            path_prefix: path_prefix.to_string(),
            kind,
            remaining: times,
        });
    }

    /// Makes the changes endpoint answer as Kimai's router does when the Sheaves
    /// plugin isn't loaded: a bare 404, without the plugin's mark. `true` loads it
    /// again.
    pub fn set_plugin_loaded(&self, loaded: bool) {
        self.state.lock().unwrap().plugin_missing = !loaded;
    }

    fn zone_of(user: &FakeUser) -> TimeZone {
        TimeZone::get(&user.timezone).unwrap_or(TimeZone::UTC)
    }

    // MARK: Answering

    fn answer(&self, request: &Request) -> Result<Response, ServerError> {
        let path = request
            .url
            .path()
            .split_once("/api/")
            .map(|(_, rest)| rest.trim_end_matches('/').to_string())
            .unwrap_or_default();
        let query: Vec<(String, String)> = request
            .url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        let body: Value = request
            .body
            .as_deref()
            .and_then(|bytes| serde_json::from_slice(bytes).ok())
            .unwrap_or(Value::Null);
        let create_id = request.header(CREATE_ID_HEADER).map(str::to_string);
        let call = FakeCall {
            method: request.method,
            path: path.clone(),
            query,
            body,
            create_id,
        };

        let mut state = self.state.lock().unwrap();
        state.calls.push(call.clone());

        let fault = state
            .faults
            .iter_mut()
            .find(|fault| {
                fault.remaining > 0
                    && fault.method == call.method
                    && call.path.starts_with(&fault.path_prefix)
            })
            .map(|fault| {
                fault.remaining -= 1;
                fault.kind
            });
        state.faults.retain(|fault| fault.remaining > 0);
        match fault {
            Some(FaultKind::Refuse(status)) => {
                let mut response = reply(status, json!({"code": status, "message": "Refused"}));
                // A refusal by the plugin carries its mark, like any answer of it.
                if call.path == "sheaves/changes" {
                    response
                        .headers
                        .push((crate::kimai::ENDPOINT_HEADER.to_string(), "1".to_string()));
                }
                return Ok(response);
            }
            Some(FaultKind::Unreachable) => {
                return Err(ServerError::Network {
                    reason: "the fake server dropped the connection".to_string(),
                });
            }
            _ => {}
        }

        let token = request
            .header("Authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_default();
        let Some(user) = state.users.iter().find(|user| user.token == token).cloned() else {
            return Ok(reply(
                401,
                json!({"code": 401, "message": "Invalid credentials"}),
            ));
        };

        let response = self.route(&mut state, &user, &call);
        if fault == Some(FaultKind::LoseReply) {
            return Err(ServerError::Network {
                reason: "the fake server lost its reply".to_string(),
            });
        }
        Ok(response)
    }

    fn route(&self, state: &mut FakeState, user: &FakeUser, call: &FakeCall) -> Response {
        let segments: Vec<&str> = call.path.split('/').collect();
        match (call.method, segments.as_slice()) {
            (Method::Get, ["users", "me"]) => reply(200, user_json(user)),
            (Method::Get, ["config", "timesheet"]) => reply(
                200,
                json!({
                    "trackingMode": "default", "defaultBeginTime": "now",
                    "activeEntriesHardLimit": 1, "isAllowFutureTimes": true,
                    "isAllowOverlapping": true
                }),
            ),
            (Method::Get, ["customers"]) => reply(
                200,
                Value::Array(
                    state
                        .customers
                        .iter()
                        .filter(|customer| customer.visible || call.query("visible") == Some("3"))
                        .map(|customer| {
                            json!({"id": customer.id, "name": customer.name,
                                   "currency": customer.currency, "visible": customer.visible})
                        })
                        .collect(),
                ),
            ),
            (Method::Get, ["projects"]) => reply(
                200,
                Value::Array(
                    state
                        .projects
                        .iter()
                        .filter(|project| project.visible || call.query("visible") == Some("3"))
                        .map(|project| {
                            json!({"id": project.id, "name": project.name,
                                   "customer": project.customer, "visible": project.visible,
                                   "globalActivities": project.global_activities,
                                   "budget": project.budget, "timeBudget": project.time_budget,
                                   "budgetType": project.budget_type})
                        })
                        .collect(),
                ),
            ),
            (Method::Get, ["activities"]) => reply(
                200,
                Value::Array(
                    state
                        .activities
                        .iter()
                        .filter(|activity| activity.visible || call.query("visible") == Some("3"))
                        .map(|activity| {
                            json!({"id": activity.id, "name": activity.name,
                                   "project": activity.project, "visible": activity.visible})
                        })
                        .collect(),
                ),
            ),
            (Method::Get, ["timesheets"]) => self.list(state, user, call),
            (Method::Get, ["timesheets", "active"]) => {
                let zone = Self::zone_of(user);
                let active: Vec<Value> = state
                    .timesheets
                    .values()
                    .filter(|timesheet| timesheet.user == user.id && timesheet.is_running())
                    .map(|timesheet| self.timesheet_json(state, timesheet, &zone, true))
                    .collect();
                reply(200, Value::Array(active))
            }
            (Method::Get, ["timesheets", id]) => match self.own(state, user, id) {
                Ok(timesheet) => {
                    let zone = Self::zone_of(user);
                    reply(200, self.timesheet_json(state, &timesheet, &zone, false))
                }
                Err(response) => response,
            },
            (Method::Post, ["timesheets"]) => self.create(state, user, call),
            (Method::Post, ["sheaves", "changes"]) if state.plugin_missing => {
                reply(404, json!({"code": 404, "message": "No route found"}))
            }
            (Method::Post, ["sheaves", "changes"]) => {
                let mut response = self.change(state, user, call);
                response
                    .headers
                    .push((crate::kimai::ENDPOINT_HEADER.to_string(), "1".to_string()));
                response
            }
            (Method::Post, ["tags"]) => {
                let name = call.body["name"].as_str().unwrap_or_default().to_string();
                if state.tags.contains(&name) {
                    return validation_failed(serde_json::Map::from_iter([(
                        "name".to_string(),
                        json!({"errors": ["The name is already used."]}),
                    )]));
                }
                state.tags.push(name.clone());
                reply(
                    200,
                    json!({"id": state.tags.len(), "name": name, "visible": true}),
                )
            }
            (Method::Patch, ["timesheets", id]) => self.update(state, user, id, call),
            (Method::Patch, ["timesheets", id, "meta"]) => {
                let timesheet = match self.own(state, user, id) {
                    Ok(timesheet) => timesheet,
                    Err(response) => return response,
                };
                // Kimai asks for the right to edit the entry, which an invoiced one
                // doesn't give.
                if timesheet.exported {
                    return reply(403, json!({"code": 403, "message": "Forbidden"}));
                }
                let name = call.body["name"].as_str().unwrap_or_default().to_string();
                if ![fields::PRESENCE, fields::CREATE_ID, fields::HARVEST_ID]
                    .contains(&name.as_str())
                {
                    return reply(404, json!({"code": 404, "message": "Unknown meta field"}));
                }
                let Some(value) = call.body["value"].as_str() else {
                    // Kimai answers 200 to a null value and leaves the field alone.
                    let zone = Self::zone_of(user);
                    return reply(200, self.timesheet_json(state, &timesheet, &zone, false));
                };
                let updated = state
                    .timesheets
                    .get_mut(&timesheet.id)
                    .expect("found above");
                updated.meta.insert(name, value.to_string());
                let updated = updated.clone();
                let zone = Self::zone_of(user);
                reply(200, self.timesheet_json(state, &updated, &zone, false))
            }
            (Method::Delete, ["timesheets", id]) => {
                let timesheet = match self.own(state, user, id) {
                    Ok(timesheet) => timesheet,
                    Err(response) => return response,
                };
                if timesheet.exported {
                    return reply(403, json!({"code": 403, "message": "Forbidden"}));
                }
                state.timesheets.remove(&timesheet.id);
                Response {
                    status: 204,
                    headers: Vec::new(),
                    body: Vec::new(),
                }
            }
            _ => reply(404, json!({"code": 404, "message": "Not Found"})),
        }
    }

    /// Whether a project, its customer and an activity are all visible.
    fn all_visible(state: &FakeState, project: i64, activity: i64) -> bool {
        let project = state.projects.iter().find(|p| p.id == project);
        project.is_some_and(|project| {
            project.visible
                && state
                    .customers
                    .iter()
                    .any(|customer| customer.id == project.customer && customer.visible)
        }) && state
            .activities
            .iter()
            .any(|a| a.id == activity && a.visible)
    }

    /// The caller's own timesheet `id`: 404 when there is none, 403 when it is
    /// someone else's.
    fn own(&self, state: &FakeState, user: &FakeUser, id: &str) -> Result<FakeTimesheet, Response> {
        let Some(timesheet) = id
            .parse::<i64>()
            .ok()
            .and_then(|id| state.timesheets.get(&id))
        else {
            return Err(reply(404, json!({"code": 404, "message": "Not Found"})));
        };
        if timesheet.user != user.id {
            return Err(reply(403, json!({"code": 403, "message": "Forbidden"})));
        }
        Ok(timesheet.clone())
    }

    /// Kimai's list: the caller's entries whose start falls between `begin` and
    /// `end`, read as wall-clock times in the caller's zone, newest first, in pages.
    fn list(&self, state: &FakeState, user: &FakeUser, call: &FakeCall) -> Response {
        let zone = Self::zone_of(user);
        let bound = |name: &str| {
            call.query(name)
                .and_then(|text| text.parse::<DateTime>().ok())
                .and_then(|civil| civil.to_zoned(zone.clone()).ok())
                .map(|zoned| zoned.timestamp())
        };
        let (begin, end) = (bound("begin"), bound("end"));
        let project = call
            .query("project")
            .and_then(|text| text.parse::<i64>().ok());
        let mut found: Vec<&FakeTimesheet> = state
            .timesheets
            .values()
            .filter(|timesheet| timesheet.user == user.id)
            .filter(|timesheet| begin.is_none_or(|begin| timesheet.begin >= begin))
            .filter(|timesheet| end.is_none_or(|end| timesheet.begin <= end))
            .filter(|timesheet| project.is_none_or(|project| timesheet.project == project))
            .collect();
        found.sort_by(|lhs, rhs| rhs.begin.cmp(&lhs.begin).then(rhs.id.cmp(&lhs.id)));

        let size = call
            .query("size")
            .and_then(|text| text.parse::<usize>().ok())
            .unwrap_or(50)
            .max(1);
        let page = call
            .query("page")
            .and_then(|text| text.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        let pages = found.len().div_ceil(size).max(1);
        if page > pages {
            return reply(404, json!({"code": 404, "message": "Not Found"}));
        }
        let items: Vec<Value> = found
            .iter()
            .skip((page - 1) * size)
            .take(size)
            .map(|timesheet| self.timesheet_json(state, timesheet, &zone, false))
            .collect();
        let mut response = reply(200, Value::Array(items));
        response.headers = vec![
            ("X-Page".to_string(), page.to_string()),
            ("X-Total-Count".to_string(), found.len().to_string()),
            ("X-Total-Pages".to_string(), pages.to_string()),
            ("X-Per-Page".to_string(), size.to_string()),
        ];
        response
    }

    /// The Sheaves plugin's `POST /api/sheaves/changes`
    /// (`deploy/kimai/plugins/SheavesBundle/Controller/ChangesController.php`):
    /// a create, update, stop or delete applied at most once, by its id. The
    /// whole of it runs under the state's lock, as the plugin's runs under a lock
    /// on the user's row. A refused change leaves nothing behind, as the plugin's
    /// transaction rolls back: not the tag it made, nor the timer it ended.
    fn change(&self, state: &mut FakeState, user: &FakeUser, call: &FakeCall) -> Response {
        let Some(id) = call.body["id"].as_str().filter(|id| is_uuid(id)) else {
            return reply(
                400,
                json!({"code": 400, "message": "A change needs an id, a UUID."}),
            );
        };
        let id = id.to_lowercase();
        // As the plugin checks: the machine id is text of up to 16 lowercase letters
        // and digits (empty is allowed), and the body holds exactly one change.
        let Some(machine) = call.body["machine"].as_str().filter(|machine| {
            machine.len() <= 16
                && machine
                    .chars()
                    .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
        }) else {
            return reply(
                400,
                json!({"code": 400, "message": "A change needs the id of the machine that sent it."}),
            );
        };
        let machine = machine.to_string();
        let kinds: Vec<&str> = ["create", "update", "stop", "delete"]
            .into_iter()
            .filter(|kind| call.body.get(*kind).is_some())
            .collect();
        if kinds.len() != 1 || !call.body[kinds[0]].is_object() {
            return reply(
                400,
                json!({"code": 400, "message": "A change is exactly one of create, update, stop or delete."}),
            );
        }
        let object = |name: &str| call.body.get(name).filter(|fields| fields.is_object());
        let before = (state.timesheets.clone(), state.tags.clone());
        let response = if let Some(fields) = object("create") {
            self.change_create(state, user, call, &id, &machine, fields.clone())
        } else if let Some(fields) = object("update") {
            self.change_update(state, user, call, &id, &machine, fields)
        } else if let Some(fields) = object("stop") {
            self.change_stop(state, user, call, &id, &machine, fields)
        } else if let Some(fields) = object("delete") {
            self.change_delete(state, user, fields)
        } else {
            return reply(400, json!({"code": 400, "message": "Unknown change"}));
        };
        if !(200..300).contains(&response.status) {
            (state.timesheets, state.tags) = before;
        }
        response
    }

    fn change_create(
        &self,
        state: &mut FakeState,
        user: &FakeUser,
        call: &FakeCall,
        id: &str,
        machine: &str,
        mut fields: Value,
    ) -> Response {
        let zone = Self::zone_of(user);
        let existing = state
            .timesheets
            .values()
            .filter(|timesheet| timesheet.user == user.id)
            .find(|timesheet| timesheet.meta.get(fields::CREATE_ID).map(String::as_str) == Some(id))
            .cloned();
        if let Some(existing) = existing {
            return applied(
                reply(200, self.timesheet_json(state, &existing, &zone, false)),
                "no",
            );
        }
        let begin = fields["begin"].as_str().and_then(|text| parse(text, user));
        // Absent, null and empty text all mean a running entry, as in the plugin.
        let running = fields["end"].is_null() || fields["end"].as_str() == Some("");
        if running {
            fields["end"] = Value::Null;
        }
        if let Some(begin) = begin.map(truncate)
            && running
        {
            // The timer switch: a running entry begun at or before this create
            // ends where it begins; one begun after it means this create was
            // overtaken, and is saved ended where that one begins.
            let running: Vec<FakeTimesheet> = state
                .timesheets
                .values()
                .filter(|other| other.user == user.id && other.is_running())
                .cloned()
                .collect();
            let later = running
                .iter()
                .filter(|other| other.begin > begin)
                .map(|other| other.begin)
                .min();
            for other in running.iter().filter(|other| other.begin <= begin) {
                let ended = state.timesheets.get_mut(&other.id).expect("listed above");
                ended.end = Some(begin);
                record_end(ended, machine, begin);
            }
            if let Some(later) = later {
                fields["end"] = json!(later.to_string());
            }
        }
        let logged = fields["tags"]
            .as_str()
            .is_some_and(|tags| tags.split(',').any(|tag| tag.trim() == "logged"));
        if logged && !state.tags.iter().any(|tag| tag == "logged") {
            state.tags.push("logged".to_string());
        }
        let inner = FakeCall {
            body: fields,
            create_id: Some(id.to_string()),
            ..call.clone()
        };
        let response = self.create(state, user, &inner);
        if (200..300).contains(&response.status) {
            // The entry the create made: written with an end, sent or chosen
            // because a later timer won, it records who set it.
            let made = state
                .timesheets
                .values_mut()
                .find(|timesheet| {
                    timesheet.user == user.id
                        && timesheet.meta.get(fields::CREATE_ID).map(String::as_str) == Some(id)
                })
                .expect("a create that succeeded made its entry");
            if let Some(end) = made.end {
                record_end(made, machine, end);
            }
            let made = made.clone();
            return applied(
                reply(200, self.timesheet_json(state, &made, &zone, false)),
                "yes",
            );
        }
        response
    }

    /// The entry a change names, or the 404 that refuses it: the plugin answers
    /// the same for one that doesn't exist, another user's, and no id at all.
    fn entry_named(
        &self,
        state: &FakeState,
        user: &FakeUser,
        fields: &Value,
    ) -> Result<FakeTimesheet, Response> {
        fields["timesheet"]
            .as_i64()
            .and_then(|id| state.timesheets.get(&id))
            .filter(|entry| entry.user == user.id)
            .cloned()
            .ok_or_else(|| reply(404, json!({"code": 404, "message": "Not found"})))
    }

    /// For an update or a stop: the end it sets, or the 400 that refuses it. An
    /// end that is null, empty or not a time is refused, since an entry is never
    /// reopened.
    fn end_set(user: &FakeUser, fields: &Value) -> Result<Option<Timestamp>, Response> {
        let Some(end) = fields.get("end") else {
            return Ok(None);
        };
        match end.as_str().and_then(|text| parse(text, user)) {
            Some(end) => Ok(Some(end)),
            None => Err(validation_failed(serde_json::Map::from_iter([(
                "end".to_string(),
                json!({"errors": ["The end is not a time."]}),
            )]))),
        }
    }

    /// The entry as the endpoint answers for a change that was applied before.
    fn already_applied(
        &self,
        state: &FakeState,
        user: &FakeUser,
        entry: &FakeTimesheet,
    ) -> Response {
        let zone = Self::zone_of(user);
        applied(
            reply(200, self.timesheet_json(state, entry, &zone, false)),
            "no",
        )
    }

    /// Applies `body` to the entry through the same path as `PATCH`, then records
    /// the change id on it and, when `body` sets an end, who set it.
    fn apply_to_entry(
        &self,
        state: &mut FakeState,
        user: &FakeUser,
        entry: &FakeTimesheet,
        body: Value,
        id: &str,
        machine: &str,
    ) -> Response {
        let inner = FakeCall {
            method: Method::Patch,
            path: String::new(),
            query: Vec::new(),
            body: body.clone(),
            create_id: None,
        };
        let response = self.update(state, user, &entry.id.to_string(), &inner);
        if response.status != 200 {
            return response;
        }
        let changed = state.timesheets.get_mut(&entry.id).expect("just updated");
        if let Some(end) = body["end"].as_str().and_then(|text| parse(text, user)) {
            record_end(changed, machine, truncate(end));
        }
        remember_change(changed, id);
        let changed = changed.clone();
        let zone = Self::zone_of(user);
        applied(
            reply(200, self.timesheet_json(state, &changed, &zone, false)),
            "yes",
        )
    }

    fn change_update(
        &self,
        state: &mut FakeState,
        user: &FakeUser,
        _call: &FakeCall,
        id: &str,
        machine: &str,
        fields: &Value,
    ) -> Response {
        let entry = match self.entry_named(state, user, fields) {
            Ok(entry) => entry,
            Err(response) => return response,
        };
        if has_change(&entry, id) {
            return self.already_applied(state, user, &entry);
        }
        if let Err(response) = Self::end_set(user, fields) {
            return response;
        }
        self.apply_to_entry(state, user, &entry, fields.clone(), id, machine)
    }

    fn change_stop(
        &self,
        state: &mut FakeState,
        user: &FakeUser,
        _call: &FakeCall,
        id: &str,
        machine: &str,
        fields: &Value,
    ) -> Response {
        let entry = match self.entry_named(state, user, fields) {
            Ok(entry) => entry,
            Err(response) => return response,
        };
        if has_change(&entry, id) {
            return self.already_applied(state, user, &entry);
        }
        if fields.get("end").is_none() || fields.get("endWas").is_none() {
            return reply(
                400,
                json!({"code": 400, "message": "A stop needs an end and the end it read."}),
            );
        }
        // The stop was decided from an entry ending at `endWas` (null: running).
        // Instants are compared, not text.
        let end_was = match &fields["endWas"] {
            Value::Null => None,
            Value::String(text) if text.is_empty() => None,
            value => match value.as_str().and_then(|text| parse(text, user)) {
                Some(time) => Some(truncate(time)),
                None => {
                    return validation_failed(serde_json::Map::from_iter([(
                        "endWas".to_string(),
                        json!({"errors": ["This value is not valid."]}),
                    )]));
                }
            },
        };
        if entry.end != end_was {
            let zone = Self::zone_of(user);
            return applied(
                reply(200, self.timesheet_json(state, &entry, &zone, false)),
                "conflict",
            );
        }
        // The conflict check comes before the check for an invoiced entry, as in
        // the plugin, where the latter is Kimai's own PATCH.
        if let Err(response) = Self::end_set(user, fields) {
            return response;
        }
        self.apply_to_entry(
            state,
            user,
            &entry,
            json!({"end": fields["end"]}),
            id,
            machine,
        )
    }

    fn change_delete(&self, state: &mut FakeState, user: &FakeUser, fields: &Value) -> Response {
        // An entry that is gone counts as deleted already. Another user's entry is
        // not gone: it is refused as not found, as one that isn't theirs always is.
        let gone = fields["timesheet"]
            .as_i64()
            .is_some_and(|id| id >= 1 && !state.timesheets.contains_key(&id));
        let no_content = |applied_text: &str| {
            applied(
                Response {
                    status: 204,
                    headers: Vec::new(),
                    body: Vec::new(),
                },
                applied_text,
            )
        };
        if gone {
            return no_content("no");
        }
        let entry = match self.entry_named(state, user, fields) {
            Ok(entry) => entry,
            Err(response) => return response,
        };
        if entry.exported {
            return reply(403, json!({"code": 403, "message": "Forbidden"}));
        }
        state.timesheets.remove(&entry.id);
        no_content("yes")
    }

    fn create(&self, state: &mut FakeState, user: &FakeUser, call: &FakeCall) -> Response {
        let body = &call.body;
        let project = body["project"].as_i64();
        let activity = body["activity"].as_i64();
        let begin = body["begin"].as_str().and_then(|text| parse(text, user));
        let end = match &body["end"] {
            Value::Null => Ok(None),
            value => value
                .as_str()
                .and_then(|text| parse(text, user))
                .map(Some)
                .ok_or(()),
        };
        let mut errors = serde_json::Map::new();
        if !project
            .is_some_and(|project| state.projects.iter().any(|p| p.id == project && p.visible))
        {
            errors.insert(
                "project".into(),
                json!({"errors": ["The selected choice is invalid."]}),
            );
        }
        if !activity.is_some_and(|activity| {
            state.activities.iter().any(|a| {
                a.id == activity && a.visible && (a.project.is_none() || a.project == project)
            })
        }) {
            errors.insert(
                "activity".into(),
                json!({"errors": ["The selected choice is invalid."]}),
            );
        }
        let Some(begin) = begin else {
            errors.insert(
                "begin".into(),
                json!({"errors": ["This value is not valid."]}),
            );
            return validation_failed(errors);
        };
        let Ok(end) = end else {
            errors.insert(
                "end".into(),
                json!({"errors": ["This value is not valid."]}),
            );
            return validation_failed(errors);
        };
        if end.is_some_and(|end| end < begin) {
            errors.insert(
                "end".into(),
                json!({"errors": ["End date must not be earlier then start date."]}),
            );
        }
        if end.is_none()
            && let (Some(project), Some(activity)) = (project, activity)
            && !Self::all_visible(state, project, activity)
        {
            errors.insert(
                "activity".into(),
                json!({"errors": ["Cannot start a disabled activity, project or customer."]}),
            );
        }
        if !errors.is_empty() {
            return validation_failed(errors);
        }
        let mut meta = BTreeMap::new();
        if let Some(create_id) = call.create_id.as_deref()
            && is_uuid(create_id)
        {
            meta.insert(fields::CREATE_ID.to_string(), create_id.to_lowercase());
        }
        let id = state.next_id;
        let timesheet = FakeTimesheet {
            id,
            user: user.id,
            project: project.expect("validated"),
            activity: activity.expect("validated"),
            begin: truncate(begin),
            end: end.map(truncate),
            description: body["description"].as_str().unwrap_or_default().to_string(),
            exported: false,
            billable: true,
            tags: body["tags"]
                .as_str()
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty() && state.tags.iter().any(|tag| tag == name))
                .map(str::to_string)
                .collect(),
            meta,
        };
        if timesheet.is_running() {
            // Kimai stops every other running entry of the user, at its own clock,
            // in the same transaction; a stop it can't make rolls the create back.
            let now = truncate(self.clock.now());
            let others: Vec<i64> = state
                .timesheets
                .values()
                .filter(|other| other.user == user.id && other.is_running())
                .map(|other| other.id)
                .collect();
            for other in &others {
                if state.timesheets[other].begin > now {
                    return validation_failed(serde_json::Map::from_iter([(
                        "end".to_string(),
                        json!({"errors": ["Cannot stop running timesheet"]}),
                    )]));
                }
            }
            for other in others {
                state.timesheets.get_mut(&other).expect("listed above").end = Some(now);
            }
        }
        state.next_id += 1;
        state.timesheets.insert(id, timesheet.clone());
        let zone = Self::zone_of(user);
        reply(200, self.timesheet_json(state, &timesheet, &zone, false))
    }

    fn update(
        &self,
        state: &mut FakeState,
        user: &FakeUser,
        id: &str,
        call: &FakeCall,
    ) -> Response {
        let current = match self.own(state, user, id) {
            Ok(timesheet) => timesheet,
            Err(response) => return response,
        };
        if current.exported {
            return reply(403, json!({"code": 403, "message": "Forbidden"}));
        }
        let body = &call.body;
        let mut changed = current.clone();
        let mut errors = serde_json::Map::new();
        if let Some(project) = body.get("project").and_then(Value::as_i64) {
            changed.project = project;
        }
        if let Some(activity) = body.get("activity").and_then(Value::as_i64) {
            changed.activity = activity;
        }
        for (name, slot) in [("begin", 0), ("end", 1)] {
            if let Some(text) = body.get(name).and_then(Value::as_str) {
                match parse(text, user) {
                    Some(time) if slot == 0 => changed.begin = truncate(time),
                    Some(time) => changed.end = Some(truncate(time)),
                    None => {
                        errors.insert(name.into(), json!({"errors": ["This value is not valid."]}));
                    }
                }
            }
        }
        if let Some(description) = body.get("description").and_then(Value::as_str) {
            changed.description = description.to_string();
        }
        let project_ok = state.projects.iter().any(|project| {
            project.id == changed.project && (project.visible || !changed.is_running())
        });
        if !project_ok {
            errors.insert(
                "project".into(),
                json!({"errors": ["The selected choice is invalid."]}),
            );
        }
        // Kimai refuses any change that leaves an entry running on a hidden
        // activity or customer, as well as on a hidden project.
        if changed.is_running() && !Self::all_visible(state, changed.project, changed.activity) {
            errors.insert(
                "activity".into(),
                json!({"errors": ["Cannot start a disabled activity, project or customer."]}),
            );
        }
        if changed.end.is_some_and(|end| end < changed.begin) {
            errors.insert(
                "end".into(),
                json!({"errors": ["End date must not be earlier then start date."]}),
            );
        }
        if !errors.is_empty() {
            return validation_failed(errors);
        }
        state.timesheets.insert(changed.id, changed.clone());
        let zone = Self::zone_of(user);
        reply(200, self.timesheet_json(state, &changed, &zone, false))
    }

    /// A timesheet as Kimai returns it. A list gives the project and activity as
    /// ids; `/active` gives them as objects.
    fn timesheet_json(
        &self,
        state: &FakeState,
        timesheet: &FakeTimesheet,
        zone: &TimeZone,
        full: bool,
    ) -> Value {
        let project = state
            .projects
            .iter()
            .find(|project| project.id == timesheet.project);
        let activity = state
            .activities
            .iter()
            .find(|activity| activity.id == timesheet.activity);
        let duration = timesheet
            .end
            .map(|end| end.as_second() - timesheet.begin.as_second())
            .unwrap_or(0);
        let rate = project.map_or(0.0, |project| project.hourly_rate) * duration as f64 / 3600.0;
        let meta: Vec<Value> = [
            fields::PRESENCE,
            fields::HARVEST_ID,
            fields::CREATE_ID,
            fields::CHANGES,
            fields::END,
        ]
        .iter()
        .map(|name| json!({"name": name, "value": timesheet.meta.get(*name)}))
        .collect();
        json!({
            "id": timesheet.id,
            "begin": local(timesheet.begin, zone),
            "end": timesheet.end.map(|end| local(end, zone)),
            "duration": duration,
            "description": timesheet.description,
            "user": if full { json!({"id": timesheet.user}) } else { json!(timesheet.user) },
            "project": if full {
                json!({"id": timesheet.project, "name": project.map(|p| p.name.clone())})
            } else {
                json!(timesheet.project)
            },
            "activity": if full {
                json!({"id": timesheet.activity, "name": activity.map(|a| a.name.clone())})
            } else {
                json!(timesheet.activity)
            },
            "exported": timesheet.exported,
            "billable": timesheet.billable,
            "rate": rate,
            "tags": timesheet.tags,
            "metaFields": meta,
        })
    }
}

#[async_trait]
impl Transport for FakeKimai {
    async fn send(&self, request: Request) -> Result<Response, ServerError> {
        if self.offline.load(Ordering::SeqCst) {
            return Err(ServerError::Network {
                reason: "the fake server is offline".to_string(),
            });
        }
        self.answer(&request)
    }
}

/// Records on `entry` that `machine` set its end to `end`, and clears what the
/// machines shared about the timer, which a finished entry no longer has.
fn record_end(entry: &mut FakeTimesheet, machine: &str, end: Timestamp) {
    entry.meta.insert(
        fields::END.to_string(),
        json!({"machine": machine, "end": end.to_string()}).to_string(),
    );
    entry.meta.remove(fields::PRESENCE);
}

/// The ids of the changes applied to `entry`, oldest first.
fn changes_of(entry: &FakeTimesheet) -> Vec<String> {
    entry
        .meta
        .get(fields::CHANGES)
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default()
}

fn has_change(entry: &FakeTimesheet, id: &str) -> bool {
    changes_of(entry).iter().any(|known| known == id)
}

/// How many change ids the plugin keeps on an entry (`KEPT_CHANGES`).
const KEPT_CHANGES: usize = 100;

/// Adds `id` to the last `KEPT_CHANGES` changes kept on `entry`.
fn remember_change(entry: &mut FakeTimesheet, id: &str) {
    let mut ids = changes_of(entry);
    ids.push(id.to_string());
    let excess = ids.len().saturating_sub(KEPT_CHANGES);
    ids.drain(..excess);
    entry
        .meta
        .insert(fields::CHANGES.to_string(), json!(ids).to_string());
}

/// Marks a successful answer of the changes endpoint with whether the change
/// was applied now (`yes`) or before (`no`).
fn applied(mut response: Response, applied: &str) -> Response {
    if (200..300).contains(&response.status) {
        response.headers.push((
            crate::kimai::APPLIED_HEADER.to_string(),
            applied.to_string(),
        ));
    }
    response
}

fn reply(status: u16, body: Value) -> Response {
    Response {
        status,
        headers: Vec::new(),
        body: body.to_string().into_bytes(),
    }
}

fn validation_failed(errors: serde_json::Map<String, Value>) -> Response {
    reply(
        400,
        json!({"code": 400, "message": "Validation Failed", "errors": {"children": errors}}),
    )
}

fn user_json(user: &FakeUser) -> Value {
    let preferences: Vec<Value> = user
        .preferences
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    json!({
        "id": user.id, "username": user.username, "alias": user.alias,
        "timezone": user.timezone, "language": "en", "enabled": true,
        "preferences": preferences,
    })
}

/// A time as Kimai writes it: wall-clock time in `zone`, with an offset that has
/// no colon.
fn local(time: Timestamp, zone: &TimeZone) -> String {
    time.to_zoned(zone.clone())
        .strftime("%Y-%m-%dT%H:%M:%S%z")
        .to_string()
}

/// A time as Kimai reads one: an instant with an offset, or wall-clock text in the
/// user's zone.
fn parse(text: &str, user: &FakeUser) -> Option<Timestamp> {
    if let Ok(time) = crate::kimai::parse_time(text) {
        return Some(time);
    }
    text.parse::<DateTime>()
        .ok()?
        .to_zoned(FakeKimai::zone_of(user))
        .ok()
        .map(|zoned| zoned.timestamp())
}

/// Kimai keeps whole seconds.
fn truncate(time: Timestamp) -> Timestamp {
    Timestamp::from_second(time.as_second()).expect("a whole second of a valid time")
}

fn is_uuid(text: &str) -> bool {
    (32..=36).contains(&text.len()) && text.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

#[cfg(test)]
mod tests;
