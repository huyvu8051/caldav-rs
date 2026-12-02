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

/// Arbitrary but fixed: an advisory lock is only ever compared for equality,
/// and a value nobody else in this database would pick keeps it from colliding
/// with another application sharing the cluster.
const MIGRATION_LOCK: i64 = 0x4341_4C44_4156_0001;

impl Store {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Cheapest possible round trip, for the readiness probe. Acquiring the
    /// connection is the part that matters; the query is incidental.
    pub async fn ping(&self) -> Result<()> {
        let _t = crate::metrics::DbTimer::new("ping");
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn migrate(&self) -> Result<()> {
        // Every file, in order, on every startup. There is no migration
        // table and no version row: each file has to be safe to replay, which
        // 0001 gets from `CREATE TABLE IF NOT EXISTS` and 0002 has to get
        // from an explicit guard, since `ALTER TABLE ... RENAME` would fail
        // on the second boot.
        //
        // Adding a file here is easy to forget -- 0002 was written, compiled
        // and committed to the directory while this line still named only
        // 0001, so the rename never ran and the first test to insert a
        // principal failed with `column "password" does not exist`. 0003 is
        // in the list below for the same reason; a migration this directory
        // holds but this list omits does not exist.
        let sql = concat!(
            include_str!("../../migrations/0001_init.sql"),
            "\n",
            include_str!("../../migrations/0002_plaintext_password.sql"),
            "\n",
            include_str!("../../migrations/0003_retire_carried_over_hashes.sql"),
        );
        let mut tx = self.pool.begin().await?;
        // Both replicas run this at startup, and `CREATE TABLE IF NOT EXISTS`
        // does not make the loser wait -- Postgres resolves the race by
        // failing one of them on a duplicate pg_type entry. The lock is held
        // for the transaction and released when it ends, including on error.
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MIGRATION_LOCK)
            .execute(&mut *tx)
            .await?;
        // Splitting on blank lines is fragile; run the file as one batch.
        // Postgres accepts multiple statements per Execute when unprepared.
        sqlx::raw_sql(sql).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// How many objects and calendars a principal has.
    ///
    /// For the portal's plan limits. It has to live here because this is
    /// where the events are: the portal records which Notion database maps to
    /// which calendar, and `notion-bridge` moves rows between the two, but
    /// neither of them holds the objects to count. Asking the service that
    /// stores them is one query rather than a tally kept in step by hand.
    ///
    /// `None` when there is no such principal, so a caller can tell "nothing
    /// synced yet" from "no account", which are different answers to a
    /// question about somebody's plan.
    pub async fn usage(&self, username: &str) -> Result<Option<(i64, i64)>> {
        let _t = crate::metrics::DbTimer::new("usage");
        let row = sqlx::query(
            "SELECT
                 (SELECT count(*) FROM calendar WHERE principal_id = p.id) AS calendars,
                 (SELECT count(*) FROM calendar_object o
                   JOIN calendar c ON c.id = o.calendar_id
                  WHERE c.principal_id = p.id) AS objects
             FROM principal p WHERE p.username = $1",
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| (r.get("calendars"), r.get("objects"))))
    }

    pub async fn principal(&self, username: &str) -> Result<Option<Principal>> {
        let _t = crate::metrics::DbTimer::new("principal");
        let row = sqlx::query(
            "SELECT id, username, display_name, password FROM principal WHERE username = $1",
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| Principal {
            id: r.get("id"),
            username: r.get("username"),
            display_name: r.get("display_name"),
            password: r.get("password"),
        }))
    }

    pub async fn create_principal(
        &self,
        username: &str,
        display_name: &str,
        password: &str,
    ) -> Result<i64> {
        let _t = crate::metrics::DbTimer::new("create_principal");
        let row = sqlx::query(
            "INSERT INTO principal (username, display_name, password)
             VALUES ($1, $2, $3)
             ON CONFLICT (username) DO UPDATE SET display_name = EXCLUDED.display_name
             RETURNING id",
        )
        .bind(username)
        .bind(display_name)
        .bind(password)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.get("id"))
    }

    /// Create a principal, or report that the name was taken.
    ///
    /// Separate from `create_principal` because that one upserts the display
    /// name and leaves the password alone, which is right for the CLI and
    /// wrong for provisioning: a second call with a fresh password would
    /// return an id as though it had worked, and the caller would show a user
    /// a password that cannot log in. `DO NOTHING` plus `RETURNING` makes
    /// "already there" a value rather than a silence, and does it in one
    /// statement so two portal replicas racing cannot both think they won.
    pub async fn insert_principal(
        &self,
        username: &str,
        display_name: &str,
        password: &str,
    ) -> Result<Option<i64>> {
        let _t = crate::metrics::DbTimer::new("insert_principal");
        let row = sqlx::query(
            "INSERT INTO principal (username, display_name, password)
             VALUES ($1, $2, $3)
             ON CONFLICT (username) DO NOTHING
             RETURNING id",
        )
        .bind(username)
        .bind(display_name)
        .bind(password)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.get("id")))
    }

    /// Replace a principal's password. `false` when there is no such
    /// principal: the caller must tell "rotated" from "rotated nothing".
    pub async fn set_password(&self, username: &str, password: &str) -> Result<bool> {
        let _t = crate::metrics::DbTimer::new("set_password");
        let done = sqlx::query("UPDATE principal SET password = $2 WHERE username = $1")
            .bind(username)
            .bind(password)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn calendars(&self, principal_id: i64) -> Result<Vec<Calendar>> {
        let _t = crate::metrics::DbTimer::new("calendars");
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
        let _t = crate::metrics::DbTimer::new("calendar");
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
        let _t = crate::metrics::DbTimer::new("create_calendar");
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
        let _t = crate::metrics::DbTimer::new("object_metas");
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
        let _t = crate::metrics::DbTimer::new("object");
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
    /// The resource already holding this UID, if any other one does.
    ///
    /// CalDAV keys a calendar by UID as well as by URL: two resources with the
    /// same UID is the `no-uid-conflict` precondition, and a client that
    /// creates one gets two copies of the same event that it then cannot
    /// reconcile.
    pub async fn object_with_uid(
        &self,
        calendar_id: i64,
        uid: &str,
        excluding_uri: &str,
    ) -> Result<Option<String>> {
        let _t = crate::metrics::DbTimer::new("object_with_uid");
        let row = sqlx::query_scalar::<_, String>(
            "SELECT uri FROM calendar_object
             WHERE calendar_id = $1 AND uid = $2 AND uri <> $3 LIMIT 1",
        )
        .bind(calendar_id)
        .bind(uid)
        .bind(excluding_uri)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    pub async fn objects_by_uri(
        &self,
        calendar_id: i64,
        uris: &[String],
    ) -> Result<Vec<CalendarObject>> {
        let _t = crate::metrics::DbTimer::new("objects_by_uri");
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
    /// Bounds derived here, not passed in. As a parameter they were trusted
    /// whatever arrived: a caller passing the master component's dates rather
    /// than the object's full extent produced an authoritative-looking row
    /// saying a weekly meeting ends after its first occurrence, and queries
    /// skipped it from every later week.
    /// Writes only if the resource still carries `if_match`, deciding that
    /// inside the same transaction as the write.
    ///
    /// `Ok(None)` means the precondition failed and nothing was written.
    ///
    /// Checking the ETag in the handler and writing here would be two
    /// transactions: twenty clients holding the same tag all pass the check,
    /// all write, nineteen updates lost and every one told 204. Invisible to
    /// sequential tests -- it survived 227 of them.
    ///
    /// `SELECT … FOR UPDATE` makes check and write one decision: the row is
    /// held from read until commit, so the second writer sees the first
    /// one's result.
    pub async fn put_object_if_match(
        &self,
        calendar_id: i64,
        uri: &str,
        uid: &str,
        ics: &str,
        if_match: Option<&str>,
        if_none_match_star: bool,
    ) -> Result<Option<String>> {
        let _t = crate::metrics::DbTimer::new("put_object_if_match");
        let mut tx = self.pool.begin().await?;
        let current: Option<String> = sqlx::query_scalar(
            "SELECT etag FROM calendar_object
             WHERE calendar_id = $1 AND uri = $2 FOR UPDATE",
        )
        .bind(calendar_id)
        .bind(uri)
        .fetch_optional(&mut *tx)
        .await?;

        // Every refusal below ends the transaction EXPLICITLY, and none of them
        // may be turned back into a bare `return`.
        //
        // Dropping a `sqlx::Transaction` is documented as rolling back, but in
        // sqlx 0.8 the drop path only *queues* the ROLLBACK to be sent the next
        // time that connection is used. The connection goes back to the pool
        // still inside a transaction that holds `FOR UPDATE` on this row, and
        // the next request to pick it up blocks on the lock the previous one
        // never released. With a pool of four, four refused conditional writes
        // wedge the server.
        //
        // This is not theoretical and it is not only a production concern:
        // `if_match_prevents_the_lost_update` and
        // `if_none_match_star_refuses_to_overwrite` are the only two tests that
        // reach a refusal, and both hung indefinitely. With these three
        // rollbacks they pass in 1.4s.
        if if_none_match_star && current.is_some() {
            tx.rollback().await?;
            return Ok(None);
        }
        if let Some(want) = if_match {
            let want = want.trim();
            match &current {
                None => {
                    tx.rollback().await?;
                    return Ok(None);
                }
                // Through `etag::if_match_accepts`, which ignores the
                // quoting clients get wrong without ignoring the value. The
                // same rule runs in `check_preconditions`; a second copy
                // here would be two rules that drift.
                Some(have) if !crate::etag::if_match_accepts(want, have) => {
                    tracing::debug!(%want, %have, "If-Match does not match the current ETag");
                    // Counted here and not in the handler, because here is
                    // the only place the two ETags are both in scope: the one
                    // the client brought, and the one the row actually holds
                    // while this transaction owns the lock on it. That is the
                    // race, and this is the write that would have silently
                    // overwritten someone under check-then-act.
                    //
                    // The other two arms are not races. `None` is a client
                    // referring to an object that is gone, and the
                    // `If-None-Match: *` arm above is a create that found
                    // something already there -- both 412s, neither a lost
                    // update. See `metrics::precondition_race`.
                    crate::metrics::precondition_race();
                    tx.rollback().await?;
                    return Ok(None);
                }
                _ => {}
            }
        }

        let etag = self
            .write_object(&mut tx, calendar_id, uri, uid, ics)
            .await?;
        tx.commit().await?;
        Ok(Some(etag))
    }

    /// Unconditional write. The conditional one is `put_object_if_match`.
    pub async fn put_object(
        &self,
        calendar_id: i64,
        uri: &str,
        uid: &str,
        ics: &str,
    ) -> Result<String> {
        let _t = crate::metrics::DbTimer::new("put_object");
        let mut tx = self.pool.begin().await?;
        let etag = self
            .write_object(&mut tx, calendar_id, uri, uid, ics)
            .await?;
        tx.commit().await?;
        Ok(etag)
    }

    /// The write itself, inside a transaction the caller owns.
    ///
    /// Separated so the conditional path can hold the row from the moment it
    /// reads the ETag until the write lands -- the check and the write have
    /// to be one decision or they are not a precondition at all.
    async fn write_object(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        calendar_id: i64,
        uri: &str,
        uid: &str,
        ics: &str,
    ) -> Result<String> {
        let (first_start, last_end) = crate::ical::parse_calendar(ics)
            .map(|c| crate::ical::horizon(&c))
            .unwrap_or((None, None));
        let etag = etag_for(ics);

        let seq: i64 = sqlx::query(
            "UPDATE calendar SET sync_seq = sync_seq + 1 WHERE id = $1 RETURNING sync_seq",
        )
        .bind(calendar_id)
        .fetch_one(&mut **tx)
        .await?
        .get("sync_seq");
        // The home's own counter, bumped in the same transaction so the two
        // can never disagree about whether this change happened.
        let home_seq: i64 = sqlx::query(
            "UPDATE principal SET sync_seq = sync_seq + 1
             WHERE id = (SELECT principal_id FROM calendar WHERE id = $1)
             RETURNING sync_seq",
        )
        .bind(calendar_id)
        .fetch_one(&mut **tx)
        .await?
        .get("sync_seq");

        let existed: bool = sqlx::query(
            "SELECT EXISTS (SELECT 1 FROM calendar_object WHERE calendar_id = $1 AND uri = $2)",
        )
        .bind(calendar_id)
        .bind(uri)
        .fetch_one(&mut **tx)
        .await?
        .get(0);

        sqlx::query(
            "INSERT INTO calendar_object
               (calendar_id, uri, uid, ics, etag, size, first_start, last_end,
                horizon_known, modified_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8, true, now())
             ON CONFLICT (calendar_id, uri) DO UPDATE SET
               uid = EXCLUDED.uid, ics = EXCLUDED.ics, etag = EXCLUDED.etag,
               size = EXCLUDED.size, first_start = EXCLUDED.first_start,
               last_end = EXCLUDED.last_end, horizon_known = true,
               modified_at = now()",
        )
        .bind(calendar_id)
        .bind(uri)
        .bind(uid)
        .bind(ics)
        .bind(&etag)
        .bind(ics.len() as i32)
        .bind(first_start)
        .bind(last_end)
        .execute(&mut **tx)
        .await?;

        sqlx::query(
            "INSERT INTO calendar_change (calendar_id, sync_seq, home_seq, uri, operation)
             VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(calendar_id)
        .bind(seq)
        .bind(home_seq)
        .bind(uri)
        .bind(if existed { 2i16 } else { 1i16 })
        .execute(&mut **tx)
        .await?;

        Ok(etag)
    }

    /// The calendar home's own sync counter.
    pub async fn home_sync_seq(&self, principal_id: i64) -> Result<i64> {
        let _t = crate::metrics::DbTimer::new("home_sync_seq");
        Ok(
            sqlx::query_scalar::<_, i64>("SELECT sync_seq FROM principal WHERE id = $1")
                .bind(principal_id)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Changes across every calendar in the home, newest state per resource,
    /// each with the calendar it belongs to so an href can be built.
    pub async fn home_changes_since(
        &self,
        principal_id: i64,
        since: i64,
    ) -> Result<(Vec<(String, String, i16)>, Option<i64>)> {
        let _t = crate::metrics::DbTimer::new("home_changes_since");
        let rows = sqlx::query(
            "SELECT DISTINCT ON (c.uri, ch.uri)
               c.uri AS cal_uri, ch.uri AS uri, ch.operation, ch.home_seq
             FROM calendar_change ch
             JOIN calendar c ON c.id = ch.calendar_id
             WHERE c.principal_id = $1 AND ch.home_seq > $2
             ORDER BY c.uri, ch.uri, ch.home_seq DESC",
        )
        .bind(principal_id)
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let high = rows.iter().map(|r| r.get::<i64, _>("home_seq")).max();
        Ok((
            rows.into_iter()
                .map(|r| (r.get("cal_uri"), r.get("uri"), r.get("operation")))
                .collect(),
            high,
        ))
    }

    /// Changes since `since`, newest state per uri. RFC 6578 wants one entry
    /// per resource even if it changed five times, so the log is collapsed
    /// here rather than replayed.
    /// Also returns the highest `sync_seq` actually included, which is what
    /// the next token must be built from.
    ///
    /// Reading the calendar's counter separately looks equivalent and is not:
    /// a write committing between the two reads lands in this response *and*
    /// below the token, so the next sync asks for it again and the client is
    /// told about it twice. A k6 run saw 1-6 of 300 creates reported twice.
    /// Nothing was ever lost -- the counter is only ever ahead, never behind
    /// -- so it was waste rather than a wrong answer, but a token that names
    /// a point the response did not reach is simply not the point the
    /// response reached.
    pub async fn changes_since(
        &self,
        calendar_id: i64,
        since: i64,
    ) -> Result<(Vec<(String, i16)>, Option<i64>)> {
        let _t = crate::metrics::DbTimer::new("changes_since");
        let rows = sqlx::query(
            "SELECT DISTINCT ON (uri) uri, operation, sync_seq
             FROM calendar_change
             WHERE calendar_id = $1 AND sync_seq > $2
             ORDER BY uri, sync_seq DESC",
        )
        .bind(calendar_id)
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let high = rows.iter().map(|r| r.get::<i64, _>("sync_seq")).max();
        Ok((
            rows.into_iter()
                .map(|r| (r.get("uri"), r.get("operation")))
                .collect(),
            high,
        ))
    }

    /// Objects whose recorded extent could overlap `[from, to)`.
    ///
    /// The comparison is deliberately generous in both directions. A NULL
    /// bound means unknown or unbounded, and a row with one is always
    /// returned -- being handed an object that turns out not to match costs a
    /// parse, while skipping one that does is a wrong answer. `horizon_known`
    /// excludes rows written before the extent meant what it means now.
    pub async fn objects_overlapping(
        &self,
        calendar_id: i64,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<CalendarObject>> {
        let _t = crate::metrics::DbTimer::new("objects_overlapping");
        let rows = sqlx::query(
            "SELECT uri, uid, ics, etag, size, component, first_start, last_end, modified_at
             FROM calendar_object
             WHERE calendar_id = $1
               AND (NOT horizon_known
                    OR ((last_end IS NULL OR last_end > $2)
                        AND (first_start IS NULL OR first_start < $3)))
             ORDER BY uri",
        )
        .bind(calendar_id)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(row_to_object).collect())
    }

    /// Every object with its body. Used by calendar-query, which has to look
    /// inside each one to evaluate the filter.
    pub async fn all_objects(&self, calendar_id: i64) -> Result<Vec<CalendarObject>> {
        let _t = crate::metrics::DbTimer::new("all_objects");
        let rows = sqlx::query(
            "SELECT uri, uid, ics, etag, size, component, first_start, last_end, modified_at
             FROM calendar_object WHERE calendar_id = $1 ORDER BY uri",
        )
        .bind(calendar_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(row_to_object).collect())
    }

    pub async fn set_calendar_props(
        &self,
        calendar_id: i64,
        display_name: Option<&str>,
        color: Option<&str>,
        description: Option<&str>,
        order_hint: Option<i32>,
    ) -> Result<()> {
        let _t = crate::metrics::DbTimer::new("set_calendar_props");
        sqlx::query(
            "UPDATE calendar SET
               display_name = COALESCE($2, display_name),
               color        = COALESCE($3, color),
               description  = COALESCE($4, description),
               order_hint   = COALESCE($5, order_hint)
             WHERE id = $1",
        )
        .bind(calendar_id)
        .bind(display_name)
        .bind(color)
        .bind(description)
        .bind(order_hint)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Moves an object to another href, in another calendar or the same one,
    /// in a single transaction.
    ///
    /// Deliberately not `delete_object` followed by `put_object`. Those are
    /// two transactions, and anything between them -- a crash, a dropped
    /// connection, the second half rolling back -- leaves the object deleted
    /// at the source and absent at the destination. A MOVE that destroyed the
    /// event, and a quiet one: both committed transactions did exactly what
    /// they were asked, and the change log is perfectly self-consistent about
    /// an object that no longer exists anywhere. Nothing would report it.
    ///
    /// The counters are the other half of the same argument. Both change rows
    /// carry one `home_seq`, and a move within a single calendar carries one
    /// `sync_seq` as well, so a client's token is either below both or above
    /// both. A token that could land *between* them would hand the client the
    /// departure without the arrival -- and a client told an event was deleted
    /// deletes it, then never hears about the href it moved to.
    ///
    /// `None` if the source has gone in the meantime. `Some(true)` if the
    /// destination already existed and was replaced.
    pub async fn move_object(
        &self,
        from_calendar_id: i64,
        from_uri: &str,
        to_calendar_id: i64,
        to_uri: &str,
    ) -> Result<Option<bool>> {
        let _t = crate::metrics::DbTimer::new("move_object");
        let mut tx = self.pool.begin().await?;

        // FOR UPDATE: this row is read here and deleted below, and without the
        // lock two concurrent moves of the same object both read it and both
        // write a destination -- one event arriving at two hrefs.
        let Some(src) = sqlx::query(
            "SELECT uid, ics, etag, size, component, first_start, last_end
             FROM calendar_object WHERE calendar_id = $1 AND uri = $2 FOR UPDATE",
        )
        .bind(from_calendar_id)
        .bind(from_uri)
        .fetch_optional(&mut *tx)
        .await?
        else {
            tx.rollback().await?;
            return Ok(None);
        };

        let existed: bool = sqlx::query(
            "SELECT EXISTS (SELECT 1 FROM calendar_object WHERE calendar_id = $1 AND uri = $2)",
        )
        .bind(to_calendar_id)
        .bind(to_uri)
        .fetch_one(&mut *tx)
        .await?
        .get(0);

        let (from_seq, to_seq) = if from_calendar_id == to_calendar_id {
            // One calendar, one counter, both change rows -- see above.
            let seq = bump_calendar(&mut tx, from_calendar_id).await?;
            (seq, seq)
        } else {
            // Ascending id order, not source-then-destination. Two moves
            // crossing in opposite directions between the same pair of
            // calendars would otherwise each hold the row the other is
            // waiting for, and Postgres resolves that by killing one of them.
            let (lo, hi) = if from_calendar_id < to_calendar_id {
                (from_calendar_id, to_calendar_id)
            } else {
                (to_calendar_id, from_calendar_id)
            };
            let lo_seq = bump_calendar(&mut tx, lo).await?;
            let hi_seq = bump_calendar(&mut tx, hi).await?;
            if from_calendar_id == lo {
                (lo_seq, hi_seq)
            } else {
                (hi_seq, lo_seq)
            }
        };

        // One home counter for the whole move. Both calendars belong to the
        // same principal -- the handler refuses a destination in anyone
        // else's home -- so one bump covers both ends.
        let home_seq: i64 = sqlx::query(
            "UPDATE principal SET sync_seq = sync_seq + 1
             WHERE id = (SELECT principal_id FROM calendar WHERE id = $1)
             RETURNING sync_seq",
        )
        .bind(from_calendar_id)
        .fetch_one(&mut *tx)
        .await?
        .get("sync_seq");

        sqlx::query("DELETE FROM calendar_object WHERE calendar_id = $1 AND uri = $2")
            .bind(from_calendar_id)
            .bind(from_uri)
            .execute(&mut *tx)
            .await?;

        // The body moves verbatim, etag and parsed bounds included. Re-deriving
        // them would be the same answer at best and a different one at worst,
        // for an object stored before some parser change -- and a move is not
        // an edit, so a client holding the old ETag must still match after it.
        sqlx::query(
            "INSERT INTO calendar_object
               (calendar_id, uri, uid, ics, etag, size, component,
                first_start, last_end, modified_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9, now())
             ON CONFLICT (calendar_id, uri) DO UPDATE SET
               uid = EXCLUDED.uid, ics = EXCLUDED.ics, etag = EXCLUDED.etag,
               size = EXCLUDED.size, component = EXCLUDED.component,
               first_start = EXCLUDED.first_start, last_end = EXCLUDED.last_end,
               modified_at = now()",
        )
        .bind(to_calendar_id)
        .bind(to_uri)
        .bind(src.get::<String, _>("uid"))
        .bind(src.get::<String, _>("ics"))
        .bind(src.get::<String, _>("etag"))
        .bind(src.get::<i32, _>("size"))
        .bind(src.get::<String, _>("component"))
        .bind(src.get::<Option<DateTime<Utc>>, _>("first_start"))
        .bind(src.get::<Option<DateTime<Utc>>, _>("last_end"))
        .execute(&mut *tx)
        .await?;

        // The departure. As in `delete_object`, this row is the only remaining
        // record that the source href ever held anything.
        sqlx::query(
            "INSERT INTO calendar_change (calendar_id, sync_seq, home_seq, uri, operation)
             VALUES ($1,$2,$3,$4,3)",
        )
        .bind(from_calendar_id)
        .bind(from_seq)
        .bind(home_seq)
        .bind(from_uri)
        .execute(&mut *tx)
        .await?;

        // And the arrival, in the same transaction as the departure.
        sqlx::query(
            "INSERT INTO calendar_change (calendar_id, sync_seq, home_seq, uri, operation)
             VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(to_calendar_id)
        .bind(to_seq)
        .bind(home_seq)
        .bind(to_uri)
        .bind(if existed { 2i16 } else { 1i16 })
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(Some(existed))
    }

    /// Remove a calendar and everything in it.
    ///
    /// `calendar_object` and the sync-change table both cascade on this row,
    /// so one DELETE is the whole job -- see 0001.
    ///
    /// Scoped by `principal_id` rather than taking an id the caller looked
    /// up: a two-step "find it, then delete by id" is a window in which the
    /// id can belong to somebody else by the time the second query runs, and
    /// the thing being deleted here is a whole calendar.
    pub async fn delete_calendar(&self, principal_id: i64, uri: &str) -> Result<bool> {
        let _t = crate::metrics::DbTimer::new("delete_calendar");
        let removed = sqlx::query("DELETE FROM calendar WHERE principal_id = $1 AND uri = $2")
            .bind(principal_id)
            .bind(uri)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(removed > 0)
    }

    pub async fn delete_object(&self, calendar_id: i64, uri: &str) -> Result<bool> {
        let _t = crate::metrics::DbTimer::new("delete_object");
        let mut tx = self.pool.begin().await?;
        let removed =
            sqlx::query("DELETE FROM calendar_object WHERE calendar_id = $1 AND uri = $2")
                .bind(calendar_id)
                .bind(uri)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        if removed == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        let seq: i64 = sqlx::query(
            "UPDATE calendar SET sync_seq = sync_seq + 1 WHERE id = $1 RETURNING sync_seq",
        )
        .bind(calendar_id)
        .fetch_one(&mut *tx)
        .await?
        .get("sync_seq");
        // The home's own counter, bumped in the same transaction so the two
        // can never disagree about whether this change happened.
        let home_seq: i64 = sqlx::query(
            "UPDATE principal SET sync_seq = sync_seq + 1
             WHERE id = (SELECT principal_id FROM calendar WHERE id = $1)
             RETURNING sync_seq",
        )
        .bind(calendar_id)
        .fetch_one(&mut *tx)
        .await?
        .get("sync_seq");
        // The row in calendar_object is gone; this is the only remaining
        // record that it ever existed, and the only way sync-collection can
        // report the deletion.
        sqlx::query(
            "INSERT INTO calendar_change (calendar_id, sync_seq, home_seq, uri, operation)
             VALUES ($1,$2,$3,$4,3)",
        )
        .bind(calendar_id)
        .bind(seq)
        .bind(home_seq)
        .bind(uri)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

/// Takes the calendar's next `sync_seq`, inside a caller-owned transaction.
///
/// Free function rather than a method, because the point of it is to run on a
/// transaction the caller is still holding -- a `&self` version taking the
/// pool would start its own, which is the mistake this exists to avoid.
async fn bump_calendar(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    calendar_id: i64,
) -> Result<i64> {
    Ok(
        sqlx::query("UPDATE calendar SET sync_seq = sync_seq + 1 WHERE id = $1 RETURNING sync_seq")
            .bind(calendar_id)
            .fetch_one(&mut **tx)
            .await?
            .get("sync_seq"),
    )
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
