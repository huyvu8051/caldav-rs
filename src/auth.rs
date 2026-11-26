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
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let encoded = raw.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let pair = String::from_utf8(decoded).ok()?;
    let (user, password) = pair.split_once(':')?;

    let principal = state.store.principal(user).await.ok()??;
    // Timed here rather than inside `verify`, because the principal lookup
    // above is deliberately outside the measurement. This instrument exists
    // to say what argon2 alone costs on every single request; a database
    // round trip folded into it would answer a different question and hide
    // the constant that makes the floor a floor.
    let started = std::time::Instant::now();
    let matched = verify(password, &principal.password_hash);
    crate::metrics::auth_verify(started.elapsed().as_secs_f64(), matched);
    matched.then_some(principal)
}

/// Argon2id against a PHC string. The work factor lives in the stored hash,
/// so raising it later applies to new passwords without a migration and old
/// ones keep verifying.
fn verify(password: &str, stored: &str) -> bool {
    use argon2::Argon2;
    use password_hash::{PasswordHash, PasswordVerifier};
    let Ok(parsed) = PasswordHash::new(stored) else {
        // Not a PHC string: a row written before hashing existed, or
        // corrupted. Refused rather than compared -- falling back to a plain
        // comparison is how a "temporary" plaintext path becomes permanent.
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

pub fn hash_password(password: &str) -> String {
    use argon2::Argon2;
    use password_hash::{PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut rand_core::OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .expect("argon2 hashing cannot fail for a valid salt")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_verifies_against_its_own_hash_and_nothing_else() {
        let hash = hash_password("hunter2");
        assert!(verify("hunter2", &hash));
        assert!(!verify("hunter3", &hash));
        // Two hashes of the same password differ: the salt is doing its job.
        assert_ne!(hash, hash_password("hunter2"));
    }

    #[test]
    fn a_plaintext_row_is_refused_rather_than_compared() {
        // The alternative is a fallback that quietly accepts plaintext
        // forever.
        assert!(!verify("hunter2", "hunter2"));
    }
}
