//! Durable Web Push subscriptions and reminder delivery state.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Mutex, MutexGuard},
};

use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::{Connection, params};

#[cfg(feature = "builtin-push")]
use crate::push::{BrowserSubscription, SubscriptionKeys};

const SCHEMA_VERSION: i64 = 1;

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("cannot create the push state directory {path}: {source}")]
    Directory {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot create the push state file {path}: {source}")]
    File {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot open or initialize the push state database {path}: {source}")]
    Open {
        path: String,
        #[source]
        source: rusqlite::Error,
    },
    #[error("push state schema version {found} is newer than supported version {supported}")]
    UnsupportedSchema { found: i64, supported: i64 },
    #[error("push state database operation failed: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("push state lock is poisoned")]
    Poisoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderOutcome {
    Attempted,
    Expired,
}

impl ReminderOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Attempted => "attempted",
            Self::Expired => "expired",
        }
    }
}

pub struct StateStore {
    connection: Mutex<Connection>,
}

/// A claimed occurrence of a series.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Claim {
    /// What the meeting made for it held when the generator last wrote it;
    /// none for a claim recorded before fingerprints were kept, or by hand.
    pub fingerprint: Option<String>,
    pub claimed_at: DateTime<Utc>,
    /// A digest of the meeting's body right after it was made; none when it
    /// was not read.
    pub body: Option<String>,
}

impl StateStore {
    pub fn open(path: &Path) -> Result<Self, StateError> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|source| StateError::Directory {
                path: parent.display().to_string(),
                source,
            })?;
        }

        create_private_file(path)?;
        let connection = Connection::open(path).map_err(|source| StateError::Open {
            path: path.display().to_string(),
            source,
        })?;
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|source| StateError::Open {
                path: path.display().to_string(),
                source,
            })?;
        if version > SCHEMA_VERSION {
            return Err(StateError::UnsupportedSchema {
                found: version,
                supported: SCHEMA_VERSION,
            });
        }
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS subscriptions (
                    endpoint TEXT PRIMARY KEY NOT NULL,
                    p256dh TEXT NOT NULL,
                    auth TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS handled_reminders (
                    object_id TEXT NOT NULL,
                    trigger_at_ms INTEGER NOT NULL,
                    handled_at_ms INTEGER NOT NULL,
                    outcome TEXT NOT NULL CHECK (outcome IN ('attempted', 'expired')),
                    PRIMARY KEY (object_id, trigger_at_ms)
                );
                -- Added without bumping user_version: older binaries check the
                -- version and ignore unknown tables, so a rollback still opens
                -- this file.
                CREATE TABLE IF NOT EXISTS generated_instances (
                    series_id TEXT NOT NULL,
                    occurrence_day TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (series_id, occurrence_day)
                );
                -- Opaque client documents, stored byte for byte: a calendar
                -- app's own settings have no place in Anytype. Added without
                -- bumping user_version, like generated_instances.
                CREATE TABLE IF NOT EXISTS client_documents (
                    collection TEXT NOT NULL,
                    name TEXT NOT NULL,
                    body TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (collection, name)
                );
                PRAGMA user_version = 1;",
            )
            .map_err(|source| StateError::Open {
                path: path.display().to_string(),
                source,
            })?;

        // Whose subscription it is, when a person of the space made it. Added
        // as a column without bumping user_version: an older binary names the
        // columns it reads, so a rollback still opens this file.
        let has_person = connection
            .prepare("SELECT 1 FROM pragma_table_info('subscriptions') WHERE name = 'person'")
            .and_then(|mut statement| statement.exists([]))
            .map_err(|source| StateError::Open {
                path: path.display().to_string(),
                source,
            })?;
        if !has_person {
            connection
                .execute_batch("ALTER TABLE subscriptions ADD COLUMN person TEXT")
                .map_err(|source| StateError::Open {
                    path: path.display().to_string(),
                    source,
                })?;
        }

        // The calendars whose reminders this subscription turned off, as a
        // JSON array of collection names. Added like `person`.
        let has_muted = connection
            .prepare("SELECT 1 FROM pragma_table_info('subscriptions') WHERE name = 'muted'")
            .and_then(|mut statement| statement.exists([]))
            .map_err(|source| StateError::Open {
                path: path.display().to_string(),
                source,
            })?;
        if !has_muted {
            connection
                .execute_batch("ALTER TABLE subscriptions ADD COLUMN muted TEXT")
                .map_err(|source| StateError::Open {
                    path: path.display().to_string(),
                    source,
                })?;
        }

        // What a generated meeting held when the generator last wrote it; a
        // meeting that still holds it was changed by nobody. Added like
        // `person`.
        let has_fingerprint = connection
            .prepare(
                "SELECT 1 FROM pragma_table_info('generated_instances') WHERE name = 'fingerprint'",
            )
            .and_then(|mut statement| statement.exists([]))
            .map_err(|source| StateError::Open {
                path: path.display().to_string(),
                source,
            })?;
        if !has_fingerprint {
            connection
                .execute_batch("ALTER TABLE generated_instances ADD COLUMN fingerprint TEXT")
                .map_err(|source| StateError::Open {
                    path: path.display().to_string(),
                    source,
                })?;
        }
        // A digest of the meeting's body as made, to tell whether somebody
        // wrote in it since. Added like `fingerprint`.
        let has_body = connection
            .prepare("SELECT 1 FROM pragma_table_info('generated_instances') WHERE name = 'body'")
            .and_then(|mut statement| statement.exists([]))
            .map_err(|source| StateError::Open {
                path: path.display().to_string(),
                source,
            })?;
        if !has_body {
            connection
                .execute_batch("ALTER TABLE generated_instances ADD COLUMN body TEXT")
                .map_err(|source| StateError::Open {
                    path: path.display().to_string(),
                    source,
                })?;
        }

        Ok(Self {
            connection: Mutex::new(connection),
        })
    }
}

#[cfg(feature = "builtin-push")]
impl StateStore {
    pub fn upsert_subscription(
        &self,
        subscription: &BrowserSubscription,
    ) -> Result<(), StateError> {
        self.upsert_subscription_of(subscription, None, &[])
    }

    /// `person` is who subscribed, when they signed in with an account of
    /// their own; such a subscription receives only that person's reminders.
    /// `muted` are the calendars it receives no reminders from.
    pub fn upsert_subscription_of(
        &self,
        subscription: &BrowserSubscription,
        person: Option<&str>,
        muted: &[String],
    ) -> Result<(), StateError> {
        let muted = (!muted.is_empty())
            .then(|| serde_json::to_string(muted).expect("a list of strings serializes"));
        self.connection()?.execute(
            "INSERT INTO subscriptions (endpoint, p256dh, auth, updated_at_ms, person, muted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(endpoint) DO UPDATE SET
                p256dh = excluded.p256dh,
                auth = excluded.auth,
                updated_at_ms = excluded.updated_at_ms,
                person = excluded.person,
                muted = excluded.muted",
            params![
                subscription.endpoint,
                subscription.keys.p256dh,
                subscription.keys.auth,
                Utc::now().timestamp_millis(),
                person,
                muted,
            ],
        )?;
        Ok(())
    }

    /// The subscriptions a reminder goes to. `assignees` are the people a
    /// task belongs to: everyone who subscribed as nobody in particular gets
    /// it, and the assignees'; `None` reaches everyone. `calendars` are the
    /// collections the reminder is served in, and a subscription that muted
    /// any of them does not get it.
    pub fn subscriptions_reaching(
        &self,
        assignees: Option<&[String]>,
        calendars: &[String],
    ) -> Result<Vec<BrowserSubscription>, StateError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT endpoint, p256dh, auth, person, muted FROM subscriptions ORDER BY endpoint",
        )?;
        let rows = statement.query_map([], |row| {
            let person: Option<String> = row.get(3)?;
            let muted: Option<String> = row.get(4)?;
            Ok((
                BrowserSubscription {
                    endpoint: row.get(0)?,
                    keys: SubscriptionKeys {
                        p256dh: row.get(1)?,
                        auth: row.get(2)?,
                    },
                },
                person,
                muted,
            ))
        })?;
        Ok(rows
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|(_, person, _)| match (assignees, person) {
                (Some(assignees), Some(person)) => assignees.contains(person),
                _ => true,
            })
            .filter(|(_, _, muted)| {
                // A list that does not parse mutes nothing: a reminder too
                // many is better than one lost.
                let muted: Vec<String> = muted
                    .as_deref()
                    .and_then(|muted| serde_json::from_str(muted).ok())
                    .unwrap_or_default();
                !calendars.iter().any(|calendar| muted.contains(calendar))
            })
            .map(|(subscription, _, _)| subscription)
            .collect())
    }

    pub fn subscriptions(&self) -> Result<Vec<BrowserSubscription>, StateError> {
        let connection = self.connection()?;
        let mut statement = connection
            .prepare("SELECT endpoint, p256dh, auth FROM subscriptions ORDER BY endpoint")?;
        let rows = statement.query_map([], |row| {
            Ok(BrowserSubscription {
                endpoint: row.get(0)?,
                keys: SubscriptionKeys {
                    p256dh: row.get(1)?,
                    auth: row.get(2)?,
                },
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StateError::from)
    }

    pub fn remove_subscription(&self, endpoint: &str) -> Result<bool, StateError> {
        let changed = self
            .connection()?
            .execute("DELETE FROM subscriptions WHERE endpoint = ?1", [endpoint])?;
        Ok(changed == 1)
    }

    pub fn subscription_count(&self) -> Result<usize, StateError> {
        let count: i64 =
            self.connection()?
                .query_row("SELECT COUNT(*) FROM subscriptions", [], |row| row.get(0))?;
        Ok(count as usize)
    }
}

impl StateStore {
    /// Atomically reserves one object/trigger pair. `false` means it was
    /// already handled by this or an earlier process.
    pub fn claim_reminder(
        &self,
        object_id: &str,
        trigger_at: DateTime<Utc>,
        outcome: ReminderOutcome,
    ) -> Result<bool, StateError> {
        let changed = self.connection()?.execute(
            "INSERT OR IGNORE INTO handled_reminders
             (object_id, trigger_at_ms, handled_at_ms, outcome)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                object_id,
                trigger_at.timestamp_millis(),
                Utc::now().timestamp_millis(),
                outcome.as_str(),
            ],
        )?;
        Ok(changed == 1)
    }

    /// Reserves the task for one occurrence of a series. `false` means it was
    /// created before — possibly deleted by hand since, which is respected.
    pub fn claim_instance(&self, series_id: &str, day: NaiveDate) -> Result<bool, StateError> {
        let changed = self.connection()?.execute(
            "INSERT OR IGNORE INTO generated_instances (series_id, occurrence_day, created_at_ms)
             VALUES (?1, ?2, ?3)",
            params![series_id, day.to_string(), Utc::now().timestamp_millis()],
        )?;
        Ok(changed == 1)
    }

    /// Whether an occurrence was claimed before, without claiming it.
    pub fn instance_claimed(&self, series_id: &str, day: NaiveDate) -> Result<bool, StateError> {
        let count: i64 = self.connection()?.query_row(
            "SELECT COUNT(*) FROM generated_instances WHERE series_id = ?1 AND occurrence_day = ?2",
            params![series_id, day.to_string()],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Undoes a claim whose task could not be created, so the next check retries.
    pub fn release_instance(&self, series_id: &str, day: NaiveDate) -> Result<(), StateError> {
        self.connection()?.execute(
            "DELETE FROM generated_instances WHERE series_id = ?1 AND occurrence_day = ?2",
            params![series_id, day.to_string()],
        )?;
        Ok(())
    }

    /// Every claimed occurrence, by series and day.
    pub fn claimed_instances(&self) -> Result<HashMap<(String, NaiveDate), Claim>, StateError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT series_id, occurrence_day, fingerprint, created_at_ms, body
             FROM generated_instances",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                Claim {
                    fingerprint: row.get(2)?,
                    claimed_at: DateTime::from_timestamp_millis(row.get(3)?).unwrap_or_default(),
                    body: row.get(4)?,
                },
            ))
        })?;
        let mut claims = HashMap::new();
        for row in rows {
            let (series_id, day, claim) = row?;
            if let Ok(day) = day.parse::<NaiveDate>() {
                claims.insert((series_id, day), claim);
            }
        }
        Ok(claims)
    }

    /// Records what the meeting of a claimed occurrence holds as written by
    /// the generator.
    pub fn record_instance(
        &self,
        series_id: &str,
        day: NaiveDate,
        fingerprint: &str,
    ) -> Result<(), StateError> {
        self.connection()?.execute(
            "UPDATE generated_instances SET fingerprint = ?3
             WHERE series_id = ?1 AND occurrence_day = ?2",
            params![series_id, day.to_string(), fingerprint],
        )?;
        Ok(())
    }

    /// Records a digest of the body of the meeting of a claimed occurrence.
    pub fn record_body(
        &self,
        series_id: &str,
        day: NaiveDate,
        body: &str,
    ) -> Result<(), StateError> {
        self.connection()?.execute(
            "UPDATE generated_instances SET body = ?3
             WHERE series_id = ?1 AND occurrence_day = ?2",
            params![series_id, day.to_string(), body],
        )?;
        Ok(())
    }

    /// Every document of a collection, oldest name first.
    pub fn documents(&self, collection: &str) -> Result<Vec<(String, String)>, StateError> {
        self.documents_with_prefix(collection, "")
    }

    /// Read a calendar's property values from a single SQLite snapshot.
    pub(crate) fn documents_with_prefix(
        &self,
        collection: &str,
        prefix: &str,
    ) -> Result<Vec<(String, String)>, StateError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare_cached(
            "SELECT name, body FROM client_documents WHERE collection = ?1
             AND substr(name, 1, length(?2)) = ?2 ORDER BY name",
        )?;
        let rows = statement.query_map(params![collection, prefix], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn document(&self, collection: &str, name: &str) -> Result<Option<String>, StateError> {
        let connection = self.connection()?;
        let mut statement = connection
            .prepare("SELECT body FROM client_documents WHERE collection = ?1 AND name = ?2")?;
        let mut rows = statement.query_map(params![collection, name], |row| row.get(0))?;
        rows.next().transpose().map_err(StateError::from)
    }

    pub fn put_document(&self, collection: &str, name: &str, body: &str) -> Result<(), StateError> {
        self.patch_documents(collection, [(name, Some(body))])
    }

    /// Apply ordered WebDAV set/remove instructions as one SQLite transaction.
    pub(crate) fn patch_documents<'a>(
        &self,
        collection: &str,
        changes: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    ) -> Result<(), StateError> {
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        for (name, value) in changes {
            if let Some(body) = value {
                tx.execute(
                    "INSERT INTO client_documents (collection, name, body, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (collection, name) DO UPDATE
                     SET body = excluded.body, updated_at_ms = excluded.updated_at_ms",
                    params![collection, name, body, Utc::now().timestamp_millis()],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM client_documents WHERE collection = ?1 AND name = ?2",
                    params![collection, name],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// `true` when a document was there to remove.
    pub fn delete_document(&self, collection: &str, name: &str) -> Result<bool, StateError> {
        let removed = self.connection()?.execute(
            "DELETE FROM client_documents WHERE collection = ?1 AND name = ?2",
            params![collection, name],
        )?;
        Ok(removed == 1)
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>, StateError> {
        self.connection.lock().map_err(|_| StateError::Poisoned)
    }
}

fn create_private_file(path: &Path) -> Result<(), StateError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(|source| StateError::File {
        path: path.display().to_string(),
        source,
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |source| StateError::File {
                path: path.display().to_string(),
                source,
            },
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ReminderOutcome, StateStore};
    use chrono::{TimeZone, Utc};

    #[cfg(feature = "builtin-push")]
    use crate::push::{BrowserSubscription, SubscriptionKeys};

    #[cfg(feature = "builtin-push")]
    fn subscription(p256dh: &str, auth: &str) -> BrowserSubscription {
        BrowserSubscription {
            endpoint: "https://push.example/subscription".into(),
            keys: SubscriptionKeys {
                p256dh: p256dh.into(),
                auth: auth.into(),
            },
        }
    }

    #[test]
    fn an_instance_is_claimed_once_and_can_be_released() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.sqlite3")).unwrap();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 9, 26).unwrap();
        assert!(!store.instance_claimed("guitar", day).unwrap());
        assert!(store.claim_instance("guitar", day).unwrap());
        assert!(store.instance_claimed("guitar", day).unwrap());
        assert!(!store.claim_instance("guitar", day).unwrap());
        assert!(store.claim_instance("rent", day).unwrap());
        store.release_instance("guitar", day).unwrap();
        assert!(store.claim_instance("guitar", day).unwrap());
    }

    #[test]
    fn a_claim_keeps_the_fingerprint_of_its_meeting() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.sqlite3")).unwrap();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 10, 5).unwrap();
        store.claim_instance("daily", day).unwrap();
        let key = ("daily".to_string(), day);
        let fingerprint =
            |store: &StateStore| store.claimed_instances().unwrap()[&key].fingerprint.clone();
        assert_eq!(fingerprint(&store), None);
        store.record_instance("daily", day, "shape").unwrap();
        assert_eq!(fingerprint(&store).as_deref(), Some("shape"));
    }

    #[test]
    fn a_file_without_fingerprints_gains_the_column_and_keeps_its_claims() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE generated_instances (
                    series_id TEXT NOT NULL,
                    occurrence_day TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (series_id, occurrence_day)
                );
                INSERT INTO generated_instances VALUES ('daily', '2026-10-19', 0);
                PRAGMA user_version = 1;",
            )
            .unwrap();
        let store = StateStore::open(&path).unwrap();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 10, 19).unwrap();
        let key = ("daily".to_string(), day);
        assert_eq!(store.claimed_instances().unwrap()[&key].fingerprint, None);
        store.record_instance("daily", day, "shape").unwrap();
        store.record_body("daily", day, "body").unwrap();
        let claim = &store.claimed_instances().unwrap()[&key];
        assert_eq!(claim.fingerprint.as_deref(), Some("shape"));
        assert_eq!(claim.body.as_deref(), Some("body"));
    }

    #[cfg(feature = "builtin-push")]
    #[test]
    fn a_persons_subscription_is_reached_only_by_their_own_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.sqlite3")).unwrap();
        let at = |endpoint: &str| BrowserSubscription {
            endpoint: endpoint.into(),
            ..subscription("key", "auth")
        };
        store
            .upsert_subscription(&at("https://push/everything"))
            .unwrap();
        store
            .upsert_subscription_of(&at("https://push/alice"), Some("alice"), &[])
            .unwrap();
        store
            .upsert_subscription_of(&at("https://push/bob"), Some("bob"), &[])
            .unwrap();

        let reached = |assignees: &[&str]| -> Vec<String> {
            let assignees: Vec<String> = assignees.iter().map(|id| id.to_string()).collect();
            store
                .subscriptions_reaching(Some(&assignees), &[])
                .unwrap()
                .into_iter()
                .map(|s| s.endpoint)
                .collect()
        };
        assert_eq!(
            reached(&["alice"]),
            ["https://push/alice", "https://push/everything"]
        );
        assert_eq!(reached(&[]), ["https://push/everything"]);
        assert_eq!(store.subscriptions().unwrap().len(), 3);
    }

    #[cfg(feature = "builtin-push")]
    #[test]
    fn a_subscription_is_not_reached_from_a_calendar_it_muted() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.sqlite3")).unwrap();
        let at = |endpoint: &str| BrowserSubscription {
            endpoint: endpoint.into(),
            ..subscription("key", "auth")
        };
        store
            .upsert_subscription(&at("https://push/everything"))
            .unwrap();
        store
            .upsert_subscription_of(&at("https://push/quiet"), None, &["events".into()])
            .unwrap();

        let reached = |calendars: &[&str]| -> Vec<String> {
            let calendars: Vec<String> = calendars.iter().map(|c| c.to_string()).collect();
            store
                .subscriptions_reaching(None, &calendars)
                .unwrap()
                .into_iter()
                .map(|s| s.endpoint)
                .collect()
        };
        assert_eq!(reached(&["events"]), ["https://push/everything"]);
        assert_eq!(
            reached(&["tasks", "tasks-unassigned"]),
            ["https://push/everything", "https://push/quiet"]
        );

        // Subscribing again replaces the list.
        store
            .upsert_subscription_of(&at("https://push/quiet"), None, &[])
            .unwrap();
        assert_eq!(
            reached(&["events"]),
            ["https://push/everything", "https://push/quiet"]
        );
    }

    /// A file written before subscriptions knew who made them.
    #[cfg(feature = "builtin-push")]
    #[test]
    fn an_older_file_gains_the_person_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE subscriptions (
                    endpoint TEXT PRIMARY KEY NOT NULL,
                    p256dh TEXT NOT NULL,
                    auth TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                INSERT INTO subscriptions VALUES ('https://push/old', 'k', 'a', 0);",
            )
            .unwrap();
        for _ in 0..2 {
            let store = StateStore::open(&path).unwrap();
            assert_eq!(store.subscriptions_reaching(None, &[]).unwrap().len(), 1);
        }
    }

    #[cfg(feature = "builtin-push")]
    #[test]
    fn subscriptions_survive_reopen_and_upsert_by_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        StateStore::open(&path)
            .unwrap()
            .upsert_subscription(&subscription("old", "a"))
            .unwrap();
        StateStore::open(&path)
            .unwrap()
            .upsert_subscription(&subscription("new", "b"))
            .unwrap();

        let stored = StateStore::open(&path).unwrap().subscriptions().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].endpoint, "https://push.example/subscription");
        assert_eq!(stored[0].keys.p256dh, "new");
        assert_eq!(stored[0].keys.auth, "b");
    }

    #[cfg(feature = "builtin-push")]
    #[test]
    fn removing_a_subscription_is_durable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let store = StateStore::open(&path).unwrap();
        store
            .upsert_subscription(&subscription("key", "auth"))
            .unwrap();
        assert!(
            store
                .remove_subscription("https://push.example/subscription")
                .unwrap()
        );
        drop(store);

        assert!(
            StateStore::open(&path)
                .unwrap()
                .subscriptions()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn reminder_claim_survives_reopen_and_changed_trigger_is_new() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let at = Utc.with_ymd_and_hms(2026, 8, 30, 5, 0, 0).unwrap();
        assert!(
            StateStore::open(&path)
                .unwrap()
                .claim_reminder("task", at, ReminderOutcome::Attempted)
                .unwrap()
        );

        let reopened = StateStore::open(&path).unwrap();
        assert!(
            !reopened
                .claim_reminder("task", at, ReminderOutcome::Attempted)
                .unwrap()
        );
        assert!(
            reopened
                .claim_reminder(
                    "task",
                    at + chrono::Duration::hours(1),
                    ReminderOutcome::Attempted,
                )
                .unwrap()
        );
    }

    #[test]
    fn a_newer_schema_is_rejected_instead_of_downgraded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch("PRAGMA user_version = 2;")
            .unwrap();
        drop(connection);

        let err = match StateStore::open(&path) {
            Ok(_) => panic!("newer schema must be rejected"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                super::StateError::UnsupportedSchema {
                    found: 2,
                    supported: 1
                }
            ),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/state.sqlite3");
        StateStore::open(&path).unwrap();

        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
