//! External crate: exercise only the API available to an embedding application.
use caldav_gateway::{Gateway, GatewayConfig, PushSender};
use calendar_web_push::{WebPushSender, ensure_vapid_key};
use std::{path::Path, sync::Arc};

fn config(dir: &Path) -> GatewayConfig {
    GatewayConfig {
        collection: "https://upstream.invalid/work/".into(),
        upstream_ip: None,
        anytype_tasks: false,
        upstream_user: "up".into(),
        owner: "me".into(),
        public_origin: "https://calendar.invalid/".into(),
        timezone: "UTC".into(),
        state: dir.join("state.db"),
        vapid_key: dir.join("key.pem"),
        enable_push: false,
    }
}

#[tokio::test]
async fn embedding_needs_neither_a_listener_nor_cli_secrets_and_releases_the_db_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path());
    let open = || Gateway::open(&c, "app-password".into());
    let g = open().unwrap();
    assert!(g.public_key().is_none());
    g.send_due().await.unwrap();
    assert!(!c.vapid_key.exists());
    assert!(
        open().is_err(),
        "two senders must not race on this database"
    );
    drop(g);
    assert!(open().is_ok());
}

#[tokio::test]
async fn injected_sender_uses_its_own_key_and_respects_the_database_binding() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    let sender = |name: &str| -> Arc<dyn PushSender> {
        let key = dir.path().join(name);
        ensure_vapid_key(&key).unwrap();
        Arc::new(WebPushSender::load(&key, None).unwrap())
    };
    let open = |cfg: &GatewayConfig, name| {
        Gateway::open_with_sender(cfg, "app-password".into(), sender(name))
    };

    // A disabled sender must not claim the database's VAPID binding.
    drop(open(&c, "disabled.pem").unwrap());
    c.enable_push = true;
    let g = open(&c, "first.pem").unwrap();
    assert!(g.public_key().is_none(), "not ready before first sync");
    drop(g);
    assert!(open(&c, "first.pem").is_ok());
    let err = open(&c, "other.pem").err().expect("key change must fail");
    assert!(err.to_string().contains("VAPID key changed"));
    assert!(!c.vapid_key.exists());
}
