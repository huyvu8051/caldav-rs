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
    // Still measured, though a string comparison is now the whole of it. The
    // instrument used to answer "what does argon2 cost on every request"; it
    // now answers "is anything here slow", and the answer being a flat
    // near-zero is itself the record that verification stopped doing work.
    let started = std::time::Instant::now();
    let matched = verify(password, &principal.password);
    crate::metrics::auth_verify(started.elapsed().as_secs_f64(), matched);
    matched.then_some(principal)
}

/// Compare the presented password with the stored one.
///
/// Passwords are stored as themselves -- see `migrations/0002` for why that
/// was chosen and what it costs. Verification is therefore a comparison, not
/// a derivation.
///
/// Constant-time all the same. The timing of a byte-by-byte comparison leaks
/// how long a shared prefix is, which over enough attempts recovers the
/// password one character at a time, and that attack does not care that the
/// stored form happens to be plaintext.
///
/// A row still holding an argon2 string from before the change simply never
/// matches: `$argon2id$...` is not anybody's password. Those principals fail
/// with 401 until they are provisioned again, which is the loud outcome
/// rather than the silent one.
fn verify(password: &str, stored: &str) -> bool {
    use subtle::ConstantTimeEq;
    // Lengths differing is already observable from the response, so comparing
    // them directly costs nothing that is not already public -- and `ct_eq`
    // requires equal-length slices.
    if password.len() != stored.len() {
        return false;
    }
    password.as_bytes().ct_eq(stored.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_verifies_against_itself_and_nothing_else() {
        assert!(verify("hunter2", "hunter2"));
        assert!(!verify("hunter3", "hunter2"));
        assert!(!verify("", "hunter2"));
        assert!(!verify("hunter2", ""));
    }

    #[test]
    fn a_prefix_is_not_enough() {
        // The case the constant-time comparison exists for: without it the
        // time taken grows with the length of the shared prefix, and that is
        // the signal an attacker walks the password one character at a time.
        assert!(!verify("hunter", "hunter2"));
        assert!(!verify("hunter22", "hunter2"));
    }

    #[test]
    fn a_row_left_holding_an_argon2_string_never_matches() {
        // Rows written before migration 0002. Nobody's password is a PHC
        // string, so these fail closed and the principal is re-provisioned --
        // rather than the old hash being accepted as if it were a password.
        let old = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$aGFzaA";
        assert!(!verify("hunter2", old));
        assert!(!verify("", old));
    }
}
