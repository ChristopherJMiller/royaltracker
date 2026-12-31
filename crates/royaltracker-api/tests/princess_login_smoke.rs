//! Live Princess login smoke tests, website and app routes. Skip unless both
//! env vars are set. Run one test at a time, ONCE (unknown per-IP auth rate
//! limit; do not loop), naming it last:
//!
//!     PRINCESS_LOGIN=you@example.com PRINCESS_PASSWORD='...' \
//!     cargo test -p royaltracker-api --test princess_login_smoke -- --nocapture \
//!     princess_app_login_lists_bookings

use royaltracker_api::princess::{PrincessAccountClient, PrincessAppClient};

#[tokio::test]
async fn princess_login_returns_booking_context() {
    let (Ok(login), Ok(password)) = (
        std::env::var("PRINCESS_LOGIN"),
        std::env::var("PRINCESS_PASSWORD"),
    ) else {
        eprintln!("skipping princess login smoke: PRINCESS_LOGIN / PRINCESS_PASSWORD not set");
        return;
    };
    let client = PrincessAccountClient::new().expect("build client");
    let ctx = client
        .login_and_context(&login, &password)
        .await
        .expect("login should succeed")
        .expect("account should have a current booking");
    assert_eq!(ctx.booking_id.len(), 6, "booking id should be 6 chars");
    eprintln!(
        "ok: booking {} ship {} voyage {} nights {:?} sail {} {}",
        ctx.booking_id, ctx.ship_code, ctx.voyage_code, ctx.nights, ctx.sail_date, ctx.currency
    );
    // Best-effort in the client, so report it rather than fail on it.
    match &ctx.cabin {
        Some(c) => eprintln!(
            "ok: cabin {} deck {:?} category {:?}",
            c.number, c.deck_name, c.category
        ),
        None => eprintln!(
            "warn: no cabin from booking/summary (unassigned, or the call failed; see logs)"
        ),
    }
}

/// The app route (OceanNow). Same env vars, same "run once" rule.
#[tokio::test]
async fn princess_app_login_lists_bookings() {
    let (Ok(login), Ok(password)) = (
        std::env::var("PRINCESS_LOGIN"),
        std::env::var("PRINCESS_PASSWORD"),
    ) else {
        eprintln!("skipping princess app login smoke: PRINCESS_LOGIN / PRINCESS_PASSWORD not set");
        return;
    };
    let client = PrincessAppClient::new().expect("build client");
    let today = chrono::Utc::now().date_naive();
    let found = client
        .bookings(&login, &password, today)
        .await
        .expect("app sign-in should succeed");
    assert!(!found.is_empty(), "account should have an upcoming cruise");
    for b in &found {
        eprintln!(
            "ok: booking {} ship {} voyage {:?} nights {:?} sail {} room {:?}",
            b.booking_id, b.ship_code, b.voyage_code, b.nights, b.sail_date, b.room
        );
    }
}
