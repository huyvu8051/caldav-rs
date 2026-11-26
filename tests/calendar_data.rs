//! `<C:calendar-data>` and its children, over a real REPORT.
//!
//! The unit tests in `src/ical.rs` prove the rendering. These prove the
//! plumbing, which is where this feature was broken: the element was
//! recognised as a requested property and the whole stored object was
//! returned, so every modifier inside it was parsed by the client, sent, and
//! discarded on arrival. A request that is answered 200 with the wrong bytes
//! is worse than one that fails, because nothing anywhere says so.

mod common;
use common::*;

use axum::http::StatusCode;

/// A weekly series with one moved instance, under `/calendars/alice/work/`.
const SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Example//EN\r\n\
BEGIN:VEVENT\r\nUID:series\r\nDTSTAMP:20260101T000000Z\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=4\r\nSUMMARY:Standup\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:series\r\nDTSTAMP:20260101T000000Z\r\n\
RECURRENCE-ID:20260119T090000Z\r\nDTSTART:20260119T140000Z\r\nDTEND:20260119T150000Z\r\n\
SUMMARY:Standup moved\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

/// A calendar-query over the whole collection, with whatever `<calendar-data>`
/// body the test is about.
fn query(calendar_data: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:D="DAV:">
  <D:prop><D:getetag/>{calendar_data}</D:prop>
  <C:filter><C:comp-filter name="VCALENDAR">
    <C:comp-filter name="VEVENT"/>
  </C:comp-filter></C:filter></C:calendar-query>"#
    )
}

/// The `<C:calendar-data>` text of the one response that is not the seeded
/// object. Entity-decoded, since the body carries it escaped.
fn series_data(body: &str) -> String {
    let block = body
        .split("<D:response>")
        .find(|r| r.contains("series.ics"))
        .unwrap_or_else(|| panic!("no response for series.ics in {body}"));
    let start = block
        .find("<C:calendar-data>")
        .map(|i| i + 17)
        .unwrap_or_else(|| panic!("no calendar-data in {block}"));
    let end = block[start..].find("</C:calendar-data>").unwrap() + start;
    block[start..end]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

async fn seeded() -> TestDb {
    let app = app().await;
    let (status, _) = put(&app, "/calendars/alice/work/series.ics", SERIES, &[]).await;
    assert_eq!(status, StatusCode::CREATED);
    app
}

#[tokio::test]
async fn a_bare_calendar_data_still_returns_the_stored_bytes() {
    // The guarantee the rest of this feature must not cost: a client that
    // asks for no modifiers gets what it wrote, formatting and all.
    let app = seeded().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query("<C:calendar-data/>"),
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(series_data(&body), SERIES);
}

#[tokio::test]
async fn expand_returns_one_component_per_instance() {
    let app = seeded().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query(
            r#"<C:calendar-data>
                 <C:expand start="20260105T000000Z" end="20260120T000000Z"/>
               </C:calendar-data>"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    let data = series_data(&body);

    // The 5th, the 12th, and the 19th as moved by its override.
    assert_eq!(data.matches("BEGIN:VEVENT").count(), 3, "{data}");
    assert!(data.contains("RECURRENCE-ID:20260105T090000Z"), "{data}");
    assert!(data.contains("DTSTART:20260112T090000Z"), "{data}");
    assert!(data.contains("DTEND:20260112T100000Z"), "{data}");
    assert!(data.contains("SUMMARY:Standup moved"), "{data}");
    // 20260126 is the fourth occurrence, outside the window.
    assert!(!data.contains("20260126"), "{data}");
    // RFC 4791 9.6.5: the rules that generated these must not come with them.
    assert!(!data.contains("RRULE"), "{data}");
}

#[tokio::test]
async fn limit_recurrence_set_keeps_the_rule_and_drops_far_overrides() {
    let app = seeded().await;
    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query(
            r#"<C:calendar-data>
                 <C:limit-recurrence-set start="20260105T000000Z" end="20260113T000000Z"/>
               </C:calendar-data>"#,
        ),
    )
    .await;
    let data = series_data(&body);
    // The master survives whole -- the client expands it itself.
    assert!(
        data.contains("RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=4"),
        "{data}"
    );
    assert_eq!(data.matches("BEGIN:VEVENT").count(), 1, "{data}");
    assert!(!data.contains("Standup moved"), "{data}");
}

#[tokio::test]
async fn limit_recurrence_set_keeps_an_override_in_range() {
    let app = seeded().await;
    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query(
            r#"<C:calendar-data>
                 <C:limit-recurrence-set start="20260119T000000Z" end="20260120T000000Z"/>
               </C:calendar-data>"#,
        ),
    )
    .await;
    let data = series_data(&body);
    assert_eq!(data.matches("BEGIN:VEVENT").count(), 2, "{data}");
    assert!(data.contains("Standup moved"), "{data}");
}

#[tokio::test]
async fn partial_retrieval_sends_only_what_was_named() {
    // The request shape out of RFC 4791 7.8.1, which is what clients send
    // when they are populating a month view and do not want descriptions and
    // attachments with it.
    let app = seeded().await;
    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query(
            r#"<C:calendar-data>
                 <C:comp name="VCALENDAR">
                   <C:prop name="VERSION"/>
                   <C:comp name="VEVENT">
                     <C:prop name="UID"/>
                     <C:prop name="DTSTART"/>
                   </C:comp>
                 </C:comp>
               </C:calendar-data>"#,
        ),
    )
    .await;
    let data = series_data(&body);
    assert!(data.contains("VERSION:2.0"), "{data}");
    assert!(data.contains("UID:series"), "{data}");
    assert!(data.contains("DTSTART:20260105T090000Z"), "{data}");
    assert!(!data.contains("SUMMARY"), "{data}");
    assert!(!data.contains("PRODID"), "{data}");
    assert!(!data.contains("RRULE"), "{data}");
}

#[tokio::test]
async fn allprop_inside_a_comp_means_every_property_of_it() {
    let app = seeded().await;
    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query(
            r#"<C:calendar-data>
                 <C:comp name="VCALENDAR">
                   <C:comp name="VEVENT"><C:allprop/></C:comp>
                 </C:comp>
               </C:calendar-data>"#,
        ),
    )
    .await;
    let data = series_data(&body);
    assert!(data.contains("SUMMARY:Standup"), "{data}");
    assert!(
        data.contains("RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=4"),
        "{data}"
    );
    // VCALENDAR itself named no properties, so it keeps none.
    assert!(!data.contains("VERSION:2.0"), "{data}");
}

#[tokio::test]
async fn multiget_honours_the_modifiers_too() {
    // The same `<calendar-data>` element reaches a different report, and a
    // client that uses multiget for its detail view would otherwise get the
    // unexpanded object from exactly one of the two paths.
    let app = seeded().await;
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-multiget xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:D="DAV:">
  <D:prop><D:getetag/>
    <C:calendar-data><C:expand start="20260105T000000Z" end="20260113T000000Z"/></C:calendar-data>
  </D:prop>
  <D:href>/calendars/alice/work/series.ics</D:href>
</C:calendar-multiget>"#;
    let (status, out) = send(&app, "REPORT", "/calendars/alice/work/", "1", body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    let data = series_data(&out);
    assert_eq!(data.matches("BEGIN:VEVENT").count(), 2, "{data}");
    assert!(data.contains("RECURRENCE-ID:20260112T090000Z"), "{data}");
}

#[tokio::test]
async fn sync_collection_honours_the_modifiers_too() {
    let app = seeded().await;
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:sync-token/><D:sync-level>1</D:sync-level>
  <D:prop><D:getetag/>
    <C:calendar-data><C:comp name="VCALENDAR"><C:comp name="VEVENT">
      <C:prop name="UID"/></C:comp></C:comp></C:calendar-data>
  </D:prop></D:sync-collection>"#;
    let (status, out) = send(&app, "REPORT", "/calendars/alice/work/", "1", body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    let data = series_data(&out);
    assert!(data.contains("UID:series"), "{data}");
    assert!(!data.contains("SUMMARY"), "{data}");
}

#[tokio::test]
async fn limit_freebusy_set_leaves_an_object_that_has_no_vfreebusy_alone() {
    // The trimming itself is unit-tested in `src/ical.rs`, because it cannot
    // be reached from here: see the test below for why. What this pins is
    // that asking for it over ordinary events is harmless rather than
    // destructive -- an element the server half-understood could easily
    // return an empty object instead.
    let app = seeded().await;
    let (status, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query(
            r#"<C:calendar-data>
                 <C:limit-freebusy-set start="20260105T000000Z" end="20260113T000000Z"/>
               </C:calendar-data>"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(series_data(&body), SERIES);
}

#[tokio::test]
async fn a_stored_vfreebusy_is_refused_at_put_which_is_why_the_above_cannot_be_end_to_end() {
    // `limit-freebusy-set` trims FREEBUSY periods in a VFREEBUSY the client
    // has *stored*. This server has no way to hold one: `ical::parse` looks
    // for a VEVENT, VTODO or VJOURNAL to index the row on and finds none, so
    // PUT refuses the object outright. The limiting code is written and
    // tested at the `render` level so that it is correct the day that
    // changes, and this test is here to fail when it does -- at which point
    // the end-to-end test becomes writable and should be written.
    let app = app().await;
    let vfreebusy = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VFREEBUSY\r\nUID:fb\r\n\
DTSTART:20260105T000000Z\r\nDTEND:20260108T000000Z\r\n\
FREEBUSY;FBTYPE=BUSY:20260105T090000Z/PT1H\r\nEND:VFREEBUSY\r\nEND:VCALENDAR\r\n";
    let (status, body) = put_raw(&app, "/calendars/alice/work/fb.ics", vfreebusy, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("valid-calendar-object-resource"), "{body}");
}

#[tokio::test]
async fn the_response_carries_no_modifier_elements_of_its_own() {
    // `parse_report_props` returns only the direct children of `<prop>`, and
    // this is what that contract is protecting: an `<expand/>` counted as a
    // requested property would come back as an element in the propstat.
    let app = seeded().await;
    let (_, body) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &query(
            r#"<C:calendar-data>
                 <C:expand start="20260105T000000Z" end="20260113T000000Z"/>
               </C:calendar-data>"#,
        ),
    )
    .await;
    assert!(!body.contains("<C:expand"), "{body}");
    assert!(!body.contains("404 Not Found"), "{body}");
}
