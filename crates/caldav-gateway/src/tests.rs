use super::*;
use axum::{Router, body::to_bytes, extract::Request, http::StatusCode, response::IntoResponse};
use calendar_web_push::SubscriptionKeys;
use chrono::{DateTime, Duration as Delta};
use std::sync::atomic::AtomicBool;

#[derive(Default)]
struct RecordingSender {
    attempts: Mutex<Vec<(String, Notification)>>,
    fail_once: Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl PushSender for RecordingSender {
    fn public_key(&self) -> &str {
        "test-key"
    }

    async fn push(&self, sub: &BrowserSubscription, n: &Notification) -> Result<(), PushError> {
        self.attempts
            .lock()
            .unwrap()
            .push((sub.endpoint.clone(), n.clone()));
        let mut fail_once = self.fail_once.lock().unwrap();
        if fail_once.as_ref() == Some(&sub.endpoint) {
            *fail_once = None;
            return Err(PushError::Transport("offline".into()));
        }
        Ok(())
    }
}

fn event(start: &str, more: &str) -> String {
    format!(
        "BEGIN:VEVENT\r\n\
        UID:event1\r\n\
        SUMMARY:Review\r\n\
        DTSTART:{start}\r\n\
        {more}BEGIN:VALARM\r\n\
        ACTION:DISPLAY\r\n\
        TRIGGER:-PT5M\r\n\
        END:VALARM\r\n\
        END:VEVENT\r\n"
    )
}

fn calendar(events: &str) -> String {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{events}END:VCALENDAR\r\n")
}

fn date(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn status(body: String) -> String {
    format!(
        "<d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"{}\">{body}</d:multistatus>",
        dav::CAL
    )
}

fn report(ics: &str) -> String {
    status(format!(
        "<d:response>\
            <d:href>/work/e.ics</d:href>\
            <d:propstat>\
                <d:prop>\
                    <d:getetag>\"one\"</d:getetag>\
                    <c:calendar-data>{}</c:calendar-data>\
                </d:prop>\
                <d:status>HTTP/1.1 200 OK</d:status>\
            </d:propstat>\
        </d:response>",
        dav::escape(ics)
    ))
}

fn sub(key: &str) -> BrowserSubscription {
    BrowserSubscription {
        endpoint: format!("https://fcm.googleapis.com/{key}"),
        keys: SubscriptionKeys {
            p256dh: "abc".into(),
            auth: "abc".into(),
        },
    }
}

#[test]
fn exceptions_move_and_cancel_only_their_own_occurrence() {
    let mut events = event(
        "20261201T100000Z",
        "RRULE:FREQ=DAILY;COUNT=5\r\nEXDATE:20261202T100000Z\r\n",
    );
    events += &event("20261203T110000Z", "RECURRENCE-ID:20261203T100000Z\r\n");
    events += "BEGIN:VEVENT\r\n\
        UID:event1\r\n\
        RECURRENCE-ID:20261204T100000Z\r\n\
        STATUS:CANCELLED\r\n\
        END:VEVENT\r\n";
    let mut times = schedule::alarms(
        &calendar(&events),
        chrono_tz::UTC,
        date("2026-12-01T00:00:00Z"),
        date("2026-12-06T00:00:00Z"),
    )
    .unwrap()
    .into_iter()
    .map(|a| a.at)
    .collect::<Vec<_>>();
    times.sort();
    assert_eq!(
        times,
        [
            "2026-12-01T09:55:00Z",
            "2026-12-03T10:55:00Z",
            "2026-12-05T09:55:00Z"
        ]
        .map(|s| date(s).timestamp())
    );
}

#[test]
fn timezone_and_absent_alarms() {
    let e = event("20261201T100000", "").replace("DTSTART:", "DTSTART;TZID=Europe/Berlin:");
    let from = date("2026-12-01T00:00:00Z");
    let a = schedule::alarms(&calendar(&e), chrono_tz::UTC, from, from + Delta::days(1)).unwrap();
    assert_eq!(a[0].at, date("2026-12-01T08:55:00Z").timestamp());
    let none = e.replace(
        "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n",
        "",
    );
    assert!(
        schedule::alarms(
            &calendar(&none),
            chrono_tz::UTC,
            from,
            from + Delta::days(1)
        )
        .unwrap()
        .is_empty()
    )
}

async fn serve(router: Router) -> (Url, tokio::task::JoinHandle<()>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let u = format!("http://{}/", l.local_addr().unwrap())
        .parse()
        .unwrap();
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    (u, task)
}

fn app(dir: &std::path::Path, url: Url) -> Gateway {
    Gateway {
        dav: dav::Dav::new(url, "user".into(), "upstream".into(), None).unwrap(),
        origin: "https://local.example".parse().unwrap(),
        db: Mutex::new(Db::open(&dir.join("test.db"), "one owner").unwrap()),
        owner: "owner".into(),
        _state_lock: tempfile::tempfile().unwrap(),
        sync_guard: Default::default(),
        dispatch_guard: Default::default(),
        tz: chrono_tz::UTC,
        sender: None,
        ready: AtomicBool::new(false),
    }
}

#[tokio::test]
async fn sync_then_dispatch_offline_after_move_failure_and_restart() {
    let at = Utc::now();
    let fmt = |d: DateTime<Utc>| d.format("%Y%m%dT%H%M%SZ").to_string();
    let current = Arc::new(Mutex::new(report(&calendar(&event(
        &fmt(at + Delta::minutes(5)),
        "",
    )))));
    let reply = current.clone();
    let (upstream, server) = serve(Router::new().fallback(move |req: Request| {
        let reply = reply.clone();
        async move {
            assert_eq!(req.method().as_str(), "REPORT");
            assert_eq!(req.uri().path(), "/work/");
            assert_eq!(req.headers()["authorization"], "Basic dXNlcjp1cHN0cmVhbQ==");
            (StatusCode::MULTI_STATUS, reply.lock().unwrap().clone())
        }
    }))
    .await;
    let url = upstream.join("work/").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let a = app(dir.path(), url.clone());
    a.sync_once().await.unwrap();
    let phone = sub("phone");
    let mac = sub("mac");
    a.db().unwrap().register(&phone, false).unwrap();
    a.db().unwrap().register(&mac, false).unwrap();
    a.db().unwrap().register(&sub("muted"), true).unwrap();
    assert!(
        a.db()
            .unwrap()
            .next(at.timestamp(), 3600)
            .unwrap()
            .is_some()
    );
    *current.lock().unwrap() = report(&calendar(&event(&fmt(at + Delta::minutes(10)), "")));
    a.sync_once().await.unwrap();
    assert!(
        a.db()
            .unwrap()
            .next(at.timestamp(), 3600)
            .unwrap()
            .is_none()
    );
    let due = (at + Delta::minutes(5)).timestamp();
    *current.lock().unwrap() = status(
        "<d:response>\
            <d:href>/work/e.ics</d:href>\
            <d:status>HTTP/1.1 503 Busy</d:status>\
        </d:response>"
            .into(),
    );
    assert!(a.sync_once().await.is_err());
    server.abort();
    drop(a);
    let mut a = app(dir.path(), url);
    assert!(Db::open(&dir.path().join("test.db"), "different owner").is_err());
    let sender = Arc::new(RecordingSender::default());
    *sender.fail_once.lock().unwrap() = Some(mac.endpoint.clone());
    a.sender = Some(sender.clone());
    a.dispatch(|| due).await.unwrap();
    let first = std::mem::take(&mut *sender.attempts.lock().unwrap());
    let mut sent = Vec::new();
    for (endpoint, notification) in first {
        assert_eq!(notification.title, "Review");
        sent.push(endpoint);
    }
    sent.sort();
    assert_eq!(sent, vec![mac.endpoint.clone(), phone.endpoint]);

    a.dispatch(|| due + 59).await.unwrap();
    assert!(sender.attempts.lock().unwrap().is_empty());
    a.dispatch(|| due + 60).await.unwrap();
    let retries = sender.attempts.lock().unwrap();
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0].0, mac.endpoint);
    assert!(a.db().unwrap().next(due + 61, 3600).unwrap().is_none());
}

#[tokio::test]
async fn dav_proxy_preserves_conflicts_and_rewrites_multiget_both_ways() {
    let (upstream, _u) = serve(Router::new().fallback(|req: Request| async move {
        assert_eq!(req.headers()["authorization"], "Basic dXNlcjp1cHN0cmVhbQ==");
        if req.method().as_str() == "PUT" {
            assert_eq!(req.uri().path(), "/work/e.ics");
            assert_eq!(req.headers()["if-match"], "\"old\"");
            return StatusCode::PRECONDITION_FAILED.into_response();
        }
        assert_eq!(req.method().as_str(), "REPORT");
        let b = to_bytes(req.into_body(), 1024).await.unwrap();
        assert!(
            std::str::from_utf8(&b)
                .unwrap()
                .contains("<d:href>/work/e.ics</d:href>")
        );
        (
            StatusCode::MULTI_STATUS,
            report(&calendar(&event("20261201T100000Z", ""))),
        )
            .into_response()
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let (gateway, _g) = serve(
        Arc::new(app(dir.path(), upstream.join("work/").unwrap()))
            .router("pass")
            .unwrap(),
    )
    .await;
    let client = reqwest::Client::new();
    let url = gateway.join(dav::LOCAL).unwrap();
    assert_eq!(client.get(url.clone()).send().await.unwrap().status(), 401);
    assert_eq!(
        client
            .post(gateway.join("push/subscribe").unwrap())
            .body("{}")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .put(url.join("e.ics").unwrap())
            .basic_auth("owner", Some("pass"))
            .header("if-match", "\"old\"")
            .body("body")
            .send()
            .await
            .unwrap()
            .status(),
        412
    );
    let response = client
        .request(reqwest::Method::from_bytes(b"REPORT").unwrap(), url)
        .basic_auth("owner", Some("pass"))
        .body(
            "<c:calendar-multiget xmlns:c=\"urn:ietf:params:xml:ns:caldav\" xmlns:d=\"DAV:\">\
                <d:href>/dav/calendars/work/e.ics</d:href>\
            </c:calendar-multiget>",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 207);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("<d:href>/dav/calendars/work/e.ics</d:href>")
    );
}

#[tokio::test]
async fn sync_token_unchanged_deleted_and_invalidated() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = Arc::new(AtomicUsize::new(0));
    let steps = count.clone();
    let now = Utc::now();
    let fmt = (now + Delta::minutes(5))
        .format("%Y%m%dT%H%M%SZ")
        .to_string();
    let (up, _server) = serve(Router::new().fallback(move |req: Request| {
        let step = steps.fetch_add(1, Ordering::Relaxed);
        let full = report(&calendar(&event(&fmt, "")));
        async move {
            let bytes = to_bytes(req.into_body(), 4096).await.unwrap();
            let request = std::str::from_utf8(&bytes).unwrap();
            let reply = match step {
                0 => {
                    assert!(request.contains("<d:sync-token></d:sync-token>"));
                    full.replace(
                        "</d:multistatus>",
                        "<d:sync-token>a</d:sync-token></d:multistatus>",
                    )
                }
                1 => {
                    assert!(request.contains("<d:sync-token>a</d:sync-token>"));
                    status("<d:sync-token>b</d:sync-token>".into())
                }
                2 => {
                    assert!(request.contains("<d:sync-token>b</d:sync-token>"));
                    status(
                        "<d:response>\
                            <d:href>/work/e.ics</d:href>\
                            <d:status>HTTP/1.1 404 Not Found</d:status>\
                        </d:response>\
                        <d:sync-token>c</d:sync-token>"
                            .into(),
                    )
                }
                // A rejected token forces a full query in the same sync pass.
                3 => return StatusCode::FORBIDDEN.into_response(),
                4 => {
                    assert!(request.contains("calendar-query"));
                    full
                }
                _ => panic!("unexpected REPORT"),
            };
            (StatusCode::MULTI_STATUS, reply).into_response()
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let a = app(dir.path(), up.join("work/").unwrap());
    a.db().unwrap().register(&sub("mac"), false).unwrap();
    for due in [true, true, false, true] {
        a.sync_once().await.unwrap();
        assert_eq!(
            a.db()
                .unwrap()
                .next(now.timestamp(), 3600)
                .unwrap()
                .is_some(),
            due
        )
    }
    assert_eq!(count.load(Ordering::Relaxed), 5);
    assert!(a.db().unwrap().checkpoint().unwrap().token.is_none());
}

#[tokio::test]
async fn push_registration_requires_auth_ready_and_honors_mute() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let mut a = app(dir.path(), "https://up.example/work/".parse().unwrap());
    let sender = Arc::new(RecordingSender::default());
    a.sender = Some(sender.clone());
    let a = Arc::new(a);
    let (origin, _) = serve(a.router("pass").unwrap()).await;
    let client = reqwest::Client::new();
    let url = origin.join("push/subscribe").unwrap();
    let endpoint = "https://web.push.apple.com/example";
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let body = |muted: bool| {
        let muted = if muted {
            vec!["https://local.example/dav/calendars/work/"]
        } else {
            vec![]
        };
        serde_json::json!({
            "endpoint": endpoint,
            "keys": {
                "p256dh": b64.encode([4; 65]),
                "auth": b64.encode([0; 16]),
            },
            "muted": muted,
        })
        .to_string()
    };
    let post = |muted| {
        client
            .post(url.clone())
            .basic_auth("owner", Some("pass"))
            .body(body(muted))
    };
    assert_eq!(post(true).send().await.unwrap().status(), 503);
    assert_eq!(
        client
            .get(origin.join("push/key").unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    a.ready.store(true, std::sync::atomic::Ordering::Release);
    let key = client
        .get(origin.join("push/key").unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(key.status(), 200);
    let key: serde_json::Value = serde_json::from_slice(&key.bytes().await.unwrap()).unwrap();
    assert_eq!(key["publicKey"], sender.public_key());
    assert_eq!(
        client
            .post(url.clone())
            .basic_auth("someone", Some("pass"))
            .body(body(false))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(post(true).send().await.unwrap().status(), 204);
    let r = db::Resource {
        href: "e.ics".into(),
        etag: "v1".into(),
        alarms: vec![schedule::Alarm {
            uid: "one".into(),
            occurrence: 10,
            at: 10,
            start: 10,
            title: "meeting".into(),
            anchor: calendar_text::ReminderAnchor::Start,
            all_day: false,
        }],
    };
    a.db()
        .unwrap()
        .apply(
            &db::Snapshot {
                full: true,
                token: None,
                updates: vec![r],
                removed: vec![],
            },
            10,
        )
        .unwrap();
    assert!(a.db().unwrap().next(10, 60).unwrap().is_none());
    assert_eq!(post(false).send().await.unwrap().status(), 204);
    assert_eq!(
        a.db().unwrap().next(10, 60).unwrap().unwrap().sub.endpoint,
        endpoint
    );

    let response = client
        .post(origin.join("push/test").unwrap())
        .basic_auth("owner", Some("pass"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let attempts = sender.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].0, endpoint);
    assert_eq!(attempts[0].1.tag.as_deref(), Some("test"));
    assert_eq!(attempts[0].1.url.as_deref(), Some("https://local.example/"));
}

#[test]
fn mixed_anytype_uses_only_open_task_absolute_alarms() {
    let task = "BEGIN:VTODO\r\n\
        UID:t1\r\n\
        SUMMARY:Task\r\n\
        DUE:20261201T120000Z\r\n\
        STATUS:NEEDS-ACTION\r\n\
        BEGIN:VALARM\r\n\
        ACTION:DISPLAY\r\n\
        TRIGGER;VALUE=DATE-TIME:20261201T115500Z\r\n\
        END:VALARM\r\n\
        END:VTODO\r\n";
    let start = date("2026-12-01T00:00:00Z");
    let read = |ics: &str, mixed| {
        schedule::alarms_for_collection(
            &calendar(ics),
            chrono_tz::UTC,
            start,
            start + Delta::days(1),
            mixed,
        )
        .unwrap()
    };
    assert_eq!(
        read(task, true)[0].at,
        date("2026-12-01T11:55:00Z").timestamp()
    );
    assert!(read(task, false).is_empty());
    assert!(read(&task.replace("NEEDS-ACTION", "COMPLETED"), true).is_empty());
}

#[tokio::test]
async fn upstream_auth_passes_client_secret_and_protects_local_apis() {
    use base64::Engine;

    let (source, _s) = serve(Router::new().fallback(|req: Request| async move {
        let auth = &req.headers()["authorization"];
        assert_ne!(
            auth, "Basic dXNlcjp1cHN0cmVhbQ==",
            "must not use poller auth"
        );
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("user:interactive")
        );
        if auth != expected.as_str() {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        match req.uri().path() {
            "/work/e.ics" => (StatusCode::OK, "event").into_response(),
            "/" => {
                let principal = "<d:response><d:propstat>\
                    <d:prop><d:current-user-principal>\
                        <d:href>/principals/user</d:href>\
                    </d:current-user-principal></d:prop>\
                    <d:status>HTTP/1.1 200 OK</d:status>\
                </d:propstat></d:response>";
                (StatusCode::MULTI_STATUS, status(principal.into())).into_response()
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }))
    .await;
    let d = tempfile::tempdir().unwrap();
    let g = Arc::new(app(d.path(), source.join("work/").unwrap()));
    let (site, _g) = serve(g.upstream_auth_router()).await;
    let client = reqwest::Client::new();
    for path in ["dav/calendars/work/e.ics", "status"] {
        for (user, pw, want) in [
            ("user", "interactive", 200),
            ("user", "wrong", 401),
            ("another", "interactive", 401),
        ] {
            assert_eq!(
                client
                    .get(site.join(path).unwrap())
                    .basic_auth(user, Some(pw))
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16(),
                want
            )
        }
    }
}

#[tokio::test]
async fn reminder_text_uses_local_days_and_actual_dispatch_time() {
    let dir = tempfile::tempdir().unwrap();
    let mut g = app(dir.path(), "https://up.example/work/".parse().unwrap());
    g.tz = chrono_tz::Europe::Saratov;
    g.db().unwrap().register(&sub("phone"), false).unwrap();
    // 23:35 local time. Midnight with an explicit time is not an all-day event.
    let now = date("2026-12-01T19:35:00Z");
    let mut events = String::new();
    for (id, start) in [
        ("early", "20261201T195000Z"),
        ("late", "20261201T193000Z"),
        ("midnight", "20261201T200000Z"),
        ("day", "20261202"),
        ("later", "20261204T060000Z"),
    ] {
        events += &event(start, "")
            .replace("event1", id)
            .replace("TRIGGER:-PT5M", "TRIGGER;VALUE=DATE-TIME:20261201T193000Z");
    }
    events += "BEGIN:VTODO\r\n\
        UID:task\r\n\
        DUE;VALUE=DATE:20261201\r\n\
        BEGIN:VALARM\r\n\
        ACTION:DISPLAY\r\n\
        TRIGGER;VALUE=DATE-TIME:20261201T193000Z\r\n\
        END:VALARM\r\n\
        END:VTODO\r\n";
    let alarms =
        schedule::alarms_for_collection(&calendar(&events), g.tz, now - Delta::hours(1), now, true)
            .unwrap();
    g.db()
        .unwrap()
        .apply(
            &db::Snapshot {
                full: true,
                token: None,
                removed: vec![],
                updates: vec![db::Resource {
                    href: "events.ics".into(),
                    etag: "one".into(),
                    alarms,
                }],
            },
            now.timestamp(),
        )
        .unwrap();
    let sender = Arc::new(RecordingSender::default());
    g.sender = Some(sender.clone());
    g.dispatch(|| now.timestamp()).await.unwrap();
    let attempts = sender.attempts.lock().unwrap();
    let sent: Vec<_> = attempts.iter().map(|(_, n)| n).collect();
    assert_eq!(
        sent.iter().map(|n| n.body.as_str()).collect::<Vec<_>>(),
        [
            "Начало через 15 минут — сегодня в 23:50",
            "Началось сегодня в 23:30",
            "Начало завтра в 00:00",
            "Начало завтра",
            "Начало 4 декабря в 10:00",
            "Дедлайн сегодня",
        ]
    );
    assert_eq!(
        sent[2].url.as_deref(),
        Some("https://local.example/?date=2026-12-02")
    );
    assert_eq!(sent[3].url, sent[2].url);
}

#[test]
fn upgrading_alarm_metadata_preserves_deliveries_and_refreshes_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    let mut db = Db::open(&path, "owner").unwrap();
    let snapshot = db::Snapshot {
        full: true,
        token: Some("first".into()),
        removed: vec![],
        updates: vec![db::Resource {
            href: "day.ics".into(),
            etag: "one".into(),
            alarms: vec![schedule::Alarm {
                uid: "event".into(),
                occurrence: 100,
                at: 90,
                start: 100,
                title: "Day".into(),
                anchor: calendar_text::ReminderAnchor::Start,
                all_day: true,
            }],
        }],
    };
    db.apply(&snapshot, 90).unwrap();
    db.register(&sub("phone"), false).unwrap();
    let sent = db.next(90, 60).unwrap().unwrap();
    db.record(&sent, true, 0).unwrap();
    db.register(&sub("mac"), false).unwrap();
    drop(db);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "ALTER TABLE alarms DROP COLUMN anchor; ALTER TABLE alarms DROP COLUMN all_day;",
        )
        .unwrap();
    let mut db = Db::open(&path, "owner").unwrap();
    assert_eq!(db.checkpoint().unwrap().full_at, None);
    assert_eq!(db.next(91, 60).unwrap().unwrap().id, sent.id);
    db.apply(&snapshot, 92).unwrap();
    drop(db);
    let db = Db::open(&path, "owner").unwrap();
    assert_eq!(db.checkpoint().unwrap().full_at, Some(92));
    let pending = db.next(93, 60).unwrap().unwrap();
    assert_eq!(pending.sub, sub("mac"));
    assert!(pending.alarm.all_day);
    db.record(&pending, true, 0).unwrap();
    assert!(db.next(94, 60).unwrap().is_none());
}
