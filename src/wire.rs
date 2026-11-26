//! Logging the whole exchange, when asked.
//!
//! An interop bug between a client and this server is usually one header. The
//! client's own tooling shows a status and nothing else, and a packet capture
//! is an afternoon -- so this writes method, path, status, every header and
//! both bodies to the log.
//!
//! It is **off unless `CALDAV_WIRE_LOG=1`**, and that is not an accident.
//! Turning it on writes the `Authorization` header and the contents of
//! people's calendars to wherever the logs go. The header is redacted here
//! regardless, because a password that reaches a log file has to be treated
//! as disclosed no matter who was meant to read it. The bodies are not
//! redacted: they are the thing being debugged.
//!
//! Bodies are buffered to log them, so the layer is not installed at all when
//! the variable is unset -- a disabled feature that still copies every
//! request into memory is not disabled.

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use http_body_util::BodyExt;
use std::sync::OnceLock;

/// How much of a body to log. A calendar object is a few kilobytes; a REPORT
/// over a full year is not, and a log line nobody can read is the same as no
/// log line.
const MAX_BODY: usize = 16 * 1024;

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("CALDAV_WIRE_LOG").as_deref(),
            Ok("1") | Ok("true") | Ok("yes")
        )
    })
}

pub async fn log_exchange(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let req_headers = render_headers(req.headers());

    let (parts, body) = req.into_parts();
    let bytes = match body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(e) => {
            tracing::debug!(%method, %uri, "wire: request body could not be read: {e}");
            Bytes::new()
        }
    };
    tracing::debug!(
        "wire ->  {method} {uri}\n{req_headers}\n{}",
        render_body(&bytes)
    );
    let req = Request::from_parts(parts, Body::from(bytes));

    let res = next.run(req).await;

    let status = res.status();
    let res_headers = render_headers(res.headers());
    let (parts, body) = res.into_parts();
    let bytes = match body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(e) => {
            tracing::debug!(%method, %uri, "wire: response body could not be read: {e}");
            Bytes::new()
        }
    };
    tracing::debug!(
        "wire <-  {status} for {method} {uri}\n{res_headers}\n{}",
        render_body(&bytes)
    );
    Response::from_parts(parts, Body::from(bytes))
}

fn render_headers(headers: &axum::http::HeaderMap) -> String {
    let mut out = String::new();
    for (name, value) in headers {
        let shown = if name == axum::http::header::AUTHORIZATION
            || name == axum::http::header::COOKIE
            || name == axum::http::header::SET_COOKIE
        {
            // The scheme is worth keeping -- "is it even sending Basic?" is a
            // real question -- but nothing after it is.
            let raw = value.to_str().unwrap_or("");
            let scheme = raw.split_whitespace().next().unwrap_or("");
            format!("{scheme} <redacted>")
        } else {
            value.to_str().unwrap_or("<not utf-8>").to_string()
        };
        out.push_str(&format!("    {name}: {shown}\n"));
    }
    out.pop();
    out
}

fn render_body(bytes: &Bytes) -> String {
    if bytes.is_empty() {
        return "    (no body)".into();
    }
    let shown = &bytes[..bytes.len().min(MAX_BODY)];
    let text = String::from_utf8_lossy(shown);
    let mut out = String::new();
    for line in text.lines() {
        out.push_str("    ");
        out.push_str(line);
        out.push('\n');
    }
    if bytes.len() > MAX_BODY {
        out.push_str(&format!("    … {} more bytes\n", bytes.len() - MAX_BODY));
    }
    out.pop();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{header, HeaderMap, HeaderValue};

    #[test]
    fn credentials_never_reach_the_log() {
        // The whole point of the layer is to dump everything, which is
        // exactly why this one has to be carved out: a password in a log file
        // is disclosed, whoever was meant to read it.
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic YWxpY2U6aHVudGVyMg=="),
        );
        let rendered = render_headers(&h);
        assert!(!rendered.contains("YWxpY2U"), "{rendered}");
        // The scheme stays: "is it even sending Basic?" is a real question
        // when a client will not authenticate.
        assert!(rendered.contains("Basic <redacted>"), "{rendered}");
    }

    #[test]
    fn a_long_body_is_cut_and_says_so() {
        let body = Bytes::from("x".repeat(MAX_BODY + 500));
        let rendered = render_body(&body);
        assert!(rendered.len() < MAX_BODY + 200, "not truncated");
        assert!(rendered.contains("500 more bytes"), "{}", &rendered[..200]);
    }

    #[test]
    fn an_empty_body_says_so_rather_than_printing_nothing() {
        // A blank line after the headers reads as "the body was empty or the
        // logger broke", and those are different.
        assert_eq!(render_body(&Bytes::new()), "    (no body)");
    }
}
