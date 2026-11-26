//! `free-busy-query` (RFC 4791 7.10): which parts of a window are already
//! spoken for, without saying by what.
//!
//! The report answers a single `VFREEBUSY` rather than a multistatus, because
//! the question is about the *collection's* time, not about any object in it.
//! That is also why nothing here reports an href: a client asking when someone
//! is free has no business learning the UIDs of the meetings that make them
//! busy, and a free-busy answer is routinely shown to people who cannot read
//! the calendar itself.

use chrono::{DateTime, Utc};

use crate::dav::filter::TimeRange;
use crate::ical::{self, Component};

/// A half-open busy interval, `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// The `<C:time-range>` out of a `<C:free-busy-query>`.
///
/// Deliberately not `filter::parse`: that one only notices a time-range inside
/// a `<C:filter>`, and a free-busy query has no filter element at all. Feeding
/// this body to it returns `None`, which would be reported as a missing filter
/// -- a confusing answer to a request that is perfectly well formed.
pub fn parse_request(body: &str) -> Option<TimeRange> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(true);

    let mut in_query = false;
    loop {
        // A self-closing `<C:time-range/>` raises `Empty`, never `Start`.
        // Matching only `Start` is how the bounds silently went missing.
        let e = match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => e,
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => continue,
        };
        match crate::dav::filter::local_name(e.name().as_ref()).as_str() {
            "free-busy-query" => in_query = true,
            "time-range" if in_query => {
                return Some(TimeRange {
                    start: crate::dav::filter::parse_stamp(&crate::dav::filter::attr(&e, "start")),
                    end: crate::dav::filter::parse_stamp(&crate::dav::filter::attr(&e, "end")),
                });
            }
            _ => {}
        }
    }
    None
}

/// Does this component block time?
///
/// RFC 4791 7.10 counts only VEVENT, and only the ones that actually occupy
/// their slot. The two exclusions are the ones that bite: a `TRANSP:TRANSPARENT`
/// event is on the calendar precisely so that it does *not* block -- that is
/// what "show as free" means in every client -- and a `STATUS:CANCELLED` event
/// is one that is not happening. Counting either makes a person look busy at a
/// time they offered you, which is the one error a free-busy report must not
/// make.
fn is_busy(c: &Component) -> bool {
    if !c.kind.eq_ignore_ascii_case("VEVENT") {
        return false;
    }
    if let Some(t) = c.prop("TRANSP") {
        if t.value.trim().eq_ignore_ascii_case("TRANSPARENT") {
            return false;
        }
    }
    if let Some(s) = c.prop("STATUS") {
        if s.value.trim().eq_ignore_ascii_case("CANCELLED") {
            return false;
        }
    }
    true
}

/// Every busy interval one component contributes inside `[from, to)`, clipped
/// to the window.
fn periods_of(c: &Component, from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<Period> {
    let Some(start) = c.start else {
        // No DTSTART: cannot be placed in time, so it blocks nothing.
        return Vec::new();
    };
    let span = c.end.unwrap_or(start) - start;

    let starts = match &c.recurrence {
        None => vec![start],
        // The window is opened backwards by the event's own length, or a
        // meeting that began before `from` and is still running at `from`
        // never appears -- and that is exactly the occurrence a client asking
        // "am I free now" cares most about.
        Some(block) => ical::occurrences_in(block, from - span, to),
    };

    starts
        .into_iter()
        .filter_map(|s| clip(s, s + span, from, to))
        .collect()
}

/// `[start, end)` cut down to `[from, to)`, or `None` if nothing is left.
///
/// A zero-length event survives `ical::overlaps` on purpose -- it is *in* the
/// range -- but it occupies no time, so it has no business producing a
/// `FREEBUSY` period. Clipping drops it here without a special case: an empty
/// interval fails `start < end` like any other.
fn clip(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Option<Period> {
    let s = start.max(from);
    let e = end.min(to);
    (s < e).then_some(Period { start: s, end: e })
}

/// The fewest periods covering the same time, in order.
///
/// The comparison here is `<=`, and that is not the same `<` that
/// `ical::overlaps` uses. Both are the half-open convention, applied to
/// different questions. *Selection* asks whether an event touches a window, so
/// an event ending exactly when the window opens is out -- `<` -- or a "today"
/// view grows yesterday's last meeting. *Coalescing* asks whether two busy
/// stretches leave a gap between them, and back-to-back meetings leave none:
/// 09:00-10:00 and 10:00-11:00 are one busy hour-pair, not two, because there
/// is no instant in between at which anyone is free. Using `<` here would
/// publish a free gap of zero length, and clients that look for an opening
/// long enough to book will happily find it.
pub fn merge_periods(mut periods: Vec<Period>) -> Vec<Period> {
    if periods.is_empty() {
        return periods;
    }
    periods.sort_by_key(|p| (p.start, p.end));

    let mut out: Vec<Period> = Vec::with_capacity(periods.len());
    for p in periods {
        match out.last_mut() {
            // Touching or overlapping. `max` rather than plain assignment
            // because the previous period may *contain* this one entirely --
            // a long all-day block with a short meeting inside it -- and
            // taking the new end would shorten the busy time rather than
            // extend it.
            Some(last) if p.start <= last.end => last.end = last.end.max(p.end),
            _ => out.push(p),
        }
    }
    out
}

/// The busy time across a whole collection's objects.
pub fn busy(objects: &[String], from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<Period> {
    let mut periods = Vec::new();
    for ics in objects {
        let Some(cal) = ical::parse_calendar(ics) else {
            continue;
        };
        // Each VEVENT in the object is taken on its own. An object holding a
        // master plus RECURRENCE-ID overrides therefore counts the override's
        // own time as well as the master's expansion; where the override only
        // moved within its slot the merge absorbs it, and where it moved away
        // the slot it vacated is still reported busy. Overstating busy time is
        // the safe direction for this report -- the opposite offers a slot
        // that is taken -- and fixing it properly means matching overrides to
        // instances, which belongs with recurrence, not here.
        for c in cal.children.iter().filter(|c| is_busy(c)) {
            periods.extend(periods_of(c, from, to));
        }
    }
    merge_periods(periods)
}

/// `20260101T100000Z` -- the UTC basic format, the only one a FREEBUSY period
/// may use (RFC 5545 3.3.5 makes the `Z` form the only valid one in a PERIOD).
fn stamp(t: DateTime<Utc>) -> String {
    t.format("%Y%m%dT%H%M%SZ").to_string()
}

/// The VCALENDAR wrapping one VFREEBUSY, which is the whole body of the reply.
///
/// `now` is a parameter rather than a call to `Utc::now()` so the serialiser
/// can be tested against a fixed expectation; the handler passes the clock.
pub fn to_ical(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    periods: &[Period],
    now: DateTime<Utc>,
) -> String {
    let mut out = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//caldav-rs//EN\r\n");
    out.push_str("BEGIN:VFREEBUSY\r\n");
    // DTSTART/DTEND report the range that was *asked about*, not the extent of
    // the periods found. A client needs to know the question to read the
    // answer: an empty VFREEBUSY over a stated window means "free all of it",
    // where an empty one over no stated window means nothing at all.
    out.push_str(&format!("DTSTAMP:{}\r\n", stamp(now)));
    out.push_str(&format!("DTSTART:{}\r\n", stamp(from)));
    out.push_str(&format!("DTEND:{}\r\n", stamp(to)));
    for p in periods {
        out.push_str(&format!("FREEBUSY:{}/{}\r\n", stamp(p.start), stamp(p.end)));
    }
    out.push_str("END:VFREEBUSY\r\nEND:VCALENDAR\r\n");
    out
}

/// The window a free-busy query asks about.
///
/// An absent bound is not infinity: the recurrence expansion needs a ceiling
/// or it runs to the `rrule` crate's own limit. These are the same sentinels
/// `filter::TimeRange` uses, so an open-ended free-busy query and an
/// open-ended calendar-query describe the same stretch of time.
pub fn window(tr: &TimeRange) -> (DateTime<Utc>, DateTime<Utc>) {
    tr.bounds()
}

/// Duration helper kept local so the tests read in minutes.
#[cfg(test)]
fn t(day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
    use chrono::TimeZone;
    Utc.with_ymd_and_hms(2026, 1, day, hour, minute, 0).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn p(a: DateTime<Utc>, b: DateTime<Utc>) -> Period {
        Period { start: a, end: b }
    }

    #[test]
    fn disjoint_periods_are_left_alone() {
        let got = merge_periods(vec![
            p(t(1, 9, 0), t(1, 10, 0)),
            p(t(1, 14, 0), t(1, 15, 0)),
        ]);
        assert_eq!(
            got,
            vec![p(t(1, 9, 0), t(1, 10, 0)), p(t(1, 14, 0), t(1, 15, 0))]
        );
    }

    #[test]
    fn adjacent_periods_become_one() {
        // The case the `<=` exists for. 09:00-10:00 and 10:00-11:00 leave no
        // instant at which anyone is free, so publishing two periods would
        // advertise a zero-length opening between them.
        let got = merge_periods(vec![
            p(t(1, 9, 0), t(1, 10, 0)),
            p(t(1, 10, 0), t(1, 11, 0)),
        ]);
        assert_eq!(got, vec![p(t(1, 9, 0), t(1, 11, 0))]);
    }

    #[test]
    fn overlapping_periods_become_one() {
        let got = merge_periods(vec![
            p(t(1, 9, 0), t(1, 10, 30)),
            p(t(1, 10, 0), t(1, 11, 0)),
        ]);
        assert_eq!(got, vec![p(t(1, 9, 0), t(1, 11, 0))]);
    }

    #[test]
    fn a_contained_period_does_not_shorten_the_one_holding_it() {
        // The bug `max` prevents: taking the inner period's end would report
        // the long block as ending at 10:30 and invent two free hours.
        let got = merge_periods(vec![
            p(t(1, 9, 0), t(1, 17, 0)),
            p(t(1, 10, 0), t(1, 10, 30)),
        ]);
        assert_eq!(got, vec![p(t(1, 9, 0), t(1, 17, 0))]);
    }

    #[test]
    fn merging_is_transitive_through_a_chain() {
        // Three meetings back to back, offered out of order, are one period --
        // which only works because each merge extends the accumulator rather
        // than comparing against the original input.
        let got = merge_periods(vec![
            p(t(1, 11, 0), t(1, 12, 0)),
            p(t(1, 9, 0), t(1, 10, 0)),
            p(t(1, 10, 0), t(1, 11, 0)),
        ]);
        assert_eq!(got, vec![p(t(1, 9, 0), t(1, 12, 0))]);
    }

    #[test]
    fn an_empty_set_merges_to_nothing() {
        assert_eq!(merge_periods(Vec::new()), Vec::new());
    }

    #[test]
    fn clipping_drops_a_zero_length_event() {
        // In range by `ical::overlaps`, but it occupies no time, so it is not
        // busy. A FREEBUSY period of zero length says "busy for no duration",
        // which is not a statement any client can use.
        assert_eq!(clip(t(1, 9, 0), t(1, 9, 0), t(1, 0, 0), t(2, 0, 0)), None);
    }

    #[test]
    fn an_event_straddling_the_window_start_is_clipped_to_it() {
        // Began yesterday evening, still running when the window opens. The
        // busy time inside the window starts at the window, not at DTSTART.
        let got = clip(t(1, 22, 0), t(2, 2, 0), t(2, 0, 0), t(3, 0, 0));
        assert_eq!(got, Some(p(t(2, 0, 0), t(2, 2, 0))));
    }

    #[test]
    fn an_event_spanning_the_whole_window_fills_it() {
        let got = clip(t(1, 0, 0), t(9, 0, 0), t(2, 0, 0), t(3, 0, 0));
        assert_eq!(got, Some(p(t(2, 0, 0), t(3, 0, 0))));
    }

    #[test]
    fn an_event_ending_exactly_when_the_window_opens_is_not_busy_in_it() {
        // The half-open rule, on the selection side: no overlap, so no period.
        assert_eq!(clip(t(1, 8, 0), t(2, 0, 0), t(2, 0, 0), t(3, 0, 0)), None);
    }

    #[test]
    fn transparent_and_cancelled_events_do_not_block() {
        let busy = ical::parse_calendar(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\n\
DTSTART:20260101T090000Z\r\nDTEND:20260101T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .unwrap();
        assert!(is_busy(&busy.children[0]));

        for line in ["TRANSP:TRANSPARENT", "STATUS:CANCELLED"] {
            let c = ical::parse_calendar(&format!(
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\n\
DTSTART:20260101T090000Z\r\nDTEND:20260101T100000Z\r\n{line}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            ))
            .unwrap();
            assert!(!is_busy(&c.children[0]), "{line} must not block time");
        }
    }

    #[test]
    fn only_vevents_contribute() {
        // A task due in the window and a journal entry are not busy time. The
        // store indexes all three the same way, so this is easy to get wrong.
        for kind in ["VTODO", "VJOURNAL"] {
            let c = ical::parse_calendar(&format!(
                "BEGIN:VCALENDAR\r\nBEGIN:{kind}\r\nUID:a\r\n\
DTSTART:20260101T090000Z\r\nDUE:20260101T100000Z\r\nEND:{kind}\r\nEND:VCALENDAR\r\n"
            ))
            .unwrap();
            assert!(!is_busy(&c.children[0]), "{kind} must not block time");
        }
    }

    #[test]
    fn a_recurring_event_contributes_each_occurrence_in_the_window() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:r\r\n\
DTSTART:20260101T090000Z\r\nDTEND:20260101T093000Z\r\n\
RRULE:FREQ=DAILY;COUNT=5\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let got = busy(&[ics.to_string()], t(1, 0, 0), t(4, 0, 0));
        assert_eq!(
            got,
            vec![
                p(t(1, 9, 0), t(1, 9, 30)),
                p(t(2, 9, 0), t(2, 9, 30)),
                p(t(3, 9, 0), t(3, 9, 30)),
            ],
            "three of the five daily occurrences fall inside the window"
        );
    }

    #[test]
    fn two_objects_meeting_back_to_back_are_one_period() {
        // The end-to-end version of the adjacency case: separate objects, so
        // nothing but the merge can join them.
        let one = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\n\
DTSTART:20260101T090000Z\r\nDTEND:20260101T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let two = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:b\r\n\
DTSTART:20260101T100000Z\r\nDTEND:20260101T110000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let got = busy(&[one.to_string(), two.to_string()], t(1, 0, 0), t(2, 0, 0));
        assert_eq!(got, vec![p(t(1, 9, 0), t(1, 11, 0))]);
    }

    #[test]
    fn the_body_states_the_window_it_was_asked_about() {
        let body = to_ical(
            t(1, 0, 0),
            t(2, 0, 0),
            &[p(t(1, 9, 0), t(1, 10, 0))],
            t(1, 8, 0),
        );
        assert!(body.contains("DTSTART:20260101T000000Z\r\n"), "{body}");
        assert!(body.contains("DTEND:20260102T000000Z\r\n"), "{body}");
        assert!(body.contains("DTSTAMP:20260101T080000Z\r\n"), "{body}");
        assert!(
            body.contains("FREEBUSY:20260101T090000Z/20260101T100000Z\r\n"),
            "{body}"
        );
    }

    #[test]
    fn a_free_window_still_answers_a_vfreebusy() {
        // "Free all of it" is an answer, and it is not an empty body.
        let body = to_ical(t(1, 0, 0), t(2, 0, 0), &[], t(1, 8, 0));
        assert!(body.contains("BEGIN:VFREEBUSY"));
        assert!(!body.contains("FREEBUSY:"));
    }

    #[test]
    fn the_request_parser_reads_a_self_closing_range() {
        let tr = parse_request(
            r#"<?xml version="1.0" encoding="utf-8"?>
<C:free-busy-query xmlns:C="urn:ietf:params:xml:ns:caldav">
  <C:time-range start="20260101T000000Z" end="20260102T000000Z"/>
</C:free-busy-query>"#,
        )
        .expect("a well-formed query must parse");
        assert_eq!(tr.start, Some(t(1, 0, 0)));
        assert_eq!(tr.end, Some(t(2, 0, 0)));
    }

    #[test]
    fn a_range_with_one_bound_parses_with_the_other_open() {
        let tr = parse_request(
            r#"<C:free-busy-query xmlns:C="urn:ietf:params:xml:ns:caldav">
  <C:time-range start="20260101T000000Z"/></C:free-busy-query>"#,
        )
        .expect("one bound is enough");
        assert_eq!(tr.start, Some(t(1, 0, 0)));
        assert_eq!(tr.end, None);
        // And the open end resolves to the shared ceiling, not to infinity.
        let (_, to) = window(&tr);
        assert!(to > t(1, 0, 0));
    }

    #[test]
    fn a_duration_only_event_is_as_busy_as_a_dtend_one() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:d\r\n\
DTSTART:20260101T090000Z\r\nDURATION:PT90M\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let got = busy(&[ics.to_string()], t(1, 0, 0), t(2, 0, 0));
        assert_eq!(got, vec![p(t(1, 9, 0), t(1, 10, 30))]);
    }

    #[test]
    fn an_all_day_event_blocks_its_whole_day() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:ad\r\n\
DTSTART;VALUE=DATE:20260101\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let got = busy(&[ics.to_string()], t(1, 0, 0), t(3, 0, 0));
        assert_eq!(got, vec![p(t(1, 0, 0), t(2, 0, 0))]);
    }

    #[test]
    fn a_zero_length_event_in_range_produces_no_period() {
        // End to end, not just `clip`: a reminder-style VEVENT with DTSTART
        // and no DTEND is instantaneous and must not appear as busy.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:z\r\n\
DTSTART:20260101T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert_eq!(busy(&[ics.to_string()], t(1, 0, 0), t(2, 0, 0)), Vec::new());
    }

    #[test]
    fn unparseable_objects_are_skipped_rather_than_failing_the_report() {
        let got = busy(
            &["not a calendar at all".to_string()],
            t(1, 0, 0),
            t(2, 0, 0),
        );
        assert_eq!(got, Vec::new());
    }

    #[test]
    fn a_recurring_occurrence_straddling_the_window_start_is_clipped() {
        // Daily four-hour block from 22:00. The occurrence that began the
        // evening before is still running when the window opens, and the
        // backwards-opened expansion is what finds it.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:n\r\n\
DTSTART:20260101T220000Z\r\nDTEND:20260102T020000Z\r\n\
RRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let got = busy(&[ics.to_string()], t(2, 0, 0), t(2, 12, 0));
        assert_eq!(
            got,
            vec![p(t(2, 0, 0), t(2, 2, 0))],
            "the 1 Jan 22:00 occurrence, clipped to the window"
        );
    }

    #[test]
    fn duration_is_not_lost_when_the_event_is_the_only_one() {
        // Guards the `span` arithmetic: an event whose end is derived from
        // DURATION must keep its length through the recurrence path too.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:rd\r\n\
DTSTART:20260101T090000Z\r\nDURATION:PT1H\r\n\
RRULE:FREQ=DAILY;COUNT=2\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let got = busy(&[ics.to_string()], t(1, 0, 0), t(3, 0, 0));
        assert_eq!(
            got,
            vec![p(t(1, 9, 0), t(1, 10, 0)), p(t(2, 9, 0), t(2, 10, 0))]
        );
    }

    #[test]
    fn a_cancelled_occurrence_of_a_series_is_not_special_cased() {
        // STATUS lives on the component, so cancelling the master cancels the
        // series. Worth pinning: a client that cancels one instance sends an
        // override, which is a different component.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:c\r\n\
DTSTART:20260101T090000Z\r\nDTEND:20260101T100000Z\r\nSTATUS:CANCELLED\r\n\
RRULE:FREQ=DAILY;COUNT=5\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert_eq!(busy(&[ics.to_string()], t(1, 0, 0), t(5, 0, 0)), Vec::new());
    }

    #[test]
    fn periods_come_back_sorted_even_when_the_objects_do_not() {
        let late = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:l\r\n\
DTSTART:20260101T160000Z\r\nDTEND:20260101T170000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let early = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:e\r\n\
DTSTART:20260101T090000Z\r\nDTEND:20260101T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let got = busy(
            &[late.to_string(), early.to_string()],
            t(1, 0, 0),
            t(2, 0, 0),
        );
        assert_eq!(
            got,
            vec![p(t(1, 9, 0), t(1, 10, 0)), p(t(1, 16, 0), t(1, 17, 0))]
        );
    }

    #[test]
    fn an_unbounded_duration_does_not_run_away() {
        // An unterminated daily rule over an open-ended window: the ceiling in
        // `TimeRange::bounds` plus the expander's own limit must keep this
        // finite rather than materialising a century of occurrences.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:inf\r\n\
DTSTART:20260101T090000Z\r\nDTEND:20260101T100000Z\r\n\
RRULE:FREQ=DAILY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let got = busy(&[ics.to_string()], t(1, 0, 0), t(8, 0, 0));
        assert_eq!(got.len(), 7, "one per day in the window, no more");
    }

    #[test]
    fn a_span_of_zero_still_expands_without_panicking() {
        // `from - span` with a zero span is just `from`; this pins that the
        // recurrence path tolerates it rather than dividing by the length.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:zr\r\n\
DTSTART:20260101T090000Z\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert_eq!(busy(&[ics.to_string()], t(1, 0, 0), t(5, 0, 0)), Vec::new());
    }

    #[test]
    fn the_merge_keeps_a_gap_of_one_second() {
        // The boundary on the other side of `<=`: a real gap, however small,
        // is two periods. Collapsing this would hide an opening that exists.
        let a = p(t(1, 9, 0), t(1, 10, 0));
        let b = Period {
            start: t(1, 10, 0) + Duration::seconds(1),
            end: t(1, 11, 0),
        };
        assert_eq!(merge_periods(vec![a, b]), vec![a, b]);
    }
}
