//! Web Push delivery.
//!
//! The transport belongs to the browser vendor: Safari hands the client a
//! subscription endpoint on Apple's infrastructure, and this service only
//! signs and POSTs to it. Two independent crypto layers are involved — a VAPID
//! signature that proves *who is sending*, and payload encryption with keys
//! the browser generated, which means Apple relays ciphertext it cannot read.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use web_push::{
    ContentEncoding, HyperWebPushClient, SubscriptionInfo, VapidSignatureBuilder, WebPushClient,
    WebPushMessageBuilder,
};

#[derive(Debug, thiserror::Error)]
pub enum PushError {
    #[error("cannot read the VAPID private key at {path}: {source}")]
    KeyRead {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("the VAPID private key is not a usable P-256 PEM key: {0}")]
    KeyInvalid(String),
    #[error("cannot write a new VAPID private key at {path}: {source}")]
    KeyWrite {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("building the push message failed: {0}")]
    Build(String),
    #[error("the push service rejected the message: {0}")]
    Rejected(String),
    #[error("could not reach the push service: {0}")]
    Transport(String),
}

/// A subscription exactly as the browser produced it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct BrowserSubscription {
    pub endpoint: String,
    pub keys: SubscriptionKeys,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SubscriptionKeys {
    pub p256dh: String,
    pub auth: String,
}

/// What a notification carries. The PoC service worker reads the flat
/// fields; Safari reads the declarative envelope added by [`payload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notification {
    pub title: String,
    pub body: String,
    /// Opened when the notification is tapped.
    pub url: Option<String>,
    /// Collapses repeats for the same task rather than stacking them.
    pub tag: Option<String>,
    /// The day the reminder is about, for opening that day in the calendar.
    #[serde(skip)]
    pub day: Option<chrono::NaiveDate>,
}

/// The JSON sent to the browser. With an `app_url` it also carries the
/// Declarative Web Push envelope (`web_push: 8030`, WebKit, iOS 18.4): Safari
/// shows `notification` itself, with no service worker, and opens `navigate`
/// on tap. The flat fields stay for the PoC page's service worker.
pub fn payload(notification: &Notification, app_url: Option<&str>) -> serde_json::Value {
    let mut value = serde_json::to_value(notification).expect("plain struct");
    if let Some(app_url) = app_url {
        let navigate = match notification.day {
            Some(day) => format!("{app_url}?date={}", day.format("%Y-%m-%d")),
            None => app_url.to_string(),
        };
        let mut declarative = serde_json::json!({
            "title": notification.title,
            "body": notification.body,
            "navigate": navigate,
        });
        if let Some(tag) = &notification.tag {
            declarative["tag"] = serde_json::json!(tag);
        }
        value["web_push"] = serde_json::json!(8030);
        value["notification"] = declarative;
    }
    value
}

/// Delivery to one browser subscription. The caller selects recipients and
/// decides when to retry; implementations should make a single attempt.
#[async_trait]
pub trait PushSender: Send + Sync {
    /// Stable VAPID public key used to register subscriptions for this sender.
    fn public_key(&self) -> &str;

    /// Return [`PushError::Rejected`] only for a permanently invalid subscription.
    async fn push(
        &self,
        subscription: &BrowserSubscription,
        notification: &Notification,
    ) -> Result<(), PushError>;
}

/// Default Web Push sender backed by a local VAPID key.
pub struct WebPushSender {
    vapid_pem: Vec<u8>,
    public_key: String,
    app_url: Option<String>,
    client: HyperWebPushClient,
}

/// Makes the VAPID key at `path` when there is none: a P-256 key in SEC1 PEM,
/// readable by its owner only, in a directory made if missing. An existing
/// file is never touched, not even an unreadable one: a new key would cut off
/// every subscription made with the old. The key is made before the file, so
/// a failure cannot leave an empty file behind. Returns whether it made one.
pub fn ensure_vapid_key(path: &std::path::Path) -> Result<bool, PushError> {
    use std::io::Write;

    if path.exists() {
        return Ok(false);
    }
    let pem = openssl::ec::EcGroup::from_curve_name(openssl::nid::Nid::X9_62_PRIME256V1)
        .and_then(|group| openssl::ec::EcKey::generate(&group))
        .and_then(|key| key.private_key_to_pem())
        .map_err(|err| PushError::KeyInvalid(err.to_string()))?;

    let write_error = |source| PushError::KeyWrite {
        path: path.display().to_string(),
        source,
    };
    if let Some(directory) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(directory).map_err(write_error)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        // Made by someone else in the meantime: theirs stands.
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(err) => return Err(write_error(err)),
    };
    file.write_all(&pem).map_err(write_error)?;
    Ok(true)
}

impl WebPushSender {
    pub fn load(
        private_key_path: &std::path::Path,
        app_url: Option<String>,
    ) -> Result<Self, PushError> {
        let vapid_pem = std::fs::read(private_key_path).map_err(|source| PushError::KeyRead {
            path: private_key_path.display().to_string(),
            source,
        })?;

        // Derived once at startup: served to the client, which hands it to
        // Safari when creating the subscription. Safari binds it to that
        // subscription, and Apple later checks our signature against it.
        let partial = VapidSignatureBuilder::from_pem_no_sub(vapid_pem.as_slice())
            .map_err(|err| PushError::KeyInvalid(err.to_string()))?;
        let public_key = base64_url(&partial.get_public_key());

        Ok(Self {
            vapid_pem,
            public_key,
            app_url,
            client: HyperWebPushClient::new(),
        })
    }

    pub fn public_key(&self) -> &str {
        &self.public_key
    }

    /// Send one notification to one explicitly selected device.
    pub async fn push(
        &self,
        subscription: &BrowserSubscription,
        notification: &Notification,
    ) -> Result<(), PushError> {
        let info = SubscriptionInfo::new(
            subscription.endpoint.clone(),
            subscription.keys.p256dh.clone(),
            subscription.keys.auth.clone(),
        );

        let signature = VapidSignatureBuilder::from_pem(self.vapid_pem.as_slice(), &info)
            .map_err(|err| PushError::Build(err.to_string()))?
            .build()
            .map_err(|err| PushError::Build(err.to_string()))?;

        let payload = serde_json::to_vec(&payload(notification, self.app_url.as_deref()))
            .map_err(|err| PushError::Build(err.to_string()))?;

        let mut builder = WebPushMessageBuilder::new(&info);
        builder.set_payload(ContentEncoding::Aes128Gcm, &payload);
        builder.set_vapid_signature(signature);
        let message = builder
            .build()
            .map_err(|err| PushError::Build(err.to_string()))?;

        self.client.send(message).await.map_err(|err| match err {
            // The browser dropped this subscription; the caller prunes it.
            web_push::WebPushError::EndpointNotValid(_)
            | web_push::WebPushError::EndpointNotFound(_) => {
                PushError::Rejected(format!("410 ({err})"))
            }
            other => PushError::Transport(other.to_string()),
        })
    }
}

#[async_trait]
impl PushSender for WebPushSender {
    fn public_key(&self) -> &str {
        WebPushSender::public_key(self)
    }

    async fn push(
        &self,
        subscription: &BrowserSubscription,
        notification: &Notification,
    ) -> Result<(), PushError> {
        WebPushSender::push(self, subscription, notification).await
    }
}

fn base64_url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reminder() -> Notification {
        Notification {
            title: "Семинар".into(),
            body: "Начало через 15 минут — сегодня в 10:00".into(),
            url: Some("https://object.any.coop/obj".into()),
            tag: Some("obj".into()),
            day: chrono::NaiveDate::from_ymd_opt(2026, 9, 20),
        }
    }

    #[test]
    fn without_an_app_url_the_payload_stays_flat() {
        let value = payload(&reminder(), None);
        assert_eq!(value["title"], "Семинар");
        assert_eq!(value["url"], "https://object.any.coop/obj");
        assert!(value.get("web_push").is_none(), "{value}");
        assert!(value.get("day").is_none(), "{value}");
    }

    #[test]
    fn with_an_app_url_the_payload_is_also_declarative() {
        let value = payload(&reminder(), Some("https://calendar.example/"));
        assert_eq!(value["web_push"], 8030);
        assert_eq!(value["notification"]["title"], "Семинар");
        assert_eq!(value["notification"]["body"], value["body"]);
        assert_eq!(
            value["notification"]["navigate"],
            "https://calendar.example/?date=2026-09-20"
        );
        assert_eq!(value["notification"]["tag"], "obj");
        // The PoC worker keeps reading the flat fields.
        assert_eq!(value["tag"], "obj");

        let mut test = reminder();
        test.day = None;
        test.tag = None;
        let value = payload(&test, Some("https://calendar.example/"));
        assert_eq!(
            value["notification"]["navigate"],
            "https://calendar.example/"
        );
        assert!(value["notification"].get("tag").is_none(), "{value}");
    }
}
