//! One configured owner and collection per database. Never merge two scopes.

use crate::schedule::Alarm;
use anyhow::{Result, ensure};
use calendar_text::ReminderAnchor;
use calendar_web_push::BrowserSubscription;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub struct Resource {
    pub href: String,
    pub etag: String,
    pub alarms: Vec<Alarm>,
}

pub struct Snapshot {
    pub full: bool,
    pub token: Option<String>,
    pub updates: Vec<Resource>,
    pub removed: Vec<String>,
}

#[derive(Default)]
pub struct Checkpoint {
    pub token: Option<String>,
    pub full_at: Option<i64>,
}

pub struct Job {
    pub id: i64,
    pub alarm: Alarm,
    pub sub: BrowserSubscription,
}

pub struct Db(Connection);

impl Db {
    pub fn open(path: &Path, scope: &str) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;

             CREATE TABLE IF NOT EXISTS config(
                 scope TEXT PRIMARY KEY,
                 synced INTEGER,
                 token TEXT,
                 full_at INTEGER,
                 vapid_public TEXT
             );
             CREATE TABLE IF NOT EXISTS resources(
                 href TEXT PRIMARY KEY,
                 etag TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS alarms(
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 href TEXT NOT NULL REFERENCES resources ON DELETE CASCADE,
                 uid TEXT NOT NULL,
                 occurrence INTEGER NOT NULL,
                 fire INTEGER NOT NULL,
                 start INTEGER NOT NULL,
                 title TEXT NOT NULL,
                 seen INTEGER NOT NULL,
                 UNIQUE(href, uid, occurrence, fire)
             );
             CREATE INDEX IF NOT EXISTS due ON alarms(fire);
             CREATE TABLE IF NOT EXISTS devices(
                 endpoint TEXT PRIMARY KEY,
                 data TEXT NOT NULL,
                 muted INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS attempts(
                 alarm INTEGER NOT NULL REFERENCES alarms ON DELETE CASCADE,
                 endpoint TEXT NOT NULL REFERENCES devices ON DELETE CASCADE,
                 done INTEGER NOT NULL,
                 retry INTEGER NOT NULL,
                 PRIMARY KEY(alarm, endpoint)
             );",
        )?;
        let old: Option<String> = conn
            .query_row("SELECT scope FROM config", [], |r| r.get(0))
            .optional()?;
        if let Some(old) = old {
            ensure!(
                scope == old,
                "different owner or collection: use a separate database"
            )
        } else {
            conn.execute("INSERT INTO config(scope) VALUES(?)", [scope])?;
        }
        if !conn.column_exists(None, "alarms", "anchor")? {
            // Refresh metadata from ICS on the next sync, retaining pending jobs
            // and delivery history even if the upstream is currently offline.
            let tx = conn.transaction()?;
            tx.execute_batch(
                "ALTER TABLE alarms ADD COLUMN anchor TEXT NOT NULL DEFAULT 'start';
                 ALTER TABLE alarms ADD COLUMN all_day INTEGER NOT NULL DEFAULT 0;
                 UPDATE config SET full_at=NULL;",
            )?;
            tx.commit()?;
        }
        Ok(Self(conn))
    }

    pub fn bind_key(&self, key: &str) -> Result<()> {
        ensure!(
            self.0.execute(
                "UPDATE config SET vapid_public=?1 WHERE vapid_public IS NULL OR vapid_public=?1",
                [key]
            )? == 1,
            "VAPID key changed: restore the matching private key"
        );
        Ok(())
    }

    pub fn status(&self, now: i64) -> Result<serde_json::Value> {
        let (synced, devices, upcoming, retries): (Option<i64>, u32, u32, u32) = self.0.query_row(
            "SELECT synced,
                    (SELECT count(*) FROM devices),
                    (SELECT count(*) FROM alarms WHERE fire >= ?),
                    (SELECT count(*) FROM attempts WHERE done = 0)
             FROM config",
            [now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        Ok(serde_json::json!({
            "last_sync_unix": synced,
            "subscriptions": devices,
            "upcoming_reminders": upcoming,
            "pending_retries": retries,
        }))
    }

    pub fn checkpoint(&self) -> Result<Checkpoint> {
        Ok(self
            .0
            .query_row("SELECT token,full_at FROM config", [], |r| {
                Ok(Checkpoint {
                    token: r.get(0)?,
                    full_at: r.get(1)?,
                })
            })?)
    }

    /// Commit the schedule and sync token together. Only a full snapshot can
    /// invalidate alarms for resources that were absent from the response.
    pub fn apply(&mut self, snapshot: &Snapshot, now: i64) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS present(href TEXT PRIMARY KEY); DELETE FROM present;",
        )?;
        if snapshot.full {
            tx.execute("UPDATE alarms SET seen=0", [])?;
        }
        for href in &snapshot.removed {
            tx.execute("DELETE FROM resources WHERE href=?", [href])?;
        }
        for r in &snapshot.updates {
            if !snapshot.full {
                tx.execute("UPDATE alarms SET seen=0 WHERE href=?", [&r.href])?;
            }
            tx.execute("INSERT INTO present VALUES(?)", [&r.href])?;
            tx.execute(
                "INSERT INTO resources VALUES(?, ?)
                 ON CONFLICT(href) DO UPDATE SET etag = excluded.etag",
                params![r.href, r.etag],
            )?;
            for a in &r.alarms {
                let anchor = match a.anchor {
                    ReminderAnchor::Start => "start",
                    ReminderAnchor::Deadline => "deadline",
                    ReminderAnchor::Scheduled => "scheduled",
                };
                tx.execute(
                    "INSERT INTO alarms(href, uid, occurrence, fire, start, title, anchor, all_day, seen)
                     VALUES(?, ?, ?, ?, ?, ?, ?, ?, 1)
                     ON CONFLICT(href, uid, occurrence, fire) DO UPDATE SET
                         start = excluded.start,
                         title = excluded.title,
                         anchor = excluded.anchor,
                         all_day = excluded.all_day,
                         seen = 1",
                    params![
                        r.href,
                        a.uid,
                        a.occurrence,
                        a.at,
                        a.start,
                        a.title,
                        anchor,
                        a.all_day
                    ],
                )?;
            }
        }
        tx.execute("DELETE FROM alarms WHERE seen=0", [])?;
        if snapshot.full {
            tx.execute(
                "DELETE FROM resources WHERE href NOT IN (SELECT href FROM present)",
                [],
            )?;
        }
        tx.execute(
            "UPDATE config SET synced=?1, token=?2, full_at=CASE WHEN ?3 THEN ?1 ELSE full_at END",
            params![now, snapshot.token, snapshot.full],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn register(&self, sub: &BrowserSubscription, muted: bool) -> Result<()> {
        self.0.execute(
            "INSERT INTO devices VALUES(?, ?, ?)
             ON CONFLICT(endpoint) DO UPDATE SET data = excluded.data, muted = excluded.muted",
            params![sub.endpoint, serde_json::to_string(sub)?, muted],
        )?;
        Ok(())
    }

    pub fn forget(&self, endpoint: &str) -> Result<()> {
        self.0
            .execute("DELETE FROM devices WHERE endpoint=?", [endpoint])?;
        Ok(())
    }

    pub fn devices(&self) -> Result<Vec<BrowserSubscription>> {
        let mut s = self.0.prepare("SELECT data FROM devices")?;
        s.query_map([], |r| r.get::<_, String>(0))?
            .map(|r| Ok(serde_json::from_str(&r?)?))
            .collect()
    }

    /// Pick one due (alarm, device) pair. A retry never requeues other devices.
    pub fn next(&self, now: i64, late: i64) -> Result<Option<Job>> {
        let mut s = self.0.prepare(
            "SELECT a.id, a.uid, a.occurrence, a.fire, a.start, a.title, a.anchor, a.all_day, d.data
             FROM alarms a
             CROSS JOIN devices d
             LEFT JOIN attempts t ON t.alarm = a.id AND t.endpoint = d.endpoint
             WHERE a.fire BETWEEN ? AND ?
               AND NOT d.muted
               AND coalesce(t.done, 0) = 0
               AND coalesce(t.retry, 0) <= ?
             ORDER BY a.fire, a.id
             LIMIT 1",
        )?;
        let row = s
            .query_row(params![now - late, now, now], |r| {
                Ok((
                    r.get(0)?,
                    Alarm {
                        uid: r.get(1)?,
                        occurrence: r.get(2)?,
                        at: r.get(3)?,
                        start: r.get(4)?,
                        title: r.get(5)?,
                        anchor: match r.get::<_, String>(6)?.as_str() {
                            "deadline" => ReminderAnchor::Deadline,
                            "scheduled" => ReminderAnchor::Scheduled,
                            _ => ReminderAnchor::Start,
                        },
                        all_day: r.get(7)?,
                    },
                    r.get::<_, String>(8)?,
                ))
            })
            .optional()?;
        row.map(|(id, alarm, data)| {
            Ok(Job {
                id,
                alarm,
                sub: serde_json::from_str(&data)?,
            })
        })
        .transpose()
    }

    pub fn record(&self, j: &Job, ok: bool, retry: i64) -> Result<()> {
        // Sync or unsubscribe may have removed this job while the push was in flight.
        self.0.execute(
            "INSERT INTO attempts
             SELECT a.id, d.endpoint, ?, ? FROM alarms a, devices d
             WHERE a.id = ? AND d.endpoint = ?
             ON CONFLICT(alarm, endpoint) DO UPDATE SET done = excluded.done, retry = excluded.retry",
            params![ok, retry, j.id, j.sub.endpoint],
        )?;
        Ok(())
    }
}
