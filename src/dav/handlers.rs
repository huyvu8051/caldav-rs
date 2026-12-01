//! HTTP methods.
//!
//! The order the client walks these is not arbitrary and not guessable, so it
//! was captured from a real client rather than read off the RFC:
//!
//! ```text
//! PROPFIND /.well-known/caldav   resourcetype
//! PROPFIND /                     current-user-principal   Depth: 0
//! PROPFIND /principals/<u>/      calendar-home-set        Depth: 0
//! PROPFIND /calendars/<u>/       displayname, ctag, …     Depth: 1
//! PROPFIND /calendars/<u>/<c>/   supported-report-set     Depth: 0
//! REPORT   /calendars/<u>/<c>/   calendar-query           Depth: 1
//! REPORT   /calendars/<u>/<c>/   calendar-multiget        Depth: 1
//! ```
//!
//! Break any one of those and discovery stops at that step, silently -- the
//! client simply shows no calendars.

// Handlers return `Result<HttpResponse, HttpResponse>` so they can bail with
// `?`. Clippy objects to the size of the Err variant, but boxing it would add
// an allocation on every request to move a value that is already going
// straight out of the function -- both arms are finished responses, not
// errors being carried anywhere.
#![allow(clippy::result_large_err)]

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response as HttpResponse};

use super::props;
use super::resource::Resource;
use super::xml::{self, PropName, PropfindBody, Response};
use crate::auth;
use crate::AppState;

/// Advertised on every response to OPTIONS. `calendar-access` is what makes a
/// client try CalDAV at all; without it they treat the server as plain WebDAV.
///
/// Adding COPY and MOVE does not change this string, which is worth stating
/// because the obvious guess is that it should. RFC 4918 18.1 defines class
/// `1` as meeting every MUST in the document, and COPY and MOVE are in the
/// document -- so the claim already covered them and was, until now, the
/// optimistic part of this header rather than a description. Implementing
/// them makes an existing claim true; it adds no token. The token that would
/// be tempting is `2`, and `2` means LOCK, which this server still does not
/// do. Advertising it would make clients take out locks the server then
/// ignores, which is worse than not offering locking at all.
pub const DAV_HEADER: &str = "1, 3, calendar-access";
pub const ALLOW: &str =
    "OPTIONS, GET, HEAD, PUT, DELETE, COPY, MOVE, PROPFIND, PROPPATCH, REPORT, MKCALENDAR";

pub async fn options() -> HttpResponse {
    HttpResponse::builder()
        .status(StatusCode::OK)
        .header("DAV", DAV_HEADER)
        .header(header::ALLOW, ALLOW)
        .body(Body::empty())
        .unwrap()
}

/// `/.well-known/caldav` is where a client starts when given only a hostname.
pub async fn well_known() -> HttpResponse {
    HttpResponse::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header(header::LOCATION, "/")
        .body(Body::empty())
        .unwrap()
}

fn xml_response(status: StatusCode, body: String) -> HttpResponse {
    HttpResponse::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .header("DAV", DAV_HEADER)
        .body(Body::from(body))
        .unwrap()
}

fn unauthorized() -> HttpResponse {
    HttpResponse::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(
            header::WWW_AUTHENTICATE,
            r#"Basic realm="caldav", charset="UTF-8""#,
        )
        .body(Body::empty())
        .unwrap()
}

/// `Depth` for a PROPFIND. `None` means the client asked for infinity.
///
/// RFC 4918 lets a server refuse infinite depth, and this one does: a calendar
/// home at infinity walks every object in every calendar. Refusing is not the
/// same as silently clamping, though -- a client that asked for the whole tree
/// and received one level has been quietly given the wrong answer. It gets a
/// 403 with `DAV:propfind-finite-depth` instead, which CalDAVTester checks in
/// eleven separate tests and which the first version of this server failed
/// every one of.
/// `Ok(Some(n))` a usable depth, `Ok(None)` infinity, `Err(())` nonsense.
///
/// The third case used to read as 1. A header this server cannot interpret
/// then produced a plausible 207 for a request nobody made -- which is the
/// same failure as clamping infinity, one value over.
fn depth(headers: &HeaderMap) -> Result<Option<u8>, ()> {
    match headers.get("depth").and_then(|v| v.to_str().ok()) {
        Some("0") => Ok(Some(0)),
        Some("1") => Ok(Some(1)),
        Some(other) if other.eq_ignore_ascii_case("infinity") => Ok(None),
        Some(_) => Err(()),
        // Absent defaults to infinity per RFC 4918 9.1, but every client sends
        // one explicitly and treating a missing header as a refusal would
        // break the few that do not.
        None => Ok(Some(1)),
    }
}

/// `DAV:` conditions, for errors that are not CalDAV-specific.
fn dav_precondition(status: StatusCode, condition: &str) -> HttpResponse {
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><D:error xmlns:D="DAV:"><D:{condition}/></D:error>"#
    );
    HttpResponse::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(body))
        .unwrap()
}

pub async fn propfind(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Result<HttpResponse, HttpResponse> {
    let (parts, body) = req.into_parts();
    let user = match auth::authenticate(&state, &parts.headers).await {
        Some(u) => u,
        None => return Err(unauthorized()),
    };

    let path = parts.uri.path().to_string();
    let resource = Resource::parse(&path).ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if !props::may_access(&resource, &user.username) {
        // 404 rather than 403: whether another user's calendar exists is not
        // this user's business.
        return Err(StatusCode::NOT_FOUND.into_response());
    }

    let raw = axum::body::to_bytes(body, 1 << 20)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    let text = String::from_utf8_lossy(&raw);
    let requested = match xml::parse_propfind(&text) {
        Ok(PropfindBody::Prop(p)) => p,
        Ok(PropfindBody::AllProp) | Ok(PropfindBody::PropName) => match &resource {
            Resource::Calendar { .. } => props::allprop_calendar(),
            Resource::Object { .. } => props::allprop_object(),
            _ => props::allprop_home(),
        },
        Err(_) => return Err(StatusCode::BAD_REQUEST.into_response()),
    };

    let depth = depth(&parts.headers).map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    let Some(depth) = depth else {
        return Err(dav_precondition(
            StatusCode::FORBIDDEN,
            "propfind-finite-depth",
        ));
    };
    let mut responses = Vec::new();

    match &resource {
        Resource::Root => {
            let mut r = Response::new("/");
            props::fill_root(&mut r, &requested, &user.username);
            responses.push(r);
        }
        Resource::Principal { .. } => {
            let mut r = Response::new(resource.href());
            props::fill_principal(&mut r, &requested, &user);
            responses.push(r);
        }
        Resource::PrincipalSet => {
            let mut r = Response::new(resource.href());
            props::fill_principal_set(&mut r, &requested, &user.username);
            responses.push(r);
            if depth >= 1 {
                let mut pr = Response::new(format!("/principals/{}/", user.username));
                props::fill_principal(&mut pr, &requested, &user);
                responses.push(pr);
            }
        }
        Resource::CalendarHome { user: u } => {
            let home_seq = state.store.home_sync_seq(user.id).await.map_err(internal)?;
            let mut r = Response::new(resource.href());
            props::fill_home(&mut r, &requested, &user, home_seq);
            responses.push(r);
            if depth >= 1 {
                let cals = state.store.calendars(user.id).await.map_err(internal)?;
                for c in cals {
                    let href = Resource::Calendar {
                        user: u.clone(),
                        cal: c.uri.clone(),
                    }
                    .href();
                    let mut cr = Response::new(href);
                    props::fill_calendar(&mut cr, &requested, u, &c);
                    responses.push(cr);
                }
            }
        }
        Resource::Calendar { user: u, cal } => {
            let c = state
                .store
                .calendar(user.id, cal)
                .await
                .map_err(internal)?
                .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
            let mut r = Response::new(resource.href());
            props::fill_calendar(&mut r, &requested, u, &c);
            responses.push(r);
            if depth >= 1 {
                for m in state.store.object_metas(c.id).await.map_err(internal)? {
                    let href = Resource::Object {
                        user: u.clone(),
                        cal: cal.clone(),
                        uri: m.uri.clone(),
                    }
                    .href();
                    let mut or = Response::new(href);
                    props::fill_object_meta(&mut or, &requested, &m);
                    responses.push(or);
                }
            }
        }
        Resource::Object { cal, uri, .. } => {
            let c = state
                .store
                .calendar(user.id, cal)
                .await
                .map_err(internal)?
                .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
            let metas = state.store.object_metas(c.id).await.map_err(internal)?;
            let m = metas
                .into_iter()
                .find(|m| &m.uri == uri)
                .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
            let mut r = Response::new(resource.href());
            props::fill_object_meta(&mut r, &requested, &m);
            responses.push(r);
        }
    }

    Ok(xml_response(
        StatusCode::MULTI_STATUS,
        xml::multistatus(&responses),
    ))
}

/// Stamp one REPORT's cost onto the request span and the histograms.
///
/// `considered` is how many objects this report had to take out of the store
/// in order to answer; `returned` is how many ended up in the response. The
/// distance between them is the measurement: a `calendar-query` whose
/// time-range let the extent pre-filter run loads roughly what it returns,
/// and one that fell through to `all_objects` loads the whole collection to
/// return a handful. Both answer in a multistatus, with the same status code,
/// in indistinguishable wall-clock time on a small calendar -- so without
/// these two numbers there is nothing that tells the two apart until the
/// collection is large enough for a user to complain.
fn record_report(kind: &'static str, considered: usize, returned: usize) {
    let span = tracing::Span::current();
    span.record("dav.report", kind);
    // `as i64` so these arrive as integers rather than as Debug-formatted
    // strings. See the same cast, and the reason for i64 rather than u64, on
    // the status code in `lib.rs`.
    span.record("dav.objects_considered", considered as i64);
    span.record("dav.objects_returned", returned as i64);
    crate::metrics::report(kind, considered as u64, returned as u64);
}

pub async fn report(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Result<HttpResponse, HttpResponse> {
    let (parts, body) = req.into_parts();
    let user = match auth::authenticate(&state, &parts.headers).await {
        Some(u) => u,
        None => return Err(unauthorized()),
    };
    let path = parts.uri.path().to_string();
    let resource = Resource::parse(&path).ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if !props::may_access(&resource, &user.username) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    let raw = axum::body::to_bytes(body, 8 << 20)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    let text = String::from_utf8_lossy(&raw);

    // The report type is the root element. Dispatch on it rather than on the
    // path, because all of them arrive at the same URL.
    let kind = root_element(&text);
    let mut responses = Vec::new();
    // What the `<C:calendar-data>` element asked for, read once: every report
    // below answers the same body, and the modifiers are the same for every
    // object in it.
    let view = xml::parse_calendar_data(&text);

    // sync-collection is the one report that also applies a level up: Apple's
    // clients sync the calendar home rather than each calendar in it, and
    // answering 403 there sends them back to walking every collection on
    // every poll.
    if let (Resource::CalendarHome { user: u }, Some("sync-collection")) =
        (&resource, kind.as_deref())
    {
        return home_sync(&state, &user, u, &text).await;
    }

    let (u, cal_uri) = match &resource {
        Resource::Calendar { user: u, cal } => (u.clone(), cal.clone()),
        _ => return Err(StatusCode::FORBIDDEN.into_response()),
    };
    let cal = state
        .store
        .calendar(user.id, &cal_uri)
        .await
        .map_err(internal)?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

    match kind.as_deref() {
        Some("calendar-multiget") => {
            let (requested, hrefs) =
                xml::parse_multiget(&text).map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
            // An href is only answerable if it names an object in *this*
            // collection. Two things used to go wrong here, both from keeping
            // the last path segment and throwing the rest away:
            //
            // an href the server could not parse vanished from the response
            // entirely, which is the silence the 404 branch below exists to
            // prevent; and an href naming someone else's calendar kept its
            // filename, was looked up here, and was answered under *this*
            // collection's href -- the client asked about one URL and was
            // told about another. Nothing leaked, because the lookup was
            // always scoped to the authorised calendar, but the answer was
            // about a resource nobody asked for.
            let wanted: Vec<(String, Option<String>)> = hrefs
                .iter()
                .map(|h| {
                    let uri = match Resource::parse(h) {
                        Some(Resource::Object { user, cal, uri })
                            if user == u && cal == cal_uri =>
                        {
                            Some(uri)
                        }
                        _ => None,
                    };
                    (h.clone(), uri)
                })
                .collect();
            let uris: Vec<String> = wanted.iter().filter_map(|(_, u)| u.clone()).collect();
            let found = state
                .store
                .objects_by_uri(cal.id, &uris)
                .await
                .map_err(internal)?;
            for (href, uri) in &wanted {
                // Reported as 404 inside the multistatus, never omitted --
                // omission reads as "still there, no properties".
                let Some(uri) = uri else {
                    responses.push(Response::gone(href.clone()));
                    continue;
                };
                let canonical = Resource::Object {
                    user: u.clone(),
                    cal: cal_uri.clone(),
                    uri: uri.clone(),
                }
                .href();
                match found.iter().find(|o| &o.uri == uri) {
                    Some(o) => {
                        let mut r = Response::new(canonical);
                        fill_object_full(&mut r, &requested, o, &view);
                        responses.push(r);
                    }
                    None => responses.push(Response::gone(canonical)),
                }
            }
            // `wanted` is every href the client asked about, `found` is the
            // ones that exist here. A multiget has no pre-filter, which is
            // exactly why it is recorded: it is the control that says the
            // gap on a calendar-query is the filter doing its job rather
            // than an artefact of how these two numbers are counted.
            record_report("calendar-multiget", wanted.len(), found.len());
        }
        // The one report that is not a multistatus: its answer is about the
        // collection's time rather than about any resource in it, so it comes
        // back as a plain calendar body. RFC 4791 7.10.
        Some("free-busy-query") => {
            let range = crate::freebusy::parse_request(&text)
                .ok_or_else(|| precondition(StatusCode::FORBIDDEN, "valid-filter"))?;
            // A range with neither bound asks about all of time. That is a
            // mistake rather than a shorthand -- the same judgement
            // `filter::validate` makes about a calendar-query -- and
            // answering it would mean expanding every recurrence to the
            // horizon to say something the client cannot use.
            if range.start.is_none() && range.end.is_none() {
                return Err(precondition(StatusCode::FORBIDDEN, "valid-filter"));
            }
            let (from, to) = crate::freebusy::window(&range);
            let objects = state.store.all_objects(cal.id).await.map_err(internal)?;
            let ics: Vec<String> = objects.into_iter().map(|o| o.ics).collect();
            let periods = crate::freebusy::busy(&ics, from, to);
            let body = crate::freebusy::to_ical(from, to, &periods, chrono::Utc::now());
            return Ok(HttpResponse::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/calendar; charset=utf-8")
                .body(Body::from(body))
                .unwrap());
        }
        Some("calendar-query") => {
            let mut requested = xml::parse_report_props(&text);
            if requested.is_empty() {
                requested.push(PropName::dav("getetag"));
            }
            // A calendar-query without a filter is not a query. Returning
            // everything would be a plausible-looking answer to a request
            // the client got wrong.
            let filter = super::filter::parse(&text)
                .ok_or_else(|| precondition(StatusCode::FORBIDDEN, "valid-filter"))?;
            if let Err(condition) = super::filter::validate(&filter) {
                return Err(precondition(StatusCode::FORBIDDEN, condition));
            }

            // Objects still have to be opened to evaluate the filter -- the
            // conditions reach inside the iCalendar -- but not all of them.
            // When the filter carries a time-range that every match must
            // intersect, the extent recorded on the row answers for the
            // obvious misses without a parse.
            //
            // This is only sound because the row now records the extent of
            // the *whole* object, recurrences included, and says NULL rather
            // than guessing when a rule is unbounded. Against the old meaning
            // -- the master component's own end -- it would have dropped every
            // recurring event from every query after its first occurrence.
            let ranges = super::filter::required_ranges(&filter);
            let objects = match narrowest(&ranges) {
                Some((from, to)) => state
                    .store
                    .objects_overlapping(cal.id, from, to)
                    .await
                    .map_err(internal)?,
                None => state.store.all_objects(cal.id).await.map_err(internal)?,
            };
            let filter = Some(filter);
            for o in &objects {
                if let Some(f) = &filter {
                    let parsed = crate::ical::parse_calendar(&o.ics);
                    if !super::filter::matches(f, parsed.as_ref()) {
                        continue;
                    }
                }
                let href = Resource::Object {
                    user: u.clone(),
                    cal: cal_uri.clone(),
                    uri: o.uri.clone(),
                }
                .href();
                let mut r = Response::new(href);
                fill_object_full(&mut r, &requested, o, &view);
                responses.push(r);
            }
            // The one that matters. `objects` is what survived the extent
            // pre-filter and was parsed; `responses` is what the filter
            // actually matched. When the filter carries no time-range the
            // first number is the entire collection and this is the only
            // place that says so.
            record_report("calendar-query", objects.len(), responses.len());
        }
        Some("sync-collection") => {
            // An absent or empty token means "I have nothing": the correct
            // answer is the whole collection, because that is how a client
            // performs its first sync or recovers after losing its state.
            //
            // A token that is present but unreadable is a different thing
            // entirely, and RFC 6578 is explicit that it must be refused.
            // Answering it with a full resync looks like success, so a client
            // whose tokens are corrupt -- truncated in storage, from another
            // server, from a collection that was deleted and recreated --
            // never finds out, and quietly refetches everything forever.
            let since = match xml::parse_sync_token_request(&text) {
                None => 0,
                Some(t) if t.trim().is_empty() => 0,
                Some(t) => match props::parse_sync_token(&t) {
                    // Past the collection's own counter: cannot have come
                    // from here.
                    Some(n) if n <= cal.sync_seq => n,
                    _ => {
                        return Err(precondition(StatusCode::FORBIDDEN, "valid-sync-token"));
                    }
                },
            };
            let mut requested = xml::parse_report_props(&text);
            if requested.is_empty() {
                requested.push(PropName::dav("getetag"));
            }
            let wants_data = requested.iter().any(|p| p.local == "calendar-data");

            // The token is built from the highest change actually included,
            // not from the calendar's counter read a moment earlier. The two
            // differ by anything that committed in between, and such a change
            // would be in this response *and* below the token -- reported
            // again on the next sync.
            let (changed, high) = state
                .store
                .changes_since(cal.id, since)
                .await
                .map_err(internal)?;
            let next_token = high.unwrap_or(since);
            let live_uris: Vec<String> = changed
                .iter()
                .filter(|(_, op)| *op != 3)
                .map(|(u, _)| u.clone())
                .collect();
            let live = state
                .store
                .objects_by_uri(cal.id, &live_uris)
                .await
                .map_err(internal)?;

            for (uri, op) in &changed {
                let href = Resource::Object {
                    user: u.clone(),
                    cal: cal_uri.clone(),
                    uri: uri.clone(),
                }
                .href();
                // Deleted objects are reported as a bare 404 response with no
                // propstat. This is the only thing that tells a client to drop
                // its copy, and it is why the change log is append-only.
                if *op == 3 {
                    responses.push(Response::gone(href));
                    continue;
                }
                match live.iter().find(|o| &o.uri == uri) {
                    Some(o) => {
                        let mut r = Response::new(href);
                        if wants_data {
                            fill_object_full(&mut r, &requested, o, &view);
                        } else {
                            let meta = crate::store::ObjectMeta {
                                uri: o.uri.clone(),
                                etag: o.etag.clone(),
                                size: o.size,
                                modified_at: o.modified_at,
                            };
                            props::fill_object_meta(&mut r, &requested, &meta);
                        }
                        responses.push(r);
                    }
                    // Changed and then removed between the two queries.
                    None => responses.push(Response::gone(href)),
                }
            }
            // Considered is the change-log slice this token opened, which
            // is what a client that has fallen far behind pays for.
            record_report("sync-collection", changed.len(), responses.len());
            return Ok(xml_response(
                StatusCode::MULTI_STATUS,
                xml::multistatus_with_token(&responses, &props::sync_token(next_token)),
            ));
        }
        _ => return Err(StatusCode::BAD_REQUEST.into_response()),
    }

    Ok(xml_response(
        StatusCode::MULTI_STATUS,
        xml::multistatus(&responses),
    ))
}

/// One object, in whichever form this pass asked for.
enum LiveObject {
    Full(Box<crate::store::CalendarObject>),
    Meta(Box<crate::store::ObjectMeta>),
}

/// `sync-collection` against the calendar home: the same report, over every
/// calendar the principal owns, keyed on the home's own counter.
async fn home_sync(
    state: &AppState,
    user: &crate::store::Principal,
    user_name: &str,
    text: &str,
) -> Result<HttpResponse, HttpResponse> {
    let current = state.store.home_sync_seq(user.id).await.map_err(internal)?;
    let since = match xml::parse_sync_token_request(text) {
        None => 0,
        Some(t) if t.trim().is_empty() => 0,
        Some(t) => match props::parse_sync_token(&t) {
            Some(n) if n <= current => n,
            _ => return Err(precondition(StatusCode::FORBIDDEN, "valid-sync-token")),
        },
    };

    let mut requested = xml::parse_report_props(text);
    if requested.is_empty() {
        requested.push(PropName::dav("getetag"));
    }
    let wants_data = requested.iter().any(|p| p.local == "calendar-data");
    let view = xml::parse_calendar_data(text);

    let changed = state
        .store
        .home_changes_since(user.id, since)
        .await
        .map_err(internal)?;
    let (changed, high) = changed;
    let current = high.unwrap_or(current);

    // Everything this loop needs, fetched once per calendar rather than once
    // per object. It used to call `object_metas` inside the loop, which made
    // the home-level report quadratic: a k6 run measured 3.75ms per entry
    // against 0.017ms for the per-calendar form on the same 2000 rows, 259
    // times slower -- and the home form is the one Apple's clients use.
    let mut by_calendar: std::collections::HashMap<&str, Vec<&String>> =
        std::collections::HashMap::new();
    for (cal_uri, uri, op) in &changed {
        if *op != 3 {
            by_calendar.entry(cal_uri.as_str()).or_default().push(uri);
        }
    }

    // Keyed by owned strings. The obvious alternative was to key on borrows
    // and reach for `Box::leak` to make the lifetimes work, which would leak
    // a little memory on every sync request forever -- a clone per changed
    // object is the cheaper mistake by a wide margin.
    let mut live: std::collections::HashMap<(String, String), LiveObject> =
        std::collections::HashMap::new();
    for (cal_uri, uris) in &by_calendar {
        let Some(cal) = state
            .store
            .calendar(user.id, cal_uri)
            .await
            .map_err(internal)?
        else {
            continue;
        };
        if wants_data {
            let owned: Vec<String> = uris.iter().map(|u| (*u).clone()).collect();
            for o in state
                .store
                .objects_by_uri(cal.id, &owned)
                .await
                .map_err(internal)?
            {
                live.insert(
                    ((*cal_uri).to_string(), o.uri.clone()),
                    LiveObject::Full(Box::new(o)),
                );
            }
        } else {
            for m in state.store.object_metas(cal.id).await.map_err(internal)? {
                if uris.iter().any(|u| **u == m.uri) {
                    live.insert(
                        ((*cal_uri).to_string(), m.uri.clone()),
                        LiveObject::Meta(Box::new(m)),
                    );
                }
            }
        }
    }

    let mut responses = Vec::new();
    for (cal_uri, uri, op) in &changed {
        let href = Resource::Object {
            user: user_name.to_string(),
            cal: cal_uri.clone(),
            uri: uri.clone(),
        }
        .href();
        if *op == 3 {
            responses.push(Response::gone(href));
            continue;
        }
        // Deleted and recreated between the log row and this read: the change
        // log is append-only and outlives the object, so a missing one here
        // is reported gone rather than skipped.
        match live.get(&(cal_uri.clone(), uri.clone())) {
            Some(LiveObject::Full(o)) => {
                let mut r = Response::new(href);
                fill_object_full(&mut r, &requested, o, &view);
                responses.push(r);
            }
            Some(LiveObject::Meta(m)) => {
                let mut r = Response::new(href);
                props::fill_object_meta(&mut r, &requested, m);
                responses.push(r);
            }
            None => responses.push(Response::gone(href)),
        }
    }

    // Same report, one level up, and recorded under the same name: a client
    // syncing the home and a client syncing each calendar are asking the same
    // question, and splitting them would need two panels to read one answer.
    record_report("sync-collection", changed.len(), responses.len());
    Ok(xml_response(
        StatusCode::MULTI_STATUS,
        xml::multistatus_with_token(&responses, &props::sync_token(current)),
    ))
}

/// Fills a response for an object, `<C:calendar-data>` included.
///
/// `view` is what the `<calendar-data>` element asked for. It used to be
/// ignored entirely: the element was recognised as a requested property and
/// the whole stored object came back, so `<C:expand>` and a `<C:comp>`
/// selection were parsed by the client, sent, and silently discarded here --
/// a request that looks answered and is not.
/// The tightest window the collected ranges allow.
///
/// Every range is a condition the object must satisfy, so intersecting them
/// is sound: the latest start and the earliest end. An empty intersection
/// means the filter cannot match anything, and the query answers nothing --
/// correctly, and without reading a row.
fn narrowest(
    ranges: &[super::filter::TimeRange],
) -> Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
    let mut iter = ranges.iter().map(|r| r.bounds());
    let first = iter.next()?;
    Some(iter.fold(first, |(a, b), (c, d)| (a.max(c), b.min(d))))
}

fn fill_object_full(
    res: &mut Response,
    requested: &[PropName],
    obj: &crate::store::CalendarObject,
    view: &crate::ical::CalendarView,
) {
    let meta = crate::store::ObjectMeta {
        uri: obj.uri.clone(),
        etag: obj.etag.clone(),
        size: obj.size,
        modified_at: obj.modified_at,
    };
    let (data, rest): (Vec<_>, Vec<_>) = requested
        .iter()
        .cloned()
        .partition(|p| p.local == "calendar-data");
    props::fill_object_meta(res, &rest, &meta);
    if data.is_empty() {
        return;
    }
    // Rendered once even when asked for twice: a view is not cheap, and a
    // body repeating the same property is already malformed.
    let rendered = crate::ical::render(&obj.ics, view);
    for name in data {
        res.set(name, xml::PropValue::Text(rendered.clone()));
    }
}

pub async fn get(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Result<HttpResponse, HttpResponse> {
    let user = match auth::authenticate(&state, req.headers()).await {
        Some(u) => u,
        None => return Err(unauthorized()),
    };
    let resource =
        Resource::parse(req.uri().path()).ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if !props::may_access(&resource, &user.username) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    // GET on a calendar is how most clients offer "export", and how a plain
    // browser or curl gets anything useful out of the server at all. RFC 4791
    // does not require it; 405 is legal and unhelpful.
    if let Resource::Calendar { cal, .. } = &resource {
        let c = state
            .store
            .calendar(user.id, cal)
            .await
            .map_err(internal)?
            .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
        let objects = state.store.all_objects(c.id).await.map_err(internal)?;
        let bodies: Vec<String> = objects.into_iter().map(|o| o.ics).collect();
        let body = crate::ical::merge(&bodies);
        return Ok(HttpResponse::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/calendar; charset=utf-8")
            // The collection's ctag: the aggregate changes exactly when the
            // collection does.
            .header(header::ETAG, format!("\"{}\"", c.sync_seq))
            .body(Body::from(body))
            .unwrap());
    }

    let Resource::Object { cal, uri, .. } = resource else {
        return Err(StatusCode::METHOD_NOT_ALLOWED.into_response());
    };
    let c = state
        .store
        .calendar(user.id, &cal)
        .await
        .map_err(internal)?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    let obj = state
        .store
        .object(c.id, &uri)
        .await
        .map_err(internal)?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

    Ok(HttpResponse::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/calendar; charset=utf-8")
        .header(header::ETAG, obj.etag)
        .body(Body::from(obj.ics))
        .unwrap())
}

fn root_element(xml: &str) -> Option<String> {
    let start = xml.find('<')?;
    let rest = &xml[start..];
    // Skip the declaration and any processing instructions.
    let rest = rest
        .strip_prefix("<?")
        .map_or(rest, |r| r.find("?>").map_or(rest, |i| &r[i + 2..]));
    let open = rest.find('<')? + 1;
    let tail = &rest[open..];
    let end = tail.find(|c: char| c.is_whitespace() || c == '>' || c == '/')?;
    Some(
        tail[..end]
            .rsplit(':')
            .next()
            .unwrap_or(&tail[..end])
            .to_string(),
    )
}

fn internal<E: std::fmt::Display>(e: E) -> HttpResponse {
    tracing::error!(error = %e, "store error");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// `PUT` an object.
///
/// Two preconditions carry the whole of CalDAV's conflict story:
///   * `If-None-Match: *` -- create only. A second client racing to create the
///     same href gets 412 instead of silently overwriting.
///   * `If-Match: "etag"` -- update only if unchanged. Without it, the classic
///     lost update: two clients both read version 1, both write, and the
///     slower one wins having never seen the other's change.
pub async fn put(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Result<HttpResponse, HttpResponse> {
    let (parts, body) = req.into_parts();
    let user = match auth::authenticate(&state, &parts.headers).await {
        Some(u) => u,
        None => return Err(unauthorized()),
    };
    let resource =
        Resource::parse(parts.uri.path()).ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if !props::may_access(&resource, &user.username) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    let Resource::Object { cal, uri, .. } = resource else {
        return Err(StatusCode::METHOD_NOT_ALLOWED.into_response());
    };
    let c = state
        .store
        .calendar(user.id, &cal)
        .await
        .map_err(internal)?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

    let raw = axum::body::to_bytes(body, 10 << 20)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE.into_response())?;
    let ics = String::from_utf8(raw.to_vec())
        .map_err(|_| precondition(StatusCode::BAD_REQUEST, "valid-calendar-data"))?;

    // Rejected here rather than stored and puzzled over later. The parser
    // itself is deliberately more permissive -- it is also what filters run
    // against, and refusing to *read* an object is not the same as refusing
    // to store it.
    let calendar = crate::ical::parse_calendar(&ics)
        .ok_or_else(|| precondition(StatusCode::BAD_REQUEST, "valid-calendar-data"))?;
    if let Err(condition) = crate::ical::validate_object(&calendar) {
        return Err(precondition(StatusCode::FORBIDDEN, condition));
    }
    let parsed = crate::ical::parse(&ics)
        .ok_or_else(|| precondition(StatusCode::BAD_REQUEST, "valid-calendar-object-resource"))?;

    let existing = state.store.object(c.id, &uri).await.map_err(internal)?;

    // The UID is part of what the URL means. Changing it turns an update into
    // a different event wearing the old one's URL, and every client that
    // cached the old UID now disagrees with the server about what lives here.
    if let Some(old) = &existing {
        if old.uid != parsed.uid {
            return Err(precondition(StatusCode::FORBIDDEN, "no-uid-conflict"));
        }
    }
    if let Some(other) = state
        .store
        .object_with_uid(c.id, &parsed.uid, &uri)
        .await
        .map_err(internal)?
    {
        tracing::debug!(uid = %parsed.uid, %other, "rejecting duplicate UID");
        return Err(precondition(StatusCode::FORBIDDEN, "no-uid-conflict"));
    }

    // Deliberately not `check_preconditions` here. Checking the tag in this
    // handler and writing in another transaction leaves a window between the
    // two, and a k6 run with twenty writers holding one tag found six of
    // them answered 204 -- five lost updates, each one told it had won. The
    // precondition and the write have to be a single decision, so both
    // happen inside one transaction in the store, holding the row.
    let if_match = parts
        .headers
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok());
    let if_none_match_star = parts
        .headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == "*")
        .unwrap_or(false);

    let etag = state
        .store
        .put_object_if_match(c.id, &uri, &parsed.uid, &ics, if_match, if_none_match_star)
        .await
        .map_err(internal)?
        .ok_or_else(|| StatusCode::PRECONDITION_FAILED.into_response())?;

    Ok(HttpResponse::builder()
        .status(if existing.is_some() {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::CREATED
        })
        .header(header::ETAG, etag)
        .body(Body::empty())
        .unwrap())
}

pub async fn delete(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Result<HttpResponse, HttpResponse> {
    let user = match auth::authenticate(&state, req.headers()).await {
        Some(u) => u,
        None => return Err(unauthorized()),
    };
    let resource =
        Resource::parse(req.uri().path()).ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if !props::may_access(&resource, &user.username) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    // RFC 4918 9.6: DELETE on a collection removes the collection and every
    // member of it. Without this arm MKCALENDAR could create a calendar that
    // nothing could ever remove -- the portal's "unlink" had no way to clean
    // up after itself, so disconnecting a Notion database left a collection
    // behind that still appeared in every calendar client and synced with
    // nothing.
    if let Resource::Calendar { cal, .. } = &resource {
        // "Depth" on a collection DELETE must be infinity if it is sent at
        // all; 9.6.1 says a server MUST reject anything else rather than
        // quietly delete less than asked.
        if let Some(d) = req.headers().get("depth").and_then(|v| v.to_str().ok()) {
            if !d.trim().eq_ignore_ascii_case("infinity") {
                return Err(StatusCode::BAD_REQUEST.into_response());
            }
        }
        return if state
            .store
            .delete_calendar(user.id, cal)
            .await
            .map_err(internal)?
        {
            Ok(StatusCode::NO_CONTENT.into_response())
        } else {
            Err(StatusCode::NOT_FOUND.into_response())
        };
    }
    let Resource::Object { cal, uri, .. } = resource else {
        return Err(StatusCode::METHOD_NOT_ALLOWED.into_response());
    };
    let c = state
        .store
        .calendar(user.id, &cal)
        .await
        .map_err(internal)?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

    let existing = state.store.object(c.id, &uri).await.map_err(internal)?;
    let Some(existing) = existing else {
        return Err(StatusCode::NOT_FOUND.into_response());
    };
    // A conditional delete matters as much as a conditional write: deleting
    // an event someone else just rescheduled destroys their change.
    check_preconditions(req.headers(), Some(&existing.etag))?;
    state
        .store
        .delete_object(c.id, &uri)
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Which of the two transfer methods is running. They differ in exactly one
/// place -- whether the source survives -- so they share a body rather than
/// being two near-copies that drift apart at the next precondition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    Copy,
    Move,
}

/// `COPY` (RFC 4918 9.8) and `MOVE` (9.9) of a calendar object.
///
/// Three independent questions get asked here and it matters that they stay
/// independent, because clients send them in every combination:
///
///   * `Destination` -- where to. Absolute URL or path; another host is 502.
///   * `Overwrite` -- may the destination be replaced. Default `T`.
///   * `If-Match` / `If-None-Match` -- is the *source* still what the client
///     last read. These name the request target, which for COPY and MOVE is
///     the source (RFC 9110 13.1), so they are the same lost-update guard
///     DELETE uses and not a second opinion about the destination.
///
/// Conflating the last two is the easy mistake: `Overwrite: F` and
/// `If-None-Match: *` look like they ask the same thing, but one is about the
/// destination and the other about the source, and a client that sends both
/// means both.
pub async fn copy_move(
    State(state): State<AppState>,
    req: Request<Body>,
    op: Transfer,
) -> Result<HttpResponse, HttpResponse> {
    let user = match auth::authenticate(&state, req.headers()).await {
        Some(u) => u,
        None => return Err(unauthorized()),
    };
    // Neither method carries a body this server understands, so it is dropped
    // rather than read into memory.
    let (parts, _) = req.into_parts();
    let source =
        Resource::parse(parts.uri.path()).ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if !props::may_access(&source, &user.username) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }

    let Resource::Object {
        cal: src_cal,
        uri: src_uri,
        ..
    } = source
    else {
        // COPY and MOVE of a whole collection are NOT implemented, on purpose.
        //
        // RFC 4918 9.8.3 wants a collection COPY to be a depth-infinity walk
        // reporting per-member failures in a 207, and MOVE of a calendar is
        // worse than it looks: the change log is keyed by calendar_id and
        // every client's sync token is a number inside that calendar, so
        // moving one either rewrites history under those tokens or strands
        // them silently. This server already refuses depth-infinity PROPFIND
        // for the same family of reason, and a renamed calendar that quietly
        // resyncs from scratch for every client is not an improvement on
        // being told no.
        //
        // 501 rather than 405 or 403: the method exists here and works on
        // objects. 405 tells a client to stop trying COPY and MOVE at all,
        // and 403 reads as a permission problem it might retry as another
        // user. 501 says what is actually true -- not implemented for this
        // kind of resource.
        return Err(
            if matches!(
                source,
                Resource::Calendar { .. } | Resource::CalendarHome { .. }
            ) {
                StatusCode::NOT_IMPLEMENTED.into_response()
            } else {
                StatusCode::METHOD_NOT_ALLOWED.into_response()
            },
        );
    };

    let src_c = state
        .store
        .calendar(user.id, &src_cal)
        .await
        .map_err(internal)?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    let src_obj = state
        .store
        .object(src_c.id, &src_uri)
        .await
        .map_err(internal)?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

    let dest_path = destination(&parts.headers, &parts.uri)?;
    // A path with no place in this server's layout has no parent collection
    // for the resource to be created in, which is what 409 means here.
    let dest = Resource::parse(&dest_path).ok_or_else(|| StatusCode::CONFLICT.into_response())?;
    let Resource::Object {
        user: dest_user,
        cal: dest_cal,
        uri: dest_uri,
    } = dest
    else {
        // An object onto a collection. Not 409 -- the collection is there,
        // the client simply asked for something this server will not do.
        return Err(StatusCode::FORBIDDEN.into_response());
    };
    // Another principal's home. 403 rather than the 404 used for a *source*
    // in someone else's space: the client wrote this path itself, so saying
    // no discloses nothing it did not already know, and 403 is what RFC 4918
    // 9.8.5 asks for when the destination may not be written.
    if dest_user != user.username {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    let dest_c = state
        .store
        .calendar(user.id, &dest_cal)
        .await
        .map_err(internal)?
        // RFC 4918 9.8.5: a resource cannot be created at the destination
        // until the collections above it exist. MKCALENDAR first.
        .ok_or_else(|| StatusCode::CONFLICT.into_response())?;

    // RFC 4918 9.9.5 names this explicitly for MOVE, and COPY onto itself is
    // the same nonsense: it would delete the source to write it back.
    if dest_c.id == src_c.id && dest_uri == src_uri {
        return Err(StatusCode::FORBIDDEN.into_response());
    }

    let existing = state
        .store
        .object(dest_c.id, &dest_uri)
        .await
        .map_err(internal)?;
    if existing.is_some() && !overwrite(&parts.headers) {
        return Err(StatusCode::PRECONDITION_FAILED.into_response());
    }

    // CalDAV keys a calendar by UID as well as by URL, so the destination
    // calendar must not already hold this UID somewhere else. Same check the
    // PUT path makes, and the same reason: two hrefs claiming one event is a
    // duplicate no client can reconcile.
    if let Some(other) = state
        .store
        .object_with_uid(dest_c.id, &src_obj.uid, &dest_uri)
        .await
        .map_err(internal)?
    {
        // A MOVE within one calendar finds its own source holding the UID.
        // That is not a conflict -- the source is about to stop existing.
        // A COPY in the same position is a real one, and refusing it is the
        // whole point: duplicating an event inside a calendar is exactly what
        // `no-uid-conflict` exists to prevent.
        let is_own_source = op == Transfer::Move && dest_c.id == src_c.id && other == src_uri;
        if !is_own_source {
            tracing::debug!(uid = %src_obj.uid, %other, "rejecting duplicate UID");
            return Err(precondition(StatusCode::FORBIDDEN, "no-uid-conflict"));
        }
    }

    check_preconditions(&parts.headers, Some(src_obj.etag.as_str()))?;

    let (overwrote, etag) = match op {
        Transfer::Copy => {
            // The UID travels with the body rather than being re-parsed out
            // of it: the source was validated when it was PUT. The bounds are
            // no longer carried across, because they are derived from the
            // body inside put_object now, and a copy deriving them from the
            // same bytes cannot disagree with its original.
            let etag = state
                .store
                .put_object(dest_c.id, &dest_uri, &src_obj.uid, &src_obj.ics)
                .await
                .map_err(internal)?;
            (existing.is_some(), etag)
        }
        Transfer::Move => {
            let overwrote = state
                .store
                .move_object(src_c.id, &src_uri, dest_c.id, &dest_uri)
                .await
                .map_err(internal)?
                // It was there when we read it and is not now, so another
                // request deleted it in between. Report it gone rather than
                // manufacturing a destination copy of something that no
                // longer exists.
                .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
            (overwrote, src_obj.etag.clone())
        }
    };

    // RFC 4918 9.8.5 and 9.9.4. The ETag is not required on either, but a
    // client that gets it does not have to GET the destination back to learn
    // the version it just created.
    Ok(HttpResponse::builder()
        .status(if overwrote {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::CREATED
        })
        .header(header::ETAG, etag)
        .body(Body::empty())
        .unwrap())
}

/// `Overwrite` (RFC 4918 10.6). Absent means `T` -- replace.
///
/// Only a literal `F` refuses. Anything else is taken as the default, because
/// the alternative is rejecting a request over a typo in a header whose two
/// legal values are single letters.
fn overwrite(headers: &HeaderMap) -> bool {
    match headers.get("overwrite").and_then(|v| v.to_str().ok()) {
        Some(v) => !v.trim().eq_ignore_ascii_case("F"),
        None => true,
    }
}

/// The `Destination` header (RFC 4918 10.3), reduced to a path on this server.
///
/// Both forms are in the wild -- an absolute URL and a bare path -- and a
/// server that understands only one of them fails the other with a message
/// about nothing in particular.
fn destination(headers: &HeaderMap, uri: &axum::http::Uri) -> Result<String, HttpResponse> {
    let raw = headers
        .get("destination")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        // RFC 4918 10.3 makes the header mandatory on both methods. Guessing
        // one is not an option: every guess is some other resource.
        .ok_or_else(|| StatusCode::BAD_REQUEST.into_response())?;

    if raw.starts_with('/') {
        return Ok(strip_query(raw));
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err(StatusCode::BAD_REQUEST.into_response());
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(StatusCode::BAD_REQUEST.into_response());
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };

    let mine = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()))
        .unwrap_or("");
    // An empty `mine` means the server cannot say what it is called -- a
    // proxy dropped Host, or this is a synthetic request. It is taken as
    // agreement rather than a refusal: rejecting every absolute Destination
    // on the strength of a header the client never controlled would break
    // the clients that send the more correct of the two forms.
    if !mine.is_empty()
        && normalise_authority(mine, scheme) != normalise_authority(authority, scheme)
    {
        // RFC 4918 9.8.5 and 9.9.4: 502 for a destination on another server.
        // Copying it here anyway would park the resource at a URL the client
        // did not ask for and will never look at.
        return Err(StatusCode::BAD_GATEWAY.into_response());
    }
    Ok(strip_query(path))
}

/// Host and port for comparison: lowercased, userinfo dropped, and the
/// scheme's default port removed so `example.com` and `example.com:80` are
/// not read as two different servers.
fn normalise_authority(authority: &str, scheme: &str) -> String {
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase();
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        ":443"
    } else {
        ":80"
    };
    host.strip_suffix(default_port)
        .unwrap_or(host.as_str())
        .to_string()
}

/// A Destination names a resource, and this server's resources are paths.
/// A query or fragment on one is not part of what it names.
fn strip_query(path: &str) -> String {
    path.split(['?', '#']).next().unwrap_or(path).to_string()
}

fn check_preconditions(headers: &HeaderMap, current: Option<&str>) -> Result<(), HttpResponse> {
    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        if inm.trim() == "*" && current.is_some() {
            return Err(StatusCode::PRECONDITION_FAILED.into_response());
        }
    }
    if let Some(im) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()) {
        let want = im.trim();
        match current {
            None => {
                // A 412 is the one refusal a client cannot diagnose from the
                // outside: the response carries no hint of what the server
                // thought the tag was. Logging both sides turns an interop
                // bug that takes an afternoon of packet capture into a line
                // in the server log.
                tracing::debug!(%want, "If-Match on a resource that does not exist");
                return Err(StatusCode::PRECONDITION_FAILED.into_response());
            }
            Some(have) if want != "*" && !want.split(',').any(|t| t.trim() == have) => {
                tracing::debug!(%want, %have, "If-Match does not match the current ETag");
                return Err(StatusCode::PRECONDITION_FAILED.into_response());
            }
            _ => {}
        }
    }
    Ok(())
}

/// CalDAV errors carry a machine-readable condition element, and clients do
/// read it -- a bare 400 tells them only that something was wrong.
fn precondition(status: StatusCode, condition: &str) -> HttpResponse {
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><D:error xmlns:D="DAV:" xmlns:C="{}"><C:{}/></D:error>"#,
        xml::NS_CALDAV,
        condition
    );
    HttpResponse::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(body))
        .unwrap()
}

/// `MKCALENDAR` (RFC 4791 5.3.1).
pub async fn mkcalendar(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Result<HttpResponse, HttpResponse> {
    let (parts, body) = req.into_parts();
    let user = match auth::authenticate(&state, &parts.headers).await {
        Some(u) => u,
        None => return Err(unauthorized()),
    };
    let resource =
        Resource::parse(parts.uri.path()).ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if !props::may_access(&resource, &user.username) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    let Resource::Calendar { cal, .. } = resource else {
        return Err(StatusCode::METHOD_NOT_ALLOWED.into_response());
    };
    if state
        .store
        .calendar(user.id, &cal)
        .await
        .map_err(internal)?
        .is_some()
    {
        // RFC 4918 5.1: MKCOL on an existing resource is 405, not a silent
        // overwrite of someone's calendar.
        return Err(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }

    let raw = axum::body::to_bytes(body, 1 << 20)
        .await
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&raw);
    let set = xml::parse_proppatch(&text).unwrap_or_default();
    let name = set
        .iter()
        .find(|(p, _)| p.local == "displayname")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| cal.clone());
    let color = set
        .iter()
        .find(|(p, _)| p.local == "calendar-color")
        .map(|(_, v)| v.clone());

    state
        .store
        .create_calendar(user.id, &cal, &name, color.as_deref())
        .await
        .map_err(internal)?;
    Ok(StatusCode::CREATED.into_response())
}

/// `PROPPATCH`. Only the properties this server can actually store are
/// accepted; the rest get 403 inside the multistatus, which is what tells a
/// client to stop trying rather than to retry forever.
pub async fn proppatch(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Result<HttpResponse, HttpResponse> {
    let (parts, body) = req.into_parts();
    let user = match auth::authenticate(&state, &parts.headers).await {
        Some(u) => u,
        None => return Err(unauthorized()),
    };
    let resource =
        Resource::parse(parts.uri.path()).ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if !props::may_access(&resource, &user.username) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    let Resource::Calendar { cal, .. } = &resource else {
        return Err(StatusCode::METHOD_NOT_ALLOWED.into_response());
    };
    let c = state
        .store
        .calendar(user.id, cal)
        .await
        .map_err(internal)?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

    let raw = axum::body::to_bytes(body, 1 << 20)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    let text = String::from_utf8_lossy(&raw);
    let set = xml::parse_proppatch(&text).map_err(|_| StatusCode::BAD_REQUEST.into_response())?;

    let mut accepted = Vec::new();
    let mut refused = Vec::new();
    let (mut name, mut color, mut desc, mut order) = (None, None, None, None);
    for (prop, value) in &set {
        match (prop.ns.as_str(), prop.local.as_str()) {
            (xml::NS_DAV, "displayname") => {
                name = Some(value.clone());
                accepted.push(prop.clone());
            }
            (xml::NS_ICAL, "calendar-color") => {
                color = Some(value.clone());
                accepted.push(prop.clone());
            }
            (xml::NS_CALDAV, "calendar-description") => {
                desc = Some(value.clone());
                accepted.push(prop.clone());
            }
            (xml::NS_ICAL, "calendar-order") => {
                order = value.parse::<i32>().ok();
                accepted.push(prop.clone());
            }
            _ => refused.push(prop.clone()),
        }
    }
    state
        .store
        .set_calendar_props(
            c.id,
            name.as_deref(),
            color.as_deref(),
            desc.as_deref(),
            order,
        )
        .await
        .map_err(internal)?;

    let mut r = Response::new(resource.href());
    for p in accepted {
        r.set(p, xml::PropValue::Empty);
    }
    for p in refused {
        r.forbidden(p);
    }
    Ok(xml_response(
        StatusCode::MULTI_STATUS,
        xml::multistatus(&[r]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_report_type_from_the_root_element() {
        assert_eq!(
            root_element(
                r#"<?xml version="1.0"?><c:calendar-multiget xmlns:c="urn:ietf:params:xml:ns:caldav">"#
            )
            .as_deref(),
            Some("calendar-multiget")
        );
        assert_eq!(
            root_element(r#"<calendar-query xmlns="urn:ietf:params:xml:ns:caldav"/>"#).as_deref(),
            Some("calendar-query")
        );
        assert_eq!(
            root_element(r#"<?xml version="1.0"?><d:sync-collection xmlns:d="DAV:">"#).as_deref(),
            Some("sync-collection")
        );
    }

    #[test]
    fn infinite_depth_is_refused_not_clamped() {
        // Infinity on a calendar home would walk every object in every
        // calendar. No client asks for it and no server should offer it.
        let mut h = HeaderMap::new();
        assert_eq!(depth(&h), Ok(Some(1)));
        h.insert("depth", "0".parse().unwrap());
        assert_eq!(depth(&h), Ok(Some(0)));
        h.insert("depth", "infinity".parse().unwrap());
        // Refused, not clamped: a client that asked for the whole tree and
        // got one level has been handed the wrong answer silently.
        assert_eq!(depth(&h), Ok(None));
        // And a value this server cannot read is not quietly 1.
        h.insert("depth", "2".parse().unwrap());
        assert_eq!(depth(&h), Err(()));
        h.insert("depth", "banana".parse().unwrap());
        assert_eq!(depth(&h), Err(()));
    }
}
