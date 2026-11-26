//! Postgres implementation.
//!
//! Runtime queries rather than `sqlx::query!`: the compile-time checked macros
//! need a live database at build time, which makes `cargo build` depend on a
//! running server. Not a trade worth making for a handful of queries.

use super::{Calendar, CalendarObject, ObjectMeta, Principal, Result};
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
}

impl Store {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn migrate(&self) -> Result<()> {
        let sql = include_str!("../../migrations/0001_init.sql");
        // Split on blank-line-separated statements is fragile; run the file as
        // one batch instead. Postgres accepts multiple statements per Execute
        // when they are not prepared.
        sqlx::raw_sql(sql).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn principal(&self, username: &str) -> Result<Option<Principal>> {
        let row = sqlx::query(
            "SELECT id, username, display_name, password_hash FROM principal WHERE username = $1",
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| Principal {
            id: r.get("id"),
            username: r.get("username"),
            display_name: r.get("display_name"),
            password_hash: r.get("password_hash"),
        }))
    }

    pub async fn create_principal(
        &self,
        username: &str,
        display_name: &str,
        password_hash: &str,
    ) -> Result<i64> {
        let row = sqlx::query(
            "INSERT INTO principal (username, display_name, password_hash)
             VALUES ($1, $2, $3)
             ON CONFLICT (username) DO UPDATE SET display_name = EXCLUDED.display_name
             RETURNING id",
        )
        .bind(username)
        .bind(display_name)
        .bind(password_hash)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.get("id"))
    }

    pub async fn calendars(&self, principal_id: i64) -> Result<Vec<Calendar>> {
        let rows = sqlx::query(
            "SELECT id, uri, display_name, description, color, order_hint, timezone, sync_seq
             FROM calendar WHERE principal_id = $1 ORDER BY order_hint, uri",
        )
        .bind(principal_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(row_to_calendar).collect())
    }

    pub async fn calendar(&self, principal_id: i64, uri: &str) -> Result<Option<Calendar>> {
        let row = sqlx::query(
            "SELECT id, uri, display_name, description, color, order_hint, timezone, sync_seq
             FROM calendar WHERE principal_id = $1 AND uri = $2",
        )
        .bind(principal_id)
        .bind(uri)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(row_to_calendar))
    }

    pub async fn create_calendar(
        &self,
        principal_id: i64,
        uri: &str,
        display_name: &str,
        color: Option<&str>,
    ) -> Result<i64> {
        let row = sqlx::query(
            "INSERT INTO calendar (principal_id, uri, display_name, color)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (principal_id, uri)
               DO UPDATE SET display_name = EXCLUDED.display_name, color = EXCLUDED.color
             RETURNING id",
        )
        .bind(principal_id)
        .bind(uri)
        .bind(display_name)
        .bind(color)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.get("id"))
    }

    /// Listing for PROPFIND Depth:1. No bodies -- see `ObjectMeta`.
    pub async fn object_metas(&self, calendar_id: i64) -> Result<Vec<ObjectMeta>> {
        let rows = sqlx::query(
            "SELECT uri, etag, size, modified_at FROM calendar_object
             WHERE calendar_id = $1 ORDER BY uri",
        )
        .bind(calendar_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| ObjectMeta {
                uri: r.get("uri"),
                etag: r.get("etag"),
                size: r.get("size"),
                modified_at: r.get("modified_at"),
            })
            .collect())
    }

    pub async fn object(&self, calendar_id: i64, uri: &str) -> Result<Option<CalendarObject>> {
        let row = sqlx::query(
            "SELECT uri, uid, ics, etag, size, component, first_start, last_end, modified_at
             FROM calendar_object WHERE calendar_id = $1 AND uri = $2",
        )
        .bind(calendar_id)
        .bind(uri)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(row_to_object))
    }

    /// Multiget asks for a specific set of hrefs. One query, not one per href:
    /// a client syncing a month asks for hundreds at a time.
    pub async fn objects_by_uri(
        &self,
        calendar_id: i64,
        uris: &[String],
    ) -> Result<Vec<CalendarObject>> {
        if uris.is_empty() {
            return Ok(vec![]);
        }
        let rows = sqlx::query(
            "SELECT uri, uid, ics, etag, size, component, first_start, last_end, modified_at
             FROM calendar_object WHERE calendar_id = $1 AND uri = ANY($2) ORDER BY uri",
        )
        .bind(calendar_id)
        .bind(uris)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(row_to_object).collect())
    }

    /// Writes the object and appends to the change log in one transaction, so
    /// an object can never exist without the sync-collection entry that tells
    /// clients about it.
    pub async fn put_object(
        &self,
        calendar_id: i64,
        uri: &str,
        uid: &str,
        ics: &str,
        first_start: Option<DateTime<Utc>>,
        last_end: Option<DateTime<Utc>>,
    ) -> Result<String> {
        let etag = etag_for(ics);
        let mut tx = self.pool.begin().await?;

        let seq: i64 =
            sqlx::query("UPDATE calendar SET sync_seq = sync_seq + 1 WHERE id = $1 RETURNING sync_seq")
                .bind(calendar_id)
                .fetch_one(&mut *tx)
                .await?
                .get("sync_seq");

        let existed: bool = sqlx::query(
            "SELECT EXISTS (SELECT 1 FROM calendar_object WHERE calendar_id = $1 AND uri = $2)",
        )
        .bind(calendar_id)
        .bind(uri)
        .fetch_one(&mut *tx)
        .await?
        .get(0);

        sqlx::query(
            "INSERT INTO calendar_object
               (calendar_id, uri, uid, ics, etag, size, first_start, last_end, modified_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8, now())
             ON CONFLICT (calendar_id, uri) DO UPDATE SET
               uid = EXCLUDED.uid, ics = EXCLUDED.ics, etag = EXCLUDED.etag,
               size = EXCLUDED.size, first_start = EXCLUDED.first_start,
               last_end = EXCLUDED.last_end, modified_at = now()",
        )
        .bind(calendar_id)
        .bind(uri)
        .bind(uid)
        .bind(ics)
        .bind(&etag)
        .bind(ics.len() as i32)
        .bind(first_start)
        .bind(last_end)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO calendar_change (calendar_id, sync_seq, uri, operation)
             VALUES ($1,$2,$3,$4)",
        )
        .bind(calendar_id)
        .bind(seq)
        .bind(uri)
        .bind(if existed { 2i16 } else { 1i16 })
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(etag)
    }

    pub async fn delete_object(&self, calendar_id: i64, uri: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let removed = sqlx::query("DELETE FROM calendar_object WHERE calendar_id = $1 AND uri = $2")
            .bind(calendar_id)
            .bind(uri)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if removed == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        let seq: i64 =
            sqlx::query("UPDATE calendar SET sync_seq = sync_seq + 1 WHERE id = $1 RETURNING sync_seq")
                .bind(calendar_id)
                .fetch_one(&mut *tx)
                .await?
                .get("sync_seq");
        // The row in calendar_object is gone; this is the only remaining
        // record that it ever existed, and the only way sync-collection can
        // report the deletion.
        sqlx::query(
            "INSERT INTO calendar_change (calendar_id, sync_seq, uri, operation) VALUES ($1,$2,$3,3)",
        )
        .bind(calendar_id)
        .bind(seq)
        .bind(uri)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

fn row_to_calendar(r: sqlx::postgres::PgRow) -> Calendar {
    Calendar {
        id: r.get("id"),
        uri: r.get("uri"),
        display_name: r.get("display_name"),
        description: r.get("description"),
        color: r.get("color"),
        order_hint: r.get("order_hint"),
        timezone: r.get("timezone"),
        sync_seq: r.get("sync_seq"),
    }
}

fn row_to_object(r: sqlx::postgres::PgRow) -> CalendarObject {
    CalendarObject {
        uri: r.get("uri"),
        uid: r.get("uid"),
        ics: r.get("ics"),
        etag: r.get("etag"),
        size: r.get("size"),
        component: r.get("component"),
        first_start: r.get("first_start"),
        last_end: r.get("last_end"),
        modified_at: r.get("modified_at"),
    }
}

/// Content-derived, so an identical re-PUT does not invent a new version and
/// make every client re-download an object that did not change.
pub fn etag_for(ics: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(ics.as_bytes());
    format!("\"{}\"", &format!("{digest:x}")[..32])
}
