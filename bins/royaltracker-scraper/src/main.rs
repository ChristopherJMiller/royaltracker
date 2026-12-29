use anyhow::{Context, Result};
use royaltracker_api::princess::PrincessGuestClient;
use royaltracker_api::{
    CruiseClient, PacingConfig, PublicClient, PublicClientConfig, DEFAULT_USER_AGENT,
};
use royaltracker_config::{Config, PacingSettings};
use royaltracker_core::princess::PRINCESS_NO_BOOKING_MSG;
use royaltracker_core::{
    apply_order_reads, discover_account, read_account_orders, run_public_sweep, run_scrape_cycle,
    sleep_with_jitter, unread_bookings, AccountDiscovery, PublicSweepConfig,
};
use royaltracker_crypto::Cipher;
use royaltracker_notify::{Dispatcher, Notifier, WebPushChannel};
use royaltracker_storage::{connect, ActiveAccount, DefaultRepo, PriceRepo};
use royaltracker_telegram::bot;
use royaltracker_types::{Booking, Brand, CruiseLine};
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
        match discover_for_account(&repo, &cipher, &dispatcher, &cfg.rcg_basic_auth_b64, active)
            .await
        {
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
                // `active` was read before this run recorded its outcome, so
                // its `last_login_error` is the previous run's.
                let notice = login_failure_notice(
                    active.account.line,
                    active.account.last_login_error.as_deref(),
                    &e.to_string(),
                );
                match notice {
                    Some(text) => {
                        let _ = royaltracker_telegram::send_text(
                            &bot,
                            active.user.telegram_chat_id,
                            text,
                        )
                        .await;
                    }
                    None => info!(
                        account = active.account.id,
                        "first failed sign-in in a row; not telling the user yet"
                    ),
                }
            }
        }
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

async fn discover_for_account(
    repo: &DefaultRepo,
    cipher: &Cipher,
    notifier: &dyn Notifier,
    basic_auth_b64: &str,
    active: &ActiveAccount,
) -> anyhow::Result<AccountDiscovery> {
    let password_bytes =
        cipher.decrypt(&active.account.password_nonce, &active.account.password_ct)?;
    let password = String::from_utf8(password_bytes)?;

    // Pass the notifier so cabin assignments/reassignments detected during
    // discovery are pushed to the reservation's subscribers.
    let d = discover_account(
        repo as &dyn PriceRepo,
        basic_auth_b64,
        &active.user,
        &active.account,
        &password,
        Some(notifier),
    )
    .await?;

    info!(
        account = active.account.id,
        persisted = d.report.persisted,
        logins_ok = d.report.logins_ok,
        brands_authenticated = d.rcg_clients.len(),
        "bookings discovered+persisted"
    );

    Ok(d)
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

/// The Telegram text for an account whose sign-in failed this run, or `None`
/// to stay quiet. `previous_error` is the account's `last_login_error` as it
/// stood before this run.
///
/// One failure is often the cruise line's own blip: Princess refused both
/// accounts once on 2026-12-12 and took them four hours later. So the user
/// hears about it only when the previous run failed too, and daily after that
/// until it works again.
fn login_failure_notice(
    line: CruiseLine,
    previous_error: Option<&str>,
    error: &str,
) -> Option<String> {
    const ERROR_MAX: usize = 120;
    // Signed in but found no booking: not a failed sign-in.
    let failed_before = previous_error.is_some_and(|e| e != PRINCESS_NO_BOOKING_MSG);
    if !failed_before {
        return None;
    }
    let error = match error.char_indices().nth(ERROR_MAX) {
        Some((cut, _)) => format!("{}…", &error[..cut]),
        None => error.to_string(),
    };
    // Princess prices come from the guest client, not the account. RCG
    // pricing can need it, and fails the Job (and pages) when it does.
    let prices = match line {
        CruiseLine::Princess => " Price checks carry on as usual.",
        CruiseLine::Rcg => "",
    };
    Some(format!(
        "⚠️ Couldn't sign in to your {} account on the last two daily checks ({error}).{prices} \
         New or changed bookings on it won't show up until sign-in works. If you changed the \
         password, re-link the account in the Mini App.",
        line.label()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ERR: &str = r#"status 401: {"status":401,"error":"Unauthorized"}"#;

    #[test]
    fn first_failure_stays_quiet() {
        assert_eq!(login_failure_notice(CruiseLine::Princess, None, ERR), None);
        assert_eq!(login_failure_notice(CruiseLine::Rcg, None, ERR), None);
    }

    #[test]
    fn no_booking_last_time_is_not_a_failure() {
        let prev = Some(PRINCESS_NO_BOOKING_MSG);
        assert_eq!(login_failure_notice(CruiseLine::Princess, prev, ERR), None);
    }

    #[test]
    fn second_failure_in_a_row_tells_the_user() {
        let msg =
            login_failure_notice(CruiseLine::Princess, Some("status 401"), ERR).expect("notice");
        assert!(msg.contains("Princess"), "{msg}");
        assert!(msg.contains("last two daily checks"), "{msg}");
        assert!(msg.contains("401"), "{msg}");
        assert!(!msg.contains("price check failed"), "{msg}");
    }

    #[test]
    fn princess_notice_says_prices_still_checked_but_rcg_does_not() {
        // Princess prices come from the guest client, so they don't need the
        // account; RCG pricing can need it.
        let p = login_failure_notice(CruiseLine::Princess, Some("x"), ERR).unwrap();
        let r = login_failure_notice(CruiseLine::Rcg, Some("x"), ERR).unwrap();
        assert!(p.contains("Price checks carry on as usual"), "{p}");
        assert!(!r.contains("Price checks carry on"), "{r}");
        assert!(r.contains("Royal Caribbean & Celebrity"), "{r}");
    }

    #[test]
    fn long_errors_are_shortened() {
        let long = "x".repeat(500);
        let msg = login_failure_notice(CruiseLine::Princess, Some("x"), &long).unwrap();
        assert!(msg.len() < 400, "{} chars: {msg}", msg.len());
        assert!(msg.contains('…'), "{msg}");
    }
}
