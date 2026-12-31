//! Princess app sign-in: Carnival's OceanNow service, which the Princess
//! Cruises app (MedallionClass) signs in with. Its hosts are on ocean.com
//! (AWS), outside the Akamai bot protection that has refused the website
//! sign-in on princess.com since 2026-12-28. One sign-in per call, never
//! retried.
//!
//! 1. `POST oceannow…/api/loginGuest` `{"username","password"}` returns
//!    `authToken` and every journey on the account (`journeys[]`:
//!    `bookingNumber`, `shipId` such as `PC-XP`, `startDate`, `endDate`,
//!    `bookedRoomNumber`), with the guest's own details beside them, which
//!    are never read.
//! 2. `GET oceanready-orchestration…:8443/v1/voyage/<shipId>/<startDate>`
//!    with `Authorization: Bearer <authToken>` returns `voyageNumber`, the
//!    voyage code prices are looked up by.

use chrono::{NaiveDate, NaiveDateTime};

use super::account::check_ok;
use crate::client::build_app_client;
use crate::error::ApiError;

const LOGIN_URL: &str = "https://oceannow.prod.ocean.com/api/loginGuest";
const VOYAGE_URL: &str = "https://oceanready-orchestration.prod.ocean.com:8443/v1/voyage";
const APPLICATION: &str = "MedallionClass";
const USER_AGENT: &str = "MedallionClass/1.11.2";
/// OceanNow names a Princess ship `PC-` + its Princess ship code. Other
/// Carnival lines' ships have other prefixes and are skipped.
const PRINCESS_PREFIX: &str = "PC-";
/// How OceanNow writes journey times, and how the voyage path takes them.
const DATE_TIME: &str = "%Y-%m-%dT%H:%M:%S";

/// One Princess journey from the sign-in answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincessAppJourney {
    pub booking_id: String,
    /// As OceanNow names the ship, e.g. `PC-XP`.
    pub property_code: String,
    /// Princess's ship code, e.g. `XP`.
    pub ship_code: String,
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    /// `bookedRoomNumber`; `None` when blank (no cabin assigned yet).
    pub room: Option<String>,
}

/// An upcoming Princess booking as the app route finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincessAppBooking {
    pub booking_id: String,
    pub ship_code: String,
    /// `None` when the voyage lookup failed.
    pub voyage_code: Option<String>,
    pub sail_date: NaiveDate,
    pub nights: Option<i32>,
    pub room: Option<String>,
}

impl PrincessAppBooking {
    fn new(j: &PrincessAppJourney, voyage_code: Option<String>) -> Self {
        let nights = (j.end.date() - j.start.date()).num_days();
        Self {
            booking_id: j.booking_id.clone(),
            ship_code: j.ship_code.clone(),
            voyage_code,
            sail_date: j.start.date(),
            nights: (nights > 0).then_some(nights as i32),
            room: j.room.clone(),
        }
    }
}

/// `2027-10-09T09:00:00`; anything after the seconds (a fraction, a zone)
/// is ignored, as the times are the ship's local ones.
fn parse_time(s: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(s.get(..19)?, DATE_TIME).ok()
}

/// The Princess journeys in a sign-in answer, in its order. Journeys on
/// other lines' ships are skipped quietly. A Princess journey missing its
/// booking number or a parseable start or end is skipped, and the failing
/// field's NAME (never its value) is logged.
pub fn parse_journeys(v: &serde_json::Value) -> Vec<PrincessAppJourney> {
    let journeys = v
        .get("journeys")
        .and_then(|j| j.as_array())
        .into_iter()
        .flatten();
    let mut out = Vec::new();
    for j in journeys {
        let text = |k: &str| {
            j.get(k)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let Some(property) = text("shipId") else {
            tracing::warn!(field = "shipId", "princess app journey field missing");
            continue;
        };
        let Some(ship) = property.strip_prefix(PRINCESS_PREFIX) else {
            continue;
        };
        // The ship code goes into a URL path: letters and digits only.
        if ship.is_empty() || !ship.bytes().all(|b| b.is_ascii_alphanumeric()) {
            tracing::warn!(field = "shipId", "princess app journey field unexpected");
            continue;
        }
        let missing = |field: &'static str| {
            tracing::warn!(field, "princess app journey field missing or unparseable");
        };
        let Some(booking) = text("bookingNumber") else {
            missing("bookingNumber");
            continue;
        };
        let Some(start) = text("startDate").and_then(parse_time) else {
            missing("startDate");
            continue;
        };
        let Some(end) = text("endDate").and_then(parse_time) else {
            missing("endDate");
            continue;
        };
        out.push(PrincessAppJourney {
            booking_id: booking.to_string(),
            property_code: property.to_string(),
            ship_code: ship.to_string(),
            start,
            end,
            room: text("bookedRoomNumber").map(str::to_string),
        });
    }
    out
}

/// The journeys that haven't ended by `today`, soonest first.
pub fn upcoming(
    mut journeys: Vec<PrincessAppJourney>,
    today: NaiveDate,
) -> Vec<PrincessAppJourney> {
    journeys.retain(|j| j.end.date() >= today);
    journeys.sort_by(|a, b| (a.start, &a.booking_id).cmp(&(b.start, &b.booking_id)));
    journeys
}

/// `voyageNumber` from a voyage answer; `None` when missing or blank.
pub fn parse_voyage_number(v: &serde_json::Value) -> Option<String> {
    v.get("voyageNumber")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The error for a refused sign-in answer. OceanNow passes on its identity
/// service's refusal of credentials as a 502 whose JSON names the real
/// status (`"statusCode": 401`), with a message that quotes the login: that
/// is read as the 401 it is, with a fixed body, so it classifies as
/// rejected and keeps the login out of stored errors. Any other answer keeps
/// its status, with the login taken out of the body.
pub fn sign_in_error(status: u16, body: &str, login: &str) -> ApiError {
    let inner = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("statusCode").and_then(serde_json::Value::as_u64));
    if let Some(code @ (400 | 401 | 403)) = inner {
        return ApiError::Status {
            status: code as u16,
            body: r#"{"error":"OceanNow refused the sign-in"}"#.to_string(),
        };
    }
    let body = if login.is_empty() {
        body.to_string()
    } else {
        body.replace(login, "<login>")
    };
    ApiError::status(status, &body)
}

pub struct PrincessAppClient {
    http: wreq::Client,
}

impl PrincessAppClient {
    pub fn new() -> Result<Self, ApiError> {
        Ok(Self {
            http: build_app_client()?,
        })
    }

    /// Exactly one sign-in (no retry), then each upcoming Princess journey's
    /// voyage code. `Ok` and empty when the account has no upcoming Princess
    /// cruise. A voyage lookup that fails leaves that booking's code `None`
    /// and is logged.
    pub async fn bookings(
        &self,
        login: &str,
        password: &str,
        today: NaiveDate,
    ) -> Result<Vec<PrincessAppBooking>, ApiError> {
        let body = serde_json::json!({ "username": login, "password": password }).to_string();
        let resp = self
            .http
            .post(LOGIN_URL)
            .header("User-Agent", USER_AGENT)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("x-application", APPLICATION)
            .body(body)
            .send()
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        if !(200..300).contains(&status) {
            return Err(sign_in_error(status, &text, login));
        }
        let v: serde_json::Value = serde_json::from_str(&text)?;
        drop(text);
        let token = v
            .get("authToken")
            .and_then(|t| t.as_str())
            .filter(|t| !t.is_empty())
            .ok_or(ApiError::MissingField("authToken"))?
            .to_string();
        let journeys = upcoming(parse_journeys(&v), today);
        drop(v);

        let mut out = Vec::with_capacity(journeys.len());
        for j in &journeys {
            let voyage_code = match self.voyage_number(&token, j).await {
                Ok(code) => code,
                Err(e) => {
                    tracing::warn!(error = %e, ship = %j.ship_code, "princess app voyage lookup failed");
                    None
                }
            };
            out.push(PrincessAppBooking::new(j, voyage_code));
        }
        Ok(out)
    }

    async fn voyage_number(
        &self,
        token: &str,
        j: &PrincessAppJourney,
    ) -> Result<Option<String>, ApiError> {
        let url = format!(
            "{VOYAGE_URL}/{}/{}",
            j.property_code,
            j.start.format(DATE_TIME)
        );
        let resp = self
            .http
            .get(url)
            .header("User-Agent", USER_AGENT)
            .header("Accept", "application/json")
            .header("x-application", APPLICATION)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;
        let body = check_ok(resp).await?;
        Ok(parse_voyage_number(&serde_json::from_str(&body)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_ignore_fractions_and_zones() {
        let t = parse_time("2027-10-09T09:00:00").unwrap();
        assert_eq!(parse_time("2027-10-09T09:00:00.000Z"), Some(t));
        assert_eq!(parse_time("2027-10-09T09:00:00+02:00"), Some(t));
        assert_eq!(parse_time("2027-10-09"), None);
        assert_eq!(parse_time("October 9"), None);
    }

    #[test]
    fn nights_come_from_the_dates() {
        let j = PrincessAppJourney {
            booking_id: "AB12CD".into(),
            property_code: "PC-XP".into(),
            ship_code: "XP".into(),
            start: parse_time("2027-10-09T09:00:00").unwrap(),
            end: parse_time("2027-10-16T07:30:00").unwrap(),
            room: None,
        };
        assert_eq!(PrincessAppBooking::new(&j, None).nights, Some(7));
        let same_day = PrincessAppJourney {
            end: j.start,
            ..j.clone()
        };
        assert_eq!(PrincessAppBooking::new(&same_day, None).nights, None);
    }
}
