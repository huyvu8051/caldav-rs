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
    /// The instant this property names, resolved through its `TZID` once at
    /// parse time. Resolving on demand would mean carrying the zone table
    /// into every caller, and the zone table lives on the VCALENDAR while
    /// most callers hold a component.
    pub instant: Option<DateTime<Utc>>,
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
    /// The IANA zone of this component's `DTSTART`, when it has one. The
    /// recurrence engine takes it directly and then keeps a weekly 09:00
    /// meeting at 09:00 local across a DST boundary -- which is 08:00Z in
    /// winter and 07:00Z in summer, and no arithmetic on one UTC instant
    /// produces both.
    pub tz: Option<chrono_tz::Tz>,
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
            tz: None,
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

    /// The instant a date-ish property names, resolved at parse time.
    fn instant(&self, name: &str) -> Option<DateTime<Utc>> {
        self.prop(name)?.instant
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
    let mut cal = top.swap_remove(i);

    // Two passes, and it has to be two: a VTIMEZONE may appear anywhere among
    // its siblings, including after the event that refers to it, so nothing
    // can be resolved until the whole object has been read.
    let zones = crate::timezone::Zones::from_calendar(&cal);
    resolve(&mut cal, &zones);
    Some(cal)
}

/// Fills in every derived value, now that the zones are known.
fn resolve(c: &mut Component, zones: &crate::timezone::Zones) {
    for p in &mut c.props {
        p.instant = resolve_instant(p, zones);
    }
    c.tz = c
        .prop("DTSTART")
        .and_then(|p| p.param("TZID"))
        .and_then(|t| zones.iana(t));
    finish(c);
    for child in &mut c.children {
        resolve(child, zones);
    }
}

/// The instant one property names.
///
/// `RDATE` and `EXDATE` hold a list; only the first is resolved here, because
/// this value exists to *index* and the engine reads the full list from the
/// line itself.
fn resolve_instant(p: &Prop, zones: &crate::timezone::Zones) -> Option<DateTime<Utc>> {
    let value = p.value.split(',').next()?;
    let is_date = p.param("VALUE").map(|v| v.eq_ignore_ascii_case("DATE")) == Some(true);
    if is_date || value.len() == 8 {
        let d = NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?));
    }
    if let Some(stripped) = value.strip_suffix('Z') {
        let dt = NaiveDateTime::parse_from_str(stripped, "%Y%m%dT%H%M%S").ok()?;
        return Some(Utc.from_utc_datetime(&dt));
    }
    // Floating, or qualified by a TZID. A floating time has no zone by
    // definition and is read as UTC; a qualified one now actually gets
    // converted.
    let dt = NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S").ok()?;
    Some(zones.to_utc(p.param("TZID"), dt))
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
                        instant: None,
                    });
                }
            }
        }
    }
    while let Some(done) = stack.pop() {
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

    if let Some((all_day, start)) = c.prop("DTSTART").map(|p| {
        (
            p.param("VALUE").map(|v| v.eq_ignore_ascii_case("DATE")) == Some(true),
            p.instant,
        )
    }) {
        c.all_day = all_day;
        c.start = start;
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

/// `parse_datetime`, but reading a floating value in `zone` when one is
/// known. The plain form is still right for everything that genuinely has no
/// zone to be read in.
fn parse_datetime_in(
    value: &str,
    is_date: bool,
    zone: Option<chrono_tz::Tz>,
) -> Option<DateTime<Utc>> {
    if is_date || value.len() == 8 || value.ends_with('Z') {
        return parse_datetime(value, is_date);
    }
    let Some(tz) = zone else {
        return parse_datetime(value, is_date);
    };
    let dt = NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S").ok()?;
    let zones = crate::timezone::Zones::default();
    Some(zones.to_utc(Some(tz.name()), dt))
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

/// The whole extent of an object: the earliest instant any part of it starts,
/// and the latest any part of it ends.
///
/// `None` for the end means *unbounded* -- an RRULE with no COUNT and no
/// UNTIL runs forever, and the honest row says so rather than recording the
/// first occurrence's end and quietly claiming the series stops there.
///
/// Every component is considered, not just the master. An override moved to
/// another month is still part of this resource, and a horizon taken from
/// the master alone would exclude the object from the very range the override
/// lives in.
pub fn horizon(cal: &Component) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let mut first: Option<DateTime<Utc>> = None;
    let mut last: Option<DateTime<Utc>> = None;
    let mut unbounded = false;

    for c in &cal.children {
        if c.kind.eq_ignore_ascii_case("VTIMEZONE") {
            continue;
        }
        if let Some(s) = c.start {
            first = Some(first.map_or(s, |f| f.min(s)));
        }
        let own_end = c.end.or(c.start);

        match &c.recurrence {
            None => {
                if let Some(e) = own_end {
                    last = Some(last.map_or(e, |l: DateTime<Utc>| l.max(e)));
                }
            }
            Some(block) => {
                let span = match (c.start, c.end) {
                    (Some(s), Some(e)) => e - s,
                    _ => Duration::zero(),
                };
                match rule_end(block) {
                    Some(end) => {
                        let e = end + span;
                        last = Some(last.map_or(e, |l: DateTime<Utc>| l.max(e)));
                    }
                    None => unbounded = true,
                }
            }
        }
    }

    (first, if unbounded { None } else { last })
}

/// The start of a rule's final occurrence, or `None` if it has none.
fn rule_end(block: &str) -> Option<DateTime<Utc>> {
    use std::str::FromStr;
    let set = rrule::RRuleSet::from_str(block).ok()?;
    // A bounded rule is bounded by COUNT or UNTIL, and either way the engine
    // stops on its own. The limit is a backstop against a rule that is
    // bounded only in principle -- COUNT=100000 is legal.
    let result = set.all(4096);
    if result.limited {
        // The engine stopped because it hit the ceiling, not because the rule
        // ran out. Treating that as the end would cut the series short.
        return None;
    }
    result.dates.last().map(|d| d.with_timezone(&Utc))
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
        return trigger.instant;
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
    p.instant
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

/// A `start=`/`end=` attribute off one of the `<C:calendar-data>` modifiers.
/// RFC 4791 requires these to be UTC, and the `Z` is part of that form.
pub fn parse_stamp(s: &str) -> Option<DateTime<Utc>> {
    if s.is_empty() {
        return None;
    }
    parse_datetime(s, s.len() == 8)
}

// ---------------------------------------------------------------------------
// `<C:calendar-data>` views -- RFC 4791 9.6
// ---------------------------------------------------------------------------

/// The window an `<expand>` or `<limit-recurrence-set>` names.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Range {
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
}

impl Range {
    /// RFC 4791 makes both bounds required on these elements, but a client
    /// that omits one has still said something usable, and refusing the whole
    /// report over it helps nobody. An open end is not infinity in practice:
    /// the expansion needs a ceiling or an unterminated daily rule runs to the
    /// recurrence crate's own limit. Same century `filter.rs` settles on, for
    /// the same reason.
    fn bounds(&self) -> (DateTime<Utc>, DateTime<Utc>) {
        (
            self.start
                .unwrap_or_else(|| Utc.with_ymd_and_hms(1900, 1, 1, 0, 0, 0).unwrap()),
            self.end
                .unwrap_or_else(|| Utc.with_ymd_and_hms(2100, 1, 1, 0, 0, 0).unwrap()),
        )
    }
}

/// One `<C:comp name="…">` of a partial-retrieval request.
///
/// `allprop` and `allcomp` mean "everything at this level", and their absence
/// is not the same thing: RFC 4791 9.6.1 defines the content model as
/// `((allprop | prop*), (allcomp | comp*))`, so a `<comp>` that names no
/// properties has asked for none of them, not for all of them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompSelect {
    pub name: String,
    pub allprop: bool,
    pub allcomp: bool,
    pub props: Vec<String>,
    pub comps: Vec<CompSelect>,
}

/// Everything a `<C:calendar-data>` asked for beyond "the object as stored".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CalendarView {
    pub expand: Option<Range>,
    pub limit_recurrence_set: Option<Range>,
    pub limit_freebusy_set: Option<Range>,
    /// The `<C:comp>` tree. `None` is "the whole object".
    pub comp: Option<CompSelect>,
}

impl CalendarView {
    /// Nothing was asked for that changes the bytes, so the stored object can
    /// go out exactly as it arrived -- which is the case this server cares
    /// about most, and the one every client hits.
    pub fn is_verbatim(&self) -> bool {
        self.expand.is_none()
            && self.limit_recurrence_set.is_none()
            && self.limit_freebusy_set.is_none()
            && self.comp.is_none()
    }
}

/// The object as its own lines, nested by BEGIN/END.
///
/// `Component` already models the nesting, but it models it as *parsed*
/// values: rebuilding text from it would reorder properties against their
/// sub-components and normalise parameter quoting. This keeps each line as a
/// string and only ever drops or replaces whole lines.
#[derive(Debug, Clone)]
struct Block {
    kind: String,
    /// The BEGIN and END lines as they arrived, so even those are not
    /// re-cased on the way out.
    begin: String,
    end: String,
    /// Properties and sub-components interleaved in document order. Keeping
    /// them in one list is the point: a VEVENT whose VALARM sits between two
    /// properties comes back out that way.
    items: Vec<Item>,
}

#[derive(Debug, Clone)]
enum Item {
    Prop { name: String, raw: String },
    Comp(Block),
}

impl Block {
    /// The same component with no contents -- a view is built by refilling it.
    fn shell(&self) -> Block {
        Block {
            kind: self.kind.clone(),
            begin: self.begin.clone(),
            end: self.end.clone(),
            items: Vec::new(),
        }
    }
}

/// BEGIN/END into one tree of lines. Unbalanced input is completed rather than
/// rejected, for the reason `build` gives: a reader used to *answer* a request
/// that returns nothing on slightly-off input drops the object silently.
fn blocks(lines: &[String]) -> Option<Block> {
    /// A finished component goes to its parent, or becomes the root. A second
    /// top-level component is dropped: a calendar object is one VCALENDAR,
    /// and anything after it is not part of the view being built.
    fn finished(done: Block, stack: &mut [Block], root: &mut Option<Block>) {
        match stack.last_mut() {
            Some(parent) => parent.items.push(Item::Comp(done)),
            None if root.is_none() => *root = Some(done),
            None => {}
        }
    }

    let mut stack: Vec<Block> = Vec::new();
    let mut root: Option<Block> = None;

    for line in lines {
        let Some((name, _, value)) = split_line(line) else {
            continue;
        };
        match name.as_str() {
            "BEGIN" => {
                let kind = value.to_ascii_uppercase();
                stack.push(Block {
                    begin: line.clone(),
                    end: format!("END:{kind}"),
                    kind,
                    items: Vec::new(),
                });
            }
            "END" => {
                let Some(mut done) = stack.pop() else {
                    continue;
                };
                done.end = line.clone();
                finished(done, &mut stack, &mut root);
            }
            _ => {
                if let Some(b) = stack.last_mut() {
                    b.items.push(Item::Prop {
                        name,
                        raw: line.clone(),
                    });
                }
            }
        }
    }
    while let Some(done) = stack.pop() {
        finished(done, &mut stack, &mut root);
    }
    root
}

/// Back to text. CRLF throughout, per RFC 5545 3.1.
///
/// Lines come back unfolded. 3.1 says a line SHOULD NOT exceed 75 octets, not
/// MUST NOT, and `merge` already emits unfolded lines for the same reason:
/// re-folding is a second rewriting of the client's own bytes for no gain.
fn write_block(out: &mut String, b: &Block) {
    out.push_str(&b.begin);
    out.push_str("\r\n");
    for item in &b.items {
        match item {
            Item::Prop { raw, .. } => {
                out.push_str(raw);
                out.push_str("\r\n");
            }
            Item::Comp(c) => write_block(out, c),
        }
    }
    out.push_str(&b.end);
    out.push_str("\r\n");
}

/// Just enough of a block parsed to place it in time. The lines are the same
/// ones; this is the view of them the recurrence rules need.
fn component_of(b: &Block, zones: &crate::timezone::Zones) -> Component {
    let mut c = Component::empty(b.kind.clone());
    for item in &b.items {
        if let Item::Prop { raw, .. } = item {
            if let Some((name, params, value)) = split_line(raw) {
                let mut prop = Prop {
                    name,
                    params,
                    value,
                    raw: raw.clone(),
                    instant: None,
                };
                prop.instant = resolve_instant(&prop, zones);
                c.props.push(prop);
            }
        }
    }
    c.tz = c
        .prop("DTSTART")
        .and_then(|p| p.param("TZID"))
        .and_then(|t| zones.iana(t));
    finish(&mut c);
    c
}

/// Partial retrieval, RFC 4791 9.6.1/9.6.4/9.6.5.
///
/// Returns `None` when the selection names a component this object does not
/// have at that level, which is how an entirely unmatched request ends up
/// empty rather than silently whole.
fn select(b: &Block, sel: &CompSelect) -> Option<Block> {
    if !b.kind.eq_ignore_ascii_case(&sel.name) {
        return None;
    }
    let mut out = b.shell();
    for item in &b.items {
        match item {
            Item::Prop { name, .. } => {
                if sel.allprop || sel.props.iter().any(|p| p.eq_ignore_ascii_case(name)) {
                    out.items.push(item.clone());
                }
            }
            Item::Comp(c) => {
                if sel.allcomp {
                    out.items.push(item.clone());
                } else if let Some(sub) = sel
                    .comps
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(&c.kind))
                {
                    if let Some(kept) = select(c, sub) {
                        out.items.push(Item::Comp(kept));
                    }
                }
            }
        }
    }
    Some(out)
}

/// `YYYYMMDDTHHMMSSZ`, or `;VALUE=DATE:YYYYMMDD` for a whole-day component.
///
/// RFC 4791 9.6.5 requires expanded instances to carry UTC times, which is
/// also the only form this server can honestly write: it reads `TZID=` as UTC
/// already, so keeping the original parameter would claim a conversion that
/// never happened.
fn stamp_line(name: &str, t: DateTime<Utc>, all_day: bool) -> String {
    if all_day {
        format!("{name};VALUE=DATE:{}", t.format("%Y%m%d"))
    } else {
        format!("{name}:{}", t.format("%Y%m%dT%H%M%SZ"))
    }
}

fn is_recurrence_prop(name: &str) -> bool {
    matches!(name, "RRULE" | "RDATE" | "EXDATE" | "EXRULE")
}

/// `RDATE`/`EXDATE` with every value pinned to UTC, for `utc_rule`.
fn utc_dates(p: &Prop, tz: Option<chrono_tz::Tz>) -> String {
    let is_date = p.param("VALUE").map(|v| v.eq_ignore_ascii_case("DATE")) == Some(true);
    // An EXDATE carries its own TZID, and falls back to the component's when
    // it has none. Reading it in the wrong zone shifts it off the occurrence
    // it was meant to cancel, and the exception then silently does nothing.
    let zone = p
        .param("TZID")
        .and_then(|t| <chrono_tz::Tz as std::str::FromStr>::from_str(t).ok())
        .or(tz);
    let mut out = Vec::new();
    for v in p.value.split(',') {
        match parse_datetime_in(v, is_date || v.len() == 8, zone) {
            Some(t) => out.push(t.format("%Y%m%dT%H%M%SZ").to_string()),
            // A PERIOD-valued RDATE, or anything else not modelled here. The
            // line that arrived is a better answer than a mangled one.
            None => return p.raw.clone(),
        }
    }
    format!("{}:{}", p.name, out.join(","))
}

/// The recurrence block with every date in it pinned to UTC.
///
/// `Component::recurrence` hands the engine the lines as they arrived, and a
/// floating or `VALUE=DATE` DTSTART carries no zone -- so the engine reads it
/// in the machine's local time while every other date in this module is read
/// as UTC. For a `time-range` filter the two differ by at most the local
/// offset and the answer is still yes-or-no. For an expansion the offset is
/// the difference between the 5th and the 4th, and it ends up in the response
/// as a date the client then displays.
///
/// EXDATE and RDATE are converted with it: they have to match the generated
/// occurrences exactly, so moving DTSTART without them would silently stop an
/// exception from applying.
fn utc_rule(c: &Component) -> Option<String> {
    c.recurrence.as_ref()?;
    let start = c.start?;

    // A zone, when there is one, is handed over rather than resolved away.
    // Collapsing the series to a single UTC instant first is the subtle way
    // to get this wrong: a weekly 09:00 meeting in Zurich is 08:00Z until the
    // last Sunday in March and 07:00Z after it, and a rule anchored to one of
    // those produces the other one's time for half the year. The engine knows
    // the zone's rules; arithmetic on an instant does not.
    let mut out = match (c.tz, c.prop("DTSTART")) {
        (Some(tz), Some(dtstart)) => format!("DTSTART;TZID={}:{}", tz.name(), dtstart.value),
        _ => format!("DTSTART:{}", start.format("%Y%m%dT%H%M%SZ")),
    };
    for p in &c.props {
        match p.name.as_str() {
            "RRULE" => {
                out.push('\n');
                out.push_str(&p.raw);
            }
            "RDATE" | "EXDATE" => {
                out.push('\n');
                out.push_str(&utc_dates(p, c.tz));
            }
            _ => {}
        }
    }
    Some(out)
}

/// One occurrence of `master`, as lines.
///
/// Everything that is not a date is the master's own line, unchanged. DURATION
/// is deliberately among those: it is the same length for every instance, so
/// the line that arrived is still the right one and rewriting it would only
/// lose its formatting.
fn instance(master: &Block, c: &Component, occ: DateTime<Utc>, span: Duration) -> Block {
    let mut out = master.shell();
    let all_day = c.all_day;
    let mut placed = false;
    for item in &master.items {
        match item {
            Item::Prop { name, .. } if is_recurrence_prop(name) => {}
            // The master has none; a stale one would contradict the id below.
            Item::Prop { name, .. } if name == "RECURRENCE-ID" => {}
            Item::Prop { name, .. } if name == "DTSTART" => {
                out.items.push(Item::Prop {
                    name: "DTSTART".into(),
                    raw: stamp_line("DTSTART", occ, all_day),
                });
                out.items.push(Item::Prop {
                    name: "RECURRENCE-ID".into(),
                    raw: stamp_line("RECURRENCE-ID", occ, all_day),
                });
                placed = true;
            }
            Item::Prop { name, .. } if name == "DTEND" => out.items.push(Item::Prop {
                name: "DTEND".into(),
                raw: stamp_line("DTEND", occ + span, all_day),
            }),
            Item::Prop { name, .. } if name == "DUE" => out.items.push(Item::Prop {
                name: "DUE".into(),
                raw: stamp_line("DUE", occ + span, all_day),
            }),
            // VALARMs belong to the instance and travel with it untouched.
            _ => out.items.push(item.clone()),
        }
    }
    if !placed {
        out.items.insert(
            0,
            Item::Prop {
                name: "RECURRENCE-ID".into(),
                raw: stamp_line("RECURRENCE-ID", occ, all_day),
            },
        );
    }
    out
}

/// An override, with any recurrence property removed. RFC 4791 9.6.5 forbids
/// them in expanded output, and an override carrying an RRULE would make a
/// client re-expand a set the server has already expanded for it.
fn without_recurrence(b: &Block) -> Block {
    let mut out = b.shell();
    for item in &b.items {
        match item {
            Item::Prop { name, .. } if is_recurrence_prop(name) => {}
            _ => out.items.push(item.clone()),
        }
    }
    out
}

/// `<C:expand>` -- RFC 4791 9.6.5.
///
/// The recurrence set becomes one component per instance, each with a
/// RECURRENCE-ID, its own DTSTART/DTEND, and none of the rules that generated
/// it. The occurrences come from `occurrences_in`, the same expander
/// `time-range` filtering uses: a second one would be a second set of answers
/// to the same question.
fn expand_set(cal: &Block, range: Range, zones: &crate::timezone::Zones) -> Block {
    let (from, to) = range.bounds();
    let mut out = cal.shell();

    // Calendar-level properties belong to the wrapper and are untouched.
    for item in &cal.items {
        if let Item::Prop { .. } = item {
            out.items.push(item.clone());
        }
    }

    let parts: Vec<(Block, Component)> = cal
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Comp(b) => Some((b.clone(), component_of(b, zones))),
            _ => None,
        })
        .collect();

    // VTIMEZONE is dropped rather than kept: 9.6.5 requires expanded
    // instances to carry no reference to one, and every stamp written below
    // is UTC, so the definitions have nothing left to serve.
    let mut used: Vec<bool> = parts
        .iter()
        .map(|(b, _)| b.kind.eq_ignore_ascii_case("VTIMEZONE"))
        .collect();

    for i in 0..parts.len() {
        if used[i] || parts[i].1.instant("RECURRENCE-ID").is_some() {
            // Overrides are emitted by the master whose instance they
            // replace, not on their own account.
            continue;
        }
        used[i] = true;
        let comp = &parts[i].1;
        let Some(start) = comp.start else {
            // Nothing to place in time, so expansion has no opinion about it.
            out.items.push(Item::Comp(parts[i].0.clone()));
            continue;
        };
        let span = comp.end.unwrap_or(start) - start;
        let Some(rule) = utc_rule(comp) else {
            if overlaps_in(comp, None, from, to) {
                out.items.push(Item::Comp(without_recurrence(&parts[i].0)));
            }
            continue;
        };
        for occ in occurrences_in(&rule, from - span, to) {
            let override_at = (0..parts.len()).find(|&j| {
                j != i
                    && !used[j]
                    && parts[j].1.uid == comp.uid
                    && parts[j].1.instant("RECURRENCE-ID") == Some(occ)
            });
            match override_at {
                Some(j) => {
                    used[j] = true;
                    if overlaps_in(&parts[j].1, None, from, to) {
                        out.items.push(Item::Comp(without_recurrence(&parts[j].0)));
                    }
                }
                None => {
                    let inst = instance(&parts[i].0, comp, occ, span);
                    if overlaps_in(&component_of(&inst, zones), None, from, to) {
                        out.items.push(Item::Comp(inst));
                    }
                }
            }
        }
    }

    // An override whose RECURRENCE-ID the rule never produces -- an instance
    // that was moved and then EXDATEd, say. Dropping it would lose an event
    // the client knows about; a superset never makes a client wrong.
    for i in 0..parts.len() {
        if !used[i] && overlaps_in(&parts[i].1, None, from, to) {
            out.items.push(Item::Comp(without_recurrence(&parts[i].0)));
        }
    }
    out
}

/// `<C:limit-recurrence-set>` -- RFC 4791 9.6.6.
///
/// The master stays whole, rules and all; only the overrides are filtered. The
/// difference from `expand` is the whole point: the client still gets the rule
/// and expands it itself, and only the exceptions it cannot derive are sent.
fn limit_overrides(cal: &Block, range: Range, zones: &crate::timezone::Zones) -> Block {
    let (from, to) = range.bounds();
    let mut out = cal.shell();
    for item in &cal.items {
        match item {
            Item::Prop { .. } => out.items.push(item.clone()),
            Item::Comp(b) => {
                let c = component_of(b, zones);
                // VTIMEZONE is infrastructure and the master is what the
                // overrides are exceptions to -- dropping either leaves the
                // client with instances it cannot place.
                let keep = b.kind.eq_ignore_ascii_case("VTIMEZONE")
                    || c.instant("RECURRENCE-ID").is_none()
                    || overlaps_in(&c, None, from, to);
                if keep {
                    out.items.push(item.clone());
                }
            }
        }
    }
    out
}

/// One `start/end` or `start/duration` out of a FREEBUSY value (RFC 5545
/// 3.3.9). The duration form is tried first: it is the only one that starts
/// with a `P`, so there is no ambiguity to resolve.
fn period(v: &str) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let (a, b) = v.split_once('/')?;
    let start = parse_datetime(a, a.len() == 8)?;
    let end = match parse_duration(b) {
        Some(d) => start + d,
        None => parse_datetime(b, b.len() == 8)?,
    };
    Some((start, end))
}

/// `<C:limit-freebusy-set>` -- RFC 4791 9.6.7.
///
/// Only the FREEBUSY period values overlapping the window are returned, and a
/// property left with none of them goes entirely. This applies to VFREEBUSY
/// components a client has *stored* in the collection, which is a different
/// thing from the VFREEBUSY this server computes for a `free-busy-query`:
/// that report answers with a bare calendar body and never carries a
/// `<calendar-data>` for this to reach.
fn limit_freebusy(cal: &Block, range: Range) -> Block {
    let (from, to) = range.bounds();
    let mut out = cal.shell();
    for item in &cal.items {
        match item {
            Item::Comp(b) if b.kind.eq_ignore_ascii_case("VFREEBUSY") => {
                out.items.push(Item::Comp(trim_freebusy(b, from, to)));
            }
            _ => out.items.push(item.clone()),
        }
    }
    out
}

fn trim_freebusy(b: &Block, from: DateTime<Utc>, to: DateTime<Utc>) -> Block {
    let mut out = b.shell();
    for item in &b.items {
        let Item::Prop { name, raw } = item else {
            out.items.push(item.clone());
            continue;
        };
        if name != "FREEBUSY" {
            out.items.push(item.clone());
            continue;
        }
        let (Some(colon), Some((_, _, value))) = (find_value_colon(raw), split_line(raw)) else {
            out.items.push(item.clone());
            continue;
        };
        let all: Vec<&str> = value.split(',').collect();
        let kept: Vec<&str> = all
            .iter()
            .copied()
            .filter(|v| match period(v) {
                // Half-open, like every other range in this module.
                Some((s, e)) => s < to && e > from,
                // A period this does not model. Kept: deleting a client's
                // data on the strength of a parse failure is the worse of the
                // two errors by a wide margin.
                None => true,
            })
            .collect();
        if kept.is_empty() {
            continue;
        }
        if kept.len() == all.len() {
            // Nothing was trimmed, so the line that arrived goes out as it
            // arrived -- parameters, spacing and all.
            out.items.push(item.clone());
        } else {
            // Everything up to the value colon is the client's own
            // `FREEBUSY;FBTYPE=…` header and is reused rather than rebuilt.
            out.items.push(Item::Prop {
                name: name.clone(),
                raw: format!("{}:{}", &raw[..colon], kept.join(",")),
            });
        }
    }
    out
}

/// The bytes that go inside a `<C:calendar-data>`, given what was asked for.
///
/// **This is the one place the module's no-re-serialisation rule is relaxed,
/// and the only place it is safe to relax it.** Everywhere else, the stored
/// object goes out as the client wrote it, because the client may compare its
/// own formatting, ordering and X- properties against what comes back.
/// `expand` and partial retrieval cannot do that: an instance that was never
/// in the file has no original lines, and a `<C:prop name="UID"/>` is a
/// request for *fewer* bytes than arrived. So text is produced here -- but by
/// filtering and rewriting the lines that arrived rather than by printing a
/// parsed struct, and only ever into a response body. Nothing on this path is
/// written back to the store, so the stored bytes are still the client's own.
///
/// A view that asks for nothing is still answered verbatim, which keeps the
/// common case -- a plain `<C:calendar-data/>` -- byte-identical to before.
pub fn render(ics: &str, view: &CalendarView) -> String {
    if view.is_verbatim() {
        return ics.to_string();
    }
    let Some(root) = blocks(&unfold(ics)) else {
        return ics.to_string();
    };

    // RFC 4791's content model makes these two alternatives, not a pair:
    // `(expand | limit-recurrence-set)?`. Expansion already decides which
    // overrides survive, so running both would filter a set that no longer
    // has overrides in it.
    // The zone table is read from the object itself, before any of it is
    // rewritten: expansion drops the VTIMEZONE components (9.6.5 forbids
    // referring to them) and would otherwise be throwing away the very
    // definitions it needs to do the conversion 9.6.5 also requires.
    let zones = parse_calendar(ics)
        .map(|c| crate::timezone::Zones::from_calendar(&c))
        .unwrap_or_default();

    let mut cal = match (view.expand, view.limit_recurrence_set) {
        (Some(r), _) => expand_set(&root, r, &zones),
        (None, Some(r)) => limit_overrides(&root, r, &zones),
        (None, None) => root,
    };

    // Not an alternative to the two above: the content model is
    // `(expand | limit-recurrence-set)?, limit-freebusy-set?`, so it composes
    // with either, and it is applied after whichever ran.
    if let Some(r) = view.limit_freebusy_set {
        cal = limit_freebusy(&cal, r);
    }

    if let Some(sel) = &view.comp {
        match select(&cal, sel) {
            Some(c) => cal = c,
            // The selection named something this object is not. Returning the
            // whole object instead would answer a question nobody asked.
            None => return String::new(),
        }
    }

    let mut out = String::new();
    write_block(&mut out, &cal);
    out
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

/// `<C:calendar-data>` views: expansion, override limiting, partial retrieval.
#[cfg(test)]
mod view_tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn range(from: &str, to: &str) -> Range {
        Range {
            start: Some(at(from)),
            end: Some(at(to)),
        }
    }

    /// A weekly Monday standup with one moved instance and a timezone.
    const SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Example//EN\r\n\
BEGIN:VTIMEZONE\r\nTZID:UTC\r\nEND:VTIMEZONE\r\n\
BEGIN:VEVENT\r\nUID:series\r\nDTSTAMP:20260101T000000Z\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=4\r\nSUMMARY:Standup\r\nX-VENDOR-THING:keep me\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:series\r\nDTSTAMP:20260101T000000Z\r\n\
RECURRENCE-ID:20260119T090000Z\r\nDTSTART:20260119T140000Z\r\nDTEND:20260119T150000Z\r\n\
SUMMARY:Standup, moved\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    fn events(ics: &str) -> Vec<Component> {
        parse_calendar(ics)
            .unwrap()
            .children
            .into_iter()
            .filter(|c| c.kind == "VEVENT")
            .collect()
    }

    #[test]
    fn a_view_that_asks_for_nothing_returns_the_stored_bytes() {
        // The whole reason the module refuses to re-serialise. A plain
        // <C:calendar-data/> must still be byte-for-byte what was stored,
        // X- properties, ordering, folding and all.
        let out = render(SERIES, &CalendarView::default());
        assert_eq!(out, SERIES);
    }

    #[test]
    fn expand_turns_a_rule_into_one_component_per_instance() {
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-01-20T00:00:00Z")),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        let evs = events(&out);
        // 5th, 12th, 19th -- the 26th is outside the window.
        assert_eq!(evs.len(), 3, "{out}");
        assert_eq!(
            evs.iter()
                .map(|e| e.prop("RECURRENCE-ID").unwrap().value.clone())
                .collect::<Vec<_>>(),
            vec!["20260105T090000Z", "20260112T090000Z", "20260119T090000Z"]
        );
        // Each instance is placed at its own time, not the master's.
        assert_eq!(evs[1].prop("DTSTART").unwrap().value, "20260112T090000Z");
        assert_eq!(evs[1].prop("DTEND").unwrap().value, "20260112T100000Z");
    }

    #[test]
    fn expanded_instances_carry_no_recurrence_properties() {
        // RFC 4791 9.6.5. An instance that still holds its RRULE makes the
        // client expand a set the server has already expanded for it, and the
        // same meeting appears several times.
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-02-01T00:00:00Z")),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        assert!(!out.contains("RRULE"), "{out}");
        assert!(!out.contains("RDATE"), "{out}");
        assert!(!out.contains("EXDATE"), "{out}");
        // 9.6.5 again: no VTIMEZONE, because every stamp above is now UTC.
        assert!(!out.contains("BEGIN:VTIMEZONE"), "{out}");
        // The wrapper's own properties survive -- a VCALENDAR with no VERSION
        // is not a calendar.
        assert!(out.contains("VERSION:2.0"), "{out}");
    }

    #[test]
    fn an_override_replaces_the_instance_it_overrides() {
        // The 19th was moved to 14:00. Expanding must yield the moved event
        // once, not the moved one and the generated one as well.
        let view = CalendarView {
            expand: Some(range("2026-01-19T00:00:00Z", "2026-01-20T00:00:00Z")),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        let evs = events(&out);
        assert_eq!(evs.len(), 1, "{out}");
        assert_eq!(evs[0].prop("DTSTART").unwrap().value, "20260119T140000Z");
        assert_eq!(evs[0].prop("SUMMARY").unwrap().value, "Standup, moved");
    }

    #[test]
    fn expansion_keeps_the_lines_it_did_not_have_to_touch() {
        // The point of rewriting lines rather than printing a struct: a
        // property the server has never heard of comes back as it arrived.
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-01-06T00:00:00Z")),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        assert!(out.contains("X-VENDOR-THING:keep me"), "{out}");
    }

    #[test]
    fn an_all_day_series_expands_as_dates_not_timestamps() {
        // DTSTART;VALUE=DATE rewritten as a UTC timestamp turns a holiday
        // into a midnight appointment in every client west of Greenwich.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:h\r\n\
DTSTART;VALUE=DATE:20260105\r\nRRULE:FREQ=DAILY;COUNT=3\r\nSUMMARY:Holiday\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-01-08T00:00:00Z")),
            ..Default::default()
        };
        let out = render(ics, &view);
        assert!(out.contains("DTSTART;VALUE=DATE:20260106"), "{out}");
        assert!(out.contains("RECURRENCE-ID;VALUE=DATE:20260107"), "{out}");
    }

    #[test]
    fn a_floating_dtstart_expands_where_this_server_says_it_is() {
        // No `Z`, so the recurrence engine would read it in the machine's
        // local time while every other date here is read as UTC. On a
        // developer machine east of Greenwich that shifts the whole series
        // back a day, and the wrong dates go out in the response. The test
        // would pass by accident in UTC, which is exactly why it is written
        // against an absolute expectation rather than against `Local`.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:f\r\n\
DTSTART:20260105T090000\r\nDTEND:20260105T100000\r\nRRULE:FREQ=DAILY;COUNT=3\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-01-08T00:00:00Z")),
            ..Default::default()
        };
        let out = render(ics, &view);
        assert_eq!(out.matches("BEGIN:VEVENT").count(), 3, "{out}");
        assert!(out.contains("DTSTART:20260105T090000Z"), "{out}");
        assert!(out.contains("DTSTART:20260107T090000Z"), "{out}");
    }

    #[test]
    fn an_exdate_still_applies_after_the_rule_is_pinned_to_utc() {
        // Moving DTSTART to UTC without moving EXDATE with it would leave the
        // exception matching nothing, and the instance the client deleted
        // would come back.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\n\
DTSTART:20260105T090000\r\nDTEND:20260105T100000\r\nRRULE:FREQ=DAILY;COUNT=3\r\n\
EXDATE:20260106T090000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-01-08T00:00:00Z")),
            ..Default::default()
        };
        let out = render(ics, &view);
        assert_eq!(out.matches("BEGIN:VEVENT").count(), 2, "{out}");
        assert!(!out.contains("20260106T090000"), "{out}");
    }

    #[test]
    fn an_rdate_adds_an_instance_the_rule_does_not_generate() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:rd\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\nRRULE:FREQ=WEEKLY;COUNT=1\r\n\
RDATE:20260107T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-01-08T00:00:00Z")),
            ..Default::default()
        };
        let out = render(ics, &view);
        assert!(out.contains("RECURRENCE-ID:20260107T090000Z"), "{out}");
    }

    #[test]
    fn a_duration_is_left_alone_because_it_is_the_same_for_every_instance() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:d\r\n\
DTSTART:20260105T090000Z\r\nDURATION:PT90M\r\nRRULE:FREQ=DAILY;COUNT=2\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-01-07T00:00:00Z")),
            ..Default::default()
        };
        let out = render(ics, &view);
        assert_eq!(out.matches("DURATION:PT90M").count(), 2, "{out}");
        assert!(out.contains("DTSTART:20260106T090000Z"), "{out}");
    }

    #[test]
    fn a_non_recurring_event_outside_the_window_is_not_returned() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:one\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            expand: Some(range("2026-02-01T00:00:00Z", "2026-02-02T00:00:00Z")),
            ..Default::default()
        };
        assert!(events(&render(ics, &view)).is_empty());
    }

    #[test]
    fn limit_recurrence_set_keeps_the_master_and_drops_distant_overrides() {
        // The difference from expand: the rule survives, so the client still
        // expands it itself and only the exceptions travel.
        let view = CalendarView {
            limit_recurrence_set: Some(range("2026-01-05T00:00:00Z", "2026-01-13T00:00:00Z")),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        assert!(out.contains("RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=4"), "{out}");
        // The 19th's override is outside the window.
        assert!(!out.contains("Standup, moved"), "{out}");
        assert_eq!(events(&out).len(), 1, "{out}");
        // VTIMEZONE is infrastructure here, not something to strip: nothing
        // was converted, so the references are still live.
        assert!(out.contains("BEGIN:VTIMEZONE"), "{out}");
    }

    #[test]
    fn limit_recurrence_set_keeps_an_override_inside_the_window() {
        let view = CalendarView {
            limit_recurrence_set: Some(range("2026-01-19T00:00:00Z", "2026-01-20T00:00:00Z")),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        assert!(out.contains("Standup, moved"), "{out}");
        assert_eq!(events(&out).len(), 2, "master plus the override: {out}");
    }

    #[test]
    fn partial_retrieval_returns_only_the_named_properties() {
        let view = CalendarView {
            comp: Some(CompSelect {
                name: "VCALENDAR".into(),
                props: vec!["VERSION".into()],
                comps: vec![CompSelect {
                    name: "VEVENT".into(),
                    props: vec!["UID".into(), "DTSTART".into()],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        assert!(out.contains("VERSION:2.0"), "{out}");
        assert!(out.contains("UID:series"), "{out}");
        assert!(out.contains("DTSTART:20260105T090000Z"), "{out}");
        // Named nothing, so returned nothing -- RFC 4791 9.6.1's content
        // model is `((allprop | prop*), (allcomp | comp*))`, and a <comp>
        // that lists no properties has asked for none, not for all.
        assert!(!out.contains("SUMMARY"), "{out}");
        assert!(!out.contains("PRODID"), "{out}");
        assert!(!out.contains("DTEND"), "{out}");
        // VTIMEZONE was not named either.
        assert!(!out.contains("BEGIN:VTIMEZONE"), "{out}");
    }

    #[test]
    fn allprop_and_allcomp_mean_everything_at_that_level() {
        let view = CalendarView {
            comp: Some(CompSelect {
                name: "VCALENDAR".into(),
                allcomp: true,
                props: vec!["VERSION".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        assert!(out.contains("BEGIN:VTIMEZONE"), "{out}");
        assert!(out.contains("SUMMARY:Standup"), "{out}");
        assert!(
            !out.contains("PRODID"),
            "allcomp says nothing about props: {out}"
        );

        let view = CalendarView {
            comp: Some(CompSelect {
                name: "VCALENDAR".into(),
                allprop: true,
                comps: vec![CompSelect {
                    name: "VEVENT".into(),
                    props: vec!["UID".into()],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        assert!(out.contains("PRODID:-//Example//EN"), "{out}");
        assert!(!out.contains("SUMMARY"), "{out}");
        assert!(!out.contains("BEGIN:VTIMEZONE"), "{out}");
    }

    #[test]
    fn a_selection_that_names_another_component_returns_nothing() {
        // Returning the whole object would answer a question nobody asked,
        // and the client has no way to tell the two apart.
        let view = CalendarView {
            comp: Some(CompSelect {
                name: "VCARD".into(),
                allprop: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(render(SERIES, &view), "");
    }

    #[test]
    fn expand_and_a_selection_compose() {
        // The modifiers are not alternatives: a client may ask for the
        // instances *and* for only two properties of each.
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-01-13T00:00:00Z")),
            comp: Some(CompSelect {
                name: "VCALENDAR".into(),
                comps: vec![CompSelect {
                    name: "VEVENT".into(),
                    props: vec!["UID".into(), "RECURRENCE-ID".into()],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = render(SERIES, &view);
        assert_eq!(out.matches("BEGIN:VEVENT").count(), 2, "{out}");
        assert!(out.contains("RECURRENCE-ID:20260112T090000Z"), "{out}");
        assert!(!out.contains("DTSTART"), "{out}");
        assert!(!out.contains("SUMMARY"), "{out}");
    }

    /// A stored VFREEBUSY with three busy periods on three different days.
    const BUSY: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VFREEBUSY\r\nUID:fb\r\n\
DTSTART:20260105T000000Z\r\nDTEND:20260108T000000Z\r\n\
FREEBUSY;FBTYPE=BUSY:20260105T090000Z/PT1H,20260106T090000Z/20260106T100000Z,\
20260107T090000Z/PT1H\r\n\
ORGANIZER:mailto:a@example.com\r\nEND:VFREEBUSY\r\nEND:VCALENDAR\r\n";

    #[test]
    fn limit_freebusy_set_keeps_only_the_periods_in_range() {
        let view = CalendarView {
            limit_freebusy_set: Some(range("2026-01-06T00:00:00Z", "2026-01-07T00:00:00Z")),
            ..Default::default()
        };
        let out = render(BUSY, &view);
        assert!(out.contains("20260106T090000Z/20260106T100000Z"), "{out}");
        assert!(!out.contains("20260105T090000Z"), "{out}");
        assert!(!out.contains("20260107T090000Z"), "{out}");
        // The client's own parameters on the surviving line are its own.
        assert!(out.contains("FREEBUSY;FBTYPE=BUSY:"), "{out}");
        // Everything that is not a FREEBUSY period is untouched.
        assert!(out.contains("ORGANIZER:mailto:a@example.com"), "{out}");
        assert!(out.contains("DTSTART:20260105T000000Z"), "{out}");
    }

    #[test]
    fn a_freebusy_property_with_nothing_left_in_range_goes_entirely() {
        let view = CalendarView {
            limit_freebusy_set: Some(range("2026-02-01T00:00:00Z", "2026-02-02T00:00:00Z")),
            ..Default::default()
        };
        let out = render(BUSY, &view);
        // "BEGIN:VFREEBUSY" contains "FREEBUSY", so the property has to be
        // looked for as a line of its own rather than as a substring.
        assert!(!out.lines().any(|l| l.starts_with("FREEBUSY")), "{out}");
        // The component itself stays -- 9.6.7 limits the periods, not the
        // VFREEBUSY, and a client still needs the DTSTART/DTEND that say
        // which window was reported on.
        assert!(out.contains("BEGIN:VFREEBUSY"), "{out}");
        assert!(out.contains("UID:fb"), "{out}");
    }

    #[test]
    fn a_fully_in_range_freebusy_line_is_not_rewritten() {
        // The rule the whole module runs on: if nothing had to change, the
        // bytes that arrived are the bytes that go out.
        let view = CalendarView {
            limit_freebusy_set: Some(range("2026-01-01T00:00:00Z", "2026-02-01T00:00:00Z")),
            ..Default::default()
        };
        assert_eq!(render(BUSY, &view), BUSY);
    }

    #[test]
    fn limit_freebusy_set_leaves_an_object_with_no_vfreebusy_alone() {
        let view = CalendarView {
            limit_freebusy_set: Some(range("2026-01-05T00:00:00Z", "2026-01-06T00:00:00Z")),
            ..Default::default()
        };
        assert_eq!(render(SERIES, &view), SERIES);
    }

    #[test]
    fn a_period_that_does_not_parse_is_kept_rather_than_dropped() {
        // Deleting a client's data because this parser did not recognise it
        // is much the worse of the two available mistakes.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VFREEBUSY\r\nUID:fb\r\n\
FREEBUSY:something-else-entirely\r\nEND:VFREEBUSY\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            limit_freebusy_set: Some(range("2026-02-01T00:00:00Z", "2026-02-02T00:00:00Z")),
            ..Default::default()
        };
        assert!(render(ics, &view).contains("FREEBUSY:something-else-entirely"));
    }

    #[test]
    fn a_valarm_travels_with_the_instance_it_belongs_to() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\nRRULE:FREQ=DAILY;COUNT=2\r\n\
BEGIN:VALARM\r\nTRIGGER:-PT15M\r\nACTION:DISPLAY\r\nEND:VALARM\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            expand: Some(range("2026-01-05T00:00:00Z", "2026-01-07T00:00:00Z")),
            ..Default::default()
        };
        let out = render(ics, &view);
        assert_eq!(out.matches("BEGIN:VALARM").count(), 2, "{out}");
    }

    #[test]
    fn lines_keep_their_place_relative_to_sub_components() {
        // A line tree rather than a reprint of `Component`: that struct keeps
        // properties and children in separate lists, so rebuilding from it
        // would move this ORGANIZER after the VALARM.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\nDTSTART:20260105T090000Z\r\n\
BEGIN:VALARM\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\n\
ORGANIZER:mailto:a@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            comp: Some(CompSelect {
                name: "VCALENDAR".into(),
                allcomp: true,
                allprop: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = render(ics, &view);
        assert!(
            out.find("END:VALARM").unwrap() < out.find("ORGANIZER").unwrap(),
            "{out}"
        );
    }

    #[test]
    fn a_tzid_is_converted_rather_than_read_as_utc() {
        // The bug this whole module exists for: 09:00 in Zurich is 08:00Z,
        // and reading it as 09:00Z put every such event an hour late in the
        // index -- enough to fall out of a time-range query at the boundary.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:z\r\n\
DTSTART;TZID=Europe/Zurich:20260105T090000\r\n\
DTEND;TZID=Europe/Zurich:20260105T100000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let c = parse(ics).unwrap();
        assert_eq!(c.start.unwrap().to_rfc3339(), "2026-01-05T08:00:00+00:00");
        assert_eq!(c.end.unwrap().to_rfc3339(), "2026-01-05T09:00:00+00:00");
    }

    #[test]
    fn a_weekly_meeting_keeps_its_local_time_across_a_dst_change() {
        // The one that cannot be got right by converting once. 09:00 Zurich
        // is 08:00Z in March and 07:00Z in April; a series anchored to either
        // instant and stepped by seven days produces the wrong one for half
        // the year, and the client shows the meeting an hour out.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:w\r\n\
DTSTART;TZID=Europe/Zurich:20260322T090000\r\n\
DTEND;TZID=Europe/Zurich:20260322T100000\r\n\
RRULE:FREQ=WEEKLY;COUNT=3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            expand: Some(Range {
                start: Some(at("2026-03-01T00:00:00Z")),
                end: Some(at("2026-04-30T00:00:00Z")),
            }),
            ..Default::default()
        };
        let out = render(ics, &view);
        // 22 March is before the change (UTC+1), 29 March and 5 April after
        // it (UTC+2). All three are 09:00 where the organiser lives.
        assert!(out.contains("DTSTART:20260322T080000Z"), "{out}");
        assert!(out.contains("DTSTART:20260329T070000Z"), "{out}");
        assert!(out.contains("DTSTART:20260405T070000Z"), "{out}");
    }

    #[test]
    fn an_exdate_in_the_same_zone_still_cancels_its_occurrence() {
        // EXDATE has to land on the instant the rule generated. Read in the
        // wrong zone it misses by the offset and the exception does nothing
        // at all -- silently, since a rule that cancels nothing looks exactly
        // like a rule with no exception.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\n\
DTSTART;TZID=Europe/Zurich:20260105T090000\r\n\
DTEND;TZID=Europe/Zurich:20260105T100000\r\n\
RRULE:FREQ=DAILY;COUNT=3\r\n\
EXDATE;TZID=Europe/Zurich:20260106T090000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let view = CalendarView {
            expand: Some(Range {
                start: Some(at("2026-01-01T00:00:00Z")),
                end: Some(at("2026-01-10T00:00:00Z")),
            }),
            ..Default::default()
        };
        let out = render(ics, &view);
        assert!(out.contains("DTSTART:20260105T080000Z"), "{out}");
        assert!(
            !out.contains("DTSTART:20260106T080000Z"),
            "the 6th was excluded: {out}"
        );
        assert!(out.contains("DTSTART:20260107T080000Z"), "{out}");
    }

    #[test]
    fn an_unbounded_rule_has_no_recorded_end() {
        // NULL rather than a date. Any date would be a claim that the series
        // stops there, and a query past it would skip the object.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:w\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=WEEKLY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let (first, last) = horizon(&parse_calendar(ics).unwrap());
        assert_eq!(first.unwrap().to_rfc3339(), "2026-01-05T09:00:00+00:00");
        assert_eq!(last, None, "an unbounded rule must record no end");
    }

    #[test]
    fn a_bounded_rule_reaches_its_last_occurrence() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:w\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=WEEKLY;COUNT=4\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let (_, last) = horizon(&parse_calendar(ics).unwrap());
        // Four Mondays from 5 January is the 26th, ending at 10:00.
        assert_eq!(last.unwrap().to_rfc3339(), "2026-01-26T10:00:00+00:00");
    }

    #[test]
    fn an_override_outside_the_master_widens_the_extent() {
        // A single instance moved to June. The master's own dates say
        // January, and a horizon taken from it alone would skip this object
        // for exactly the query that should find it.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:m\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
RRULE:FREQ=WEEKLY;COUNT=2\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:m\r\nRECURRENCE-ID:20260112T090000Z\r\n\
DTSTART:20260615T090000Z\r\nDTEND:20260615T100000Z\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";
        let (_, last) = horizon(&parse_calendar(ics).unwrap());
        assert_eq!(last.unwrap().to_rfc3339(), "2026-06-15T10:00:00+00:00");
    }

    #[test]
    fn a_dateless_task_has_no_extent_at_all() {
        // RFC 4791 9.9 puts a VTODO with no dates in *every* range. Recording
        // bounds for it would be inventing them, and the query would then
        // skip it from ranges it belongs to.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:t\r\n\
SUMMARY:Someday\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        assert_eq!(horizon(&parse_calendar(ics).unwrap()), (None, None));
    }
}
