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
//! `expect: null` and are counted as unscored rather than guessed at.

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
        let parsed = ical::parse(ics);
        let got = filter::matches(&f, ics, parsed.as_ref());
        if got != expect {
            failures.push(format!("{source}: expected {expect}, got {got}"));
        }
    }

    assert!(scored >= 80, "only {scored} scored cases");

    // The rows this server is known to get wrong, listed individually rather
    // than counted. A count lets one regression hide behind one fix; naming
    // them means a new disagreement fails the test and a repaired one fails
    // it too, until it is struck off here.
    //
    // They are four gaps, not twenty-six separate bugs:
    //
    //   nested comp-filter   `<comp-filter VALARM>` inside VEVENT never
    //                        matches -- ical::parse models one component and
    //                        match_comp compares the subfilter's name against
    //                        that same component's kind.
    //   param-filter         ignored entirely, so DTSTART;VALUE=DATE cannot
    //                        be filtered on.
    //   VTODO time-range     RFC 4791 9.9 is a six-row table over DTSTART,
    //                        DUE, DURATION, COMPLETED and CREATED; this
    //                        server applies the VEVENT rule to VTODO.
    //   VALARM time-range    alarm trigger times are not computed at all.
    const KNOWN_GAPS: &[&str] = &[
        "blob2/filter5",
        "blob2/filter10",
        "blob3/filter12",
        "blob3/filter14",
        "blob3/filter15",
        "blob3/filter17",
        "blob2/filter19",
        "blob12/filter24",
        "blob13/filter24",
        "blob13/filter26",
        "blob14/filter24",
        "blob15/filter24",
        "blob15/filter25",
        "blob15/filter26",
        "blob16/filter24",
        "blob16/filter25",
        "blob16/filter26",
        "blob3/filter30",
        "blob21/filter31",
        "blob22/filter31",
        "blob23/filter31",
        "blob24/filter31",
        "blob25/filter31",
        "blob26/filter31",
        "blob27/filter33",
        "blob29/filter31",
    ];

    let unexpected: Vec<&String> = failures
        .iter()
        .filter(|f| {
            let case = f.split(':').next().unwrap_or("");
            !KNOWN_GAPS.contains(&case)
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "{} sabre cases disagree beyond the known gaps:\n  {}",
        unexpected.len(),
        unexpected
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );

    let fixed: Vec<&&str> = KNOWN_GAPS
        .iter()
        .filter(|g| !failures.iter().any(|f| f.starts_with(&format!("{g}:"))))
        .collect();
    assert!(
        fixed.is_empty(),
        "{} known gaps now pass -- strike them off KNOWN_GAPS:\n  {fixed:?}",
        fixed.len()
    );
}
