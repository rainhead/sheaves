use std::sync::Arc;

use jiff::Timestamp;
use jiff::civil::date;
use uuid::Uuid;

use super::*;
use crate::calendar_date::Weekday;
use crate::test_support::{Scripted, StubTransport};
use crate::transport::Method;

const USER_ME: &str = include_str!("fixtures/user_me.json");
const CONFIG: &str = include_str!("fixtures/config_timesheet.json");
const CUSTOMERS: &str = include_str!("fixtures/customers.json");
const PROJECTS: &str = include_str!("fixtures/projects.json");
const ACTIVITIES: &str = include_str!("fixtures/activities.json");
const TIMESHEET: &str = include_str!("fixtures/timesheet.json");
const INVOICED: &str = include_str!("fixtures/timesheet_invoiced.json");
const CREATED: &str = include_str!("fixtures/timesheet_created.json");
const WITH_PRESENCE: &str = include_str!("fixtures/timesheet_with_presence.json");
const LIST: &str = include_str!("fixtures/timesheets_list.json");
const ACTIVE: &str = include_str!("fixtures/timesheets_active.json");
const VALIDATION_ERROR: &str = include_str!("fixtures/validation_error.json");

const SERVER: &str = "https://kimai.example:8447";

fn credentials() -> Credentials {
    Credentials::new(SERVER, "sekrit")
}

fn client(transport: &Arc<StubTransport>) -> KimaiClient {
    KimaiClient::new(Some(credentials()), transport.clone(), 0.0)
}

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

mod credentials_and_urls {
    use super::*;

    #[test]
    fn trims_both_values() {
        let credentials = Credentials::new("  https://k.example \n", " tok\t");
        assert_eq!(credentials.server, "https://k.example");
        assert_eq!(credentials.token, "tok");
        assert!(credentials.is_complete());
        assert!(!Credentials::new("https://k.example", " ").is_complete());
    }

    #[test]
    fn api_base_accepts_a_trailing_slash_or_none() {
        for server in [
            "https://k.example:8447",
            "https://k.example:8447/",
            "https://k.example:8447//",
        ] {
            let base = Credentials::new(server, "t").api_base().unwrap();
            assert_eq!(base.as_str(), "https://k.example:8447/api/");
        }
        // A server kept under a path stays under it.
        let base = Credentials::new("https://k.example/kimai/", "t")
            .api_base()
            .unwrap();
        assert_eq!(base.as_str(), "https://k.example/kimai/api/");
    }

    #[test]
    fn api_base_refuses_what_is_not_a_web_address() {
        for server in ["kimai", "ftp://k.example", "mailto:a@b.example"] {
            assert_eq!(
                Credentials::new(server, "t").api_base(),
                Err(ServerError::BadAddress),
                "{server}"
            );
        }
    }

    #[test]
    fn debug_never_prints_the_token() {
        let text = format!("{:?}", credentials());
        assert!(text.contains(SERVER));
        assert!(!text.contains("sekrit"));
    }

    #[tokio::test]
    async fn every_request_carries_the_bearer_token() {
        let transport = StubTransport::body(USER_ME);
        client(&transport).current_user().await.unwrap();

        let request = transport.request(0);
        assert_eq!(request.method, Method::Get);
        assert_eq!(
            request.url.as_str(),
            "https://kimai.example:8447/api/users/me"
        );
        assert_eq!(request.header("Authorization"), Some("Bearer sekrit"));
        assert_eq!(request.header("Accept"), Some("application/json"));
    }

    #[tokio::test]
    async fn requires_credentials() {
        let client = KimaiClient::new(None, StubTransport::body("{}"), 0.0);
        assert_eq!(client.current_user().await, Err(ServerError::NotConfigured));
        assert!(!client.is_configured());
        client.set_credentials(Some(credentials()));
        assert!(client.is_configured());
        assert_eq!(client.installed_credentials(), Some(credentials()));
    }

    #[tokio::test]
    async fn a_bad_address_is_reported_before_any_request() {
        let transport = StubTransport::body("{}");
        let client = KimaiClient::new(Some(Credentials::new("kimai", "t")), transport.clone(), 0.0);
        assert_eq!(client.current_user().await, Err(ServerError::BadAddress));
        assert_eq!(transport.request_count(), 0);
    }
}

mod times {
    use super::*;
    use crate::kimai::models::{format_time, parse_time};

    #[test]
    fn reads_the_offset_without_a_colon() {
        assert_eq!(
            parse_time("2026-12-15T09:00:00-0800").unwrap(),
            at("2026-12-15T17:00:00Z")
        );
        assert_eq!(
            parse_time("2026-12-15T09:00:00+0530").unwrap(),
            at("2026-12-15T03:30:00Z")
        );
    }

    #[test]
    fn reads_the_usual_spellings_too() {
        let expected = at("2026-12-15T17:00:00Z");
        assert_eq!(parse_time("2026-12-15T09:00:00-08:00").unwrap(), expected);
        assert_eq!(parse_time("2026-12-15T17:00:00Z").unwrap(), expected);
        assert!(parse_time("yesterday").is_err());
    }

    #[test]
    fn the_repeated_hour_when_clocks_go_back_reads_as_two_instants() {
        // On 2026-11-01 in Los Angeles, 01:30 happens twice.
        let first = parse_time("2026-11-01T01:30:00-0700").unwrap();
        let second = parse_time("2026-11-01T01:30:00-0800").unwrap();
        assert_eq!(second.as_second() - first.as_second(), 3600);
    }

    #[test]
    fn writes_utc_with_z_and_whole_seconds() {
        assert_eq!(
            format_time(at("2026-12-15T17:00:00Z")),
            "2026-12-15T17:00:00Z"
        );
        // An offset becomes the same instant in UTC.
        assert_eq!(
            format_time(at("2026-12-15T09:00:00-08:00")),
            "2026-12-15T17:00:00Z"
        );
        // A fraction is dropped, not rounded, as Kimai drops it.
        assert_eq!(
            format_time(at("2026-12-15T17:00:00.987654Z")),
            "2026-12-15T17:00:00Z"
        );
        assert_eq!(
            format_time(at("1969-12-31T23:59:59.5Z")),
            "1969-12-31T23:59:59Z"
        );
    }
}

mod fixtures_decode {
    use super::*;

    #[tokio::test]
    async fn user() {
        let user = client(&StubTransport::body(USER_ME))
            .current_user()
            .await
            .unwrap();
        assert_eq!(user.id, 2);
        assert_eq!(user.username, "pat");
        assert_eq!(user.alias, None);
        assert_eq!(user.display_name(), "pat");
        assert_eq!(user.timezone, "America/Los_Angeles");
        assert_eq!(user.preference("work_monday"), Some("28800"));
        // Null in the response.
        assert_eq!(user.preference("work_start_day"), None);
        assert_eq!(user.preference("no_such_thing"), None);
        assert_eq!(user.first_weekday(), Some(Weekday::Monday));
        assert_eq!(user.weekly_capacity_seconds(), 5 * 8 * 3600);
    }

    #[test]
    fn first_weekday_and_capacity_tolerate_odd_preferences() {
        let user = |preferences: &str| -> User {
            serde_json::from_str(&format!(
                r#"{{"id":1,"username":"u","alias":"Ada","preferences":{preferences}}}"#
            ))
            .unwrap()
        };
        let odd = user(
            r#"[{"name":"first_weekday","value":"Sunday"},
                {"name":"work_monday","value":"3600"},
                {"name":"work_tuesday","value":"lots"},
                {"name":"work_wednesday","value":null},
                {"name":"work_thursday","value":7200}]"#,
        );
        assert_eq!(odd.first_weekday(), Some(Weekday::Sunday));
        assert_eq!(odd.weekly_capacity_seconds(), 3600 + 7200);
        assert_eq!(odd.display_name(), "Ada");

        let tuesday = user(r#"[{"name":"first_weekday","value":"tuesday"}]"#);
        assert_eq!(tuesday.first_weekday(), None);
        assert_eq!(tuesday.weekly_capacity_seconds(), 0);
        assert_eq!(user("[]").first_weekday(), None);
        assert_eq!(odd.timezone, "");
    }

    #[tokio::test]
    async fn config() {
        let transport = StubTransport::body(CONFIG);
        let config = client(&transport).timesheet_config().await.unwrap();
        assert_eq!(
            transport.request(0).url.as_str(),
            "https://kimai.example:8447/api/config/timesheet"
        );
        assert_eq!(config.tracking_mode, "default");
        assert_eq!(config.active_entries_hard_limit, 1);
        assert!(config.is_allow_future_times);
        assert!(config.is_allow_overlapping);
    }

    #[tokio::test]
    async fn customers_projects_and_activities() {
        let transport = StubTransport::new(vec![
            Scripted::ok(CUSTOMERS),
            Scripted::ok(PROJECTS),
            Scripted::ok(ACTIVITIES),
        ]);
        let client = client(&transport);

        let customers = client.customers().await.unwrap();
        assert_eq!(customers.len(), 1);
        assert_eq!(customers[0].name, "Acme Example");
        assert_eq!(customers[0].currency.as_deref(), Some("USD"));

        let projects = client.projects().await.unwrap();
        assert_eq!(projects.len(), 2);
        let retainer = projects.iter().find(|project| project.id == 2).unwrap();
        assert_eq!(retainer.customer, 1);
        assert!(!retainer.global_activities);
        assert_eq!(retainer.budget, 5000.0);
        assert_eq!(retainer.time_budget, 360_000);
        assert_eq!(retainer.budget_type.as_deref(), Some("month"));
        let website = projects.iter().find(|project| project.id == 1).unwrap();
        assert!(website.global_activities);
        assert_eq!(website.budget_type, None);
        assert_eq!(website.budget, 0.0);

        let activities = client.activities().await.unwrap();
        assert_eq!(activities.len(), 3);
        let meetings = activities.iter().find(|activity| activity.id == 1).unwrap();
        assert_eq!(meetings.project, None);
        let triage = activities.iter().find(|activity| activity.id == 2).unwrap();
        assert_eq!(triage.project, Some(2));

        for (index, path) in ["customers", "projects", "activities"].iter().enumerate() {
            let url = transport.request(index).url;
            assert_eq!(url.path(), format!("/api/{path}"));
            assert_eq!(url.query(), Some("visible=3"));
        }
    }

    /// Old entries name hidden projects, so the lists keep them; only the targets
    /// a timer can start on leave them out.
    #[tokio::test]
    async fn hidden_records_are_listed_but_offer_no_targets() {
        let transport = StubTransport::new(vec![
            Scripted::ok(r#"[{"id":1,"name":"A","visible":true}]"#),
            Scripted::ok(
                r#"[{"id":1,"name":"P","customer":1,"visible":false,"globalActivities":true},
                    {"id":2,"name":"Q","customer":1,"globalActivities":true}]"#,
            ),
            Scripted::ok(
                r#"[{"id":1,"name":"X","project":null,"visible":false},
                    {"id":2,"name":"Y","project":null,"visible":true}]"#,
            ),
        ]);
        let client = client(&transport);
        let customers = client.customers().await.unwrap();
        let projects = client.projects().await.unwrap();
        assert_eq!(projects.iter().map(|p| p.id).collect::<Vec<_>>(), [1, 2]);
        let activities = client.activities().await.unwrap();
        assert_eq!(activities.iter().map(|a| a.id).collect::<Vec<_>>(), [1, 2]);
        let targets = timer_targets(&customers, &projects, &activities);
        let pairs: Vec<(i64, i64)> = targets.iter().map(|t| (t.project.id, t.task.id)).collect();
        assert_eq!(pairs, [(2, 2)]);
    }

    #[test]
    fn timer_targets_pair_each_project_with_its_own_and_the_global_activities() {
        let customers: Vec<Customer> = serde_json::from_str(CUSTOMERS).unwrap();
        let projects: Vec<Project> = serde_json::from_str(PROJECTS).unwrap();
        let activities: Vec<Activity> = serde_json::from_str(ACTIVITIES).unwrap();

        let targets = timer_targets(&customers, &projects, &activities);
        let labels: Vec<String> = targets
            .iter()
            .map(|target| format!("{}:{}", target.project.name, target.task.name))
            .collect();
        // Support Retainer forbids global activities, so it has only Triage.
        // Website Redesign has its own Design, then the global Meetings.
        assert_eq!(
            labels,
            [
                "Support Retainer:Triage",
                "Website Redesign:Design",
                "Website Redesign:Meetings"
            ]
        );
        assert!(targets.iter().all(|target| {
            target
                .client
                .as_ref()
                .map(|client| (client.id, client.name.as_str()))
                == Some((1, "Acme Example"))
        }));
        assert_eq!(targets[0].id(), "2:2");
    }

    /// Kimai refuses a new entry under a hidden customer, so a visible project and
    /// activity there must not be offered. The customer stays in the list that
    /// names old entries.
    #[test]
    fn timer_targets_skip_projects_of_hidden_customers() {
        let mut customers: Vec<Customer> = serde_json::from_str(CUSTOMERS).unwrap();
        let projects: Vec<Project> = serde_json::from_str(PROJECTS).unwrap();
        let activities: Vec<Activity> = serde_json::from_str(ACTIVITIES).unwrap();
        assert!(!timer_targets(&customers, &projects, &activities).is_empty());
        customers[0].visible = false;
        assert!(timer_targets(&customers, &projects, &activities).is_empty());
        assert_eq!(customers.len(), 1);
    }

    #[test]
    fn timer_targets_skip_hidden_projects_and_activities() {
        let customers: Vec<Customer> = serde_json::from_str(CUSTOMERS).unwrap();
        let mut projects: Vec<Project> = serde_json::from_str(PROJECTS).unwrap();
        let mut activities: Vec<Activity> = serde_json::from_str(ACTIVITIES).unwrap();
        projects[0].visible = false; // Support Retainer
        activities.iter_mut().find(|a| a.id == 1).unwrap().visible = false;

        let targets = timer_targets(&customers, &projects, &activities);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].task.name, "Design");
        // A customer the list doesn't carry leaves the client empty.
        assert_eq!(timer_targets(&[], &projects, &activities)[0].client, None);
    }

    #[test]
    fn timesheet_with_a_create_id() {
        let entry: Timesheet = serde_json::from_str(TIMESHEET).unwrap();
        assert_eq!(entry.id, 4);
        assert_eq!(entry.begin, at("2026-12-15T20:00:00Z"));
        assert_eq!(entry.end, Some(at("2026-12-15T20:20:00Z")));
        assert!(!entry.is_running());
        assert_eq!(entry.duration, 1200);
        assert_eq!(entry.description, "Review comments");
        assert_eq!(entry.user, 2);
        assert_eq!(entry.project, EntryRef { id: 1, name: None });
        assert_eq!(entry.activity.id, 3);
        assert!(!entry.exported);
        assert!(entry.billable);
        assert_eq!(entry.rate, Some(0.0));
        assert!(entry.tags.is_empty());
        assert_eq!(
            entry.meta(fields::CREATE_ID),
            Some("6f1c2f0e-3b52-4c1e-9d0a-7c1a2b3c4d5e")
        );
        // Present but null, and absent altogether.
        assert_eq!(entry.meta(fields::PRESENCE), None);
        assert_eq!(entry.meta(fields::HARVEST_ID), None);
        assert_eq!(entry.meta("nonsense"), None);
    }

    #[test]
    fn an_invoiced_timesheet_is_exported() {
        let entry: Timesheet = serde_json::from_str(INVOICED).unwrap();
        assert!(entry.exported);
        assert_eq!(entry.begin, at("2026-12-10T17:00:00Z"));
    }

    #[test]
    fn a_created_timesheet() {
        let entry: Timesheet = serde_json::from_str(CREATED).unwrap();
        assert_eq!(entry.id, 7);
        assert_eq!(
            entry.meta(fields::CREATE_ID),
            Some("0b8e5c52-7a41-4f0e-8d57-2f6a1c9e3b10")
        );
    }

    #[test]
    fn a_timesheet_with_presence() {
        let entry: Timesheet = serde_json::from_str(WITH_PRESENCE).unwrap();
        assert!(entry.is_running());
        assert_eq!(entry.duration, 0);
        assert_eq!(
            entry.meta(fields::PRESENCE),
            Some(r#"{"hostess":"2026-12-16T06:50:00Z"}"#)
        );
    }

    #[test]
    fn an_empty_custom_field_reads_as_absent() {
        let entry: Timesheet = serde_json::from_str(
            r#"{"id":1,"begin":"2026-12-15T09:00:00-0800","end":null,"user":2,
                "project":1,"activity":1,
                "metaFields":[{"name":"sheaves_presence","value":""}]}"#,
        )
        .unwrap();
        assert_eq!(entry.meta(fields::PRESENCE), None);
        // The fields a role may not see are simply missing.
        assert_eq!(entry.rate, None);
        assert_eq!(entry.description, "");
    }

    #[tokio::test]
    async fn the_list_names_projects_and_activities_by_id() {
        let transport =
            StubTransport::new(vec![Scripted::ok(LIST).with_header("X-Total-Pages", "1")]);
        let entries = client(&transport)
            .timesheets(&TimesheetQuery::default())
            .await
            .unwrap();
        assert_eq!(entries.len(), 5);
        let running = entries.iter().find(|entry| entry.is_running()).unwrap();
        assert_eq!(running.id, 6);
        assert_eq!(running.project, EntryRef { id: 2, name: None });
        assert_eq!(running.begin, at("2026-12-16T06:16:54Z"));
    }

    #[tokio::test]
    async fn the_active_list_spells_out_project_and_activity() {
        let transport = StubTransport::body(ACTIVE);
        let active = client(&transport).active_timesheets().await.unwrap();
        assert_eq!(
            transport.request(0).url.as_str(),
            "https://kimai.example:8447/api/timesheets/active"
        );
        assert_eq!(active.len(), 1);
        let entry = &active[0];
        assert!(entry.is_running());
        assert_eq!(entry.user, 2);
        assert_eq!(
            entry.project,
            EntryRef {
                id: 2,
                name: Some("Support Retainer".into())
            }
        );
        assert_eq!(
            entry.activity,
            EntryRef {
                id: 2,
                name: Some("Triage".into())
            }
        );
        assert_eq!(entry.description, "Printer outage");
        // The same entry as the list gave it, apart from the names.
        let listed: Vec<Timesheet> = serde_json::from_str(LIST).unwrap();
        let same = listed.iter().find(|listed| listed.id == entry.id).unwrap();
        assert_eq!(same.begin, entry.begin);
        assert_eq!(same.project.id, entry.project.id);
    }

    #[tokio::test]
    async fn one_timesheet() {
        let transport = StubTransport::body(TIMESHEET);
        let entry = client(&transport).timesheet(4).await.unwrap();
        assert_eq!(entry.id, 4);
        assert_eq!(
            transport.request(0).url.as_str(),
            "https://kimai.example:8447/api/timesheets/4"
        );
    }

    #[tokio::test]
    async fn a_response_of_the_wrong_shape_names_the_field() {
        let transport =
            StubTransport::body(r#"[{"id":1,"begin":"later","user":2,"project":1,"activity":1}]"#);
        let error = client(&transport)
            .timesheets(&TimesheetQuery::default())
            .await
            .unwrap_err();
        let ServerError::Decoding { endpoint, detail } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(endpoint, "timesheets");
        assert!(detail.contains("begin"), "{detail}");
        assert!(!error.is_transient());
    }
}

mod listing_timesheets {
    use super::*;

    fn entry(id: i64) -> serde_json::Value {
        serde_json::json!({
            "id": id, "begin": "2026-12-15T09:00:00-0800", "end": "2026-12-15T10:00:00-0800",
            "duration": 3600, "user": 2, "project": 1, "activity": 1
        })
    }

    fn page(ids: std::ops::Range<i64>, total_pages: &str) -> Scripted {
        let body = serde_json::Value::Array(ids.map(entry).collect()).to_string();
        Scripted::ok(&body).with_header("x-total-pages", total_pages)
    }

    /// The user connects to another server while the first page is on its way.
    /// Every page of one list must be asked of the server the list began on, with
    /// its token.
    #[tokio::test]
    async fn every_page_uses_the_credentials_the_list_began_with() {
        use crate::test_support::Held;
        let transport = StubTransport::new(vec![page(0..1, "2"), page(1..2, "2")]);
        let held = Held::new(transport.clone(), "page=1");
        held.hold();
        let client = Arc::new(KimaiClient::new(Some(credentials()), held.clone(), 0.0));
        let reading = tokio::spawn({
            let client = client.clone();
            async move { client.timesheets(&TimesheetQuery::default()).await }
        });
        // Waits for page one to reach the hold, or for the list to end without
        // it (an error before the request), which would otherwise spin forever.
        let waited = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while held.held() == 0 && !reading.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(waited.is_ok(), "page one never reached the hold");
        if reading.is_finished() {
            panic!(
                "the list ended before page one was held: {:?}",
                reading.await
            );
        }
        client.set_credentials(Some(Credentials::new("https://other.example", "other")));
        held.release();
        assert_eq!(reading.await.unwrap().unwrap().len(), 2);

        let second = transport.request(1);
        assert_eq!(second.url.host_str(), Some("kimai.example"));
        assert!(
            second
                .headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer sekrit")
        );
    }

    #[tokio::test]
    async fn sends_the_filters_as_kimai_reads_them() {
        let transport = StubTransport::new(vec![page(0..1, "1")]);
        let query = TimesheetQuery {
            user: Some(2),
            begin: Some(date(2026, 12, 15).at(0, 0, 0, 0)),
            end: Some(date(2026, 12, 15).at(23, 59, 59, 999_000_000)),
            project: Some(7),
        };
        client(&transport).timesheets(&query).await.unwrap();

        let url = transport.request(0).url;
        assert_eq!(url.path(), "/api/timesheets");
        let params: Vec<(String, String)> = url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        let expected: Vec<(String, String)> = [
            ("user", "2"),
            // Wall-clock text in the user's zone: no offset, no fraction.
            ("begin", "2026-12-15T00:00:00"),
            ("end", "2026-12-15T23:59:59"),
            ("project", "7"),
            ("size", "500"),
            ("page", "1"),
        ]
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        assert_eq!(params, expected);
    }

    #[tokio::test]
    async fn without_a_filter_only_the_paging_is_sent() {
        let transport = StubTransport::new(vec![page(0..1, "1")]);
        client(&transport)
            .timesheets(&TimesheetQuery::default())
            .await
            .unwrap();
        assert_eq!(transport.request(0).url.query(), Some("size=500&page=1"));
    }

    #[tokio::test]
    async fn fetches_every_page_the_server_counts() {
        let transport = StubTransport::new(vec![page(0..3, "3"), page(3..6, "3"), page(6..7, "3")]);
        let entries = client(&transport)
            .timesheets(&TimesheetQuery::default())
            .await
            .unwrap();

        assert_eq!(
            entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            (0..7).collect::<Vec<_>>()
        );
        assert_eq!(transport.request_count(), 3);
        for (index, page) in ["1", "2", "3"].iter().enumerate() {
            let url = transport.request(index).url;
            let pairs: Vec<_> = url.query_pairs().collect();
            assert!(pairs.iter().any(|(k, v)| k == "page" && v == page), "{url}");
            assert!(
                pairs.iter().any(|(k, v)| k == "size" && v == "500"),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn an_empty_list_is_one_request() {
        let transport =
            StubTransport::new(vec![Scripted::ok("[]").with_header("X-Total-Pages", "1")]);
        let entries = client(&transport)
            .timesheets(&TimesheetQuery::default())
            .await
            .unwrap();
        assert!(entries.is_empty());
        assert_eq!(transport.request_count(), 1);
    }

    #[tokio::test]
    async fn without_the_paging_headers_it_stops_at_a_short_page() {
        let full = serde_json::Value::Array((0..500).map(entry).collect()).to_string();
        let transport = StubTransport::new(vec![
            Scripted::ok(&full),
            Scripted::ok(&serde_json::Value::Array(vec![entry(500)]).to_string()),
        ]);
        let entries = client(&transport)
            .timesheets(&TimesheetQuery::default())
            .await
            .unwrap();
        assert_eq!(entries.len(), 501);
        assert_eq!(transport.request_count(), 2);
    }

    #[tokio::test]
    async fn a_failure_on_a_later_page_is_the_failure_of_the_whole_list() {
        let transport = StubTransport::new(vec![page(0..2, "2"), Scripted::status(403, "{}")]);
        assert_eq!(
            client(&transport)
                .timesheets(&TimesheetQuery::default())
                .await,
            Err(ServerError::Forbidden)
        );
    }
}

mod writing_timesheets {
    use super::*;

    #[tokio::test]
    async fn creates_a_finished_entry_with_its_create_id() {
        let transport = StubTransport::body(CREATED);
        let id = Uuid::parse_str("0b8e5c52-7a41-4f0e-8d57-2f6a1c9e3b10").unwrap();
        let entry = client(&transport)
            .create_timesheet(&NewTimesheet {
                project: 1,
                activity: 1,
                // An offset in, UTC with Z out; a fraction is dropped.
                begin: at("2026-12-15T13:00:00.4-08:00"),
                end: Some(at("2026-12-15T21:15:00Z")),
                description: Some("Planning call"),
                create_id: Some(id),
                tags: &[],
            })
            .await
            .unwrap();
        assert_eq!(entry.id, 7);

        let request = transport.request(0);
        assert_eq!(request.method, Method::Post);
        assert_eq!(
            request.url.as_str(),
            "https://kimai.example:8447/api/timesheets"
        );
        assert_eq!(
            request.header("X-Sheaves-Create-Id"),
            Some("0b8e5c52-7a41-4f0e-8d57-2f6a1c9e3b10")
        );
        assert_eq!(request.header("Content-Type"), Some("application/json"));
        assert_eq!(
            request.json(),
            serde_json::json!({
                "project": 1,
                "activity": 1,
                "begin": "2026-12-15T21:00:00Z",
                "end": "2026-12-15T21:15:00Z",
                "description": "Planning call"
            })
        );
    }

    #[tokio::test]
    async fn a_running_create_has_no_end_and_a_bare_one_has_no_description_or_header() {
        let transport = StubTransport::body(TIMESHEET);
        client(&transport)
            .create_timesheet(&NewTimesheet {
                project: 2,
                activity: 5,
                begin: at("2026-12-15T17:00:00Z"),
                end: None,
                description: None,
                create_id: None,
                tags: &[],
            })
            .await
            .unwrap();

        let request = transport.request(0);
        assert_eq!(request.header("X-Sheaves-Create-Id"), None);
        assert_eq!(
            request.json(),
            serde_json::json!({"project": 2, "activity": 5, "begin": "2026-12-15T17:00:00Z"})
        );
    }

    #[tokio::test]
    async fn an_update_sends_only_the_fields_that_are_set() {
        let transport = StubTransport::new(vec![
            Scripted::ok(TIMESHEET),
            Scripted::ok(TIMESHEET),
            Scripted::ok(TIMESHEET),
        ]);
        let client = client(&transport);

        client
            .update_timesheet(
                9,
                &TimesheetUpdate {
                    end: Some(at("2026-12-15T18:30:00Z")),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        client
            .update_timesheet(
                9,
                &TimesheetUpdate {
                    project: Some(1),
                    activity: Some(3),
                    begin: Some(at("2026-12-15T17:00:00Z")),
                    description: Some(""),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // Nothing set: an empty object, which changes nothing.
        client
            .update_timesheet(9, &TimesheetUpdate::default())
            .await
            .unwrap();

        let first = transport.request(0);
        assert_eq!(first.method, Method::Patch);
        assert_eq!(
            first.url.as_str(),
            "https://kimai.example:8447/api/timesheets/9"
        );
        assert_eq!(
            first.json(),
            serde_json::json!({"end": "2026-12-15T18:30:00Z"})
        );
        assert_eq!(
            transport.request(1).json(),
            serde_json::json!({
                "project": 1, "activity": 3, "begin": "2026-12-15T17:00:00Z", "description": ""
            })
        );
        assert_eq!(transport.request(2).json(), serde_json::json!({}));
    }

    #[tokio::test]
    async fn deletes() {
        let transport = StubTransport::new(vec![Scripted::status(204, "")]);
        client(&transport).delete_timesheet(9).await.unwrap();

        let request = transport.request(0);
        assert_eq!(request.method, Method::Delete);
        assert_eq!(
            request.url.as_str(),
            "https://kimai.example:8447/api/timesheets/9"
        );
        assert!(request.body.is_none());
    }

    #[tokio::test]
    async fn sets_a_custom_field() {
        let transport =
            StubTransport::new(vec![Scripted::ok(WITH_PRESENCE), Scripted::ok(TIMESHEET)]);
        let client = client(&transport);
        let entry = client
            .set_meta(6, fields::PRESENCE, r#"{"hostess":"2026-12-16T06:50:00Z"}"#)
            .await
            .unwrap();
        assert_eq!(entry.id, 6);
        // Clearing a field sends empty text; the API takes no null.
        client.set_meta(6, fields::PRESENCE, "").await.unwrap();

        let request = transport.request(0);
        assert_eq!(request.method, Method::Patch);
        assert_eq!(
            request.url.as_str(),
            "https://kimai.example:8447/api/timesheets/6/meta"
        );
        assert_eq!(
            request.json(),
            serde_json::json!({
                "name": "sheaves_presence",
                "value": "{\"hostess\":\"2026-12-16T06:50:00Z\"}"
            })
        );
        assert_eq!(
            transport.request(1).json(),
            serde_json::json!({"name": "sheaves_presence", "value": ""})
        );
    }
}

mod errors_and_retries {
    use super::*;

    async fn status_of(status: u16, body: &str) -> ServerError {
        let transport = StubTransport::new(vec![Scripted::status(status, body)]);
        client(&transport).timesheet(1).await.unwrap_err()
    }

    #[tokio::test]
    async fn maps_the_statuses() {
        assert_eq!(
            status_of(401, r#"{"code":401,"message":"Unauthorized"}"#).await,
            ServerError::Unauthorized
        );
        assert_eq!(
            status_of(403, r#"{"code":403,"message":"Forbidden"}"#).await,
            ServerError::Forbidden
        );
        assert_eq!(
            status_of(404, r#"{"code":404,"message":"Not Found"}"#).await,
            ServerError::NotFound
        );
        assert_eq!(
            status_of(409, r#"{"code":409,"message":"Conflict"}"#).await,
            ServerError::Rejected {
                status: 409,
                message: "Conflict".into()
            }
        );
        assert_eq!(
            status_of(400, "<html>").await,
            ServerError::Rejected {
                status: 400,
                message: String::new()
            }
        );
    }

    #[tokio::test]
    async fn the_messages_speak_of_the_kimai_server() {
        for error in [
            ServerError::Unauthorized,
            ServerError::Forbidden,
            ServerError::NotFound,
            ServerError::Server { status: 502 },
            ServerError::Rejected {
                status: 400,
                message: String::new(),
            },
            ServerError::InvalidResponse,
            ServerError::RateLimited { retry_after: 4.0 },
        ] {
            assert!(error.to_string().contains("Kimai server"), "{error}");
            assert!(!error.to_string().contains("Harvest"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_refused_form_reports_the_fields() {
        let error = status_of(400, VALIDATION_ERROR).await;
        assert_eq!(
            error,
            ServerError::Rejected {
                status: 400,
                message: "Validation Failed: activity: The selected choice is invalid.; \
                          project: The selected choice is invalid."
                    .into()
            }
        );
        assert_eq!(
            error.to_string(),
            "Validation Failed: activity: The selected choice is invalid.; \
             project: The selected choice is invalid."
        );
        assert!(!error.is_transient());
    }

    #[tokio::test]
    async fn a_form_wide_error_is_reported_without_a_field() {
        let error = status_of(
            400,
            r#"{"code":400,"message":"Validation Failed","errors":{"errors":["Timesheet is locked."],"children":{"begin":{}}}}"#,
        )
        .await;
        assert_eq!(error.to_string(), "Validation Failed: Timesheet is locked.");
    }

    #[tokio::test]
    async fn retries_a_429_after_the_wait_it_asked_for() {
        let transport = StubTransport::new(vec![
            Scripted::status(429, "").with_header("Retry-After", "2"),
            Scripted::ok(TIMESHEET),
        ]);
        let entry = client(&transport).timesheet(4).await.unwrap();
        assert_eq!(entry.id, 4);
        assert_eq!(transport.request_count(), 2);
        // The retry is the same request.
        assert_eq!(transport.request(1).url, transport.request(0).url);
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_scales_with_the_backoff_scale() {
        let transport = StubTransport::new(vec![
            Scripted::status(429, "").with_header("Retry-After", "10"),
            Scripted::ok(TIMESHEET),
        ]);
        let client = KimaiClient::new(Some(credentials()), transport.clone(), 0.5);
        let started = tokio::time::Instant::now();
        client.timesheet(4).await.unwrap();
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn gives_up_on_a_long_rate_limit_and_after_three_retries() {
        let transport = StubTransport::new(vec![
            Scripted::status(429, "").with_header("Retry-After", "300"),
        ]);
        assert_eq!(
            client(&transport).timesheet(1).await,
            Err(ServerError::RateLimited { retry_after: 300.0 })
        );
        assert_eq!(transport.request_count(), 1);

        let transport = StubTransport::new(vec![Scripted::status(429, ""); 5]);
        assert_eq!(
            client(&transport).timesheet(1).await,
            Err(ServerError::RateLimited { retry_after: 15.0 })
        );
        assert_eq!(transport.request_count(), 4);
    }

    #[tokio::test]
    async fn retries_a_5xx_on_a_read() {
        let transport = StubTransport::new(vec![
            Scripted::status(502, ""),
            Scripted::status(503, ""),
            Scripted::ok(TIMESHEET),
        ]);
        client(&transport).timesheet(4).await.unwrap();
        assert_eq!(transport.request_count(), 3);

        let transport = StubTransport::new(vec![Scripted::status(500, ""); 4]);
        let error = client(&transport).timesheet(4).await.unwrap_err();
        assert_eq!(error, ServerError::Server { status: 500 });
        assert!(error.is_transient());
        assert_eq!(transport.request_count(), 4);
    }

    #[tokio::test]
    async fn retries_a_5xx_on_a_patch_and_a_delete() {
        let transport =
            StubTransport::new(vec![Scripted::status(500, ""), Scripted::ok(TIMESHEET)]);
        client(&transport)
            .update_timesheet(4, &TimesheetUpdate::default())
            .await
            .unwrap();
        assert_eq!(transport.request_count(), 2);

        let transport =
            StubTransport::new(vec![Scripted::status(500, ""), Scripted::status(204, "")]);
        client(&transport).delete_timesheet(4).await.unwrap();
        assert_eq!(transport.request_count(), 2);
    }

    #[tokio::test]
    async fn never_retries_a_post_that_got_a_5xx() {
        let transport = StubTransport::new(vec![Scripted::status(500, ""), Scripted::ok(CREATED)]);
        let error = client(&transport)
            .create_timesheet(&NewTimesheet {
                project: 1,
                activity: 1,
                begin: at("2026-12-15T17:00:00Z"),
                end: None,
                description: None,
                create_id: Some(Uuid::nil()),
                tags: &[],
            })
            .await
            .unwrap_err();
        assert_eq!(error, ServerError::Server { status: 500 });
        assert_eq!(transport.request_count(), 1);
    }

    #[tokio::test]
    async fn a_post_that_got_a_429_is_retried() {
        let transport = StubTransport::new(vec![
            Scripted::status(429, "").with_header("Retry-After", "1"),
            Scripted::ok(CREATED),
        ]);
        client(&transport)
            .create_timesheet(&NewTimesheet {
                project: 1,
                activity: 1,
                begin: at("2026-12-15T17:00:00Z"),
                end: None,
                description: None,
                create_id: None,
                tags: &[],
            })
            .await
            .unwrap();
        assert_eq!(transport.request_count(), 2);
    }

    #[tokio::test]
    async fn a_dead_transport_is_a_transient_failure() {
        // The stub has nothing left to say, as a connection that drops would.
        let transport = StubTransport::new(vec![]);
        let error = client(&transport).timesheet(4).await.unwrap_err();
        assert_eq!(error, ServerError::InvalidResponse);
        assert!(error.is_transient());
        assert!(!ServerError::Forbidden.is_transient());
        assert!(!ServerError::NotFound.is_transient());
    }
}

mod answers_that_are_not_the_plugins {
    use super::*;

    async fn delete_with(scripted: Scripted) -> Result<(Option<Timesheet>, Outcome), ServerError> {
        let transport = StubTransport::new(vec![scripted]);
        client(&transport)
            .apply_change(Uuid::new_v4(), "ab12", &Change::Delete { timesheet: 4 })
            .await
    }

    /// Kimai's router answers 404 when the plugin isn't loaded. That is not a
    /// missing entry, and a queue that took it for one would drop the change.
    #[tokio::test]
    async fn a_bare_404_is_a_missing_plugin_not_a_missing_entry() {
        let error = delete_with(Scripted::status(404, "{}")).await.unwrap_err();
        assert_eq!(error, ServerError::MissingPlugin);
        assert!(error.is_transient());
    }

    /// The same for a refusal, a success or a proxy's page, without the mark.
    #[tokio::test]
    async fn any_answer_without_the_mark_is_a_missing_plugin() {
        for status in [200, 204, 400, 403, 404] {
            let scripted = Scripted::status(status, "{}").with_header("X-Sheaves-Applied", "yes");
            assert_eq!(
                delete_with(scripted).await.unwrap_err(),
                ServerError::MissingPlugin,
                "{status}"
            );
        }
    }

    /// With the mark, a 404 is the plugin saying the entry isn't there.
    #[tokio::test]
    async fn a_marked_404_is_a_missing_entry() {
        let scripted = Scripted::status(404, "{}").with_header("X-Sheaves-Endpoint", "1");
        assert_eq!(
            delete_with(scripted).await.unwrap_err(),
            ServerError::NotFound
        );
    }

    /// A success from the plugin that doesn't say whether it applied the change
    /// can't be taken for applied, for any kind of change.
    #[tokio::test]
    async fn a_marked_success_without_the_applied_header_is_kept() {
        let scripted = Scripted::status(204, "").with_header("X-Sheaves-Endpoint", "1");
        assert_eq!(
            delete_with(scripted).await.unwrap_err(),
            ServerError::MissingPlugin
        );
    }
}
