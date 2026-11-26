//! Behaviour that `rustical` pins down, re-asserted against this server.
//!
//! `rustical` (lennart-k/rustical) is the other open-source Rust CalDAV
//! server, and the one this project measured itself against before writing
//! anything. Its tests are worth reading for the same reason sabre/dav's are:
//! they record decisions about what a request *means* that the RFCs leave
//! implicit, taken by someone who had to make real clients work.
//!
//! Unlike sabre's `CalendarQueryValidatorTest`, there is no table here to
//! port. rustical's assertions are Rust code calling rustical's own types --
//! `CompFilterElement` structs built by hand, `insta` snapshots of rustical's
//! own XML serialiser, a `TestStoreContext` over SQLite. None of that can be
//! pointed at this server, and none of it may be copied: rustical is
//! AGPL-3.0 and this is MIT/Apache-2.0.
//!
//! So what is borrowed is only the *observation* -- which question each test
//! asks, and what answer it insists on. Every iCalendar object, every query
//! body and every assertion below was written fresh for this file. Each test
//! names the rustical test it learned the question from, so the provenance is
//! checkable without the code having travelled.
//!
//! Four of those questions this server answers differently. They are in
//! `KNOWN_GAPS`, named individually, so the suite stays green while the
//! disagreements stay visible.

mod common;
use common::*;

use axum::body::Body;
use axum::http::StatusCode;
use caldav_rs::dav::filter;
use caldav_rs::ical;

const NS: &str = r#"xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:d="DAV:""#;

/// Where this server disagrees with rustical, with the reason it is this
/// server that looks wrong. Named, never counted -- a number tells you
/// nothing about which one came back.
///
/// * `ascii_casemap_folds_non_ascii` -- `src/dav/filter.rs:391` runs every
///   collation except `i;octet` through `str::to_lowercase`, which folds
///   `Ü`/`ü` as well as `A`/`a`. RFC 4790 9.2 defines `i;ascii-casemap` as
///   folding US-ASCII only, which is exactly what separates it from
///   `i;unicode-casemap`; as written the two are the same function. The error
///   is in the loose direction: a `text-match` under `i;ascii-casemap`
///   returns objects the client's collation excluded.
///
/// * `unrecognised_depth_is_silently_read_as_one` --
///   `src/dav/handlers.rs:89` maps any `Depth` value it does not recognise to
///   `Some(1)`. A client that sent a typo gets a plausible 207 for a request
///   it did not make. RFC 4918 10.2 admits three values; rustical answers 400
///   to everything else.
///
/// * `multiget_discards_hrefs_it_cannot_place` -- `src/dav/handlers.rs:292`
///   reduces the requested hrefs with two `filter_map`s, and both of them
///   drop what they cannot use. An href outside this server's URL layout
///   (`/home/bernard/addressbook/vcf1.vcf`) produces no `<response>` at all,
///   and an omitted href reads to a client as "unchanged, no properties" --
///   the same failure the neighbouring `Response::gone` branch exists to
///   prevent for an href that merely vanished.
///
/// * `multiget_answers_one_href_about_another` -- the same three lines keep
///   only the final path segment of each href, so an href naming a different
///   principal or calendar is looked up in the collection the REPORT was
///   addressed to and answered under *that* collection's href.
///   `/calendars/bob/private/ev1.ics` comes back as
///   `/calendars/alice/work/ev1.ics` carrying alice's ETag. Nothing leaks --
///   the lookup is scoped to the authorised calendar -- but the client is
///   told about a URL it did not ask about and gets no answer for the one it
///   did.
#[allow(dead_code)]
const KNOWN_GAPS: &[&str] = &[
    "ascii_casemap_folds_non_ascii",
    "unrecognised_depth_is_silently_read_as_one",
    "multiget_discards_hrefs_it_cannot_place",
    "multiget_answers_one_href_about_another",
];

// ---------------------------------------------------------------------------
// Filter behaviour. No database: `filter::parse` and `ical::parse_calendar`
// are the whole of what a calendar-query decides with.
// ---------------------------------------------------------------------------

/// A recurring event carrying a VTIMEZONE, which is the shape rustical's
/// filter tests all run against: an object where the thing being filtered is
/// not the only component in the file.
const RECURRING: &str = "BEGIN:VCALENDAR\r\nCALSCALE:GREGORIAN\r\nVERSION:2.0\r\n\
PRODID:-//caldav-rs//test//EN\r\n\
BEGIN:VTIMEZONE\r\nTZID:Europe/Berlin\r\nX-LIC-LOCATION:Europe/Berlin\r\nEND:VTIMEZONE\r\n\
BEGIN:VEVENT\r\nUID:recurring-1\r\nDTSTAMP:20250502T132758Z\r\n\
DTSTART:20250506T070000Z\r\nDTEND:20250506T072500Z\r\nSEQUENCE:2\r\n\
SUMMARY:weekly stuff\r\nTRANSP:OPAQUE\r\n\
RRULE:FREQ=WEEKLY;COUNT=4;INTERVAL=2;BYDAY=TU,TH,SU\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

fn check(query: &str, ics: &str) -> bool {
    let f = filter::parse(query).expect("filter must parse");
    filter::matches(&f, ical::parse_calendar(ics).as_ref())
}

/// From rustical's `test_comp_filter_matching`, first and second cases.
///
/// Two ways a filter can fail to select a VCALENDAR that is plainly there:
/// by asking for its *absence*, and by asking for a child component it does
/// not contain. The second is the one worth guarding -- a server that
/// evaluates a nested comp-filter against the wrong component answers VTODO
/// queries with events.
#[test]
fn a_filter_can_ask_for_absence_and_for_the_wrong_child() {
    let not_defined = format!(
        r#"<c:calendar-query {NS}><c:filter>
        <c:comp-filter name="VCALENDAR"><c:is-not-defined/></c:comp-filter>
        </c:filter></c:calendar-query>"#
    );
    assert!(
        !check(&not_defined, RECURRING),
        "the object is a VCALENDAR, so a filter wanting none must not match"
    );

    let wants_todo = format!(
        r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
        <c:comp-filter name="VTODO"/></c:comp-filter></c:filter></c:calendar-query>"#
    );
    assert!(
        !check(&wants_todo, RECURRING),
        "there is no VTODO in this object"
    );

    let wants_event = format!(
        r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
        <c:comp-filter name="VEVENT"/></c:comp-filter></c:filter></c:calendar-query>"#
    );
    assert!(check(&wants_event, RECURRING), "there is a VEVENT");
}

/// From rustical's `test_comp_filter_matching`, fourth case.
///
/// A prop-filter directly under the VCALENDAR comp-filter is about
/// VCALENDAR's own properties -- VERSION, PRODID, CALSCALE -- not the
/// event's. It is easy to implement a filter that only ever looks at
/// components and silently passes every condition at this level, which makes
/// the query looser than asked rather than failing visibly.
#[test]
fn prop_filters_apply_at_the_vcalendar_level_too() {
    let q = format!(
        r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
        <c:prop-filter name="VERSION"><c:text-match>2.0</c:text-match></c:prop-filter>
        <c:prop-filter name="X-NOT-HERE"><c:is-not-defined/></c:prop-filter>
        <c:comp-filter name="VEVENT">
          <c:prop-filter name="SUMMARY"><c:text-match>weekly</c:text-match></c:prop-filter>
        </c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#
    );
    assert!(check(&q, RECURRING));

    // And the same filter with a VERSION that is not there must fail, or the
    // condition above was never consulted.
    let q = format!(
        r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
        <c:prop-filter name="VERSION"><c:text-match>1.0</c:text-match></c:prop-filter>
        </c:comp-filter></c:filter></c:calendar-query>"#
    );
    assert!(!check(&q, RECURRING), "VERSION is 2.0, not 1.0");
}

/// From rustical's `test_match_timezone`.
///
/// VTIMEZONE is a component like any other as far as a filter is concerned,
/// and a client looking for objects in a particular zone filters on its TZID.
/// A server that treats VTIMEZONE as infrastructure to be skipped over
/// answers that query with nothing at all.
#[test]
fn a_comp_filter_can_name_vtimezone_and_match_its_tzid() {
    let q = |needle: &str| {
        format!(
            r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
            <c:comp-filter name="VTIMEZONE"><c:prop-filter name="TZID">
            <c:text-match collation="i;ascii-casemap">{needle}</c:text-match>
            </c:prop-filter></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#
        )
    };
    assert!(check(&q("Europe/Berlin"), RECURRING));
    assert!(!check(&q("America/New_York"), RECURRING));
}

/// From rustical's `test_comp_filter_time_range`.
///
/// `COUNT=4;INTERVAL=2;BYDAY=TU,TH,SU` is a recurrence set whose last
/// occurrence is two weeks past DTSTART and whose members are not evenly
/// spaced. A time-range has to expand it; comparing the window against
/// DTSTART alone gets the first question right and the second wrong.
#[test]
fn a_time_range_is_answered_from_the_whole_recurrence_set() {
    let q = |start: &str, end: &str| {
        format!(
            r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
            <c:comp-filter name="VEVENT"><c:time-range start="{start}" end="{end}"/>
            </c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#
        )
    };
    assert!(
        check(&q("20250401T000000Z", "20250801T000000Z"), RECURRING),
        "the recurrence set lies inside this window"
    );
    assert!(
        !check(&q("20240401T000000Z", "20240801T000000Z"), RECURRING),
        "a year before DTSTART, and COUNT=4 means it never reaches here"
    );
    // The occurrence that proves expansion happened: a window holding only
    // the fourth instance, a fortnight and a day past DTSTART.
    assert!(
        check(&q("20250519T000000Z", "20250521T000000Z"), RECURRING),
        "the fourth occurrence falls on 2025-05-20"
    );
}

/// From rustical's `test_collation` (crates/dav/src/xml/text_match.rs).
///
/// RFC 4790 gives `i;ascii-casemap`, `i;unicode-casemap` and `i;octet` three
/// different answers to the same question, and the German `ü` is what
/// separates them: ASCII casemap folds `A`-`Z` and nothing else, so it must
/// *not* equate `Ü` with `ü`; unicode casemap must; octet folds nothing.
///
/// This server collapses the first two -- see `KNOWN_GAPS`
/// `ascii_casemap_folds_non_ascii` -- so the one row that distinguishes them
/// is asserted in the direction this server actually answers, with the
/// correct answer recorded beside it.
#[test]
fn collations_are_three_different_questions() {
    let summary = |s: &str| {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:c1\r\n\
DTSTART:20260115T090000Z\r\nDTEND:20260115T100000Z\r\nSUMMARY:{s}\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    };
    let q = |collation: &str, needle: &str| {
        format!(
            r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
            <c:comp-filter name="VEVENT"><c:prop-filter name="SUMMARY">
            <c:text-match collation="{collation}">{needle}</c:text-match>
            </c:prop-filter></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#
        )
    };

    // i;octet folds nothing, so a case difference anywhere is a miss.
    assert!(!check(&q("i;octet", "GrüN"), &summary("grün")));
    assert!(check(&q("i;octet", "grün"), &summary("grün")));

    // i;unicode-casemap folds the whole repertoire.
    assert!(check(&q("i;unicode-casemap", "GrÜN"), &summary("grün")));

    // i;ascii-casemap folds the ASCII letters, so `G`/`g` and `N`/`n` match
    // and the `ü` has to agree exactly.
    assert!(check(&q("i;ascii-casemap", "GrüN"), &summary("grün")));

    // KNOWN GAP `ascii_casemap_folds_non_ascii`: the correct answer under
    // i;ascii-casemap is `false` -- `Ü` is not an ASCII letter and does not
    // fold to `ü`. This server answers `true`, because every non-octet
    // collation goes through `str::to_lowercase`.
    let ascii_casemap_folds_non_ascii = check(&q("i;ascii-casemap", "GrÜN"), &summary("grünsd"));
    assert!(
        ascii_casemap_folds_non_ascii,
        "if this now fails, the gap is fixed: assert `!` and drop it from KNOWN_GAPS"
    );

    // The default collation is i;ascii-casemap, so an absent attribute must
    // behave as the row above does.
    let default = format!(
        r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
        <c:comp-filter name="VEVENT"><c:prop-filter name="SUMMARY">
        <c:text-match>GRÜN</c:text-match>
        </c:prop-filter></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#
    );
    assert_eq!(
        check(&default, &summary("grünsd")),
        ascii_casemap_folds_non_ascii,
        "an omitted collation must mean i;ascii-casemap, whatever that resolves to"
    );
}

// ---------------------------------------------------------------------------
// HTTP behaviour. These need the Postgres harness in `common`.
// ---------------------------------------------------------------------------

/// From rustical's `test_put_invalid` (tests/.../calendar_put.rs).
///
/// `RRULE:UNTIL=123` parses as iCalendar -- it is a well-formed content line
/// -- and is nonsense as a recurrence rule. Accepting it stores an event
/// whose occurrences the server can never expand, so it is simply absent from
/// every time-range query afterwards, with nothing anywhere saying why.
#[tokio::test]
async fn a_recurrence_rule_the_server_cannot_expand_is_refused() {
    let app = app().await;
    let (status, body) = put_raw(
        &app,
        "/calendars/alice/work/bad-rrule.ics",
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//caldav-rs//test//EN\r\n\
BEGIN:VEVENT\r\nUID:bad-rrule\r\nDTSTAMP:20260101T000000Z\r\n\
DTSTART:20260714T170000Z\r\nDTEND:20260715T040000Z\r\nRRULE:UNTIL=123\r\n\
SUMMARY:Bastille Day Party\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("valid-calendar-data"), "{body}");
}

/// From rustical's `test_put_thunderbird`, and the comment above it.
///
/// Thunderbird writes VTIMEZONE sub-components whose RRULE carries a
/// floating `UNTIL` against a floating DTSTART, which strict parsers reject.
/// rustical accepts them deliberately: the rule is invalid, the client is
/// common, and refusing the PUT loses the user's event over a timezone
/// definition the server never evaluates.
///
/// This server reaches the same place by a different route -- `validate_object`
/// checks the recurrence of the top-level components only, and VTIMEZONE is
/// filtered out before that loop (`src/ical.rs:415`). Worth pinning, because
/// a later change that starts validating every nested component would break
/// every Thunderbird user and pass every other test here.
#[tokio::test]
async fn a_broken_rrule_inside_a_vtimezone_does_not_lose_the_event() {
    let app = app().await;
    let ics = "BEGIN:VCALENDAR\r\nPRODID:-//Mozilla.org/NONSGML Mozilla Calendar V1.1//EN\r\n\
VERSION:2.0\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Berlin\r\n\
BEGIN:DAYLIGHT\r\nTZOFFSETTO:+020000\r\nTZOFFSETFROM:+010000\r\n\
TZNAME:Europe/Berlin(DST)\r\nDTSTART:19170416T020000\r\n\
RRULE:FREQ=YEARLY;BYMONTH=4;BYDAY=3MO;UNTIL=19180415T020000\r\nEND:DAYLIGHT\r\n\
BEGIN:STANDARD\r\nTZOFFSETTO:+010000\r\nTZOFFSETFROM:+020000\r\n\
TZNAME:Europe/Berlin(STD)\r\nDTSTART:19170917T030000\r\n\
RRULE:FREQ=YEARLY;BYMONTH=9;BYDAY=3MO;UNTIL=19180916T030000\r\nEND:STANDARD\r\n\
END:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:thunderbird-1\r\nDTSTAMP:20260101T000000Z\r\n\
DTSTART;TZID=Europe/Berlin:20260115T090000\r\n\
DTEND;TZID=Europe/Berlin:20260115T100000\r\nSUMMARY:Zeitzone\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

    let (status, _) = put(&app, "/calendars/alice/work/tbird.ics", ics, &[]).await;
    assert_eq!(status, StatusCode::CREATED);

    // And it comes back as it went in: the server stores the bytes, so a
    // client comparing what it wrote against what it reads finds them equal.
    let (status, body) = request(
        &app,
        "GET",
        "/calendars/alice/work/tbird.ics",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, ics);
}

/// From rustical's `test_put_special_characters`.
///
/// A client is free to name a resource `nice,evänt.ics`, and the href it
/// later sends back is the percent-encoded form. The round trip has to land
/// on the same row, and the body has to be returned byte for byte -- a server
/// that re-serialises the iCalendar it stored hands back something the client
/// cannot match against its own copy.
#[tokio::test]
async fn a_percent_encoded_href_round_trips_to_the_same_bytes() {
    let app = app().await;
    let ics = ics("spezial-1", "Yeet");
    let href = "/calendars/alice/work/nice%2Cev%C3%A4nt.ics";

    let (status, _) = put(&app, href, ics.clone(), &[]).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = request(&app, "GET", href, &[], Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, ics, "GET must return exactly what PUT stored");

    // And the href the server reports is the one the client can ask for
    // again, not a decoded form it would have to re-encode itself.
    let (status, listing) = send(
        &app,
        "PROPFIND",
        "/calendars/alice/work/",
        "1",
        PROPFIND_ETAG,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        listing.contains("nice%2Cev%C3%A4nt.ics"),
        "listing should name the object in encoded form:\n{listing}"
    );
}

/// From rustical's `test_rfc4791_5_3_2`, last request.
///
/// A calendar-multiget may name an href outside the collection it is
/// addressed to -- rustical's case sends an addressbook URL to a calendar.
/// The report still succeeds; the foreign href is reported inside the
/// multistatus. Answering 400 for the whole REPORT loses the hrefs that were
/// fine, and silently dropping one leaves the client holding a stale copy
/// forever -- an absent `<response>` reads as "still there, no properties".
///
/// This server gets the surviving href right and loses the other two ways.
/// See `KNOWN_GAPS` `multiget_discards_hrefs_it_cannot_place` and
/// `multiget_answers_one_href_about_another`.
#[tokio::test]
async fn a_multiget_href_outside_this_collection_is_mishandled() {
    let app = app().await;
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-multiget xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:d="DAV:">
  <d:prop><d:getetag/></d:prop>
  <d:href>/calendars/alice/work/ev1.ics</d:href>
  <d:href>/home/bernard/addressbook/vcf1.vcf</d:href>
</c:calendar-multiget>"#;

    let (status, xml) = send(&app, "REPORT", "/calendars/alice/work/", "1", body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{xml}");
    assert!(xml.contains("/calendars/alice/work/ev1.ics"), "{xml}");

    // KNOWN GAP `multiget_discards_hrefs_it_cannot_place`: the href should
    // come back with a 404 status, the way `gone.ics` does in
    // `tests/discovery.rs`. It comes back not at all.
    assert!(
        !xml.contains("vcf1.vcf"),
        "if this now fails, the gap is fixed: assert the href and a 404, \
         and drop it from KNOWN_GAPS\n{xml}"
    );

    // KNOWN GAP `multiget_answers_one_href_about_another`: an href under a
    // different principal and calendar is answered from *this* calendar,
    // under this calendar's href. The correct answer names bob's href and
    // reports 404 -- alice cannot see bob's calendar, and this object is not
    // in it either way.
    let body = r#"<c:calendar-multiget xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:d="DAV:">
  <d:prop><d:getetag/></d:prop>
  <d:href>/calendars/bob/private/ev1.ics</d:href>
</c:calendar-multiget>"#;
    let (status, xml) = send(&app, "REPORT", "/calendars/alice/work/", "1", body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{xml}");
    assert!(
        xml.contains("/calendars/alice/work/ev1.ics") && !xml.contains("/calendars/bob/"),
        "if this now fails, the gap is fixed: assert bob's href with a 404, \
         and drop it from KNOWN_GAPS\n{xml}"
    );
}

/// From rustical's `test_depth_header` and `test_invalid_depth_header`
/// (crates/dav/src/header/depth.rs).
///
/// `0`, `1` and `infinity` are the three values RFC 4918 10.2 defines, and
/// `infinity` is case-insensitive. Anything else is a malformed request.
///
/// This server refuses infinity with 403 `propfind-finite-depth` rather than
/// answering it, which is its own deliberate choice and not a disagreement --
/// rustical's header parser accepts the value and decides later. The
/// disagreement is the fourth case; see `KNOWN_GAPS`
/// `unrecognised_depth_is_silently_read_as_one`.
#[tokio::test]
async fn the_depth_header_admits_three_values() {
    let app = app().await;
    let at = |depth: &'static str| {
        let app = app.router.clone();
        async move {
            send(
                &app,
                "PROPFIND",
                "/calendars/alice/work/",
                depth,
                PROPFIND_ETAG,
            )
            .await
        }
    };

    assert_eq!(at("0").await.0, StatusCode::MULTI_STATUS);
    assert_eq!(at("1").await.0, StatusCode::MULTI_STATUS);

    for spelling in ["infinity", "Infinity"] {
        let (status, body) = at(spelling).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("propfind-finite-depth"), "{body}");
    }

    // KNOWN GAP `unrecognised_depth_is_silently_read_as_one`: the correct
    // answer is 400. This server reads an unrecognised Depth as `1` and
    // answers the request the client did not send.
    let (status, _) = at("asldkj").await;
    assert_eq!(
        status,
        StatusCode::MULTI_STATUS,
        "if this now fails, the gap is fixed: assert BAD_REQUEST and drop it from KNOWN_GAPS"
    );
}

/// From rustical's `parse_calendar_object` (crates/ical/tests).
///
/// Two VEVENTs in one resource sharing a UID, the second carrying a
/// RECURRENCE-ID, are a recurring event and an override of one occurrence --
/// RFC 4791 4.1's one exception to one-component-per-resource. Refusing it as
/// a duplicate UID is the obvious way to get this wrong, and it makes every
/// client that has ever moved a single instance of a meeting unable to save.
#[tokio::test]
async fn a_recurrence_override_may_share_the_masters_uid() {
    let app = app().await;
    let ics = "BEGIN:VCALENDAR\r\nPRODID:-//caldav-rs//test//EN\r\nVERSION:2.0\r\n\
BEGIN:VEVENT\r\nUID:weekly-2\r\nSUMMARY:Weekly Meeting\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20261206T120000Z\r\nDTEND:20261206T130000Z\r\n\
RRULE:FREQ=WEEKLY\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:weekly-2\r\nSUMMARY:Weekly Meeting\r\n\
RECURRENCE-ID:20261213T120000Z\r\nDTSTAMP:20260101T000000Z\r\n\
DTSTART:20261213T130000Z\r\nDTEND:20261213T140000Z\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";

    let (status, _) = put(&app, "/calendars/alice/work/weekly.ics", ics, &[]).await;
    assert_eq!(status, StatusCode::CREATED);

    // Two UIDs in one resource is the case that must still be refused, or the
    // check above was simply not happening.
    let (status, body) = put_raw(
        &app,
        "/calendars/alice/work/two-uids.ics",
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\n\
DTSTAMP:20260101T000000Z\r\nDTSTART:20261206T120000Z\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:two\r\nDTSTAMP:20260101T000000Z\r\n\
DTSTART:20261207T120000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("valid-calendar-object-resource"), "{body}");
}
