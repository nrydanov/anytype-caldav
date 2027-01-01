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

/// A notification ready for delivery. The caller chooses the click destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notification {
    pub title: String,
    pub body: String,
    pub url: Option<String>,
    /// Notifications with the same tag replace one another.
    pub tag: Option<String>,
}

/// Keep the flat fields for service workers. Declarative Web Push additionally
/// requires a navigation URL, which the browser opens when the user taps.
pub fn payload(notification: &Notification, declarative: bool) -> serde_json::Value {
    let mut value = serde_json::to_value(notification).expect("plain struct");
    if declarative && let Some(navigate) = &notification.url {
        let mut envelope = serde_json::json!({
            "title": notification.title,
            "body": notification.body,
            "navigate": navigate,
        });
        if let Some(tag) = &notification.tag {
            envelope["tag"] = serde_json::json!(tag);
        }
        value["web_push"] = serde_json::json!(8030);
        value["notification"] = envelope;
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
    declarative: bool,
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
    pub fn load(private_key_path: &std::path::Path) -> Result<Self, PushError> {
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
            declarative: true,
            client: HyperWebPushClient::new(),
        })
    }

    /// Disable the declarative envelope for clients that handle links themselves.
    pub fn with_declarative(mut self, enabled: bool) -> Self {
        self.declarative = enabled;
        self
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

        let payload = serde_json::to_vec(&payload(notification, self.declarative))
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

    fn message() -> Notification {
        Notification {
            title: "New message".into(),
            body: "Hello".into(),
            url: Some("https://example.org/inbox?item=42#reply".into()),
            tag: Some("message-42".into()),
        }
    }

    #[test]
    fn flat_payload_preserves_the_callers_link() {
        let n = message();
        assert_eq!(payload(&n, false), serde_json::to_value(&n).unwrap());
    }

    #[test]
    fn declarative_payload_uses_the_same_link_as_the_service_worker() {
        let mut n = message();
        let value = payload(&n, true);
        assert_eq!(value["web_push"], 8030);
        assert_eq!(value["notification"]["title"], n.title);
        assert_eq!(value["notification"]["body"], value["body"]);
        assert_eq!(value["notification"]["tag"], "message-42");
        assert_eq!(
            value["notification"]["navigate"],
            "https://example.org/inbox?item=42#reply"
        );
        assert_eq!(value["notification"]["navigate"], value["url"]);

        n.tag = None;
        assert!(payload(&n, true)["notification"].get("tag").is_none());
    }

    #[test]
    fn no_declarative_envelope_without_a_destination() {
        let mut n = message();
        n.url = None;
        assert_eq!(payload(&n, true), payload(&n, false));
    }
}
