//! Sign-in outcomes: which ones failed, and how.

use crate::princess::PRINCESS_NO_BOOKING_MSG;
pub use royaltracker_api::LoginFailureKind;

/// The kind of failed sign-in a recorded outcome (`last_login_error`)
/// describes, or `None` when it isn't one: the sign-in worked, or it signed
/// in to Princess and found no booking.
pub fn login_failure_kind(outcome: Option<&str>) -> Option<LoginFailureKind> {
    match outcome {
        None => None,
        Some(e) if e == PRINCESS_NO_BOOKING_MSG => None,
        Some(e) => Some(LoginFailureKind::from_error_text(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failed_sign_ins_have_a_kind() {
        assert_eq!(login_failure_kind(None), None);
        assert_eq!(login_failure_kind(Some(PRINCESS_NO_BOOKING_MSG)), None);
        assert_eq!(
            login_failure_kind(Some(
                "status 403: blocked by bot protection (Access Denied, ref 18.5f2e1302.1767009587.2a3b4c5d)"
            )),
            Some(LoginFailureKind::Blocked)
        );
        assert_eq!(
            login_failure_kind(Some("no login succeeded")),
            Some(LoginFailureKind::Other)
        );
    }
}
