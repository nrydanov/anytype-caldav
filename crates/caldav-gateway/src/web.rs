//! Single-owner HTTP adapter: DAV discovery, proxy requests and Web Push subscriptions.

use crate::{
    Gateway,
    dav::{self, LOCAL},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use base64::Engine;
use calendar_web_push::{BrowserSubscription, Notification};
use reqwest::Url;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::{Arc, atomic::Ordering};
use subtle::ConstantTimeEq;

const MAX: usize = 2 * 1024 * 1024;

#[derive(Clone)]
struct Http {
    gateway: Arc<Gateway>,
    auth: Option<[u8; 32]>,
}

pub(crate) fn router(gateway: Arc<Gateway>, password: &str) -> Router {
    let basic =
        base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", gateway.owner, password));
    let app = Http {
        gateway,
        auth: Some(Sha256::digest(format!("Basic {basic}")).into()),
    };
    Router::new().fallback(handle).with_state(app)
}

pub(crate) fn upstream_router(gateway: Arc<Gateway>) -> Router {
    Router::new().fallback(handle).with_state(Http {
        gateway,
        auth: None,
    })
}

fn for_account(header: &axum::http::HeaderValue, account: &str) -> bool {
    header
        .to_str()
        .ok()
        .and_then(|s| s.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Basic"))
        .and_then(|(_, v)| base64::engine::general_purpose::STANDARD.decode(v).ok())
        .is_some_and(|pair| {
            pair.iter()
                .position(|b| *b == b':')
                .is_some_and(|i| &pair[..i] == account.as_bytes() && pair.len() > i + 1)
        })
}

async fn handle(State(http): State<Http>, req: Request) -> Response {
    let app = http.gateway;
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    if path == "/.well-known/caldav" {
        return axum::response::Redirect::temporary("/dav/").into_response();
    }
    if path == "/push/key" && method == Method::GET {
        return match app.public_key() {
            Some(key) => Json(serde_json::json!({"publicKey": key})).into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        };
    }
    let incoming = req.headers().get("authorization");
    let authorized = match (&http.auth, incoming) {
        (Some(hash), Some(h)) => bool::from(Sha256::digest(h.as_bytes()).as_slice().ct_eq(hash)),
        (None, Some(h)) if for_account(h, app.dav.account()) => {
            if path.starts_with("/push/")
                || path == "/status"
                || method == Method::OPTIONS
                || matches!(
                    path.trim_end_matches('/'),
                    "" | "/dav" | "/dav/principal" | "/dav/calendars"
                )
            {
                match app.dav.verify_principal(h).await {
                    Ok(value) => value,
                    Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
                }
            } else {
                // The resource handler forwards this credential, never the poller's password.
                true
            }
        }
        _ => false,
    };
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            [("www-authenticate", "Basic realm=\"Calendar gateway\"")],
        )
            .into_response();
    }
    if path == "/status" && method == Method::GET {
        return match app
            .db()
            .and_then(|db| db.status(chrono::Utc::now().timestamp()))
        {
            Ok(v) => Json(v).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    let (parts, body) = req.into_parts();
    let Ok(body) = to_bytes(body, MAX).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if path.starts_with("/push/") {
        if method != Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return push_api(&app, &path, &body).await;
    }
    if method == Method::OPTIONS {
        return (
            StatusCode::NO_CONTENT,
            [
                ("dav", "1, calendar-access"),
                ("allow", "OPTIONS, PROPFIND, REPORT, GET, HEAD, PUT, DELETE"),
            ],
        )
            .into_response();
    }
    match dav_api(
        &app,
        &path,
        method,
        &parts.headers,
        &body,
        http.auth.is_none(),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => {
            eprintln!("DAV request could not be completed");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

#[derive(Deserialize)]
struct Registration {
    #[serde(flatten)]
    sub: BrowserSubscription,
    #[serde(default)]
    muted: Vec<String>,
}

async fn push_api(a: &Gateway, path: &str, body: &[u8]) -> Response {
    let Some(sender) = &a.sender else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match path {
        "/push/subscribe" => {
            if !a.ready.load(Ordering::Acquire) {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            let Ok(reg) = serde_json::from_slice::<Registration>(body) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            if !valid_device(&reg.sub) {
                return StatusCode::BAD_REQUEST.into_response();
            };
            let muted = reg
                .muted
                .iter()
                .filter_map(|s| a.origin.join(s).ok())
                .any(|u| {
                    u.origin() == a.origin.origin()
                        && u.path().trim_end_matches('/') == LOCAL.trim_end_matches('/')
                        || (u.origin() == a.dav.collection.origin()
                            && u.path().trim_end_matches('/')
                                == a.dav.collection.path().trim_end_matches('/'))
                });
            match a.register_device(&reg.sub, muted) {
                Ok(()) => StatusCode::NO_CONTENT.into_response(),
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        }
        "/push/test" => {
            let Ok(devices) = a.db().and_then(|d| d.devices()) else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            let n = Notification {
                title: "Calendar".into(),
                body: "Push test".into(),
                url: None,
                day: None,
                tag: Some("test".into()),
            };
            let mut delivered = 0;
            for d in &devices {
                if matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(10), sender.push(d, &n))
                        .await,
                    Ok(Ok(()))
                ) {
                    delivered += 1
                }
            }
            let status = if delivered == 0 {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            };
            (
                status,
                Json(serde_json::json!({
                    "delivered": delivered,
                    "subscriptions": devices.len(),
                })),
            )
                .into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) fn valid_device(s: &BrowserSubscription) -> bool {
    let Ok(u) = s.endpoint.parse::<Url>() else {
        return false;
    };
    let h = u.host_str().unwrap_or("");
    let vendor = h.ends_with(".push.apple.com")
        || h == "fcm.googleapis.com"
        || h == "updates.push.services.mozilla.com"
        || h.ends_with(".push.services.mozilla.com");
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    vendor
        && u.scheme() == "https"
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none()
        && b64
            .decode(&s.keys.p256dh)
            .is_ok_and(|k| k.len() == 65 && k[0] == 4)
        && b64.decode(&s.keys.auth).is_ok_and(|k| k.len() == 16)
}

fn xml(status: StatusCode, body: String) -> Response {
    (
        status,
        [("content-type", "application/xml; charset=utf-8")],
        body,
    )
        .into_response()
}

fn discovery(path: &str) -> Response {
    let kind = if path == "/dav/principal/" {
        "principal"
    } else {
        "collection"
    };
    xml(
        StatusCode::MULTI_STATUS,
        format!(
            "<d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
                <d:response>\
                    <d:href>{path}</d:href>\
                    <d:propstat>\
                        <d:prop>\
                            <d:resourcetype><d:{kind}/></d:resourcetype>\
                            <d:current-user-principal>\
                                <d:href>/dav/principal/</d:href>\
                            </d:current-user-principal>\
                            <c:calendar-home-set>\
                                <d:href>/dav/calendars/</d:href>\
                            </c:calendar-home-set>\
                        </d:prop>\
                        <d:status>HTTP/1.1 200 OK</d:status>\
                    </d:propstat>\
                </d:response>\
            </d:multistatus>"
        ),
    )
}

async fn dav_api(
    a: &Gateway,
    path: &str,
    method: Method,
    headers: &HeaderMap,
    body: &[u8],
    passthrough: bool,
) -> Result<Response> {
    let home = path.trim_end_matches('/') == "/dav/calendars";
    if matches!(
        path.trim_end_matches('/'),
        "" | "/dav" | "/dav/principal" | "/dav/calendars"
    ) {
        if method.as_str() != "PROPFIND" {
            return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
        }
        if !home || headers.get("depth").and_then(|v| v.to_str().ok()) == Some("0") {
            return Ok(discovery(&format!("{}/", path.trim_end_matches('/'))));
        }
    }
    let suffix = if home || path == LOCAL.trim_end_matches('/') {
        ""
    } else if let Some(s) = path.strip_prefix(LOCAL) {
        s
    } else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if dav::valid_suffix(suffix).is_err() {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    }
    if !matches!(
        method.as_str(),
        "GET" | "HEAD" | "PROPFIND" | "REPORT" | "PUT" | "DELETE"
    ) {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    if suffix.is_empty() && matches!(method.as_str(), "PUT" | "DELETE") {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let dest = a.dav.collection.join(suffix)?;
    let auth = if passthrough {
        Some(
            headers
                .get("authorization")
                .context("missing client credential")?,
        )
    } else {
        None
    };
    let mut request = a.dav.request_as(method.clone(), dest.clone(), auth)?;
    for key in [
        "content-type",
        "if-match",
        "if-none-match",
        "depth",
        "prefer",
        "accept",
    ] {
        if let Some(v) = headers.get(key) {
            if key == "depth" && home {
                continue;
            }
            request = request.header(key, v);
        }
    }
    if home {
        request = request.header("Depth", "0")
    }
    if !body.is_empty() {
        if matches!(method.as_str(), "REPORT" | "PROPFIND") {
            let mapped = dav::rewrite(std::str::from_utf8(body)?, |h| {
                let u = a.origin.join(h)?;
                ensure!(u.origin() == a.origin.origin(), "wrong origin");
                let suffix = u.path().strip_prefix(LOCAL).context("wrong collection")?;
                dav::valid_suffix(suffix)?;
                Ok(a.dav.collection.join(suffix)?.path().into())
            })?;
            request = request.body(mapped)
        } else {
            request = request.body(body.to_vec())
        }
    }
    let up = request.send().await?;
    let status = up.status();
    let mut builder = Response::builder().status(status);
    for k in [
        "content-type",
        "etag",
        "last-modified",
        "dav",
        "allow",
        "retry-after",
    ] {
        if let Some(v) = up.headers().get(k) {
            builder = builder.header(k, v)
        }
    }
    let localize = |href: &str| -> Result<String> {
        let u = dest.join(href)?;
        Ok(format!("{LOCAL}{}", a.dav.suffix(&u)?))
    };
    if let Some(loc) = up.headers().get("location") {
        builder = builder.header("location", localize(loc.to_str()?)?)
    }
    let bytes = dav::limited_body(up).await?;
    let content = if status == StatusCode::MULTI_STATUS {
        Body::from(dav::rewrite(std::str::from_utf8(&bytes)?, |s| {
            Ok(localize(s).unwrap_or_else(|_| s.to_owned()))
        })?)
    } else {
        Body::from(bytes)
    };
    Ok(builder.body(content)?)
}
