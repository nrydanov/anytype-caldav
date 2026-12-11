//! Endpoints available only with the optional built-in sender.
use super::{AppState, secret_prefix};
use crate::push::{BrowserSubscription, Notification};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use tracing::{error, info, warn};
pub(super) fn mount(
    mut router: Router<AppState>,
    state: &AppState,
    feed_path: &str,
) -> Router<AppState> {
    // Push endpoints live under the feed's own secret prefix. On a public
    // deployment that prefix is the only thing protecting the feed, and an
    // open /push/subscribe would let anyone register to receive the reminders.
    // A feed path with no prefix, such as the default /todos.ics, has no
    // secret to hide them behind, so they are not offered at all: they would
    // stand open at the root and clash with the password-guarded ones below.
    let prefix = secret_prefix(feed_path);
    if state.push.is_some() && !prefix.is_empty() {
        router = router
            .route(&format!("{prefix}/push/key"), get(push_key))
            .route(&format!("{prefix}/push/subscribe"), post(push_subscribe))
            .route(&format!("{prefix}/push/test"), post(push_test));
    }

    // The same endpoints for a script served with the calendar app, which must
    // not know the feed's secret prefix. The key is public; subscribing and
    // the test send need the CalDAV credentials.
    if state.push.is_some() && state.caldav.is_some() {
        router = router
            .route("/push/key", get(push_key))
            .route("/push/subscribe", post(authorized_subscribe))
            .route("/push/test", post(authorized_test));
    }

    router
}

async fn push_key(State(state): State<AppState>) -> Response {
    match &state.push {
        Some(push) => Json(serde_json::json!({ "publicKey": push.public_key() })).into_response(),
        None => (StatusCode::NOT_FOUND, "push is disabled").into_response(),
    }
}

async fn push_subscribe(
    State(state): State<AppState>,
    Json(subscription): Json<BrowserSubscription>,
) -> Response {
    match &state.push {
        Some(push) => match push.store(subscription) {
            Ok(()) => (StatusCode::NO_CONTENT, "").into_response(),
            Err(err) => {
                error!(error = %err, "cannot store push subscription");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "cannot store subscription",
                )
                    .into_response()
            }
        },
        None => (StatusCode::NOT_FOUND, "push is disabled").into_response(),
    }
}

/// Who a push request comes from: the shared login or a person's own account.
/// A refusal is a 401 without `WWW-Authenticate`, since a challenge would make
/// the browser open its own sign-in dialog over the app.
async fn reader(state: &AppState, headers: &HeaderMap) -> Option<crate::caldav::Reader> {
    let reader = match &state.caldav {
        Some(credentials) => credentials.reader(&state.feed, headers).await,
        None => None,
    };
    if reader.is_none() {
        warn!(
            presented = headers.contains_key(header::AUTHORIZATION),
            "push request without valid credentials"
        );
    }
    reader
}

/// The body of an authorized subscribe: the browser's subscription and the
/// calendars it is not to be reminded from. A client that predates `muted`
/// mutes nothing.
#[derive(serde::Deserialize)]
struct Subscribe {
    #[serde(flatten)]
    subscription: BrowserSubscription,
    #[serde(default)]
    muted: Vec<String>,
}

async fn authorized_subscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    // The body is read as text so the credentials are checked before it is
    // parsed: an anonymous caller learns nothing from a 422.
    let Some(reader) = reader(&state, &headers).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Subscribe {
        subscription,
        muted,
    } = match serde_json::from_str(&body) {
        Ok(subscribe) => subscribe,
        Err(err) => {
            warn!(error = %err, "push subscription body is not a subscription");
            return (StatusCode::UNPROCESSABLE_ENTITY, "not a push subscription").into_response();
        }
    };
    info!(
        endpoint_host = subscription.endpoint.split('/').nth(2).unwrap_or("?"),
        "push subscription from the calendar app"
    );
    // A person's subscription receives the reminders of their own tasks only.
    let person = match &reader {
        crate::caldav::Reader::Person(id) => Some(id.as_str()),
        crate::caldav::Reader::Shared => None,
    };
    let Some(push) = &state.push else {
        return (StatusCode::NOT_FOUND, "push is disabled").into_response();
    };
    // A calendar is named by the last segment of its path, so a client that
    // sends the whole URL is understood as well.
    let muted: Vec<String> = muted
        .iter()
        .filter_map(|calendar| calendar.trim_end_matches('/').rsplit('/').next())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    match push.store_of(subscription, person, &muted) {
        Ok(()) => (StatusCode::NO_CONTENT, "").into_response(),
        Err(err) => {
            error!(error = %err, "cannot store push subscription");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot store subscription",
            )
                .into_response()
        }
    }
}

async fn authorized_test(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match reader(&state, &headers).await {
        None => StatusCode::UNAUTHORIZED.into_response(),
        Some(crate::caldav::Reader::Shared) => push_test(State(state)).await,
        // A person's test goes where their reminders go, not to everyone in
        // the space.
        Some(crate::caldav::Reader::Person(id)) => send_test(&state, Some(&[id])).await,
    }
}

/// Proves the whole chain end to end without waiting for a real deadline.
async fn push_test(State(state): State<AppState>) -> Response {
    send_test(&state, None).await
}

async fn send_test(state: &AppState, assignees: Option<&[String]>) -> Response {
    let Some(push) = &state.push else {
        return (StatusCode::NOT_FOUND, "push is disabled").into_response();
    };
    let notification = Notification {
        title: "Anytype".to_string(),
        body: state.feed.language().test_notification().to_string(),
        url: None,
        tag: Some("test".to_string()),
        day: None,
    };
    let (delivered, attempted) = push.notify(&notification, assignees, &[]).await;
    Json(serde_json::json!({ "delivered": delivered, "subscriptions": attempted })).into_response()
}
