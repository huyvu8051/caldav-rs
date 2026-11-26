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

/// One content line, kept close to the wire.
///
/// `raw` is the line as it arrived: the recurrence engine is handed property
/// lines verbatim rather than re-serialised ones, and a round trip through
/// this struct would normalise away parameter order and quoting that the
/// original may depend on.
#[derive(Debug, Clone, PartialEq)]
pub struct Prop {
    pub name: String,
    pub params: Vec<(String, String)>,
    pub value: String,
    pub raw: String,
}

impl Prop {
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Component {
    pub kind: String,
    /// Empty when the component carries no UID. Storing such an object is
    /// refused at PUT -- it is not addressable -- but *filtering* one is a
    /// different question, and coupling the two made every filter return
    /// false for an object the filter had no opinion about.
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
    pub props: Vec<Prop>,
    /// Nested components: a VEVENT's VALARMs, a VTIMEZONE's STANDARD and
    /// DAYLIGHT. A filter can name any of them.
    pub children: Vec<Component>,
}

impl Component {
    fn empty(kind: String) -> Self {
        Component {
            kind,
            uid: String::new(),
            start: None,
            end: None,
            all_day: false,
            recurrence: None,
            props: Vec::new(),
            children: Vec::new(),
        }
    }

    pub fn prop(&self, name: &str) -> Option<&Prop> {
        self.props_named(name).next()
    }

    pub fn props_named<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a Prop> + 'a {
        let name = name.to_ascii_uppercase();
        self.props
            .iter()
            .filter(move |p| p.name.eq_ignore_ascii_case(&name))
    }

    pub fn children_named<'a>(&'a self, kind: &str) -> impl Iterator<Item = &'a Component> + 'a {
        let kind = kind.to_ascii_uppercase();
        self.children
            .iter()
            .filter(move |c| c.kind.eq_ignore_ascii_case(&kind))
    }

    /// The instant a date-ish property names, if it parses.
    fn instant(&self, name: &str) -> Option<DateTime<Utc>> {
        let p = self.prop(name)?;
        let is_date = p.param("VALUE").map(|v| v.eq_ignore_ascii_case("DATE")) == Some(true);
        parse_datetime(&p.value, is_date)
    }

    fn duration(&self) -> Option<Duration> {
        parse_duration(&self.prop("DURATION")?.value)
    }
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

/// The whole object as a tree, VCALENDAR at the root.
///
/// This is what a filter is evaluated against: CalDAV's comp-filters nest,
/// and answering them needs the nesting that is actually in the object.
pub fn parse_calendar(ics: &str) -> Option<Component> {
    let mut top = build(&unfold(ics));
    let i = top
        .iter()
        .position(|c| c.kind.eq_ignore_ascii_case("VCALENDAR"))?;
    Some(top.swap_remove(i))
}

/// The first VEVENT, VTODO or VJOURNAL in the object.
///
/// A calendar object may hold several components sharing one UID -- a
/// recurring event plus its overrides -- and the first is the master. This is
/// what the *store* indexes on; `parse_calendar` is what filters run against.
pub fn parse(ics: &str) -> Option<Component> {
    let cal = parse_calendar(ics)?;
    cal.children
        .into_iter()
        .find(|c| matches!(c.kind.as_str(), "VEVENT" | "VTODO" | "VJOURNAL"))
}

/// BEGIN/END into a forest. Unbalanced input is tolerated rather than
/// rejected: a stray END pops what it can and an unclosed BEGIN is completed
/// at EOF, because a parser used for *filtering* that returns nothing on
/// slightly-off input silently drops the object from every query.
fn build(lines: &[String]) -> Vec<Component> {
    let mut stack: Vec<Component> = Vec::new();
    let mut top: Vec<Component> = Vec::new();

    for line in lines {
        let Some((name, params, value)) = split_line(line) else {
            continue;
        };
        match name.as_str() {
            "BEGIN" => stack.push(Component::empty(value.to_ascii_uppercase())),
            "END" => {
                let Some(mut done) = stack.pop() else {
                    continue;
                };
                finish(&mut done);
                match stack.last_mut() {
                    Some(parent) => parent.children.push(done),
                    None => top.push(done),
                }
            }
            _ => {
                if let Some(c) = stack.last_mut() {
                    c.props.push(Prop {
                        name,
                        params,
                        value,
                        raw: line.clone(),
                    });
                }
            }
        }
    }
    while let Some(mut done) = stack.pop() {
        finish(&mut done);
        match stack.last_mut() {
            Some(parent) => parent.children.push(done),
            None => top.push(done),
        }
    }
    top
}

/// Derives the indexed fields from the properties just collected.
fn finish(c: &mut Component) {
    c.uid = c.prop("UID").map(|p| p.value.clone()).unwrap_or_default();

    if let Some((value, all_day)) = c.prop("DTSTART").map(|p| {
        let all_day = p.param("VALUE").map(|v| v.eq_ignore_ascii_case("DATE")) == Some(true);
        (p.value.clone(), all_day)
    }) {
        c.all_day = all_day;
        c.start = parse_datetime(&value, all_day);
    }
    // DUE is VTODO's end. Both are read here so the stored bounds mean the
    // same thing for either kind.
    c.end = c.instant("DTEND").or_else(|| c.instant("DUE"));

    // DTEND and DURATION are alternatives, and a component with neither lasts
    // until the end of its start day (all-day) or is instantaneous.
    if c.end.is_none() {
        let duration = c.duration();
        c.end = match (c.start, duration) {
            (Some(s), Some(d)) => Some(s + d),
            (Some(s), None) if c.all_day => Some(s + Duration::days(1)),
            (Some(s), None) => Some(s),
            _ => None,
        };
    }

    let recurrence_lines: Vec<&str> = c
        .props
        .iter()
        .filter(|p| matches!(p.name.as_str(), "RRULE" | "RDATE" | "EXDATE"))
        .map(|p| p.raw.as_str())
        .collect();
    if !recurrence_lines.is_empty() {
        if let Some(dtstart) = c.prop("DTSTART") {
            let mut block = dtstart.raw.clone();
            for l in &recurrence_lines {
                block.push('\n');
                block.push_str(l);
            }
            c.recurrence = Some(block);
        }
    }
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

/// Several calendar objects merged into one VCALENDAR.
///
/// This is what Apple's server answers to a GET on a calendar collection, and
/// what the iCalendar-export links in most clients expect. It is a text
/// operation on purpose: re-serialising from the parsed form would normalise
/// away property order, parameter quoting and X- properties that the client
/// which wrote them may compare against later.
pub fn merge(objects: &[String]) -> String {
    let mut out = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//caldav-rs//EN\r\n");
    for ics in objects {
        let lines = unfold(ics);
        let mut depth = 0usize;
        for line in &lines {
            let upper = line.to_ascii_uppercase();
            // The wrapper of each object is dropped; everything between is
            // kept exactly as it arrived.
            if upper.starts_with("BEGIN:VCALENDAR") {
                depth += 1;
                continue;
            }
            if upper.starts_with("END:VCALENDAR") {
                depth = depth.saturating_sub(1);
                continue;
            }
            if depth == 0 {
                continue;
            }
            // Calendar-level properties belong to the wrapper, not to the
            // components, and repeating them once per object produces a file
            // with several VERSIONs.
            if upper.starts_with("VERSION:")
                || upper.starts_with("PRODID:")
                || upper.starts_with("CALSCALE:")
                || upper.starts_with("METHOD:")
            {
                continue;
            }
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    out.push_str("END:VCALENDAR\r\n");
    out
}

/// What is wrong with this object, as a CalDAV precondition name.
///
/// RFC 4791 4.1 is narrow about what one calendar resource may hold: one
/// component type, one UID, and the recurrence set of a single event. A
/// server that accepts more stores something no client can represent -- and
/// the client that sent it is usually not the one that has to deal with it.
pub fn validate_object(cal: &Component) -> Result<(), &'static str> {
    // VTIMEZONE is infrastructure, not content: it may accompany anything.
    let components: Vec<&Component> = cal
        .children
        .iter()
        .filter(|c| !c.kind.eq_ignore_ascii_case("VTIMEZONE"))
        .collect();

    if components.is_empty() {
        return Err("valid-calendar-object-resource");
    }

    let kind = &components[0].kind;
    if components.iter().any(|c| &c.kind != kind) {
        return Err("valid-calendar-object-resource");
    }

    let uid = &components[0].uid;
    if uid.is_empty() {
        return Err("valid-calendar-object-resource");
    }
    // Several components in one resource are a recurring event and its
    // overrides, which share the master's UID by definition. Different UIDs
    // mean two unrelated events filed under one URL.
    if components.iter().any(|c| &c.uid != uid) {
        return Err("valid-calendar-object-resource");
    }

    for c in &components {
        if let Some(block) = &c.recurrence {
            use std::str::FromStr;
            if rrule::RRuleSet::from_str(block).is_err() {
                // A rule the server cannot expand is a rule whose occurrences
                // it will silently omit from every time-range query.
                return Err("valid-calendar-data");
            }
        }
    }
    Ok(())
}

/// Does this component overlap `[from, to)`, by the rule for its kind?
///
/// RFC 4791 9.9 is not one rule but several, and the differences are not
/// cosmetic: a VTODO with only a DUE is in range for a window that *ends* on
/// it, where a VEVENT with only a DTSTART is not. Applying the VEVENT rule to
/// everything makes a task list quietly lose entries.
///
/// `parent` is needed for VALARM, whose trigger is usually relative to the
/// component it is nested in.
pub fn overlaps_in(
    c: &Component,
    parent: Option<&Component>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> bool {
    match c.kind.as_str() {
        "VTODO" => todo_overlaps(c, from, to),
        "VALARM" => alarm_overlaps(c, parent, from, to),
        _ => overlaps(c, from, to),
    }
}

/// RFC 4791 9.9's VTODO table, in the order the table gives it. The ordering
/// matters -- DTSTART+DURATION is a different condition from DTSTART+DUE, and
/// both differ from DUE alone.
fn todo_overlaps(c: &Component, from: DateTime<Utc>, to: DateTime<Utc>) -> bool {
    let dtstart = c.instant("DTSTART");
    let due = c.instant("DUE");
    let duration = c.duration();
    let completed = c.instant("COMPLETED");
    let created = c.instant("CREATED");

    if let Some(start) = dtstart {
        if let Some(d) = duration {
            return from <= start + d && to > start;
        }
        if let Some(due) = due {
            return (from < due || from <= start) && (to > start || to >= due);
        }
        return from <= start && to > start;
    }
    if let Some(due) = due {
        return from < due && to >= due;
    }
    match (completed, created) {
        (Some(completed), Some(created)) => {
            (from <= created || from <= completed) && (to >= created || to >= completed)
        }
        (Some(completed), None) => from <= completed && to >= completed,
        (None, Some(created)) => to > created,
        // A task with no dates at all is in every range. It has to be: there
        // is nothing about it that could put it outside one.
        (None, None) => true,
    }
}

/// The instant an alarm actually fires, and whether any firing lands in the
/// window. TRIGGER is usually a duration relative to the parent's start or
/// end, so an alarm cannot be placed in time without the component it belongs
/// to.
fn alarm_overlaps(
    alarm: &Component,
    parent: Option<&Component>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> bool {
    let Some(trigger) = effective_trigger(alarm, parent) else {
        return false;
    };

    // REPEAT/DURATION make one alarm fire several times; DatePeriod-style,
    // REPEAT is the number of *additional* firings.
    match (alarm.duration(), alarm.prop("REPEAT")) {
        (Some(step), repeat) if !step.is_zero() => {
            let times: i64 = repeat.and_then(|p| p.value.parse().ok()).unwrap_or(1);
            (0..=times).any(|i| {
                let occ = trigger + step * (i as i32);
                from <= occ && to > occ
            })
        }
        _ => from <= trigger && to > trigger,
    }
}

fn effective_trigger(alarm: &Component, parent: Option<&Component>) -> Option<DateTime<Utc>> {
    let trigger = alarm.prop("TRIGGER")?;
    let value_type = trigger.param("VALUE").unwrap_or("DURATION");
    if !value_type.eq_ignore_ascii_case("DURATION") {
        return parse_datetime(&trigger.value, value_type.eq_ignore_ascii_case("DATE"));
    }

    let offset = parse_duration(&trigger.value)?;
    let parent = parent?;
    let related_to_end = trigger
        .param("RELATED")
        .map(|r| r.eq_ignore_ascii_case("END"))
        .unwrap_or(false);

    let base = if related_to_end {
        // A VTODO's end is DUE, a VEVENT's is DTEND, and either may be
        // expressed as DTSTART + DURATION instead. Falling back to DTSTART
        // when there is no end at all is what sabre does, and an alarm with
        // nowhere else to anchor is better placed there than dropped.
        let end_prop = if parent.kind.eq_ignore_ascii_case("VTODO") {
            "DUE"
        } else {
            "DTEND"
        };
        parent
            .instant(end_prop)
            .or_else(|| Some(parent.instant("DTSTART")? + parent.duration()?))
            .or_else(|| parent.instant("DTSTART"))?
    } else {
        parent.instant("DTSTART")?
    };
    Some(base + offset)
}

/// The instant a date-valued property names, for a `time-range` applied to a
/// property rather than a component.
pub fn prop_instant(p: &Prop) -> Option<DateTime<Utc>> {
    let is_date = p.param("VALUE").map(|v| v.eq_ignore_ascii_case("DATE")) == Some(true);
    parse_datetime(&p.value, is_date)
}

/// Occurrence start times within a window. Bounded: an unterminated daily rule
/// expanded without a ceiling runs until the crate's own limit, and a query
/// for one month has no business materialising ten years.
pub(crate) fn occurrences_in(
    block: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Vec<DateTime<Utc>> {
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
    fn an_object_with_no_uid_parses_but_is_not_storable() {
        // Not addressable and not syncable, so PUT refuses it -- see the
        // handler. The parser still reads it, because the same parser answers
        // filters, and a filter that says nothing about UID should not be
        // defeated by its absence.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20260101T000000Z\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let c = parse(ics).expect("readable");
        assert_eq!(c.uid, "");
        assert!(c.start.is_some());
    }

    #[test]
    fn subcomponents_are_kept() {
        // A VALARM filter is evaluated against this; before the tree existed
        // the alarm was invisible and every such filter answered false.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\n\
DTSTART:20260101T120000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT1H\r\nEND:VALARM\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let cal = parse_calendar(ics).expect("calendar");
        assert_eq!(cal.kind, "VCALENDAR");
        let event = &cal.children[0];
        assert_eq!(event.kind, "VEVENT");
        assert_eq!(event.children.len(), 1);
        assert_eq!(event.children[0].kind, "VALARM");
    }

    #[test]
    fn a_vtodo_with_only_a_due_is_in_a_range_ending_on_it() {
        // The VEVENT rule would say no. RFC 4791 9.9 says yes, and a task
        // list filtered by the wrong rule quietly loses entries.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:t\r\n\
DUE:20110101T130000Z\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        let todo = parse(ics).unwrap();
        assert!(overlaps_in(
            &todo,
            None,
            at("2011-01-01T12:45:00Z"),
            at("2011-01-01T13:15:00Z")
        ));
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
