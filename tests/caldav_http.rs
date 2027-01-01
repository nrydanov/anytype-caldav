//! The CalDAV facade driven through the real router with Calino's own request
//! bodies (Calino 0.33.4: `discovery.ts`, `CalDAVClient.ts`, tsdav's
//! calendar-query).

use std::{sync::Arc, time::Duration};

use anytype_caldav::{
    caldav::Credentials,
    config::{CalendarConfig, RemindersConfig},
    feed::FeedService,
    http::{self, AppState},
    model::{AnytypeDate, Task, TaskBatch},
    render::VTodoRenderer,
    source::{SourceError, TaskSource},
};
use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use base64::Engine;
use chrono::{TimeZone, Utc};
use chrono_tz::Europe::Saratov;
use http_body_util::BodyExt;
use tower::ServiceExt;

struct Fixed(Vec<Task>);

#[async_trait]
impl TaskSource for Fixed {
    async fn list_tasks(&self) -> Result<TaskBatch, SourceError> {
        Ok(TaskBatch {
            tasks: self.0.clone(),
            warnings: Vec::new(),
            members: Default::default(),
            account_holders: Default::default(),
        })
    }
}

fn task(id: &str, name: &str) -> Task {
    Task {
        object_id: id.into(),
        name: name.into(),
        scheduled: AnytypeDate::parse("2026-09-20T09:00:00Z"),
        deadline: None,
        week: None,
        done: false,
        reminder_leads: Vec::new(),
        tags: vec!["Финансы".into()],
        assignees: Vec::new(),
        ical_uid: None,
        object_url: None,
        last_modified: Some(Utc.with_ymd_and_hms(2026, 9, 15, 12, 0, 0).unwrap()),
    }
}

fn router() -> Router {
    let renderer = VTodoRenderer::new(
        CalendarConfig {
            timezone: Saratov,
            name: "Anytype Tasks".into(),
            date_only_timezone: Saratov,
            language: anytype_caldav::locale::Language::Ru,
        },
        RemindersConfig {
            enabled: false,
            lead_time: chrono::Duration::minutes(30),
            all_day_time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
        },
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
    );
    let feed = Arc::new(FeedService::new(
        Arc::new(Fixed(vec![
            task("bafyreiaaa", "Pay rent & bills <now>"),
            task("bafyreibbb", "Guitar"),
        ])),
        renderer,
        Duration::from_secs(30),
        Duration::from_secs(5),
    ));
    http::router(
        AppState {
            feed,
            allowed_origins: Arc::new(Vec::new()),
            #[cfg(feature = "builtin-push")]
            push: None,
            caldav: Some(Arc::new(Credentials::new("me", "pw"))),
            writer: None,
            events: None,
            events_in_tasks: false,
            calendar_names: Default::default(),
            documents: None,
        },
        "/f/secret/todos.ics",
    )
}

fn auth() -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("me:pw")
    )
}

async fn send(
    router: &Router,
    method: &str,
    path: &str,
    depth: Option<&str>,
    body: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, auth())
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8");
    if let Some(depth) = depth {
        request = request.header("Depth", depth);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

const PROBE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:displayname/></d:prop></d:propfind>"#;

const PRINCIPAL_QUERY: &str = r#"<?xml version="1.0" encoding="UTF-8" ?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal xmlns:d="DAV:"/></d:prop></d:propfind>"#;

const TODO_QUERY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VTODO"/></c:comp-filter></c:filter></c:calendar-query>"#;

#[tokio::test]
async fn without_credentials_the_facade_asks_for_them() {
    let response = router()
        .oneshot(
            Request::builder()
                .method("PROPFIND")
                .uri("/dav/")
                .body(Body::from(PROBE))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Basic ")
    );
}

/// Calino's well-known probe is a GET without credentials. Challenging it
/// made Firefox open its native sign-in dialog over the app.
#[tokio::test]
async fn a_credential_less_get_is_refused_without_a_browser_challenge() {
    for method in ["GET", "HEAD"] {
        let response = router()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/dav/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
        assert!(
            response.headers().get(header::WWW_AUTHENTICATE).is_none(),
            "{method}"
        );
    }
}

#[tokio::test]
async fn discovery_leads_from_the_base_to_a_read_only_task_collection() {
    let router = router();

    let (status, _, body) = send(&router, "PROPFIND", "/dav/", Some("0"), PROBE).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<d:current-user-principal><d:href>/dav/principal/</d:href>"),
        "{body}"
    );

    let (status, _, body) = send(
        &router,
        "PROPFIND",
        "/dav/principal/",
        Some("0"),
        PRINCIPAL_QUERY,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<c:calendar-home-set><d:href>/dav/calendars/</d:href>"),
        "{body}"
    );

    let (status, _, body) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), PROBE).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<d:href>/dav/calendars/tasks/</d:href>"),
        "{body}"
    );
    assert!(body.contains("<c:calendar/>"), "{body}");
    assert!(body.contains("<c:comp name=\"VTODO\"/>"), "{body}");
    assert!(body.contains("<cs:getctag>"), "{body}");
    assert!(
        body.contains("<d:privilege><d:read/></d:privilege>"),
        "{body}"
    );
    assert!(!body.contains("<d:write"), "{body}");
}

/// Thunderbird lists a calendar with a PROPFIND and fetches only the members
/// whose `getcontenttype` is `text/calendar` (`CalDavRequestHandlers.sys.mjs`,
/// the etags handler).
#[tokio::test]
async fn listed_members_carry_their_content_type() {
    let router = router();
    let listing = r#"<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:"><D:prop><D:getcontenttype/><D:resourcetype/><D:getetag/></D:prop></D:propfind>"#;
    let calendar = "/dav/calendars/tasks/";
    let (status, _, body) = send(&router, "PROPFIND", calendar, Some("1"), listing).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    let members = body.matches("<d:getetag>").count();
    assert!(members > 0, "{body}");
    assert_eq!(
        body.matches("<d:getcontenttype>text/calendar</d:getcontenttype>")
            .count(),
        members,
        "{body}"
    );

    let member = body
        .split("<d:href>")
        .filter_map(|part| part.split("</d:href>").next())
        .find(|href| href.ends_with(".ics"))
        .unwrap()
        .to_string();
    let (_, _, body) = send(&router, "PROPFIND", &member, Some("0"), listing).await;
    assert!(
        body.contains("<d:getcontenttype>text/calendar</d:getcontenttype>"),
        "{body}"
    );
}

/// Thunderbird reads `resourcetype` of every discovery answer before anything
/// else and gives up on the server when it is missing
/// (`CalDavProvider.sys.mjs`, `detectCollection`).
#[tokio::test]
async fn the_base_and_the_principal_state_their_resource_type() {
    let router = router();

    let (_, _, body) = send(&router, "PROPFIND", "/dav/", Some("0"), PROBE).await;
    assert!(
        body.contains("<d:resourcetype><d:collection/></d:resourcetype>"),
        "{body}"
    );

    let (_, _, body) = send(&router, "PROPFIND", "/dav/principal/", Some("0"), PROBE).await;
    assert!(
        body.contains("<d:resourcetype><d:principal/></d:resourcetype>"),
        "{body}"
    );
}

/// What a client sends to read back what it wrote (RFC 4791 §7.9).
fn multiget(hrefs: &[&str]) -> String {
    let hrefs: String = hrefs
        .iter()
        .map(|href| format!("<d:href>{href}</d:href>"))
        .collect();
    format!(
        r#"<c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop>{hrefs}</c:calendar-multiget>"#
    )
}

/// CoreDAV declares DAV: separately on each href, not on the report root.
#[tokio::test]
async fn apple_multiget_returns_each_requested_href_in_order() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<A:calendar-multiget xmlns:A="urn:ietf:params:xml:ns:caldav">
  <B:prop xmlns:B="DAV:">
    <B:getetag/>
    <A:calendar-data/>
    <C:created-by xmlns:C="http://calendarserver.org/ns/"/>
    <C:updated-by xmlns:C="http://calendarserver.org/ns/"/>
  </B:prop>
  <B:href xmlns:B="DAV:">/dav/calendars/tasks/bafyreibbb.ics</B:href>
  <B:href xmlns:B="DAV:">/dav/calendars/tasks/gone.ics</B:href>
  <B:href xmlns:B="DAV:">/dav/calendars/tasks/bafyreiaaa.ics</B:href>
</A:calendar-multiget>"#;
    let (status, _, xml) = send(
        &router(),
        "REPORT",
        "/dav/calendars/tasks/",
        Some("1"),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    let doc = roxmltree::Document::parse(&xml).unwrap();
    let rows: Vec<_> = doc
        .root_element()
        .children()
        .filter(|n| n.is_element())
        .collect();
    assert_eq!(rows.len(), 3);
    for (row, (name, summary)) in rows.iter().zip([
        ("bafyreibbb", Some("Guitar")),
        ("gone", None),
        ("bafyreiaaa", Some("Pay rent")),
    ]) {
        let property = |ns, key| {
            row.descendants()
                .find(|n| n.has_tag_name((ns, key)))
                .and_then(|n| n.text())
        };
        assert_eq!(
            property("DAV:", "href").unwrap(),
            format!("/dav/calendars/tasks/{name}.ics")
        );
        let data = property("urn:ietf:params:xml:ns:caldav", "calendar-data");
        if let Some(summary) = summary {
            assert_eq!(property("DAV:", "status"), Some("HTTP/1.1 200 OK"));
            assert!(property("DAV:", "getetag").is_some());
            assert!(data.unwrap().contains(summary));
        } else {
            assert_eq!(property("DAV:", "status"), Some("HTTP/1.1 404 Not Found"));
            assert!(data.is_none());
        }
    }
}

#[tokio::test]
async fn invalid_multiget_never_returns_the_full_collection() {
    let app = router();
    for xml in [
        multiget(&[]),
        multiget(&[""]),
        multiget(&["<nested/>"]),
        multiget(&["/x.ics"]).replace("</d:href>", ""),
    ] {
        let (code, _, body) = send(&app, "REPORT", "/dav/calendars/tasks/", None, &xml).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(body.is_empty());
    }
}

#[tokio::test]
async fn a_multiget_serves_the_tasks_it_names_and_404_for_the_rest() {
    let router = router();
    let body = multiget(&[
        "/dav/calendars/tasks/bafyreiaaa.ics",
        "/dav/calendars/tasks/gone.ics",
    ]);
    let (status, _, body) = send(&router, "REPORT", "/dav/calendars/tasks/", None, &body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(body.matches("<d:response>").count(), 2, "{body}");
    assert_eq!(body.matches("<c:calendar-data>").count(), 1, "{body}");
    assert!(body.contains("SUMMARY:Pay rent"), "{body}");
    assert!(
        body.contains(
            "<d:href>/dav/calendars/tasks/gone.ics</d:href><d:status>HTTP/1.1 404 Not Found</d:status>"
        ),
        "{body}"
    );
}

#[tokio::test]
async fn a_task_query_lists_every_task_with_escaped_data_and_matching_etags() {
    let router = router();
    let (status, _, body) = send(
        &router,
        "REPORT",
        "/dav/calendars/tasks/",
        Some("1"),
        TODO_QUERY,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(body.matches("<d:response>").count(), 2, "{body}");
    assert!(
        body.contains("SUMMARY:Pay rent &amp; bills &lt;now&gt;"),
        "{body}"
    );
    assert!(body.contains("CATEGORIES:Финансы"), "{body}");

    // The ETag a REPORT hands out is the one GET and PROPFIND agree on.
    let etag = body
        .split("<d:href>/dav/calendars/tasks/bafyreiaaa.ics</d:href>")
        .nth(1)
        .and_then(|rest| rest.split("<d:getetag>").nth(1))
        .and_then(|rest| rest.split("</d:getetag>").next())
        .unwrap()
        .replace("&quot;", "\"");
    let (status, headers, ics) = send(
        &router,
        "GET",
        "/dav/calendars/tasks/bafyreiaaa.ics",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::ETAG).unwrap().to_str().unwrap(), etag);
    assert!(ics.starts_with("BEGIN:VCALENDAR"), "{ics}");
    assert_eq!(ics.matches("BEGIN:VTODO").count(), 1, "{ics}");

    let (status, _, body) = send(
        &router,
        "PROPFIND",
        "/dav/calendars/tasks/bafyreiaaa.ics",
        Some("0"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains(&etag.replace('"', "&quot;")), "{body}");
}

#[tokio::test]
async fn an_event_query_returns_nothing() {
    let (status, _, body) = send(
        &router(),
        "REPORT",
        "/dav/calendars/tasks/",
        Some("1"),
        &TODO_QUERY.replace("VTODO", "VEVENT"),
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(body.matches("<d:response>").count(), 0, "{body}");
}

#[tokio::test]
async fn a_query_outside_the_calendar_is_forbidden_rather_than_missing() {
    for path in ["/dav/", "/dav/principal/", "/dav/calendars/"] {
        let (status, _, _) = send(&router(), "REPORT", path, Some("1"), TODO_QUERY).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
}

/// Calino's settings sync: it looks for a calendar carrying its own dead
/// property, then keeps one document there (`CalDAVClient.discoverSettingsCalendar`).
mod settings {
    use anytype_caldav::state::StateStore;

    use super::*;

    const PATH: &str = "/dav/calendars/calino-settings/calino-settings.ics";

    fn router_with_documents() -> (Router, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(StateStore::open(&directory.path().join("state.sqlite3")).unwrap());
        let renderer = VTodoRenderer::new(
            CalendarConfig {
                timezone: Saratov,
                name: "t".into(),
                date_only_timezone: Saratov,
                language: anytype_caldav::locale::Language::Ru,
            },
            RemindersConfig {
                enabled: false,
                lead_time: chrono::Duration::minutes(30),
                all_day_time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            },
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        );
        let feed = Arc::new(FeedService::new(
            Arc::new(Fixed(Vec::new())),
            renderer,
            Duration::from_secs(30),
            Duration::from_secs(5),
        ));
        let router = http::router(
            AppState {
                feed,
                allowed_origins: Arc::new(Vec::new()),
                #[cfg(feature = "builtin-push")]
                push: None,
                caldav: Some(Arc::new(Credentials::new("me", "pw"))),
                writer: None,
                events: None,
                events_in_tasks: false,
                calendar_names: Default::default(),
                documents: Some(store),
            },
            "/f/secret/todos.ics",
        );
        (router, directory)
    }

    async fn put_document(
        router: &Router,
        condition: Option<(&str, &str)>,
        body: &str,
    ) -> (StatusCode, Option<String>) {
        let mut request = Request::builder()
            .method("PUT")
            .uri(PATH)
            .header(header::AUTHORIZATION, auth())
            .header(header::CONTENT_TYPE, "text/calendar; charset=utf-8");
        if let Some((name, value)) = condition {
            request = request.header(name, value);
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let etag = response
            .headers()
            .get(header::ETAG)
            .map(|v| v.to_str().unwrap().to_string());
        (response.status(), etag)
    }

    #[tokio::test]
    async fn settings_multiget_never_returns_an_unrequested_document() {
        let (router, _directory) = router_with_documents();
        put_document(&router, None, "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n").await;
        let collection = "/dav/calendars/calino-settings/";
        let missing = format!("{collection}missing.ics");
        let (status, _, result) =
            send(&router, "REPORT", collection, None, &multiget(&[&missing])).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(result.contains(&missing) && result.contains("404 Not Found"));
        assert!(!result.contains("calendar-data"));
        let (_, _, result) = send(&router, "REPORT", collection, None, &multiget(&[PATH])).await;
        assert!(result.contains(PATH) && result.contains("BEGIN:VCALENDAR"));
    }

    #[tokio::test]
    async fn the_home_set_offers_a_calendar_marked_for_settings() {
        let (router, _directory) = router_with_documents();
        let (status, _, body) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(
            body.contains("<d:href>/dav/calendars/calino-settings/</d:href>"),
            "{body}"
        );
        assert!(
            body.contains("<d:displayname>Calino Settings</d:displayname>"),
            "{body}"
        );
        assert!(
            body.contains(r#"<C:X-CALINO-SETTINGS-CALENDAR xmlns:C="http://calino.app/ns/">1</C:X-CALINO-SETTINGS-CALENDAR>"#),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_document_is_stored_and_served_back_unchanged() {
        let (router, _directory) = router_with_documents();
        let document = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:calino-settings\r\nDTSTAMP:20260916T120000Z\r\nATTACH;ENCODING=BASE64;FMTTYPE=application/json:eyJhIjoxfQ==\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

        let (status, etag) = put_document(&router, Some(("If-None-Match", "*")), document).await;
        assert_eq!(status, StatusCode::CREATED);
        let etag = etag.unwrap();

        let (status, headers, body) = send(&router, "GET", PATH, None, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, document, "stored byte for byte");
        assert_eq!(headers.get(header::ETAG).unwrap().to_str().unwrap(), etag);

        // The query Calino sends, a UID filter, lists the document with its data.
        let query = r#"<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:prop-filter name="UID"><c:text-match collation="i;octet" negate="no">calino-settings</c:text-match></c:prop-filter></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#;
        let (status, _, listing) = send(
            &router,
            "REPORT",
            "/dav/calendars/calino-settings/",
            Some("1"),
            query,
        )
        .await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(listing.contains("ATTACH"), "{listing}");
        // The ETag is XML-escaped inside the listing.
        assert!(listing.contains(etag.trim_matches('"')), "{listing}");

        // A second write needs the current ETag.
        let (status, _) = put_document(&router, Some(("If-Match", "\"stale\"")), document).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        let changed = document.replace("eyJhIjoxfQ==", "eyJhIjoyfQ==");
        let (status, new_etag) = put_document(&router, Some(("If-Match", &etag)), &changed).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_ne!(new_etag.unwrap(), etag);
        let (_, _, body) = send(&router, "GET", PATH, None, "").await;
        assert_eq!(body, changed);
    }

    /// What Calino sends on a rename (`CalDAVClient.updateCalendar`).
    fn rename_body(name: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8" ?>
<propertyupdate xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <set>
    <prop>
      <displayname>{name}</displayname>
    </prop>
  </set>
</propertyupdate>"#
        )
    }

    #[tokio::test]
    async fn a_renamed_calendar_keeps_its_new_name_until_it_is_cleared() {
        let (router, _directory) = router_with_documents();
        let tasks = "/dav/calendars/tasks/";

        let (status, _, _) = send(
            &router,
            "PROPPATCH",
            tasks,
            None,
            &rename_body("Мои &amp; задачи"),
        )
        .await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        let (_, _, home) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;
        assert!(
            home.contains("<d:displayname>Мои &amp; задачи</d:displayname>"),
            "{home}"
        );
        let (_, _, own) = send(&router, "PROPFIND", tasks, Some("0"), "").await;
        assert!(own.contains("Мои &amp; задачи"), "{own}");

        let (status, _, _) = send(&router, "PROPPATCH", tasks, None, &rename_body("")).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        let (_, _, home) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;
        assert!(
            home.contains("<d:displayname>Anytype</d:displayname>"),
            "{home}"
        );
    }

    #[tokio::test]
    async fn apple_calendar_properties_round_trip_without_a_rename() {
        let (router, _directory) = router_with_documents();
        let tasks = "/dav/calendars/tasks/";
        let color = r##"<propertyupdate xmlns="DAV:"><set><prop><calendar-color xmlns="http://apple.com/ns/ical/">#ff0000ff</calendar-color></prop></set></propertyupdate>"##;
        let (status, _, body) = send(&router, "PROPPATCH", tasks, None, color).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(body.contains("<a:calendar-color/>"));
        let order = r#"<D:propertyupdate xmlns:D="DAV:" xmlns:A="http://apple.com/ns/ical/"><D:set><D:prop><A:calendar-order>3</A:calendar-order></D:prop></D:set></D:propertyupdate>"#;
        let (status, _, body) = send(&router, "PROPPATCH", tasks, None, order).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(body.contains("<a:calendar-order/>"));
        for (path, depth) in [(tasks, "0"), ("/dav/calendars/", "1")] {
            let (_, _, body) = send(&router, "PROPFIND", path, Some(depth), "").await;
            assert!(body.contains("<d:displayname>Anytype</d:displayname>"));
            assert!(body.contains("<a:calendar-order>3</a:calendar-order>"));
            assert!(body.contains("<a:calendar-color>#ff0000ff</a:calendar-color>"));
        }
        let remove = r#"<propertyupdate xmlns="DAV:"><remove><prop><calendar-color xmlns="http://apple.com/ns/ical/"/></prop></remove></propertyupdate>"#;
        for _ in 0..2 {
            let (status, _, _) = send(&router, "PROPPATCH", tasks, None, remove).await;
            assert_eq!(status, StatusCode::MULTI_STATUS);
        }
        let (_, _, body) = send(&router, "PROPFIND", tasks, Some("0"), "").await;
        assert!(!body.contains("calendar-color"));
        assert!(body.contains("<a:calendar-order>3</a:calendar-order>"));
    }

    /// Calino sends both color properties together with the name and description.
    #[tokio::test]
    async fn calino_updates_a_calendar_then_apple_sets_its_order() {
        let (router, _directory) = router_with_documents();
        let tasks = "/dav/calendars/tasks/";
        let body = r#"<propertyupdate xmlns="DAV:"><set><prop>
            <displayname>A &amp; B</displayname>
            <C:calendar-description xmlns:C="urn:ietf:params:xml:ns:caldav">&lt;test&gt;</C:calendar-description>
            <ICAL:calendar-color xmlns:ICAL="http://apple.com/ns/ical/">#185a74</ICAL:calendar-color>
            <ICAL:COLOR xmlns:ICAL="urn:ietf:params:xml:ns:icalendar">#185a74</ICAL:COLOR>
        </prop></set></propertyupdate>"#;
        let (status, _, result) = send(&router, "PROPPATCH", tasks, None, body).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(result.contains("200 OK") && result.contains("<i:COLOR/>"));
        let order = r#"<propertyupdate xmlns="DAV:" xmlns:A="http://apple.com/ns/ical/">
          <set><prop><A:calendar-order>1</A:calendar-order></prop></set>
          <remove><prop><A:calendar-order/></prop></remove>
          <set><prop><A:calendar-order>7</A:calendar-order></prop></set>
        </propertyupdate>"#;
        for path in [tasks, "/dav/calendars/calino-settings/"] {
            let (status, _, body) = send(&router, "PROPPATCH", path, None, order).await;
            assert_eq!(status, StatusCode::MULTI_STATUS);
            assert!(body.contains("200 OK"));
        }
        let (_, _, body) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;
        let xml = roxmltree::Document::parse(&body).unwrap();
        let value = |ns, name| {
            xml.descendants()
                .find(|n| n.has_tag_name((ns, name)))
                .and_then(|n| n.text())
        };
        assert_eq!(value("DAV:", "displayname"), Some("A & B"));
        assert_eq!(
            value("urn:ietf:params:xml:ns:caldav", "calendar-description"),
            Some("<test>")
        );
        assert_eq!(
            value("http://apple.com/ns/ical/", "calendar-color"),
            Some("#185a74")
        );
        assert_eq!(
            value("urn:ietf:params:xml:ns:icalendar", "COLOR"),
            Some("#185a74")
        );
        assert_eq!(
            value("http://calino.app/ns/", "X-CALINO-SETTINGS-CALENDAR"),
            Some("1")
        );
        assert_eq!(
            body.matches("<a:calendar-order>7</a:calendar-order>")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn protected_fields_block_the_entire_patch() {
        let (router, _directory) = router_with_documents();
        let tasks = "/dav/calendars/tasks/";
        let patch = rename_body("New name").replace("</prop>", "<getetag>changed</getetag></prop>");
        let (status, _, body) = send(&router, "PROPPATCH", tasks, None, &patch).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(body.contains("403 Forbidden") && body.contains("424 Failed Dependency"));
        let (_, _, body) = send(&router, "PROPFIND", tasks, Some("0"), "").await;
        assert!(!body.contains("New name"));
    }

    #[tokio::test]
    async fn without_a_store_the_calendar_is_not_offered() {
        let (status, _, body) = send(&router(), "PROPFIND", "/dav/calendars/", Some("1"), "").await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(!body.contains("calino-settings"), "{body}");
        let (status, _, _) = send(&router(), "GET", PATH, None, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

/// Push outside the feed's secret prefix needs the CalDAV password, and with
/// no secret prefix at all (the default feed path) there are no open push
/// routes to clash with it or to subscribe through without a password.
#[cfg(feature = "builtin-push")]
async fn push_outside_the_secret_prefix_needs_the_caldav_password(feed_path: &str) {
    use anytype_caldav::{push::PushService, state::StateStore};

    let directory = tempfile::tempdir().unwrap();
    let state = Arc::new(StateStore::open(&directory.path().join("state.sqlite3")).unwrap());
    let push = PushService::load(
        std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/vapid-test-only.pem"
        )),
        state.clone(),
        Some("https://calendar.example/".into()),
    )
    .unwrap();
    let feed = Arc::new(FeedService::new(
        Arc::new(Fixed(Vec::new())),
        VTodoRenderer::new(
            CalendarConfig {
                timezone: Saratov,
                name: "t".into(),
                date_only_timezone: Saratov,
                language: anytype_caldav::locale::Language::Ru,
            },
            RemindersConfig {
                enabled: false,
                lead_time: chrono::Duration::minutes(30),
                all_day_time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            },
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        ),
        Duration::from_secs(30),
        Duration::from_secs(5),
    ));
    let router = http::router(
        AppState {
            feed,
            allowed_origins: Arc::new(Vec::new()),
            push: Some(push.clone()),
            caldav: Some(Arc::new(Credentials::new("me", "pw"))),
            writer: None,
            events: None,
            events_in_tasks: false,
            calendar_names: Default::default(),
            documents: None,
        },
        feed_path,
    );
    let subscription =
        r#"{"endpoint":"https://web.push.apple.com/abc","keys":{"p256dh":"k","auth":"a"}}"#;
    let request = |auth: Option<String>| {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/push/subscribe")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(auth) = auth {
            builder = builder.header(header::AUTHORIZATION, auth);
        }
        builder.body(Body::from(subscription)).unwrap()
    };

    let garbage = Request::builder()
        .method("POST")
        .uri("/push/subscribe")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(garbage).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    let refused = router.clone().oneshot(request(None)).await.unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert!(!refused.headers().contains_key(header::WWW_AUTHENTICATE));
    assert_eq!(push.subscription_count(), 0);

    let accepted = router.clone().oneshot(request(Some(auth()))).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::NO_CONTENT);
    assert_eq!(push.subscription_count(), 1);

    // A calendar named by its whole URL is muted by its last segment.
    let muting = Request::builder()
        .method("POST")
        .uri("/push/subscribe")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, auth())
        .body(Body::from(
            r#"{"endpoint":"https://web.push.apple.com/abc","keys":{"p256dh":"k","auth":"a"},
                "muted":["https://calendar.example/dav/calendars/events/"]}"#,
        ))
        .unwrap();
    let muted = router.clone().oneshot(muting).await.unwrap();
    assert_eq!(muted.status(), StatusCode::NO_CONTENT);
    let reaching = |calendar: &str| {
        state
            .subscriptions_reaching(None, &[calendar.to_string()])
            .unwrap()
            .len()
    };
    assert_eq!(reaching("events"), 0);
    assert_eq!(reaching("tasks"), 1);

    let key = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/push/key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(key.status(), StatusCode::OK);
}

#[cfg(feature = "builtin-push")]
#[tokio::test]
async fn push_needs_the_caldav_password_beside_a_secret_feed_path() {
    push_outside_the_secret_prefix_needs_the_caldav_password("/f/secret/todos.ics").await;
}

#[cfg(feature = "builtin-push")]
#[tokio::test]
async fn push_needs_the_caldav_password_beside_the_default_feed_path() {
    push_outside_the_secret_prefix_needs_the_caldav_password("/todos.ics").await;
}

#[tokio::test]
async fn unknown_resources_are_missing_and_writes_are_refused() {
    let router = router();
    let (status, _, _) = send(
        &router,
        "GET",
        "/dav/calendars/tasks/bafyreizzz.ics",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        &router,
        "PUT",
        "/dav/calendars/tasks/bafyreiaaa.ics",
        None,
        "BEGIN:VCALENDAR",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

// ------------------------------------------------------------------ writes

mod writes {
    use std::sync::Mutex;

    use anytype_caldav::{source::TaskWriter, writeback::Patch};

    use super::*;

    /// Anytype in memory: listing and writing share one store, the way the
    /// real source reads what it just wrote.
    #[derive(Default)]
    pub(super) struct Store {
        pub(super) tasks: Mutex<Vec<Task>>,
        /// The directory of people; empty means no calendars per person.
        members: Mutex<std::collections::BTreeMap<String, String>>,
        patches: Mutex<Vec<(String, Patch)>>,
        next: Mutex<u32>,
    }

    #[async_trait]
    impl TaskSource for Store {
        async fn list_tasks(&self) -> Result<TaskBatch, SourceError> {
            // Everyone in the directory may sign in.
            let members = self.members.lock().unwrap().clone();
            Ok(TaskBatch {
                tasks: self.tasks.lock().unwrap().clone(),
                warnings: Vec::new(),
                account_holders: members.keys().cloned().collect(),
                members,
            })
        }
    }

    fn apply(task: &mut Task, patch: &Patch) {
        if let Some(name) = &patch.name {
            task.name = name.clone();
        }
        if let Some(done) = patch.done {
            task.done = done;
        }
        if let Some(value) = &patch.scheduled {
            task.scheduled = value.as_deref().and_then(AnytypeDate::parse);
        }
        if let Some(value) = &patch.deadline {
            task.deadline = value.as_deref().and_then(AnytypeDate::parse);
        }
        if let Some(tags) = &patch.tags {
            task.tags = tags.clone();
        }
        if let Some(assignees) = &patch.assignees {
            task.assignees = assignees.clone();
        }
        // Anytype bumps last-modified on every write, which changes DTSTAMP.
        task.last_modified = Some(Utc::now());
    }

    #[async_trait]
    impl TaskWriter for Store {
        async fn get_task(&self, object_id: &str) -> Result<Option<Task>, SourceError> {
            Ok(self
                .tasks
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.object_id == object_id)
                .cloned())
        }
        async fn update_task(&self, object_id: &str, patch: &Patch) -> Result<(), SourceError> {
            self.patches
                .lock()
                .unwrap()
                .push((object_id.into(), patch.clone()));
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.iter_mut().find(|t| t.object_id == object_id).unwrap();
            apply(task, patch);
            Ok(())
        }
        async fn create_task(&self, uid: &str, patch: &Patch) -> Result<String, SourceError> {
            let mut next = self.next.lock().unwrap();
            *next += 1;
            let id = format!("bafyreinew{next}");
            let mut created = task(&id, "");
            created.scheduled = None;
            created.tags = Vec::new();
            created.ical_uid = Some(uid.into());
            apply(&mut created, patch);
            self.tasks.lock().unwrap().push(created);
            Ok(id)
        }
        async fn archive_task(&self, object_id: &str) -> Result<(), SourceError> {
            self.tasks
                .lock()
                .unwrap()
                .retain(|t| t.object_id != object_id);
            Ok(())
        }
    }

    pub(super) fn writable() -> (Router, Arc<Store>) {
        let store = Arc::new(Store::default());
        store
            .tasks
            .lock()
            .unwrap()
            .push(task("bafyreiaaa", "Pay rent"));
        serve(store)
    }

    /// The secret the accounts per person are derived from.
    const SECRET: &str = "test-secret";

    fn serve(store: Arc<Store>) -> (Router, Arc<Store>) {
        // Kept for the life of the process: a test router outlives this call.
        let directory = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        let documents = Arc::new(
            anytype_caldav::state::StateStore::open(&directory.path().join("state.sqlite3"))
                .unwrap(),
        );
        let renderer = VTodoRenderer::new(
            CalendarConfig {
                timezone: Saratov,
                name: "Anytype Tasks".into(),
                date_only_timezone: Saratov,
                language: anytype_caldav::locale::Language::Ru,
            },
            RemindersConfig {
                enabled: false,
                lead_time: chrono::Duration::minutes(30),
                all_day_time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            },
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        );
        let feed = Arc::new(FeedService::new(
            store.clone(),
            renderer,
            Duration::from_secs(30),
            Duration::from_secs(5),
        ));
        let router = http::router(
            AppState {
                feed,
                allowed_origins: Arc::new(Vec::new()),
                #[cfg(feature = "builtin-push")]
                push: None,
                caldav: Some(Arc::new(Credentials::new("me", "pw").with_accounts(SECRET))),
                writer: Some(store.clone()),
                events: None,
                events_in_tasks: false,
                calendar_names: Default::default(),
                documents: Some(documents),
            },
            "/f/secret/todos.ics",
        );
        (router, store)
    }

    async fn put(
        router: &Router,
        path: &str,
        condition: Option<(&str, &str)>,
        body: &str,
    ) -> (StatusCode, Option<String>) {
        let mut request = Request::builder()
            .method("PUT")
            .uri(path)
            .header(header::AUTHORIZATION, auth())
            .header(header::CONTENT_TYPE, "text/calendar; charset=utf-8");
        if let Some((name, value)) = condition {
            request = request.header(name, value);
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let etag = response
            .headers()
            .get(header::ETAG)
            .map(|v| v.to_str().unwrap().to_string());
        (response.status(), etag)
    }

    async fn current(router: &Router, name: &str) -> (String, String) {
        let (status, headers, ics) = send(
            router,
            "GET",
            &format!("/dav/calendars/tasks/{name}.ics"),
            None,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}");
        (
            headers
                .get(header::ETAG)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string(),
            ics,
        )
    }

    #[tokio::test]
    async fn the_collection_advertises_write_when_a_writer_is_present() {
        let (router, _) = writable();
        let (_, _, body) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;
        assert!(
            body.contains("<d:privilege><d:write/></d:privilege>"),
            "{body}"
        );
    }

    /// The whole Calino tick: GET, edit the bytes, PUT with If-Match.
    #[tokio::test]
    async fn ticking_in_the_client_marks_the_task_done_and_answers_without_an_etag() {
        let (router, store) = writable();
        let (etag, ics) = current(&router, "bafyreiaaa").await;
        let ticked = ics
            .replace("STATUS:NEEDS-ACTION", "STATUS:COMPLETED")
            .replace("PERCENT-COMPLETE:0", "PERCENT-COMPLETE:100");

        let (status, new_etag) = put(
            &router,
            "/dav/calendars/tasks/bafyreiaaa.ics",
            Some(("If-Match", &etag)),
            &ticked,
        )
        .await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        let patches = store.patches.lock().unwrap().clone();
        assert_eq!(
            patches,
            vec![(
                "bafyreiaaa".to_string(),
                Patch {
                    done: Some(true),
                    ..Patch::default()
                }
            )]
        );
        // The task is served as Anytype has it, not as it was sent.
        assert_eq!(new_etag, None);
        let (fresh_etag, fresh) = current(&router, "bafyreiaaa").await;
        assert_ne!(fresh_etag, etag);
        assert!(fresh.contains("STATUS:COMPLETED"), "{fresh}");
    }

    #[tokio::test]
    async fn tags_set_in_the_client_are_written_and_kept() {
        let (router, store) = writable();
        let (etag, ics) = current(&router, "bafyreiaaa").await;
        // Calino writes one CATEGORIES property with a comma list.
        let tagged = ics.replace("CATEGORIES:Финансы", "CATEGORIES:Финансы,Дом");
        let (status, _) = put(
            &router,
            "/dav/calendars/tasks/bafyreiaaa.ics",
            Some(("If-Match", &etag)),
            &tagged,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let task = store.tasks.lock().unwrap()[0].clone();
        assert_eq!(task.tags, vec!["Финансы".to_string(), "Дом".to_string()]);

        // Sent back unchanged, in another order: nothing to write.
        let (etag, ics) = current(&router, "bafyreiaaa").await;
        let before = store.patches.lock().unwrap().len();
        let (status, _) = put(
            &router,
            "/dav/calendars/tasks/bafyreiaaa.ics",
            Some(("If-Match", &etag)),
            &ics,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(store.patches.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn a_stale_etag_is_refused_and_nothing_is_written() {
        let (router, store) = writable();
        let (_, ics) = current(&router, "bafyreiaaa").await;
        let (status, _) = put(
            &router,
            "/dav/calendars/tasks/bafyreiaaa.ics",
            Some(("If-Match", "\"stale\"")),
            &ics.replace("SUMMARY:Pay rent", "SUMMARY:Changed"),
        )
        .await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert!(store.patches.lock().unwrap().is_empty());
    }

    /// The ETag is the current one, the body is not: it carries the SEQUENCE
    /// of the version before the last write.
    #[tokio::test]
    async fn a_body_made_from_an_older_version_is_refused_under_the_current_etag() {
        let (router, store) = writable();
        let path = "/dav/calendars/tasks/bafyreiaaa.ics";
        let (etag, old) = current(&router, "bafyreiaaa").await;
        let ticked = old.replace("STATUS:NEEDS-ACTION", "STATUS:COMPLETED");
        let (status, _) = put(&router, path, Some(("If-Match", &etag)), &ticked).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (etag, _) = current(&router, "bafyreiaaa").await;

        let (status, _) = put(&router, path, Some(("If-Match", &etag)), &old).await;

        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(store.patches.lock().unwrap().len(), 1);
    }

    /// Calino creates with If-None-Match: * at `<uid>.ics` and afterwards
    /// addresses the task only by that name.
    #[tokio::test]
    async fn a_task_created_in_the_client_stays_under_its_own_name() {
        let (router, store) = writable();
        let uid = "0b9a4f2c-5d1e-4c3a-9f7e-2a6b8c1d0e3f";
        let body = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:{uid}\r\nSUMMARY:Buy milk\r\nDUE;VALUE=DATE:20260920\r\nSTATUS:NEEDS-ACTION\r\nEND:VTODO\r\nEND:VCALENDAR\r\n"
        );
        let path = format!("/dav/calendars/tasks/{uid}.ics");

        let (status, etag) = put(&router, &path, Some(("If-None-Match", "*")), &body).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(etag, None);

        let created = store.tasks.lock().unwrap().last().cloned().unwrap();
        assert_eq!(created.name, "Buy milk");
        assert_eq!(created.ical_uid.as_deref(), Some(uid));
        assert_eq!(created.scheduled.unwrap().raw, "2026-09-19T20:00:00Z");

        let (_, ics) = current(&router, uid).await;
        assert!(ics.contains(&format!("UID:{uid}")), "{ics}");

        // A second create at the same name is a precondition failure, not a duplicate.
        let (status, _) = put(&router, &path, Some(("If-None-Match", "*")), &body).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(store.tasks.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_create_at_a_name_that_does_not_match_the_uid_is_refused() {
        let (router, store) = writable();
        let body = "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:abc\r\nSUMMARY:x\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        let (status, _) = put(
            &router,
            "/dav/calendars/tasks/other.ics",
            Some(("If-None-Match", "*")),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(store.tasks.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn deleting_archives_and_the_resource_is_gone() {
        let (router, store) = writable();
        let (etag, _) = current(&router, "bafyreiaaa").await;
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/dav/calendars/tasks/bafyreiaaa.ics")
                    .header(header::AUTHORIZATION, auth())
                    .header("If-Match", etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(store.tasks.lock().unwrap().is_empty());
        let (status, _, _) = send(
            &router,
            "GET",
            "/dav/calendars/tasks/bafyreiaaa.ics",
            None,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_event_is_refused_with_a_reason() {
        let (router, _) = writable();
        let body = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:e\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let (status, _) = put(
            &router,
            "/dav/calendars/tasks/e.ics",
            Some(("If-None-Match", "*")),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    mod events {
        use anytype_caldav::events::{Event, EventPatch, EventService, EventStore};

        use super::*;

        #[derive(Default)]
        struct Events {
            events: Mutex<Vec<Event>>,
            next: Mutex<u32>,
        }

        fn apply(event: &mut Event, patch: &EventPatch) {
            if let Some(name) = &patch.name {
                event.name = name.clone();
            }
            if let Some(start) = &patch.start {
                event.start = start.as_deref().and_then(AnytypeDate::parse);
            }
            if let Some(end) = &patch.end {
                event.end = end.as_deref().and_then(AnytypeDate::parse);
            }
            if let Some(deadline) = &patch.deadline {
                event.deadline = deadline.as_deref().and_then(AnytypeDate::parse);
            }
            if let Some(location) = &patch.location {
                event.location = location.clone();
            }
            if let Some(reminders) = &patch.reminders {
                event.reminder_names = reminders.clone();
            }
            if let Some(tags) = &patch.tags {
                event.tags = tags.clone();
            }
            if let Some(rule) = &patch.rrule {
                event.rrule = rule.clone();
            }
            if let Some(exdates) = &patch.exdates {
                event.exdates = exdates
                    .iter()
                    .filter_map(|d| AnytypeDate::parse(d))
                    .collect();
            }
            if let Some(series) = &patch.series {
                event.series = Some(series.clone());
            }
            if let Some(occurrence) = &patch.occurrence {
                event.occurrence = AnytypeDate::parse(occurrence);
            }
            event.last_modified = Some(event.last_modified.unwrap() + chrono::Duration::seconds(1));
        }

        #[async_trait]
        impl EventStore for Events {
            async fn list(&self) -> Result<Vec<Event>, SourceError> {
                Ok(self.events.lock().unwrap().clone())
            }
            async fn get(&self, object_id: &str) -> Result<Option<Event>, SourceError> {
                Ok(self
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|e| e.object_id == object_id)
                    .cloned())
            }
            async fn create(&self, uid: &str, patch: &EventPatch) -> Result<String, SourceError> {
                let mut next = self.next.lock().unwrap();
                *next += 1;
                let mut event = lecture(&format!("new{next}"));
                event.ical_uid = Some(uid.into());
                event.reminder_names.clear();
                event.location = None;
                apply(&mut event, patch);
                let id = event.object_id.clone();
                self.events.lock().unwrap().push(event);
                Ok(id)
            }
            async fn create_replacement(&self, patch: &EventPatch) -> Result<String, SourceError> {
                let mut next = self.next.lock().unwrap();
                *next += 1;
                let mut event = lecture(&format!("repl{next}"));
                event.reminder_names.clear();
                event.location = None;
                event.tags.clear();
                apply(&mut event, patch);
                let id = event.object_id.clone();
                self.events.lock().unwrap().push(event);
                Ok(id)
            }
            async fn update(&self, object_id: &str, patch: &EventPatch) -> Result<(), SourceError> {
                let mut events = self.events.lock().unwrap();
                let event = events
                    .iter_mut()
                    .find(|e| e.object_id == object_id)
                    .unwrap();
                apply(event, patch);
                Ok(())
            }
            async fn archive(&self, object_id: &str) -> Result<(), SourceError> {
                self.events
                    .lock()
                    .unwrap()
                    .retain(|e| e.object_id != object_id);
                Ok(())
            }
        }

        fn lecture(id: &str) -> Event {
            Event {
                object_id: id.into(),
                name: "Лекция".into(),
                start: AnytypeDate::parse("2026-09-20T09:50:00Z"),
                end: AnytypeDate::parse("2026-09-20T11:20:00Z"),
                location: Some("Кафедра".into()),
                tags: vec!["Аспирантура".into()],
                reminder_names: vec!["15m".into()],
                ical_uid: None,
                object_url: None,
                last_modified: Some(Utc.with_ymd_and_hms(2026, 9, 15, 12, 0, 0).unwrap()),
                rrule: None,
                exdates: Vec::new(),
                series: None,
                occurrence: None,

                deadline: None,
                recurring_event: false,
            }
        }

        fn with_events() -> (Router, Arc<Events>) {
            with_events_in_tasks(false)
        }

        fn with_events_in_tasks(merged: bool) -> (Router, Arc<Events>) {
            with_events_named(merged, Default::default())
        }

        fn with_events_named(
            merged: bool,
            calendar_names: anytype_caldav::caldav::CalendarNames,
        ) -> (Router, Arc<Events>) {
            let (_, tasks) = writable();
            let events = Arc::new(Events::default());
            events.events.lock().unwrap().push(lecture("bafyreieee"));
            let mut undated = lecture("bafyreiundated");
            undated.start = None;
            events.events.lock().unwrap().push(undated);
            let config = CalendarConfig {
                timezone: Saratov,
                name: "Anytype Tasks".into(),
                date_only_timezone: Saratov,
                language: anytype_caldav::locale::Language::Ru,
            };
            let renderer = VTodoRenderer::new(
                config.clone(),
                RemindersConfig {
                    enabled: false,
                    lead_time: chrono::Duration::minutes(30),
                    all_day_time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
                },
                Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            );
            let feed = Arc::new(FeedService::new(
                tasks.clone(),
                renderer,
                Duration::from_secs(30),
                Duration::from_secs(5),
            ));
            let service = EventService::new(
                events.clone(),
                config,
                Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
                // No cache, so every request sees the store as it is.
                Duration::ZERO,
            );
            let router = http::router(
                AppState {
                    feed,
                    allowed_origins: Arc::new(Vec::new()),
                    #[cfg(feature = "builtin-push")]
                    push: None,
                    caldav: Some(Arc::new(Credentials::new("me", "pw"))),
                    writer: Some(tasks),
                    events: Some(Arc::new(service)),
                    events_in_tasks: merged,
                    calendar_names,
                    documents: None,
                },
                "/f/secret/todos.ics",
            );
            (router, events)
        }

        const EVENT_QUERY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:time-range start="20260901T000000Z" end="20261101T000000Z"/></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#;

        #[tokio::test]
        async fn the_home_set_lists_tasks_and_events_by_component() {
            let (router, _) = with_events();
            let (status, _, body) =
                send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;
            assert_eq!(status, StatusCode::MULTI_STATUS);
            assert!(
                body.contains("<d:href>/dav/calendars/tasks/</d:href>"),
                "{body}"
            );
            assert!(
                body.contains("<d:href>/dav/calendars/events/</d:href>"),
                "{body}"
            );
            assert!(body.contains(r#"<c:comp name="VEVENT"/>"#), "{body}");
        }

        #[tokio::test]
        async fn an_event_query_serves_dated_events_and_a_task_query_none() {
            let (router, _) = with_events();
            let (status, _, body) = send(
                &router,
                "REPORT",
                "/dav/calendars/events/",
                Some("1"),
                EVENT_QUERY,
            )
            .await;
            assert_eq!(status, StatusCode::MULTI_STATUS);
            assert_eq!(body.matches("<d:response>").count(), 1, "{body}");
            assert!(
                body.contains("/dav/calendars/events/bafyreieee.ics"),
                "{body}"
            );
            assert!(body.contains("TRIGGER:-PT15M"), "{body}");
            let (_, _, body) = send(
                &router,
                "REPORT",
                "/dav/calendars/events/",
                Some("1"),
                TODO_QUERY,
            )
            .await;
            assert_eq!(body.matches("<d:response>").count(), 0, "{body}");
        }

        async fn get_event(router: &Router, name: &str) -> (String, String) {
            let (status, headers, ics) = send(
                router,
                "GET",
                &format!("/dav/calendars/events/{name}.ics"),
                None,
                "",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{name}");
            (
                headers
                    .get(header::ETAG)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string(),
                ics,
            )
        }

        #[tokio::test]
        async fn moving_an_event_in_the_client_writes_its_dates() {
            let (router, events) = with_events();
            let (etag, ics) = get_event(&router, "bafyreieee").await;
            let edited = ics
                .replace("DTSTART:20260920T095000Z", "DTSTART:20260921T100000Z")
                .replace("DTEND:20260920T112000Z", "DTEND:20260921T113000Z")
                .replace("TRIGGER:-PT15M", "TRIGGER:-PT60M");
            let (status, new_etag) = put(
                &router,
                "/dav/calendars/events/bafyreieee.ics",
                Some(("If-Match", &etag)),
                &edited,
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(new_etag, None);
            let (served, _) = get_event(&router, "bafyreieee").await;
            assert_ne!(served, etag);
            let stored = events.events.lock().unwrap()[0].clone();
            assert_eq!(stored.start.unwrap().raw, "2026-09-21T10:00:00Z");
            assert_eq!(stored.end.unwrap().raw, "2026-09-21T11:30:00Z");
            assert_eq!(stored.reminder_names, vec!["1h".to_string()]);
        }

        /// An event with a deadline shows as two entries: the event, and
        /// `<name> (дедлайн)` on the deadline. Moving the second moves the
        /// deadline; deleting it clears the deadline and keeps the event.
        #[tokio::test]
        async fn a_deadline_is_an_entry_of_its_own() {
            let (router, events) = with_events();
            // 19.09, date only: Saratov midnight is 20:00Z the day before.
            events.events.lock().unwrap()[0].deadline = AnytypeDate::parse("2026-09-18T20:00:00Z");
            let name = "bafyreieee~40anytype-task-exporter-deadline";

            let (_, _, listing) = send(
                &router,
                "PROPFIND",
                "/dav/calendars/events/",
                Some("1"),
                PROBE,
            )
            .await;
            assert!(
                listing.contains(&format!(
                    "<d:href>/dav/calendars/events/{name}.ics</d:href>"
                )),
                "{listing}"
            );
            let (_, event) = get_event(&router, "bafyreieee").await;
            assert!(event.contains("SUMMARY:Лекция\r\n"), "{event}");

            let (etag, ics) = get_event(&router, name).await;
            assert!(ics.contains("SUMMARY:Лекция (дедлайн)"), "{ics}");
            assert!(
                ics.contains("UID:bafyreieee@anytype-task-exporter-deadline"),
                "{ics}"
            );
            assert!(ics.contains("DTSTART;VALUE=DATE:20260919"), "{ics}");
            // The event's own reminder, before the deadline.
            assert!(ics.contains("TRIGGER:-PT15M"), "{ics}");

            let moved = ics
                .replace("DTSTART;VALUE=DATE:20260919", "DTSTART;VALUE=DATE:20260922")
                .replace("DTEND;VALUE=DATE:20260920", "DTEND;VALUE=DATE:20260923");
            let path = format!("/dav/calendars/events/{name}.ics");
            let (status, _) = put(&router, &path, Some(("If-Match", &etag)), &moved).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let stored = events.events.lock().unwrap()[0].clone();
            assert_eq!(stored.deadline.unwrap().raw, "2026-09-21T20:00:00Z");
            assert_eq!(stored.start.unwrap().raw, "2026-09-20T09:50:00Z");

            let (status, _, _) = send(&router, "DELETE", &path, None, "").await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let stored = events.events.lock().unwrap()[0].clone();
            assert!(stored.deadline.is_none());
            assert_eq!(stored.name, "Лекция");
            let (status, _, _) = send(&router, "GET", &path, None, "").await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            get_event(&router, "bafyreieee").await;
        }

        #[tokio::test]
        async fn a_stale_event_etag_is_refused() {
            let (router, _) = with_events();
            let (_, ics) = get_event(&router, "bafyreieee").await;
            let (status, _) = put(
                &router,
                "/dav/calendars/events/bafyreieee.ics",
                Some(("If-Match", "\"old\"")),
                &ics,
            )
            .await;
            assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        }

        /// What Thunderbird did on snoozing a reminder: the ETag of the event
        /// as it is now, beside the event as it was before it was moved.
        #[tokio::test]
        async fn an_event_made_from_an_older_version_is_refused_under_the_current_etag() {
            let (router, events) = with_events();
            let path = "/dav/calendars/events/bafyreieee.ics";
            let (etag, old) = get_event(&router, "bafyreieee").await;
            let moved = old.replace("DTSTART:20260920T095000Z", "DTSTART:20260921T095000Z");
            let (status, _) = put(&router, path, Some(("If-Match", &etag)), &moved).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let (etag, _) = get_event(&router, "bafyreieee").await;

            let (status, _) = put(&router, path, Some(("If-Match", &etag)), &old).await;

            assert_eq!(status, StatusCode::PRECONDITION_FAILED);
            let stored = events.events.lock().unwrap()[0].clone();
            assert_eq!(stored.start.unwrap().raw, "2026-09-21T09:50:00Z");
        }

        #[tokio::test]
        async fn an_event_created_in_the_client_lands_in_anytype_under_its_name() {
            let (router, events) = with_events();
            let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:abc 1\r\nSUMMARY:Встреча\r\nCATEGORIES:Аспирантура,Кафедра\r\nDTSTART;VALUE=DATE:20261001\r\nDTEND;VALUE=DATE:20261003\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
            let (status, etag) = put(
                &router,
                "/dav/calendars/events/abc~201.ics",
                Some(("If-None-Match", "*")),
                body,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(etag, None);
            get_event(&router, "abc~201").await;
            let stored = events.events.lock().unwrap().last().cloned().unwrap();
            assert_eq!(
                stored.tags,
                vec!["Аспирантура".to_string(), "Кафедра".to_string()]
            );
            // All day, 1–2 October: last day inclusive in Anytype.
            assert_eq!(stored.start.unwrap().raw, "2026-09-30T20:00:00Z");
            assert_eq!(stored.end.unwrap().raw, "2026-10-01T20:00:00Z");
        }

        #[tokio::test]
        async fn the_configured_names_are_served_to_everyone() {
            let (router, _) = with_events_named(
                false,
                anytype_caldav::caldav::CalendarNames {
                    tasks: "Дом".into(),
                    events: "События · Команда".into(),
                },
            );
            let (_, _, home) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;
            assert!(
                home.contains("<d:displayname>Дом</d:displayname>"),
                "{home}"
            );
            assert!(
                home.contains("<d:displayname>События · Команда</d:displayname>"),
                "{home}"
            );
            let (_, _, own) =
                send(&router, "PROPFIND", "/dav/calendars/tasks/", Some("0"), "").await;
            assert!(own.contains("<d:displayname>Дом</d:displayname>"), "{own}");
        }

        // ------------------------------------ events inside the task calendar

        #[tokio::test]
        async fn multiget_addresses_events_in_separate_and_merged_collections() {
            for (merged, path) in [
                (true, "/dav/calendars/tasks/"),
                (false, "/dav/calendars/events/"),
            ] {
                let (router, _) = with_events_in_tasks(merged);
                let href = format!("{path}bafyreieee.ics");
                let query = multiget(&[&href])
                    .replace("<d:href>", r#"<href xmlns="DAV:">"#)
                    .replace("</d:href>", "</href>");
                let (status, _, result) = send(&router, "REPORT", path, None, &query).await;
                assert_eq!(status, StatusCode::MULTI_STATUS);
                assert_eq!(result.matches("<d:response>").count(), 1);
                assert!(result.contains(&href) && result.contains("BEGIN:VEVENT"));
                assert!(!result.contains("BEGIN:VTODO"));
            }
        }

        #[tokio::test]
        async fn merged_events_share_the_task_calendar_and_leave_their_own() {
            let (router, _) = with_events_in_tasks(true);
            let (_, _, home) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;
            assert!(
                !home.contains("<d:href>/dav/calendars/events/</d:href>"),
                "{home}"
            );
            assert!(
                home.contains(r#"<c:comp name="VTODO"/><c:comp name="VEVENT"/>"#),
                "{home}"
            );

            let (_, _, listing) =
                send(&router, "PROPFIND", "/dav/calendars/tasks/", Some("1"), "").await;
            assert!(
                listing.contains("/dav/calendars/tasks/bafyreiaaa.ics"),
                "{listing}"
            );
            assert!(
                listing.contains("/dav/calendars/tasks/bafyreieee.ics"),
                "{listing}"
            );

            // A filtered query gets one kind; an unfiltered one both.
            let (_, _, events) = send(
                &router,
                "REPORT",
                "/dav/calendars/tasks/",
                Some("1"),
                EVENT_QUERY,
            )
            .await;
            assert!(events.contains("tasks/bafyreieee.ics"), "{events}");
            assert!(!events.contains("bafyreiaaa"), "{events}");
            let (_, _, tasks) = send(
                &router,
                "REPORT",
                "/dav/calendars/tasks/",
                Some("1"),
                TODO_QUERY,
            )
            .await;
            assert!(tasks.contains("tasks/bafyreiaaa.ics"), "{tasks}");
            assert!(!tasks.contains("bafyreieee"), "{tasks}");
            let all = r#"<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"/></c:filter></c:calendar-query>"#;
            let (_, _, both) =
                send(&router, "REPORT", "/dav/calendars/tasks/", Some("1"), all).await;
            assert!(
                both.contains("bafyreiaaa") && both.contains("bafyreieee"),
                "{both}"
            );

            // The event is read under the task calendar too.
            let (status, _, ics) = send(
                &router,
                "GET",
                "/dav/calendars/tasks/bafyreieee.ics",
                None,
                "",
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert!(ics.contains("BEGIN:VEVENT"), "{ics}");
        }

        #[tokio::test]
        async fn a_merged_event_is_created_edited_and_deleted_through_the_task_calendar() {
            let (router, events) = with_events_in_tasks(true);
            let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:sync1\r\nSUMMARY:Sync\r\nDTSTART:20261001T100000Z\r\nDTEND:20261001T110000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
            let path = "/dav/calendars/tasks/sync1.ics";
            let (status, _) = put(&router, path, Some(("If-None-Match", "*")), body).await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(events.events.lock().unwrap().last().unwrap().name, "Sync");
            let (_, headers, _) = send(&router, "GET", path, None, "").await;
            let etag = headers[header::ETAG].to_str().unwrap().to_string();

            let renamed = body.replace("SUMMARY:Sync", "SUMMARY:Sync по ЯП");
            let (status, _) = put(&router, path, Some(("If-Match", &etag)), &renamed).await;
            assert!(status.is_success(), "{status}");
            assert_eq!(
                events.events.lock().unwrap().last().unwrap().name,
                "Sync по ЯП"
            );

            let (status, _, _) = send(&router, "DELETE", path, None, "").await;
            assert!(status.is_success(), "{status}");
            assert!(
                events
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|e| e.name != "Sync по ЯП")
            );
        }

        #[tokio::test]
        async fn a_task_put_to_the_merged_calendar_stays_a_task() {
            let (router, events) = with_events_in_tasks(true);
            let before = events.events.lock().unwrap().len();
            let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:t1\r\nSUMMARY:Купить хлеб\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
            let (status, _) = put(
                &router,
                "/dav/calendars/tasks/t1.ics",
                Some(("If-None-Match", "*")),
                body,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(events.events.lock().unwrap().len(), before);
        }

        /// Calino's bodies (0.32–0.33): TZID wall-clock times without
        /// VTIMEZONE, one EXDATE per date, the whole group PUT to the master's
        /// href with If-Match.
        const SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Calino//EN\r\nBEGIN:VEVENT\r\nUID:9f1c0b7e-1d2a-4c55-8a36-5b8e2f4d7c10\r\nDTSTAMP:20260916T101500Z\r\nSEQUENCE:0\r\nDTSTART;TZID=Europe/Saratov:20260921T135000\r\nDTEND;TZID=Europe/Saratov:20260921T152000\r\nSUMMARY:Практика ЯП\r\nRRULE:FREQ=WEEKLY;BYDAY=MO;UNTIL=20261228T195959Z\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        const SERIES_PATH: &str = "/dav/calendars/events/9f1c0b7e-1d2a-4c55-8a36-5b8e2f4d7c10.ics";

        fn master_block(body: &str) -> &str {
            let start = body.find("BEGIN:VEVENT").unwrap();
            let end =
                body[start..].find("END:VEVENT\r\n").unwrap() + start + "END:VEVENT\r\n".len();
            &body[start..end]
        }

        /// The SEQUENCE of the first component of a served body. Calino sends
        /// one more with its edit.
        fn sequence_of(ics: &str) -> u32 {
            let value = ics.split("SEQUENCE:").nth(1).unwrap();
            value[..value.find('\r').unwrap()].parse().unwrap()
        }

        fn with_blocks(sequence: u32, extra_master_lines: &str, replacement: &str) -> String {
            let master = master_block(SERIES).replace(
                "SEQUENCE:0\r\n",
                &format!("SEQUENCE:{sequence}\r\n{extra_master_lines}"),
            );
            format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Calino//EN\r\n{master}{replacement}END:VCALENDAR\r\n"
            )
        }

        const MOVED: &str = "BEGIN:VEVENT\r\nUID:9f1c0b7e-1d2a-4c55-8a36-5b8e2f4d7c10\r\nDTSTAMP:20260916T101600Z\r\nSEQUENCE:1\r\nDTSTART;TZID=Europe/Saratov:20260928T160000\r\nDTEND;TZID=Europe/Saratov:20260928T173000\r\nSUMMARY:Практика ЯП (перенос)\r\nRECURRENCE-ID;TZID=Europe/Saratov:20260928T135000\r\nEND:VEVENT\r\n";

        #[tokio::test]
        async fn a_recurring_series_lives_through_calinos_edits() {
            let (router, events) = with_events();
            let count = || events.events.lock().unwrap().len();
            let before = count();

            // Create.
            let (status, etag) =
                put(&router, SERIES_PATH, Some(("If-None-Match", "*")), SERIES).await;
            assert_eq!(status, StatusCode::CREATED);
            let master = events.events.lock().unwrap().last().cloned().unwrap();
            assert_eq!(
                master.rrule.as_deref(),
                Some("FREQ=WEEKLY;BYDAY=MO;UNTIL=20261228T195959Z")
            );
            assert_eq!(master.start.as_ref().unwrap().raw, "2026-09-21T09:50:00Z");
            let (served, ics) = get_event(&router, "9f1c0b7e-1d2a-4c55-8a36-5b8e2f4d7c10").await;
            assert_eq!(etag, None);
            assert!(
                ics.contains("DTSTART;TZID=Europe/Saratov:20260921T135000"),
                "{ics}"
            );
            assert!(
                ics.contains("RRULE:FREQ=WEEKLY;BYDAY=MO;UNTIL=20261228T195959Z"),
                "{ics}"
            );

            // Edit only the occurrence of 28 September.
            let body = with_blocks(sequence_of(&ics) + 1, "", MOVED);
            let (status, etag) =
                put(&router, SERIES_PATH, Some(("If-Match", &served)), &body).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(count(), before + 2);
            let replacement = events.events.lock().unwrap().last().cloned().unwrap();
            assert_eq!(
                replacement.series.as_deref(),
                Some(master.object_id.as_str())
            );
            assert_eq!(
                replacement.occurrence.as_ref().unwrap().raw,
                "2026-09-28T09:50:00Z"
            );
            assert_eq!(
                replacement.start.as_ref().unwrap().raw,
                "2026-09-28T12:00:00Z"
            );
            let (served, ics) = get_event(&router, "9f1c0b7e-1d2a-4c55-8a36-5b8e2f4d7c10").await;
            assert_eq!(etag, None);
            assert!(
                ics.contains("RECURRENCE-ID;TZID=Europe/Saratov:20260928T135000"),
                "{ics}"
            );
            assert!(ics.contains("SUMMARY:Практика ЯП (перенос)"), "{ics}");
            // Served inside the series, not as a resource of its own.
            let (_, _, listing) = send(
                &router,
                "REPORT",
                "/dav/calendars/events/",
                Some("1"),
                EVENT_QUERY,
            )
            .await;
            assert_eq!(
                listing
                    .matches("<d:href>/dav/calendars/events/9f1c0b7e")
                    .count(),
                1,
                "{listing}"
            );

            // The same body again (a retry) creates nothing.
            let (status, _) = put(&router, SERIES_PATH, Some(("If-Match", &served)), &body).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(count(), before + 2);

            // Delete only that occurrence: EXDATE on the master, the
            // replacement leaves the group.
            let body = with_blocks(
                sequence_of(&ics) + 1,
                "EXDATE;TZID=Europe/Saratov:20260928T135000\r\n",
                "",
            );
            let (status, _) = put(&router, SERIES_PATH, Some(("If-Match", &served)), &body).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(count(), before + 1);
            let master_now = events
                .events
                .lock()
                .unwrap()
                .iter()
                .find(|e| e.object_id == master.object_id)
                .cloned()
                .unwrap();
            assert_eq!(master_now.exdates.len(), 1);
            assert_eq!(master_now.exdates[0].raw, "2026-09-28T09:50:00Z");
            let (served, ics) = get_event(&router, "9f1c0b7e-1d2a-4c55-8a36-5b8e2f4d7c10").await;
            assert!(
                ics.contains("EXDATE;TZID=Europe/Saratov:20260928T135000"),
                "{ics}"
            );
            assert!(!ics.contains("RECURRENCE-ID"), "{ics}");

            // Delete the series.
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(SERIES_PATH)
                        .header(header::AUTHORIZATION, auth())
                        .header("If-Match", served)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert_eq!(count(), before);
        }

        #[tokio::test]
        async fn deleting_a_series_archives_its_replaced_occurrences() {
            let (router, events) = with_events();
            let before = events.events.lock().unwrap().len();
            let body = with_blocks(0, "", MOVED).replace("SEQUENCE:1", "SEQUENCE:0");
            let (status, _) = put(&router, SERIES_PATH, Some(("If-None-Match", "*")), &body).await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(events.events.lock().unwrap().len(), before + 2);
            let (etag, _) = get_event(&router, "9f1c0b7e-1d2a-4c55-8a36-5b8e2f4d7c10").await;
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(SERIES_PATH)
                        .header(header::AUTHORIZATION, auth())
                        .header("If-Match", etag)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert_eq!(events.events.lock().unwrap().len(), before);
        }

        /// A `recurring_event` with a meeting that took place and one ahead.
        fn with_a_series_object() -> (Router, Arc<Events>) {
            let (router, events) = with_events();
            let series = Event {
                rrule: Some("FREQ=DAILY".into()),
                recurring_event: true,
                start: AnytypeDate::parse("2026-01-05T10:00:00Z"),
                end: AnytypeDate::parse("2026-01-05T11:00:00Z"),
                ..lecture("daily")
            };
            let meeting = |id: &str, at: &str| Event {
                series: Some("daily".into()),
                occurrence: AnytypeDate::parse(at),
                start: AnytypeDate::parse(at),
                end: None,
                ..lecture(id)
            };
            events.events.lock().unwrap().extend([
                series,
                meeting("held", "2026-01-06T10:00:00Z"),
                meeting("ahead", "2099-01-06T10:00:00Z"),
            ]);
            (router, events)
        }

        #[tokio::test]
        async fn a_series_object_is_served_with_its_meetings_inside() {
            let (router, _) = with_a_series_object();
            let (status, _, ics) =
                send(&router, "GET", "/dav/calendars/events/daily.ics", None, "").await;
            assert_eq!(status, StatusCode::OK);
            assert!(ics.contains("RRULE:FREQ=DAILY"), "{ics}");
            assert_eq!(ics.matches("RECURRENCE-ID").count(), 2, "{ics}");
            let (status, _, _) =
                send(&router, "GET", "/dav/calendars/events/ahead.ics", None, "").await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn deleting_a_series_object_keeps_the_meetings_that_took_place() {
            let (router, events) = with_a_series_object();
            let (_, headers, _) =
                send(&router, "GET", "/dav/calendars/events/daily.ics", None, "").await;
            let etag = headers[header::ETAG].to_str().unwrap().to_string();
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri("/dav/calendars/events/daily.ics")
                        .header(header::AUTHORIZATION, auth())
                        .header("If-Match", etag)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            let left: Vec<String> = events
                .events
                .lock()
                .unwrap()
                .iter()
                .map(|e| e.object_id.clone())
                .collect();
            assert!(left.contains(&"held".to_string()), "{left:?}");
            assert!(!left.contains(&"ahead".to_string()), "{left:?}");
            assert!(!left.contains(&"daily".to_string()), "{left:?}");
        }

        #[tokio::test]
        async fn listed_events_carry_their_content_type() {
            let (router, _) = with_events();
            let (_, _, body) = send(
                &router,
                "PROPFIND",
                "/dav/calendars/events/",
                Some("1"),
                PROBE,
            )
            .await;
            let members = body.matches("<d:getetag>").count();
            assert!(members > 0, "{body}");
            assert_eq!(
                body.matches("<d:getcontenttype>text/calendar</d:getcontenttype>")
                    .count(),
                members,
                "{body}"
            );
            let (_, _, body) = send(
                &router,
                "PROPFIND",
                "/dav/calendars/events/bafyreieee.ics",
                Some("0"),
                PROBE,
            )
            .await;
            assert!(
                body.contains("<d:getcontenttype>text/calendar</d:getcontenttype>"),
                "{body}"
            );
        }

        #[tokio::test]
        async fn deleting_an_event_archives_it() {
            let (router, events) = with_events();
            let (etag, _) = get_event(&router, "bafyreieee").await;
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri("/dav/calendars/events/bafyreieee.ics")
                        .header(header::AUTHORIZATION, auth())
                        .header("If-Match", etag)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert!(
                events
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|e| e.object_id != "bafyreieee")
            );
        }
    }

    // ------------------------------------------ writes in a person's calendar

    const ALICE: &str = "bafyreialice";
    const BOB: &str = "bafyreibob";

    fn person_path(member: &str, name: &str) -> String {
        format!(
            "/dav/calendars/tasks-{}/{name}.ics",
            anytype_caldav::feed::collection_key(member)
        )
    }

    /// Alice and Bob each have a calendar; the piano is shared, Alice first.
    fn grouped() -> (Router, Arc<Store>) {
        let store = Arc::new(Store::default());
        *store.members.lock().unwrap() = [(ALICE, "Алиса"), (BOB, "Боб")]
            .into_iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect();
        for (id, name, assignees) in [
            ("bafyreiaaa", "Pay rent", vec![ALICE]),
            ("bafyreiccc", "Move the piano", vec![ALICE, BOB]),
        ] {
            let mut task = task(id, name);
            task.assignees = assignees.into_iter().map(String::from).collect();
            store.tasks.lock().unwrap().push(task);
        }
        serve(store)
    }

    async fn delete_at(router: &Router, path: &str) -> StatusCode {
        let (status, _, _) = send(router, "DELETE", path, None, "").await;
        status
    }

    fn assignees_of(store: &Store, object_id: &str) -> Option<Vec<String>> {
        store
            .tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.object_id == object_id)
            .map(|t| t.assignees.clone())
    }

    #[tokio::test]
    async fn a_task_created_in_a_persons_calendar_is_assigned_to_them() {
        let (router, store) = grouped();
        let uid = "0b9a4f2c-5d1e-4c3a-9f7e-2a6b8c1d0e3f";
        let body = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:{uid}\r\nSUMMARY:Tune the piano\r\nSTATUS:NEEDS-ACTION\r\nEND:VTODO\r\nEND:VCALENDAR\r\n"
        );
        let path = person_path(BOB, uid);
        let (status, _) = put(&router, &path, Some(("If-None-Match", "*")), &body).await;
        assert_eq!(status, StatusCode::CREATED);

        let created = store.tasks.lock().unwrap().last().cloned().unwrap();
        assert_eq!(created.assignees, vec![BOB.to_string()]);
        // And it is served where it was put.
        let (status, _, _) = send(&router, "GET", &path, None, "").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_task_created_among_the_unassigned_has_nobody() {
        let (router, store) = grouped();
        let body = "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:abc\r\nSUMMARY:x\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        let (status, _) = put(
            &router,
            "/dav/calendars/tasks-unassigned/abc.ics",
            Some(("If-None-Match", "*")),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let created = store.tasks.lock().unwrap().last().cloned().unwrap();
        assert!(created.assignees.is_empty());
    }

    #[tokio::test]
    async fn deleting_from_a_persons_calendar_takes_them_off_the_task() {
        let (router, store) = grouped();

        // Shared with Bob: it becomes his.
        assert_eq!(
            delete_at(&router, &person_path(ALICE, "bafyreiccc")).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            assignees_of(&store, "bafyreiccc"),
            Some(vec![BOB.to_string()])
        );
        let (status, _, _) = send(&router, "GET", &person_path(BOB, "bafyreiccc"), None, "").await;
        assert_eq!(status, StatusCode::OK);

        // Hers alone: it joins the unassigned, and nothing is archived.
        assert_eq!(
            delete_at(&router, &person_path(ALICE, "bafyreiaaa")).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(assignees_of(&store, "bafyreiaaa"), Some(Vec::new()));
        let unassigned = "/dav/calendars/tasks-unassigned/bafyreiaaa.ics";
        let (status, _, _) = send(&router, "GET", unassigned, None, "").await;
        assert_eq!(status, StatusCode::OK);

        // Among the unassigned there is nobody to take off: it is archived.
        assert_eq!(delete_at(&router, unassigned).await, StatusCode::NO_CONTENT);
        assert_eq!(assignees_of(&store, "bafyreiaaa"), None);
    }

    /// Calino moves a task to another calendar with a PUT there, under a name
    /// made from the UID, and then a DELETE of the old resource.
    #[tokio::test]
    async fn moving_a_task_to_another_calendar_hands_it_over() {
        let (router, store) = grouped();
        let (_, _, ics) = send(&router, "GET", &person_path(ALICE, "bafyreiaaa"), None, "").await;
        let moved = person_path(BOB, "bafyreiaaa~40anytype-task-exporter");
        let (status, _) = put(&router, &moved, None, &ics).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            delete_at(&router, &person_path(ALICE, "bafyreiaaa")).await,
            StatusCode::NO_CONTENT
        );

        assert_eq!(
            assignees_of(&store, "bafyreiaaa"),
            Some(vec![BOB.to_string()])
        );
        assert_eq!(store.tasks.lock().unwrap().len(), 2);
        let (status, _, _) = send(&router, "GET", &person_path(BOB, "bafyreiaaa"), None, "").await;
        assert_eq!(status, StatusCode::OK);

        // A shared task: only the person it is moved away from leaves it.
        let (_, _, ics) = send(&router, "GET", &person_path(ALICE, "bafyreiccc"), None, "").await;
        let unassigned = "/dav/calendars/tasks-unassigned/bafyreiccc~40anytype-task-exporter.ics";
        let (status, _) = put(&router, unassigned, None, &ics).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            assignees_of(&store, "bafyreiccc"),
            Some(vec![BOB.to_string()])
        );
    }

    /// What 2026-09-18 left behind: a second object carrying the UID of the
    /// first. The original is served and the copy is left out.
    #[tokio::test]
    async fn a_copy_with_the_uid_of_another_task_does_not_take_the_calendars_down() {
        let (router, store) = grouped();
        let mut copy = task("bafyreicopy", "Pay rent");
        copy.ical_uid = Some("bafyreiaaa@anytype-task-exporter".to_string());
        copy.assignees = vec![BOB.to_string()];
        store.tasks.lock().unwrap().push(copy);

        let (status, _, _) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), PROBE).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        let (status, _, _) =
            send(&router, "GET", &person_path(ALICE, "bafyreiaaa"), None, "").await;
        assert_eq!(status, StatusCode::OK);
        let copy = person_path(BOB, "bafyreiaaa~40anytype-task-exporter");
        let (status, _, _) = send(&router, "GET", &copy, None, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // ------------------------------------------------- an account per person

    fn account(member: &str) -> String {
        use anytype_caldav::accounts;
        let pair = format!(
            "{}:{}",
            accounts::username(member),
            accounts::password(SECRET.as_bytes(), member)
        );
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(pair)
        )
    }

    async fn send_as(
        router: &Router,
        authorization: &str,
        method: &str,
        path: &str,
        body: &str,
    ) -> (StatusCode, String) {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::AUTHORIZATION, authorization)
                    .header("Depth", "1")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn a_person_signs_in_and_finds_their_own_calendar_first() {
        let (router, _) = grouped();
        let (status, body) =
            send_as(&router, &account(BOB), "PROPFIND", "/dav/calendars/", "").await;
        assert_eq!(status, StatusCode::MULTI_STATUS);

        let own = person_path(BOB, "").replace(".ics", "");
        let other = person_path(ALICE, "").replace(".ics", "");
        let unassigned = "/dav/calendars/tasks-unassigned/";
        let href = |href: &str| format!("<d:href>{href}</d:href>");
        let at = |path: &str| body.find(&href(path)).unwrap();
        assert!(at(&own) < at(unassigned), "{body}");
        // Alice's calendar is left out.
        assert!(!body.contains(&href(&other)), "{body}");

        // Nobody in particular finds everyone's.
        let (_, shared) = send_as(&router, &auth(), "PROPFIND", "/dav/calendars/", "").await;
        assert!(shared.contains(&href(&own)), "{shared}");
        assert!(shared.contains(&href(&other)), "{shared}");
    }

    /// The piano is Alice's first and Bob's second. Each of them finds it in
    /// their own calendar and nowhere else; anyone else finds it in Alice's.
    #[tokio::test]
    async fn a_shared_task_is_in_each_assignees_own_calendar() {
        let (router, _) = grouped();
        let alice = person_path(ALICE, "").replace(".ics", "");
        let bob = person_path(BOB, "").replace(".ics", "");
        let piano = |body: &str| body.contains("SUMMARY:Move the piano");
        for (who, own, other) in [(account(BOB), &bob, &alice), (account(ALICE), &alice, &bob)] {
            let (_, body) = send_as(&router, &who, "REPORT", own, TODO_QUERY).await;
            assert!(piano(&body), "{body}");
            let (_, body) = send_as(&router, &who, "REPORT", other, TODO_QUERY).await;
            assert!(!piano(&body), "{body}");
        }
        let (_, body) = send_as(&router, &auth(), "REPORT", &alice, TODO_QUERY).await;
        assert!(piano(&body), "{body}");
        let (_, body) = send_as(&router, &auth(), "REPORT", &bob, TODO_QUERY).await;
        assert!(!piano(&body), "{body}");

        // Bob reads the piano in his calendar and takes himself off it there.
        let (status, _) = send_as(
            &router,
            &account(BOB),
            "GET",
            &person_path(BOB, "bafyreiccc"),
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send_as(
            &router,
            &account(BOB),
            "DELETE",
            &person_path(BOB, "bafyreiccc"),
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, body) = send_as(&router, &account(BOB), "REPORT", &alice, TODO_QUERY).await;
        assert!(piano(&body), "{body}");
    }

    /// Bob's calendar holds more for Bob than for anyone else, so its ctag
    /// has to say so, or his client would never fetch the difference.
    #[tokio::test]
    async fn the_ctag_of_a_calendar_follows_what_its_reader_is_shown() {
        let (router, _) = grouped();
        let bob = person_path(BOB, "").replace(".ics", "");
        let ctag = |body: String| {
            let start = body.find("<cs:getctag>").unwrap();
            let end = body[start..].find("</cs:getctag>").unwrap();
            body[start..start + end].to_string()
        };
        let (_, his) = send_as(&router, &account(BOB), "PROPFIND", &bob, "").await;
        let (_, shared) = send_as(&router, &auth(), "PROPFIND", &bob, "").await;
        assert_ne!(ctag(his), ctag(shared));
        let (_, home) = send_as(&router, &account(BOB), "PROPFIND", "/dav/calendars/", "").await;
        let (_, his) = send_as(&router, &account(BOB), "PROPFIND", &bob, "").await;
        assert!(home.contains(&ctag(his)), "{home}");
    }

    #[tokio::test]
    async fn a_wrong_password_or_a_person_with_no_account_is_refused() {
        let (router, store) = grouped();
        let wrong = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!(
                "{}:nope",
                anytype_caldav::accounts::username(ALICE)
            ))
        );
        let (status, _) = send_as(&router, &wrong, "PROPFIND", "/dav/calendars/", "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Someone the directory does not list has no account, whatever the
        // secret would derive for them.
        let (status, _) = send_as(
            &router,
            &account("bafyreistranger"),
            "PROPFIND",
            "/dav/calendars/",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(store.tasks.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn each_person_names_the_calendars_for_themselves() {
        let (router, _) = grouped();
        let unassigned = "/dav/calendars/tasks-unassigned/";
        let body = r#"<propertyupdate xmlns="DAV:"><set><prop><displayname>Ничьё</displayname></prop></set></propertyupdate>"#;
        let (status, _) = send_as(&router, &account(ALICE), "PROPPATCH", unassigned, body).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);

        let (_, hers) = send_as(&router, &account(ALICE), "PROPFIND", "/dav/calendars/", "").await;
        assert!(
            hers.contains("<d:displayname>Ничьё</d:displayname>"),
            "{hers}"
        );
        let (_, his) = send_as(&router, &account(BOB), "PROPFIND", "/dav/calendars/", "").await;
        assert!(!his.contains("Ничьё"), "{his}");
        assert!(
            his.contains("<d:displayname>Без исполнителя</d:displayname>"),
            "{his}"
        );
    }

    #[tokio::test]
    async fn each_person_keeps_client_documents_of_their_own() {
        let (router, _) = grouped();
        let path = "/dav/calendars/calino-settings/calino-settings.ics";
        let document = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:calino-settings\r\nSUMMARY:alice\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let (status, _) = send_as(&router, &account(ALICE), "PUT", path, document).await;
        assert!(status.is_success(), "{status}");

        let (status, hers) = send_as(&router, &account(ALICE), "GET", path, "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(hers.contains("SUMMARY:alice"), "{hers}");
        let (status, _) = send_as(&router, &account(BOB), "GET", path, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_as(&router, &auth(), "GET", path, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

// ------------------------------------------------- one calendar per assignee

mod grouped {
    use std::{collections::BTreeMap, sync::Mutex};

    use anytype_caldav::feed::{UNASSIGNED, collection_key};

    use super::*;

    const ALICE: &str = "_participant_space_alice";
    const BOB: &str = "_participant_space_bob";
    /// Described by the space, named by no task, with no account.
    const CAROL: &str = "bafyreicarol";

    /// Reads the tasks afresh on every request, so a test can change one and
    /// see the collections move.
    struct Assigned(Mutex<Vec<Task>>);

    #[async_trait]
    impl TaskSource for Assigned {
        async fn list_tasks(&self) -> Result<TaskBatch, SourceError> {
            Ok(TaskBatch {
                tasks: self.0.lock().unwrap().clone(),
                warnings: Vec::new(),
                members: BTreeMap::from([
                    (ALICE.to_string(), "Алиса".to_string()),
                    (BOB.to_string(), "Боб".to_string()),
                    (CAROL.to_string(), "Кэрол".to_string()),
                ]),
                account_holders: Default::default(),
            })
        }
    }

    fn assigned(id: &str, name: &str, assignees: &[&str]) -> Task {
        let mut task = super::task(id, name);
        task.assignees = assignees.iter().map(|id| id.to_string()).collect();
        task
    }

    fn grouped_router() -> (Router, Arc<Assigned>) {
        let source = Arc::new(Assigned(Mutex::new(vec![
            assigned("bafyreiaaa", "Pay rent", &[ALICE]),
            assigned("bafyreibbb", "Guitar", &[BOB]),
            assigned("bafyreiccc", "Move the piano", &[ALICE, BOB]),
            assigned("bafyreiddd", "Nobody's", &[]),
        ])));
        let renderer = VTodoRenderer::new(
            CalendarConfig {
                timezone: Saratov,
                name: "Anytype Tasks".into(),
                date_only_timezone: Saratov,
                language: anytype_caldav::locale::Language::Ru,
            },
            RemindersConfig {
                enabled: false,
                lead_time: chrono::Duration::minutes(30),
                all_day_time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            },
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        );
        // No caching interval: a test changes a task and asks again.
        let feed = Arc::new(FeedService::new(
            source.clone(),
            renderer,
            Duration::from_secs(0),
            Duration::from_secs(5),
        ));
        let router = http::router(
            AppState {
                feed,
                allowed_origins: Arc::new(Vec::new()),
                #[cfg(feature = "builtin-push")]
                push: None,
                caldav: Some(Arc::new(Credentials::new("me", "pw"))),
                writer: None,
                events: None,
                events_in_tasks: false,
                calendar_names: Default::default(),
                documents: None,
            },
            "/f/secret/todos.ics",
        );
        (router, source)
    }

    fn path_of(key: &str) -> String {
        format!("/dav/calendars/tasks-{key}/")
    }

    fn ctag_of(body: &str, href: &str) -> String {
        body.split(&format!("<d:href>{href}</d:href>"))
            .nth(1)
            .and_then(|rest| rest.split("<cs:getctag>").nth(1))
            .and_then(|rest| rest.split("</cs:getctag>").next())
            .unwrap_or_else(|| panic!("no ctag for {href} in {body}"))
            .to_string()
    }

    #[tokio::test]
    async fn the_home_set_lists_one_calendar_per_assignee_and_not_the_flat_one() {
        let (router, _) = grouped_router();
        let (status, _, body) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        // Calino keeps one entry per UID, so a task is listed once.
        assert!(
            !body.contains("<d:href>/dav/calendars/tasks/</d:href>"),
            "{body}"
        );
        for (member, name) in [(ALICE, "Алиса"), (BOB, "Боб")] {
            let href = path_of(&collection_key(member));
            assert!(body.contains(&format!("<d:href>{href}</d:href>")), "{body}");
            assert!(
                body.contains(&format!("<d:displayname>{name}</d:displayname>")),
                "{body}"
            );
        }
        assert!(
            body.contains(&format!("<d:href>{}</d:href>", path_of(UNASSIGNED))),
            "{body}"
        );
        // Nobody's tasks and no account: no calendar.
        assert!(!body.contains(&path_of(&collection_key(CAROL))), "{body}");
        assert_eq!(
            body.matches("<c:comp name=\"VTODO\"/>").count(),
            3,
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_query_in_one_calendar_returns_only_that_assignees_tasks() {
        let (router, _) = grouped_router();
        let (status, _, body) = send(
            &router,
            "REPORT",
            &path_of(&collection_key(BOB)),
            Some("1"),
            TODO_QUERY,
        )
        .await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert_eq!(body.matches("<d:response>").count(), 1, "{body}");
        assert!(body.contains("SUMMARY:Guitar"), "{body}");
        assert!(!body.contains("SUMMARY:Pay rent"), "{body}");
        // Shared with Alice, who comes first: it is hers alone.
        assert!(!body.contains("SUMMARY:Move the piano"), "{body}");

        let alice = path_of(&collection_key(ALICE));
        let (_, _, hers) = send(&router, "REPORT", &alice, Some("1"), TODO_QUERY).await;
        assert!(
            hers.contains(&format!("<d:href>{alice}bafyreiccc.ics</d:href>")),
            "{hers}"
        );
        // And it does not answer under his path either.
        let (status, _, _) = send(
            &router,
            "GET",
            &format!("{}bafyreiccc.ics", path_of(&collection_key(BOB))),
            None,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (_, _, flat) = send(
            &router,
            "REPORT",
            "/dav/calendars/tasks/",
            Some("1"),
            TODO_QUERY,
        )
        .await;
        assert_eq!(flat.matches("<d:response>").count(), 4, "{flat}");
    }

    #[tokio::test]
    async fn a_changed_task_moves_only_the_ctag_of_its_own_calendar() {
        let (router, source) = grouped_router();
        let (_, _, before) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;

        source.0.lock().unwrap()[0].name = "Pay rent today".into();
        let (_, _, after) = send(&router, "PROPFIND", "/dav/calendars/", Some("1"), "").await;

        let alice = path_of(&collection_key(ALICE));
        let bob = path_of(&collection_key(BOB));
        assert_ne!(ctag_of(&before, &alice), ctag_of(&after, &alice));
        assert_eq!(ctag_of(&before, &bob), ctag_of(&after, &bob));
        assert_eq!(
            ctag_of(&before, &path_of(UNASSIGNED)),
            ctag_of(&after, &path_of(UNASSIGNED))
        );
    }

    /// A subscription saved before an assignee left the space.
    #[tokio::test]
    async fn an_unknown_collection_is_missing() {
        let (router, _) = grouped_router();
        let (status, _, _) = send(
            &router,
            "REPORT",
            "/dav/calendars/tasks-deadbeef1234/",
            Some("1"),
            TODO_QUERY,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn dav_without_a_builtin_sender_exposes_neither_set_of_push_routes() {
    let r = router();
    for prefix in ["", "/f/secret"] {
        for (method, route) in [("GET", "key"), ("POST", "subscribe"), ("POST", "test")] {
            assert_eq!(
                send(&r, method, &format!("{prefix}/push/{route}"), None, "")
                    .await
                    .0,
                StatusCode::NOT_FOUND
            );
        }
    }
    assert_eq!(
        send(&r, "PROPFIND", "/dav/", Some("0"), PRINCIPAL_QUERY)
            .await
            .0,
        StatusCode::MULTI_STATUS
    );
}
