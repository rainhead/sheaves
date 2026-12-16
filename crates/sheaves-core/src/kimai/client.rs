//! The Kimai client: requests, retries and errors.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::Timestamp;
use jiff::civil::DateTime;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;
use uuid::Uuid;

use super::models::{Activity, Customer, Project, Timesheet, TimesheetConfig, User, format_time};
use super::{APPLIED_HEADER, CREATE_ID_HEADER, ENDPOINT_HEADER, Outcome};
use crate::models::decode_described;
use crate::transport::{Method, Request, Response, Transport, USER_AGENT, retry_after};

/// The address of a Kimai server and an API token for one user on it.
///
/// The address is the server's base, such as `https://hostess.tail5d2e45.ts.net:8447`,
/// with or without a trailing slash; the API lives under `<server>/api/`. Create a
/// token in Kimai under the user's profile, API.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, serde::Deserialize, uniffi::Record)]
pub struct Credentials {
    pub server: String,
    pub token: String,
}

/// A server's address in one spelling: without whitespace or a trailing slash,
/// with the scheme and host in lower case and a default port left out. The same
/// server typed two ways must name the same queue owner and the same cache.
pub fn server_key(server: &str) -> String {
    let trimmed = server.trim().trim_end_matches('/');
    match Url::parse(trimmed) {
        Ok(url) if url.has_host() => url.as_str().trim_end_matches('/').to_string(),
        _ => trimmed.to_string(),
    }
}

impl Credentials {
    /// Trims whitespace pasted around either value, and spells the server one
    /// way (`server_key`).
    pub fn new(server: impl AsRef<str>, token: impl AsRef<str>) -> Self {
        Self {
            server: server_key(server.as_ref()),
            token: token.as_ref().trim().to_string(),
        }
    }

    pub fn is_complete(&self) -> bool {
        !self.server.is_empty() && !self.token.is_empty()
    }

    /// The address every request goes under: the server, then `api/`.
    pub fn api_base(&self) -> Result<Url, ServerError> {
        let server = self.server.trim().trim_end_matches('/');
        let url = Url::parse(&format!("{server}/api/")).map_err(|_| ServerError::BadAddress)?;
        match url.scheme() {
            "http" | "https" if url.host().is_some() => Ok(url),
            _ => Err(ServerError::BadAddress),
        }
    }
}

/// Never prints the token, so credentials can appear in a log line safely.
impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("server", &self.server)
            .field("token", &"…")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum ServerError {
    /// No credentials have been supplied yet.
    #[error("Sheaves isn’t connected to a Kimai server yet.")]
    NotConfigured,
    /// The server address isn't a web address.
    #[error("The Kimai server’s address isn’t a web address.")]
    BadAddress,
    /// 401: the token is wrong, revoked or expired. Nothing will succeed until the
    /// credentials change.
    #[error("The Kimai server rejected the token. Check the token.")]
    Unauthorized,
    /// 403: the token is good, but may not do this. Kimai answers this way for an
    /// invoiced entry, and for a record the user's role does not reach.
    #[error("The Kimai server says this user may not do that.")]
    Forbidden,
    /// 429, which a proxy in front of Kimai may send.
    #[error("The Kimai server is rate limiting requests. Retrying in {}s.", .retry_after.round())]
    RateLimited { retry_after: f64 },
    #[error("That record no longer exists on the Kimai server.")]
    NotFound,
    /// 400 and other refusals; `message` says why, field by field where Kimai did.
    #[error("{}", if .message.is_empty() { "The Kimai server rejected the change." } else { .message.as_str() })]
    Rejected { status: u16, message: String },
    #[error("The Kimai server returned an error ({status}). Try again shortly.")]
    Server { status: u16 },
    /// An answer to the changes endpoint that the Sheaves plugin didn't give: a 404
    /// from Kimai's router because the plugin isn't loaded, a proxy's page, anything
    /// without the plugin's mark. It says nothing about the change, so the change
    /// is kept and sent again.
    #[error(
        "The Kimai server doesn’t have the Sheaves plugin, or something in front of it answered instead."
    )]
    MissingPlugin,
    /// The response was not HTTP at all.
    #[error("The Kimai server returned something Sheaves couldn’t read.")]
    InvalidResponse,
    /// The response was well-formed HTTP that did not match the expected shape.
    /// `detail` names the field and path, which is the whole point of the case.
    #[error("Couldn’t read the Kimai server’s {endpoint} response: {detail}")]
    Decoding { endpoint: String, detail: String },
    /// The request never got an answer: no network, a timeout, a refused TLS
    /// handshake. `reason` is the transport's own description.
    #[error("{reason}")]
    Network { reason: String },
}

impl ServerError {
    /// Whether retrying the identical request could plausibly succeed.
    pub fn is_transient(&self) -> bool {
        match self {
            ServerError::RateLimited { .. }
            | ServerError::Server { .. }
            | ServerError::InvalidResponse
            | ServerError::MissingPlugin
            | ServerError::Network { .. } => true,
            // Retrying cannot change a response shape, and for a queued write the
            // change already landed: only reading the reply failed.
            ServerError::NotConfigured
            | ServerError::BadAddress
            | ServerError::Unauthorized
            | ServerError::Forbidden
            | ServerError::NotFound
            | ServerError::Rejected { .. }
            | ServerError::Decoding { .. } => false,
        }
    }
}

/// An entry to create. Leave `end` empty to start the timer running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewTimesheet<'a> {
    pub project: i64,
    pub activity: i64,
    pub begin: Timestamp,
    pub end: Option<Timestamp>,
    pub description: Option<&'a str>,
    /// The id the app gave this entry locally. The server's Sheaves plugin saves it
    /// on the entry in the same transaction, so a create whose answer was lost can
    /// be found again.
    pub create_id: Option<Uuid>,
    /// Names of tags to attach, which must exist already: Kimai's API attaches
    /// tags but doesn't create them. See [`KimaiClient::ensure_tag`].
    pub tags: &'a [&'a str],
}

/// The fields of an entry an update may change. `None` leaves a field alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimesheetUpdate<'a> {
    pub project: Option<i64>,
    pub activity: Option<i64>,
    pub begin: Option<Timestamp>,
    pub end: Option<Timestamp>,
    pub description: Option<&'a str>,
}

/// One change the changes endpoint applies at most once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change<'a> {
    Create(NewTimesheet<'a>),
    Update {
        timesheet: i64,
        update: TimesheetUpdate<'a>,
    },
    /// Ends an entry, but only while its end is still `end_was` (`None` for a
    /// running entry): the end the sender read when it decided on this stop.
    Stop {
        timesheet: i64,
        end: Timestamp,
        end_was: Option<Timestamp>,
    },
    Delete {
        timesheet: i64,
    },
}

/// Which entries `GET timesheets` lists. The server lists the newest first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimesheetQuery {
    /// Whose entries. An ordinary user always gets their own: the server ignores
    /// this for a user who may not read other people's entries. Leave it empty to
    /// mean "the signed-in user".
    pub user: Option<i64>,
    /// Entries that *began* at or after this moment, as wall-clock time in the
    /// user's time zone. This one query parameter takes no offset.
    pub begin: Option<DateTime>,
    /// Entries that *began* at or before this moment, in the same form. The server
    /// filters on the start of an entry, not its end.
    pub end: Option<DateTime>,
    pub project: Option<i64>,
}

/// Kimai's largest page, so a day or a month is almost always one request.
const PAGE_SIZE: usize = 500;
/// A response that claims more pages than this is a server that isn't counting.
const MAX_PAGES: usize = 1000;
const MAX_RETRIES: u32 = 3;
/// The longest `Retry-After` the client waits out itself.
const MAX_RETRY_WAIT: f64 = 60.0;

/// A typed client for Kimai's JSON API.
///
/// Like the Harvest client, it retries a request the server answered with 429 or a
/// 5xx, after a wait that grows with each attempt; it never retries a POST that got
/// a 5xx, because the server may have saved the entry before failing.
pub struct KimaiClient {
    transport: Arc<dyn Transport>,
    credentials: Mutex<Option<Credentials>>,
    /// Scales the wait between retries. Tests set it to zero; nothing else should.
    backoff_scale: f64,
}

impl KimaiClient {
    pub fn new(
        credentials: Option<Credentials>,
        transport: Arc<dyn Transport>,
        backoff_scale: f64,
    ) -> Self {
        Self {
            transport,
            credentials: Mutex::new(credentials),
            backoff_scale,
        }
    }

    pub fn set_credentials(&self, credentials: Option<Credentials>) {
        *self.credentials.lock().unwrap() = credentials;
    }

    pub fn is_configured(&self) -> bool {
        self.credentials
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(Credentials::is_complete)
    }

    /// What is installed now, so a caller trying out new credentials can put these
    /// back.
    pub fn installed_credentials(&self) -> Option<Credentials> {
        self.credentials.lock().unwrap().clone()
    }

    // MARK: Account

    pub async fn current_user(&self) -> Result<User, ServerError> {
        self.get("users/me", &[]).await
    }

    pub async fn timesheet_config(&self) -> Result<TimesheetConfig, ServerError> {
        self.get("config/timesheet", &[]).await
    }

    // MARK: What a timer can run against

    /// Every customer, hidden ones included, since old entries name them. The
    /// server lists every record when no page is asked for.
    pub async fn customers(&self) -> Result<Vec<Customer>, ServerError> {
        self.get("customers", &visible_or_not()).await
    }

    /// Every project, hidden ones included. [`timer_targets`](super::timer_targets)
    /// offers only the visible ones.
    pub async fn projects(&self) -> Result<Vec<Project>, ServerError> {
        self.get("projects", &visible_or_not()).await
    }

    /// Every activity, hidden ones included: those of one project and the global
    /// ones.
    pub async fn activities(&self) -> Result<Vec<Activity>, ServerError> {
        self.get("activities", &visible_or_not()).await
    }

    // MARK: Timesheets

    /// Every entry that matches `query`, newest first, fetched a page at a time.
    ///
    /// Kimai reports the paging in response headers, `X-Page`, `X-Total-Pages`,
    /// `X-Total-Count` and `X-Per-Page`; asking for a page past the last is a 404, so
    /// the client reads `X-Total-Pages` rather than walking until an error. With no
    /// such header it stops at the first page that comes back short.
    pub async fn timesheets(&self, query: &TimesheetQuery) -> Result<Vec<Timesheet>, ServerError> {
        let mut base: Vec<(&str, String)> = Vec::new();
        if let Some(user) = query.user {
            base.push(("user", user.to_string()));
        }
        if let Some(begin) = query.begin {
            base.push(("begin", wall_clock(begin)));
        }
        if let Some(end) = query.end {
            base.push(("end", wall_clock(end)));
        }
        if let Some(project) = query.project {
            base.push(("project", project.to_string()));
        }
        base.push(("size", PAGE_SIZE.to_string()));

        // One copy for every page: the user can connect to another server while the
        // pages are coming in, and a list must not be stitched together from two
        // accounts.
        let credentials = self.complete_credentials()?;
        let mut collected = Vec::new();
        for page in 1..=MAX_PAGES {
            let mut params = base.clone();
            params.push(("page", page.to_string()));
            let response = self
                .perform(Self::request_as(
                    &credentials,
                    "timesheets",
                    &params,
                    Method::Get,
                )?)
                .await?;
            let items: Vec<Timesheet> = decode(&response.body, "timesheets")?;
            let count = items.len();
            collected.extend(items);
            let total_pages = response
                .header("X-Total-Pages")
                .and_then(|value| value.trim().parse::<usize>().ok());
            let done = match total_pages {
                Some(total) => page >= total,
                None => count < PAGE_SIZE,
            };
            if done || count == 0 {
                break;
            }
        }
        Ok(collected)
    }

    pub async fn timesheet(&self, id: i64) -> Result<Timesheet, ServerError> {
        self.get(&format!("timesheets/{id}"), &[]).await
    }

    /// The user's running entries. Kimai lists them with their project and activity
    /// spelled out, where other lists give ids; [`Timesheet`] reads either. With the
    /// server's limit of one running entry this holds at most one.
    pub async fn active_timesheets(&self) -> Result<Vec<Timesheet>, ServerError> {
        self.get("timesheets/active", &[]).await
    }

    /// Creates an entry. Without an `end` it starts a timer, and the server stops
    /// any timer already running, at the server's own clock.
    pub async fn create_timesheet(&self, new: &NewTimesheet<'_>) -> Result<Timesheet, ServerError> {
        let body = timesheet_fields(new);
        let mut request = self.json_request("timesheets", Method::Post, &body)?;
        if let Some(id) = new.create_id {
            request
                .headers
                .push((CREATE_ID_HEADER.to_string(), id.to_string()));
        }
        let response = self.perform(request).await?;
        decode(&response.body, "timesheets")
    }

    /// Creates an entry through the Sheaves plugin, at most once: `id` names the
    /// create, and sending it again returns the entry the first attempt made,
    /// as it is now, without making another. Without an `end` it starts a timer,
    /// and in the same step ends a timer begun at or before `begin` at `begin`;
    /// if a timer begun after `begin` is running, the entry is saved ended where
    /// that one begins. A `logged` tag is made if it doesn't exist. A thin
    /// wrapper over [`apply_change`](Self::apply_change).
    pub async fn create_once(
        &self,
        id: Uuid,
        machine: &str,
        new: &NewTimesheet<'_>,
    ) -> Result<(Timesheet, Outcome), ServerError> {
        match self
            .apply_change(id, machine, &Change::Create(new.clone()))
            .await?
        {
            (Some(timesheet), outcome) => Ok((timesheet, outcome)),
            (None, _) => Err(ServerError::Decoding {
                endpoint: CHANGES_PATH.to_string(),
                detail: "a create was answered without an entry".to_string(),
            }),
        }
    }

    /// Sends one change to the Sheaves plugin's changes endpoint, which applies
    /// it at most once under `id`: sent again after a lost reply, it answers
    /// [`Outcome::Before`] and changes nothing. `machine` is this machine's id,
    /// which the server records as the one that set any end the change sets.
    ///
    /// The entry comes back as it is now, or `None` for a delete (which answers
    /// 204, and `Before` when the entry was gone already).
    pub async fn apply_change(
        &self,
        id: Uuid,
        machine: &str,
        change: &Change<'_>,
    ) -> Result<(Option<Timesheet>, Outcome), ServerError> {
        let mut body = serde_json::Map::new();
        body.insert("id".into(), id.to_string().into());
        body.insert("machine".into(), machine.into());
        match change {
            Change::Create(new) => {
                body.insert("create".into(), timesheet_fields(new).into());
            }
            Change::Update { timesheet, update } => {
                let mut fields = update_fields(update);
                fields.insert("timesheet".into(), (*timesheet).into());
                body.insert("update".into(), fields.into());
            }
            Change::Stop {
                timesheet,
                end,
                end_was,
            } => {
                body.insert(
                    "stop".into(),
                    serde_json::json!({
                        "timesheet": timesheet,
                        "end": format_time(*end),
                        "endWas": end_was.map(format_time),
                    }),
                );
            }
            Change::Delete { timesheet } => {
                body.insert(
                    "delete".into(),
                    serde_json::json!({ "timesheet": timesheet }),
                );
            }
        }
        let request = self.json_request(CHANGES_PATH, Method::Post, &body)?;
        let response = self.send_checked(request, true).await?;
        // A success that doesn't say whether the change was applied is not the
        // plugin's, whatever else it carries: the change stays queued.
        let outcome = match response.header(APPLIED_HEADER) {
            Some("yes") => Outcome::Now,
            Some("no") => Outcome::Before,
            Some("conflict") => Outcome::Conflict,
            _ => return Err(ServerError::MissingPlugin),
        };
        if matches!(change, Change::Delete { .. }) {
            return Ok((None, outcome));
        }
        Ok((Some(decode(&response.body, CHANGES_PATH)?), outcome))
    }

    /// Changes the fields of entry `id` that `update` sets. Sending the same update
    /// twice leaves the entry as the first one did.
    pub async fn update_timesheet(
        &self,
        id: i64,
        update: &TimesheetUpdate<'_>,
    ) -> Result<Timesheet, ServerError> {
        let body = update_fields(update);
        let path = format!("timesheets/{id}");
        let request = self.json_request(&path, Method::Patch, &body)?;
        let response = self.perform(request).await?;
        decode(&response.body, &path)
    }

    pub async fn delete_timesheet(&self, id: i64) -> Result<(), ServerError> {
        let request = self.request(&format!("timesheets/{id}"), &[], Method::Delete)?;
        self.perform(request).await?;
        Ok(())
    }

    /// Sets custom field `name` on entry `id`. The field must be one the server
    /// defines; an unknown name is a 404. An empty `value` is accepted and stored
    /// as empty text, which is how to clear a field: the API takes no null here.
    /// [`Timesheet::meta`] reads empty as absent.
    pub async fn set_meta(
        &self,
        id: i64,
        name: &str,
        value: &str,
    ) -> Result<Timesheet, ServerError> {
        let path = format!("timesheets/{id}/meta");
        let body = serde_json::json!({ "name": name, "value": value });
        let request = self.json_request(&path, Method::Patch, &body)?;
        let response = self.perform(request).await?;
        decode(&response.body, &path)
    }

    /// Makes sure tag `name` exists, so entries can carry it. Kimai refuses to
    /// create a tag whose name is taken, with 400, and lists no hidden tags, so a
    /// refusal is read as the tag being there already.
    pub async fn ensure_tag(&self, name: &str) -> Result<(), ServerError> {
        let body = serde_json::json!({ "name": name, "visible": true });
        let request = self.json_request("tags", Method::Post, &body)?;
        match self.perform(request).await {
            Ok(_) | Err(ServerError::Rejected { status: 400, .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    // MARK: Request plumbing

    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, ServerError> {
        let response = self
            .perform(self.request(path, query, Method::Get)?)
            .await?;
        decode(&response.body, path)
    }

    fn json_request(
        &self,
        path: &str,
        method: Method,
        body: &impl Serialize,
    ) -> Result<Request, ServerError> {
        let mut request = self.request(path, &[], method)?;
        request.body = Some(serde_json::to_vec(body).expect("request bodies always encode"));
        request
            .headers
            .push(("Content-Type".to_string(), "application/json".to_string()));
        Ok(request)
    }

    /// A request for `path` under the server's `api/`, with the token and the query
    /// in the order given.
    /// The installed credentials, if they are complete.
    fn complete_credentials(&self) -> Result<Credentials, ServerError> {
        self.credentials
            .lock()
            .unwrap()
            .clone()
            .filter(Credentials::is_complete)
            .ok_or(ServerError::NotConfigured)
    }

    fn request(
        &self,
        path: &str,
        query: &[(&str, String)],
        method: Method,
    ) -> Result<Request, ServerError> {
        let credentials = self.complete_credentials()?;
        Self::request_as(&credentials, path, query, method)
    }

    /// A request made with `credentials` rather than whatever is installed now.
    fn request_as(
        credentials: &Credentials,
        path: &str,
        query: &[(&str, String)],
        method: Method,
    ) -> Result<Request, ServerError> {
        let mut url = credentials
            .api_base()?
            .join(path)
            .expect("paths are relative and well formed");
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|(key, value)| (*key, value.as_str())));
        }
        Ok(Request {
            method,
            url,
            headers: vec![
                (
                    "Authorization".to_string(),
                    format!("Bearer {}", credentials.token),
                ),
                ("User-Agent".to_string(), USER_AGENT.to_string()),
                ("Accept".to_string(), "application/json".to_string()),
            ],
            body: None,
        })
    }

    async fn perform(&self, request: Request) -> Result<Response, ServerError> {
        self.send_checked(request, false).await
    }

    /// Sends `request`, retrying what is safe to retry. With `from_plugin`, an
    /// answer that lacks the Sheaves plugin's mark is [`ServerError::MissingPlugin`]
    /// whatever its status (except those a proxy or Kimai's login legitimately
    /// gives: 401, 429 and server errors, which keep their own meaning).
    async fn send_checked(
        &self,
        request: Request,
        from_plugin: bool,
    ) -> Result<Response, ServerError> {
        let mut attempt = 0;
        loop {
            let response = self.transport.send(request.clone()).await?;
            if from_plugin
                && !matches!(response.status, 401 | 429 | 500..)
                && response.header(ENDPOINT_HEADER) != Some("1")
            {
                return Err(ServerError::MissingPlugin);
            }
            match response.status {
                200..=299 => return Ok(response),
                401 => return Err(ServerError::Unauthorized),
                403 => return Err(ServerError::Forbidden),
                404 => return Err(ServerError::NotFound),
                429 => {
                    let retry_after = retry_after(&response);
                    if attempt >= MAX_RETRIES || retry_after > MAX_RETRY_WAIT {
                        return Err(ServerError::RateLimited { retry_after });
                    }
                    attempt += 1;
                    self.pause(retry_after).await;
                }
                status @ 500.. => {
                    // Never retry a POST: the server may have committed the change
                    // before failing, and a second create means a duplicate entry.
                    // Let the caller decide, with the request left queued.
                    if request.method == Method::Post || attempt >= MAX_RETRIES {
                        return Err(ServerError::Server { status });
                    }
                    attempt += 1;
                    self.pause(f64::from(attempt)).await;
                }
                status => {
                    return Err(ServerError::Rejected {
                        status,
                        message: error_message(&response.body),
                    });
                }
            }
        }
    }

    async fn pause(&self, seconds: f64) {
        let seconds = seconds * self.backoff_scale;
        if seconds > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
        }
    }
}

/// Kimai's `visible` filter: 1 lists visible records, 2 hidden ones, 3 both.
fn visible_or_not() -> [(&'static str, String); 1] {
    [("visible", "3".to_string())]
}

/// `2026-12-15T00:00:00`: what the list's `begin` and `end` parameters take. Whole
/// seconds, and no offset.
fn wall_clock(time: DateTime) -> String {
    time.strftime("%Y-%m-%dT%H:%M:%S").to_string()
}

const CHANGES_PATH: &str = "sheaves/changes";

/// The fields of an update that are set, as Kimai's `PATCH` takes them.
fn update_fields(update: &TimesheetUpdate<'_>) -> serde_json::Map<String, serde_json::Value> {
    let mut body = serde_json::Map::new();
    if let Some(project) = update.project {
        body.insert("project".into(), project.into());
    }
    if let Some(activity) = update.activity {
        body.insert("activity".into(), activity.into());
    }
    if let Some(begin) = update.begin {
        body.insert("begin".into(), format_time(begin).into());
    }
    if let Some(end) = update.end {
        body.insert("end".into(), format_time(end).into());
    }
    if let Some(description) = update.description {
        body.insert("description".into(), description.into());
    }
    body
}

/// A new entry's fields, as Kimai's create takes them.
fn timesheet_fields(new: &NewTimesheet<'_>) -> serde_json::Map<String, serde_json::Value> {
    let mut body = serde_json::Map::new();
    body.insert("project".into(), new.project.into());
    body.insert("activity".into(), new.activity.into());
    body.insert("begin".into(), format_time(new.begin).into());
    if let Some(end) = new.end {
        body.insert("end".into(), format_time(end).into());
    }
    if let Some(description) = new.description {
        body.insert("description".into(), description.into());
    }
    if !new.tags.is_empty() {
        body.insert("tags".into(), new.tags.join(",").into());
    }
    body
}

fn decode<T: DeserializeOwned>(data: &[u8], endpoint: &str) -> Result<T, ServerError> {
    decode_described(data).map_err(|detail| ServerError::Decoding {
        endpoint: endpoint.to_string(),
        detail,
    })
}

/// Kimai refuses a form with
/// `{"code":400,"message":"Validation Failed","errors":{"children":{"begin":{},
/// "project":{"errors":["…"]}}}}`: the reasons sit under the field that caused them,
/// and a refusal that concerns the whole form sits in `errors.errors`. Other
/// refusals have only `{"code":…,"message":"…"}`.
fn error_message(data: &[u8]) -> String {
    let Ok(serde_json::Value::Object(object)) = serde_json::from_slice(data) else {
        return String::new();
    };
    let mut reasons: Vec<String> = Vec::new();
    if let Some(errors) = object.get("errors") {
        collect_errors(errors, None, &mut reasons);
    }
    let message = object
        .get("message")
        .and_then(|message| message.as_str())
        .unwrap_or_default();
    if reasons.is_empty() {
        return message.to_string();
    }
    format!("{message}: {}", reasons.join("; "))
}

fn collect_errors(node: &serde_json::Value, field: Option<&str>, reasons: &mut Vec<String>) {
    let Some(object) = node.as_object() else {
        return;
    };
    if let Some(serde_json::Value::Array(errors)) = object.get("errors") {
        for error in errors.iter().filter_map(|error| error.as_str()) {
            reasons.push(match field {
                Some(field) => format!("{field}: {error}"),
                None => error.to_string(),
            });
        }
    }
    if let Some(serde_json::Value::Object(children)) = object.get("children") {
        for (name, child) in children {
            collect_errors(child, Some(name), reasons);
        }
    }
}
