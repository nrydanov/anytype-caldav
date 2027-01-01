//! Anytype recipient selection and subscription persistence over Web Push.

use crate::state::{StateError, StateStore};
use calendar_web_push::WebPushSender;
pub use calendar_web_push::{
    BrowserSubscription, Notification, PushError, PushSender, SubscriptionKeys, ensure_vapid_key,
    payload,
};
use std::sync::Arc;
use tracing::{debug, info, warn};

pub struct PushService {
    sender: Arc<dyn PushSender>,
    pub(crate) app_url: Option<String>,
    state: Arc<StateStore>,
}

impl std::fmt::Debug for PushService {
    /// Hand-written so the private key can never reach a log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushService")
            .field("vapid_pem", &"<redacted>")
            .field("public_key", &self.public_key())
            .field("subscriptions", &self.subscription_count())
            .finish()
    }
}

impl PushService {
    pub fn load(
        private_key_path: &std::path::Path,
        state: Arc<StateStore>,
        app_url: Option<String>,
    ) -> Result<Arc<Self>, PushError> {
        // Without a calendar app, only the service worker handles Anytype links.
        let sender = WebPushSender::load(private_key_path)?.with_declarative(app_url.is_some());
        Ok(Self::with_sender(state, Arc::new(sender), app_url))
    }

    /// Keep recipient selection and persistence here, but delegate delivery.
    pub fn with_sender(
        state: Arc<StateStore>,
        sender: Arc<dyn PushSender>,
        app_url: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            sender,
            state,
            app_url,
        })
    }

    pub fn public_key(&self) -> &str {
        self.sender.public_key()
    }

    /// Replaces any existing entry for the same endpoint: browsers re-issue a
    /// subscription on their own schedule, and a stale one only produces 410s.
    pub fn store(&self, subscription: BrowserSubscription) -> Result<(), StateError> {
        self.store_of(subscription, None, &[])
    }

    /// Stores a subscription made by a person of the space, who then receives
    /// only the reminders of their own tasks, and none from the `muted`
    /// calendars.
    pub fn store_of(
        &self,
        subscription: BrowserSubscription,
        person: Option<&str>,
        muted: &[String],
    ) -> Result<(), StateError> {
        self.state
            .upsert_subscription_of(&subscription, person, muted)?;
        // Best-effort count: the subscription is already durable, so a failure
        // to read it back is a log-quality problem, not a rejected request.
        info!(
            count = self.subscription_count(),
            "stored a push subscription"
        );
        Ok(())
    }

    pub fn subscription_count(&self) -> usize {
        match self.state.subscription_count() {
            Ok(count) => count,
            Err(err) => {
                warn!(error = %err, "cannot count push subscriptions");
                0
            }
        }
    }

    /// Sends to every stored subscription, returning how many were delivered.
    pub async fn notify_all(&self, notification: &Notification) -> (usize, usize) {
        self.notify(notification, None, &[]).await
    }

    /// Sends a reminder of a task with these assignees; `None` reaches
    /// everyone, whoever they subscribed as. A subscription that muted one of
    /// `calendars` is skipped.
    pub async fn notify(
        &self,
        notification: &Notification,
        assignees: Option<&[String]>,
        calendars: &[String],
    ) -> (usize, usize) {
        let targets = match self.state.subscriptions_reaching(assignees, calendars) {
            Ok(targets) => targets,
            Err(err) => {
                warn!(error = %err, "cannot read push subscriptions");
                return (0, 0);
            }
        };

        let mut delivered = 0;
        let mut gone = Vec::new();
        for subscription in &targets {
            let started = std::time::Instant::now();
            let endpoint = truncate(&subscription.endpoint);
            match self.sender.push(subscription, notification).await {
                Ok(()) => {
                    delivered += 1;
                    debug!(%endpoint, tag = ?notification.tag, elapsed_ms = started.elapsed().as_millis(), "push delivered");
                }
                Err(PushError::Rejected(message)) => {
                    // The browser dropped this subscription; stop keeping it.
                    warn!(%endpoint, %message, "subscription is gone");
                    gone.push(subscription.endpoint.clone());
                }
                Err(err) => {
                    warn!(%endpoint, error = %err, error_debug = ?err, elapsed_ms = started.elapsed().as_millis(), "push delivery failed")
                }
            }
        }

        for endpoint in gone {
            match self.state.remove_subscription(&endpoint) {
                Ok(removed) => {
                    info!(endpoint = %truncate(&endpoint), removed, "removed gone subscription")
                }
                Err(err) => {
                    warn!(error = %err, endpoint = %truncate(&endpoint), "cannot remove gone subscription")
                }
            }
        }

        (delivered, targets.len())
    }
}

/// Endpoints are long and semi-sensitive; logs only need enough to correlate.
fn truncate(endpoint: &str) -> String {
    endpoint.chars().take(48).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::StateStore;

    fn test_state(dir: &tempfile::TempDir) -> Arc<StateStore> {
        Arc::new(StateStore::open(&dir.path().join("state.sqlite3")).unwrap())
    }

    #[tokio::test]
    async fn injected_sender_prunes_only_permanently_rejected_subscriptions() {
        struct Sender;

        #[async_trait::async_trait]
        impl PushSender for Sender {
            fn public_key(&self) -> &str {
                "test-key"
            }

            async fn push(
                &self,
                sub: &BrowserSubscription,
                _: &Notification,
            ) -> Result<(), PushError> {
                match sub.endpoint.as_str() {
                    "expired" => Err(PushError::Rejected("gone".into())),
                    "offline" => Err(PushError::Transport("offline".into())),
                    "active" => Ok(()),
                    _ => panic!("unexpected subscription"),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir);
        let service = PushService::with_sender(state.clone(), Arc::new(Sender), None);
        for endpoint in ["expired", "offline", "active"] {
            service
                .store(BrowserSubscription {
                    endpoint: endpoint.into(),
                    keys: SubscriptionKeys {
                        p256dh: "key".into(),
                        auth: "auth".into(),
                    },
                })
                .unwrap();
        }
        let notification = Notification {
            title: "Test".into(),
            body: "Message".into(),
            url: None,
            tag: None,
        };
        assert_eq!(service.notify_all(&notification).await, (1, 3));
        let remaining = state.subscriptions().unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|s| s.endpoint != "expired"));
    }

    #[test]
    fn restart_keeps_the_same_public_key_and_device_subscription() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("vapid.pem");
        let db = dir.path().join("state.sqlite3");
        ensure_vapid_key(&key).unwrap();
        let state = || Arc::new(StateStore::open(&db).unwrap());
        let sub = BrowserSubscription {
            endpoint: "https://push.example/device".into(),
            keys: SubscriptionKeys {
                p256dh: "key".into(),
                auth: "auth".into(),
            },
        };
        let service = PushService::load(&key, state(), None).unwrap();
        let public_key = service.public_key().to_owned();
        service.store_of(sub.clone(), Some("alice"), &[]).unwrap();
        drop(service);

        let reopened = state();
        let service = PushService::load(&key, reopened.clone(), None).unwrap();
        assert_eq!(service.public_key(), public_key);
        assert_eq!(
            reopened
                .subscriptions_reaching(Some(&["alice".into()]), &[])
                .unwrap(),
            vec![sub]
        );
        assert!(
            reopened
                .subscriptions_reaching(Some(&["bob".into()]), &[])
                .unwrap()
                .is_empty()
        );
    }

    /// The key an operator generates with `openssl ecparam -genkey -name
    /// prime256v1` must load, and must yield the base64url public key the
    /// browser expects in `applicationServerKey`.
    #[test]
    fn loads_an_openssl_generated_key_and_derives_the_public_half() {
        let Ok(path) = std::env::var("VAPID_TEST_PEM") else {
            eprintln!("VAPID_TEST_PEM not set; skipping");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir);
        let service =
            PushService::load(std::path::Path::new(&path), state.clone(), None).expect("key loads");

        let public = service.public_key();
        // An uncompressed P-256 point is 65 bytes -> 87 base64url chars.
        assert_eq!(public.len(), 87, "unexpected key length: {public}");
        assert!(
            !public.contains('+') && !public.contains('/') && !public.contains('='),
            "must be base64url without padding: {public}"
        );
        assert_eq!(service.subscription_count(), 0);

        service
            .store(BrowserSubscription {
                endpoint: "https://push.example/subscription".into(),
                keys: SubscriptionKeys {
                    p256dh: "key".into(),
                    auth: "auth".into(),
                },
            })
            .expect("subscription is persisted");
        drop(service);

        let reloaded =
            PushService::load(std::path::Path::new(&path), state, None).expect("reloads");
        assert_eq!(reloaded.subscription_count(), 1);
    }

    /// A key made on first start loads like one made by hand, is readable by
    /// its owner only, and is never replaced by a later start.
    #[test]
    fn a_missing_key_is_made_once_and_then_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keys").join("vapid.pem");

        assert!(ensure_vapid_key(&path).unwrap(), "made on first call");
        let made = std::fs::read(&path).unwrap();
        assert!(String::from_utf8_lossy(&made).contains("BEGIN EC PRIVATE KEY"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let service = PushService::load(&path, test_state(&directory), None).unwrap();
        assert!(!service.public_key().is_empty());

        assert!(
            !ensure_vapid_key(&path).unwrap(),
            "left alone on the next call"
        );
        assert_eq!(std::fs::read(&path).unwrap(), made);
    }

    #[test]
    fn a_missing_key_file_is_an_actionable_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = PushService::load(
            std::path::Path::new("/nonexistent/vapid.pem"),
            test_state(&dir),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, PushError::KeyRead { .. }), "{err:?}");
        assert!(err.to_string().contains("/nonexistent/vapid.pem"), "{err}");
    }

    #[test]
    fn a_non_key_file_is_rejected_rather_than_half_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-a-vapid-key.pem");
        std::fs::write(&path, b"hello").expect("write");
        let err = PushService::load(&path, test_state(&dir), None).unwrap_err();
        assert!(matches!(err, PushError::KeyInvalid(_)), "{err:?}");
    }
}
