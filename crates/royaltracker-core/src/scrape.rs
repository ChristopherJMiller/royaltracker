use crate::princess::PrincessPriceCache;
use chrono::{NaiveDate, Utc};
use royaltracker_api::princess::PrincessGuestClient;
use royaltracker_api::{CruiseClient, ProductPrice};
use royaltracker_notify::{Notifier, NotifyTarget, PaidComparison, PriceDropAlert, TextAlert};
use royaltracker_storage::{CatalogEntry, PriceRepo};
use royaltracker_types::{
    format_money, BookedItem, Booking, Brand, Diff, PaidUnit, PriceSnapshot, WatchedProduct,
};
use std::collections::{HashMap, HashSet};
use tracing::{info, warn};

use crate::booked::{
    paid_status, round2, savings_breakdown, should_alert_below_paid, today_total, PaidStatus,
};
use crate::diff::detect_diff;
use crate::stock::{stock_alert, stock_alert_text};

/// How a watch's fresh price is judged.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PaidDecision {
    /// Not a booked item alerting on what was paid: the watch's own alert.
    Regular,
    /// No alert this run.
    Skip,
    /// The cabin's total today, now worth a "cheaper than you paid" alert.
    Alert { total: f64 },
}

/// A watch alerting below what was paid only alerts from orders read fresh
/// this run, so a failed order read can't compare against a stale price.
fn paid_decision(
    w: &WatchedProduct,
    item: Option<&BookedItem>,
    fresh: bool,
    current: &PriceSnapshot,
) -> PaidDecision {
    let (true, Some(item)) = (w.alert_on_paid, item) else {
        return PaidDecision::Regular;
    };
    if !fresh {
        return PaidDecision::Skip;
    }
    let Some(total) = today_total(item, current.adult_promo_price, current.child_promo_price)
    else {
        return PaidDecision::Skip;
    };
    if should_alert_below_paid(item, total) {
        PaidDecision::Alert { total }
    } else {
        PaidDecision::Skip
    }
}

/// The owned labels behind a [`PaidComparison`]: per person when everyone
/// paid the same, otherwise the cabin's totals.
struct PaidStrings {
    now_label: String,
    paid_label: String,
    unit: Option<&'static str>,
    group: Option<u32>,
    savings_label: String,
    breakdown: Option<String>,
}

impl PaidStrings {
    fn comparison(&self) -> PaidComparison<'_> {
        PaidComparison {
            now_label: &self.now_label,
            paid_label: &self.paid_label,
            unit: self.unit,
            group: self.group,
            savings_label: &self.savings_label,
            breakdown: self.breakdown.as_deref(),
        }
    }
}

fn paid_strings(
    item: &BookedItem,
    total: f64,
    nights: Option<i32>,
    currency: Option<&str>,
) -> PaidStrings {
    let guests = item.adults + item.children;
    let (now_label, paid_label, group) = match item.paid_each {
        Some(each) => (
            format_money(round2(total / f64::from(guests)), currency),
            format_money(each, currency),
            None,
        ),
        None => (
            format_money(total, currency),
            format_money(item.paid_total, currency),
            Some(guests),
        ),
    };
    let savings = match paid_status(item, total, nights) {
        PaidStatus::Cheaper { savings } => savings,
        PaidStatus::Same | PaidStatus::PaidLess => 0.0,
    };
    PaidStrings {
        now_label,
        paid_label,
        unit: match item.unit {
            PaidUnit::Day => Some("per day"),
            PaidUnit::Night => Some("per night"),
            PaidUnit::Each => None,
        },
        group,
        savings_label: format_money(savings, currency),
        breakdown: savings_breakdown(item, total, nights),
    }
}

pub struct ScrapeOutcome {
    pub snapshots_written: usize,
    pub diffs_detected: usize,
    pub diffs_notified: usize,
    /// Watches not fetched because their booking has sailed.
    pub skipped_departed: usize,
    /// RCG watches not fetched because no account authenticated for their
    /// brand this run. Non-zero means prices went uncollected.
    pub skipped_no_client: usize,
    /// "Back in stock" / "selling out" messages delivered (one per chat).
    pub stock_alerts_sent: usize,
}

/// One scrape pass over all active watched products.
///
/// Deduplicated by reservation: each watched product is fetched **once** per
/// cycle regardless of how many users subscribe to the underlying booking.
/// When a price drop is detected, the alert is fanned out to every subscriber
/// (their telegram chat id) of that reservation.
///
/// `clients_by_brand` is the pool of authenticated clients to use for price
/// fetches — typically one per brand, sourced from any user's discovery
/// login. A watched product whose booking's brand has no client in the pool
/// is skipped with a warning. Watches on bookings that have sailed (as of
/// `today`, UTC) are skipped without a fetch.
///
/// A watch alerting below what was paid compares with its booked item, and
/// only for reservations in `fresh_orders` (orders read this run).
#[allow(clippy::too_many_arguments)]
pub async fn run_scrape_cycle(
    clients_by_brand: &HashMap<Brand, CruiseClient>,
    princess: Option<&PrincessGuestClient>,
    repo: &(dyn PriceRepo),
    notifier: &dyn Notifier,
    watched: &[WatchedProduct],
    bookings_by_res: &HashMap<String, Booking>,
    today: NaiveDate,
    fresh_orders: &HashSet<String>,
) -> ScrapeOutcome {
    let mut snapshots_written = 0;
    let mut diffs_detected = 0;
    let mut diffs_notified = 0;
    let mut diffs_to_mark: Vec<i64> = Vec::new();
    let mut skipped_no_client = 0;
    let mut stock_alerts_sent = 0;
    let (watched, skipped_departed) = watches_to_price(watched, bookings_by_res, today);
    if skipped_departed > 0 {
        info!(
            skipped_departed,
            "skipping watches on bookings that have sailed"
        );
    }

    // Pre-load the catalog cache so diff messages can include MSRP. Keyed by
    // (reservation_id, product_code). One DB query per unique reservation
    // referenced by an active watch.
    let mut catalog_index: HashMap<(String, String), CatalogEntry> = HashMap::new();
    // What each cabin paid, for watches alerting below it. Same keying.
    let mut booked_index: HashMap<(String, String), BookedItem> = HashMap::new();
    let mut loaded_reservations: HashSet<String> = Default::default();
    for w in &watched {
        if loaded_reservations.insert(w.reservation_id.clone()) {
            if let Ok(entries) = repo.list_catalog_by_reservation(&w.reservation_id).await {
                for e in entries {
                    catalog_index.insert((e.reservation_id.clone(), e.product_code.clone()), e);
                }
            }
            match repo.list_booked_items(&w.reservation_id).await {
                Ok(items) => {
                    for it in items {
                        booked_index
                            .insert((it.reservation_id.clone(), it.product_code.clone()), it);
                    }
                }
                Err(e) => warn!(error = %e, "list_booked_items failed"),
            }
        }
    }

    // Cache subscriber lookups per reservation so a booking with many
    // watched products only hits the join once.
    let mut subscribers_cache: HashMap<String, Vec<i64>> = HashMap::new();
    let mut princess_cache = PrincessPriceCache::default();

    for w in watched {
        let Some(booking) = bookings_by_res.get(&w.reservation_id) else {
            warn!(
                watched_id = w.id,
                reservation = %w.reservation_id,
                "no booking row; skipping"
            );
            continue;
        };

        // The unit comes from the live Princess product; RCG falls back to the
        // catalog entry's unit (below).
        let (current, live_unit) = if booking.brand == Brand::Princess {
            // Princess never uses the RCG client pool.
            let Some(pc) = princess else {
                warn!(watched_id = w.id, "no Princess client; skipping");
                continue;
            };
            let Some(voyage) = booking.voyage_code.as_deref() else {
                warn!(
                    watched_id = w.id,
                    "Princess booking has no voyage_code; skipping"
                );
                continue;
            };
            let currency = booking.currency.as_deref().unwrap_or("USD");
            let products = match princess_cache.products(pc, voyage, currency).await {
                Ok(p) => p,
                Err(e) => {
                    warn!(error = %e, watched_id = w.id, "princess product fetch failed");
                    continue;
                }
            };
            let Some(product) = products.get(&w.product_code) else {
                warn!(watched_id = w.id, product = %w.product_code, "product not in Princess catalog; skipping");
                continue;
            };
            let snap = PriceSnapshot {
                watched_id: w.id,
                fetched_at: Utc::now(),
                adult_promo_price: product.promo_dollars(),
                child_promo_price: product.child_cents.map(|c| c as f64 / 100.0),
                raw_response: serde_json::to_value(product).unwrap_or(serde_json::Value::Null),
            };
            (snap, product.unit_label.clone())
        } else {
            let Some(api) = clients_by_brand.get(&booking.brand) else {
                warn!(
                    watched_id = w.id,
                    brand = %booking.brand,
                    "no authenticated client for brand; skipping"
                );
                skipped_no_client += 1;
                continue;
            };

            let Some(passenger_id) = booking.passenger_id.as_deref() else {
                warn!(watched_id = w.id, "booking has no passenger_id; skipping");
                continue;
            };

            let price = match api
                .fetch_product_price(
                    &booking.ship_code,
                    &w.category_prefix,
                    &w.product_code,
                    &w.reservation_id,
                    passenger_id,
                    booking.sail_date,
                )
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    warn!(error = %e, watched_id = w.id, "product fetch failed");
                    continue;
                }
            };
            (into_snapshot(w.id, &price), None)
        };

        let previous = repo.latest_snapshot(w.id).await.ok().flatten();
        if let Err(e) = repo.insert_snapshot(&current).await {
            warn!(error = %e, watched_id = w.id, "snapshot insert failed");
            continue;
        }
        snapshots_written += 1;

        let key = (w.reservation_id.clone(), w.product_code.clone());
        let item = booked_index.get(&key);
        let label = w.label.clone().unwrap_or_else(|| w.product_code.clone());
        let catalog_entry = catalog_index.get(&key);
        let unit_label = live_unit
            .as_deref()
            .or_else(|| catalog_entry.and_then(|e| e.unit_label.as_deref()));
        let itinerary = itinerary_label(booking);

        // Stock alerts go out on their own, whatever the price did.
        if let Some(alert) = stock_alert(previous.as_ref(), &current, item.is_some()) {
            let price = current.adult_promo_price.map(|p| {
                let money = format_money(p, booking.currency.as_deref());
                match unit_label.map(str::trim).filter(|u| !u.is_empty()) {
                    Some(u) => format!("{money} {u}"),
                    None => money,
                }
            });
            let (headline, text) = stock_alert_text(&alert, &label, &itinerary, price.as_deref());
            info!(watched_id = w.id, %headline, "stock alert");
            let text_alert = TextAlert {
                title: &headline,
                body: &text,
                manage_url: None,
            };
            for chat_id in subscribers(repo, &mut subscribers_cache, &w.reservation_id).await {
                match notifier
                    .notify_text(&NotifyTarget::Telegram { chat_id }, &text_alert)
                    .await
                {
                    Ok(()) => stock_alerts_sent += 1,
                    Err(e) => warn!(error = %e, chat_id, "stock alert send failed"),
                }
            }
        }

        let fresh = fresh_orders.contains(&w.reservation_id);
        let (diff, paid) = match (paid_decision(w, item, fresh, &current), item) {
            (PaidDecision::Skip, _) => continue,
            (PaidDecision::Alert { total }, Some(item)) => (
                Diff::from_prices(w.id, item.paid_total, total),
                Some((
                    item,
                    total,
                    paid_strings(item, total, booking.nights, booking.currency.as_deref()),
                )),
            ),
            _ => match detect_diff(w, previous.as_ref(), &current) {
                Some(d) => (d, None),
                None => continue,
            },
        };

        let diff_id = match repo.insert_diff(&diff).await {
            Ok(id) => id,
            Err(e) => {
                warn!(error = %e, watched_id = w.id, "diff insert failed");
                continue;
            }
        };
        diffs_detected += 1;

        let chat_ids = subscribers(repo, &mut subscribers_cache, &w.reservation_id).await;

        if chat_ids.is_empty() {
            warn!(
                watched_id = w.id,
                reservation = %w.reservation_id,
                "diff detected but no active subscribers to notify"
            );
            // Still mark notified so we don't re-process this diff forever.
            diffs_to_mark.push(diff_id);
            if let Some((item, total, _)) = &paid {
                record_paid_alert(repo, item, *total).await;
            }
            continue;
        }

        let msrp_label = catalog_entry.and_then(|e| e.base_price_label.as_deref());
        let alert = PriceDropAlert {
            label: &label,
            diff: &diff,
            msrp_label,
            itinerary: Some(&itinerary),
            manage_url: None,
            currency: booking.currency.as_deref(),
            unit_label,
            paid: paid.as_ref().map(|(_, _, s)| s.comparison()),
        };

        let mut any_sent = false;
        for chat_id in chat_ids {
            let target = NotifyTarget::Telegram { chat_id };
            match notifier.notify_price_drop(&target, &alert).await {
                Ok(()) => {
                    diffs_notified += 1;
                    any_sent = true;
                }
                Err(e) => warn!(error = %e, chat_id, "notify send failed"),
            }
        }
        if any_sent {
            diffs_to_mark.push(diff_id);
            if let Some((item, total, _)) = &paid {
                record_paid_alert(repo, item, *total).await;
            }
        }
    }

    if !diffs_to_mark.is_empty() {
        if let Err(e) = repo.mark_notified(&diffs_to_mark).await {
            warn!(error = %e, "mark_notified failed");
        }
    }

    info!(
        snapshots_written,
        diffs_detected, diffs_notified, "scrape cycle complete"
    );
    ScrapeOutcome {
        snapshots_written,
        diffs_detected,
        diffs_notified,
        skipped_departed,
        skipped_no_client,
        stock_alerts_sent,
    }
}

/// Telegram chats subscribed to a reservation, looked up once per run.
async fn subscribers(
    repo: &dyn PriceRepo,
    cache: &mut HashMap<String, Vec<i64>>,
    reservation_id: &str,
) -> Vec<i64> {
    if let Some(ids) = cache.get(reservation_id) {
        return ids.clone();
    }
    let ids: Vec<i64> = repo
        .list_subscribers_for_reservation(reservation_id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.telegram_chat_id)
        .collect();
    cache.insert(reservation_id.to_owned(), ids.clone());
    ids
}

/// The watches still worth pricing, plus how many were dropped because their
/// booking has sailed. A watch with no booking row is kept so the loop logs it.
fn watches_to_price<'a>(
    watched: &'a [WatchedProduct],
    bookings_by_res: &HashMap<String, Booking>,
    today: NaiveDate,
) -> (Vec<&'a WatchedProduct>, usize) {
    let (live, departed): (Vec<_>, Vec<_>) = watched.iter().partition(|w| {
        bookings_by_res
            .get(&w.reservation_id)
            .is_none_or(|b| !b.has_departed(today))
    });
    (live, departed.len())
}

/// Human label for the sailing a price alert belongs to, e.g.
/// "Wonder of the Seas · 3 nights · Sep 4, 2026 · cabin 9434". Prefers the
/// recovered GTY cabin when we have one, otherwise the displayed stateroom
/// (rendered as "GTY" while unassigned).
fn itinerary_label(b: &Booking) -> String {
    let ship = royaltracker_types::ship_name(b.brand, &b.ship_code).unwrap_or(b.ship_code.as_str());
    let mut s = ship.to_string();
    if let Some(n) = b.nights {
        s.push_str(&format!(" · {n} night{}", if n == 1 { "" } else { "s" }));
    }
    s.push_str(&format!(" · {}", b.sail_date.format("%b %-d, %Y")));
    // Prefer the recovered GTY cabin, else the displayed room (skip bare "GTY").
    let effective_cabin = b
        .assigned_stateroom
        .as_deref()
        .or_else(|| b.stateroom.as_deref().filter(|r| *r != "GTY"));
    if let Some(cabin) = effective_cabin {
        // "?" = the last room we saw before Royal started hiding it.
        let suffix = if b.assigned_stateroom.is_none() {
            ""
        } else if b.is_gty() && b.assigned_hidden_since.is_some() {
            "?"
        } else {
            " (assigned)"
        };
        s.push_str(&format!(" · cabin {cabin}{suffix}"));
        if let Some(deck) = royaltracker_types::deck_of_cabin(cabin) {
            s.push_str(&format!(" · deck {deck}"));
        } else if let Some(name) = &b.deck_name {
            s.push_str(&format!(" · {name} deck"));
        }
    } else if b.stateroom.as_deref() == Some("GTY") {
        s.push_str(" · GTY");
    }
    s
}

/// Remember today's total so the next "cheaper than you paid" alert needs a
/// further drop.
async fn record_paid_alert(repo: &dyn PriceRepo, item: &BookedItem, total: f64) {
    if let Err(e) = repo
        .set_booked_last_alert(&item.reservation_id, &item.product_code, total)
        .await
    {
        warn!(error = %e, "set_booked_last_alert failed");
    }
}
fn into_snapshot(watched_id: i64, p: &ProductPrice) -> PriceSnapshot {
    PriceSnapshot {
        watched_id,
        fetched_at: Utc::now(),
        adult_promo_price: p.adult_price(),
        child_promo_price: p.child_price(),
        raw_response: p.raw.clone(),
    }
}

// Silence the unused-import warning if Diff is not used directly.
#[allow(dead_code)]
fn _diff_compile_check(d: Diff) -> Diff {
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use royaltracker_types::AlertMode;

    fn watch(id: i64, res: &str) -> WatchedProduct {
        WatchedProduct {
            id,
            reservation_id: res.into(),
            category_prefix: "pkg".into(),
            product_code: format!("P{id}"),
            label: None,
            active: true,
            alert_mode: AlertMode::AnyDrop,
            alert_threshold: None,
            alert_on_paid: false,
        }
    }

    fn booking(res: &str, sail: NaiveDate) -> Booking {
        Booking {
            reservation_id: res.into(),
            brand: Brand::Royal,
            account_id: "a".into(),
            ship_code: "ST".into(),
            sail_date: sail,
            passenger_id: None,
            nights: Some(7),
            package_code: None,
            stateroom: None,
            assigned_stateroom: None,
            assigned_hidden_since: None,
            voyage_code: None,
            currency: None,
            deck_name: None,
            cabin_category: None,
        }
    }

    #[test]
    fn sailed_bookings_are_not_priced() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 26).unwrap();
        let bookings: HashMap<String, Booking> = [
            booking("1111111", NaiveDate::from_ymd_opt(2026, 9, 4).unwrap()),
            booking("2222222", today),
            booking("3333333", NaiveDate::from_ymd_opt(2027, 2, 7).unwrap()),
        ]
        .into_iter()
        .map(|b| (b.reservation_id.clone(), b))
        .collect();
        let watched = vec![
            watch(1, "1111111"),
            watch(2, "2222222"),
            watch(3, "3333333"),
            watch(4, "3333333"),
            watch(5, "9999999"),
        ];
        let (live, skipped) = watches_to_price(&watched, &bookings, today);
        assert_eq!(skipped, 2);
        // Upcoming watches stay, and an orphan watch is kept so the loop logs it.
        assert_eq!(live.iter().map(|w| w.id).collect::<Vec<_>>(), vec![3, 4, 5]);
    }

    #[test]
    fn alert_label_names_a_princess_deck() {
        let mut b = booking("AB12CD", NaiveDate::from_ymd_opt(2027, 3, 1).unwrap());
        b.brand = Brand::Princess;
        b.ship_code = "XP".into();
        b.stateroom = Some("D123".into());
        b.deck_name = Some("Dolphin".into());
        assert_eq!(
            itinerary_label(&b),
            "Discovery Princess · 7 nights · Mar 1, 2027 · cabin D123 · Dolphin deck"
        );
        b.brand = Brand::Royal;
        b.ship_code = "ST".into();
        b.stateroom = Some("9434".into());
        assert!(
            itinerary_label(&b).ends_with("· cabin 9434 · deck 9"),
            "a numbered deck wins"
        );
    }

    #[test]
    fn alert_label_marks_a_hidden_gty_room() {
        let mut b = booking("3333333", NaiveDate::from_ymd_opt(2027, 3, 1).unwrap());
        b.stateroom = Some("GTY".into());
        b.assigned_stateroom = Some("9434".into());
        assert!(itinerary_label(&b).ends_with("· cabin 9434 (assigned) · deck 9"));
        b.assigned_hidden_since = NaiveDate::from_ymd_opt(2026, 11, 4);
        assert!(
            itinerary_label(&b).ends_with("· cabin 9434? · deck 9"),
            "{}",
            itinerary_label(&b)
        );
    }
}

#[cfg(test)]
mod paid_tests {
    use super::*;
    use royaltracker_types::{AlertMode, BookedItem, PaidUnit};

    fn watch(on_paid: bool) -> WatchedProduct {
        WatchedProduct {
            id: 1,
            reservation_id: "R".into(),
            category_prefix: "beverage".into(),
            product_code: "P1".into(),
            label: None,
            active: true,
            alert_mode: AlertMode::AnyDrop,
            alert_threshold: None,
            alert_on_paid: on_paid,
        }
    }

    fn snap(adult: Option<f64>) -> PriceSnapshot {
        PriceSnapshot {
            watched_id: 1,
            fetched_at: Utc::now(),
            adult_promo_price: adult,
            child_promo_price: None,
            raw_response: serde_json::Value::Null,
        }
    }

    fn booked(last_alert_total: Option<f64>) -> BookedItem {
        BookedItem {
            reservation_id: "R".into(),
            category_prefix: "beverage".into(),
            product_code: "P1".into(),
            title: "Deluxe Beverage Package".into(),
            unit: PaidUnit::Day,
            adults: 2,
            children: 0,
            paid_total: 145.98,
            paid_each: Some(72.99),
            currency: None,
            last_alert_total,
            orders_read_at: Utc::now(),
        }
    }

    #[test]
    fn paid_decision_rules() {
        let item = booked(None);
        let now = snap(Some(68.99));
        assert_eq!(
            paid_decision(&watch(false), Some(&item), true, &now),
            PaidDecision::Regular
        );
        assert_eq!(
            paid_decision(&watch(true), None, true, &now),
            PaidDecision::Regular
        );
        assert_eq!(
            paid_decision(&watch(true), Some(&item), false, &now),
            PaidDecision::Skip
        );
        assert_eq!(
            paid_decision(&watch(true), Some(&item), true, &now),
            PaidDecision::Alert { total: 137.98 }
        );
        assert_eq!(
            paid_decision(&watch(true), Some(&booked(Some(137.98))), true, &now),
            PaidDecision::Skip
        );
        assert_eq!(
            paid_decision(&watch(true), Some(&item), true, &snap(None)),
            PaidDecision::Skip
        );
    }

    #[test]
    fn paid_comparison_labels() {
        let item = booked(None);
        let s = paid_strings(&item, 137.98, Some(7), None);
        assert_eq!(s.now_label, "$68.99");
        assert_eq!(s.paid_label, "$72.99");
        assert_eq!(s.unit, Some("per day"));
        assert_eq!(s.group, None);
        assert_eq!(s.savings_label, "$56.00");
        assert_eq!(s.breakdown.as_deref(), Some("2 guests × 7 days × $4.00"));

        let pair = BookedItem {
            paid_total: 145.98,
            paid_each: None,
            ..booked(None)
        };
        let s = paid_strings(&pair, 137.98, Some(7), None);
        assert_eq!(
            (s.now_label.as_str(), s.paid_label.as_str(), s.group),
            ("$137.98", "$145.98", Some(2))
        );
    }
}
