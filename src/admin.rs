//! Provisioning, on a listener of its own.
//!
//! RFC 4791 has no sign-up: a client can MKCALENDAR and PUT once it can
//! authenticate, but nothing creates the account that authenticates. That
//! gap is all this is for. Calendar creation stays out -- the portal speaks
//! the protocol like any client.
//!
//! Off the internet by two means, both needed:
//! 1. Separate port. The Ingress routes `path: /` `pathType: Prefix`, so
//!    anything on the main router is reachable from caldav.opendiy.vn; a
//!    port it does not know is not reachable at all.
//! 2. Bearer token, constant-time compared, so finding the port in-cluster
//!    is not enough.
//!
//! No `ADMIN_TOKEN` -> listener never starts. No admin surface beats an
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
        .route(
            "/admin/principals/{username}/usage",
            axum::routing::get(usage),
        )
        .with_state(state)
}

#[derive(Serialize)]
pub struct Usage {
    pub calendars: i64,
    pub objects: i64,
}

/// Usage, for the portal's plan limits.
///
/// Counted here because this is where the events are: the portal maps Notion
/// databases to calendars and notion-bridge moves rows, but neither holds the
/// objects, so a count kept there is a second tally that drifts.
async fn usage(
    State(state): State<AdminState>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Usage>, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    match state.app.store.usage(&username).await {
        Ok(Some((calendars, objects))) => Ok(Json(Usage { calendars, objects })),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            tracing::error!(error = %e, "reading usage failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Read a principal's password back.
///
/// Why the password is stored as itself: `/me` shows it again and the portal
/// keeps no copy, so something has to answer. See `migrations/0002`.
///
/// Nothing logged on success -- an endpoint that hands out credentials is the
/// easiest place to start writing them to stdout by accident.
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
