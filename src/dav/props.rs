//! Which properties each kind of resource answers, and with what.
//!
//! This is the part clients are fussy about. A calendar that does not report
//! `supported-calendar-component-set` is skipped outright by some of them; one
//! that reports `resourcetype` without `<C:calendar/>` is treated as a plain
//! collection and never opened. The lists below are the minimum that makes
//! discovery work, not an attempt at completeness.

use super::resource::Resource;
use super::xml::{PropName, PropValue, Response, NS_CALDAV, NS_CS, NS_DAV, NS_ICAL};
use crate::store::{Calendar, ObjectMeta, Principal};

/// What `allprop` returns for a calendar. Intentionally short: RFC 4918 says
/// allprop need not include every property, and clients that want the exotic
/// ones ask for them by name.
pub fn allprop_calendar() -> Vec<PropName> {
    vec![
        PropName::dav("resourcetype"),
        PropName::dav("displayname"),
        PropName::dav("getetag"),
        PropName::new(NS_CS, "getctag"),
        PropName::dav("sync-token"),
        PropName::caldav("supported-calendar-component-set"),
        PropName::new(NS_ICAL, "calendar-color"),
    ]
}

pub fn allprop_home() -> Vec<PropName> {
    vec![
        PropName::dav("resourcetype"),
        PropName::dav("displayname"),
        PropName::dav("current-user-principal"),
    ]
}

pub fn allprop_object() -> Vec<PropName> {
    vec![
        PropName::dav("resourcetype"),
        PropName::dav("getetag"),
        PropName::dav("getcontenttype"),
        PropName::dav("getcontentlength"),
    ]
}

/// The sync token's wire form. Namespaced so it cannot be confused with a
/// token from another server if a client stores them side by side.
pub fn sync_token(seq: i64) -> String {
    format!("http://caldav-rs/ns/sync/{seq}")
}

pub fn parse_sync_token(token: &str) -> Option<i64> {
    token
        .strip_prefix("http://caldav-rs/ns/sync/")?
        .parse()
        .ok()
}

/// `getctag` and `sync-token` are the same counter in different clothes.
fn ctag(seq: i64) -> String {
    format!("\"{seq}\"")
}

/// The privileges the authenticated user actually has here.
///
/// Some clients read this to decide whether to offer editing at all, and
/// present a collection read-only when they cannot tell. That makes an absent
/// value fail in the worst way available: differently on different clients.
///
/// Every privilege listed is one this server will really honour, and the list
/// differs per resource because the handlers do. A calendar cannot be
/// deleted -- DELETE is implemented for objects only -- so the calendar home
/// does not claim `unbind`. PROPPATCH works on a calendar and nothing else,
/// so only a calendar claims `write-properties`. `read-acl` is absent
/// throughout, because claiming it would promise a DAV:acl this server does
/// not answer.
///
/// None of this is an access-control system. Authorisation here is one rule
/// -- a principal sees its own resources and gets 404 for everyone else's --
/// so by the time this property is being rendered, the asker is the owner.
fn privilege_set(kind: PrivilegeScope) -> PropValue {
    let mut out = String::new();
    let mut add = |p: &str| {
        out.push_str("<D:privilege>");
        out.push_str(p);
        out.push_str("</D:privilege>");
    };
    add("<D:read/>");
    add("<D:read-current-user-privilege-set/>");
    match kind {
        PrivilegeScope::ReadOnly => {}
        PrivilegeScope::Home => {
            // MKCALENDAR creates a calendar here; nothing removes one.
            add("<D:bind/>");
        }
        PrivilegeScope::Calendar => {
            add("<D:write/>");
            add("<D:write-content/>");
            add("<D:write-properties/>");
            add("<D:bind/>");
            add("<D:unbind/>");
            add("<C:read-free-busy/>");
        }
        PrivilegeScope::Object => {
            add("<D:write/>");
            add("<D:write-content/>");
        }
    }
    PropValue::Raw(out)
}

#[derive(Clone, Copy)]
enum PrivilegeScope {
    ReadOnly,
    Home,
    Calendar,
    Object,
}

/// RFC 4791 7.5.1. Advertising this is not decoration: a client that checks
/// before using `i;unicode-casemap` has no way to learn that both of the
/// interesting collations are implemented, and falls back to the default.
fn collation_set() -> PropValue {
    PropValue::Raw(
        "<C:supported-collation>i;ascii-casemap</C:supported-collation>\
         <C:supported-collation>i;octet</C:supported-collation>\
         <C:supported-collation>i;unicode-casemap</C:supported-collation>"
            .into(),
    )
}

pub fn fill_root(res: &mut Response, requested: &[PropName], user: &str) {
    for name in requested {
        let value = match (name.ns.as_str(), name.local.as_str()) {
            (NS_DAV, "resourcetype") => Some(PropValue::Raw("<D:collection/>".into())),
            (NS_DAV, "current-user-principal") | (NS_DAV, "principal-URL") => {
                Some(PropValue::Href(format!("/principals/{user}/")))
            }
            (NS_DAV, "current-user-privilege-set") => Some(privilege_set(PrivilegeScope::ReadOnly)),
            _ => None,
        };
        place(res, name, value);
    }
}

pub fn fill_principal(res: &mut Response, requested: &[PropName], p: &Principal) {
    let home = format!("/calendars/{}/", p.username);
    for name in requested {
        let value = match (name.ns.as_str(), name.local.as_str()) {
            (NS_DAV, "resourcetype") => {
                Some(PropValue::Raw("<D:collection/><D:principal/>".into()))
            }
            (NS_DAV, "displayname") => Some(PropValue::Text(p.display_name.clone())),
            (NS_DAV, "current-user-principal") | (NS_DAV, "principal-URL") => {
                Some(PropValue::Href(format!("/principals/{}/", p.username)))
            }
            (NS_CALDAV, "calendar-home-set") => Some(PropValue::Href(home.clone())),
            (NS_CALDAV, "calendar-user-address-set") => {
                Some(PropValue::Href(format!("mailto:{}", p.username)))
            }
            (NS_DAV, "supported-report-set") => Some(PropValue::Raw(String::new())),
            (NS_DAV, "current-user-privilege-set") => Some(privilege_set(PrivilegeScope::ReadOnly)),
            _ => None,
        };
        place(res, name, value);
    }
}

/// `sync_seq` is the home's own counter, not a calendar's. Apple's clients
/// sync the home rather than each calendar, and a home that reports no
/// sync-token sends them back to walking every collection.
pub fn fill_home(res: &mut Response, requested: &[PropName], p: &Principal, sync_seq: i64) {
    for name in requested {
        let value = match (name.ns.as_str(), name.local.as_str()) {
            (NS_DAV, "resourcetype") => Some(PropValue::Raw("<D:collection/>".into())),
            (NS_DAV, "displayname") => Some(PropValue::Text("Calendars".into())),
            (NS_DAV, "current-user-principal") | (NS_DAV, "owner") => {
                Some(PropValue::Href(format!("/principals/{}/", p.username)))
            }
            (NS_DAV, "sync-token") => Some(PropValue::Text(sync_token(sync_seq))),
            (NS_CS, "getctag") => Some(PropValue::Text(ctag(sync_seq))),
            (NS_DAV, "supported-report-set") => Some(PropValue::Raw(
                "<D:supported-report><D:report><D:sync-collection/></D:report></D:supported-report>"
                    .into(),
            )),
            (NS_DAV, "current-user-privilege-set") => Some(privilege_set(PrivilegeScope::Home)),
            _ => None,
        };
        place(res, name, value);
    }
}

/// The collection that lists principals. Only the authenticated one is ever
/// in it: there is no directory here, and advertising other people's
/// principals would be a disclosure rather than a feature.
pub fn fill_principal_set(res: &mut Response, requested: &[PropName], user: &str) {
    for name in requested {
        let value = match (name.ns.as_str(), name.local.as_str()) {
            (NS_DAV, "resourcetype") => Some(PropValue::Raw("<D:collection/>".into())),
            (NS_DAV, "displayname") => Some(PropValue::Text("Principals".into())),
            (NS_DAV, "current-user-principal") => {
                Some(PropValue::Href(format!("/principals/{user}/")))
            }
            _ => None,
        };
        place(res, name, value);
    }
}

pub fn fill_calendar(res: &mut Response, requested: &[PropName], user: &str, cal: &Calendar) {
    for name in requested {
        let value = match (name.ns.as_str(), name.local.as_str()) {
            // Without <C:calendar/> here, clients file this away as an
            // ordinary collection and never look inside it.
            (NS_DAV, "resourcetype") => {
                Some(PropValue::Raw("<D:collection/><C:calendar/>".into()))
            }
            (NS_DAV, "displayname") => Some(PropValue::Text(cal.display_name.clone())),
            (NS_DAV, "owner") => Some(PropValue::Href(format!("/principals/{user}/"))),
            (NS_DAV, "getetag") => Some(PropValue::Text(ctag(cal.sync_seq))),
            (NS_CS, "getctag") => Some(PropValue::Text(ctag(cal.sync_seq))),
            (NS_DAV, "sync-token") => Some(PropValue::Text(sync_token(cal.sync_seq))),
            (NS_CALDAV, "calendar-description") => {
                Some(PropValue::Text(cal.description.clone()))
            }
            // Some clients skip a calendar whose component set they cannot
            // read, so this is not optional in practice.
            (NS_CALDAV, "supported-calendar-component-set") => Some(PropValue::Raw(
                r#"<C:comp name="VEVENT"/><C:comp name="VTODO"/>"#.into(),
            )),
            (NS_CALDAV, "supported-calendar-data") => Some(PropValue::Raw(
                r#"<C:calendar-data content-type="text/calendar" version="2.0"/>"#.into(),
            )),
            (NS_CALDAV, "calendar-timezone") => {
                cal.timezone.as_ref().map(|t| PropValue::Text(t.clone()))
            }
            (NS_ICAL, "calendar-color") => cal.color.as_ref().map(|c| PropValue::Text(c.clone())),
            (NS_ICAL, "calendar-order") => Some(PropValue::Text(cal.order_hint.to_string())),
            (NS_DAV, "supported-report-set") => Some(PropValue::Raw(
                "<D:supported-report><D:report><C:calendar-query/></D:report></D:supported-report>\
                 <D:supported-report><D:report><C:calendar-multiget/></D:report></D:supported-report>\
                 <D:supported-report><D:report><D:sync-collection/></D:report></D:supported-report>\
                 <D:supported-report><D:report><C:free-busy-query/></D:report></D:supported-report>"
                    .into(),
            )),
            (NS_CALDAV, "max-resource-size") => Some(PropValue::Text("10485760".into())),
            (NS_CALDAV, "supported-collation-set") => Some(collation_set()),
            (NS_DAV, "current-user-privilege-set") => {
                Some(privilege_set(PrivilegeScope::Calendar))
            }
            _ => None,
        };
        place(res, name, value);
    }
}

pub fn fill_object_meta(res: &mut Response, requested: &[PropName], meta: &ObjectMeta) {
    for name in requested {
        let value = match (name.ns.as_str(), name.local.as_str()) {
            (NS_DAV, "resourcetype") => Some(PropValue::Empty),
            (NS_DAV, "getetag") => Some(PropValue::Text(meta.etag.clone())),
            (NS_DAV, "getcontenttype") => Some(PropValue::Text(
                "text/calendar; charset=utf-8; component=vevent".into(),
            )),
            (NS_DAV, "getcontentlength") => Some(PropValue::Text(meta.size.to_string())),
            (NS_DAV, "getlastmodified") => Some(PropValue::Text(
                meta.modified_at
                    .format("%a, %d %b %Y %H:%M:%S GMT")
                    .to_string(),
            )),
            (NS_DAV, "current-user-privilege-set") => Some(privilege_set(PrivilegeScope::Object)),
            _ => None,
        };
        place(res, name, value);
    }
}

fn place(res: &mut Response, name: &PropName, value: Option<PropValue>) {
    match value {
        Some(v) => res.set(name.clone(), v),
        // Absent, not omitted. See `multistatus`.
        None => res.absent(name.clone()),
    }
}

/// `Resource` does not know about users, so this keeps the authorisation rule
/// in one readable place.
pub fn may_access(resource: &Resource, authenticated: &str) -> bool {
    match resource.owner() {
        None => true,
        Some(owner) => owner == authenticated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dav::xml::multistatus;

    fn cal() -> Calendar {
        Calendar {
            id: 1,
            uri: "work".into(),
            display_name: "Work".into(),
            description: String::new(),
            color: Some("#0066cc".into()),
            order_hint: 0,
            timezone: None,
            sync_seq: 7,
        }
    }

    #[test]
    fn a_calendar_announces_itself_as_one() {
        let mut r = Response::new("/calendars/alice/work/");
        fill_calendar(&mut r, &[PropName::dav("resourcetype")], "alice", &cal());
        let xml = multistatus(&[r]);
        // Without this a client treats it as a plain collection.
        assert!(xml.contains("<C:calendar/>"), "{xml}");
    }

    #[test]
    fn ctag_and_sync_token_move_together() {
        let mut r = Response::new("/calendars/alice/work/");
        fill_calendar(
            &mut r,
            &[PropName::new(NS_CS, "getctag"), PropName::dav("sync-token")],
            "alice",
            &cal(),
        );
        let xml = multistatus(&[r]);
        assert!(
            xml.contains("<CS:getctag>&quot;7&quot;</CS:getctag>"),
            "{xml}"
        );
        assert!(xml.contains("sync/7"), "{xml}");
    }

    #[test]
    fn sync_token_round_trips() {
        assert_eq!(parse_sync_token(&sync_token(42)), Some(42));
        assert_eq!(parse_sync_token("urn:something-else"), None);
    }

    #[test]
    fn an_unset_colour_is_reported_absent_not_empty() {
        let mut c = cal();
        c.color = None;
        let mut r = Response::new("/calendars/alice/work/");
        fill_calendar(
            &mut r,
            &[PropName::new(NS_ICAL, "calendar-color")],
            "alice",
            &c,
        );
        let xml = multistatus(&[r]);
        assert!(xml.contains("404 Not Found"), "{xml}");
    }

    #[test]
    fn one_user_cannot_read_anothers_calendars() {
        let theirs = Resource::Calendar {
            user: "bob".into(),
            cal: "work".into(),
        };
        assert!(!may_access(&theirs, "alice"));
        let mine = Resource::Calendar {
            user: "alice".into(),
            cal: "work".into(),
        };
        assert!(may_access(&mine, "alice"));
        // The root belongs to nobody and is how a client finds its principal.
        assert!(may_access(&Resource::Root, "alice"));
    }
}
