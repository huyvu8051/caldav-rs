//! Just enough iCalendar to index and filter what the server stores.
//!
//! The stored object is never re-serialised from this: a client's own X-
//! properties, its formatting, its ordering are all things it may compare
//! against later, and round-tripping loses them. What is parsed here is only
//! what the server itself needs -- the UID to key on, and the time bounds to
//! answer `time-range` without opening every object.
//!
//! Recurrence is handed to the `rrule` crate. RRULE is the single most
//! error-prone part of RFC 5545 and the one place where writing it by hand is
//! a guaranteed source of wrong answers.

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};

#[derive(Debug, Clone, PartialEq)]
pub struct Component {
    pub kind: String,
    pub uid: String,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    /// Whole-day, i.e. `DTSTART;VALUE=DATE`. Its range is treated as the whole
    /// day in UTC, which is what a server without the client's timezone can
    /// honestly say.
    pub all_day: bool,
    /// The `DTSTART` + `RRULE`/`RDATE`/`EXDATE` lines, verbatim, ready to hand
    /// to the recurrence engine. `None` for a one-off.
    pub recurrence: Option<String>,
}

/// Unfolds continuation lines (RFC 5545 3.1: a line break followed by a space
/// or tab is a continuation, not a new property). Skipping this silently
/// truncates every long SUMMARY and every base64 attachment.
fn unfold(src: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in src.split("\r\n").flat_map(|l| l.split('\n')) {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if (line.starts_with(' ') || line.starts_with('\t')) && !out.is_empty() {
            let last = out.last_mut().unwrap();
            last.push_str(&line[1..]);
        } else {
            out.push(line.to_string());
        }
    }
    out
}

/// A parsed content line: the property name, its parameters, and its value.
type Line = (String, Vec<(String, String)>, String);

/// `NAME;PARAM=V:value` -> (NAME, params, value)
fn split_line(line: &str) -> Option<Line> {
    let colon = find_value_colon(line)?;
    let (head, value) = line.split_at(colon);
    let value = &value[1..];
    let mut parts = head.split(';');
    let name = parts.next()?.trim().to_ascii_uppercase();
    let params = parts
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| {
            (
                k.trim().to_ascii_uppercase(),
                v.trim().trim_matches('"').to_string(),
            )
        })
        .collect();
    Some((name, params, value.to_string()))
}

/// The first colon that is not inside a quoted parameter value. A naive
/// `split_once(':')` breaks on `ATTENDEE;CN="Smith, J:r":mailto:…`, which is
/// legal and does occur.
fn find_value_colon(line: &str) -> Option<usize> {
    let mut quoted = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => return Some(i),
            _ => {}
        }
    }
    None
}

/// The first VEVENT or VTODO in the object. A calendar object may hold several
/// components sharing one UID -- a recurring event plus its overrides -- and
/// the first is the master.
pub fn parse(ics: &str) -> Option<Component> {
    let lines = unfold(ics);
    let mut depth_kind: Option<String> = None;
    let mut uid = None;
    let mut start = None;
    let mut end = None;
    let mut duration: Option<Duration> = None;
    let mut all_day = false;
    let mut dtstart_line = None;
    let mut rrule_lines: Vec<String> = Vec::new();

    for line in &lines {
        let Some((name, params, value)) = split_line(line) else {
            continue;
        };
        match name.as_str() {
            // Only the first component; the rest of a multi-component object
            // are recurrence overrides sharing the master's UID.
            "BEGIN"
                if depth_kind.is_none()
                    && matches!(value.as_str(), "VEVENT" | "VTODO" | "VJOURNAL") =>
            {
                depth_kind = Some(value.clone());
            }
            "END" if depth_kind.as_deref() == Some(value.as_str()) => break,
            _ if depth_kind.is_none() => continue,
            "UID" => uid = Some(value.clone()),
            "DTSTART" => {
                all_day = params.iter().any(|(k, v)| k == "VALUE" && v == "DATE");
                start = parse_datetime(&value, all_day);
                dtstart_line = Some(line.clone());
            }
            "DTEND" | "DUE" => {
                let is_date = params.iter().any(|(k, v)| k == "VALUE" && v == "DATE");
                end = parse_datetime(&value, is_date);
            }
            "DURATION" => duration = parse_duration(&value),
            "RRULE" | "RDATE" | "EXDATE" => rrule_lines.push(line.clone()),
            _ => {}
        }
    }

    let kind = depth_kind?;
    // An object without a UID is not addressable and not syncable. Rejected
    // here rather than stored and puzzled over later.
    let uid = uid?;

    // DTEND and DURATION are alternatives, and a VEVENT with neither lasts
    // until the end of its start day (all-day) or is instantaneous.
    if end.is_none() {
        end = match (start, duration) {
            (Some(s), Some(d)) => Some(s + d),
            (Some(s), None) if all_day => Some(s + Duration::days(1)),
            (Some(s), None) => Some(s),
            _ => None,
        };
    }

    let recurrence = if rrule_lines.is_empty() {
        None
    } else {
        dtstart_line.map(|d| {
            let mut block = d;
            for l in &rrule_lines {
                block.push('\n');
                block.push_str(l);
            }
            block
        })
    };

    Some(Component {
        kind,
        uid,
        start,
        end,
        all_day,
        recurrence,
    })
}

fn parse_datetime(value: &str, is_date: bool) -> Option<DateTime<Utc>> {
    if is_date || value.len() == 8 {
        let d = NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?));
    }
    if let Some(stripped) = value.strip_suffix('Z') {
        let dt = NaiveDateTime::parse_from_str(stripped, "%Y%m%dT%H%M%S").ok()?;
        return Some(Utc.from_utc_datetime(&dt));
    }
    // Floating or TZID-qualified. Without the VTIMEZONE this is read as UTC,
    // which is wrong by at most the offset -- acceptable for an *index* whose
    // only job is to narrow a range before the real filter runs, and never
    // used as the value shown to anyone.
    let dt = NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S").ok()?;
    Some(Utc.from_utc_datetime(&dt))
}

/// RFC 5545 durations: `PT1H30M`, `P2D`, `-PT15M`.
fn parse_duration(value: &str) -> Option<Duration> {
    let (sign, rest) = match value.strip_prefix('-') {
        Some(r) => (-1, r),
        None => (1, value.strip_prefix('+').unwrap_or(value)),
    };
    let rest = rest.strip_prefix('P')?;
    let (date_part, time_part) = match rest.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (rest, None),
    };

    let mut total = Duration::zero();
    let mut num = String::new();
    for c in date_part.chars() {
        if c.is_ascii_digit() {
            num.push(c);
        } else {
            let n: i64 = num.parse().ok()?;
            num.clear();
            total += match c {
                'W' => Duration::weeks(n),
                'D' => Duration::days(n),
                _ => return None,
            };
        }
    }
    if let Some(t) = time_part {
        for c in t.chars() {
            if c.is_ascii_digit() {
                num.push(c);
            } else {
                let n: i64 = num.parse().ok()?;
                num.clear();
                total += match c {
                    'H' => Duration::hours(n),
                    'M' => Duration::minutes(n),
                    'S' => Duration::seconds(n),
                    _ => return None,
                };
            }
        }
    }
    Some(total * sign)
}

/// Does this object have any occurrence overlapping `[from, to)`?
///
/// The half-open comparison is the one RFC 4791 9.9 specifies, and getting it
/// wrong by using `<=` makes an event that ends exactly when the window opens
/// show up in it -- which is how a "today" view grows yesterday's last
/// meeting.
pub fn overlaps(c: &Component, from: DateTime<Utc>, to: DateTime<Utc>) -> bool {
    let Some(start) = c.start else {
        // No DTSTART: cannot be placed in time, so it matches no range.
        return false;
    };
    let end = c.end.unwrap_or(start);

    match &c.recurrence {
        None => start < to && end > from || (start == end && start >= from && start < to),
        Some(block) => {
            let span = end - start;
            occurrences_in(block, from - span, to)
                .into_iter()
                .any(|occ| {
                    let occ_end = occ + span;
                    occ < to && occ_end > from || (span.is_zero() && occ >= from && occ < to)
                })
        }
    }
}

/// Occurrence start times within a window. Bounded: an unterminated daily rule
/// expanded without a ceiling runs until the crate's own limit, and a query
/// for one month has no business materialising ten years.
fn occurrences_in(block: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<DateTime<Utc>> {
    use std::str::FromStr;
    let Ok(set) = rrule::RRuleSet::from_str(block) else {
        return Vec::new();
    };
    let set = set
        .after(from.with_timezone(&rrule::Tz::UTC))
        .before(to.with_timezone(&rrule::Tz::UTC));
    set.all(512)
        .dates
        .into_iter()
        .map(|d| d.with_timezone(&Utc))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:abc\r\n\
DTSTART:20261125T090000Z\r\nDTEND:20261125T100000Z\r\nSUMMARY:Standup\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn reads_uid_and_bounds() {
        let c = parse(SIMPLE).unwrap();
        assert_eq!(c.kind, "VEVENT");
        assert_eq!(c.uid, "abc");
        assert_eq!(c.start.unwrap().to_rfc3339(), "2026-11-25T09:00:00+00:00");
        assert_eq!(c.end.unwrap().to_rfc3339(), "2026-11-25T10:00:00+00:00");
        assert!(!c.all_day);
    }

    #[test]
    fn unfolds_continuation_lines() {
        // Without unfolding this SUMMARY is truncated at "A very long" and
        // the rest is read as an unknown property.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\nDTSTART:20260101T000000Z\r\n\
SUMMARY:A very long\r\n  summary that wrapped\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let lines = unfold(ics);
        assert!(
            lines
                .iter()
                .any(|l| l == "SUMMARY:A very long summary that wrapped"),
            "{lines:?}"
        );
    }

    #[test]
    fn a_quoted_colon_in_a_parameter_does_not_split_the_line() {
        // ATTENDEE;CN="Smith, J:r":mailto:… is legal and does occur.
        let (name, params, value) =
            split_line(r#"ATTENDEE;CN="Smith, J:r":mailto:j@example.com"#).unwrap();
        assert_eq!(name, "ATTENDEE");
        assert_eq!(params[0].1, "Smith, J:r");
        assert_eq!(value, "mailto:j@example.com");
    }

    #[test]
    fn all_day_events_span_the_whole_day() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:h\r\n\
DTSTART;VALUE=DATE:20261125\r\nSUMMARY:Holiday\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let c = parse(ics).unwrap();
        assert!(c.all_day);
        assert_eq!((c.end.unwrap() - c.start.unwrap()), Duration::days(1));
    }

    #[test]
    fn duration_substitutes_for_dtend() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:d\r\n\
DTSTART:20261125T090000Z\r\nDURATION:PT1H30M\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let c = parse(ics).unwrap();
        assert_eq!(c.end.unwrap() - c.start.unwrap(), Duration::minutes(90));
    }

    #[test]
    fn parses_the_duration_forms_that_appear_in_practice() {
        assert_eq!(parse_duration("PT1H"), Some(Duration::hours(1)));
        assert_eq!(parse_duration("P2D"), Some(Duration::days(2)));
        assert_eq!(parse_duration("P1W"), Some(Duration::weeks(1)));
        assert_eq!(parse_duration("-PT15M"), Some(Duration::minutes(-15)));
        assert_eq!(parse_duration("PT1H30M45S"), Some(Duration::seconds(5445)));
    }

    #[test]
    fn an_object_with_no_uid_is_rejected() {
        // Not addressable and not syncable; better refused than stored.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20260101T000000Z\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        assert!(parse(ics).is_none());
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn time_range_is_half_open() {
        let c = parse(SIMPLE).unwrap();
        // 09:00-10:00. A window starting exactly at 10:00 must not match --
        // using <= here is how a "today" view grows yesterday's last meeting.
        assert!(!overlaps(
            &c,
            at("2026-11-25T10:00:00Z"),
            at("2026-11-25T11:00:00Z")
        ));
        assert!(overlaps(
            &c,
            at("2026-11-25T09:30:00Z"),
            at("2026-11-25T11:00:00Z")
        ));
        assert!(overlaps(
            &c,
            at("2026-11-25T08:00:00Z"),
            at("2026-11-25T09:30:00Z")
        ));
        // A window ending exactly when the event starts must not match.
        assert!(!overlaps(
            &c,
            at("2026-11-25T08:00:00Z"),
            at("2026-11-25T09:00:00Z")
        ));
    }

    #[test]
    fn a_weekly_event_matches_a_later_week() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:r\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let c = parse(ics).unwrap();
        assert!(c.recurrence.is_some());
        // The sixth Monday, nowhere near DTSTART.
        assert!(overlaps(
            &c,
            at("2026-02-09T00:00:00Z"),
            at("2026-02-10T00:00:00Z")
        ));
        // A Tuesday is not.
        assert!(!overlaps(
            &c,
            at("2026-02-10T00:00:00Z"),
            at("2026-02-11T00:00:00Z")
        ));
    }

    #[test]
    fn a_finished_recurrence_stops_matching() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:c\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let c = parse(ics).unwrap();
        assert!(overlaps(
            &c,
            at("2026-01-07T00:00:00Z"),
            at("2026-01-08T00:00:00Z")
        ));
        assert!(!overlaps(
            &c,
            at("2026-01-09T00:00:00Z"),
            at("2026-01-10T00:00:00Z")
        ));
    }
}
