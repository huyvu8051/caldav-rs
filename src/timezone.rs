//! Turning `TZID=` into an actual offset.
//!
//! Until this existed, `DTSTART;TZID=Europe/Zurich:20260105T090000` was read
//! as 09:00 UTC. The error was bounded -- at most the zone's offset -- and it
//! was confined to the *index*, which only ever narrowed a range before the
//! real filter ran. `<C:expand>` ended that confinement: it writes the
//! instance times it computes into the response, so the offset reaches the
//! client.
//!
//! Two sources, in that order:
//!
//! 1. **The TZID as an IANA name.** Apple Calendar, Google, Thunderbird and
//!    DAVx5 all emit `Europe/Zurich`, `America/New_York` and friends, so this
//!    is the path nearly every real request takes. `chrono-tz` carries the
//!    full history, which matters: a meeting in 2019 and the same meeting
//!    today can sit on different sides of a rule change, and a server that
//!    applies today's offset to both is wrong about the older one.
//!
//! 2. **The VTIMEZONE in the object itself.** Outlook and Exchange send
//!    `W. Europe Standard Time`, which is not an IANA name and never will be,
//!    and they ship the definition alongside. This reads the observances out
//!    of it.
//!
//! What the second path does not do is handle a transition *inside* an
//! ambiguous hour. When the clocks go back, 02:30 happens twice, and nothing
//! in the iCalendar says which one was meant. The earlier is chosen, which is
//! what `chrono`'s own `LocalResult` does and what every calendar client
//! assumes.

use chrono::{DateTime, Duration, NaiveDateTime, TimeZone, Utc};
use std::collections::HashMap;
use std::str::FromStr;

use crate::ical::Component;

#[derive(Debug, Clone)]
enum Zone {
    Iana(chrono_tz::Tz),
    /// Observances out of a VTIMEZONE, newest rule last.
    Observances(Vec<Observance>),
}

/// One STANDARD or DAYLIGHT block: when it starts, and the offset in force
/// from then on.
#[derive(Debug, Clone)]
struct Observance {
    /// The onset in the zone's own wall-clock time. RFC 5545 requires a
    /// VTIMEZONE's DTSTART to be local, and comparing wall clock to wall
    /// clock is what makes the lookup answerable at all.
    onset: NaiveDateTime,
    offset_seconds: i32,
    /// `DTSTART` plus `RRULE`, ready for the recurrence engine, for the
    /// yearly rules that make up almost every real VTIMEZONE.
    rule: Option<String>,
}

/// Every zone this object can speak about.
#[derive(Debug, Clone, Default)]
pub struct Zones {
    defined: HashMap<String, Zone>,
}

impl Zones {
    /// Collects the VTIMEZONE components of a parsed VCALENDAR.
    pub fn from_calendar(cal: &Component) -> Self {
        let mut defined = HashMap::new();
        for vtz in cal.children_named("VTIMEZONE") {
            let Some(tzid) = vtz.prop("TZID").map(|p| p.value.trim().to_string()) else {
                continue;
            };
            if tzid.is_empty() {
                continue;
            }
            // An IANA name needs no definition read: the embedded one is a
            // snapshot, usually of the current rule only, while chrono-tz has
            // the history. Preferring the snapshot would make this server
            // wrong about any event far enough in the past.
            if let Some(tz) = iana(&tzid) {
                defined.insert(tzid, Zone::Iana(tz));
                continue;
            }
            let observances: Vec<Observance> = vtz.children.iter().filter_map(observance).collect();
            if !observances.is_empty() {
                defined.insert(tzid, Zone::Observances(observances));
            }
        }
        Zones { defined }
    }

    /// The IANA zone for this TZID, when there is one. The recurrence engine
    /// takes a zone directly and then handles a series that crosses a DST
    /// boundary itself -- a weekly 09:00 meeting stays at 09:00 local, which
    /// is 08:00Z in winter and 07:00Z in summer, and no amount of arithmetic
    /// on a single UTC instant produces that.
    pub fn iana(&self, tzid: &str) -> Option<chrono_tz::Tz> {
        match self.defined.get(tzid) {
            Some(Zone::Iana(tz)) => Some(*tz),
            _ => iana(tzid),
        }
    }

    /// A wall-clock time in `tzid`, as an instant.
    ///
    /// An unknown TZID is read as UTC. That is the old behaviour, kept
    /// deliberately for the case where there is genuinely nothing to go on:
    /// refusing the object instead would lose an event over a zone name, and
    /// being wrong by an offset is the lesser failure.
    pub fn to_utc(&self, tzid: Option<&str>, local: NaiveDateTime) -> DateTime<Utc> {
        let Some(tzid) = tzid else {
            return Utc.from_utc_datetime(&local);
        };
        match self.defined.get(tzid) {
            Some(Zone::Iana(tz)) => from_local(*tz, local),
            Some(Zone::Observances(obs)) => {
                let offset = offset_at(obs, local);
                Utc.from_utc_datetime(&local) - Duration::seconds(offset as i64)
            }
            None => match iana(tzid) {
                Some(tz) => from_local(tz, local),
                None => Utc.from_utc_datetime(&local),
            },
        }
    }
}

fn iana(tzid: &str) -> Option<chrono_tz::Tz> {
    chrono_tz::Tz::from_str(tzid).ok()
}

/// Ambiguous (clocks going back) takes the earlier instant; non-existent
/// (clocks going forward, the hour that never happened) is nudged forward out
/// of the gap rather than dropped, because a client that wrote 02:30 on that
/// morning still means something by it.
fn from_local(tz: chrono_tz::Tz, local: NaiveDateTime) -> DateTime<Utc> {
    use chrono::offset::LocalResult;
    match tz.from_local_datetime(&local) {
        LocalResult::Single(t) => t.with_timezone(&Utc),
        LocalResult::Ambiguous(earlier, _) => earlier.with_timezone(&Utc),
        LocalResult::None => {
            let nudged = local + Duration::hours(1);
            match tz.from_local_datetime(&nudged) {
                LocalResult::Single(t) => t.with_timezone(&Utc),
                LocalResult::Ambiguous(t, _) => t.with_timezone(&Utc),
                LocalResult::None => Utc.from_utc_datetime(&local),
            }
        }
    }
}

fn observance(c: &Component) -> Option<Observance> {
    if !matches!(c.kind.as_str(), "STANDARD" | "DAYLIGHT") {
        return None;
    }
    let offset_seconds = parse_offset(&c.prop("TZOFFSETTO")?.value)?;
    let dtstart = c.prop("DTSTART")?;
    let onset = NaiveDateTime::parse_from_str(&dtstart.value, "%Y%m%dT%H%M%S").ok()?;

    let rule = c.prop("RRULE").map(|r| {
        // The engine wants the pair, and a VTIMEZONE DTSTART is floating by
        // definition -- so it is handed over as UTC and the results read back
        // as wall clock, which is what they are.
        format!(
            "DTSTART:{}\n{}",
            onset.format("%Y%m%dT%H%M%SZ"),
            r.raw.trim()
        )
    });

    Some(Observance {
        onset,
        offset_seconds,
        rule,
    })
}

/// `+0100`, `-0530`, `+010000`.
fn parse_offset(value: &str) -> Option<i32> {
    let v = value.trim();
    let (sign, rest) = match v.as_bytes().first()? {
        b'-' => (-1, &v[1..]),
        b'+' => (1, &v[1..]),
        _ => (1, v),
    };
    if rest.len() < 4 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = rest[0..2].parse().ok()?;
    let minutes: i32 = rest[2..4].parse().ok()?;
    let seconds: i32 = if rest.len() >= 6 {
        rest[4..6].parse().ok()?
    } else {
        0
    };
    Some(sign * (hours * 3600 + minutes * 60 + seconds))
}

/// The offset in force at `local`, by finding the observance whose most
/// recent onset precedes it.
fn offset_at(observances: &[Observance], local: NaiveDateTime) -> i32 {
    let mut best: Option<(NaiveDateTime, i32)> = None;
    for o in observances {
        let Some(onset) = latest_onset(o, local) else {
            continue;
        };
        if best.map(|(t, _)| onset > t).unwrap_or(true) {
            best = Some((onset, o.offset_seconds));
        }
    }
    match best {
        Some((_, offset)) => offset,
        // Every observance starts after the time asked about -- the object
        // describes a zone only from some later date. The earliest offset it
        // does define is a better answer than zero.
        None => observances
            .iter()
            .min_by_key(|o| o.onset)
            .map(|o| o.offset_seconds)
            .unwrap_or(0),
    }
}

fn latest_onset(o: &Observance, local: NaiveDateTime) -> Option<NaiveDateTime> {
    if o.onset > local {
        return None;
    }
    let Some(rule) = &o.rule else {
        return Some(o.onset);
    };
    // Two years back is enough to find the last transition before any date,
    // and bounding it keeps a yearly rule with no UNTIL from running to the
    // engine's own ceiling.
    let from = Utc.from_utc_datetime(&(local - Duration::days(800)));
    let to = Utc.from_utc_datetime(&local);
    let occurrences = crate::ical::occurrences_in(rule, from, to);
    occurrences
        .into_iter()
        .map(|t| t.naive_utc())
        .filter(|t| *t <= local)
        .max()
        .or(Some(o.onset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ical;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%S").unwrap()
    }

    #[test]
    fn an_iana_tzid_resolves_without_a_vtimezone() {
        let zones = Zones::default();
        // Zurich is UTC+1 in January.
        let t = zones.to_utc(Some("Europe/Zurich"), at("20260105T090000"));
        assert_eq!(t.to_rfc3339(), "2026-01-05T08:00:00+00:00");
        // And UTC+2 in July. A server applying one offset all year is wrong
        // for half of it.
        let t = zones.to_utc(Some("Europe/Zurich"), at("20260705T090000"));
        assert_eq!(t.to_rfc3339(), "2026-07-05T07:00:00+00:00");
    }

    #[test]
    fn history_is_not_todays_rule_applied_backwards() {
        let zones = Zones::default();
        // Until 2007, US DST ended in October; 2026's rule has it in
        // November. The same wall-clock time is a different instant.
        let old = zones.to_utc(Some("America/New_York"), at("20061105T120000"));
        let new = zones.to_utc(Some("America/New_York"), at("20261105T120000"));
        assert_eq!(old.to_rfc3339(), "2006-11-05T17:00:00+00:00");
        assert_eq!(new.to_rfc3339(), "2026-11-05T17:00:00+00:00");
        // Late October is the half that differs.
        let old = zones.to_utc(Some("America/New_York"), at("20061029T120000"));
        let new = zones.to_utc(Some("America/New_York"), at("20261029T120000"));
        assert_ne!(old.to_rfc3339(), new.to_rfc3339());
    }

    #[test]
    fn a_non_iana_tzid_is_read_from_the_objects_own_vtimezone() {
        // What Outlook sends. The name will never be in any tz database, and
        // the definition travels with the object precisely because of that.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\n\
TZID:W. Europe Standard Time\r\n\
BEGIN:STANDARD\r\nDTSTART:16011028T030000\r\nTZOFFSETFROM:+0200\r\n\
TZOFFSETTO:+0100\r\nRRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=10\r\nEND:STANDARD\r\n\
BEGIN:DAYLIGHT\r\nDTSTART:16010325T020000\r\nTZOFFSETFROM:+0100\r\n\
TZOFFSETTO:+0200\r\nRRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=3\r\nEND:DAYLIGHT\r\n\
END:VTIMEZONE\r\nEND:VCALENDAR\r\n";
        let cal = ical::parse_calendar(ics).expect("calendar");
        let zones = Zones::from_calendar(&cal);

        let winter = zones.to_utc(Some("W. Europe Standard Time"), at("20260105T090000"));
        assert_eq!(winter.to_rfc3339(), "2026-01-05T08:00:00+00:00");
        let summer = zones.to_utc(Some("W. Europe Standard Time"), at("20260705T090000"));
        assert_eq!(summer.to_rfc3339(), "2026-07-05T07:00:00+00:00");
    }

    #[test]
    fn an_unknown_tzid_falls_back_to_utc_rather_than_losing_the_event() {
        let zones = Zones::default();
        let t = zones.to_utc(Some("Mars/Olympus_Mons"), at("20260105T090000"));
        assert_eq!(t.to_rfc3339(), "2026-01-05T09:00:00+00:00");
    }

    #[test]
    fn offsets_parse_in_every_shape_rfc5545_allows() {
        assert_eq!(parse_offset("+0100"), Some(3600));
        assert_eq!(parse_offset("-0530"), Some(-19800));
        assert_eq!(parse_offset("+000000"), Some(0));
        assert_eq!(parse_offset("+010030"), Some(3630));
        assert_eq!(parse_offset("nonsense"), None);
    }

    #[test]
    fn the_hour_that_happens_twice_takes_the_first() {
        let zones = Zones::default();
        // 2026-10-25 02:30 exists twice in Zurich. Either is defensible; the
        // earlier is what chrono and every client assume.
        let t = zones.to_utc(Some("Europe/Zurich"), at("20261025T023000"));
        assert_eq!(t.to_rfc3339(), "2026-10-25T00:30:00+00:00");
    }
}
