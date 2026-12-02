//! Comparing entity-tags across the framing clients get wrong.
//!
//! RFC 7232 makes an ETag a quoted-string, and `If-Match` carries it back
//! verbatim -- quotes included. Clients do not all do that. webcaldav sent
//! `If-Match: 67bd651e...` against a stored `"67bd651e..."` and every update
//! it made came back 412: the same value, refused on its framing.
//!
//! That failure is the worst shape available. A 412 carries no body, so the
//! server does not say what it expected and the client does not say what it
//! sent, and the result is indistinguishable from a genuine lost-update
//! conflict -- which is a thing that must keep being refused.
//!
//! Its own module because two places compare tags and they must agree:
//! `dav::handlers::check_preconditions` for DELETE, COPY and MOVE, and
//! `store::put_object_if_match` for PUT, which does it inside the write
//! transaction so the check and the write are one decision. A copy in each
//! would be two rules that drift.

/// The tag without its quotes or weak marker.
///
/// Not a weaker comparison: the content still has to match exactly, and only
/// the framing is ignored. `W/` goes too -- a weak tag asks for semantic
/// equivalence, which for a value derived from content is the same question.
pub fn unquote(tag: &str) -> &str {
    let t = tag.trim();
    let t = t.strip_prefix("W/").unwrap_or(t);
    t.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(t)
}

/// Whether an `If-Match` value accepts the tag a resource currently carries.
///
/// `*` matches anything that exists; the caller decides what "exists" means.
/// A comma-separated list matches if any member does, per 7232 3.1.
pub fn if_match_accepts(want: &str, have: &str) -> bool {
    want.trim() == "*" || want.split(',').any(|t| unquote(t) == unquote(have))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_framing_does_not_decide_the_answer() {
        for want in ["\"abc\"", "abc", "W/\"abc\"", " \"abc\" "] {
            assert!(if_match_accepts(want, "\"abc\""), "{want}");
        }
    }

    #[test]
    fn a_different_value_is_still_refused() {
        // The guard still guards. Ignoring the framing must not slide into
        // ignoring the value -- that turns every lost update into a silent
        // overwrite, which is what If-Match exists to prevent.
        for want in ["\"abd\"", "abd", "W/\"abd\"", "\"\"", ""] {
            assert!(!if_match_accepts(want, "\"abc\""), "{want}");
        }
    }

    #[test]
    fn a_list_matches_on_any_member() {
        assert!(if_match_accepts("\"x\", abc ,\"y\"", "\"abc\""));
        assert!(!if_match_accepts("\"x\",\"y\"", "\"abc\""));
    }

    #[test]
    fn a_star_matches_anything() {
        assert!(if_match_accepts("*", "\"abc\""));
        assert!(if_match_accepts(" * ", "\"anything\""));
    }

    #[test]
    fn an_inner_quote_is_not_stripped() {
        // Only a matched outer pair is framing. `a"b` is a value.
        assert_eq!(unquote("\"a\"b\""), "a\"b");
        assert_eq!(unquote("\"unterminated"), "\"unterminated");
    }
}
