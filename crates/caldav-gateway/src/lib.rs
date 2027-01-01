//! One personal gateway, one database, two independent background tasks.

mod dav;
mod db;
mod schedule;
#[cfg(test)]
mod tests;
mod web;

use anyhow::{Context, Result, ensure};
use calendar_text::Language;
pub use calendar_web_push::{BrowserSubscription, Notification, PushError, PushSender};
use calendar_web_push::{WebPushSender, ensure_vapid_key};
use chrono::Utc;
pub use dav::discover;
use db::Db;
pub use reqwest::Url;
use serde::Deserialize;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

/// One calendar and its local state. Passwords are supplied separately.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// HTTPS collection URL, including the trailing slash.
    pub collection: String,
    pub upstream_user: String,
    /// Optional direct route to this collection host; hostname and TLS checks are unchanged.
    pub upstream_ip: Option<std::net::IpAddr>,
    /// Also consume absolute DISPLAY alarms from tasks in a mixed Anytype collection.
    #[serde(default)]
    pub anytype_tasks: bool,
    pub owner: String,
    /// Public HTTPS origin of the client, without a path.
    pub public_origin: String,
    /// IANA time zone for floating times, dates and notification text.
    pub timezone: String,
    /// SQLite file, exclusive to this owner, account, collection and origin.
    pub state: PathBuf,
    pub vapid_key: PathBuf,
    #[serde(default)]
    pub enable_push: bool,
}

/// Personal reminder engine. Opening it does not spawn tasks or bind a port.
pub struct Gateway {
    // Held until the last reference to the engine is dropped.
    _state_lock: std::fs::File,
    owner: String,
    sync_guard: tokio::sync::Mutex<()>,
    dispatch_guard: tokio::sync::Mutex<()>,
    dav: dav::Dav,
    db: Mutex<Db>,
    origin: Url,
    tz: chrono_tz::Tz,
    sender: Option<Arc<dyn PushSender>>,
    ready: std::sync::atomic::AtomicBool,
}

impl Gateway {
    fn db(&self) -> Result<MutexGuard<'_, Db>> {
        self.db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))
    }

    /// Apply one complete upstream pass. Returns the number of alarms in changed resources.
    pub async fn sync_once(&self) -> Result<usize> {
        let _pass = self.sync_guard.lock().await;
        let now = Utc::now();
        let checkpoint = self.db()?.checkpoint()?;
        let resources = self.dav.read(self.tz, now, &checkpoint).await?;
        let count = resources.updates.iter().map(|r| r.alarms.len()).sum();
        self.db()?.apply(&resources, now.timestamp())?;
        self.ready.store(true, std::sync::atomic::Ordering::Release);
        Ok(count)
    }

    /// Dispatch a bounded batch of due deliveries; no CalDAV access. No-op when push is off.
    pub async fn send_due(&self) -> Result<()> {
        self.dispatch(|| Utc::now().timestamp()).await
    }

    async fn dispatch(&self, now: impl Fn() -> i64) -> Result<()> {
        let Some(sender) = &self.sender else {
            return Ok(());
        };
        let _pass = self.dispatch_guard.lock().await;
        for _ in 0..32 {
            let now = now();
            let Some(j) = self.db()?.next(now, 3600)? else {
                break;
            };
            let start = chrono::DateTime::from_timestamp(j.alarm.start, 0)
                .context("invalid start")?
                .with_timezone(&self.tz);
            let sent_at = chrono::DateTime::from_timestamp(now, 0)
                .context("invalid dispatch time")?
                .with_timezone(&self.tz);
            let body = if j.alarm.all_day {
                Language::Ru.describe_day(j.alarm.anchor, start.date_naive(), sent_at.date_naive())
            } else {
                Language::Ru.describe_time(j.alarm.anchor, start, sent_at)
            };
            let n = Notification {
                title: j.alarm.title.clone(),
                body,
                url: None,
                day: Some(start.date_naive()),
                tag: Some(format!("alarm-{}", j.id)),
            };
            match tokio::time::timeout(Duration::from_secs(15), sender.push(&j.sub, &n)).await {
                Ok(Ok(())) => self.db()?.record(&j, true, 0)?,
                Ok(Err(PushError::Rejected(_))) => self.db()?.forget(&j.sub.endpoint)?,
                _ => {
                    self.db()?.record(&j, false, now + 60)?;
                    eprintln!("push temporarily unsuccessful; retry scheduled");
                }
            }
        }
        Ok(())
    }
}

impl GatewayConfig {
    fn source(&self, password: String) -> Result<(dav::Dav, chrono_tz::Tz)> {
        let url: Url = self.collection.parse()?;
        ensure!(url.scheme() == "https", "use an HTTPS collection URL");
        ensure!(!password.is_empty(), "missing upstream password");
        let mut reader =
            dav::Dav::new(url, self.upstream_user.clone(), password, self.upstream_ip)?;
        reader.anytype_tasks = self.anytype_tasks;
        Ok((
            reader,
            self.timezone
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid time zone"))?,
        ))
    }

    /// Read-only preflight: returns resource and alarm counts without opening local state.
    pub async fn check(&self, password: String) -> Result<(usize, usize)> {
        let (dav, tz) = self.source(password)?;
        let s = dav.read(tz, Utc::now(), &db::Checkpoint::default()).await?;
        Ok((
            s.updates.len(),
            s.updates.iter().map(|r| r.alarms.len()).sum(),
        ))
    }
}

impl Gateway {
    /// Open a single-owner engine. The password is supplied by the caller, never read from the environment.
    pub fn open(c: &GatewayConfig, upstream_password: String) -> Result<Self> {
        Self::open_inner(c, upstream_password, |db, origin| {
            ensure!(
                c.vapid_key.exists() || db.devices()?.is_empty(),
                "subscriptions already exist: restore the matching VAPID key"
            );
            ensure_vapid_key(&c.vapid_key)?;
            Ok(Arc::new(WebPushSender::load(
                &c.vapid_key,
                Some(origin.to_string()),
            )?))
        })
    }

    /// Use the same sender for scheduled reminders and `/push/test` without
    /// reading or creating a key file. `enable_push = false` still disables both.
    pub fn open_with_sender(
        c: &GatewayConfig,
        upstream_password: String,
        sender: Arc<dyn PushSender>,
    ) -> Result<Self> {
        Self::open_inner(c, upstream_password, |_, _| Ok(sender))
    }

    fn open_inner(
        c: &GatewayConfig,
        upstream_password: String,
        make_sender: impl FnOnce(&Db, &Url) -> Result<Arc<dyn PushSender>>,
    ) -> Result<Self> {
        let (dav, tz) = c.source(upstream_password)?;
        let origin: Url = c.public_origin.parse()?;
        ensure!(
            origin.scheme() == "https"
                && origin.path() == "/"
                && origin.query().is_none()
                && origin.fragment().is_none()
                && origin.username().is_empty()
                && origin.password().is_none(),
            "use a public HTTPS origin"
        );
        ensure!(
            !c.owner.is_empty() && !c.owner.contains(':'),
            "invalid gateway owner"
        );
        let scope = serde_json::to_string(&(
            &c.owner,
            &c.upstream_user,
            dav.collection.as_str(),
            origin.as_str(),
        ))?;
        // The two loops must have exactly one writer/dispatcher for this database.
        let mut lock_path = c.state.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        lock.try_lock()
            .context("another gateway already owns this database")?;
        let db = Db::open(&c.state, &scope)?;
        let sender = if c.enable_push {
            let sender = make_sender(&db, &origin)?;
            db.bind_key(sender.public_key())?;
            Some(sender)
        } else {
            None
        };
        Ok(Self {
            dav,
            db: Mutex::new(db),
            owner: c.owner.clone(),
            _state_lock: lock,
            sync_guard: Default::default(),
            dispatch_guard: Default::default(),
            origin,
            tz,
            sender,
            ready: false.into(),
        })
    }

    /// Public key for subscribing in this installation; only advertised after the first successful sync.
    pub fn public_key(&self) -> Option<&str> {
        if !self.ready.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        self.sender.as_deref().map(PushSender::public_key)
    }

    /// Caller must authenticate the configured owner before passing a device here.
    pub fn register_device(&self, sub: &BrowserSubscription, muted: bool) -> Result<()> {
        ensure!(self.public_key().is_some(), "push not ready");
        ensure!(web::valid_device(sub), "invalid push subscription");
        self.db()?.register(sub, muted)
    }

    /// Optional HTTP adapter for Calino. Does not start a listener.
    pub fn router(self: &Arc<Self>, password: &str) -> Result<axum::Router> {
        ensure!(!password.is_empty(), "empty gateway password");
        Ok(web::router(self.clone(), password))
    }

    /// Same single-owner gateway, but interactive authentication is delegated to the upstream.
    pub fn upstream_auth_router(self: &Arc<Self>) -> axum::Router {
        web::upstream_router(self.clone())
    }

    /// Optional polling driver. Drop the future to stop both loops, or call the individual methods instead.
    pub async fn run(&self, poll: Duration) -> Result<()> {
        ensure!(
            (Duration::from_secs(10)..=Duration::from_secs(3600)).contains(&poll),
            "invalid poll interval"
        );
        let sync = async {
            loop {
                match self.sync_once().await {
                    Ok(n) => eprintln!("calendar synchronized: {n} reminders in updated resources"),
                    Err(_) => eprintln!("calendar sync failed; previous snapshot retained"),
                };
                tokio::time::sleep(poll).await;
            }
        };
        let send = async {
            loop {
                if self.send_due().await.is_err() {
                    eprintln!("could not process due deliveries")
                };
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        };
        tokio::join!(sync, send);
        Ok(())
    }
}
