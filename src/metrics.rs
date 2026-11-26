//! What this server is asked to do, and what it costs to answer.
//!
//! Every instrument here exists because a specific question could not be
//! answered from the outside. They are not a generic RED set.
//!
//! - `caldav.report.objects.considered` against
//!   `caldav.report.objects.returned` is the one that matters most. A
//!   `calendar-query` with a time-range uses the extent recorded on each row
//!   to skip objects without parsing them, and the entire value of that
//!   pre-filter is the gap between the two numbers. Nothing in the server
//!   showed that gap: a query that opened every object in the collection and
//!   a query that opened four looked identical from the log, from the status
//!   code and from the response. Both are recorded as histograms rather than
//!   plain counters so that one pathological request is visible as itself
//!   rather than averaged into an afternoon.
//!
//! - `caldav.precondition.failed` counts 412s on their own. A 412 is a
//!   lost update that did not happen -- the good outcome -- so it is not an
//!   error and does not belong in an error rate. But a *rise* in it means two
//!   clients are writing the same objects and each is undoing the other, and
//!   that is invisible if 412 is filed under "4xx" next to the 404s that a
//!   sync report produces by design.
//!
//! - `caldav.auth.verify.duration` is argon2 and nothing else. The default
//!   Argon2id parameters cost roughly 16ms, every request carries Basic
//!   credentials, and CalDAV clients do not hold sessions -- so that 16ms is
//!   a floor under every PROPFIND and every REPORT this server will ever
//!   answer. Folded into the handler's own duration it reads as the handler
//!   being slow. Measured separately it reads as what it is: a constant, and
//!   a deliberate one.
//!
//! - `caldav.db.query.duration` is per query name, because "the database is
//!   slow" and "`all_objects` is slow" are different problems.
//!
//! Instruments are built once behind a `OnceLock` over `global::meter`.
//! When no meter provider has been installed -- which is what happens with no
//! `OTEL_EXPORTER_OTLP_ENDPOINT` -- `global::meter` hands back a no-op meter
//! and every call below becomes a cheap nothing. There is no feature flag and
//! no branch at the call sites.
//!
//! Querying note, inherited from the other service in this cluster:
//! OpenTelemetry maps the resource's `service.name` onto Prometheus's `job`
//! label. Filter a dashboard with `job="caldav-rs"`, not `service_name=`.

use opentelemetry::metrics::{Counter, Histogram};
use opentelemetry::{global, KeyValue};
use std::sync::OnceLock;
use std::time::Instant;

pub struct Instruments {
    requests: Counter<u64>,
    request_duration: Histogram<f64>,
    report_considered: Histogram<u64>,
    report_returned: Histogram<u64>,
    precondition_failed: Counter<u64>,
    precondition_race: Counter<u64>,
    auth_verify_duration: Histogram<f64>,
    db_duration: Histogram<f64>,
}

static INSTRUMENTS: OnceLock<Instruments> = OnceLock::new();

/// Explicit, and in seconds.
///
/// The OTel default boundaries are `[0, 5, 10, 25, 50, 75, 100, 250, 500,
/// ...]` and are meant for milliseconds. Recording seconds against them drops
/// every real observation into the single `(0, 5]` bucket, and
/// `histogram_quantile` then interpolates to a constant 2.5 for any input
/// whatsoever. That exact mistake produced a quarter's worth of load-test
/// conclusions on notion-caldav-saas before anyone noticed the number never
/// changed.
const SECONDS: &[f64] = &[
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Object counts, not seconds. Reaches 100k because the question is whether a
/// report walked a whole collection, and a ceiling below that would make
/// every bad case look the same as every other bad case.
const OBJECTS: &[f64] = &[
    0.0, 1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0,
    50000.0, 100000.0,
];

fn instruments() -> &'static Instruments {
    INSTRUMENTS.get_or_init(|| {
        let meter = global::meter("caldav-rs");
        Instruments {
            requests: meter
                .u64_counter("caldav.requests")
                .with_description("DAV requests served, by method, resource kind and status class")
                .build(),
            request_duration: meter
                .f64_histogram("caldav.request.duration")
                .with_unit("s")
                .with_description("Time to answer a DAV request, authentication included")
                .with_boundaries(SECONDS.to_vec())
                .build(),
            report_considered: meter
                .u64_histogram("caldav.report.objects.considered")
                .with_description(
                    "Objects a REPORT loaded from the store in order to answer. The gap between \
                     this and objects.returned is what the extent pre-filter is worth.",
                )
                .with_boundaries(OBJECTS.to_vec())
                .build(),
            report_returned: meter
                .u64_histogram("caldav.report.objects.returned")
                .with_description("Objects a REPORT actually put in its multistatus")
                .with_boundaries(OBJECTS.to_vec())
                .build(),
            precondition_failed: meter
                .u64_counter("caldav.precondition.failed")
                .with_description(
                    "412 responses, by method. A lost update that was prevented -- not an error, \
                     but a rise means clients are overwriting each other.",
                )
                .build(),
            precondition_race: meter
                .u64_counter("caldav.precondition.race")
                .with_description(
                    "If-Match writes refused because the row's ETag, read under the write \
                     transaction's own lock, was not the one the client held. One increment is \
                     one lost update that check-then-act would have allowed.",
                )
                .build(),
            auth_verify_duration: meter
                .f64_histogram("caldav.auth.verify.duration")
                .with_unit("s")
                .with_description(
                    "Argon2id password verification only, excluding the principal lookup. A \
                     known ~16ms floor on every authenticated request.",
                )
                .with_boundaries(SECONDS.to_vec())
                .build(),
            db_duration: meter
                .f64_histogram("caldav.db.query.duration")
                .with_unit("s")
                .with_description("Time spent in one store query, by query name")
                .with_boundaries(SECONDS.to_vec())
                .build(),
        }
    })
}

/// Collapse a status code to its class, so that every distinct code does not
/// become its own time series. 412 is kept whole because it has its own
/// counter and reading the two together should not need a translation.
pub fn status_class(status: u16) -> &'static str {
    match status {
        200..=299 => "2xx",
        300..=399 => "3xx",
        401 => "401",
        403 => "403",
        404 => "404",
        412 => "412",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

/// One finished DAV request.
///
/// `method` is the verb as dispatched and `resource` the kind of thing the
/// path named -- both come from fixed sets, so the series count is bounded no
/// matter what a client puts in a URL. Nothing from the path itself is
/// recorded: a calendar URI contains a username, and a username is personal
/// data that has no business being a metric label.
pub fn request(method: &'static str, resource: &'static str, status: u16, seconds: f64) {
    let labels = [
        KeyValue::new("method", method),
        KeyValue::new("resource", resource),
        KeyValue::new("status", status_class(status)),
    ];
    instruments().requests.add(1, &labels);
    instruments().request_duration.record(seconds, &labels);
    if status == 412 {
        instruments()
            .precondition_failed
            .add(1, &[KeyValue::new("method", method)]);
    }
}

/// One If-Match write that lost a race it did not know it was in.
///
/// Deliberately narrower than `caldav.precondition.failed`, which counts all
/// three ways a PUT reaches 412: the object is gone, `If-None-Match: *` found
/// something already there, or the tag moved. Only the last is two writers
/// over one row, and only the last is a lost update that check-then-act would
/// have waved through -- so folding them together would hide the one that
/// matters inside two that are ordinary client staleness.
///
/// Recorded from inside `put_object_if_match`, after the `SELECT … FOR
/// UPDATE` and before the commit, which is the point of it: the comparison
/// this counts is only *possible* once the read and the write are one
/// transaction. Under the old check-then-act code there is no locked ETag to
/// compare against and nothing to call this from, so a change that loses the
/// fix makes the series vanish rather than report a healthy zero. A panel
/// cannot tell "no contention" from "no instrument" if the instrument can
/// outlive what it measures; this one cannot.
///
/// Unlabelled. The store does not know the HTTP verb, and inventing one here
/// to match the sibling counter's `method` would be a label the call site
/// cannot honestly fill in -- `put_object_if_match` is reached from PUT and
/// from nothing else.
pub fn precondition_race() {
    instruments().precondition_race.add(1, &[]);
}

/// What one REPORT cost, in objects.
///
/// `considered` is how many objects were pulled out of the store; `returned`
/// is how many survived to the multistatus. For `calendar-multiget` the two
/// are nearly equal by construction and that is the point of recording it
/// anyway: it is the control that says the gap on `calendar-query` is the
/// filter working rather than an artefact of the measurement.
pub fn report(kind: &'static str, considered: u64, returned: u64) {
    let labels = [KeyValue::new("report", kind)];
    instruments().report_considered.record(considered, &labels);
    instruments().report_returned.record(returned, &labels);
}

/// Argon2 verification, on its own. `matched` rather than the username: who
/// failed to log in is a log question, and a username in a label is both
/// personal data and unbounded cardinality.
pub fn auth_verify(seconds: f64, matched: bool) {
    instruments().auth_verify_duration.record(
        seconds,
        &[KeyValue::new(
            "result",
            if matched { "ok" } else { "mismatch" },
        )],
    );
}

/// Times one store query and records it under a fixed name.
///
/// A guard rather than a wrapper function, so that a query body keeps using
/// `?` exactly as it did and the diff at each call site is one line. `Drop`
/// runs on the error path too, which is deliberate: a query that fails slowly
/// is the interesting kind.
pub struct DbTimer {
    query: &'static str,
    started: Instant,
}

impl DbTimer {
    pub fn new(query: &'static str) -> Self {
        Self {
            query,
            started: Instant::now(),
        }
    }
}

impl Drop for DbTimer {
    fn drop(&mut self) {
        instruments().db_duration.record(
            self.started.elapsed().as_secs_f64(),
            &[KeyValue::new("query", self.query)],
        );
    }
}
