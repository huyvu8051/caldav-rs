//! `free-busy-query` (RFC 4791 7.10) over HTTP.
//!
//! The merging itself is unit-tested in `src/freebusy.rs`; what is worth
//! testing here is the part that only exists end to end -- that the report is
//! answered as a calendar body rather than a multistatus, that it reaches
//! every object in the collection rather than one, and that a range the server
//! cannot answer is refused with the condition instead of a bare 400.

mod common;
use common::*;

use axum::http::StatusCode;
use tower::ServiceExt;

/// The seeded calendar already holds `ev1` at 09:00-10:00 on 25 Nov 2026;
/// every event here is placed on that day so one window covers them all.
const DAY: &str = "20261125";

fn event(uid: &str, start: &str, end: &str, extra: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:{DAY}T{start}00Z\r\nDTEND:{DAY}T{end}00Z\r\n\
{extra}SUMMARY:{uid}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

fn query(start: &str, end: &str) -> String {
    let bounds = match (start.is_empty(), end.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!(r#" start="{start}""#),
        (true, false) => format!(r#" end="{end}""#),
        (false, false) => format!(r#" start="{start}" end="{end}""#),
    };
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<C:free-busy-query xmlns:C="urn:ietf:params:xml:ns:caldav">
  <C:time-range{bounds}/>
</C:free-busy-query>"#
    )
}

/// The FREEBUSY period lines, in order, with the prefix stripped.
fn periods(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|l| l.trim().strip_prefix("FREEBUSY:"))
        .map(|p| p.trim().to_string())
        .collect()
}

#[tokio::test]
async fn the_report_answers_a_calendar_not_a_multistatus() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("20261125T000000Z", "20261126T000000Z"),
    )
    .await;

    // 200 and text/calendar, not 207. A client that gets a multistatus here
    // has no VFREEBUSY to read and reports the user as free all day.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("BEGIN:VFREEBUSY"), "{body}");
    assert!(body.contains("END:VFREEBUSY"), "{body}");
    assert!(!body.contains("multistatus"), "{body}");

    // The window that was asked about, echoed back, plus the seeded event.
    assert!(body.contains("DTSTART:20261125T000000Z"), "{body}");
    assert!(body.contains("DTEND:20261126T000000Z"), "{body}");
    assert!(body.contains("DTSTAMP:"), "{body}");
    assert_eq!(
        periods(&body),
        vec!["20261125T090000Z/20261125T100000Z"],
        "{body}"
    );
}

#[tokio::test]
async fn the_content_type_is_text_calendar() {
    let app = app().await;
    let res = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("REPORT")
                .uri("/calendars/alice/work/")
                .header("authorization", AUTH)
                .header("content-type", "application/xml")
                .body(axum::body::Body::from(query(
                    "20261125T000000Z",
                    "20261126T000000Z",
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let ct = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        ct.starts_with("text/calendar"),
        "a VFREEBUSY sent as application/xml is not parsed by any client: {ct}"
    );
}

#[tokio::test]
async fn back_to_back_meetings_in_separate_objects_are_one_period() {
    // The whole point of the merge, end to end. ev1 is 09:00-10:00; this adds
    // 10:00-11:00 and 11:00-12:00 as two further objects, and the answer must
    // be a single 09:00-12:00 period rather than three.
    let app = app().await;
    for (uid, s, e) in [("b", "1000", "1100"), ("c", "1100", "1200")] {
        let (status, _) = put(
            &app,
            &format!("/calendars/alice/work/{uid}.ics"),
            event(uid, s, e, ""),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("20261125T000000Z", "20261126T000000Z"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        periods(&body),
        vec!["20261125T090000Z/20261125T120000Z"],
        "three adjacent meetings are one busy stretch: {body}"
    );
}

#[tokio::test]
async fn a_gap_between_meetings_stays_a_gap() {
    let app = app().await;
    let (status, _) = put(
        &app,
        "/calendars/alice/work/afternoon.ics",
        event("afternoon", "1400", "1500", ""),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("20261125T000000Z", "20261126T000000Z"),
    )
    .await;
    assert_eq!(
        periods(&body),
        vec![
            "20261125T090000Z/20261125T100000Z",
            "20261125T140000Z/20261125T150000Z",
        ],
        "{body}"
    );
}

#[tokio::test]
async fn transparent_and_cancelled_events_are_not_busy() {
    let app = app().await;
    for (uid, extra) in [
        ("free", "TRANSP:TRANSPARENT\r\n"),
        ("off", "STATUS:CANCELLED\r\n"),
    ] {
        let (status, _) = put(
            &app,
            &format!("/calendars/alice/work/{uid}.ics"),
            // Placed in the afternoon so they cannot hide inside ev1.
            event(uid, "1400", "1500", extra),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("20261125T000000Z", "20261126T000000Z"),
    )
    .await;
    assert_eq!(
        periods(&body),
        vec!["20261125T090000Z/20261125T100000Z"],
        "only the seeded event blocks time: {body}"
    );
}

#[tokio::test]
async fn a_recurring_event_is_expanded_across_the_window() {
    let app = app().await;
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:daily\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20261201T090000Z\r\nDTEND:20261201T093000Z\r\n\
RRULE:FREQ=DAILY;COUNT=10\r\nSUMMARY:Standup\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let (status, _) = put(&app, "/calendars/alice/work/daily.ics", ics, &[]).await;
    assert_eq!(status, StatusCode::CREATED);

    // Three days of the ten-day series.
    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("20261201T000000Z", "20261204T000000Z"),
    )
    .await;
    assert_eq!(
        periods(&body),
        vec![
            "20261201T090000Z/20261201T093000Z",
            "20261202T090000Z/20261202T093000Z",
            "20261203T090000Z/20261203T093000Z",
        ],
        "{body}"
    );
}

#[tokio::test]
async fn an_event_overlapping_the_window_edge_is_clipped_to_it() {
    let app = app().await;
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:night\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20261124T220000Z\r\nDTEND:20261125T020000Z\r\n\
SUMMARY:Overnight\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let (status, _) = put(&app, "/calendars/alice/work/night.ics", ics, &[]).await;
    assert_eq!(status, StatusCode::CREATED);

    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("20261125T000000Z", "20261126T000000Z"),
    )
    .await;
    assert_eq!(
        periods(&body),
        vec![
            // Clipped at the window, not reported from 22:00 the day before.
            "20261125T000000Z/20261125T020000Z",
            "20261125T090000Z/20261125T100000Z",
        ],
        "{body}"
    );
}

#[tokio::test]
async fn a_window_with_nothing_in_it_is_still_a_vfreebusy() {
    // "Free all of it" is an answer. An empty body, or a 404, would leave the
    // client unable to distinguish free from broken.
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("20270101T000000Z", "20270102T000000Z"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("BEGIN:VFREEBUSY"), "{body}");
    assert!(periods(&body).is_empty(), "{body}");
}

#[tokio::test]
async fn a_range_with_neither_bound_is_refused_with_the_condition() {
    // RFC 4791 requires at least one bound. A 400 would tell the client only
    // that something was wrong; `valid-filter` tells it what.
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("", ""),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("valid-filter"), "{body}");
}

#[tokio::test]
async fn a_query_with_no_time_range_at_all_is_refused() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        r#"<?xml version="1.0" encoding="utf-8"?>
<C:free-busy-query xmlns:C="urn:ietf:params:xml:ns:caldav"/>"#,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("valid-filter"), "{body}");
}

#[tokio::test]
async fn one_bound_is_enough() {
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("20261125T000000Z", ""),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        periods(&body),
        vec!["20261125T090000Z/20261125T100000Z"],
        "{body}"
    );
}

#[tokio::test]
async fn the_report_does_not_reach_another_calendar() {
    // `personal` is empty; the busy time in `work` must not leak into it.
    let app = app().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/personal/",
        "1",
        &query("20261125T000000Z", "20261126T000000Z"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(periods(&body).is_empty(), "{body}");
}

#[tokio::test]
async fn the_report_requires_credentials() {
    let app = app().await;
    let res = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("REPORT")
                .uri("/calendars/alice/work/")
                .header("content-type", "application/xml")
                .body(axum::body::Body::from(query(
                    "20261125T000000Z",
                    "20261126T000000Z",
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_calendar_advertises_the_report() {
    // A client reads `supported-report-set` before it will send the report at
    // all, so an implementation that is not advertised is never reached.
    let app = app().await;
    let (_, body) = send(
        &app,
        "PROPFIND",
        "/calendars/alice/work/",
        "0",
        r#"<d:propfind xmlns:d="DAV:"><d:prop><d:supported-report-set/></d:prop></d:propfind>"#,
    )
    .await;
    assert!(body.contains("free-busy-query"), "{body}");
}
