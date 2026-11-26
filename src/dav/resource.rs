//! Turning a request path into the thing it names.
//!
//! Every DAV method starts here, so the URL layout is stated once and nothing
//! else parses paths. The layout is the conventional one -- it is what the
//! clients' own discovery already expects to find once `current-user-principal`
//! has pointed them at it:
//!
//! ```text
//! /                               Root
//! /principals/                    PrincipalSet
//! /principals/<user>/             Principal
//! /calendars/<user>/              CalendarHome
//! /calendars/<user>/<cal>/        Calendar
//! /calendars/<user>/<cal>/<uri>   Object
//! ```

/// What a request path names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resource {
    Root,
    /// `/principals/` itself. A client that walks down from the root looks
    /// for it, and a 404 there reads as "this server has no principals".
    PrincipalSet,
    Principal {
        user: String,
    },
    CalendarHome {
        user: String,
    },
    Calendar {
        user: String,
        cal: String,
    },
    Object {
        user: String,
        cal: String,
        uri: String,
    },
}

impl Resource {
    pub fn parse(path: &str) -> Option<Self> {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        Some(match parts.as_slice() {
            [] => Resource::Root,
            ["principals"] => Resource::PrincipalSet,
            ["principals", user] => Resource::Principal { user: dec(user)? },
            ["calendars", user] => Resource::CalendarHome { user: dec(user)? },
            ["calendars", user, cal] => Resource::Calendar {
                user: dec(user)?,
                cal: dec(cal)?,
            },
            ["calendars", user, cal, uri] => Resource::Object {
                user: dec(user)?,
                cal: dec(cal)?,
                uri: dec(uri)?,
            },
            _ => return None,
        })
    }

    /// The href to report for this resource.
    ///
    /// Collections end in a slash and plain resources do not. That is not
    /// cosmetic: clients join hrefs against the collection URL, and a missing
    /// slash makes them build sibling paths instead of children.
    pub fn href(&self) -> String {
        match self {
            Resource::Root => "/".into(),
            Resource::PrincipalSet => "/principals/".into(),
            Resource::Principal { user } => format!("/principals/{}/", enc(user)),
            Resource::CalendarHome { user } => format!("/calendars/{}/", enc(user)),
            Resource::Calendar { user, cal } => format!("/calendars/{}/{}/", enc(user), enc(cal)),
            Resource::Object { user, cal, uri } => {
                format!("/calendars/{}/{}/{}", enc(user), enc(cal), enc(uri))
            }
        }
    }

    pub fn is_collection(&self) -> bool {
        !matches!(self, Resource::Object { .. })
    }

    /// The user this path belongs to, for the authorisation check.
    pub fn owner(&self) -> Option<&str> {
        match self {
            Resource::Root | Resource::PrincipalSet => None,
            Resource::Principal { user }
            | Resource::CalendarHome { user }
            | Resource::Calendar { user, .. }
            | Resource::Object { user, .. } => Some(user),
        }
    }
}

/// Percent-decoding, enough for path segments.
fn dec(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Percent-encoding for a path segment. Deliberately conservative: anything
/// outside unreserved plus a few path-safe characters gets escaped, because a
/// stray `?` or `#` in a calendar name silently truncates every href built
/// from it.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_level() {
        assert_eq!(Resource::parse("/"), Some(Resource::Root));
        assert_eq!(Resource::parse(""), Some(Resource::Root));
        assert_eq!(
            Resource::parse("/principals/alice/"),
            Some(Resource::Principal {
                user: "alice".into()
            })
        );
        assert_eq!(
            Resource::parse("/calendars/alice"),
            Some(Resource::CalendarHome {
                user: "alice".into()
            })
        );
        assert_eq!(
            Resource::parse("/calendars/alice/work/"),
            Some(Resource::Calendar {
                user: "alice".into(),
                cal: "work".into()
            })
        );
        assert_eq!(
            Resource::parse("/calendars/alice/work/ev1.ics"),
            Some(Resource::Object {
                user: "alice".into(),
                cal: "work".into(),
                uri: "ev1.ics".into()
            })
        );
        assert_eq!(Resource::parse("/calendars/a/b/c/d"), None);
    }

    #[test]
    fn collections_keep_their_trailing_slash() {
        // Clients resolve child hrefs against this. Drop the slash and they
        // build siblings instead of children.
        let cal = Resource::Calendar {
            user: "alice".into(),
            cal: "work".into(),
        };
        assert!(cal.href().ends_with('/'));
        let obj = Resource::Object {
            user: "alice".into(),
            cal: "work".into(),
            uri: "ev1.ics".into(),
        };
        assert!(!obj.href().ends_with('/'));
    }

    #[test]
    fn round_trips_awkward_names() {
        for name in [
            "with space",
            "with/slash",
            "with?question",
            "tiếng việt",
            "a#b",
        ] {
            let r = Resource::Calendar {
                user: "alice".into(),
                cal: name.into(),
            };
            let parsed = Resource::parse(&r.href()).expect("href must parse back");
            assert_eq!(parsed, r, "round trip failed for {name:?}");
        }
    }
}
