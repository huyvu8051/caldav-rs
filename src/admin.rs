//! Provisioning, on a listener of its own.
//!
//! CalDAV has no notion of signing up: a client can create calendars
//! (MKCALENDAR) and objects (PUT) once it can authenticate, but nothing in
//! RFC 4791 creates the account that authenticates. That one gap is all this
//! exists for. Calendar creation is deliberately *not* here -- the portal
//! does it the same way any other client would, by speaking the protocol.
//!
//! Two things keep it off the internet, and both are needed:
//!
//! 1. **A separate port.** The Ingress routes `path: /` with `pathType:
//!    Prefix` to the service, so anything mounted on the main router is
//!    reachable from caldav.opendiy.vn. A token on a public endpoint is one
//!    mistake away from being the only thing between a leak and a stranger
//!    minting principals; a port the Ingress does not know about is not
//!    reachable to begin with.
//! 2. **A bearer token**, compared in constant time, so that something inside
//!    the cluster cannot provision just by finding the port.
//!
//! With no `ADMIN_TOKEN` set the listener is never started at all. A server
//! with no token configured should have no admin surface, rather than an
//! admin surface whose password is the empty string.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::AppState;

#[derive(Clone)]
pub struct AdminState {
    pub app: AppState,
    pub token: String,
}

#[derive(Deserialize)]
pub struct CreatePrincipal {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct SetPassword {
    pub password: String,
}

pub fn router(state: AdminState) -> Router {
    Router::new()
        .route("/healthz", axum::routing::get(|| async { "ok" }))
        .route("/admin/principals", post(create_principal))
        .route(
            "/admin/principals/{username}/password",
            post(set_password).get(get_password),
        )
        .with_state(state)
}

/// Read a principal's password back.
///
/// This endpoint is the reason the password is stored as itself. The portal
/// shows the credential again on `/me` and no longer keeps its own copy, so
/// it has to be able to ask for it; with a hash here there would be nothing
/// to answer with. See `migrations/0002`.
///
/// It lives on the provisioning listener, which the Ingress does not route.
/// That separation carries more weight now than it did: 8099 is served at
/// `path: /` with `pathType: Prefix`, so anything on the main router is
/// reachable from the internet, and a bearer token would be the only thing
/// between a leaked secret and a stranger reading every password on the
/// server. 8100 is not in that path at all, and the listener does not start
/// without `ADMIN_TOKEN`.
///
/// Nothing here is logged on the success path. An endpoint whose whole
/// purpose is handing out credentials is the easiest place in a system to
/// start writing them to stdout without noticing.
async fn get_password(
    State(state): State<AdminState>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> Result<Json<SetPassword>, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    match state.app.store.principal(&username).await {
        Ok(Some(p)) => Ok(Json(SetPassword {
            password: p.password,
        })),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            tracing::error!(error = %e, "reading a principal failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Constant-time, because a byte-by-byte comparison that returns early leaks
/// the length of the matching prefix to anyone who can time it.
fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    use subtle::ConstantTimeEq;
    let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(presented) = value.strip_prefix("Bearer ") else {
        return false;
    };
    // Lengths differing is already observable from the response, so comparing
    // them up front leaks nothing that is not public.
    presented.len() == expected.len() && presented.as_bytes().ct_eq(expected.as_bytes()).into()
}

/// 201 with the id when the principal was created, 409 when the username was
/// already taken.
///
/// The conflict is reported rather than swallowed on purpose: the obvious
/// alternative -- upsert -- returns success without having changed the
/// password, and the caller then shows someone a password that cannot log in.
async fn create_principal(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<CreatePrincipal>,
) -> Result<(StatusCode, Json<serde_json::Value>), StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if body.username.is_empty() || body.password.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    // A username becomes a path segment in /calendars/<user>/, so one
    // containing a slash would name a resource somewhere else entirely.
    if body.username.contains('/') || body.username.contains('%') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let display = body.display_name.as_deref().unwrap_or(&body.username);
    match state
        .app
        .store
        .insert_principal(&body.username, display, &body.password)
        .await
    {
        Ok(Some(id)) => Ok((
            StatusCode::CREATED,
            Json(serde_json::json!({ "id": id, "username": body.username })),
        )),
        Ok(None) => Err(StatusCode::CONFLICT),
        Err(e) => {
            tracing::error!(error = %e, "create_principal failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// 204 when rotated, 404 when there is no such principal.
async fn set_password(
    State(state): State<AdminState>,
    Path(username): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SetPassword>,
) -> Result<StatusCode, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if body.password.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    match state
        .app
        .store
        .set_password(&username, &body.password)
        .await
    {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            tracing::error!(error = %e, "set_password failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
