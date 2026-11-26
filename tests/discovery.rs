//! The discovery walk, as a real client performs it.
//!
//! Every request body below was captured off `rsdav` talking to a live
//! server, not written from the RFC. That matters: the RFC says what is
//! permitted, and a client does one specific thing. If any step here breaks,
//! the client shows no calendars and says nothing about why -- which is
//! exactly how this class of bug reaches production.
//!
//! Needs Postgres:
//!   DATABASE_URL=postgres://postgres:bench@127.0.0.1:55432/caldav cargo test

mod common;
use common::*;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

#[tokio::test]
async fn options_advertises_calendar_access() {
    let app = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let dav = res.headers().get("dav").unwrap().to_str().unwrap();
    // Without calendar-access a client treats this as plain WebDAV and never
    // tries a single CalDAV request.
    assert!(dav.contains("calendar-access"), "DAV: {dav}");
}

#[tokio::test]
async fn step_1_root_points_at_the_principal() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "PROPFIND",
        "/",
        "0",
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:d="DAV:">
  <d:prop><d:current-user-principal/></d:prop>
</d:propfind>"#,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<D:href>/principals/alice/</D:href>"),
        "{body}"
    );
}

#[tokio::test]
async fn step_2_principal_points_at_the_calendar_home() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "PROPFIND",
        "/principals/alice/",
        "0",
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:d="DAV:">
  <d:prop><c:calendar-home-set/></d:prop>
</d:propfind>"#,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("<C:calendar-home-set>"), "{body}");
    assert!(
        body.contains("<D:href>/calendars/alice/</D:href>"),
        "{body}"
    );
}

#[tokio::test]
async fn step_3_the_home_lists_every_calendar() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "PROPFIND",
        "/calendars/alice/",
        "1",
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:cs="http://calendarserver.org/ns/" xmlns:ca="http://apple.com/ns/ical/">
  <d:prop>
    <d:resourcetype/><d:displayname/><cs:getctag/><d:sync-token/>
    <c:supported-calendar-component-set/><ca:calendar-color/>
  </d:prop>
</d:propfind>"#,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("/calendars/alice/work/"), "{body}");
    assert!(body.contains("/calendars/alice/personal/"), "{body}");
    // The one that decides whether a client opens it at all.
    assert!(body.contains("<C:calendar/>"), "{body}");
    assert!(body.contains("<C:comp name=\"VEVENT\"/>"), "{body}");
    assert!(
        body.contains("<I:calendar-color>#0066cc</I:calendar-color>"),
        "{body}"
    );
    // personal has no colour, and must say so rather than omitting it.
    assert!(body.contains("404 Not Found"), "{body}");
}

#[tokio::test]
async fn step_4_a_calendar_lists_its_objects_with_etags() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "PROPFIND",
        "/calendars/alice/work/",
        "1",
        r#"<d:propfind xmlns:d="DAV:"><d:prop><d:getetag/><d:getcontenttype/></d:prop></d:propfind>"#,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("/calendars/alice/work/ev1.ics"), "{body}");
    assert!(body.contains("<D:getetag>"), "{body}");
    assert!(body.contains("text/calendar"), "{body}");
}

#[tokio::test]
async fn step_5_calendar_query_returns_the_etag_listing() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:d="DAV:">
  <d:prop><d:getetag/></d:prop>
  <c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"/></c:comp-filter></c:filter>
</c:calendar-query>"#,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("/calendars/alice/work/ev1.ics"), "{body}");
    assert!(body.contains("<D:getetag>"), "{body}");
}

#[tokio::test]
async fn step_6_multiget_returns_the_bodies() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:getetag/><c:calendar-data/></d:prop>
  <d:href>/calendars/alice/work/ev1.ics</d:href>
</c:calendar-multiget>"#,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("BEGIN:VCALENDAR"), "{body}");
    assert!(body.contains("SUMMARY:Standup"), "{body}");
}

#[tokio::test]
async fn multiget_reports_a_vanished_href_rather_than_dropping_it() {
    // Omitting it reads as "still there, no properties", which leaves the
    // client holding a stale copy forever.
    let app = app().await;
    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        r#"<c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:getetag/></d:prop>
  <d:href>/calendars/alice/work/gone.ics</d:href>
</c:calendar-multiget>"#,
    )
    .await;
    assert!(body.contains("gone.ics"), "{body}");
    assert!(body.contains("404 Not Found"), "{body}");
}

#[tokio::test]
async fn get_returns_the_ics_and_its_etag() {
    let app = app().await;
    let req = Request::builder()
        .method("GET")
        .uri("/calendars/alice/work/ev1.ics")
        .header("authorization", AUTH)
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers().get("etag").is_some());
    let ct = res.headers().get("content-type").unwrap().to_str().unwrap();
    assert!(ct.starts_with("text/calendar"), "{ct}");
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("SUMMARY:Standup"));
}

#[tokio::test]
async fn no_credentials_gets_a_challenge_not_a_blank_404() {
    let app = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PROPFIND")
                .uri("/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    // Clients only offer credentials once challenged.
    assert!(res.headers().get("www-authenticate").is_some());
}

#[tokio::test]
async fn one_user_cannot_see_anothers_calendars() {
    let app = app().await;
    let (status, _) = send(&app, "PROPFIND", "/calendars/bob/", "1", "").await;
    // 404, not 403: whether bob exists is not alice's business.
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn preflight_allows_the_dav_verbs() {
    // The thing both surveyed servers get wrong. A browser reads
    // Access-Control-Allow-Methods and will not send PROPFIND unless it is
    // listed, so discovery never starts.
    let app = app().await;
    let req = Request::builder()
        .method("OPTIONS")
        .uri("/calendars/alice/")
        .header("origin", "https://webcaldav.example")
        .header("access-control-request-method", "PROPFIND")
        .header("access-control-request-headers", "authorization,depth")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let h = res.headers();
    let methods = h
        .get("access-control-allow-methods")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(methods.contains("PROPFIND"), "allow-methods: {methods}");
    assert!(methods.contains("REPORT"), "allow-methods: {methods}");
    let headers = h
        .get("access-control-allow-headers")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        headers.to_lowercase().contains("depth"),
        "allow-headers: {headers}"
    );
}

#[tokio::test]
async fn an_actual_response_exposes_the_etag() {
    // Not on the preflight: per the CORS spec `Access-Control-Expose-Headers`
    // belongs on real responses, and asserting it on the preflight was simply
    // wrong. Without it the JS client cannot read the version it needs for
    // its next conditional write.
    let app = app().await;
    let req = Request::builder()
        .method("GET")
        .uri("/calendars/alice/work/ev1.ics")
        .header("authorization", AUTH)
        .header("origin", "https://webcaldav.example")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let expose = res
        .headers()
        .get("access-control-expose-headers")
        .expect("expose-headers missing")
        .to_str()
        .unwrap();
    assert!(expose.to_lowercase().contains("etag"), "expose: {expose}");
}

#[tokio::test]
async fn well_known_redirects_to_the_root() {
    let app = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PROPFIND")
                .uri("/.well-known/caldav")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(res.headers().get("location").unwrap(), "/");
}

#[tokio::test]
async fn healthz_answers_without_credentials() {
    // A kubelet httpGet probe counts 401 as a failure, and every other route
    // answers 401 unauthenticated -- so without this the pod would never
    // become ready while working perfectly.
    let app = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn readiness_is_a_different_question_from_liveness() {
    // /healthz must not touch the database: a liveness probe that fails on a
    // Postgres hiccup has the kubelet restart a healthy pod, turning a brief
    // outage into a restart loop that outlasts it.
    //
    // /readyz must touch it, or a pod that lost Postgres after startup stays
    // Ready and keeps accepting traffic it can only answer with 500s.
    let app = app().await;
    let (status, body) = send(&app, "GET", "/healthz", "0", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok");

    let (status, _) = send(&app, "GET", "/readyz", "0", "").await;
    assert_eq!(status, StatusCode::OK);

    // Both answer without credentials -- every other route is 401, and a
    // kubelet counts 401 as a failed probe.
}

#[tokio::test]
async fn a_calendar_says_what_may_be_done_to_it() {
    // Clients read this to decide whether to offer editing. Absent, they
    // guess -- and they guess differently from each other, which is the
    // failure mode that only shows up on someone else's machine.
    let app = app().await;
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-privilege-set/></d:prop></d:propfind>"#;
    let (status, xml) = send(&app, "PROPFIND", "/calendars/alice/work/", "0", body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    for privilege in [
        "read",
        "write",
        "write-content",
        "write-properties",
        "bind",
        "unbind",
    ] {
        assert!(
            xml.contains(&format!("<D:{privilege}/>")),
            "{privilege}: {xml}"
        );
    }
    assert!(xml.contains("read-free-busy"), "{xml}");
    // Never claimed: this server answers no DAV:acl, so promising read-acl
    // would be promising a report that does not exist.
    assert!(!xml.contains("read-acl"), "{xml}");
}

#[tokio::test]
async fn the_home_does_not_claim_it_can_delete_a_calendar() {
    // MKCALENDAR creates one; nothing removes one -- DELETE is implemented
    // for objects only. `unbind` here would be a promise the handlers do not
    // keep, and a client that believed it would offer a delete that 405s.
    let app = app().await;
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-privilege-set/></d:prop></d:propfind>"#;
    let (status, xml) = send(&app, "PROPFIND", "/calendars/alice/", "0", body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(xml.contains("<D:bind/>"), "{xml}");
    assert!(!xml.contains("<D:unbind/>"), "{xml}");
}

#[tokio::test]
async fn the_collations_are_advertised_and_held_to() {
    let app = app().await;
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><c:supported-collation-set/></d:prop></d:propfind>"#;
    let (status, xml) = send(&app, "PROPFIND", "/calendars/alice/work/", "0", body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    for collation in ["i;ascii-casemap", "i;octet", "i;unicode-casemap"] {
        assert!(xml.contains(collation), "{collation}: {xml}");
    }

    // And a collation outside that set is refused rather than approximated.
    // Answering under a different collation returns rows the client meant to
    // exclude, with nothing in the response to say the question changed.
    let query = r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:getetag/></d:prop>
  <c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT">
    <c:prop-filter name="SUMMARY">
      <c:text-match collation="i;klingon">x</c:text-match>
    </c:prop-filter></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#;
    let (status, xml) = send(&app, "REPORT", "/calendars/alice/work/", "1", query).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{xml}");
    assert!(xml.contains("supported-collation"), "{xml}");
}
