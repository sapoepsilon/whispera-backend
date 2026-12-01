//! Persistence for the Whispera server.
//!
//! One [`Store`] wraps an `sqlx` pool over SQLite (default feature `sqlite`) or
//! Postgres (feature `postgres`), selected at runtime from the database URL.
//! Tables: `accounts`, `devices`, `mailbox`, `unreachable_alerts`,
//! `stt_usage` and `recordings`
//! (see `migrations/`).
//!
//! The mailbox holds opaque sealed blobs only; this crate never looks inside.
//! Every query uses `$N` placeholders, which both backends accept.

use sqlx::any::{AnyPoolOptions, AnyRow};
use sqlx::{AnyPool, Row};

/// Store errors. Messages never contain row contents.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("unsupported database url (expected sqlite: or postgres:)")]
    UnsupportedUrl,
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// Which SQL backend a [`Store`] talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
}

impl Backend {
    /// Pick the backend from a database URL.
    pub fn from_url(url: &str) -> Result<Self> {
        if url.starts_with("sqlite:") {
            Ok(Backend::Sqlite)
        } else if url.starts_with("postgres:") || url.starts_with("postgresql:") {
            Ok(Backend::Postgres)
        } else {
            Err(StoreError::UnsupportedUrl)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub issuer: String,
    pub subject: String,
    pub created_at: i64,
}

/// A device row. Public keys are X9.63 standard base64 strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub platform: String,
    pub link_pub: String,
    pub approve_pub: Option<String>,
    pub kem_pub: Option<String>,
    pub apns_token: Option<String>,
    pub apns_env: Option<String>,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    /// Special role (`"host"`), `None` for an ordinary device.
    pub role: Option<String>,
}

/// A stored recording (audio on disk, indexed here).
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    pub id: String,
    pub account_id: String,
    /// Device-generated id; unique per account when present.
    pub client_id: Option<String>,
    /// When the audio was recorded (unix milliseconds).
    pub created_at_ms: i64,
    /// When the server stored it (unix seconds; drives retention).
    pub stored_at: i64,
    pub duration_s: Option<f64>,
    pub bytes: i64,
    pub content_type: String,
    pub engine: String,
    pub model: Option<String>,
    pub language: Option<String>,
    pub text: Option<String>,
}

/// [`Device::role`] value of a host device.
pub const ROLE_HOST: &str = "host";

impl Device {
    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }

    /// True for a host device (role `"host"`).
    pub fn is_host(&self) -> bool {
        self.role.as_deref() == Some(ROLE_HOST)
    }
}

/// One stored relay message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxMessage {
    pub seq: i64,
    pub id: String,
    pub recipient_device: String,
    pub sender_device: String,
    pub ciphertext: Vec<u8>,
    pub created_at: i64,
    pub expires_at: i64,
}

/// A message to insert.
#[derive(Debug, Clone)]
pub struct NewMessage<'a> {
    pub recipient_device: &'a str,
    pub sender_device: &'a str,
    pub ciphertext: &'a [u8],
    pub created_at: i64,
    pub expires_at: i64,
}

/// Count and total ciphertext bytes of a device's live messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MailboxUsage {
    pub messages: i64,
    pub bytes: i64,
}

/// A macos device the "Mac unreachable" watcher looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedMac {
    pub id: String,
    pub account_id: String,
    pub last_seen_at: i64,
}

/// A device that opted in to "Mac unreachable" alerts and can be pushed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertSubscriber {
    pub id: String,
    pub mac_unreachable_minutes: i64,
    pub apns_token: String,
    pub apns_env: String,
}

static SQLITE_MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/sqlite");
static POSTGRES_MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/postgres");

const DEVICE_COLS: &str = "id, account_id, name, platform, link_pub, approve_pub, kem_pub, \
                           apns_token, apns_env, created_at, revoked_at, role";

fn device_from_row(r: &AnyRow) -> Result<Device> {
    Ok(Device {
        id: r.try_get("id")?,
        account_id: r.try_get("account_id")?,
        name: r.try_get("name")?,
        platform: r.try_get("platform")?,
        link_pub: r.try_get("link_pub")?,
        approve_pub: r.try_get("approve_pub")?,
        kem_pub: r.try_get("kem_pub")?,
        apns_token: r.try_get("apns_token")?,
        apns_env: r.try_get("apns_env")?,
        created_at: r.try_get("created_at")?,
        revoked_at: r.try_get("revoked_at")?,
        role: r.try_get("role")?,
    })
}

const RECORDING_COLS: &str = "id, account_id, client_id, created_at_ms, stored_at, duration_s, \
                              bytes, content_type, engine, model, language, text";

fn recording_from_row(r: &AnyRow) -> Result<Recording> {
    Ok(Recording {
        id: r.try_get("id")?,
        account_id: r.try_get("account_id")?,
        client_id: r.try_get("client_id")?,
        created_at_ms: r.try_get("created_at_ms")?,
        stored_at: r.try_get("stored_at")?,
        duration_s: r.try_get("duration_s")?,
        bytes: r.try_get("bytes")?,
        content_type: r.try_get("content_type")?,
        engine: r.try_get("engine")?,
        model: r.try_get("model")?,
        language: r.try_get("language")?,
        text: r.try_get("text")?,
    })
}

fn message_from_row(r: &AnyRow) -> Result<MailboxMessage> {
    Ok(MailboxMessage {
        seq: r.try_get("seq")?,
        id: r.try_get("id")?,
        recipient_device: r.try_get("recipient_device")?,
        sender_device: r.try_get("sender_device")?,
        ciphertext: r.try_get("ciphertext")?,
        created_at: r.try_get("created_at")?,
        expires_at: r.try_get("expires_at")?,
    })
}

/// Database handle. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Store {
    pool: AnyPool,
    backend: Backend,
}

impl Store {
    /// Connect and run migrations.
    ///
    /// SQLite URLs create the file if missing (`mode=rwc` is added unless a
    /// `mode` is given). `sqlite::memory:` is rejected by design: every pooled
    /// connection would see a different database.
    pub async fn connect(url: &str) -> Result<Self> {
        sqlx::any::install_default_drivers();
        let backend = Backend::from_url(url)?;
        let url = match backend {
            Backend::Sqlite if url.contains(":memory:") => return Err(StoreError::UnsupportedUrl),
            Backend::Sqlite if !url.contains("mode=") => {
                let sep = if url.contains('?') { '&' } else { '?' };
                format!("{url}{sep}mode=rwc")
            }
            _ => url.to_string(),
        };
        let max = match backend {
            Backend::Sqlite => 4,
            Backend::Postgres => 16,
        };
        let pool = AnyPoolOptions::new()
            .max_connections(max)
            .connect(&url)
            .await?;
        if backend == Backend::Sqlite {
            // WAL lets readers proceed while a writer holds the lock.
            sqlx::query("PRAGMA journal_mode = WAL")
                .execute(&pool)
                .await?;
        }
        match backend {
            Backend::Sqlite => SQLITE_MIGRATIONS.run(&pool).await?,
            Backend::Postgres => POSTGRES_MIGRATIONS.run(&pool).await?,
        }
        Ok(Self { pool, backend })
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    /// Cheap liveness check.
    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    // ---- accounts ----

    /// Find the account for `(issuer, subject)`, creating it on first sight.
    pub async fn upsert_account(&self, issuer: &str, subject: &str, now: i64) -> Result<Account> {
        let id = whispera_proto::sign::new_prefixed_id("acc");
        sqlx::query(
            "INSERT INTO accounts (id, issuer, subject, created_at) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (issuer, subject) DO NOTHING",
        )
        .bind(&id)
        .bind(issuer)
        .bind(subject)
        .bind(now)
        .execute(&self.pool)
        .await?;
        let r = sqlx::query(
            "SELECT id, issuer, subject, created_at FROM accounts WHERE issuer = $1 AND subject = $2",
        )
        .bind(issuer)
        .bind(subject)
        .fetch_one(&self.pool)
        .await?;
        Ok(Account {
            id: r.try_get("id")?,
            issuer: r.try_get("issuer")?,
            subject: r.try_get("subject")?,
            created_at: r.try_get("created_at")?,
        })
    }

    /// The account with internal id `id`, if any.
    pub async fn get_account(&self, id: &str) -> Result<Option<Account>> {
        sqlx::query("SELECT id, issuer, subject, created_at FROM accounts WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| {
                Ok(Account {
                    id: r.try_get("id")?,
                    issuer: r.try_get("issuer")?,
                    subject: r.try_get("subject")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .transpose()
    }

    // ---- hosted STT usage ----

    /// Audio seconds `account_id` has used on UTC day `day` (unix seconds / 86400).
    pub async fn stt_seconds_used(&self, account_id: &str, day: i64) -> Result<i64> {
        Ok(
            sqlx::query("SELECT seconds FROM stt_usage WHERE account_id = $1 AND day = $2")
                .bind(account_id)
                .bind(day)
                .fetch_optional(&self.pool)
                .await?
                .map(|r| r.try_get::<i64, _>("seconds"))
                .transpose()?
                .unwrap_or(0),
        )
    }

    /// Add `seconds` to `account_id`'s usage on `day`; returns the new total.
    pub async fn add_stt_seconds(&self, account_id: &str, day: i64, seconds: i64) -> Result<i64> {
        sqlx::query(
            "INSERT INTO stt_usage (account_id, day, seconds) VALUES ($1, $2, $3) \
             ON CONFLICT (account_id, day) DO UPDATE SET seconds = stt_usage.seconds + excluded.seconds",
        )
        .bind(account_id)
        .bind(day)
        .bind(seconds)
        .execute(&self.pool)
        .await?;
        self.stt_seconds_used(account_id, day).await
    }

    // ---- recordings ----

    /// Insert a recording. Returns false (and stores nothing) when the
    /// account already has a recording with the same `client_id`.
    pub async fn insert_recording(&self, r: &Recording) -> Result<bool> {
        Ok(sqlx::query(&format!(
            "INSERT INTO recordings ({RECORDING_COLS}) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) ON CONFLICT DO NOTHING"
        ))
        .bind(&r.id)
        .bind(&r.account_id)
        .bind(&r.client_id)
        .bind(r.created_at_ms)
        .bind(r.stored_at)
        .bind(r.duration_s)
        .bind(r.bytes)
        .bind(&r.content_type)
        .bind(&r.engine)
        .bind(&r.model)
        .bind(&r.language)
        .bind(&r.text)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0)
    }

    /// One of `account_id`'s recordings.
    pub async fn get_recording(&self, account_id: &str, id: &str) -> Result<Option<Recording>> {
        sqlx::query(&format!(
            "SELECT {RECORDING_COLS} FROM recordings WHERE account_id = $1 AND id = $2"
        ))
        .bind(account_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(recording_from_row)
        .transpose()
    }

    /// `account_id`'s recording with device-generated id `client_id`.
    pub async fn recording_by_client_id(
        &self,
        account_id: &str,
        client_id: &str,
    ) -> Result<Option<Recording>> {
        sqlx::query(&format!(
            "SELECT {RECORDING_COLS} FROM recordings WHERE account_id = $1 AND client_id = $2"
        ))
        .bind(account_id)
        .bind(client_id)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(recording_from_row)
        .transpose()
    }

    /// Newest first (`created_at_ms`, then `id`, descending), strictly after
    /// the `(created_at_ms, id)` cursor when given.
    pub async fn list_recordings(
        &self,
        account_id: &str,
        before: Option<(i64, &str)>,
        limit: i64,
    ) -> Result<Vec<Recording>> {
        let (ms, id) = before.unwrap_or((i64::MAX, ""));
        let q = format!(
            "SELECT {RECORDING_COLS} FROM recordings WHERE account_id = $1 {} \
             ORDER BY created_at_ms DESC, id DESC LIMIT $4",
            if before.is_some() {
                "AND (created_at_ms < $2 OR (created_at_ms = $2 AND id < $3))"
            } else {
                "AND $2 = $2 AND $3 = $3"
            }
        );
        sqlx::query(&q)
            .bind(account_id)
            .bind(ms)
            .bind(id)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(recording_from_row)
            .collect()
    }

    /// Replace a recording's transcript. Returns false if it does not exist.
    pub async fn update_recording_transcript(
        &self,
        account_id: &str,
        id: &str,
        text: Option<&str>,
        model: Option<&str>,
        language: Option<&str>,
        duration_s: Option<f64>,
    ) -> Result<bool> {
        Ok(sqlx::query(
            "UPDATE recordings SET text = $1, model = $2, language = $3, \
             duration_s = COALESCE($4, duration_s) WHERE account_id = $5 AND id = $6",
        )
        .bind(text)
        .bind(model)
        .bind(language)
        .bind(duration_s)
        .bind(account_id)
        .bind(id)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0)
    }

    /// Delete one recording row. Returns false if it did not exist.
    pub async fn delete_recording(&self, account_id: &str, id: &str) -> Result<bool> {
        Ok(
            sqlx::query("DELETE FROM recordings WHERE account_id = $1 AND id = $2")
                .bind(account_id)
                .bind(id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0,
        )
    }

    /// Total stored audio bytes of `account_id`.
    pub async fn recordings_bytes(&self, account_id: &str) -> Result<i64> {
        Ok(sqlx::query(
            "SELECT CAST(COALESCE(SUM(bytes), 0) AS BIGINT) AS total FROM recordings \
             WHERE account_id = $1",
        )
        .bind(account_id)
        .fetch_one(&self.pool)
        .await?
        .try_get("total")?)
    }

    /// Up to `limit` recordings stored before `stored_before` (unix seconds),
    /// as `(account_id, id)`.
    pub async fn expired_recordings(
        &self,
        stored_before: i64,
        limit: i64,
    ) -> Result<Vec<(String, String)>> {
        sqlx::query(
            "SELECT account_id, id FROM recordings WHERE stored_at < $1 ORDER BY stored_at, id LIMIT $2",
        )
        .bind(stored_before)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| Ok((r.try_get("account_id")?, r.try_get("id")?)))
        .collect()
    }

    // ---- devices ----

    pub async fn insert_device(&self, d: &Device) -> Result<()> {
        sqlx::query(
            "INSERT INTO devices (id, account_id, name, platform, link_pub, approve_pub, kem_pub, \
             apns_token, apns_env, created_at, revoked_at, role) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(&d.id)
        .bind(&d.account_id)
        .bind(&d.name)
        .bind(&d.platform)
        .bind(&d.link_pub)
        .bind(&d.approve_pub)
        .bind(&d.kem_pub)
        .bind(&d.apns_token)
        .bind(&d.apns_env)
        .bind(d.created_at)
        .bind(d.revoked_at)
        .bind(&d.role)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_device(&self, id: &str) -> Result<Option<Device>> {
        let q = format!("SELECT {DEVICE_COLS} FROM devices WHERE id = $1");
        sqlx::query(&q)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .as_ref()
            .map(device_from_row)
            .transpose()
    }

    /// All devices of an account (revoked ones included), oldest first.
    pub async fn list_devices(&self, account_id: &str) -> Result<Vec<Device>> {
        let q = format!(
            "SELECT {DEVICE_COLS} FROM devices WHERE account_id = $1 ORDER BY created_at, id"
        );
        sqlx::query(&q)
            .bind(account_id)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(device_from_row)
            .collect()
    }

    /// One page of all devices (revoked ones included) ordered by id, with
    /// ids greater than `after` (`None` = from the start).
    pub async fn devices_page(&self, after: Option<&str>, limit: i64) -> Result<Vec<Device>> {
        let q = format!("SELECT {DEVICE_COLS} FROM devices WHERE id > $1 ORDER BY id LIMIT $2");
        sqlx::query(&q)
            .bind(after.unwrap_or(""))
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(device_from_row)
            .collect()
    }

    pub async fn count_active_devices(&self, account_id: &str) -> Result<i64> {
        let r = sqlx::query(
            "SELECT COUNT(*) AS n FROM devices WHERE account_id = $1 AND revoked_at IS NULL",
        )
        .bind(account_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(r.try_get("n")?)
    }

    /// Revoke a device of `account_id`. Clears its push token and drops its
    /// pending mail. Returns false if no such active device exists.
    pub async fn revoke_device(&self, account_id: &str, device_id: &str, now: i64) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let n = sqlx::query(
            "UPDATE devices SET revoked_at = $1, apns_token = NULL, apns_env = NULL \
             WHERE id = $2 AND account_id = $3 AND revoked_at IS NULL",
        )
        .bind(now)
        .bind(device_id)
        .bind(account_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n > 0 {
            sqlx::query("DELETE FROM mailbox WHERE recipient_device = $1 OR sender_device = $1")
                .bind(device_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "DELETE FROM unreachable_alerts WHERE mac_device = $1 OR phone_device = $1",
            )
            .bind(device_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(n > 0)
    }

    /// Set (`Some((token, env))`) or clear (`None`) an active device's APNs
    /// registration. Returns false if the device is unknown or revoked.
    pub async fn set_apns(&self, device_id: &str, apns: Option<(&str, &str)>) -> Result<bool> {
        let (token, env) = match apns {
            Some((t, e)) => (Some(t), Some(e)),
            None => (None, None),
        };
        Ok(sqlx::query(
            "UPDATE devices SET apns_token = $1, apns_env = $2 \
             WHERE id = $3 AND revoked_at IS NULL",
        )
        .bind(token)
        .bind(env)
        .bind(device_id)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0)
    }

    /// Forget a device's APNs token (after APNs says it is unregistered).
    /// Only clears it if it still equals `token`.
    pub async fn clear_apns_token(&self, device_id: &str, token: &str) -> Result<()> {
        sqlx::query(
            "UPDATE devices SET apns_token = NULL, apns_env = NULL WHERE id = $1 AND apns_token = $2",
        )
        .bind(device_id)
        .bind(token)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ---- "Mac unreachable" alerts ----

    /// Set an active device's alert threshold in minutes (0 = off). Returns
    /// false if the device is unknown or revoked.
    pub async fn set_mac_unreachable_minutes(&self, device_id: &str, minutes: i64) -> Result<bool> {
        let n = sqlx::query(
            "UPDATE devices SET mac_unreachable_minutes = $1 WHERE id = $2 AND revoked_at IS NULL",
        )
        .bind(minutes)
        .bind(device_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if n > 0 && minutes == 0 {
            sqlx::query("DELETE FROM unreachable_alerts WHERE phone_device = $1")
                .bind(device_id)
                .execute(&self.pool)
                .await?;
        }
        Ok(n > 0)
    }

    /// A device's alert threshold in minutes, `None` if the device is unknown.
    pub async fn mac_unreachable_minutes(&self, device_id: &str) -> Result<Option<i64>> {
        sqlx::query("SELECT mac_unreachable_minutes FROM devices WHERE id = $1")
            .bind(device_id)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| r.try_get("mac_unreachable_minutes").map_err(Into::into))
            .transpose()
    }

    /// Record that a device was seen at `at` (never moves the time backwards).
    pub async fn touch_last_seen(&self, device_id: &str, at: i64) -> Result<()> {
        sqlx::query(
            "UPDATE devices SET last_seen_at = $1 \
             WHERE id = $2 AND (last_seen_at IS NULL OR last_seen_at < $1)",
        )
        .bind(at)
        .bind(device_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// When a device was last seen, if ever.
    pub async fn last_seen(&self, device_id: &str) -> Result<Option<i64>> {
        Ok(
            sqlx::query("SELECT last_seen_at FROM devices WHERE id = $1")
                .bind(device_id)
                .fetch_optional(&self.pool)
                .await?
                .map(|r| r.try_get::<Option<i64>, _>("last_seen_at"))
                .transpose()?
                .flatten(),
        )
    }

    /// Active macos devices that have been seen at least once and either have
    /// an opted-in device in their account or an outstanding alert.
    pub async fn watched_macs(&self) -> Result<Vec<WatchedMac>> {
        sqlx::query(
            "SELECT m.id, m.account_id, m.last_seen_at FROM devices m \
             WHERE m.platform = 'macos' AND m.revoked_at IS NULL AND m.last_seen_at IS NOT NULL \
             AND (EXISTS (SELECT 1 FROM devices p WHERE p.account_id = m.account_id \
                          AND p.id <> m.id AND p.revoked_at IS NULL \
                          AND p.mac_unreachable_minutes > 0) \
                  OR EXISTS (SELECT 1 FROM unreachable_alerts a WHERE a.mac_device = m.id)) \
             ORDER BY m.id",
        )
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| {
            Ok(WatchedMac {
                id: r.try_get("id")?,
                account_id: r.try_get("account_id")?,
                last_seen_at: r.try_get("last_seen_at")?,
            })
        })
        .collect()
    }

    /// Active devices of `account_id` (other than `except`) that opted in and
    /// have an APNs token.
    pub async fn alert_subscribers(
        &self,
        account_id: &str,
        except: &str,
    ) -> Result<Vec<AlertSubscriber>> {
        sqlx::query(
            "SELECT id, mac_unreachable_minutes, apns_token, apns_env FROM devices \
             WHERE account_id = $1 AND id <> $2 AND revoked_at IS NULL \
             AND mac_unreachable_minutes > 0 AND apns_token IS NOT NULL AND apns_env IS NOT NULL \
             ORDER BY created_at, id",
        )
        .bind(account_id)
        .bind(except)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| {
            Ok(AlertSubscriber {
                id: r.try_get("id")?,
                mac_unreachable_minutes: r.try_get("mac_unreachable_minutes")?,
                apns_token: r.try_get("apns_token")?,
                apns_env: r.try_get("apns_env")?,
            })
        })
        .collect()
    }

    /// Outstanding outage alerts for a Mac: `(phone device id, sent_at)`.
    pub async fn unreachable_alerts(&self, mac_device: &str) -> Result<Vec<(String, i64)>> {
        sqlx::query(
            "SELECT phone_device, sent_at FROM unreachable_alerts WHERE mac_device = $1 \
             ORDER BY phone_device",
        )
        .bind(mac_device)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| Ok((r.try_get("phone_device")?, r.try_get("sent_at")?)))
        .collect()
    }

    /// Remember that `phone` was alerted about `mac` at `at`. Returns false if
    /// an alert for this pair was already outstanding.
    pub async fn insert_unreachable_alert(&self, mac: &str, phone: &str, at: i64) -> Result<bool> {
        Ok(sqlx::query(
            "INSERT INTO unreachable_alerts (mac_device, phone_device, sent_at) \
             VALUES ($1, $2, $3) ON CONFLICT (mac_device, phone_device) DO NOTHING",
        )
        .bind(mac)
        .bind(phone)
        .bind(at)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0)
    }

    /// Forget the outage alert for `(mac, phone)`.
    pub async fn delete_unreachable_alert(&self, mac: &str, phone: &str) -> Result<()> {
        sqlx::query("DELETE FROM unreachable_alerts WHERE mac_device = $1 AND phone_device = $2")
            .bind(mac)
            .bind(phone)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ---- mailbox ----

    /// Store a message; returns `(id, seq)`.
    pub async fn mailbox_insert(&self, m: &NewMessage<'_>) -> Result<(String, i64)> {
        let id = whispera_proto::sign::new_prefixed_id("msg");
        let r = sqlx::query(
            "INSERT INTO mailbox (id, recipient_device, sender_device, ciphertext, created_at, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING seq",
        )
        .bind(&id)
        .bind(m.recipient_device)
        .bind(m.sender_device)
        .bind(m.ciphertext)
        .bind(m.created_at)
        .bind(m.expires_at)
        .fetch_one(&self.pool)
        .await?;
        Ok((id, r.try_get("seq")?))
    }

    /// Live (unexpired) message count and bytes queued for a device.
    pub async fn mailbox_usage(&self, recipient: &str, now: i64) -> Result<MailboxUsage> {
        let r = sqlx::query(
            "SELECT COUNT(*) AS n, CAST(COALESCE(SUM(LENGTH(ciphertext)), 0) AS BIGINT) AS b FROM mailbox \
             WHERE recipient_device = $1 AND expires_at > $2",
        )
        .bind(recipient)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(MailboxUsage {
            messages: r.try_get("n")?,
            bytes: r.try_get("b")?,
        })
    }

    /// Unexpired messages for `recipient` with `seq > after_seq`, oldest first.
    pub async fn mailbox_fetch(
        &self,
        recipient: &str,
        after_seq: i64,
        now: i64,
        limit: i64,
    ) -> Result<Vec<MailboxMessage>> {
        sqlx::query(
            "SELECT seq, id, recipient_device, sender_device, ciphertext, created_at, expires_at \
             FROM mailbox WHERE recipient_device = $1 AND seq > $2 AND expires_at > $3 \
             ORDER BY seq LIMIT $4",
        )
        .bind(recipient)
        .bind(after_seq)
        .bind(now)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(message_from_row)
        .collect()
    }

    /// Delete `recipient`'s messages with `seq <= up_to_seq`. Returns how many.
    pub async fn mailbox_ack(&self, recipient: &str, up_to_seq: i64) -> Result<u64> {
        Ok(
            sqlx::query("DELETE FROM mailbox WHERE recipient_device = $1 AND seq <= $2")
                .bind(recipient)
                .bind(up_to_seq)
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }

    /// Delete expired messages. Returns how many.
    pub async fn mailbox_purge_expired(&self, now: i64) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM mailbox WHERE expires_at <= $1")
            .bind(now)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }
}
