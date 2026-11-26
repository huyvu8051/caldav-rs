//! COPY and MOVE (RFC 4918 9.8, 9.9).
//!
//! Both methods answer with a bare status and no body, so the status *is* the
//! result -- there is nothing else for a client to read. 201 and 204 differ
//! only in whether something was destroyed to make room, and a server that
//! returns the wrong one tells the client the opposite of what happened.
//!
//! The MOVE tests that matter most are the last few: a move is a deletion and
//! a creation, and what a client must never see is one of them without the
//! other.

mod common;
use common::*;

use axum::body::Body;
use axum::http::StatusCode;
use tower::ServiceExt;

/// Both methods take their arguments in headers and carry no body.
async fn transfer(
    app: &axum::Router,
    method: &str,
    from: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, String) {
    request(app, method, from, headers, Body::empty()).await
}

/// The common case: a bare-path `Destination` and nothing else.
fn to(dest: &str) -> [(&str, &str); 1] {
    [("destination", dest)]
}

async fn get(app: &axum::Router, path: &str) -> (StatusCode, String) {
    request(app, "GET", path, &[], Body::empty()).await
}

/// The `getetag` a PROPFIND reports for one object, so a move can be checked
/// not to have minted a new version.
///
/// An ETag is quoted, and a quote inside XML character data comes back as
/// `&quot;` -- so this has to be unescaped before it can go into an `If-Match`
/// header. Comparing the escaped forms would still have caught a *changed*
/// ETag, but it would have quietly stopped testing that a client can use the
/// one it was given, which is the half that matters.
async fn etag_of(app: &axum::Router, path: &str) -> Option<String> {
    let (_, body) = send(app, "PROPFIND", path, "0", PROPFIND_ETAG).await;
    let start = body.find("<D:getetag>")? + "<D:getetag>".len();
    let end = body[start..].find("</D:getetag>")? + start;
    Some(body[start..end].replace("&quot;", "\""))
}

// ---------------------------------------------------------------- the statuses

#[tokio::test]
async fn copy_to_a_free_href_is_201_and_leaves_the_source() {
    let app = app().await;

    let (status, _) = transfer(
        &app,
        "COPY",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/personal/ev1.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // The point of COPY rather than MOVE: both exist afterwards.
    let (src, _) = get(&app, "/calendars/alice/work/ev1.ics").await;
    assert_eq!(src, StatusCode::OK, "COPY must not disturb the source");
    let (dst, body) = get(&app, "/calendars/alice/personal/ev1.ics").await;
    assert_eq!(dst, StatusCode::OK);
    assert!(body.contains("SUMMARY:Standup"), "{body}");
}

#[tokio::test]
async fn copy_over_an_existing_object_is_204() {
    let app = app().await;
    // A different UID, so this is an overwrite and not a UID conflict.
    put(
        &app,
        "/calendars/alice/personal/slot.ics",
        ics("slot", "Occupied"),
        &[],
    )
    .await;

    let (status, _) = transfer(
        &app,
        "COPY",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/personal/slot.ics"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "204 is how a client learns it replaced something"
    );

    let (_, body) = get(&app, "/calendars/alice/personal/slot.ics").await;
    assert!(body.contains("SUMMARY:Standup"), "{body}");
}

#[tokio::test]
async fn move_to_a_free_href_is_201_and_the_source_is_gone() {
    let app = app().await;

    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/personal/ev1.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (src, _) = get(&app, "/calendars/alice/work/ev1.ics").await;
    assert_eq!(src, StatusCode::NOT_FOUND, "MOVE must remove the source");
    let (dst, _) = get(&app, "/calendars/alice/personal/ev1.ics").await;
    assert_eq!(dst, StatusCode::OK);
}

#[tokio::test]
async fn move_over_an_existing_object_is_204() {
    let app = app().await;
    put(
        &app,
        "/calendars/alice/personal/slot.ics",
        ics("slot", "Occupied"),
        &[],
    )
    .await;

    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/personal/slot.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_move_within_one_calendar_is_a_rename() {
    // The UID does not change, so the destination calendar already holds it
    // -- at the source href, which is about to stop existing. Reading that as
    // `no-uid-conflict` would make renaming an object impossible.
    let app = app().await;

    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/work/renamed.ics"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a rename must not self-conflict"
    );

    let (gone, _) = get(&app, "/calendars/alice/work/ev1.ics").await;
    assert_eq!(gone, StatusCode::NOT_FOUND);
    let (here, _) = get(&app, "/calendars/alice/work/renamed.ics").await;
    assert_eq!(here, StatusCode::OK);
}

#[tokio::test]
async fn the_etag_survives_a_move() {
    // A move is not an edit. If it minted a new ETag, every client holding
    // the old one would find its next conditional write refused for a change
    // nobody made to the content.
    let app = app().await;
    let before = etag_of(&app, "/calendars/alice/work/ev1.ics")
        .await
        .expect("the source must report an ETag");

    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/personal/ev1.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let after = etag_of(&app, "/calendars/alice/personal/ev1.ics")
        .await
        .expect("the destination must report an ETag");
    assert_eq!(before, after, "a move is not an edit");

    // And the client's old ETag still matches, which is the thing that
    // actually breaks if the move re-derived one.
    let (status, _) = put(
        &app,
        "/calendars/alice/personal/ev1.ics",
        SEED_ICS,
        &[("if-match", &before)],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

// ------------------------------------------------------------- Overwrite: F

#[tokio::test]
async fn overwrite_f_onto_an_existing_object_is_412() {
    let app = app().await;
    put(
        &app,
        "/calendars/alice/personal/slot.ics",
        ics("slot", "Occupied"),
        &[],
    )
    .await;

    for method in ["COPY", "MOVE"] {
        let (status, _) = transfer(
            &app,
            method,
            "/calendars/alice/work/ev1.ics",
            &[
                ("destination", "/calendars/alice/personal/slot.ics"),
                ("overwrite", "F"),
            ],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::PRECONDITION_FAILED,
            "{method} with Overwrite: F must refuse to replace"
        );
    }

    // And nothing was destroyed on the way to the refusal.
    let (_, body) = get(&app, "/calendars/alice/personal/slot.ics").await;
    assert!(body.contains("SUMMARY:Occupied"), "{body}");
    let (src, _) = get(&app, "/calendars/alice/work/ev1.ics").await;
    assert_eq!(
        src,
        StatusCode::OK,
        "a refused MOVE must not delete anything"
    );
}

#[tokio::test]
async fn overwrite_f_onto_a_free_href_is_allowed() {
    // `F` forbids replacing, not creating.
    let app = app().await;
    let (status, _) = transfer(
        &app,
        "COPY",
        "/calendars/alice/work/ev1.ics",
        &[
            ("destination", "/calendars/alice/personal/fresh.ics"),
            ("overwrite", "F"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

// ------------------------------------------------------------ no-uid-conflict

#[tokio::test]
async fn copying_an_object_beside_itself_is_a_uid_conflict() {
    // Same calendar, second href, same UID. This is the duplicate a client
    // cannot reconcile: two resources both claiming to be event `ev1`.
    let app = app().await;
    let (status, body) = transfer(
        &app,
        "COPY",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/work/duplicate.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("no-uid-conflict"), "{body}");

    let (made, _) = get(&app, "/calendars/alice/work/duplicate.ics").await;
    assert_eq!(
        made,
        StatusCode::NOT_FOUND,
        "the refusal must not have written"
    );
}

#[tokio::test]
async fn a_uid_already_in_the_destination_calendar_is_a_conflict() {
    let app = app().await;
    // `personal` gets its own copy of UID ev1 at a different href first.
    put(
        &app,
        "/calendars/alice/personal/elsewhere.ics",
        SEED_ICS,
        &[],
    )
    .await;

    for method in ["COPY", "MOVE"] {
        let (status, body) = transfer(
            &app,
            method,
            "/calendars/alice/work/ev1.ics",
            &to("/calendars/alice/personal/incoming.ics"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method}: {body}");
        assert!(body.contains("no-uid-conflict"), "{method}: {body}");
    }

    let (src, _) = get(&app, "/calendars/alice/work/ev1.ics").await;
    assert_eq!(
        src,
        StatusCode::OK,
        "a refused MOVE must not delete the source"
    );
}

// ------------------------------------------------------------- the destination

#[tokio::test]
async fn a_destination_calendar_that_does_not_exist_is_409() {
    // 409, not 404: 404 would be about the source, which is fine. The thing
    // that is missing is the collection the copy would have to be created in.
    let app = app().await;
    for method in ["COPY", "MOVE"] {
        let (status, _) = transfer(
            &app,
            method,
            "/calendars/alice/work/ev1.ics",
            &to("/calendars/alice/no-such-calendar/x.ics"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{method}");
    }
}

#[tokio::test]
async fn a_destination_on_another_host_is_502() {
    let app = app().await;
    for method in ["COPY", "MOVE"] {
        let (status, _) = transfer(
            &app,
            method,
            "/calendars/alice/work/ev1.ics",
            &[
                ("host", "caldav.example"),
                (
                    "destination",
                    "https://someone-elses-server.example/calendars/alice/personal/ev1.ics",
                ),
            ],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_GATEWAY,
            "{method}: copying it here anyway puts it at a URL nobody asked for"
        );
    }
}

#[tokio::test]
async fn an_absolute_destination_on_this_host_is_honoured() {
    // Apple's clients send the absolute form, rsdav sends a bare path, and a
    // server that understands one of them fails the other for no stated
    // reason.
    let app = app().await;
    let (status, _) = transfer(
        &app,
        "COPY",
        "/calendars/alice/work/ev1.ics",
        &[
            ("host", "caldav.example"),
            (
                "destination",
                "http://caldav.example/calendars/alice/personal/ev1.ics",
            ),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn the_default_port_is_not_a_different_host() {
    let app = app().await;
    let (status, _) = transfer(
        &app,
        "COPY",
        "/calendars/alice/work/ev1.ics",
        &[
            ("host", "caldav.example"),
            (
                "destination",
                "http://caldav.example:80/calendars/alice/personal/ev1.ics",
            ),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_missing_destination_is_400() {
    // Mandatory on both methods (RFC 4918 10.3), and there is nothing to
    // guess: every guess is some other resource.
    let app = app().await;
    let (status, _) = transfer(&app, "MOVE", "/calendars/alice/work/ev1.ics", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_destination_equal_to_the_source_is_403() {
    let app = app().await;
    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/work/ev1.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (still, _) = get(&app, "/calendars/alice/work/ev1.ics").await;
    assert_eq!(still, StatusCode::OK, "it must still be there");
}

#[tokio::test]
async fn a_destination_naming_a_collection_is_403() {
    let app = app().await;
    let (status, _) = transfer(
        &app,
        "COPY",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/personal/"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn one_user_cannot_move_an_object_into_anothers_home() {
    let app = app().await;
    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/bob/work/stolen.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (src, _) = get(&app, "/calendars/alice/work/ev1.ics").await;
    assert_eq!(src, StatusCode::OK);
}

#[tokio::test]
async fn a_source_in_anothers_home_is_404() {
    // Consistent with every other method: whether bob has a calendar is not
    // alice's business.
    let app = app().await;
    let (status, _) = transfer(
        &app,
        "COPY",
        "/calendars/bob/work/ev1.ics",
        &to("/calendars/alice/work/taken.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_source_that_does_not_exist_is_404() {
    let app = app().await;
    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/never-existed.ics",
        &to("/calendars/alice/personal/x.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// -------------------------------------------------------------- preconditions

#[tokio::test]
async fn if_match_guards_the_source_against_the_lost_move() {
    // `If-Match` names the request target, which for COPY and MOVE is the
    // source. A stale one means someone rescheduled the event between the
    // client reading it and deciding to move it, and moving it anyway files
    // their change away under a href the client is not watching.
    let app = app().await;
    let (_, stale) = put(&app, "/calendars/alice/work/m.ics", ics("m", "v1"), &[]).await;
    let stale = stale.unwrap();
    put(&app, "/calendars/alice/work/m.ics", ics("m", "v2"), &[]).await;

    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/m.ics",
        &[
            ("destination", "/calendars/alice/personal/m.ics"),
            ("if-match", &stale),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);

    let (src, _) = get(&app, "/calendars/alice/work/m.ics").await;
    assert_eq!(src, StatusCode::OK, "the refusal must not have moved it");
}

#[tokio::test]
async fn if_match_on_the_current_version_goes_through() {
    let app = app().await;
    let (_, current) = put(&app, "/calendars/alice/work/m.ics", ics("m", "v1"), &[]).await;

    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/m.ics",
        &[
            ("destination", "/calendars/alice/personal/m.ics"),
            ("if-match", &current.unwrap()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

// ------------------------------------------------------------------ collections

#[tokio::test]
async fn copy_and_move_of_a_whole_collection_are_501() {
    // Deliberately not implemented -- see the comment in `copy_move`. 501
    // rather than 405, because the methods do exist here and do work on
    // objects, and rather than 403, because this is not a permission the
    // client could acquire.
    let app = app().await;
    for method in ["COPY", "MOVE"] {
        let (status, _) = transfer(
            &app,
            method,
            "/calendars/alice/work/",
            &to("/calendars/alice/archive/"),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_IMPLEMENTED,
            "{method} on a calendar"
        );

        let (status, _) =
            transfer(&app, method, "/calendars/alice/", &to("/calendars/alice2/")).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{method} on a home");
    }

    // And the calendar is untouched by the refusal.
    let (status, _) = send(
        &app,
        "PROPFIND",
        "/calendars/alice/work/",
        "1",
        PROPFIND_ETAG,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
}

// ------------------------------------------------------------------- the sync log

#[tokio::test]
async fn a_move_records_both_ends_in_the_calendars_sync_logs() {
    // The atomicity requirement, seen from a client. The source calendar must
    // report the departure and the destination calendar the arrival; either
    // one alone leaves the client's copy wrong, and silently.
    let app = app().await;

    let (_, w) = send(&app, "REPORT", "/calendars/alice/work/", "1", SYNC_INITIAL).await;
    let work_token = extract_token(&w).unwrap();
    let (_, p) = send(
        &app,
        "REPORT",
        "/calendars/alice/personal/",
        "1",
        SYNC_INITIAL,
    )
    .await;
    let personal_token = extract_token(&p).unwrap();

    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/personal/moved.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (_, after_work) = send(
        &app,
        "REPORT",
        "/calendars/alice/work/",
        "1",
        &sync_with(&work_token),
    )
    .await;
    assert!(after_work.contains("ev1.ics"), "{after_work}");
    assert!(
        after_work.contains("404 Not Found"),
        "the departure must be reported as a deletion: {after_work}"
    );

    let (_, after_personal) = send(
        &app,
        "REPORT",
        "/calendars/alice/personal/",
        "1",
        &sync_with(&personal_token),
    )
    .await;
    assert!(
        after_personal.contains("moved.ics"),
        "the arrival must be reported: {after_personal}"
    );
    assert!(
        !after_personal.contains("404 Not Found"),
        "the arrival is not a deletion: {after_personal}"
    );
}

#[tokio::test]
async fn a_home_sync_sees_both_halves_of_a_move_or_neither() {
    // Both change rows carry one `home_seq`, so no token can sit between
    // them. A client that saw only the deletion would drop the event and
    // never hear where it went.
    let app = app().await;

    let (_, first) = send(&app, "REPORT", "/calendars/alice/", "1", SYNC_INITIAL).await;
    let token = extract_token(&first).expect("the home must answer with a token");

    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/personal/moved.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (_, after) = send(&app, "REPORT", "/calendars/alice/", "1", &sync_with(&token)).await;
    assert!(
        after.contains("/calendars/alice/work/ev1.ics"),
        "the departure is missing from the home sync: {after}"
    );
    assert!(
        after.contains("/calendars/alice/personal/moved.ics"),
        "the arrival is missing from the home sync: {after}"
    );

    // One move, one home counter bump -- not one per end. Two would leave a
    // token value that sees exactly half the move.
    let before = extract_token(&first).and_then(|t| seq_of(&t)).unwrap();
    let now = extract_token(&after).and_then(|t| seq_of(&t)).unwrap();
    assert_eq!(
        now,
        before + 1,
        "a move must advance the home counter exactly once"
    );
}

#[tokio::test]
async fn a_refused_move_advances_nothing() {
    // The counters are a promise that something changed. Bumping them on a
    // rejected request makes every client resync for no reason, and hides a
    // real change behind a token that already moved past it.
    let app = app().await;
    let (_, first) = send(&app, "REPORT", "/calendars/alice/", "1", SYNC_INITIAL).await;
    let before = extract_token(&first).and_then(|t| seq_of(&t)).unwrap();

    let (status, _) = transfer(
        &app,
        "MOVE",
        "/calendars/alice/work/ev1.ics",
        &to("/calendars/alice/no-such-calendar/x.ics"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (_, after) = send(&app, "REPORT", "/calendars/alice/", "1", SYNC_INITIAL).await;
    let now = extract_token(&after).and_then(|t| seq_of(&t)).unwrap();
    assert_eq!(now, before, "a refused move must not advance the counter");
}

fn seq_of(token: &str) -> Option<i64> {
    token.rsplit('/').next()?.parse().ok()
}

// ----------------------------------------------------------------- advertising

#[tokio::test]
async fn options_advertises_copy_and_move() {
    // A client reads `Allow` before it tries anything unusual. Implementing
    // the methods without listing them means the clients that check never
    // find out.
    let app = app().await;
    let res = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("OPTIONS")
                .uri("/calendars/alice/work/")
                .header("authorization", AUTH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let allow = res
        .headers()
        .get("allow")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(allow.contains("COPY"), "{allow}");
    assert!(allow.contains("MOVE"), "{allow}");

    // Class 1 already meant COPY and MOVE -- RFC 4918 18.1 is "every MUST in
    // this document". The token to stay away from is `2`, which means LOCK.
    let dav = res
        .headers()
        .get("dav")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert_eq!(dav, "1, 3, calendar-access");
}
