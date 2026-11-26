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
    pub params: Vec<ParamFilter>,
}

/// A condition on one of a property's parameters -- `DTSTART;VALUE=DATE`,
/// `ATTENDEE;PARTSTAT=ACCEPTED`. Ignoring these does not make a query
/// stricter, it makes it looser: every parameter condition silently passes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParamFilter {
    pub name: String,
    pub is_not_defined: bool,
    pub text_match: Option<TextMatch>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextMatch {
    pub value: String,
    pub negate: bool,
    /// `i;ascii-casemap` (the default) and `i;unicode-casemap` fold case;
    /// `i;octet` does not. A client that asks for i;octet and gets a
    /// case-insensitive answer is given rows it explicitly excluded.
    pub collation: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeRange {
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
}

impl TimeRange {
    pub(crate) fn bounds(&self) -> (DateTime<Utc>, DateTime<Utc>) {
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
    let mut param_stack: Vec<ParamFilter> = Vec::new();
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
                    &mut param_stack,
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
            "param-filter" if in_filter => param_stack.push(ParamFilter {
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
                if let Some(p) = param_stack.last_mut() {
                    p.is_not_defined = true;
                } else if let Some(p) = prop_stack.last_mut() {
                    p.is_not_defined = true;
                } else if let Some(c) = stack.last_mut() {
                    c.is_not_defined = true;
                }
            }
            "text-match" if in_filter => {
                text_buf.clear();
                let collation = attr(&e, "collation");
                pending_match = Some(TextMatch {
                    value: String::new(),
                    negate: attr(&e, "negate-condition") == "yes",
                    collation: if collation.is_empty() {
                        "i;ascii-casemap".into()
                    } else {
                        collation
                    },
                });
            }
            _ => {}
        }

        if self_closing {
            close(
                local,
                &mut stack,
                &mut prop_stack,
                &mut param_stack,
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
#[allow(clippy::too_many_arguments)] // one stack per nesting level, plus the
                                     // two pieces of state a text-match needs; splitting it into a struct buys
                                     // nothing when there is exactly one caller shape.
fn close(
    local: String,
    stack: &mut Vec<CompFilter>,
    prop_stack: &mut Vec<PropFilter>,
    param_stack: &mut Vec<ParamFilter>,
    root: &mut Option<CompFilter>,
    in_filter: &mut bool,
    pending_match: &mut Option<TextMatch>,
    text_buf: &mut String,
) {
    match local.as_str() {
        "text-match" => {
            if let Some(mut m) = pending_match.take() {
                m.value = std::mem::take(text_buf);
                // Innermost wins: a text-match inside a param-filter is about
                // the parameter, not the property holding it.
                if let Some(p) = param_stack.last_mut() {
                    p.text_match = Some(m);
                } else if let Some(p) = prop_stack.last_mut() {
                    p.text_match = Some(m);
                }
            }
        }
        "param-filter" => {
            if let (Some(p), Some(prop)) = (param_stack.pop(), prop_stack.last_mut()) {
                prop.params.push(p);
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

/// Component names this server will filter on, and what may nest inside
/// each. RFC 4791 requires a server to reject a filter naming something it
/// does not support rather than quietly returning everything -- the two
/// answers look identical to a client, and only one of them is honest.
fn known_children(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind.to_ascii_uppercase().as_str() {
        "VCALENDAR" => &["VEVENT", "VTODO", "VJOURNAL", "VFREEBUSY", "VTIMEZONE"],
        "VEVENT" | "VTODO" => &["VALARM"],
        "VJOURNAL" | "VFREEBUSY" => &[],
        "VALARM" => &[],
        "VTIMEZONE" => &["STANDARD", "DAYLIGHT"],
        "STANDARD" | "DAYLIGHT" => &[],
        _ => return None,
    })
}

/// Checks a parsed filter against what this server can actually answer.
///
/// Returns the precondition name to report, or `Ok` if the filter is usable.
pub fn validate(root: &CompFilter) -> Result<(), &'static str> {
    if !root.name.eq_ignore_ascii_case("VCALENDAR") {
        return Err("valid-filter");
    }
    check_comp(root)
}

fn check_comp(f: &CompFilter) -> Result<(), &'static str> {
    let Some(allowed) = known_children(&f.name) else {
        return Err("supported-filter");
    };
    if let Some(tr) = &f.time_range {
        // A range with neither bound selects everything, which is what the
        // client would have got by omitting it -- so it is a mistake, not a
        // shorthand, and RFC 4791 requires at least one.
        if tr.start.is_none() && tr.end.is_none() {
            return Err("valid-filter");
        }
    }
    for sub in &f.comps {
        if !allowed.iter().any(|a| sub.name.eq_ignore_ascii_case(a)) {
            return Err("supported-filter");
        }
        check_comp(sub)?;
    }
    for p in &f.props {
        if let Some(tr) = &p.time_range {
            if tr.start.is_none() && tr.end.is_none() {
                return Err("valid-filter");
            }
        }
        if p.name.trim().is_empty() {
            return Err("valid-filter");
        }
        if let Some(m) = &p.text_match {
            check_collation(&m.collation)?;
        }
        for pf in &p.params {
            if let Some(m) = &pf.text_match {
                check_collation(&m.collation)?;
            }
        }
    }
    Ok(())
}

/// RFC 4791 7.5.1: a collation the server does not implement is refused with
/// `CALDAV:supported-collation`, not quietly approximated.
///
/// Approximating is the tempting option and the wrong one. A client picks a
/// collation to control what matches; answering under a different one hands
/// back rows it meant to exclude, and the response gives no sign that the
/// question was changed. The property advertising the set is only half the
/// contract -- this is the other half.
fn check_collation(collation: &str) -> Result<(), &'static str> {
    const SUPPORTED: [&str; 3] = ["i;ascii-casemap", "i;octet", "i;unicode-casemap"];
    if collation.is_empty() || SUPPORTED.iter().any(|c| collation.eq_ignore_ascii_case(c)) {
        return Ok(());
    }
    Err("supported-collation")
}

/// The time-ranges an object must intersect to have any chance of matching.
///
/// Used to skip objects before opening them, so the rule is one-sided: every
/// range returned must be a *necessary* condition, and anything uncertain is
/// left out. Returning nothing is always safe and means "open everything",
/// which is what this did before it existed.
///
/// Three things are deliberately not collected:
///
///   `is-not-defined` subtrees, because the conditions inside an absence test
///   are never evaluated -- an object matches by *not* having the component,
///   and its own dates say nothing about that.
///
///   VALARM ranges, because an alarm fires relative to its parent and usually
///   before it. `TRIGGER:-P1W` puts the alarm a week outside the event's own
///   extent, so an event far from the range can still match through it.
///
///   prop-filter ranges, because they test one property's instant --
///   COMPLETED, CREATED -- which is unrelated to the extent indexed on the
///   row.
pub fn required_ranges(root: &CompFilter) -> Vec<TimeRange> {
    let mut out = Vec::new();
    collect_ranges(root, &mut out);
    out
}

fn collect_ranges(f: &CompFilter, out: &mut Vec<TimeRange>) {
    if f.is_not_defined {
        return;
    }
    // Only the components whose extent the row actually records.
    if matches!(
        f.name.to_ascii_uppercase().as_str(),
        "VEVENT" | "VTODO" | "VJOURNAL" | "VFREEBUSY"
    ) {
        if let Some(tr) = f.time_range {
            out.push(tr);
        }
    }
    for sub in &f.comps {
        collect_ranges(sub, out);
    }
}

/// Does this object pass the filter?
///
/// `calendar` is the whole object as a tree -- `ical::parse_calendar` -- not
/// the master component. Comp-filters nest, and answering a nested one needs
/// the nesting.
pub fn matches(filter: &CompFilter, calendar: Option<&Component>) -> bool {
    let Some(cal) = calendar else { return false };
    if !filter.name.eq_ignore_ascii_case(&cal.kind) {
        // The outermost filter is VCALENDAR by construction; anything else is
        // a filter this object cannot satisfy.
        return filter.is_not_defined;
    }
    if filter.is_not_defined {
        return false;
    }
    comp_body(filter, cal, None)
}

/// The conditions *inside* a comp-filter, for a component already known to be
/// the one under test.
fn comp_body(f: &CompFilter, c: &Component, parent: Option<&Component>) -> bool {
    if let Some(tr) = &f.time_range {
        let (from, to) = tr.bounds();
        if !ical::overlaps_in(c, parent, from, to) {
            return false;
        }
    }
    f.props.iter().all(|p| prop_matches(p, c)) && f.comps.iter().all(|sub| child_matches(sub, c))
}

/// A nested comp-filter: satisfied when *some* child of that name satisfies
/// it. `is-not-defined` inverts the existence test, and when it is set the
/// inner conditions are not consulted at all.
fn child_matches(f: &CompFilter, parent: &Component) -> bool {
    let mut candidates = parent.children_named(&f.name).peekable();
    if f.is_not_defined {
        return candidates.peek().is_none();
    }
    candidates.any(|c| comp_body(f, c, Some(parent)))
}

/// A prop-filter is satisfied when *any* instance of the property satisfies
/// it. Checking only the first is wrong for the properties that repeat --
/// ATTENDEE, CATEGORIES, EXDATE -- which is most of the ones worth filtering.
fn prop_matches(f: &PropFilter, c: &Component) -> bool {
    let mut instances = c.props_named(&f.name).peekable();
    if f.is_not_defined {
        return instances.peek().is_none();
    }
    instances.any(|p| {
        if let Some(tr) = &f.time_range {
            let (from, to) = tr.bounds();
            // A time-range on a property is an instant test, not an overlap:
            // the property names one moment.
            match ical::prop_instant(p) {
                Some(t) if from <= t && to >= t => {}
                _ => return false,
            }
        }
        if let Some(m) = &f.text_match {
            if !text_hit(m, &p.value) {
                return false;
            }
        }
        f.params.iter().all(|pf| param_matches(pf, p))
    })
}

fn param_matches(f: &ParamFilter, p: &ical::Prop) -> bool {
    let values: Vec<&str> = p
        .params
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(&f.name))
        .map(|(_, v)| v.as_str())
        .collect();
    if f.is_not_defined {
        return values.is_empty();
    }
    match &f.text_match {
        None => !values.is_empty(),
        Some(m) => values.iter().any(|v| text_hit(m, v)),
    }
}

/// Substring, per RFC 4791, under the requested collation.
///
/// The three differ, and collapsing two of them into one is how a client gets
/// rows it asked the server to exclude:
///
///   i;octet           compares bytes. No folding at all.
///   i;ascii-casemap   folds A-Z only (RFC 4790 9.2). `Ü` and `ü` are
///                     different characters under it.
///   i;unicode-casemap folds everything Unicode says is a case pair.
///
/// Treating ascii-casemap as full Unicode folding is the loose direction --
/// it matches more than was asked for -- and it also makes the two names
/// indistinguishable, which is the whole reason a client picks one.
fn text_hit(m: &TextMatch, value: &str) -> bool {
    let hit = if m.collation.eq_ignore_ascii_case("i;octet") {
        value.contains(&m.value)
    } else if m.collation.eq_ignore_ascii_case("i;ascii-casemap") {
        value
            .to_ascii_lowercase()
            .contains(&m.value.to_ascii_lowercase())
    } else {
        value.to_lowercase().contains(&m.value.to_lowercase())
    };
    hit != m.negate
}

pub(crate) fn local_name(raw: &[u8]) -> String {
    let s = std::str::from_utf8(raw).unwrap_or("");
    s.rsplit(':').next().unwrap_or(s).to_string()
}

pub(crate) fn attr(e: &quick_xml::events::BytesStart, name: &str) -> String {
    e.attributes()
        .flatten()
        .find(|a| local_name(a.key.as_ref()) == name)
        .and_then(|a| String::from_utf8(a.value.to_vec()).ok())
        .unwrap_or_default()
}

pub(crate) fn parse_stamp(s: &str) -> Option<DateTime<Utc>> {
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
        let c = crate::ical::parse_calendar(ics);
        matches(&f, c.as_ref())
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

    #[test]
    fn ascii_casemap_does_not_fold_beyond_ascii() {
        // The two collation names exist to be different. If ascii-casemap
        // folds U+00DC the way unicode-casemap does, a client that picked the
        // narrower one gets rows it excluded on purpose.
        let ascii = TextMatch {
            value: "u\u{0308}ber".into(),
            negate: false,
            collation: "i;ascii-casemap".into(),
        };
        let unicode = TextMatch {
            collation: "i;unicode-casemap".into(),
            ..ascii.clone()
        };
        // Composed vs decomposed is a separate question; use a plain pair.
        let ascii = TextMatch {
            value: "UBER".into(),
            ..ascii
        };
        assert!(text_hit(&ascii, "uber meeting"), "A-Z must still fold");

        let ascii_u = TextMatch {
            value: "\u{00DC}BER".into(),
            ..ascii.clone()
        };
        assert!(
            !text_hit(&ascii_u, "\u{00FC}ber meeting"),
            "i;ascii-casemap must not fold U+00DC to U+00FC"
        );
        let unicode_u = TextMatch {
            value: "\u{00DC}BER".into(),
            ..unicode
        };
        assert!(
            text_hit(&unicode_u, "\u{00FC}ber meeting"),
            "i;unicode-casemap must fold it"
        );
    }

    #[test]
    fn octet_collation_is_exact() {
        let m = TextMatch {
            value: "Standup".into(),
            negate: false,
            collation: "i;octet".into(),
        };
        assert!(text_hit(&m, "Standup meeting"));
        assert!(!text_hit(&m, "standup meeting"));
    }
}
