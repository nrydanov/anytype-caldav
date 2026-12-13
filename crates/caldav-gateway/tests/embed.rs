//! External crate: exercise only the API available to an embedding application.
use caldav_gateway::{Gateway, GatewayConfig};

#[tokio::test]
async fn embedding_needs_neither_a_listener_nor_cli_secrets_and_releases_the_db_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let c = GatewayConfig {
        collection: "https://upstream.invalid/work/".into(),
        upstream_ip: None,
        anytype_tasks: false,
        upstream_user: "up".into(),
        owner: "me".into(),
        public_origin: "https://calendar.invalid/".into(),
        timezone: "UTC".into(),
        state: dir.path().join("state.db"),
        vapid_key: dir.path().join("key.pem"),
        enable_push: false,
    };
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
