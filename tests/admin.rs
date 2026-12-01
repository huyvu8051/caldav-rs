//! Provisioning endpoint.
//!
//! The cases worth writing down are the ones where a plausible
//! implementation is quietly wrong: a second create that looks like it
//! succeeded, a rotation that rotated nothing, and an admin route that turns
//! out to be reachable from the public listener.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{app, ADMIN_TOKEN, AUTH};
use tower::ServiceExt;

async fn post(
    router: &axum::Router,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut b = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json");
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    let res = b.body(Body::from(body.to_string())).unwrap();
    let res = router.clone().oneshot(res).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn a_created_principal_can_log_in() {
    let db = app().await;
    let (status, _) = post(
        &db.admin,
        "/admin/principals",
        Some(ADMIN_TOKEN),
        r#"{"username":"bob","password":"s3cret-bob"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // The point of the endpoint is not that a row appeared; it is that the
    // password works against the *public* listener, which is the only thing
    // a phone ever talks to.
    let basic = format!("Basic {}", base64_encode("bob:s3cret-bob"));
    let req = Request::builder()
        .method("PROPFIND")
        .uri("/calendars/bob/")
        .header("authorization", &basic)
        .header("depth", "0")
        .body(Body::empty())
        .unwrap();
    let res = db.router.clone().oneshot(req).await.unwrap();
    assert_ne!(
        res.status(),
        StatusCode::UNAUTHORIZED,
        "a principal the admin endpoint created must authenticate"
    );
}

#[tokio::test]
async fn creating_a_taken_username_is_a_conflict_not_a_silent_no_op() {
    let db = app().await;
    // `alice` is seeded by the harness with the password `hunter2`.
    let (status, _) = post(
        &db.admin,
        "/admin/principals",
        Some(ADMIN_TOKEN),
        r#"{"username":"alice","password":"a-different-password"}"#,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an upsert here would answer 201 without changing the password, and \
         the caller would show someone a password that cannot log in"
    );

    // And the original password must still be the one that works.
    let req = Request::builder()
        .method("PROPFIND")
        .uri("/calendars/alice/")
        .header("authorization", AUTH)
        .header("depth", "0")
        .body(Body::empty())
        .unwrap();
    let res = db.router.clone().oneshot(req).await.unwrap();
    assert_ne!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn rotating_replaces_the_password_and_the_old_one_stops_working() {
    let db = app().await;
    let (status, _) = post(
        &db.admin,
        "/admin/principals/alice/password",
        Some(ADMIN_TOKEN),
        r#"{"password":"rotated-pw"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let old = Request::builder()
        .method("PROPFIND")
        .uri("/calendars/alice/")
        .header("authorization", AUTH)
        .header("depth", "0")
        .body(Body::empty())
        .unwrap();
    let res = db.router.clone().oneshot(old).await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::UNAUTHORIZED,
        "the previous password must stop working, or a rotation protects nothing"
    );

    let new = Request::builder()
        .method("PROPFIND")
        .uri("/calendars/alice/")
        .header(
            "authorization",
            format!("Basic {}", base64_encode("alice:rotated-pw")),
        )
        .header("depth", "0")
        .body(Body::empty())
        .unwrap();
    let res = db.router.clone().oneshot(new).await.unwrap();
    assert_ne!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn rotating_a_principal_that_does_not_exist_is_404_not_204() {
    let db = app().await;
    let (status, _) = post(
        &db.admin,
        "/admin/principals/nobody/password",
        Some(ADMIN_TOKEN),
        r#"{"password":"whatever"}"#,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "204 here would tell the caller it rotated a password it did not"
    );
}

#[tokio::test]
async fn provisioning_refuses_a_missing_or_wrong_token() {
    let db = app().await;
    for token in [None, Some("wrong"), Some("test-admin-toke")] {
        let (status, _) = post(
            &db.admin,
            "/admin/principals",
            token,
            r#"{"username":"mallory","password":"pw"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "token {token:?}");
    }
}

#[tokio::test]
async fn the_public_listener_does_not_serve_the_admin_routes() {
    // The whole reason provisioning is on its own port: the Ingress routes
    // `path: /` with `pathType: Prefix`, so anything the public router
    // answers is answerable from caldav.opendiy.vn.
    let db = app().await;
    let (status, _) = post(
        &db.router,
        "/admin/principals",
        Some(ADMIN_TOKEN),
        r#"{"username":"mallory","password":"pw"}"#,
    )
    .await;
    assert_ne!(
        status,
        StatusCode::CREATED,
        "the public router created a principal"
    );
}

#[tokio::test]
async fn a_username_cannot_smuggle_a_path_segment() {
    let db = app().await;
    for name in ["a/b", "a%2Fb"] {
        let (status, _) = post(
            &db.admin,
            "/admin/principals",
            Some(ADMIN_TOKEN),
            &format!(r#"{{"username":"{name}","password":"pw"}}"#),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a username becomes a path segment in /calendars/<user>/; {name:?} names something else"
        );
    }
}

fn base64_encode(s: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(s)
}

/// The migration that cleans up after 0002.
///
/// 0002 renamed `password_hash` to `password`; a principal created before
/// that kept its argon2 digest under the new name, where a plaintext
/// comparison can never match it -- and the portal, which displays the
/// password, printed the digest as the string to type. 0003 replaces those.
mod carried_over_hashes {
    use super::common::app;

    const DIGEST: &str = "$argon2id$v=19$m=19456,t=2,p=1$\
                          pE93DSsTV6Xf2uKCNYzPvw$JQgQFQNbQd5TyvtSVmfkpPzIBV5ggXDmo0Ezm8s+TxM";

    #[tokio::test]
    async fn a_digest_left_by_0002_is_replaced() {
        let db = app().await;
        db.store.set_password("alice", DIGEST).await.unwrap();
        db.store.migrate().await.unwrap();

        let got = db.store.principal("alice").await.unwrap().unwrap().password;
        assert!(!got.starts_with("$argon2"), "still a digest: {got}");
        assert_eq!(got.len(), 32, "expected a uuid with the dashes out: {got}");
        assert!(got.chars().all(|c| c.is_ascii_hexdigit()), "{got}");
    }

    #[tokio::test]
    async fn replaying_it_does_not_rotate_again() {
        // The one that matters in production: migrate() runs every file on
        // every startup, so an UPDATE without the `$argon2%` guard would hand
        // out a new password on each boot -- breaking the account it just
        // fixed, on a schedule set by how often the pod restarts.
        let db = app().await;
        db.store.set_password("alice", DIGEST).await.unwrap();
        db.store.migrate().await.unwrap();
        let first = db.store.principal("alice").await.unwrap().unwrap().password;

        for _ in 0..3 {
            db.store.migrate().await.unwrap();
        }
        let after = db.store.principal("alice").await.unwrap().unwrap().password;
        assert_eq!(first, after, "a replay rotated the password again");
    }

    #[tokio::test]
    async fn a_password_that_merely_starts_with_a_dollar_is_left_alone() {
        // Nothing stops someone choosing `$ecret`. Clobbering a working
        // credential to tidy up a pattern is worse than the bug being fixed,
        // which is why the guard names argon2 instead of matching PHC shape.
        let db = app().await;
        for pw in ["$ecret", "$2b$12$notargon", "$argon", "hunter2"] {
            db.store.set_password("alice", pw).await.unwrap();
            db.store.migrate().await.unwrap();
            let got = db.store.principal("alice").await.unwrap().unwrap().password;
            assert_eq!(got, pw, "0003 ate a password it should not have");
        }
    }

    #[tokio::test]
    async fn two_carried_over_principals_do_not_get_the_same_password() {
        // gen_random_uuid() is evaluated per row; a scalar subquery or a
        // constant would give every affected account one shared password.
        let db = app().await;
        db.store
            .create_principal("bob", "Bob", DIGEST)
            .await
            .unwrap();
        db.store.set_password("alice", DIGEST).await.unwrap();
        db.store.migrate().await.unwrap();

        let a = db.store.principal("alice").await.unwrap().unwrap().password;
        let b = db.store.principal("bob").await.unwrap().unwrap().password;
        assert_ne!(a, b, "both principals got the same new password");
        assert!(!a.starts_with("$argon2") && !b.starts_with("$argon2"));
    }
}
