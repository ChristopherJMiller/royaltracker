//! Why a sign-in failed, as far as the error tells.

use crate::error::ApiError;

/// Why a sign-in failed.
///
/// Declaration order is precedence: an RCG account signs in on two brand
/// hosts, and when both fail differently the first kind in this order
/// describes the account (a refusal the user can fix beats a block they
/// can't, and any diagnosis beats `Other`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LoginFailureKind {
    /// The cruise line's login service answered and refused the
    /// credentials: HTTP 401, or a 400/403 with a JSON body. Not proof of a
    /// wrong password (Princess sent 401s on 2026-12-12 and took the same
    /// passwords four hours later), but the only kind the user may fix.
    Rejected,
    /// Bot protection refused the request before the login service saw it:
    /// a 403 or 429 whose body isn't JSON, e.g. Akamai's "Access Denied"
    /// page (Princess, 2026-12-28 and 12-29).
    Blocked,
    /// The site couldn't be reached: a 5xx, a timeout, a connection or TLS
    /// error.
    Unavailable,
    /// Anything else.
    Other,
}

impl LoginFailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LoginFailureKind::Rejected => "rejected",
            LoginFailureKind::Blocked => "blocked",
            LoginFailureKind::Unavailable => "unavailable",
            LoginFailureKind::Other => "other",
        }
    }

    /// Classify an error from its text: an [`ApiError`]'s `Display`, or a
    /// string stored from one in `cruise_accounts.last_login_error`, so the
    /// previous run's outcome classifies like this run's. Reads every
    /// `status NNN: <body>` and `http: …` in it, which also covers RCG's
    /// per-brand `royal: login: status 401: …; celebrity: login: …`, and
    /// takes the first kind in precedence order. Text with neither is
    /// `Other`. Not every error is a failed sign-in: callers rule out
    /// outcomes that aren't (Princess's "signed in but no booking").
    pub fn from_error_text(text: &str) -> Self {
        let starts_word = |i: usize| i == 0 || text[..i].ends_with(' ');
        let statuses = text
            .match_indices("status ")
            .filter(|(i, _)| starts_word(*i))
            .filter_map(|(i, m)| {
                let rest = &text[i + m.len()..];
                let code = rest
                    .get(..3)
                    .filter(|c| c.bytes().all(|b| b.is_ascii_digit()))?;
                let body = rest[3..].strip_prefix(':')?;
                Some(Self::from_status(code.parse().ok()?, body))
            });
        let unreachable = text
            .match_indices("http: ")
            .filter(|(i, _)| starts_word(*i))
            .map(|_| Self::Unavailable);
        statuses.chain(unreachable).min().unwrap_or(Self::Other)
    }

    /// Classify an HTTP error response by its status and the body as an
    /// error keeps it ([`ApiError::status`]: JSON stays JSON, even when cut
    /// short).
    fn from_status(status: u16, body: &str) -> Self {
        let json = matches!(body.trim_start().chars().next(), Some('{' | '['));
        match status {
            401 => Self::Rejected,
            400 | 403 if json => Self::Rejected,
            403 | 429 if !json => Self::Blocked,
            500..=599 => Self::Unavailable,
            _ => Self::Other,
        }
    }
}

impl std::fmt::Display for LoginFailureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ApiError {
    /// Why a sign-in that failed with this error failed.
    /// [`LoginFailureKind::from_error_text`] of this error's text agrees.
    pub fn login_failure_kind(&self) -> LoginFailureKind {
        match self {
            ApiError::Http(_) => LoginFailureKind::Unavailable,
            ApiError::Status { status, body } => LoginFailureKind::from_status(*status, body),
            _ => LoginFailureKind::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LoginFailureKind::{self, *};
    use crate::error::tests::AKAMAI_ACCESS_DENIED;
    use crate::error::ApiError;

    /// The kind of `e`, checking the stored text of it classifies the same.
    fn kind(e: &ApiError) -> LoginFailureKind {
        let k = e.login_failure_kind();
        assert_eq!(LoginFailureKind::from_error_text(&e.to_string()), k, "{e}");
        k
    }

    #[test]
    fn akamai_block_page_is_blocked() {
        assert_eq!(kind(&ApiError::status(403, AKAMAI_ACCESS_DENIED)), Blocked);
        // As stored before bodies were compacted: the raw page, cut at 200.
        let old: String = format!("status 403: {AKAMAI_ACCESS_DENIED}")
            .chars()
            .take(212)
            .collect();
        assert_eq!(LoginFailureKind::from_error_text(&old), Blocked);
    }

    #[test]
    fn refusals_from_the_login_service_are_rejected() {
        let unauthorized = r#"{"status":401,"error":"Unauthorized"}"#;
        assert_eq!(kind(&ApiError::status(401, unauthorized)), Rejected);
        assert_eq!(kind(&ApiError::status(401, "")), Rejected);
        assert_eq!(
            kind(&ApiError::status(403, r#"{"error":"forbidden"}"#)),
            Rejected
        );
        let invalid_grant =
            r#"{"error":"invalid_grant","error_description":"Authentication failed"}"#;
        assert_eq!(kind(&ApiError::status(400, invalid_grant)), Rejected);
        // JSON cut at 200 chars is still JSON.
        let long = format!(r#"{{"error":"{}"}}"#, "x".repeat(400));
        assert_eq!(kind(&ApiError::status(403, &long)), Rejected);
    }

    #[test]
    fn edge_refusals_are_blocked() {
        let too_many = "<html><head><title>Too Many Requests</title></head><body>Reference #18.1.2.3</body></html>";
        assert_eq!(kind(&ApiError::status(429, too_many)), Blocked);
        assert_eq!(kind(&ApiError::status(403, "")), Blocked);
        assert_eq!(kind(&ApiError::status(403, "Forbidden")), Blocked);
    }

    #[test]
    fn server_errors_are_unavailable() {
        assert_eq!(kind(&ApiError::status(503, "")), Unavailable);
        let page = "<html><title>Service Unavailable</title>Reference #18.1.2.3</html>";
        assert_eq!(kind(&ApiError::status(503, page)), Unavailable);
        assert_eq!(
            kind(&ApiError::status(500, r#"{"error":"x"}"#)),
            Unavailable
        );
    }

    #[tokio::test]
    async fn timeouts_and_refused_connections_are_unavailable() {
        // A local listener that never answers: the request times out.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http = wreq::Client::builder()
            .timeout(std::time::Duration::from_millis(200))
            .build()
            .unwrap();
        let url = format!("http://{}/login", silent.local_addr().unwrap());
        let e = http.get(&url).send().await.unwrap_err();
        assert!(e.is_timeout(), "{e}");
        assert_eq!(kind(&ApiError::from(e)), Unavailable);

        // Nothing listening: the connection is refused.
        let closed = silent.local_addr().unwrap();
        drop(silent);
        let e = http
            .get(format!("http://{closed}/login"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(kind(&ApiError::from(e)), Unavailable);
    }

    #[test]
    fn anything_else_is_other() {
        assert_eq!(kind(&ApiError::status(200, "<html>login</html>")), Other);
        assert_eq!(
            kind(&ApiError::status(200, r#"{"status":"failure"}"#)),
            Other
        );
        assert_eq!(
            kind(&ApiError::status(429, r#"{"error":"slow down"}"#)),
            Other
        );
        assert_eq!(kind(&ApiError::status(400, "<html>bad</html>")), Other);
        assert_eq!(kind(&ApiError::MissingField("access_token")), Other);
        for text in [
            "no login succeeded",
            "serde: expected value at line 1 column 1",
            "Signed in to Princess, but couldn't open a booking — multi-booking accounts aren't supported yet.",
            "",
        ] {
            assert_eq!(LoginFailureKind::from_error_text(text), Other, "{text}");
        }
    }

    #[test]
    fn rcg_brands_failing_differently_take_the_first_kind_in_order() {
        let text = |royal: &ApiError, celebrity: &ApiError| {
            LoginFailureKind::from_error_text(&format!(
                "royal: login: {royal}; celebrity: login: {celebrity}"
            ))
        };
        let rejected = ApiError::status(401, r#"{"error":"invalid_grant"}"#);
        let blocked = ApiError::status(403, AKAMAI_ACCESS_DENIED);
        let down = ApiError::status(502, "");
        assert_eq!(text(&blocked, &rejected), Rejected);
        assert_eq!(text(&down, &blocked), Blocked);
        assert_eq!(text(&down, &down), Unavailable);
        assert_eq!(
            LoginFailureKind::from_error_text(
                "royal: client init: whatever; celebrity: login: http: timed out"
            ),
            Unavailable
        );
    }
}
