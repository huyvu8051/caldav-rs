pub mod admin;
pub mod auth;
pub mod dav;
pub mod etag;
pub mod freebusy;
pub mod ical;
pub mod metrics;
pub mod store;
pub mod telemetry;
pub mod timezone;
pub mod wire;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use dav::handlers::Transfer;
use store::pg::Store;
use tower_http::cors::{Any, CorsLayer};

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
}

/// Readiness: can this pod serve a request right now?
///
/// `SELECT 1` through the pool rather than a ping of the socket, because what
/// matters is whether a connection can be *acquired* -- an exhausted pool and
/// an unreachable server are the same answer to a client.
async fn readyz(axum::extract::State(state): axum::extract::State<AppState>) -> impl IntoResponse {
    match state.store.ping().await {
        Ok(()) => (StatusCode::OK, "ok"),
        Err(e) => {
            tracing::warn!(error = %e, "readiness probe failed");
            (StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
        }
    }
}

pub fn router(state: AppState) -> Router {
    let router = Router::new()
        // Unauthenticated, so a kubelet probe can use it. Every real route
        // answers 401 without credentials, and a kubelet treats 401 as a
        // failure -- a readiness probe on `/` would leave a perfectly healthy
        // pod permanently unready.
        .route("/healthz", any(|| async { "ok" }))
        // Liveness and readiness are different questions, and one endpoint
        // cannot answer both. /healthz says the process is up, which is what
        // a liveness probe needs -- making it touch the database would have
        // the kubelet kill a perfectly good pod every time Postgres hiccups,
        // turning a brief outage into a restart loop that outlasts it.
        //
        // /readyz says the pod can actually serve, which means the pool can
        // hand out a connection. Without it a pod that loses Postgres after
        // startup stays Ready and keeps taking traffic it can only answer
        // with 500s.
        .route("/readyz", any(readyz))
        .route("/.well-known/caldav", any(dav::handlers::well_known))
        .route("/.well-known/carddav", any(dav::handlers::well_known))
        // axum's MethodFilter has no variants for PROPFIND or REPORT, so one
        // `any` route takes everything and dispatches on the verb. That also
        // keeps the URL space open -- in DAV the path names a resource, and
        // which methods it accepts follows from what that resource is, not
        // from a route table written in advance.
        .fallback(any(dispatch))
        .layer(dav_cors())
        // Outside the CORS layer, so it also sees the preflight responses
        // CorsLayer generates on its own. It intercepts *every* OPTIONS, not
        // only preflights, which means the handler below never runs for them
        // -- and a server that answers OPTIONS without `DAV:` is one a client
        // never tries CalDAV against. Real servers send it on every response
        // anyway, so that is what this does.
        .layer(axum::middleware::from_fn(stamp_dav_headers))
        .with_state(state);

    // Outermost, so it sees the request exactly as it arrived and the
    // response exactly as it leaves -- including the CORS and DAV headers
    // added above, which are usually what an interop bug turns out to be
    // about.
    //
    // Attached only when CALDAV_WIRE_LOG is set, rather than attached always
    // and quiet: it buffers both bodies in order to log them, and a disabled
    // feature that still copies every request into memory is not disabled.
    if wire::enabled() {
        tracing::warn!(
            "CALDAV_WIRE_LOG is on: every request and response body is going \
             to the log, including calendar contents"
        );
        return router.layer(axum::middleware::from_fn(wire::log_exchange));
    }
    router
}

/// Origins allowed to read this server's resource timing in detail.
///
/// Without this header a browser hands a cross-origin page only the total
/// duration and zeroes everything else -- dns, tcp, tls, the wait for the
/// first byte, and every size. That is a privacy default, not a bug, and it
/// is why webcaldav's replay viewer shows one flat bar per request instead
/// of a waterfall.
///
/// Named origins rather than `*`: the point is to let our own frontend
/// measure us, and `*` would let any page that can reach this host time it.
/// A CalDAV server authenticates with Basic rather than cookies, so a
/// cross-site timing probe has little to learn here -- but "little" is not
/// a reason to hand it out.
///
/// If a new frontend needs the breakdown, add it here; the symptom of
/// forgetting is a waterfall that is silently all zeroes.
const TIMING_ALLOW_ORIGIN: &str = "https://webcaldav.opendiy.vn";

async fn stamp_dav_headers(req: Request<Body>, next: axum::middleware::Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.entry("dav")
        .or_insert_with(|| dav::handlers::DAV_HEADER.parse().unwrap());
    h.entry(axum::http::header::ALLOW)
        .or_insert_with(|| dav::handlers::ALLOW.parse().unwrap());
    h.entry("timing-allow-origin")
        .or_insert_with(|| TIMING_ALLOW_ORIGIN.parse().unwrap());
    res
}

#[cfg(test)]
mod timing_header {
    /// The header is a one-line stamp whose absence is invisible: the viewer
    /// just shows a flat bar and nobody wonders why. Pin the origin list so
    /// removing it is a decision rather than a deletion.
    #[test]
    fn the_frontend_is_allowed_to_read_our_timing() {
        assert_eq!(super::TIMING_ALLOW_ORIGIN, "https://webcaldav.opendiy.vn");
        assert!(
            !super::TIMING_ALLOW_ORIGIN.contains('*'),
            "a wildcard would let any page on the internet time this server"
        );
    }
}

/// The verb, as one of a fixed set.
///
/// Returned as `&'static str` on purpose: this becomes a metric label and a
/// span attribute, and a client can send any token it likes as a method. The
/// `other` arm is what keeps a fuzzer from inventing time series.
fn method_label(method: &str) -> &'static str {
    match method {
        "OPTIONS" => "OPTIONS",
        "PROPFIND" => "PROPFIND",
        "REPORT" => "REPORT",
        "GET" => "GET",
        "HEAD" => "HEAD",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "COPY" => "COPY",
        "MOVE" => "MOVE",
        "PROPPATCH" => "PROPPATCH",
        "MKCALENDAR" => "MKCALENDAR",
        "MKCOL" => "MKCOL",
        _ => "other",
    }
}

/// What the path named, as a label.
///
/// The *kind*, never the path: `/calendars/alice/work/` identifies a person,
/// and the shape of the URL space is the only part of it that answers an
/// operational question.
fn resource_label(path: &str) -> &'static str {
    use dav::resource::Resource;
    match Resource::parse(path) {
        Some(Resource::Root) => "root",
        Some(Resource::PrincipalSet) => "principal_set",
        Some(Resource::Principal { .. }) => "principal",
        Some(Resource::CalendarHome { .. }) => "calendar_home",
        Some(Resource::Calendar { .. }) => "calendar",
        Some(Resource::Object { .. }) => "object",
        None => "unknown",
    }
}

/// One span and one measurement per request, around the verb dispatch.
///
/// Here rather than in a `tower` layer because this is the point where the
/// DAV method is already known and the response is already final. A layer
/// outside `stamp_dav_headers` would see the same two things, but it would
/// also see `/healthz` and `/readyz` -- a kubelet polling every five seconds
/// would then be most of the traces in Tempo, which is how a trace backend
/// stops being worth reading.
///
/// `dav.report` and the two object counts start `Empty` and are filled in by
/// the REPORT handler, which is the only place that knows them.
async fn dispatch(state: State<AppState>, req: Request<Body>) -> Response {
    use tracing::Instrument;

    let method = method_label(req.method().as_str());
    let resource = resource_label(req.uri().path());
    let span = tracing::info_span!(
        "dav.request",
        "http.request.method" = method,
        "dav.method" = method,
        "dav.resource_kind" = resource,
        "dav.report" = tracing::field::Empty,
        "dav.objects_considered" = tracing::field::Empty,
        "dav.objects_returned" = tracing::field::Empty,
        "http.response.status_code" = tracing::field::Empty,
        // Set only on 5xx, below. `otel.status_code` is what
        // tracing-opentelemetry maps onto the span's own status, and marking
        // a 404 or a 412 as an error would make the error rate in Tempo
        // meaningless -- a sync report produces 404s by design and a 412 is
        // a prevented lost update.
        "otel.status_code" = tracing::field::Empty,
    );

    let started = std::time::Instant::now();
    let response = async {
        let out = match req.method().as_str() {
            "OPTIONS" => dav::handlers::options().await,
            "PROPFIND" => settle(dav::handlers::propfind(state, req).await),
            "REPORT" => settle(dav::handlers::report(state, req).await),
            "GET" | "HEAD" => settle(dav::handlers::get(state, req).await),
            "PUT" => settle(dav::handlers::put(state, req).await),
            "DELETE" => settle(dav::handlers::delete(state, req).await),
            "COPY" => settle(dav::handlers::copy_move(state, req, Transfer::Copy).await),
            "MOVE" => settle(dav::handlers::copy_move(state, req, Transfer::Move).await),
            "PROPPATCH" => settle(dav::handlers::proppatch(state, req).await),
            "MKCALENDAR" | "MKCOL" => settle(dav::handlers::mkcalendar(state, req).await),
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        };
        let status = out.status().as_u16();
        let span = tracing::Span::current();
        // `as i64`, and specifically not `as u16` or `as u64`. `tracing` has
        // no `Value` impl for u16, and tracing-opentelemetry 0.34 implements
        // `record_i64` but *not* `record_u64` -- so both fall through to
        // `record_debug` and land in the OTLP payload as the string "207".
        // Verified against a collector: with `as u64` this arrived as
        // `Str(207)`, which cannot be compared with `>=` in Tempo, and
        // comparing a status code is most of what one wants to do with it.
        span.record("http.response.status_code", status as i64);
        if status >= 500 {
            span.record("otel.status_code", "ERROR");
        }
        out
    }
    .instrument(span)
    .await;

    metrics::request(
        method,
        resource,
        response.status().as_u16(),
        started.elapsed().as_secs_f64(),
    );
    response
}

/// Handlers return `Result<Response, Response>` so they can bail with `?`.
/// Both arms are already finished responses.
fn settle(r: Result<Response, Response>) -> Response {
    match r {
        Ok(v) | Err(v) => v,
    }
}

/// CORS a browser CalDAV client can actually use.
///
/// Four things must all be right, each failing at the preflight -- before
/// the request is sent, so the server logs nothing:
///   * PROPFIND, REPORT in allow-methods, or discovery and sync never run
///   * `Depth`, `If-Match` in allow-headers, or Depth:1 and conditional
///     writes are refused
///   * `Destination` in allow-headers, or every COPY/MOVE is blocked and the
///     methods look unimplemented
///   * `ETag` in expose-headers, or the client cannot read the version it
///     needs for its next conditional write
///
/// Both servers surveyed get this wrong: rustical ships no CORS; Stalwart
/// answers every preflight with a fixed list omitting PROPFIND (measured).
fn dav_cors() -> CorsLayer {
    use axum::http::{HeaderName, Method};
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
            Method::from_bytes(b"COPY").unwrap(),
            Method::from_bytes(b"MOVE").unwrap(),
            Method::from_bytes(b"PROPFIND").unwrap(),
            Method::from_bytes(b"PROPPATCH").unwrap(),
            Method::from_bytes(b"REPORT").unwrap(),
            Method::from_bytes(b"MKCALENDAR").unwrap(),
        ])
        .allow_headers([
            HeaderName::from_static("authorization"),
            HeaderName::from_static("content-type"),
            HeaderName::from_static("depth"),
            HeaderName::from_static("destination"),
            HeaderName::from_static("overwrite"),
            HeaderName::from_static("if-match"),
            HeaderName::from_static("if-none-match"),
        ])
        .expose_headers([
            HeaderName::from_static("etag"),
            HeaderName::from_static("dav"),
        ])
}
