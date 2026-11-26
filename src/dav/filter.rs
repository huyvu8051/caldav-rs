//! `calendar-query` filters (RFC 4791 9.7).
//!
//! The server previously returned every object regardless of filter. That is
//! *correct* -- a superset never makes a client wrong -- but it means a phone
//! asking for one month downloads a decade. This narrows it.
//!
//! Three kinds of condition nest inside each other:
//!
//! ```text
//! comp-filter name="VCALENDAR"
//!   comp-filter name="VEVENT"
//!     time-range start= end=
//!     prop-filter name="SUMMARY"
//!       text-match
//!     is-not-defined
//! ```
//!
//! `is-not-defined` inverts its parent: the filter matches when the thing is
//! *absent*. It is easy to read past, and getting it backwards returns
//! precisely the objects the client was trying to exclude.

use crate::ical::{self, Component};
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use quick_xml::events::Event;
use quick_xml::Reader;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompFilter {
    pub name: String,
    pub is_not_defined: bool,
    pub time_range: Option<TimeRange>,
    pub comps: Vec<CompFilter>,
    pub props: Vec<PropFilter>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PropFilter {
    pub name: String,
    pub is_not_defined: bool,
    pub text_match: Option<TextMatch>,
    pub time_range: Option<TimeRange>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextMatch {
    pub value: String,
    pub negate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeRange {
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
}

impl TimeRange {
    fn bounds(&self) -> (DateTime<Utc>, DateTime<Utc>) {
        // An open end is not infinity in practice: it is "from here on", and
        // the recurrence expansion needs a ceiling or it runs to the crate's
        // own limit. A century is past any calendar's useful horizon.
        (
            self.start
                .unwrap_or_else(|| Utc.with_ymd_and_hms(1900, 1, 1, 0, 0, 0).unwrap()),
            self.end
                .unwrap_or_else(|| Utc.with_ymd_and_hms(2100, 1, 1, 0, 0, 0).unwrap()),
        )
    }
}

/// The `<c:filter>` out of a calendar-query, if it has one.
pub fn parse(body: &str) -> Option<CompFilter> {
    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(true);

    // Path of open comp-filters. The tree is built on the way out, when each
    // element closes and its children are known.
    let mut stack: Vec<CompFilter> = Vec::new();
    let mut prop_stack: Vec<PropFilter> = Vec::new();
    let mut root: Option<CompFilter> = None;
    let mut in_filter = false;
    let mut text_buf = String::new();
    let mut pending_match: Option<TextMatch> = None;

    loop {
        let event = reader.read_event();
        // A self-closing element raises `Empty`, never `End`. Treating the two
        // the same pushed `<c:comp-filter name="VEVENT"/>` onto the stack and
        // never popped it, so the filter came back empty and matched
        // everything -- the exact failure this is meant to prevent.
        let (e, self_closing) = match event {
            Ok(Event::Start(e)) => (e, false),
            Ok(Event::Empty(e)) => (e, true),
            Ok(Event::Text(t)) if pending_match.is_some() => {
                text_buf.push_str(&t.unescape().unwrap_or_default());
                continue;
            }
            Ok(Event::End(e)) => {
                close(
                    local_name(e.name().as_ref()),
                    &mut stack,
                    &mut prop_stack,
                    &mut root,
                    &mut in_filter,
                    &mut pending_match,
                    &mut text_buf,
                );
                continue;
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => continue,
        };

        let local = local_name(e.name().as_ref());
        match local.as_str() {
            "filter" => in_filter = true,
            "comp-filter" if in_filter => stack.push(CompFilter {
                name: attr(&e, "name"),
                ..Default::default()
            }),
            "prop-filter" if in_filter => prop_stack.push(PropFilter {
                name: attr(&e, "name"),
                ..Default::default()
            }),
            "time-range" if in_filter => {
                let tr = TimeRange {
                    start: parse_stamp(&attr(&e, "start")),
                    end: parse_stamp(&attr(&e, "end")),
                };
                if let Some(p) = prop_stack.last_mut() {
                    p.time_range = Some(tr);
                } else if let Some(c) = stack.last_mut() {
                    c.time_range = Some(tr);
                }
            }
            "is-not-defined" if in_filter => {
                if let Some(p) = prop_stack.last_mut() {
                    p.is_not_defined = true;
                } else if let Some(c) = stack.last_mut() {
                    c.is_not_defined = true;
                }
            }
            "text-match" if in_filter => {
                text_buf.clear();
                pending_match = Some(TextMatch {
                    value: String::new(),
                    negate: attr(&e, "negate-condition") == "yes",
                });
            }
            _ => {}
        }

        if self_closing {
            close(
                local,
                &mut stack,
                &mut prop_stack,
                &mut root,
                &mut in_filter,
                &mut pending_match,
                &mut text_buf,
            );
        }
    }
    root
}

/// Completes whichever element just ended, whether it closed with an end tag
/// or was self-closing.
fn close(
    local: String,
    stack: &mut Vec<CompFilter>,
    prop_stack: &mut Vec<PropFilter>,
    root: &mut Option<CompFilter>,
    in_filter: &mut bool,
    pending_match: &mut Option<TextMatch>,
    text_buf: &mut String,
) {
    match local.as_str() {
        "text-match" => {
            if let Some(mut m) = pending_match.take() {
                m.value = std::mem::take(text_buf);
                if let Some(p) = prop_stack.last_mut() {
                    p.text_match = Some(m);
                }
            }
        }
        "prop-filter" => {
            if let (Some(p), Some(c)) = (prop_stack.pop(), stack.last_mut()) {
                c.props.push(p);
            }
        }
        "comp-filter" => {
            if let Some(done) = stack.pop() {
                match stack.last_mut() {
                    Some(parent) => parent.comps.push(done),
                    None => *root = Some(done),
                }
            }
        }
        "filter" => *in_filter = false,
        _ => {}
    }
}

/// Does this object pass the filter?
pub fn matches(filter: &CompFilter, ics: &str, parsed: Option<&Component>) -> bool {
    // The outermost filter is always VCALENDAR; the interesting part is its
    // children.
    if !filter.name.eq_ignore_ascii_case("VCALENDAR") {
        return match_comp(filter, ics, parsed);
    }
    if filter.is_not_defined {
        return false; // the object is a VCALENDAR by definition
    }
    if filter.comps.is_empty() && filter.props.is_empty() && filter.time_range.is_none() {
        return true;
    }
    filter.comps.iter().all(|c| match_comp(c, ics, parsed))
        && filter.props.iter().all(|p| match_prop(p, ics))
}

fn match_comp(f: &CompFilter, ics: &str, parsed: Option<&Component>) -> bool {
    let present = parsed
        .map(|c| c.kind.eq_ignore_ascii_case(&f.name))
        .unwrap_or(false);

    // Inverts the whole test, including every child condition.
    if f.is_not_defined {
        return !present;
    }
    if !present {
        return false;
    }
    let Some(c) = parsed else { return false };

    if let Some(tr) = &f.time_range {
        let (from, to) = tr.bounds();
        if !ical::overlaps(c, from, to) {
            return false;
        }
    }
    f.props.iter().all(|p| match_prop(p, ics)) && f.comps.iter().all(|s| match_comp(s, ics, parsed))
}

fn match_prop(f: &PropFilter, ics: &str) -> bool {
    let value = property_value(ics, &f.name);
    if f.is_not_defined {
        return value.is_none();
    }
    let Some(value) = value else { return false };
    match &f.text_match {
        None => true,
        Some(m) => {
            // i;ascii-casemap is the default collation and the only one
            // clients use in practice; substring is the specified semantics.
            let hit = value.to_lowercase().contains(&m.value.to_lowercase());
            hit != m.negate
        }
    }
}

/// First value of a top-level property inside the component.
fn property_value(ics: &str, name: &str) -> Option<String> {
    let upper = name.to_ascii_uppercase();
    for line in ics.split("\r\n").flat_map(|l| l.split('\n')) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let head = line.split(':').next().unwrap_or("");
        let base = head
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        if base == upper {
            return line.split_once(':').map(|(_, v)| v.to_string());
        }
    }
    None
}

fn local_name(raw: &[u8]) -> String {
    let s = std::str::from_utf8(raw).unwrap_or("");
    s.rsplit(':').next().unwrap_or(s).to_string()
}

fn attr(e: &quick_xml::events::BytesStart, name: &str) -> String {
    e.attributes()
        .flatten()
        .find(|a| local_name(a.key.as_ref()) == name)
        .and_then(|a| String::from_utf8(a.value.to_vec()).ok())
        .unwrap_or_default()
}

fn parse_stamp(s: &str) -> Option<DateTime<Utc>> {
    if s.is_empty() {
        return None;
    }
    let trimmed = s.strip_suffix('Z').unwrap_or(s);
    NaiveDateTime::parse_from_str(trimmed, "%Y%m%dT%H%M%S")
        .ok()
        .map(|dt| Utc.from_utc_datetime(&dt))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENT: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:a\r\n\
DTSTART:20260115T090000Z\r\nDTEND:20260115T100000Z\r\nSUMMARY:Standup meeting\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

    const TODO: &str = "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:t\r\n\
DTSTART:20260115T090000Z\r\nSUMMARY:Task\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";

    fn check(xml: &str, ics: &str) -> bool {
        let f = parse(xml).expect("filter must parse");
        let c = crate::ical::parse(ics);
        matches(&f, ics, c.as_ref())
    }

    const NS: &str = r#"xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:d="DAV:""#;

    #[test]
    fn a_bare_component_filter_selects_by_type() {
        let q = format!(
            r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
               <c:comp-filter name="VEVENT"/></c:comp-filter></c:filter></c:calendar-query>"#
        );
        assert!(check(&q, EVENT));
        assert!(!check(&q, TODO));
    }

    #[test]
    fn time_range_narrows_to_the_window() {
        let q = |s: &str, e: &str| {
            format!(
                r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
                <c:comp-filter name="VEVENT"><c:time-range start="{s}" end="{e}"/>
                </c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#
            )
        };
        assert!(check(&q("20260101T000000Z", "20260201T000000Z"), EVENT));
        assert!(!check(&q("20260201T000000Z", "20260301T000000Z"), EVENT));
        // Half-open: a window opening exactly when the event ends excludes it.
        assert!(!check(&q("20260115T100000Z", "20260115T110000Z"), EVENT));
    }

    #[test]
    fn text_match_is_a_case_insensitive_substring() {
        let q = |needle: &str| {
            format!(
                r#"<c:calendar-query {NS}><c:filter><c:comp-filter name="VCALENDAR">
                <c:comp-filter name="VEVENT"><c:prop-filter name="SUMMARY">
                <c:text-match>{needle}</c:text-match></c:prop-filter>
                </c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#
            )
        };
        assert!(check(&q("standup"), EVENT));
        assert!(check(&q("MEETING"), EVENT));
        assert!(!check(&q("retrospective"), EVENT));
    }

    #[test]
    fn negate_condition_inverts_a_text_match() {
        let q = r#"<c:calendar-query xmlns:c="urn:ietf:params:xml:ns:caldav"><c:filter>
            <c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT">
            <c:prop-filter name="SUMMARY">
            <c:text-match negate-condition="yes">retrospective</c:text-match>
            </c:prop-filter></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#;
        assert!(check(q, EVENT));
    }

    #[test]
    fn is_not_defined_selects_the_absent() {
        // Read past this and the filter returns exactly what the client was
        // trying to exclude.
        let q = r#"<c:calendar-query xmlns:c="urn:ietf:params:xml:ns:caldav"><c:filter>
            <c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT">
            <c:prop-filter name="LOCATION"><c:is-not-defined/></c:prop-filter>
            </c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#;
        assert!(check(q, EVENT), "EVENT has no LOCATION, so it matches");

        let with_location = EVENT.replace("SUMMARY:", "LOCATION:Room 2\r\nSUMMARY:");
        assert!(!check(q, &with_location));
    }

    #[test]
    fn a_recurring_event_matches_a_far_later_window() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:r\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let q = r#"<c:calendar-query xmlns:c="urn:ietf:params:xml:ns:caldav"><c:filter>
            <c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT">
            <c:time-range start="20260601T000000Z" end="20260701T000000Z"/>
            </c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#;
        // Five months past DTSTART, and still a Monday in the window.
        assert!(check(q, ics));
    }

    #[test]
    fn an_empty_filter_matches_everything() {
        let q = format!(
            r#"<c:calendar-query {NS}><c:filter>
               <c:comp-filter name="VCALENDAR"/></c:filter></c:calendar-query>"#
        );
        assert!(check(&q, EVENT));
        assert!(check(&q, TODO));
    }

    #[test]
    fn a_query_with_no_filter_element_parses_as_none() {
        let q =
            format!(r#"<c:calendar-query {NS}><d:prop><d:getetag/></d:prop></c:calendar-query>"#);
        assert!(parse(&q).is_none());
    }
}
