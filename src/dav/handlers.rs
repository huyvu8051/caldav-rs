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
pub const DAV_HEADER: &str = "1, 3, calendar-access";
pub const ALLOW: &str = "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, REPORT";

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
        .header(header::WWW_AUTHENTICATE, r#"Basic realm="caldav", charset="UTF-8""#)
        .body(Body::empty())
        .unwrap()
}

/// `Depth` defaults to infinity per RFC 4918, but a calendar home with
/// infinity would walk every object in every calendar. Clamped to 1, which is
/// what the depth-limited servers do and what clients actually ask for.
fn depth(headers: &HeaderMap) -> u8 {
    match headers.get("depth").and_then(|v| v.to_str().ok()) {
        Some("0") => 0,
        Some("1") => 1,
        _ => 1,
    }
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

    let depth = depth(&parts.headers);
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
        Resource::CalendarHome { user: u } => {
            let mut r = Response::new(resource.href());
            props::fill_home(&mut r, &requested, &user);
            responses.push(r);
            if depth >= 1 {
                let cals = state.store.calendars(user.id).await.map_err(internal)?;
                for c in cals {
                    let href = Resource::Calendar { user: u.clone(), cal: c.uri.clone() }.href();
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
                    let href =
                        Resource::Object { user: u.clone(), cal: cal.clone(), uri: m.uri.clone() }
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

    Ok(xml_response(StatusCode::MULTI_STATUS, xml::multistatus(&responses)))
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

    let raw = axum::body::to_bytes(body, 8 << 20)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    let text = String::from_utf8_lossy(&raw);

    // The report type is the root element. Dispatch on it rather than on the
    // path, because all three arrive at the same URL.
    let kind = root_element(&text);
    let mut responses = Vec::new();

    match kind.as_deref() {
        Some("calendar-multiget") => {
            let (requested, hrefs) =
                xml::parse_multiget(&text).map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
            // Clients send full hrefs; the store knows only the last segment.
            let uris: Vec<String> = hrefs
                .iter()
                .filter_map(|h| Resource::parse(h))
                .filter_map(|r| match r {
                    Resource::Object { uri, .. } => Some(uri),
                    _ => None,
                })
                .collect();
            let found = state.store.objects_by_uri(cal.id, &uris).await.map_err(internal)?;
            for uri in &uris {
                let href =
                    Resource::Object { user: u.clone(), cal: cal_uri.clone(), uri: uri.clone() }
                        .href();
                match found.iter().find(|o| &o.uri == uri) {
                    Some(o) => {
                        let mut r = Response::new(href);
                        fill_object_full(&mut r, &requested, o);
                        responses.push(r);
                    }
                    // An href the client asked for that is no longer here.
                    // Reported as 404 inside the multistatus, not omitted --
                    // omission reads as "still there, no properties".
                    None => responses.push(Response::gone(href)),
                }
            }
        }
        Some("calendar-query") => {
            // No filter evaluation yet: everything is returned. That is a
            // superset of any filter, so clients stay correct while being
            // handed more than they asked for. Narrowing is the next step,
            // and the one that needs RRULE expansion to be right.
            let requested = match xml::parse_propfind(&text) {
                Ok(PropfindBody::Prop(p)) => p,
                _ => vec![PropName::dav("getetag")],
            };
            let metas = state.store.object_metas(cal.id).await.map_err(internal)?;
            let wants_data = requested.iter().any(|p| p.local == "calendar-data");
            let full = if wants_data {
                let uris: Vec<String> = metas.iter().map(|m| m.uri.clone()).collect();
                state.store.objects_by_uri(cal.id, &uris).await.map_err(internal)?
            } else {
                vec![]
            };
            for m in &metas {
                let href =
                    Resource::Object { user: u.clone(), cal: cal_uri.clone(), uri: m.uri.clone() }
                        .href();
                let mut r = Response::new(href);
                match full.iter().find(|o| o.uri == m.uri) {
                    Some(o) => fill_object_full(&mut r, &requested, o),
                    None => props::fill_object_meta(&mut r, &requested, m),
                }
                responses.push(r);
            }
        }
        _ => return Err(StatusCode::BAD_REQUEST.into_response()),
    }

    Ok(xml_response(StatusCode::MULTI_STATUS, xml::multistatus(&responses)))
}

fn fill_object_full(
    res: &mut Response,
    requested: &[PropName],
    obj: &crate::store::CalendarObject,
) {
    let meta = crate::store::ObjectMeta {
        uri: obj.uri.clone(),
        etag: obj.etag.clone(),
        size: obj.size,
        modified_at: obj.modified_at,
    };
    let (data, rest): (Vec<_>, Vec<_>) =
        requested.iter().cloned().partition(|p| p.local == "calendar-data");
    props::fill_object_meta(res, &rest, &meta);
    for name in data {
        res.set(name, xml::PropValue::Text(obj.ics.clone()));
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
    let rest = rest.strip_prefix("<?").map_or(rest, |r| {
        r.find("?>").map_or(rest, |i| &r[i + 2..])
    });
    let open = rest.find('<')? + 1;
    let tail = &rest[open..];
    let end = tail.find(|c: char| c.is_whitespace() || c == '>' || c == '/')?;
    Some(tail[..end].rsplit(':').next().unwrap_or(&tail[..end]).to_string())
}

fn internal<E: std::fmt::Display>(e: E) -> HttpResponse {
    tracing::error!(error = %e, "store error");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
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
    fn depth_defaults_to_one_not_infinity() {
        // Infinity on a calendar home would walk every object in every
        // calendar. No client asks for it and no server should offer it.
        let mut h = HeaderMap::new();
        assert_eq!(depth(&h), 1);
        h.insert("depth", "0".parse().unwrap());
        assert_eq!(depth(&h), 0);
        h.insert("depth", "infinity".parse().unwrap());
        assert_eq!(depth(&h), 1);
    }
}
