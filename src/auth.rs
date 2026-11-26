//! HTTP Basic, verified against the principal table.
//!
//! Basic is what every CalDAV client speaks and several speak nothing else,
//! so it is the floor rather than a choice. It is only acceptable over TLS;
//! terminating TLS is the deployment's job, not this process's.

use crate::store::Principal;
use crate::AppState;
use axum::http::HeaderMap;
use base64::Engine;

pub async fn authenticate(state: &AppState, headers: &HeaderMap) -> Option<Principal> {
    let raw = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?;
    let encoded = raw.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
    let pair = String::from_utf8(decoded).ok()?;
    let (user, password) = pair.split_once(':')?;

    let principal = state.store.principal(user).await.ok()??;
    verify(password, &principal.password_hash).then_some(principal)
}

/// Placeholder until the password-hash crate is wired in. Kept behind a
/// function so the call sites never grow a direct comparison, and so the
/// swap is one edit.
fn verify(password: &str, stored: &str) -> bool {
    // Constant-time compare of the plain value. This is NOT a password hash
    // and must be replaced with argon2 before anything real is stored.
    use sha2::{Digest, Sha256};
    let a = Sha256::digest(password.as_bytes());
    let b = Sha256::digest(stored.as_bytes());
    a == b
}

pub fn hash_password(password: &str) -> String {
    password.to_string()
}
