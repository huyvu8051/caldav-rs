//! The XML layer: parse a request body, build a `207 Multi-Status`.
//!
//! Parsing uses quick-xml. Writing is done by hand, because multistatus output
//! is small, rigidly shaped, and every client is fussy about it in a different
//! way -- having the exact bytes under control is worth more here than a
//! serialiser.
//!
//! Output declares all namespace prefixes once on the root element. Clients
//! cope far better with that than with per-element declarations, and it is
//! what every established server emits.
//!
//! **Input makes no such assumption, and must not.** A prefix is a label the
//! client picks; only the namespace it is bound to carries meaning. Parsing
//! used to resolve prefixes by *guessing* from a table of conventional
//! spellings (`d`, `D`, `c`, `C`, ...) with everything else falling through
//! to `DAV:`. macOS writes `<B:calendar-home-set xmlns:B="...caldav"/>` --
//! prefixes assigned A, B, C in order, declared on the element that uses
//! them -- so every CalDAV property it asked for resolved to `DAV:`, matched
//! nothing, and came back `404`. The visible symptom was Calendar.app
//! refusing an account with "No calendar home was specified", which reads
//! like a missing property and was a misparsed one.
//!
//! `NsReader` resolves prefixes against the declarations actually in scope,
//! which is the only thing that is correct.

use quick_xml::events::Event;
use quick_xml::name::{QName, ResolveResult};
use quick_xml::NsReader;

use crate::ical;

pub const NS_DAV: &str = "DAV:";
pub const NS_CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
pub const NS_CS: &str = "http://calendarserver.org/ns/";
pub const NS_ICAL: &str = "http://apple.com/ns/ical/";

/// A property, namespace-qualified. Clients send the same local name under
/// different namespaces (`DAV:displayname` vs others), so the pair is the
/// identity -- never the local name alone.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PropName {
    pub ns: String,
    pub local: String,
}

impl PropName {
    pub fn new(ns: &str, local: &str) -> Self {
        Self {
            ns: ns.to_string(),
            local: local.to_string(),
        }
    }
    pub fn dav(local: &str) -> Self {
        Self::new(NS_DAV, local)
    }
    pub fn caldav(local: &str) -> Self {
        Self::new(NS_CALDAV, local)
    }

    /// The `prefix:local` to emit, given the prefixes declared on the root.
    fn qname(&self) -> String {
        let prefix = match self.ns.as_str() {
            NS_DAV => "D",
            NS_CALDAV => "C",
            NS_CS => "CS",
            NS_ICAL => "I",
            _ => return format!("X:{}", self.local),
        };
        format!("{prefix}:{}", self.local)
    }
}

/// What a `<propfind>` asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum PropfindBody {
    Prop(Vec<PropName>),
    AllProp,
    PropName,
}

/// A `<propfind>` with no body at all means allprop (RFC 4918 9.1). Clients
/// do send that.
pub fn parse_propfind(body: &str) -> Result<PropfindBody, XmlError> {
    if body.trim().is_empty() {
        return Ok(PropfindBody::AllProp);
    }
    let mut reader = NsReader::from_str(body);
    reader.config_mut().trim_text(true);

    let mut in_prop = false;
    let mut props = Vec::new();
    let mut found_root = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let (ns, local) = split_qname(e.name(), &reader)?;
                match (found_root, local.as_str()) {
                    (false, "propfind") => found_root = true,
                    (false, other) => {
                        return Err(XmlError::Parse(format!(
                            "root is <{other}>, not <propfind>"
                        )))
                    }
                    (true, "prop") => in_prop = true,
                    (true, "allprop") => return Ok(PropfindBody::AllProp),
                    (true, "propname") => return Ok(PropfindBody::PropName),
                    (true, _) if in_prop => props.push(PropName { ns, local }),
                    // A direct child of <propfind> that is none of the three
                    // RFC 4918 allows. Answering 207 to it tells the client
                    // its request was understood when it was not.
                    (true, other) => {
                        return Err(XmlError::Parse(format!(
                            "<{other}> is not prop, allprop or propname"
                        )))
                    }
                }
            }
            Ok(Event::End(e)) => {
                let (_, local) = split_qname(e.name(), &reader)?;
                if local == "prop" {
                    in_prop = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(XmlError::Parse(e.to_string())),
            _ => {}
        }
    }
    if !found_root {
        return Err(XmlError::Parse("no <propfind> element".into()));
    }
    Ok(PropfindBody::Prop(props))
}

/// The `<prop>` list out of any REPORT body.
///
/// `parse_propfind` cannot do this: it insists on a `<propfind>` root, which
/// is right for PROPFIND and wrong for every REPORT. Routing REPORT bodies
/// through it made each one fail and fall back to etag-only, so a
/// calendar-query asking for calendar-data got hrefs and ETags, a 200 status,
/// and no data -- a request that looks entirely successful and answers
/// nothing.
pub fn parse_report_props(body: &str) -> Vec<PropName> {
    let mut reader = NsReader::from_str(body);
    reader.config_mut().trim_text(true);
    let mut props = Vec::new();
    // Nesting depth below <prop>. Only its direct children are property
    // names: the elements inside <calendar-data> -- <expand>, <comp>,
    // <limit-recurrence-set> -- modify that one property and are not
    // properties themselves.
    let mut below: Option<usize> = None;

    loop {
        match reader.read_event() {
            // Empty is a self-closing element: it opens and closes at once,
            // so it never changes the depth.
            Ok(Event::Empty(e)) => {
                let Ok((ns, local)) = split_qname(e.name(), &reader) else {
                    continue;
                };
                if below == Some(0) {
                    props.push(PropName { ns, local });
                }
            }
            Ok(Event::Start(e)) => {
                let Ok((ns, local)) = split_qname(e.name(), &reader) else {
                    continue;
                };
                match below {
                    None => {
                        if local == "prop" {
                            below = Some(0);
                        }
                    }
                    Some(0) => {
                        props.push(PropName { ns, local });
                        below = Some(1);
                    }
                    Some(d) => below = Some(d + 1),
                }
            }
            Ok(Event::End(_)) => {
                below = match below {
                    Some(0) => None,
                    Some(d) => Some(d - 1),
                    None => None,
                };
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    props
}

/// What the `<C:calendar-data>` in a REPORT body asked for.
///
/// This is the second pass `parse_report_props` deliberately does not do.
/// That function returns the *names* of the requested properties, and for
/// that purpose the elements inside `<calendar-data>` are not properties --
/// counting them as such would put an `<expand/>` element in the response.
/// But they are not noise either: they say which bytes of the object the
/// client wants. Both readings are needed, so there are two functions rather
/// than one with a wider contract.
///
/// An absent or childless `<calendar-data/>` yields the default view, which
/// `ical::render` answers with the stored object unchanged.
pub fn parse_calendar_data(body: &str) -> ical::CalendarView {
    let mut reader = NsReader::from_str(body);
    reader.config_mut().trim_text(true);

    let mut view = ical::CalendarView::default();
    // Depth below `<calendar-data>`; `None` while outside it.
    let mut below: Option<usize> = None;
    // Open `<comp>` elements. The tree is assembled on the way out, when each
    // one closes and its children are known.
    let mut comps: Vec<ical::CompSelect> = Vec::new();

    loop {
        match reader.read_event() {
            // Self-closing: it opens and closes at once, so it never changes
            // the depth. `<C:expand/>` and `<C:allprop/>` arrive this way, and
            // so does the common `<C:comp name="VEVENT"/>`.
            Ok(Event::Empty(e)) => {
                if below.is_none() {
                    continue;
                }
                let local = local_of(e.name().as_ref()).to_string();
                open(&local, &e, &mut view, &mut comps);
                close(&local, &mut view, &mut comps);
            }
            Ok(Event::Start(e)) => {
                let local = local_of(e.name().as_ref()).to_string();
                match below {
                    None => {
                        if local == "calendar-data" {
                            below = Some(0);
                        }
                    }
                    Some(d) => {
                        open(&local, &e, &mut view, &mut comps);
                        below = Some(d + 1);
                    }
                }
            }
            Ok(Event::End(e)) => match below {
                // `</calendar-data>`. There is only one per report body, and
                // reading on would let a second `<prop>` block overwrite it.
                Some(0) => break,
                Some(d) => {
                    close(local_of(e.name().as_ref()), &mut view, &mut comps);
                    below = Some(d - 1);
                }
                None => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    view
}

fn open(
    local: &str,
    e: &quick_xml::events::BytesStart,
    view: &mut ical::CalendarView,
    comps: &mut Vec<ical::CompSelect>,
) {
    match local {
        "expand" => view.expand = Some(range(e)),
        "limit-recurrence-set" => view.limit_recurrence_set = Some(range(e)),
        "limit-freebusy-set" => view.limit_freebusy_set = Some(range(e)),
        "comp" => comps.push(ical::CompSelect {
            name: attr(e, "name"),
            ..Default::default()
        }),
        // Inside a `<comp>` these mean "everything at this level"; outside
        // one they have nothing to apply to.
        "allprop" => {
            if let Some(c) = comps.last_mut() {
                c.allprop = true;
            }
        }
        "allcomp" => {
            if let Some(c) = comps.last_mut() {
                c.allcomp = true;
            }
        }
        // CalDAV's `<C:prop name="UID"/>`, not DAV's `<D:prop>` container --
        // the walk only gets here below `<calendar-data>`, where the DAV one
        // cannot appear.
        "prop" => {
            if let Some(c) = comps.last_mut() {
                c.props.push(attr(e, "name"));
            }
        }
        _ => {}
    }
}

fn close(local: &str, view: &mut ical::CalendarView, comps: &mut Vec<ical::CompSelect>) {
    if local != "comp" {
        return;
    }
    let Some(done) = comps.pop() else {
        return;
    };
    match comps.last_mut() {
        Some(parent) => parent.comps.push(done),
        None => view.comp = Some(done),
    }
}

fn range(e: &quick_xml::events::BytesStart) -> ical::Range {
    ical::Range {
        start: ical::parse_stamp(&attr(e, "start")),
        end: ical::parse_stamp(&attr(e, "end")),
    }
}

fn attr(e: &quick_xml::events::BytesStart, name: &str) -> String {
    e.attributes()
        .flatten()
        .find(|a| local_of(a.key.as_ref()) == name)
        .and_then(|a| String::from_utf8(a.value.to_vec()).ok())
        .unwrap_or_default()
}

/// Hrefs out of a `calendar-multiget`, in document order.
pub fn parse_multiget(body: &str) -> Result<(Vec<PropName>, Vec<String>), XmlError> {
    let mut reader = NsReader::from_str(body);
    reader.config_mut().trim_text(true);

    let mut props = Vec::new();
    let mut hrefs = Vec::new();
    let mut in_prop = false;
    let mut in_href = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let (ns, local) = split_qname(e.name(), &reader)?;
                match local.as_str() {
                    "prop" => in_prop = true,
                    "href" => in_href = true,
                    _ if in_prop => props.push(PropName { ns, local }),
                    _ => {}
                }
            }
            Ok(Event::Text(t)) if in_href => {
                hrefs.push(
                    t.unescape()
                        .map_err(|e| XmlError::Parse(e.to_string()))?
                        .into_owned(),
                );
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let local = local_of(name.as_ref());
                if local == "prop" {
                    in_prop = false;
                }
                if local == "href" {
                    in_href = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(XmlError::Parse(e.to_string())),
            _ => {}
        }
    }
    Ok((props, hrefs))
}

/// `(ns, local)` for an element, resolved against the namespace declarations
/// actually in scope at that point in the document.
///
/// The resolution is `NsReader`'s, not ours: it tracks `xmlns` declarations
/// on every element, not only the root, which is what a prefix means in XML
/// and what Apple's clients rely on.
fn split_qname(name: QName<'_>, reader: &NsReader<&[u8]>) -> Result<(String, String), XmlError> {
    let (resolved, local) = reader.resolve_element(name);
    let local = std::str::from_utf8(local.as_ref())
        .map_err(|e| XmlError::Parse(e.to_string()))?
        .to_string();

    let ns = match resolved {
        ResolveResult::Bound(ns) => std::str::from_utf8(ns.as_ref())
            .map_err(|e| XmlError::Parse(e.to_string()))?
            .to_string(),
        // No prefix and no default namespace in scope. RFC 4918 bodies are
        // always in `DAV:`, and a client that omits the declaration still
        // means it.
        ResolveResult::Unbound => NS_DAV.to_string(),
        // A prefix that was used but never declared: malformed. Guessing from
        // the conventional spellings is kept *only* here, where the
        // alternative is rejecting a request whose intent is obvious. It is a
        // concession to broken clients, not the resolution path -- that
        // distinction is the whole bug this function used to have.
        ResolveResult::Unknown(prefix) => conventional_ns(&prefix).to_string(),
    };
    Ok((ns, local))
}

/// Last-resort namespace for an undeclared prefix. See `split_qname`.
fn conventional_ns(prefix: &[u8]) -> &'static str {
    match std::str::from_utf8(prefix).unwrap_or("") {
        "" | "d" | "D" | "dav" => NS_DAV,
        "c" | "C" | "cal" | "caldav" => NS_CALDAV,
        "cs" | "CS" => NS_CS,
        "i" | "I" | "ical" | "ca" => NS_ICAL,
        _ => NS_DAV,
    }
}

fn local_of(raw: &[u8]) -> &str {
    let s = std::str::from_utf8(raw).unwrap_or("");
    s.rsplit(':').next().unwrap_or(s)
}

/// `<propertyupdate><set><prop>…` -- the properties a PROPPATCH is setting,
/// with their text values. `<remove>` is parsed as setting the empty string,
/// which is how every property this server stores behaves when cleared.
pub fn parse_proppatch(body: &str) -> Result<Vec<(PropName, String)>, XmlError> {
    let mut reader = NsReader::from_str(body);
    reader.config_mut().trim_text(true);

    let mut out: Vec<(PropName, String)> = Vec::new();
    let mut in_prop = false;
    let mut current: Option<PropName> = None;
    let mut text = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let (ns, local) = split_qname(e.name(), &reader)?;
                match local.as_str() {
                    "prop" => in_prop = true,
                    "set" | "remove" | "propertyupdate" | "mkcalendar" => {}
                    _ if in_prop => {
                        current = Some(PropName { ns, local });
                        text.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let (ns, local) = split_qname(e.name(), &reader)?;
                if in_prop && !matches!(local.as_str(), "prop" | "set" | "remove") {
                    out.push((PropName { ns, local }, String::new()));
                }
            }
            Ok(Event::Text(t)) if current.is_some() => {
                text.push_str(&t.unescape().map_err(|e| XmlError::Parse(e.to_string()))?);
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let local = local_of(name.as_ref()).to_string();
                if local == "prop" {
                    in_prop = false;
                } else if let Some(p) = current.take() {
                    if p.local == local {
                        out.push((p, std::mem::take(&mut text)));
                    } else {
                        current = Some(p);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(XmlError::Parse(e.to_string())),
            _ => {}
        }
    }
    Ok(out)
}

/// The `<sync-token>` a sync-collection report carries. Empty or absent means
/// an initial sync.
pub fn parse_sync_token_request(body: &str) -> Option<String> {
    let mut reader = NsReader::from_str(body);
    reader.config_mut().trim_text(true);
    let mut in_token = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if local_of(e.name().as_ref()) == "sync-token" => {
                in_token = true;
            }
            Ok(Event::Text(t)) if in_token => {
                return t
                    .unescape()
                    .ok()
                    .map(|c| c.into_owned())
                    .filter(|s| !s.is_empty());
            }
            Ok(Event::End(_)) => in_token = false,
            Ok(Event::Eof) => return None,
            Err(_) => return None,
            _ => {}
        }
    }
}

/// A property's value, as the XML that goes inside its element.
#[derive(Debug, Clone)]
pub enum PropValue {
    /// Escaped on write.
    Text(String),
    /// Already-valid XML, inserted verbatim. For structured properties.
    Raw(String),
    /// `<D:href>…</D:href>`, the shape most DAV properties take.
    Href(String),
    /// A present-but-empty element, e.g. `<D:collection/>`.
    Empty,
}

pub struct Response {
    pub href: String,
    pub found: Vec<(PropName, PropValue)>,
    pub missing: Vec<PropName>,
    /// Properties this server will not store. 403 rather than 404: the
    /// difference tells a client to stop asking instead of to retry.
    pub refused: Vec<PropName>,
    /// Set instead of propstat when the whole resource is gone -- what
    /// sync-collection reports for a deleted object.
    pub status: Option<&'static str>,
}

impl Response {
    pub fn new(href: impl Into<String>) -> Self {
        Self {
            href: href.into(),
            found: vec![],
            missing: vec![],
            refused: vec![],
            status: None,
        }
    }
    pub fn gone(href: impl Into<String>) -> Self {
        Self {
            href: href.into(),
            found: vec![],
            missing: vec![],
            refused: vec![],
            status: Some("HTTP/1.1 404 Not Found"),
        }
    }
    pub fn forbidden(&mut self, name: PropName) {
        self.refused.push(name);
    }
    pub fn set(&mut self, name: PropName, value: PropValue) {
        self.found.push((name, value));
    }
    pub fn absent(&mut self, name: PropName) {
        self.missing.push(name);
    }
}

/// Renders a `207 Multi-Status` body.
///
/// Properties the client asked for and the server does not have go in a second
/// propstat with 404 -- not omitted. Omitting them is the single most common
/// way a multistatus is wrong, and some clients treat a missing propstat as
/// "the server is broken" rather than "the property is absent".
pub fn multistatus(responses: &[Response]) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str(r#"<?xml version="1.0" encoding="utf-8"?>"#);
    out.push_str(&format!(
        r#"<D:multistatus xmlns:D="{NS_DAV}" xmlns:C="{NS_CALDAV}" xmlns:CS="{NS_CS}" xmlns:I="{NS_ICAL}">"#
    ));
    for r in responses {
        out.push_str("<D:response><D:href>");
        escape_into(&mut out, &r.href);
        out.push_str("</D:href>");

        if let Some(status) = r.status {
            out.push_str(&format!("<D:status>{status}</D:status>"));
        } else {
            if !r.found.is_empty() {
                out.push_str("<D:propstat><D:prop>");
                for (name, value) in &r.found {
                    write_prop(&mut out, name, value);
                }
                out.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
            }
            if !r.missing.is_empty() {
                out.push_str("<D:propstat><D:prop>");
                for name in &r.missing {
                    out.push_str(&format!("<{}/>", name.qname()));
                }
                out.push_str("</D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>");
            }
            if !r.refused.is_empty() {
                out.push_str("<D:propstat><D:prop>");
                for name in &r.refused {
                    out.push_str(&format!("<{}/>", name.qname()));
                }
                out.push_str("</D:prop><D:status>HTTP/1.1 403 Forbidden</D:status></D:propstat>");
            }
        }
        out.push_str("</D:response>");
    }
    out.push_str("</D:multistatus>");
    out
}

/// A multistatus carrying the new `<D:sync-token>`, which a sync-collection
/// reply must end with. Without it the client has no token for next time and
/// resyncs from scratch on every poll.
pub fn multistatus_with_token(responses: &[Response], token: &str) -> String {
    let body = multistatus(responses);
    let tail = format!(
        "<D:sync-token>{}</D:sync-token></D:multistatus>",
        escape(token)
    );
    body.replace("</D:multistatus>", &tail)
}

fn write_prop(out: &mut String, name: &PropName, value: &PropValue) {
    let q = name.qname();
    match value {
        PropValue::Empty => out.push_str(&format!("<{q}/>")),
        PropValue::Text(t) => {
            out.push_str(&format!("<{q}>"));
            escape_into(out, t);
            out.push_str(&format!("</{q}>"));
        }
        PropValue::Href(h) => {
            out.push_str(&format!("<{q}><D:href>"));
            escape_into(out, h);
            out.push_str(&format!("</D:href></{q}>"));
        }
        PropValue::Raw(x) => {
            out.push_str(&format!("<{q}>{x}</{q}>"));
        }
    }
}

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    escape_into(&mut out, s);
    out
}

fn escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum XmlError {
    #[error("malformed XML: {0}")]
    Parse(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from `rsdav`, the client this server has to satisfy first.
    const RSDAV_PRINCIPAL_PROPFIND: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:ca="http://apple.com/ns/ical/" xmlns:cs="http://calendarserver.org/ns/" xmlns:card="urn:ietf:params:xml:ns:carddav" xmlns:d="DAV:">
  <d:prop>
    <d:current-user-principal/>
  </d:prop>
</d:propfind>"#;

    #[test]
    fn parses_the_clients_discovery_request() {
        let body = parse_propfind(RSDAV_PRINCIPAL_PROPFIND).unwrap();
        assert_eq!(
            body,
            PropfindBody::Prop(vec![PropName::dav("current-user-principal")])
        );
    }

    #[test]
    fn empty_body_means_allprop() {
        // RFC 4918 9.1. Clients do send this.
        assert_eq!(parse_propfind("").unwrap(), PropfindBody::AllProp);
        assert_eq!(parse_propfind("   \n ").unwrap(), PropfindBody::AllProp);
    }

    #[test]
    fn reads_caldav_namespaced_props() {
        let xml = r#"<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
            <d:prop><c:calendar-home-set/><d:displayname/></d:prop></d:propfind>"#;
        assert_eq!(
            parse_propfind(xml).unwrap(),
            PropfindBody::Prop(vec![
                PropName::caldav("calendar-home-set"),
                PropName::dav("displayname"),
            ])
        );
    }

    /// The body macOS actually sends, copied verbatim off the wire.
    ///
    /// Every test above this one spells its prefixes the conventional way --
    /// `d`, `D`, `c`, `C` -- which is exactly the set the old prefix-guessing
    /// table happened to know. The guessing table's fallback arm therefore had
    /// no coverage at all, and the suite stayed green while Calendar.app could
    /// not create an account.
    ///
    /// Two independent things here are what a self-written fixture does not
    /// think to do:
    ///   * prefixes are assigned `A`, `B`, `C` in order of first use, and
    ///     declared on the element that uses them rather than on the root;
    ///   * `C` is bound to **calendarserver**, not CalDAV -- so a table that
    ///     maps `C` to CalDAV gets these wrong in the other direction too.
    #[test]
    fn reads_the_body_macos_actually_sends() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<A:propfind xmlns:A="DAV:">
<A:prop>
<B:calendar-home-set xmlns:B="urn:ietf:params:xml:ns:caldav"/>
<A:current-user-principal/>
<C:notification-URL xmlns:C="http://calendarserver.org/ns/"/>
<A:principal-URL/>
</A:prop>
</A:propfind>"#;
        assert_eq!(
            parse_propfind(xml).unwrap(),
            PropfindBody::Prop(vec![
                PropName::caldav("calendar-home-set"),
                PropName::dav("current-user-principal"),
                PropName::new(NS_CS, "notification-URL"),
                PropName::dav("principal-URL"),
            ])
        );
    }

    /// A prefix is a label, so any label must work. `Q7` is bound to CalDAV
    /// here and nothing else in the document hints at that.
    #[test]
    fn an_arbitrary_prefix_resolves_by_its_declaration() {
        let xml = r#"<Q7:propfind xmlns:Q7="DAV:" xmlns:zz="urn:ietf:params:xml:ns:caldav">
            <Q7:prop><zz:calendar-home-set/><Q7:displayname/></Q7:prop></Q7:propfind>"#;
        assert_eq!(
            parse_propfind(xml).unwrap(),
            PropfindBody::Prop(vec![
                PropName::caldav("calendar-home-set"),
                PropName::dav("displayname"),
            ])
        );
    }

    /// The same local name under two namespaces, told apart only by the
    /// declarations. A table keyed on the prefix spelling cannot do this at
    /// all: both would resolve the same way.
    #[test]
    fn the_same_local_name_in_two_namespaces_stays_distinct() {
        let xml = r#"<x:propfind xmlns:x="DAV:" xmlns:p="urn:ietf:params:xml:ns:caldav"
                                 xmlns:q="http://apple.com/ns/ical/">
            <x:prop><p:calendar-color/><q:calendar-color/></x:prop></x:propfind>"#;
        assert_eq!(
            parse_propfind(xml).unwrap(),
            PropfindBody::Prop(vec![
                PropName::new(NS_CALDAV, "calendar-color"),
                PropName::new(NS_ICAL, "calendar-color"),
            ])
        );
    }

    #[test]
    fn multiget_yields_props_and_hrefs_in_order() {
        let xml = r#"<c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
            <d:prop><d:getetag/><c:calendar-data/></d:prop>
            <d:href>/calendars/alice/work/a.ics</d:href>
            <d:href>/calendars/alice/work/b.ics</d:href>
        </c:calendar-multiget>"#;
        let (props, hrefs) = parse_multiget(xml).unwrap();
        assert_eq!(
            props,
            vec![PropName::dav("getetag"), PropName::caldav("calendar-data")]
        );
        assert_eq!(
            hrefs,
            vec!["/calendars/alice/work/a.ics", "/calendars/alice/work/b.ics"]
        );
    }

    #[test]
    fn missing_props_get_their_own_404_propstat() {
        // Omitting them is the usual bug; some clients read a missing
        // propstat as a broken server rather than an absent property.
        let mut r = Response::new("/calendars/alice/");
        r.set(
            PropName::dav("displayname"),
            PropValue::Text("Alice".into()),
        );
        r.absent(PropName::caldav("calendar-timezone"));
        let xml = multistatus(&[r]);

        assert!(xml.contains("<D:status>HTTP/1.1 200 OK</D:status>"));
        assert!(xml.contains("<D:status>HTTP/1.1 404 Not Found</D:status>"));
        assert!(xml.contains("<C:calendar-timezone/>"));
    }

    #[test]
    fn text_is_escaped_but_raw_is_not() {
        let mut r = Response::new("/c/");
        r.set(
            PropName::dav("displayname"),
            PropValue::Text("A & B <x>".into()),
        );
        r.set(
            PropName::dav("resourcetype"),
            PropValue::Raw("<D:collection/><C:calendar/>".into()),
        );
        let xml = multistatus(&[r]);
        assert!(xml.contains("A &amp; B &lt;x&gt;"));
        assert!(xml.contains("<D:resourcetype><D:collection/><C:calendar/></D:resourcetype>"));
    }

    #[test]
    fn reads_a_proppatch() {
        let xml = r#"<d:propertyupdate xmlns:d="DAV:" xmlns:ca="http://apple.com/ns/ical/">
          <d:set><d:prop>
            <d:displayname>Work</d:displayname>
            <ca:calendar-color>#0066cc</ca:calendar-color>
          </d:prop></d:set></d:propertyupdate>"#;
        let set = parse_proppatch(xml).unwrap();
        assert_eq!(set.len(), 2, "{set:?}");
        assert_eq!(set[0], (PropName::dav("displayname"), "Work".to_string()));
        assert_eq!(set[1].0, PropName::new(NS_ICAL, "calendar-color"));
        assert_eq!(set[1].1, "#0066cc");
    }

    #[test]
    fn a_refused_property_is_403_not_404() {
        // 404 says "not here"; 403 says "never will be". A client that reads
        // 404 may keep trying.
        let mut r = Response::new("/c/");
        r.forbidden(PropName::dav("getetag"));
        let xml = multistatus(&[r]);
        assert!(xml.contains("HTTP/1.1 403 Forbidden"), "{xml}");
    }

    #[test]
    fn hrefs_are_escaped_too() {
        let r = Response::new("/calendars/alice/a&b/");
        assert!(multistatus(&[r]).contains("/calendars/alice/a&amp;b/"));
    }
}

#[cfg(test)]
mod report_prop_tests {
    use super::*;

    #[test]
    fn finds_props_under_a_report_root() {
        // The bug this exists for: parse_propfind insists on a <propfind>
        // root, so every REPORT fell back to etag-only and calendar-data was
        // silently never sent.
        let body = r#"<?xml version="1.0"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/><C:calendar-data/></D:prop>
  <C:filter><C:comp-filter name="VCALENDAR"/></C:filter>
</C:calendar-query>"#;
        let props = parse_report_props(body);
        assert_eq!(props.len(), 2, "{props:?}");
        assert!(props.iter().any(|p| p.local == "calendar-data"));
    }

    #[test]
    fn modifiers_inside_calendar_data_are_not_properties() {
        // <expand> asks for a different rendering of calendar-data. Counting
        // it as a property of its own would put an <expand/> element in the
        // response.
        let body = r#"<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><C:calendar-data><C:expand start="20260101T000000Z" end="20260102T000000Z"/></C:calendar-data></D:prop>
</C:calendar-query>"#;
        let props = parse_report_props(body);
        assert_eq!(props.len(), 1, "{props:?}");
        assert_eq!(props[0].local, "calendar-data");
    }

    #[test]
    fn a_propfind_body_with_a_stray_child_is_refused() {
        // 207 to this says "understood"; it was not understood.
        let body = r#"<D:propfind xmlns:D="DAV:"><D:bogus/></D:propfind>"#;
        assert!(parse_propfind(body).is_err());
    }

    #[test]
    fn a_propfind_body_that_is_not_a_propfind_is_refused() {
        let body = r#"<D:sync-collection xmlns:D="DAV:"><D:prop><D:getetag/></D:prop></D:sync-collection>"#;
        assert!(parse_propfind(body).is_err());
    }
}

#[cfg(test)]
mod calendar_data_tests {
    use super::*;

    const NS: &str = r#"xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav""#;

    fn stamp(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        ical::parse_stamp(s)
    }

    #[test]
    fn a_plain_calendar_data_asks_for_nothing() {
        // The common case, and the one that must stay byte-exact: no
        // modifiers means the stored object goes out untouched.
        let body = format!(
            r#"<C:calendar-query {NS}><D:prop><C:calendar-data/></D:prop></C:calendar-query>"#
        );
        let view = parse_calendar_data(&body);
        assert!(view.is_verbatim());
        assert_eq!(view, ical::CalendarView::default());
    }

    #[test]
    fn reads_the_expand_window() {
        let body = format!(
            r#"<C:calendar-query {NS}><D:prop><C:calendar-data>
                 <C:expand start="20260101T000000Z" end="20260201T000000Z"/>
               </C:calendar-data></D:prop></C:calendar-query>"#
        );
        let view = parse_calendar_data(&body);
        assert_eq!(view.expand.unwrap().start, stamp("20260101T000000Z"));
        assert_eq!(view.expand.unwrap().end, stamp("20260201T000000Z"));
        assert!(!view.is_verbatim());
    }

    #[test]
    fn reads_limit_recurrence_set_and_limit_freebusy_set() {
        let body = format!(
            r#"<C:calendar-query {NS}><D:prop><C:calendar-data>
                 <C:limit-recurrence-set start="20260101T000000Z" end="20260201T000000Z"/>
                 <C:limit-freebusy-set start="20260101T000000Z" end="20260201T000000Z"/>
               </C:calendar-data></D:prop></C:calendar-query>"#
        );
        let view = parse_calendar_data(&body);
        assert!(view.limit_recurrence_set.is_some());
        assert!(view.limit_freebusy_set.is_some());
        assert!(!view.is_verbatim());
    }

    #[test]
    fn builds_the_comp_tree_from_rfc_4791s_own_example() {
        // Lifted from RFC 4791 7.8.1, which is the shape clients send.
        let body = format!(
            r#"<C:calendar-query {NS}><D:prop><C:calendar-data>
                 <C:comp name="VCALENDAR">
                   <C:prop name="VERSION"/>
                   <C:comp name="VEVENT">
                     <C:prop name="SUMMARY"/>
                     <C:prop name="UID"/>
                     <C:comp name="VALARM"/>
                   </C:comp>
                   <C:comp name="VTIMEZONE"/>
                 </C:comp>
               </C:calendar-data></D:prop></C:calendar-query>"#
        );
        let cal = parse_calendar_data(&body).comp.expect("a comp tree");
        assert_eq!(cal.name, "VCALENDAR");
        assert_eq!(cal.props, vec!["VERSION"]);
        assert_eq!(cal.comps.len(), 2);
        let event = &cal.comps[0];
        assert_eq!(event.name, "VEVENT");
        assert_eq!(event.props, vec!["SUMMARY", "UID"]);
        assert_eq!(event.comps[0].name, "VALARM");
        assert_eq!(cal.comps[1].name, "VTIMEZONE");
        // Nothing said "all", so nothing means all.
        assert!(!cal.allprop && !cal.allcomp);
    }

    #[test]
    fn allprop_and_allcomp_attach_to_the_comp_they_are_inside() {
        let body = format!(
            r#"<C:calendar-query {NS}><D:prop><C:calendar-data>
                 <C:comp name="VCALENDAR">
                   <C:allprop/>
                   <C:comp name="VEVENT"><C:allcomp/><C:prop name="UID"/></C:comp>
                 </C:comp>
               </C:calendar-data></D:prop></C:calendar-query>"#
        );
        let cal = parse_calendar_data(&body).comp.unwrap();
        assert!(cal.allprop);
        assert!(!cal.allcomp);
        assert!(cal.comps[0].allcomp);
        assert!(!cal.comps[0].allprop);
        assert_eq!(cal.comps[0].props, vec!["UID"]);
    }

    #[test]
    fn the_dav_prop_container_is_not_read_as_a_caldav_prop() {
        // `<D:prop>` wraps `<C:calendar-data>` and `<C:prop name=…>` lives
        // inside it. Reading the wrapper as a property selector would put a
        // nameless entry at the head of every selection and return nothing.
        let body = format!(
            r#"<C:calendar-query {NS}><D:prop><D:getetag/><C:calendar-data>
                 <C:comp name="VCALENDAR"><C:prop name="VERSION"/></C:comp>
               </C:calendar-data></D:prop></C:calendar-query>"#
        );
        let cal = parse_calendar_data(&body).comp.unwrap();
        assert_eq!(cal.props, vec!["VERSION"]);
    }

    #[test]
    fn the_two_parses_of_one_body_do_not_tread_on_each_other() {
        // `parse_report_props` returns the direct children of `<prop>` and
        // nothing below them; this returns what is below `<calendar-data>`
        // and no property names. Both readings of the same bytes are needed,
        // which is why there are two functions rather than one.
        let body = format!(
            r#"<C:calendar-query {NS}><D:prop><D:getetag/><C:calendar-data>
                 <C:expand start="20260101T000000Z" end="20260201T000000Z"/>
               </C:calendar-data></D:prop></C:calendar-query>"#
        );
        let props = parse_report_props(&body);
        assert_eq!(props.len(), 2, "{props:?}");
        assert!(props.iter().any(|p| p.local == "calendar-data"));
        assert!(props.iter().all(|p| p.local != "expand"));
        assert!(parse_calendar_data(&body).expand.is_some());
    }

    #[test]
    fn a_body_with_no_calendar_data_at_all_is_the_default_view() {
        let body =
            format!(r#"<D:sync-collection {NS}><D:prop><D:getetag/></D:prop></D:sync-collection>"#);
        assert!(parse_calendar_data(&body).is_verbatim());
    }

    #[test]
    fn a_missing_bound_is_left_open_rather_than_invented() {
        let body = format!(
            r#"<C:calendar-query {NS}><D:prop><C:calendar-data>
                 <C:expand start="20260101T000000Z"/>
               </C:calendar-data></D:prop></C:calendar-query>"#
        );
        let r = parse_calendar_data(&body).expand.unwrap();
        assert_eq!(r.start, stamp("20260101T000000Z"));
        assert_eq!(r.end, None);
    }
}
