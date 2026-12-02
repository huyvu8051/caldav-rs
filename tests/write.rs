//! Writing: PUT, DELETE, MKCALENDAR, PROPPATCH, and sync-collection.
//!
//! The preconditions are the point. CalDAV's whole conflict story is two
//! headers, and a server that accepts a write without checking them loses one
//! of the two clients' changes with no error anywhere.

mod common;
use common::*;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

#[tokio::test]
async fn put_creates_then_updates() {
    let app = app().await;

    let (status, etag) = put(
        &app,
        "/calendars/alice/work/new.ics",
        ics("new", "Lunch"),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let etag = etag.expect("a create must return the new ETag");

    // Same href again is an update, not a second object.
    let (status, etag2) = put(
        &app,
        "/calendars/alice/work/new.ics",
        ics("new", "Lunch moved"),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_ne!(etag2.unwrap(), etag, "a changed body must change the ETag");

    let (_, body) = send(
        &app,
        "PROPFIND",
        "/calendars/alice/work/",
        "1",
        PROPFIND_ETAG,
    )
    .await;
    assert_eq!(
        body.matches("new.ics").count(),
        1,
        "one object, not two: {body}"
    );
}

#[tokio::test]
async fn an_identical_put_does_not_invent_a_new_version() {
    // The ETag is content-derived. If it were a counter, a client that
    // re-uploads what it already has would make every other client
    // re-download an object that did not change.
    let app = app().await;
    let (_, first) = put(
        &app,
        "/calendars/alice/work/same.ics",
        ics("same", "X"),
        &[],
    )
    .await;
    let (_, second) = put(
        &app,
        "/calendars/alice/work/same.ics",
        ics("same", "X"),
        &[],
    )
    .await;
    assert_eq!(first, second);
}

#[tokio::test]
async fn if_none_match_star_refuses_to_overwrite() {
    let app = app().await;
    // ev1.ics already exists.
    let (status, _) = put(
        &app,
        "/calendars/alice/work/ev1.ics",
        ics("ev1", "Hijacked"),
        &[("if-none-match", "*")],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "create-only must not clobber an existing object"
    );
}

#[tokio::test]
async fn if_match_prevents_the_lost_update() {
    let app = app().await;
    let (_, current) = put(&app, "/calendars/alice/work/c.ics", ics("c", "v1"), &[]).await;
    let current = current.unwrap();

    // Someone else writes in between.
    put(&app, "/calendars/alice/work/c.ics", ics("c", "v2"), &[]).await;

    // Our conditional write, holding the stale ETag, must be refused. Without
    // this both clients read v1, both write, and the slower one wins having
    // never seen the other's change.
    let (status, _) = put(
        &app,
        "/calendars/alice/work/c.ics",
        ics("c", "v3"),
        &[("if-match", &current)],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn if_match_succeeds_when_the_version_is_current() {
    let app = app().await;
    let (_, etag) = put(&app, "/calendars/alice/work/d.ics", ics("d", "v1"), &[]).await;
    let (status, _) = put(
        &app,
        "/calendars/alice/work/d.ics",
        ics("d", "v2"),
        &[("if-match", &etag.unwrap())],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn an_object_with_no_uid_is_refused_with_a_condition() {
    // A bare status tells a client only that something was wrong. The
    // condition element says which rule it broke, and clients do read it.
    let app = app().await;
    let (status, body) = put_raw(
        &app,
        "/calendars/alice/work/bad.ics",
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20260101T000000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        &[],
    )
    .await;
    // 403, per RFC 4791: a CalDAV precondition is a forbidden request, not a
    // malformed one. The body did parse.
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("valid-calendar-object-resource"), "{body}");
}

#[tokio::test]
async fn delete_removes_it_and_a_second_delete_is_404() {
    let app = app().await;
    let res = request(
        &app,
        "DELETE",
        "/calendars/alice/work/ev1.ics",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(res.0, StatusCode::NO_CONTENT);
    let res = request(
        &app,
        "DELETE",
        "/calendars/alice/work/ev1.ics",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(res.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_honours_if_match() {
    // Deleting an event someone else just rescheduled destroys their change
    // as surely as overwriting it would.
    let app = app().await;
    let (status, _) = request(
        &app,
        "DELETE",
        "/calendars/alice/work/ev1.ics",
        &[("if-match", "\"not-the-current-one\"")],
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn mkcalendar_creates_one_and_refuses_to_replace_it() {
    let app = app().await;
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<c:mkcalendar xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:ca="http://apple.com/ns/ical/">
  <d:set><d:prop>
    <d:displayname>Holidays</d:displayname>
    <ca:calendar-color>#8a9a7b</ca:calendar-color>
  </d:prop></d:set></c:mkcalendar>"#;
    let (status, _) = request(
        &app,
        "MKCALENDAR",
        "/calendars/alice/holidays/",
        &[],
        Body::from(body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (_, listing) = send(&app, "PROPFIND", "/calendars/alice/", "1", PROPFIND_NAMES).await;
    assert!(listing.contains("Holidays"), "{listing}");
    assert!(listing.contains("#8a9a7b"), "{listing}");

    // A second MKCALENDAR on the same href is 405, not a silent replacement
    // of whatever was there.
    let (status, _) = request(
        &app,
        "MKCALENDAR",
        "/calendars/alice/holidays/",
        &[],
        Body::from(body),
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn proppatch_sets_what_it_can_and_refuses_the_rest() {
    let app = app().await;
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propertyupdate xmlns:d="DAV:" xmlns:ca="http://apple.com/ns/ical/">
  <d:set><d:prop>
    <d:displayname>Renamed</d:displayname>
    <ca:calendar-color>#112233</ca:calendar-color>
    <d:getetag>nonsense</d:getetag>
  </d:prop></d:set></d:propertyupdate>"#;
    let (status, out) = request(
        &app,
        "PROPPATCH",
        "/calendars/alice/work/",
        &[],
        Body::from(body),
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(out.contains("200 OK"), "{out}");
    // getetag is not settable. 403 says "never will be"; 404 would invite a
    // client to keep trying.
    assert!(out.contains("403 Forbidden"), "{out}");

    let (_, listing) = send(&app, "PROPFIND", "/calendars/alice/", "1", PROPFIND_NAMES).await;
    assert!(listing.contains("Renamed"), "{listing}");
    assert!(listing.contains("#112233"), "{listing}");
}

#[tokio::test]
async fn sync_collection_reports_only_what_changed() {
    let app = app().await;

    // An initial sync with no token returns the collection and a token.
    let (status, first) = send(&app, "REPORT", "/calendars/alice/work/", "1", SYNC_INITIAL).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(first.contains("ev1.ics"), "{first}");
    let token = extract_token(&first).expect("a sync reply must carry the next token");

    // Nothing has happened since.
    let (_, quiet) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &sync_with(&token),
    )
    .await;
    assert!(
        !quiet.contains("ev1.ics"),
        "unchanged objects must not be resent: {quiet}"
    );

    // One write, and only that one comes back.
    put(
        &app,
        "/calendars/alice/work/fresh.ics",
        ics("fresh", "New"),
        &[],
    )
    .await;
    let (_, after) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &sync_with(&token),
    )
    .await;
    assert!(after.contains("fresh.ics"), "{after}");
    assert!(!after.contains("ev1.ics"), "{after}");
}

#[tokio::test]
async fn sync_collection_reports_deletions() {
    // The whole reason the change log is append-only: a deleted row cannot
    // report itself, and without this the client keeps its copy forever.
    let app = app().await;
    let (_, first) = send(&app, "REPORT", "/calendars/alice/work/", "1", SYNC_INITIAL).await;
    let token = extract_token(&first).unwrap();

    request(
        &app,
        "DELETE",
        "/calendars/alice/work/ev1.ics",
        &[],
        Body::empty(),
    )
    .await;

    let (_, after) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &sync_with(&token),
    )
    .await;
    assert!(after.contains("ev1.ics"), "{after}");
    assert!(
        after.contains("404 Not Found"),
        "the deletion must be reported: {after}"
    );
}

#[tokio::test]
async fn an_unreadable_sync_token_is_refused() {
    // RFC 6578: a token the server does not recognise is an error, not a cue
    // to resync. Resyncing looks like success, so a client whose tokens are
    // corrupt -- truncated in storage, from another server, from a collection
    // that was deleted and recreated -- never learns it, and refetches the
    // whole collection on every sync forever.
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &sync_with("urn:some-other-servers-token"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("valid-sync-token"), "{body}");
}

#[tokio::test]
async fn an_empty_sync_token_still_resyncs() {
    // The other half of the rule, and the one the refusal above must not
    // break: no token at all means a first sync, and the answer is the whole
    // collection. This is how a client recovers after losing its state.
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &sync_with(""),
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("ev1.ics"), "{body}");
}

#[tokio::test]
async fn calendar_query_now_narrows_by_time_range() {
    let app = app().await;
    // ev1 is on 2026-11-25.
    let in_range = query_range("20261101T000000Z", "20261201T000000Z");
    let (_, hit) = send(&app, "REPORT", "/calendars/alice/work/", "1", &in_range).await;
    assert!(hit.contains("ev1.ics"), "{hit}");

    let out_of_range = query_range("20270101T000000Z", "20270201T000000Z");
    let (_, miss) = send(&app, "REPORT", "/calendars/alice/work/", "1", &out_of_range).await;
    assert!(
        !miss.contains("ev1.ics"),
        "the filter must actually narrow: {miss}"
    );
}

#[tokio::test]
async fn a_recurring_event_is_found_in_a_much_later_month() {
    // The reason the filter opens every object rather than trusting the
    // stored bounds: a weekly event's row says January, and the client is
    // asking about June.
    let app = app().await;
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:weekly\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\nSUMMARY:Standup\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    put(&app, "/calendars/alice/work/weekly.ics", ics, &[]).await;

    let june = query_range("20260601T000000Z", "20260701T000000Z");
    let (_, body) = send(&app, "REPORT", "/calendars/alice/work/", "1", &june).await;
    assert!(body.contains("weekly.ics"), "{body}");
}

#[tokio::test]
async fn a_put_is_immediately_readable_by_get() {
    let app = app().await;
    put(
        &app,
        "/calendars/alice/work/rt.ics",
        ics("rt", "Round trip"),
        &[],
    )
    .await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/alice/work/rt.ics")
                .header("authorization", AUTH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body);
    // Stored verbatim: a client's own formatting and X- properties survive,
    // because it may compare against them later.
    assert!(text.contains("SUMMARY:Round trip"), "{text}");
    assert!(text.contains("\r\n"), "line endings must survive: {text:?}");
}

#[tokio::test]
async fn one_user_cannot_write_into_anothers_calendar() {
    let app = app().await;
    let (status, _) = put_raw(
        &app,
        "/calendars/bob/work/x.ics",
        &ics("x", "Intruder"),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The server runs its schema file in full on every process start, so this is
/// not a hypothetical: without it, the second start of any deployed instance
/// fails on `relation "principal" already exists`. That is exactly what
/// happened on the first rollout, and it was invisible beforehand only
/// because the caller was discarding the error.
#[tokio::test]
async fn migrate_runs_twice_on_the_same_database() {
    use caldav_rs::store::pg::Store;

    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:bench@127.0.0.1:55432/caldav".into());
    let schema = format!("m{}", uuid::Uuid::new_v4().simple());

    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("Postgres must be running -- see the README");
    sqlx::raw_sql(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();

    let sep = if url.contains('?') { '&' } else { '?' };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&format!("{url}{sep}options=-c%20search_path%3D{schema}"))
        .await
        .unwrap();
    let store = Store::new(pool);

    store.migrate().await.expect("first migration");
    store
        .migrate()
        .await
        .expect("second migration on the same schema");

    sqlx::raw_sql(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
}

/// `DELETE` on a calendar collection (RFC 4918 9.6).
///
/// Absent until the portal needed to undo a link: MKCALENDAR could create a
/// collection that nothing could remove, so disconnecting a Notion database
/// left a calendar behind that every client still showed and nothing synced.
mod deleting_a_collection {
    use super::common::{app, request};
    use axum::body::Body;
    use axum::http::StatusCode;

    #[tokio::test]
    async fn it_takes_the_collection_and_its_objects() {
        let db = app().await;
        let (status, _) =
            request(&db, "DELETE", "/calendars/alice/work/", &[], Body::empty()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // The seeded event went with it. Checking the collection is gone is
        // not enough on its own: a DELETE that removed the row and orphaned
        // its objects would pass that and leave the rows behind.
        let (status, _) = request(
            &db,
            "GET",
            "/calendars/alice/work/ev1.ics",
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = request(
            &db,
            "PROPFIND",
            "/calendars/alice/work/",
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_other_collections_are_untouched() {
        let db = app().await;
        request(&db, "DELETE", "/calendars/alice/work/", &[], Body::empty()).await;
        let (status, _) = request(
            &db,
            "PROPFIND",
            "/calendars/alice/personal/",
            &[("depth", "0")],
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
    }

    #[tokio::test]
    async fn a_second_delete_is_404_not_204() {
        // 204 twice would tell a caller its retry succeeded when the second
        // call did nothing, which is how an unlink that half-failed gets
        // recorded as complete.
        let db = app().await;
        request(&db, "DELETE", "/calendars/alice/work/", &[], Body::empty()).await;
        let (status, _) =
            request(&db, "DELETE", "/calendars/alice/work/", &[], Body::empty()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn depth_must_be_infinity_if_it_is_sent() {
        // 9.6.1: a server must refuse rather than quietly delete less than
        // was asked for.
        let db = app().await;
        let (status, _) = request(
            &db,
            "DELETE",
            "/calendars/alice/work/",
            &[("depth", "0")],
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = request(
            &db,
            "DELETE",
            "/calendars/alice/work/",
            &[("depth", "Infinity")],
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "case-insensitive per 10.2");
    }

    #[tokio::test]
    async fn somebody_elses_calendar_is_not_deletable() {
        // 404 rather than 403, matching may_access everywhere else: whether
        // another principal's calendar exists is not something to confirm.
        let db = app().await;
        let (status, _) = request(&db, "DELETE", "/calendars/bob/work/", &[], Body::empty()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_same_named_calendar_under_another_principal_survives() {
        // The test above only reaches `may_access`; it passes with the
        // store's `principal_id` clause deleted, because the request never
        // gets that far. Calendar URIs are unique per principal, not
        // globally -- every account the portal provisions gets collections
        // named after Notion databases, and two accounts can duplicate the
        // same template. This is the case where the second clause is the
        // only thing standing between one person's unlink and another
        // person's calendar.
        let db = app().await;
        let bob = db
            .store
            .create_principal("bob", "Bob", "hunter2")
            .await
            .unwrap();
        db.store
            .create_calendar(bob, "work", "Bob's work", None)
            .await
            .unwrap();

        let (status, _) =
            request(&db, "DELETE", "/calendars/alice/work/", &[], Body::empty()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        assert!(
            db.store.calendar(bob, "work").await.unwrap().is_some(),
            "deleting alice's calendar took bob's too"
        );
    }

    #[tokio::test]
    async fn the_calendar_home_itself_is_still_refused() {
        let db = app().await;
        let (status, _) = request(&db, "DELETE", "/calendars/alice/", &[], Body::empty()).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    }
}

/// `If-Match` when the client drops the quotes.
///
/// RFC 7232 says an ETag is a quoted-string and If-Match carries it
/// verbatim. Clients get it wrong, and the failure is the worst shape there
/// is: a 412 with no body, identical to a real lost-update conflict, from a
/// request that was correct in every way that matters.
mod etag_framing {
    use super::common::{self, app, request};
    use axum::body::Body;
    use axum::http::StatusCode;
    use tower::ServiceExt;

    /// The ETag as the server sends it, quotes and all -- the thing a client
    /// is supposed to echo back verbatim.
    async fn etag_of(db: &common::TestDb, path: &str) -> String {
        let res = db
            .router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("GET")
                    .uri(path)
                    .header("authorization", common::AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        res.headers()
            .get("etag")
            .expect("GET must carry an ETag")
            .to_str()
            .unwrap()
            .to_string()
    }

    const BODY: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev1\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20261125T090000Z\r\nDTEND:20261125T100000Z\r\n\
SUMMARY:Edited\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[tokio::test]
    async fn an_unquoted_if_match_is_accepted() {
        // webcaldav sends this. Before, every update it made came back 412.
        let db = app().await;
        let path = "/calendars/alice/work/ev1.ics";
        let quoted = etag_of(&db, path).await;
        let bare = quoted.trim_matches('"').to_string();
        assert_ne!(quoted, bare, "the server stopped quoting its own etags");

        let (status, _) = request(
            &db,
            "PUT",
            path,
            &[("if-match", &bare), ("content-type", "text/calendar")],
            Body::from(BODY),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "unquoted If-Match refused");
    }

    #[tokio::test]
    async fn a_quoted_if_match_still_works() {
        let db = app().await;
        let path = "/calendars/alice/work/ev1.ics";
        let quoted = etag_of(&db, path).await;
        let (status, _) = request(
            &db,
            "PUT",
            path,
            &[("if-match", &quoted), ("content-type", "text/calendar")],
            Body::from(BODY),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn a_genuinely_wrong_tag_is_still_refused() {
        // The guard still guards. Ignoring the framing must not become
        // ignoring the value -- that would turn every lost update into a
        // silent overwrite.
        let db = app().await;
        let path = "/calendars/alice/work/ev1.ics";
        for tag in ["\"nope\"", "nope", "W/\"nope\""] {
            let (status, _) = request(
                &db,
                "PUT",
                path,
                &[("if-match", tag), ("content-type", "text/calendar")],
                Body::from(BODY),
            )
            .await;
            assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{tag}");
        }
    }

    #[tokio::test]
    async fn a_weak_tag_matches_the_same_content() {
        let db = app().await;
        let path = "/calendars/alice/work/ev1.ics";
        let quoted = etag_of(&db, path).await;
        let weak = format!("W/{quoted}");
        let (status, _) = request(
            &db,
            "PUT",
            path,
            &[("if-match", &weak), ("content-type", "text/calendar")],
            Body::from(BODY),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}
