use anyhow::{Context, Result};
use royaltracker_api::princess::PrincessGuestClient;
use royaltracker_api::{
    CruiseClient, PacingConfig, PublicClient, PublicClientConfig, DEFAULT_USER_AGENT,
};
use royaltracker_config::{Config, PacingSettings};
use royaltracker_core::{
    apply_order_reads, discover_account, discover_and_record_login, login_failure_kind,
    read_account_orders, run_public_sweep, run_scrape_cycle, sleep_with_jitter, unread_bookings,
    AccountDiscovery, LoginFailureKind, LoginRecord, PublicSweepConfig,
};
use royaltracker_crypto::Cipher;
use royaltracker_notify::{Dispatcher, Notifier, WebPushChannel};
use royaltracker_storage::{connect, ActiveAccount, DefaultRepo, PriceRepo};
use royaltracker_telegram::{bot, Bot};
use royaltracker_types::{Booking, Brand, CruiseAccount, CruiseLine};
use std::collections::HashMap;
use std::time::Duration;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

fn pacing(p: &PacingSettings) -> PacingConfig {
    PacingConfig::from_millis(
        p.min_interval_ms,
        p.jitter_lo_ms,
        p.jitter_hi_ms,
        p.max_retries,
        p.base_backoff_ms,
        p.max_backoff_ms,
        p.cooldown_after_challenge_ms,
    )
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cfg = Config::load().context("loading config")?;

    if std::env::var_os("ROYALTRACKER_DUMP_ORDERS").is_some() {
        return dump_orders(&cfg).await;
    }

    sleep_with_jitter(cfg.jitter_minutes).await;

    let repo = connect(&cfg.database_url).await.context("db connect")?;
    repo.migrate().await.context("db migrate")?;

    let cipher = Cipher::from_base64(&cfg.encryption_key_b64).context("encryption_key_b64")?;
    let bot = bot(&cfg.telegram.bot_token);
    let mut dispatcher = Dispatcher::new().with_telegram(bot.clone());
    if let Some(wp) = &cfg.notify.web_push {
        match WebPushChannel::new(wp.vapid_private_key_b64.clone(), wp.vapid_subject.clone()) {
            Ok(ch) => {
                dispatcher = dispatcher.with_web_push(ch);
                info!("web-push channel enabled");
            }
            Err(e) => warn!(error = %e, "web push disabled: bad VAPID key"),
        }
    }

    let princess_client = match PrincessGuestClient::new(pacing(&cfg.pacing)) {
        Ok(c) => Some(c),
        Err(e) => {
            warn!(error = %e, "could not build Princess client; Princess prices skipped");
            None
        }
    };

    // Phase P (always runs): the public no-login sweep. Fetches each distinct
    // tracked sailing's public promo prices once and fans out to subscribers.
    match PublicClient::new(PublicClientConfig::new(
        DEFAULT_USER_AGENT.to_string(),
        pacing(&cfg.pacing),
    )) {
        Ok(public_client) => {
            let sweep_cfg = PublicSweepConfig {
                window: Duration::from_secs(cfg.public_sweep_window_minutes * 60),
            };
            let o = run_public_sweep(
                &public_client,
                princess_client.as_ref(),
                &repo as &dyn PriceRepo,
                &dispatcher,
                &sweep_cfg,
            )
            .await;
            info!(
                sailings = o.sailings_fetched,
                prices = o.prices_recorded,
                diffs = o.diffs_detected,
                notified = o.diffs_notified,
                failures = o.failures,
                "public sweep done"
            );
        }
        Err(e) => warn!(error = %e, "could not build public client; skipping public sweep"),
    }

    // Phase A: per-account discovery. Each cruise account must log in with its
    // own credentials to enumerate *its* bookings. We collect one authenticated
    // RCG client per brand along the way; whichever account logged in first wins.
    let accounts = repo
        .list_active_cruise_accounts()
        .await
        .context("list cruise accounts")?;
    info!(count = accounts.len(), "cruise accounts to scrape");
    if accounts.is_empty() {
        info!("no active accounts; public-only run complete");
        return Ok(());
    }

    let mut clients_by_brand: HashMap<Brand, CruiseClient> = HashMap::new();
    // Order history is relative to the account asking, so each account reads
    // its own view with its own client before the clients are pooled.
    let order_gap = pacing(&cfg.pacing).min_interval;
    let today = chrono::Utc::now().date_naive();
    let mut order_reads = Vec::new();
    // False when we can't tell which bookings an RCG account should have read;
    // then no booking counts as freshly read this run.
    let mut order_reads_complete = true;
    // For the operator: accounts failing 2+ sign-ins in a row, and the lines
    // for accounts whose streak of 2+ ended this run.
    let mut failing = Vec::new();
    let mut recovered = Vec::new();
    for active in &accounts {
        // An RCG account's upcoming bookings that it doesn't read this run
        // (failed login or listing) become failed reads, so the other
        // account's partial view never looks complete.
        let user_bookings = if active.account.line == CruiseLine::Rcg {
            match repo.list_bookings_for_user(active.user.id).await {
                Ok(b) => b,
                Err(e) => {
                    warn!(account = active.account.id, error = %e, "list_bookings_for_user failed");
                    order_reads_complete = false;
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let (discovery, login) =
            discover_for_account(&repo, &cipher, &dispatcher, &cfg.rcg_basic_auth_b64, active)
                .await;
        match discovery {
            Ok(d) => {
                order_reads
                    .extend(read_account_orders(&d.rcg_clients, &d.order_targets, order_gap).await);
                order_reads.extend(unread_bookings(&user_bookings, &d.order_targets, today));
                for (brand, client) in d.rcg_clients {
                    clients_by_brand.entry(brand).or_insert(client);
                }
            }
            Err(e) => {
                order_reads.extend(unread_bookings(&user_bookings, &[], today));
                warn!(account = active.account.id, error = %e, "account discovery failed");
            }
        }
        // A failed RCG sign-in is an Ok discovery with no brand logged in, so
        // this goes by the recorded outcome, not by Ok/Err.
        let Some(login) = login else { continue };
        if let Some(kind) = login.failure {
            tell_user_sign_in_failed(&bot, active, kind, login.failures_in_row).await;
        }
        match operator_note(&active.account, &login) {
            Some(OperatorNote::Failing(a)) => failing.push(a),
            Some(OperatorNote::Recovered(line)) => recovered.push(line),
            None => {}
        }
    }

    // The operator hears about every streak of 2+ each run while it lasts,
    // with what's needed to report a block (the Akamai reference), and once
    // when one ends.
    for text in admin_summary(&failing).into_iter().chain(recovered) {
        alert_operator(&bot, cfg.telegram.admin_chat_id, &text).await;
    }

    let bookings_by_res: HashMap<String, Booking> = repo
        .list_bookings()
        .await
        .context("list bookings")?
        .into_iter()
        .map(|b| (b.reservation_id.clone(), b))
        .collect();

    // What each cabin has bought: refresh booked items and their watches
    // before listing watches, so a newly booked item is priced this run.
    let reads_total = order_reads.len();
    let fresh_orders = if order_reads_complete {
        apply_order_reads(&repo as &dyn PriceRepo, &bookings_by_res, order_reads).await
    } else {
        warn!("could not tell which bookings each account should read; booked items left as they were");
        Default::default()
    };
    info!(
        reads = reads_total,
        fresh_bookings = fresh_orders.len(),
        "order history refreshed"
    );

    // Phase B: per-booking price scrape with fan-out. Each watched product is
    // fetched exactly once regardless of how many users share the booking.
    if clients_by_brand.is_empty() && princess_client.is_none() {
        // Fail the Job: a green run that priced nothing hid a 3-day outage.
        anyhow::bail!("no authenticated clients available; price scrape skipped");
    }

    let watched = repo.list_active_watched().await.context("list watched")?;
    if watched.is_empty() {
        info!("no products configured; nothing to scrape");
        return Ok(());
    }

    let outcome = run_scrape_cycle(
        &clients_by_brand,
        princess_client.as_ref(),
        &repo as &dyn PriceRepo,
        &dispatcher,
        &watched,
        &bookings_by_res,
        chrono::Utc::now().date_naive(),
        &fresh_orders,
    )
    .await;

    info!(
        snapshots = outcome.snapshots_written,
        diffs = outcome.diffs_detected,
        notified = outcome.diffs_notified,
        stock_alerts = outcome.stock_alerts_sent,
        skipped_departed = outcome.skipped_departed,
        skipped_no_client = outcome.skipped_no_client,
        watched = watched.len(),
        bookings = bookings_by_res.len(),
        "scrape complete"
    );

    // Exit non-zero so the Job fails visibly. Before this, every RCG login
    // being refused (Akamai 403 on profileBookings, 2026-12-09) still ended in
    // a "Complete" Job that had written nothing.
    if outcome.skipped_no_client > 0 {
        anyhow::bail!(
            "{} of {} watches skipped: no authenticated client for their brand",
            outcome.skipped_no_client,
            watched.len()
        );
    }

    Ok(())
}

/// Discover one account, and how its sign-in went as recorded on it (`None`
/// when it never got as far as signing in, or recording failed).
async fn discover_for_account(
    repo: &DefaultRepo,
    cipher: &Cipher,
    notifier: &dyn Notifier,
    basic_auth_b64: &str,
    active: &ActiveAccount,
) -> (anyhow::Result<AccountDiscovery>, Option<LoginRecord>) {
    let password = match decrypt_password(cipher, active) {
        Ok(p) => p,
        Err(e) => return (Err(e), None),
    };

    // Pass the notifier so cabin assignments/reassignments detected during
    // discovery are pushed to the reservation's subscribers.
    let (d, login) = discover_and_record_login(
        repo as &dyn PriceRepo,
        basic_auth_b64,
        &active.user,
        &active.account,
        &password,
        Some(notifier),
    )
    .await;

    if let Ok(d) = &d {
        info!(
            account = active.account.id,
            persisted = d.report.persisted,
            logins_ok = d.report.logins_ok,
            brands_authenticated = d.rcg_clients.len(),
            "bookings discovered+persisted"
        );
    }

    (d, login)
}

fn decrypt_password(cipher: &Cipher, active: &ActiveAccount) -> anyhow::Result<String> {
    let bytes = cipher.decrypt(&active.account.password_nonce, &active.account.password_ct)?;
    Ok(String::from_utf8(bytes)?)
}

/// One-off recon (`ROYALTRACKER_DUMP_ORDERS=1`): print each upcoming RCG
/// booking's order history as each account sees it, one JSON line per booking,
/// scrubbed of names and ids. Logs in like a normal run; prices nothing and
/// sends nothing.
async fn dump_orders(cfg: &Config) -> Result<()> {
    let repo = connect(&cfg.database_url).await.context("db connect")?;
    repo.migrate().await.context("db migrate")?;
    let cipher = Cipher::from_base64(&cfg.encryption_key_b64).context("encryption_key_b64")?;

    let accounts = repo
        .list_active_cruise_accounts()
        .await
        .context("list cruise accounts")?;
    for active in accounts
        .iter()
        .filter(|a| a.account.line == CruiseLine::Rcg)
    {
        let password_bytes =
            cipher.decrypt(&active.account.password_nonce, &active.account.password_ct)?;
        let password = String::from_utf8(password_bytes)?;
        let d = match discover_account(
            &repo as &dyn PriceRepo,
            &cfg.rcg_basic_auth_b64,
            &active.user,
            &active.account,
            &password,
            None,
        )
        .await
        {
            Ok(d) => d,
            Err(e) => {
                warn!(account = active.account.id, error = %e, "dump: discovery failed");
                continue;
            }
        };
        for t in &d.order_targets {
            let Some(client) = d.rcg_clients.get(&t.brand) else {
                continue;
            };
            let summary = match client
                .fetch_order_history(
                    t.brand,
                    &t.ship_code,
                    &t.sail_wire,
                    &t.passenger_id,
                    &t.reservation_id,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    warn!(account = active.account.id, error = %e, "dump: order history failed");
                    continue;
                }
            };
            let codes: Vec<String> = ["myOrders", "ordersOthersHaveBookedForMe"]
                .iter()
                .filter_map(|k| summary.pointer(&format!("/payload/{k}"))?.as_array())
                .flatten()
                .filter_map(|o| o.get("orderCode")?.as_str().map(str::to_owned))
                .collect();
            let mut details = Vec::new();
            for code in codes {
                match client
                    .fetch_order_detail(
                        t.brand,
                        &t.ship_code,
                        &t.sail_wire,
                        &code,
                        &t.passenger_id,
                        &t.reservation_id,
                    )
                    .await
                {
                    Ok(v) => details.push(v),
                    Err(e) => {
                        warn!(account = active.account.id, error = %e, "dump: order detail failed")
                    }
                }
            }
            // Scrub as one document so an id aliases the same way everywhere
            // (the booking's own ids included, under keys the scrubber aliases).
            let mut line = serde_json::json!({
                "brand": t.brand.as_str(),
                "target": { "reservationId": t.reservation_id, "passengerId": t.passenger_id },
                "summary": summary,
                "details": details,
            });
            royaltracker_api::scrub::scrub_json(&mut line);
            println!("{line}");
        }
    }
    Ok(())
}

/// The Telegram text for an account whose sign-in failed `kind`-wise, or
/// `None` to stay quiet. `failures_in_row` counts this failure. Never carries
/// the error itself: no status codes, bodies or HTML reach a user.
///
/// One failure is often the cruise line's own blip (Princess refused both
/// accounts once on 2026-12-12 and took them four hours later), so the first
/// in a row is quiet. A refusal, which a changed password would explain, is
/// repeated daily while it lasts, as is a failure we can't place. A block or
/// an outage, which the user can't do anything about, is told once per
/// streak, on its second failure.
fn login_failure_notice(
    line: CruiseLine,
    kind: LoginFailureKind,
    failures_in_row: i32,
) -> Option<String> {
    use LoginFailureKind::*;
    let tell = match kind {
        Rejected | Other => failures_in_row >= 2,
        Blocked | Unavailable => failures_in_row == 2,
    };
    if !tell {
        return None;
    }
    let label = line.label();
    let times = match failures_in_row {
        2 => "twice".to_string(),
        n => format!("{n} times"),
    };
    // Princess prices come from the guest client, not the account, so a
    // refused sign-in doesn't touch them. Not said for a block or an outage,
    // which can hit the guest client's calls too, nor for RCG, whose pricing
    // can need the account (and fails the Job when it does).
    let bookings = match (line, kind) {
        (CruiseLine::Princess, Rejected | Other) => {
            "New or changed bookings on it won't show up until sign-in works, but price checks \
             carry on as usual."
        }
        _ => "New or changed bookings on it won't show up until sign-in works.",
    };
    const RELINK: &str = "If you changed the password, re-link the account in the Mini App.";
    Some(match kind {
        Rejected => format!(
            "⚠️ {label} turned down the saved sign-in for your account {times} in a row. \
             {bookings} {RELINK}"
        ),
        Blocked => format!(
            "⚠️ The {label} website blocked the tracker from signing in to your account. \
             {bookings} It's not your password, and there's nothing you need to do: it's being \
             looked at."
        ),
        Unavailable => format!(
            "⚠️ The tracker couldn't reach the {label} website to sign in to your account. \
             {bookings} There's nothing you need to do."
        ),
        Other => format!(
            "⚠️ Couldn't sign in to your {label} account {times} in a row. {bookings} {RELINK}"
        ),
    })
}

/// Send the user [`login_failure_notice`]'s text, if it has one for them.
async fn tell_user_sign_in_failed(
    bot: &Bot,
    active: &ActiveAccount,
    kind: LoginFailureKind,
    failures_in_row: i32,
) {
    match login_failure_notice(active.account.line, kind, failures_in_row) {
        Some(text) => {
            if let Err(e) =
                royaltracker_telegram::send_text(bot, active.user.telegram_chat_id, text).await
            {
                warn!(account = active.account.id, error = %e, "sign-in notice failed");
            }
        }
        None => info!(
            account = active.account.id,
            kind = %kind,
            failures_in_row,
            "failed sign-in; not telling the user (first in a row, or already told)"
        ),
    }
}

/// Send `text` to `telegram.admin_chat_id`, or log it at WARN when there's
/// none (absent or 0).
async fn alert_operator(bot: &Bot, admin_chat_id: Option<i64>, text: &str) {
    match admin_chat_id {
        Some(chat_id) => {
            if let Err(e) = royaltracker_telegram::send_text(bot, chat_id, text).await {
                warn!(error = %e, alert = text, "operator alert failed");
            }
        }
        None => warn!(
            alert = text,
            "operator alert (telegram.admin_chat_id unset)"
        ),
    }
}

/// An account in the operator's summary. Nothing in it names the person:
/// `error` went through [`for_operator`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct FailingAccount {
    id: i64,
    line: CruiseLine,
    kind: LoginFailureKind,
    failures_in_row: i32,
    error: String,
}

/// What the operator hears about an account after this run's sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OperatorNote {
    /// Failing twice or more in a row: listed in this run's summary.
    Failing(FailingAccount),
    /// Its streak of 2+ ended this run: a line of its own.
    Recovered(String),
}

/// `account` as read before this run, so its `login_failures_in_row` and
/// `last_login_error` are the previous run's; `login` is this run's.
fn operator_note(account: &CruiseAccount, login: &LoginRecord) -> Option<OperatorNote> {
    match login.failure {
        Some(kind) if login.failures_in_row >= 2 => Some(OperatorNote::Failing(FailingAccount {
            id: account.id,
            line: account.line,
            kind,
            failures_in_row: login.failures_in_row,
            error: for_operator(login.error.as_deref().unwrap_or_default(), &account.login),
        })),
        None if account.login_failures_in_row >= 2 => {
            Some(OperatorNote::Recovered(recovered_line(
                account.id,
                account.line,
                account.login_failures_in_row,
                login_failure_kind(account.last_login_error.as_deref()),
            )))
        }
        _ => None,
    }
}

/// The operator's one message per run: every account whose sign-in has
/// failed twice or more in a row, or `None` when none has.
fn admin_summary(failing: &[FailingAccount]) -> Option<String> {
    if failing.is_empty() {
        return None;
    }
    let n = failing.len();
    let mut text = format!(
        "⚠️ Sign-in failing on {n} account{} (2+ in a row):",
        if n == 1 { "" } else { "s" }
    );
    for a in failing {
        text.push_str(&format!(
            "\n• account {} · {} · {} · {} in a row · {}",
            a.id,
            a.line.label(),
            a.kind,
            a.failures_in_row,
            a.error
        ));
    }
    Some(text)
}

/// The operator's line for an account that signed in again after
/// `failures_before` (2+) failures in a row, the last of them `kind_before`.
fn recovered_line(
    id: i64,
    line: CruiseLine,
    failures_before: i32,
    kind_before: Option<LoginFailureKind>,
) -> String {
    let kind = kind_before.map(|k| format!(" ({k})")).unwrap_or_default();
    format!(
        "✅ account {id} · {} signs in again after {failures_before} failures in a row{kind}.",
        line.label()
    )
}

/// `error` fit for the operator's chat: the account's login, and anything
/// shaped like an email address, replaced. Passwords never come back in a
/// response, and `ApiError::status` already strips JSON token keys.
fn for_operator(error: &str, login: &str) -> String {
    let error = if login.len() >= 3 {
        replace_ignore_ascii_case(error, login, "<login>")
    } else {
        error.to_string()
    };
    redact_emails(&error)
}

fn replace_ignore_ascii_case(haystack: &str, needle: &str, with: &str) -> String {
    // ASCII lowercasing keeps byte offsets, so matches index `haystack` too.
    let lower = haystack.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut last = 0;
    for (i, m) in lower.match_indices(&needle.to_ascii_lowercase()) {
        out.push_str(&haystack[last..i]);
        out.push_str(with);
        last = i + m.len();
    }
    out.push_str(&haystack[last..]);
    out
}

/// Replace each `local@host` with `<email>`: an email address, or what is
/// left of one where the error was cut at 200 chars.
fn redact_emails(s: &str) -> String {
    // Anything but whitespace and the punctuation around values in JSON or prose.
    let part = |c: char| !c.is_whitespace() && !"\"'<>()[]{},;:@".contains(c);
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('@') {
        let start = rest[..at]
            .char_indices()
            .rev()
            .find(|&(_, c)| !part(c))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let after = &rest[at + 1..];
        let end = at + 1 + after.find(|c: char| !part(c)).unwrap_or(after.len());
        if start < at && end > at + 1 {
            out.push_str(&rest[..start]);
            out.push_str("<email>");
            rest = &rest[end..];
        } else {
            out.push_str(&rest[..=at]);
            rest = &rest[at + 1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use LoginFailureKind::*;

    const KINDS: [LoginFailureKind; 4] = [Rejected, Blocked, Unavailable, Other];
    const LINES: [CruiseLine; 2] = [CruiseLine::Princess, CruiseLine::Rcg];

    fn notice(kind: LoginFailureKind, failures_in_row: i32) -> Option<String> {
        login_failure_notice(CruiseLine::Princess, kind, failures_in_row)
    }

    #[test]
    fn first_failure_in_a_row_stays_quiet() {
        for line in LINES {
            for kind in KINDS {
                assert_eq!(login_failure_notice(line, kind, 1), None, "{kind}");
                assert_eq!(login_failure_notice(line, kind, 0), None, "{kind}");
            }
        }
    }

    #[test]
    fn refusals_and_unplaced_failures_repeat_daily() {
        for kind in [Rejected, Other] {
            for n in [2, 3, 10] {
                assert!(notice(kind, n).is_some(), "{kind} at {n}");
            }
        }
        assert!(notice(Rejected, 3).unwrap().contains(" 3 times in a row."));
    }

    #[test]
    fn blocks_and_outages_are_told_once_per_streak() {
        for kind in [Blocked, Unavailable] {
            assert!(notice(kind, 2).is_some(), "{kind}");
            for n in [3, 4, 30] {
                assert_eq!(notice(kind, n), None, "{kind} at {n}");
            }
        }
    }

    #[test]
    fn each_kind_says_what_happened() {
        assert_eq!(
            notice(Rejected, 2).unwrap(),
            "⚠️ Princess turned down the saved sign-in for your account twice in a row. New or \
             changed bookings on it won't show up until sign-in works, but price checks carry on \
             as usual. If you changed the password, re-link the account in the Mini App."
        );
        assert_eq!(
            notice(Blocked, 2).unwrap(),
            "⚠️ The Princess website blocked the tracker from signing in to your account. New or \
             changed bookings on it won't show up until sign-in works. It's not your password, \
             and there's nothing you need to do: it's being looked at."
        );
        assert_eq!(
            notice(Unavailable, 2).unwrap(),
            "⚠️ The tracker couldn't reach the Princess website to sign in to your account. New \
             or changed bookings on it won't show up until sign-in works. There's nothing you \
             need to do."
        );
        assert_eq!(
            notice(Other, 2).unwrap(),
            "⚠️ Couldn't sign in to your Princess account twice in a row. New or changed bookings \
             on it won't show up until sign-in works, but price checks carry on as usual. If you \
             changed the password, re-link the account in the Mini App."
        );
        assert_eq!(
            login_failure_notice(CruiseLine::Rcg, Blocked, 2).unwrap(),
            "⚠️ The Royal Caribbean & Celebrity website blocked the tracker from signing in to \
             your account. New or changed bookings on it won't show up until sign-in works. It's \
             not your password, and there's nothing you need to do: it's being looked at."
        );
    }

    #[test]
    fn only_a_refusal_or_other_failure_points_at_the_password() {
        for line in LINES {
            for kind in KINDS {
                let msg = login_failure_notice(line, kind, 2).unwrap();
                let relink = msg.contains("re-link");
                assert_eq!(relink, matches!(kind, Rejected | Other), "{msg}");
                assert!(msg.contains("won't show up until sign-in works"), "{msg}");
                // Nothing technical reaches a user.
                for raw in ["status", "<", "403", "HTML", "ref "] {
                    assert!(!msg.contains(raw), "{raw:?} in {msg}");
                }
            }
        }
    }

    #[test]
    fn only_princess_refusals_say_prices_carry_on() {
        for line in LINES {
            for kind in KINDS {
                let msg = login_failure_notice(line, kind, 2).unwrap();
                let prices = line == CruiseLine::Princess && matches!(kind, Rejected | Other);
                assert_eq!(msg.contains("price checks carry on"), prices, "{msg}");
            }
        }
    }

    const BLOCKED_ERR: &str =
        "status 403: blocked by bot protection (Access Denied, ref 18.5f2e1302.1767009587.2a3b4c5d)";

    fn account(
        id: i64,
        line: CruiseLine,
        failures_before: i32,
        last_error: Option<&str>,
    ) -> CruiseAccount {
        CruiseAccount {
            id,
            user_id: 1,
            line,
            login: "jane.doe@example.com".into(),
            password_ct: vec![1, 2, 3],
            password_nonce: vec![4, 5, 6],
            active: true,
            last_login_at: None,
            last_login_error: last_error.map(str::to_string),
            login_failures_in_row: failures_before,
        }
    }

    fn failed(kind: LoginFailureKind, failures_in_row: i32, error: &str) -> LoginRecord {
        LoginRecord {
            error: Some(error.into()),
            failure: Some(kind),
            failures_in_row,
        }
    }

    fn signed_in(error: Option<&str>) -> LoginRecord {
        LoginRecord {
            error: error.map(str::to_string),
            failure: None,
            failures_in_row: 0,
        }
    }

    #[test]
    fn the_operator_hears_of_every_streak_of_two_or_more_each_run() {
        let a = account(12, CruiseLine::Princess, 2, Some(BLOCKED_ERR));
        assert_eq!(
            operator_note(
                &account(12, CruiseLine::Princess, 0, None),
                &failed(Blocked, 1, BLOCKED_ERR)
            ),
            None
        );
        for n in [2, 3, 9] {
            let Some(OperatorNote::Failing(f)) =
                operator_note(&a, &failed(Blocked, n, BLOCKED_ERR))
            else {
                panic!("streak {n} not listed");
            };
            assert_eq!(
                f,
                FailingAccount {
                    id: 12,
                    line: CruiseLine::Princess,
                    kind: Blocked,
                    failures_in_row: n,
                    error: BLOCKED_ERR.into(),
                }
            );
        }
    }

    #[test]
    fn the_operator_hears_once_when_a_streak_of_two_or_more_ends() {
        let after =
            |failures_before| account(12, CruiseLine::Princess, failures_before, Some(BLOCKED_ERR));
        assert_eq!(
            operator_note(&after(3), &signed_in(None)),
            Some(OperatorNote::Recovered(
                "✅ account 12 · Princess signs in again after 3 failures in a row (blocked)."
                    .into()
            ))
        );
        // Signed in but no booking ends a streak too.
        let no_booking = Some(royaltracker_core::PRINCESS_NO_BOOKING_MSG);
        assert!(matches!(
            operator_note(&after(2), &signed_in(no_booking)),
            Some(OperatorNote::Recovered(_))
        ));
        // A single failure, or none, was never reported, so its end isn't either.
        assert_eq!(operator_note(&after(1), &signed_in(None)), None);
        assert_eq!(operator_note(&after(0), &signed_in(None)), None);
        assert_eq!(
            recovered_line(15, CruiseLine::Rcg, 2, None),
            "✅ account 15 · Royal Caribbean & Celebrity signs in again after 2 failures in a row."
        );
    }

    #[test]
    fn admin_summary_lists_each_failing_account() {
        assert_eq!(admin_summary(&[]), None);
        let rcg_err = r#"royal: login: status 401: {"error":"invalid_grant"}; celebrity: login: status 401: {"error":"invalid_grant"}"#;
        let failing = [
            FailingAccount {
                id: 12,
                line: CruiseLine::Princess,
                kind: Blocked,
                failures_in_row: 3,
                error: BLOCKED_ERR.into(),
            },
            FailingAccount {
                id: 15,
                line: CruiseLine::Rcg,
                kind: Rejected,
                failures_in_row: 2,
                error: rcg_err.into(),
            },
        ];
        assert_eq!(
            admin_summary(&failing).unwrap(),
            format!(
                "⚠️ Sign-in failing on 2 accounts (2+ in a row):\n\
                 • account 12 · Princess · blocked · 3 in a row · {BLOCKED_ERR}\n\
                 • account 15 · Royal Caribbean & Celebrity · rejected · 2 in a row · {rcg_err}"
            )
        );
        assert!(admin_summary(&failing[..1])
            .unwrap()
            .starts_with("⚠️ Sign-in failing on 1 account (2+ in a row):\n"));
    }

    #[test]
    fn admin_summary_names_no_one() {
        let a = account(12, CruiseLine::Rcg, 2, Some("x"));
        let error = r#"royal: login: status 401: {"error":"no account JANE.DOE@example.com","help":"write to help@royalcaribbean.com"}"#;
        let Some(OperatorNote::Failing(f)) = operator_note(&a, &failed(Rejected, 3, error)) else {
            panic!("not listed");
        };
        let text = admin_summary(&[f]).unwrap();
        for leaked in ["jane", "JANE", "example.com", "royalcaribbean.com", "@"] {
            assert!(!text.contains(leaked), "{leaked:?} in {text}");
        }
        assert!(
            text.contains("no account <login>") && text.contains("write to <email>"),
            "{text}"
        );
        assert!(text.contains("account 12 · Royal Caribbean & Celebrity · rejected · 3 in a row"));

        // A Princess login id isn't email-shaped: it goes by name.
        assert_eq!(
            for_operator(r#"status 401: {"loginId":"jdoe1234"}"#, "JDOE1234"),
            r#"status 401: {"loginId":"<login>"}"#
        );
        // What the operator needs survives.
        assert_eq!(
            for_operator(BLOCKED_ERR, "jane.doe@example.com"),
            BLOCKED_ERR
        );
    }

    #[test]
    fn emails_are_redacted() {
        assert_eq!(redact_emails("a b@c.d e"), "a <email> e");
        assert_eq!(
            redact_emails(r#""first.last+tag@mail.example.co.uk","#),
            r#""<email>","#
        );
        // Cut off at the 200-char cap: still redacted.
        assert_eq!(
            redact_emails(r#"{"user":"jane.doe@exa"#),
            r#"{"user":"<email>"#
        );
        // Not an address: an `@` with nothing on one side.
        assert_eq!(
            redact_emails("a @ b, trailing@, @lead"),
            "a @ b, trailing@, @lead"
        );
        assert_eq!(redact_emails("<b>café@hôte.fr</b>"), "<b><email></b>");
    }
}
