//! `login_failures_in_row`: a failed sign-in adds one, anything else resets
//! it, and re-linking the account starts it over. Runs under the sqlite
//! feature (a fresh file DB per test) and under the postgres feature when
//! PG_TEST_URL points at a scratch database (run with `--test-threads=1`:
//! tests share the database).
#![cfg(any(feature = "sqlite", feature = "postgres"))]

use royaltracker_storage::{connect, DefaultRepo, NewCruiseAccount, NewUser, PriceRepo};
use royaltracker_types::CruiseLine;

const CHAT: i64 = 917_017;
const NO_BOOKING: &str = "Signed in to Princess, but couldn't open a booking — multi-booking accounts aren't supported yet.";
const BLOCKED: &str =
    "status 403: blocked by bot protection (Access Denied, ref 18.5f2e1302.1767009587.2a3b4c5d)";

#[cfg(feature = "sqlite")]
fn db_url() -> Option<String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("rt-streak-{}-{nanos}.db", std::process::id()));
    Some(format!("sqlite://{}", path.display()))
}

#[cfg(feature = "postgres")]
fn db_url() -> Option<String> {
    let url = std::env::var("PG_TEST_URL").ok();
    if url.is_none() {
        eprintln!("PG_TEST_URL not set; skipping");
    }
    url
}

async fn repo() -> Option<DefaultRepo> {
    let r = connect(&db_url()?).await.unwrap();
    r.migrate().await.unwrap();
    Some(r)
}

/// Link (or re-link) a Princess account for the test user.
async fn link(r: &DefaultRepo) -> (i64, i64) {
    let uid = r
        .upsert_user(&NewUser {
            telegram_chat_id: CHAT,
            telegram_username: None,
        })
        .await
        .unwrap();
    let id = r
        .upsert_cruise_account(&NewCruiseAccount {
            user_id: uid,
            line: CruiseLine::Princess,
            login: "LOGIN",
            password_ct: b"ct",
            password_nonce: b"nonce",
        })
        .await
        .unwrap();
    (uid, id)
}

/// The account's stored `(login_failures_in_row, last_login_error)`, read
/// both ways the repo lists accounts.
async fn stored(r: &DefaultRepo, uid: i64, id: i64) -> (i32, Option<String>) {
    let a = r.list_cruise_accounts(uid).await.unwrap().remove(0);
    let active = r
        .list_active_cruise_accounts()
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.account.id == id)
        .unwrap();
    assert_eq!(
        active.account.login_failures_in_row,
        a.login_failures_in_row
    );
    (a.login_failures_in_row, a.last_login_error)
}

#[tokio::test]
async fn failed_sign_ins_count_up_and_anything_else_resets_them() {
    let Some(r) = repo().await else { return };
    let (uid, id) = link(&r).await;
    assert_eq!(stored(&r, uid, id).await, (0, None));

    assert_eq!(
        r.record_login_outcome(id, Some(BLOCKED), true)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        r.record_login_outcome(id, Some(BLOCKED), true)
            .await
            .unwrap(),
        2
    );
    assert_eq!(stored(&r, uid, id).await, (2, Some(BLOCKED.into())));

    // Signed in but no booking: the note is kept, the streak ends.
    assert_eq!(
        r.record_login_outcome(id, Some(NO_BOOKING), false)
            .await
            .unwrap(),
        0
    );
    assert_eq!(stored(&r, uid, id).await, (0, Some(NO_BOOKING.into())));

    assert_eq!(
        r.record_login_outcome(id, Some(BLOCKED), true)
            .await
            .unwrap(),
        1
    );
    assert_eq!(r.record_login_outcome(id, None, false).await.unwrap(), 0);
    assert_eq!(stored(&r, uid, id).await, (0, None));

    // Re-linking starts over.
    r.record_login_outcome(id, Some(BLOCKED), true)
        .await
        .unwrap();
    assert_eq!(link(&r).await, (uid, id));
    assert_eq!(stored(&r, uid, id).await, (0, None));

    // An account that's gone has no streak.
    r.deactivate_user(CHAT).await.unwrap();
    assert_eq!(
        r.record_login_outcome(id, Some(BLOCKED), true)
            .await
            .unwrap(),
        0
    );
}
