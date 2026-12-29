#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("http: {0}")]
    Http(#[from] wreq::Error),

    #[error("status {status}: {body}")]
    Status { status: u16, body: String },

    #[error("auth: missing or invalid JWT")]
    BadJwt,

    #[error("serde: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("url: {0}")]
    Url(#[from] url::ParseError),

    #[error("missing field: {0}")]
    MissingField(&'static str),

    #[error("base64: {0}")]
    Base64(#[from] base64::DecodeError),
}

/// The most of a response body an error keeps, in chars.
pub(crate) const ERROR_BODY_MAX: usize = 200;

/// The most of an HTML page's title [`error_body`] keeps, in chars, so the
/// Akamai reference after it survives the [`ERROR_BODY_MAX`] cut.
const TITLE_MAX: usize = 80;

impl ApiError {
    /// `Status` for a non-success response, keeping only [`error_body`] of
    /// its body. The account clients build their errors with this: the
    /// result lands in logs and `cruise_accounts.last_login_error`.
    pub(crate) fn status(status: u16, body: &str) -> Self {
        ApiError::Status {
            status,
            body: error_body(status, body),
        }
    }
}

/// What an error keeps of a response body, at most 200 chars:
/// - JSON: the body, minus any key whose name contains "token" (e.g.
///   keepalive's `tokenObj.appToken`), so a session token never reaches
///   stored errors or logs;
/// - an HTML page: a short description instead of the markup, e.g.
///   `blocked by bot protection (Access Denied, ref 18.5f2e1302.1767009587.2a3b4c5d)`
///   for Akamai's 403 page. The reference is what the cruise line needs to
///   look up a block, and the raw page cuts off before it;
/// - anything else: the body.
pub(crate) fn error_body(status: u16, body: &str) -> String {
    let cleaned = match serde_json::from_str::<serde_json::Value>(body) {
        Ok(mut v) => {
            if strip_token_keys(&mut v) {
                v.to_string()
            } else {
                body.to_string()
            }
        }
        Err(_) if is_html(body) => describe_html(status, body),
        Err(_) => body.to_string(),
    };
    cleaned.chars().take(ERROR_BODY_MAX).collect()
}

/// Recursively drops keys containing "token" (case-insensitive). Returns
/// whether anything was removed.
fn strip_token_keys(v: &mut serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(m) => {
            let before = m.len();
            m.retain(|k, _| !k.to_ascii_lowercase().contains("token"));
            let mut removed = m.len() != before;
            for x in m.values_mut() {
                removed |= strip_token_keys(x);
            }
            removed
        }
        serde_json::Value::Array(a) => a.iter_mut().fold(false, |acc, x| strip_token_keys(x) | acc),
        _ => false,
    }
}

fn is_html(body: &str) -> bool {
    let head: String = body.trim_start().chars().take(512).collect();
    let head = head.to_ascii_lowercase();
    head.starts_with('<')
        && ["<!doctype html", "<html", "<head", "<body", "<title"]
            .iter()
            .any(|tag| head.contains(tag))
}

/// `blocked by bot protection (<title>, ref <reference>)` for a 403 or 429
/// page (an edge refusal: the login service never answered), otherwise
/// `HTML page (<title>, ref <reference>)`. Either part is left out when the
/// page lacks it.
fn describe_html(status: u16, html: &str) -> String {
    let what = if matches!(status, 403 | 429) {
        "blocked by bot protection"
    } else {
        "HTML page"
    };
    let details: Vec<String> = [
        html_title(html),
        akamai_reference(html).map(|r| format!("ref {r}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if details.is_empty() {
        what.to_string()
    } else {
        format!("{what} ({})", details.join(", "))
    }
}

/// The page's `<title>`, entities decoded and whitespace collapsed.
fn html_title(html: &str) -> Option<String> {
    // ASCII lowercasing keeps byte offsets, so indices carry over to `html`.
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    let title = decode_entities(&html[start..end])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    match title.char_indices().nth(TITLE_MAX) {
        Some((cut, _)) => Some(format!("{}…", &title[..cut])),
        None if title.is_empty() => None,
        None => Some(title),
    }
}

/// The id after "Reference #" on an Akamai error page, e.g.
/// `18.5f2e1302.1767009587.2a3b4c5d`. Akamai writes it entity-encoded
/// (`Reference&#32;&#35;18&#46;5f2e1302…`).
fn akamai_reference(html: &str) -> Option<String> {
    const MARK: &str = "reference #";
    let text = decode_entities(html);
    let at = text.to_ascii_lowercase().find(MARK)? + MARK.len();
    let id: String = text[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    let id = id.trim_end_matches('.');
    (!id.is_empty()).then(|| id.to_string())
}

/// Decode `&#NN;`, `&#xHH;` and the common named entities; anything else is
/// left as it is.
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        match entity(rest) {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character an entity at the start of `s` (which starts with `&`)
/// stands for, and the entity's length in bytes.
fn entity(s: &str) -> Option<(char, usize)> {
    let end = s[1..].find(';').filter(|&end| end <= 10)?;
    let name = &s[1..1 + end];
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => {
            let num = name.strip_prefix('#')?;
            let code = match num.strip_prefix(|c| c == 'x' || c == 'X') {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => num.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((c, end + 2))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Akamai's edge block page, as Princess's login answered it with a 403
    /// on 2026-12-28 and 12-29 (the reference number is made up).
    pub(crate) const AKAMAI_ACCESS_DENIED: &str = "<HTML><HEAD>\n<TITLE>Access Denied</TITLE>\n</HEAD><BODY>\n<H1>Access Denied</H1>\n \nYou don't have permission to access \"http&#58;&#47;&#47;gw&#46;api&#46;princess&#46;com&#47;pcl&#45;web&#47;internal&#47;guest&#47;p1&#46;0&#47;login\" on this server.<P>\nReference&#32;&#35;18&#46;5f2e1302&#46;1767009587&#46;2a3b4c5d\n<P>https&#58;&#47;&#47;errors&#46;edgesuite&#46;net&#47;18&#46;5f2e1302&#46;1767009587&#46;2a3b4c5d</P>\n</BODY>\n</HTML>";

    #[test]
    fn akamai_block_page_becomes_a_compact_error() {
        let e = ApiError::status(403, AKAMAI_ACCESS_DENIED);
        assert_eq!(
            e.to_string(),
            "status 403: blocked by bot protection (Access Denied, ref 18.5f2e1302.1767009587.2a3b4c5d)"
        );
    }

    #[test]
    fn html_pages_are_described_not_kept() {
        // Not a 403/429: an HTML page, not a block.
        let unavailable = "<!DOCTYPE html><html><head><title>Service\n  Unavailable</title></head><body>down</body></html>";
        assert_eq!(
            error_body(503, unavailable),
            "HTML page (Service Unavailable)"
        );
        assert_eq!(error_body(200, "<html>login</html>"), "HTML page");
        assert_eq!(
            error_body(429, "<html><body>slow down</body></html>"),
            "blocked by bot protection"
        );
        // A long title is cut so the reference still fits.
        let long = format!(
            "<html><title>{}</title>Reference #18.abc.123.def</html>",
            "Denied ".repeat(60)
        );
        let b = error_body(403, &long);
        assert!(b.ends_with("…, ref 18.abc.123.def)"), "{b}");
        assert!(b.chars().count() <= ERROR_BODY_MAX, "{b}");
    }

    #[test]
    fn json_and_text_bodies_are_kept_without_tokens() {
        let json = r#"{"status":401,"error":"Unauthorized"}"#;
        assert_eq!(error_body(401, json), json);
        let with_token = r#"{"error":"x","tokenObj":{"appToken":"SECRET"}}"#;
        assert!(!error_body(400, with_token).contains("SECRET"));
        assert_eq!(error_body(403, "Forbidden"), "Forbidden");
        assert_eq!(
            error_body(403, &"x".repeat(500)).chars().count(),
            ERROR_BODY_MAX
        );
    }

    #[test]
    fn entities_decode() {
        assert_eq!(
            decode_entities("Reference&#32;&#35;18&#46;5f &amp; &#x41;&#X42; &lt;b&gt;"),
            "Reference #18.5f & AB <b>"
        );
        // Unknown, unterminated or out-of-range entities are left alone.
        assert_eq!(
            decode_entities("a &bogus; & b &#99999999; &"),
            "a &bogus; & b &#99999999; &"
        );
    }
}
