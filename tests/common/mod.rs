// Compiled into every integration binary, each of which uses a different
// subset -- `write.rs` never needs the discovery fixtures and vice versa. The
// alternative is a crate per concern, which is more structure than a test
// harness earns.
#![allow(dead_code)]

//! Shared harness.
//!
//! Each test gets its own Postgres schema, pinned through the connection
//! string. An earlier version dropped and recreated shared tables instead, so
//! tests running in parallel deleted each other's rows -- 11 of 13 failed and
//! the two that passed were simply the two that got there first. Running them
//! serially would have hidden that rather than fixed it.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use caldav_rs::store::pg::Store;
use caldav_rs::AppState;
use tower::ServiceExt;

/// `alice:hunter2`
pub const AUTH: &str = "Basic YWxpY2U6aHVudGVyMg==";

pub const PROPFIND_ETAG: &str =
    r#"<d:propfind xmlns:d="DAV:"><d:prop><d:getetag/></d:prop></d:propfind>"#;

pub const PROPFIND_NAMES: &str = r#"<d:propfind xmlns:d="DAV:" xmlns:ca="http://apple.com/ns/ical/">
    <d:prop><d:displayname/><ca:calendar-color/></d:prop></d:propfind>"#;

pub const SYNC_INITIAL: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:sync-collection xmlns:d="DAV:"><d:sync-token/><d:sync-level>1</d:sync-level>
  <d:prop><d:getetag/></d:prop></d:sync-collection>"#;

pub fn sync_with(token: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:sync-collection xmlns:d="DAV:"><d:sync-token>{token}</d:sync-token>
  <d:sync-level>1</d:sync-level><d:prop><d:getetag/></d:prop></d:sync-collection>"#
    )
}

pub fn query_range(start: &str, end: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:d="DAV:">
  <d:prop><d:getetag/></d:prop>
  <c:filter><c:comp-filter name="VCALENDAR">
    <c:comp-filter name="VEVENT"><c:time-range start="{start}" end="{end}"/></c:comp-filter>
  </c:comp-filter></c:filter></c:calendar-query>"#
    )
}

pub fn ics(uid: &str, summary: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20261125T090000Z\r\nDTEND:20261125T100000Z\r\n\
SUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

pub const SEED_ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev1\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20261125T090000Z\r\nDTEND:20261125T100000Z\r\n\
SUMMARY:Standup\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

/// Drops the schema when the test ends, however it ends.
///
/// Without this every `cargo test` leaves ~70 schemas behind: 76 of them and
/// 32MB had accumulated before anyone looked. A `Drop` impl rather than a
/// line at the end of each test, because a failing assertion unwinds past
/// that line and leaks exactly the schemas you most want to inspect later.
pub struct TestDb {
    pub router: axum::Router,
    /// The provisioning listener's router, built on the same store. Separate
    /// here for the same reason it is a separate port in production: nothing
    /// mounted on `router` above should be able to create accounts.
    pub admin: axum::Router,
    /// The same store both routers were built on. Needed by tests that have
    /// to replay `migrate()` -- every file in that directory runs on every
    /// startup, so "is it idempotent" is a question about production, not a
    /// nicety.
    pub store: Store,
    schema: String,
    url: String,
}

/// The bearer token `admin` above is built with.
pub const ADMIN_TOKEN: &str = "test-admin-token";

impl std::ops::Deref for TestDb {
    type Target = axum::Router;
    fn deref(&self) -> &axum::Router {
        &self.router
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let (schema, url) = (self.schema.clone(), self.url.clone());
        // Drop runs outside async context, so the cleanup gets its own
        // runtime. Blocking here is fine: it is the end of the test.
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Runtime::new() {
                rt.block_on(async {
                    if let Ok(pool) = sqlx::postgres::PgPoolOptions::new()
                        .max_connections(1)
                        .connect(&url)
                        .await
                    {
                        let _ = sqlx::raw_sql(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
                            .execute(&pool)
                            .await;
                    }
                });
            }
        })
        .join()
        .ok();
    }
}

pub async fn app() -> TestDb {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:bench@127.0.0.1:55432/caldav".into());

    let schema = format!("t{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("Postgres must be running -- see the README");
    sqlx::raw_sql(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;

    // search_path through the connection string rather than `after_connect`:
    // the callback form hits sqlx's "Executor is not general enough" lifetime
    // error, and this needs no closure at all.
    let sep = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{sep}options=-c%20search_path%3D{schema}");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&scoped)
        .await
        .unwrap();

    let store = Store::new(pool);
    store.migrate().await.unwrap();

    let pid = store
        .create_principal("alice", "Alice", "hunter2")
        .await
        .unwrap();
    let cid = store
        .create_calendar(pid, "work", "Work", Some("#0066cc"))
        .await
        .unwrap();
    store
        .put_object(cid, "ev1.ics", "ev1", SEED_ICS)
        .await
        .unwrap();
    store
        .create_calendar(pid, "personal", "Personal", None)
        .await
        .unwrap();

    let state = AppState { store };
    TestDb {
        router: caldav_rs::router(state.clone()),
        admin: caldav_rs::admin::router(caldav_rs::admin::AdminState {
            app: state.clone(),
            token: ADMIN_TOKEN.to_string(),
        }),
        store: state.store,
        schema,
        url,
    }
}

pub async fn request(
    app: &axum::Router,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Body,
) -> (StatusCode, String) {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", AUTH);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let res = app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 8 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

pub async fn send(
    app: &axum::Router,
    method: &str,
    path: &str,
    depth: &str,
    body: &str,
) -> (StatusCode, String) {
    request(
        app,
        method,
        path,
        &[("depth", depth), ("content-type", "application/xml")],
        Body::from(body.to_string()),
    )
    .await
}

/// Returns the status and the `ETag` the server assigned.
pub async fn put(
    app: &axum::Router,
    path: &str,
    body: impl Into<String>,
    headers: &[(&str, &str)],
) -> (StatusCode, Option<String>) {
    let mut b = Request::builder()
        .method("PUT")
        .uri(path)
        .header("authorization", AUTH)
        .header("content-type", "text/calendar");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let res = app
        .clone()
        .oneshot(b.body(Body::from(body.into())).unwrap())
        .await
        .unwrap();
    let etag = res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    (res.status(), etag)
}

/// Like `put`, but returns the body -- for the error paths.
pub async fn put_raw(
    app: &axum::Router,
    path: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, String) {
    let mut h = vec![("content-type", "text/calendar")];
    h.extend_from_slice(headers);
    request(app, "PUT", path, &h, Body::from(body.to_string())).await
}

pub fn extract_token(xml: &str) -> Option<String> {
    let start = xml.find("<D:sync-token>")? + "<D:sync-token>".len();
    let end = xml[start..].find("</D:sync-token>")? + start;
    Some(xml[start..end].to_string())
}
