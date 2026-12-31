use chrono::NaiveDate;
use royaltracker_api::princess::{parse_journeys, parse_voyage_number, sign_in_error, upcoming};
use royaltracker_api::{ApiError, LoginFailureKind};

fn fixture(name: &str) -> serde_json::Value {
    let path = format!(
        "{}/tests/fixtures/princess/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

#[test]
fn sign_in_answer_lists_princess_journeys_only() {
    let js = parse_journeys(&fixture("app_login.json"));
    let ids: Vec<&str> = js.iter().map(|j| j.booking_id.as_str()).collect();
    // Skipped: another line's ship (HA-), a blank booking number, and a ship
    // code that isn't letters and digits.
    assert_eq!(ids, ["AB12CD", "EF34GH", "OLD999"]);

    let xp = &js[0];
    assert_eq!(xp.property_code, "PC-XP");
    assert_eq!(xp.ship_code, "XP");
    assert_eq!(xp.start.date(), day(2027, 10, 9));
    assert_eq!(xp.end.date(), day(2027, 10, 16));
    assert_eq!(xp.room.as_deref(), Some("L123"));
    assert_eq!(js[1].room, None, "a blank room is no room");
}

#[test]
fn upcoming_drops_ended_journeys_and_sorts_by_start() {
    let js = upcoming(
        parse_journeys(&fixture("app_login.json")),
        day(2026, 12, 30),
    );
    let ids: Vec<&str> = js.iter().map(|j| j.booking_id.as_str()).collect();
    assert_eq!(ids, ["EF34GH", "AB12CD"]);

    // A cruise under way is still upcoming until its last day ends.
    let during = upcoming(
        parse_journeys(&fixture("app_login.json")),
        day(2027, 10, 16),
    );
    assert_eq!(during.len(), 1);
    assert_eq!(during[0].booking_id, "AB12CD");
    assert!(upcoming(
        parse_journeys(&fixture("app_login.json")),
        day(2027, 10, 17)
    )
    .is_empty());
}

#[test]
fn no_journeys_is_empty_not_an_error() {
    assert!(parse_journeys(&serde_json::json!({"authToken": "x"})).is_empty());
    assert!(parse_journeys(&serde_json::json!({"journeys": null})).is_empty());
    assert!(parse_journeys(&serde_json::json!({"journeys": []})).is_empty());
}

#[test]
fn voyage_answer_gives_the_voyage_code() {
    assert_eq!(
        parse_voyage_number(&fixture("app_voyage.json")).as_deref(),
        Some("X742")
    );
    assert_eq!(
        parse_voyage_number(&serde_json::json!({"voyageNumber": " "})),
        None
    );
    assert_eq!(parse_voyage_number(&serde_json::json!({})), None);
}

#[test]
fn refused_credentials_read_as_rejected_without_the_login() {
    // What OceanNow answered a made-up account on 2026-12-30.
    let body = r#"{"message":"{\"httpStatus\":401,\"errorDetail\":\"OpenAM failed to sign in user: pat@example.com\",\"errorCode\":401,\"error\":\"AuthenticationServiceException\"}","statusCode":401,"lastCall":"https://example.invalid/auth"}"#;
    let e = sign_in_error(502, body, "pat@example.com");
    assert_eq!(e.login_failure_kind(), LoginFailureKind::Rejected);
    assert!(matches!(e, ApiError::Status { status: 401, .. }));
    let text = e.to_string();
    assert!(
        !text.contains("pat@example.com") && !text.contains("OpenAM"),
        "{text}"
    );
}

#[test]
fn other_failures_keep_their_kind_and_lose_the_login() {
    let e = sign_in_error(
        502,
        r#"{"message":"upstream pat@example.com timed out"}"#,
        "pat@example.com",
    );
    assert_eq!(e.login_failure_kind(), LoginFailureKind::Unavailable);
    assert!(!e.to_string().contains("pat@example.com"), "{e}");
    assert!(e.to_string().contains("<login>"), "{e}");

    let blocked = sign_in_error(
        403,
        "<html><body>Access Denied</body></html>",
        "pat@example.com",
    );
    assert_eq!(blocked.login_failure_kind(), LoginFailureKind::Blocked);

    let down = sign_in_error(503, "", "pat@example.com");
    assert_eq!(down.login_failure_kind(), LoginFailureKind::Unavailable);
}
