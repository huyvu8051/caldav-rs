//! sabre/dav's calendar-query data table, run against this server's filter.
//!
//! sabre/dav is the CalDAV implementation most other clients were tested
//! against, and `CalendarQueryValidatorTest` is where it pins down what a
//! filter means: eighty-odd (iCalendar, filter, expected) rows covering
//! comp/prop/param nesting, is-not-defined, text-match with collations and
//! negation, and the time-range rules for VEVENT and VTODO -- including the
//! VTODO cases RFC 4791 spells out in a table and almost nobody implements.
//!
//! Its tests are PHPUnit against PHP classes, so they cannot be pointed at an
//! HTTP server. What ports is the data. `tests/fixtures/sabre_calendar_query.json`
//! is generated from that file (BSD-3-Clause, fruux GmbH) by
//! `tests/fixtures/port_sabre.py`: each row becomes the iCalendar object, the
//! equivalent calendar-query XML, and the expected outcome.
//!
//! Five rows expect sabre's validator to *throw* -- it rejects a VCARD handed
//! to a calendar filter. This server has no equivalent, so they carry
//! `expect: null` and are counted as unscored rather than guessed at. The
//! other 83 are held exactly.

use caldav_rs::dav::filter;
use caldav_rs::ical;

#[test]
fn sabre_calendar_query_table() {
    // serde_json::Value rather than a derived struct: the fixture has four
    // flat fields and pulling in serde_derive for them is not a trade.
    let raw = include_str!("fixtures/sabre_calendar_query.json");
    let cases: Vec<serde_json::Value> = serde_json::from_str(raw).expect("fixture must parse");
    assert!(cases.len() > 80, "fixture looks truncated: {}", cases.len());

    let mut failures = Vec::new();
    let mut scored = 0;
    for case in &cases {
        let source = case["source"].as_str().unwrap_or("?");
        let Some(expect) = case["expect"].as_bool() else {
            continue;
        };
        scored += 1;
        let ics = case["ical"].as_str().expect("ical");
        let query = case["query"].as_str().expect("query");

        let Some(f) = filter::parse(query) else {
            failures.push(format!("{source}: filter did not parse"));
            continue;
        };
        let parsed = ical::parse_calendar(ics);
        let got = filter::matches(&f, parsed.as_ref());
        if got != expect {
            failures.push(format!("{source}: expected {expect}, got {got}"));
        }
    }

    assert!(scored >= 80, "only {scored} scored cases");

    // No exceptions list. There was one -- 26 rows, four gaps: nested
    // comp-filters never matched, param-filters were ignored, VTODO used the
    // VEVENT time-range rule, and VALARM triggers were not computed. All four
    // are fixed, so the table is held exactly, and any row that stops
    // agreeing fails here.
    assert!(
        failures.is_empty(),
        "{} of {scored} sabre rows disagree:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}
