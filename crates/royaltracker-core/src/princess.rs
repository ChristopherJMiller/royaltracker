//! Princess account discovery: one sign-in, every upcoming booking it finds,
//! persisted.
//!
//! The sign-in goes through the Princess app's service (OceanNow) first, as
//! the website sits behind bot protection that has refused it since
//! 2026-12-28. The website is tried only when the app route fails for a
//! reason other than refused credentials, so a wrong password costs one
//! attempt, not two.

use crate::bookings::DiscoveryReport;
use royaltracker_api::princess::{
    PrincessAccountClient, PrincessAppBooking, PrincessAppClient, PrincessBookingContext,
    PrincessGuestClient,
};
use royaltracker_api::{ApiError, LoginFailureKind, PublicFetch, PublicProduct};
use royaltracker_storage::{PriceRepo, SailingKey};
use royaltracker_types::{Booking, Brand, CruiseAccount, User};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::warn;

pub const PRINCESS_NO_BOOKING_MSG: &str =
    "Signed in to Princess, but couldn't open a booking — multi-booking accounts aren't supported yet.";

/// The currency a Princess booking is priced in when nothing names one: the
/// app route doesn't, and most Princess bookings are in US dollars.
const DEFAULT_CURRENCY: &str = "USD";

/// What a Princess sign-in found.
#[derive(Debug)]
pub enum PrincessSignIn {
    /// The app route: every upcoming Princess booking on the account.
    App(Vec<PrincessAppBooking>),
    /// The website route: the one booking its session opens on, if any.
    Web(Option<PrincessBookingContext>),
}

/// Sign in to Princess: the app route, then the website when the app route
/// failed for any reason but refused credentials. When both fail the error
/// names both, `app: login: …; web: login: …`, which classifies like RCG's
/// per-brand errors.
pub async fn princess_sign_in(login: &str, password: &str) -> anyhow::Result<PrincessSignIn> {
    let today = chrono::Utc::now().date_naive();
    // One client per call: a cookie jar must not be shared across accounts.
    let app = match PrincessAppClient::new()?
        .bookings(login, password, today)
        .await
    {
        Ok(found) => return Ok(PrincessSignIn::App(found)),
        Err(e) => e,
    };
    if app.login_failure_kind() == LoginFailureKind::Rejected {
        return Err(app.into());
    }
    warn!(error = %app, "princess app sign-in failed; trying the website");
    match PrincessAccountClient::new()?
        .login_and_context(login, password)
        .await
    {
        Ok(ctx) => Ok(PrincessSignIn::Web(ctx)),
        Err(web) => Err(anyhow::anyhow!("app: login: {app}; web: login: {web}")),
    }
}

/// Map a Princess booking context to a `Booking`: tracking fields plus the cabin
/// when `booking/summary` reported one.
pub fn booking_from_context(ctx: &PrincessBookingContext, account_id: i64) -> Booking {
    Booking {
        reservation_id: ctx.booking_id.clone(),
        brand: Brand::Princess,
        account_id: format!("princess:{account_id}"),
        ship_code: ctx.ship_code.clone(),
        sail_date: ctx.sail_date,
        passenger_id: Some(ctx.pax_id.clone()),
        nights: ctx.nights,
        package_code: None,
        stateroom: ctx.cabin.as_ref().map(|c| c.number.clone()),
        assigned_stateroom: None,
        assigned_hidden_since: None,
        voyage_code: Some(ctx.voyage_code.clone()),
        currency: Some(ctx.currency.clone()),
        deck_name: ctx.cabin.as_ref().and_then(|c| c.deck_name.clone()),
        cabin_category: ctx.cabin.as_ref().and_then(|c| c.category.clone()),
    }
}

/// Whether two ways of writing a cabin name the same one: equal once spaces
/// and case are set aside, or, when one has no deck letter, equal digits
/// (`123` and `D123`; never `C123` and `D123`).
fn same_cabin(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_uppercase())
            .collect()
    };
    let (a, b) = (norm(a), norm(b));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let digits = |s: &str| -> String { s.chars().filter(char::is_ascii_digit).collect() };
    let lettered = |s: &str| s.chars().any(|c| c.is_ascii_alphabetic());
    (!lettered(&a) || !lettered(&b)) && !digits(&a).is_empty() && digits(&a) == digits(&b)
}

/// Map an app-route booking to a `Booking`. The app names the room but not
/// its deck or category, and gives no currency or passenger number, so
/// those come from `prior`, the stored record of the same booking (the
/// website's, while it signed in): its cabin is kept while the app names
/// the same room, and dropped with its details when the app names another.
/// `voyage_code` and `currency` are resolved by the caller.
pub fn booking_from_app(
    b: &PrincessAppBooking,
    account_id: i64,
    prior: Option<&Booking>,
    voyage_code: String,
    currency: String,
) -> Booking {
    let known = prior.and_then(|p| p.stateroom.as_deref());
    let keep_cabin = match (b.room.as_deref(), known) {
        (Some(room), Some(known)) => same_cabin(room, known),
        (None, Some(_)) => true,
        _ => false,
    };
    let (stateroom, deck_name, cabin_category) = match prior {
        Some(p) if keep_cabin => (
            p.stateroom.clone(),
            p.deck_name.clone(),
            p.cabin_category.clone(),
        ),
        _ => (b.room.clone(), None, None),
    };
    Booking {
        reservation_id: b.booking_id.clone(),
        brand: Brand::Princess,
        account_id: format!("princess:{account_id}"),
        ship_code: b.ship_code.clone(),
        sail_date: b.sail_date,
        passenger_id: prior.and_then(|p| p.passenger_id.clone()),
        nights: b.nights.or_else(|| prior.and_then(|p| p.nights)),
        package_code: None,
        stateroom,
        assigned_stateroom: None,
        assigned_hidden_since: None,
        voyage_code: Some(voyage_code),
        currency: Some(currency),
        deck_name,
        cabin_category,
    }
}

/// Sign in to Princess once, persist every booking found and subscribe the
/// user to each.
pub async fn discover_princess(
    repo: &dyn PriceRepo,
    user: &User,
    account: &CruiseAccount,
    password: &str,
) -> anyhow::Result<DiscoveryReport> {
    match princess_sign_in(&account.login, password).await? {
        PrincessSignIn::App(found) => persist_app_bookings(repo, user, account, found).await,
        PrincessSignIn::Web(ctx) => persist_context(repo, user, account, ctx).await,
    }
}

pub(crate) async fn persist_context(
    repo: &dyn PriceRepo,
    user: &User,
    account: &CruiseAccount,
    ctx: Option<PrincessBookingContext>,
) -> anyhow::Result<DiscoveryReport> {
    let mut report = DiscoveryReport {
        logins_ok: 1,
        ..Default::default()
    };
    let Some(ctx) = ctx else {
        report.errors.push(PRINCESS_NO_BOOKING_MSG.to_string());
        return Ok(report);
    };
    let booking = booking_from_context(&ctx, account.id);
    match save_booking(repo, user, &booking).await {
        Ok(()) => report.persisted = 1,
        Err(e) => report.errors.push(e),
    }
    Ok(report)
}

pub(crate) async fn persist_app_bookings(
    repo: &dyn PriceRepo,
    user: &User,
    account: &CruiseAccount,
    found: Vec<PrincessAppBooking>,
) -> anyhow::Result<DiscoveryReport> {
    let mut report = DiscoveryReport {
        logins_ok: 1,
        ..Default::default()
    };
    if found.is_empty() {
        report.errors.push(PRINCESS_NO_BOOKING_MSG.to_string());
        return Ok(report);
    }
    let known = match repo.list_bookings_for_user(user.id).await {
        Ok(k) => k,
        Err(e) => {
            // Without them a stored cabin's deck and category would be lost.
            warn!(error = %e, "princess list_bookings_for_user failed");
            report.errors.push(format!("bookings: {e}"));
            return Ok(report);
        }
    };
    for b in &found {
        let prior = known
            .iter()
            .find(|k| k.brand == Brand::Princess && k.reservation_id == b.booking_id);
        let Some(voyage_code) = b
            .voyage_code
            .clone()
            .or_else(|| prior.and_then(|p| p.voyage_code.clone()))
        else {
            warn!(ship = %b.ship_code, sail_date = %b.sail_date, "princess booking voyage code unknown; skipped");
            report.errors.push(format!(
                "voyage code unknown for {} sailing {}",
                b.ship_code, b.sail_date
            ));
            continue;
        };
        let currency = match prior.and_then(|p| p.currency.clone()) {
            Some(c) => c,
            None => sailing_currency(repo, b, &voyage_code)
                .await
                .unwrap_or_else(|| DEFAULT_CURRENCY.to_string()),
        };
        let booking = booking_from_app(b, account.id, prior, voyage_code, currency);
        match save_booking(repo, user, &booking).await {
            Ok(()) => report.persisted += 1,
            Err(e) => report.errors.push(e),
        }
    }
    Ok(report)
}

/// The currency stored on the booking's sailing, if any.
async fn sailing_currency(
    repo: &dyn PriceRepo,
    b: &PrincessAppBooking,
    voyage_code: &str,
) -> Option<String> {
    let key = SailingKey {
        brand: Brand::Princess,
        ship_code: &b.ship_code,
        sail_date: b.sail_date,
        voyage_code: Some(voyage_code),
    };
    match repo.get_sailing(&key).await {
        Ok(s) => s.and_then(|s| s.currency),
        Err(e) => {
            warn!(error = %e, "princess get_sailing failed");
            None
        }
    }
}

/// Upsert the booking's sailing and the booking, and subscribe the user.
/// The error names the step that failed.
async fn save_booking(repo: &dyn PriceRepo, user: &User, booking: &Booking) -> Result<(), String> {
    let key = SailingKey {
        brand: Brand::Princess,
        ship_code: &booking.ship_code,
        sail_date: booking.sail_date,
        voyage_code: booking.voyage_code.as_deref(),
    };
    if let Err(e) = repo.upsert_sailing(&key, booking.currency.as_deref()).await {
        warn!(error = %e, "princess upsert_sailing failed");
        return Err(format!("sailing: {e}"));
    }
    if let Err(e) = repo.upsert_booking(booking).await {
        warn!(error = %e, "princess upsert_booking failed");
        return Err(format!("upsert: {e}"));
    }
    if let Err(e) = repo
        .subscribe_user_to_booking(&booking.reservation_id, user.id)
        .await
    {
        warn!(error = %e, "princess subscribe_user_to_booking failed");
        return Err(format!("subscribe: {e}"));
    }
    Ok(())
}

/// Merge excursions and extras into one map keyed by product code. Excursions
/// win on a (theoretical) code collision.
pub fn merge_products(
    excursions: Vec<PublicProduct>,
    extras: Vec<PublicProduct>,
) -> HashMap<String, PublicProduct> {
    let mut m: HashMap<String, PublicProduct> = HashMap::new();
    for p in extras {
        m.insert(p.product_code.clone(), p);
    }
    for p in excursions {
        m.insert(p.product_code.clone(), p);
    }
    m
}

/// Per-run Princess price cache. Each excursions key (voyage, currency) and
/// each extras key (currency) is attempted at most once per cache instance,
/// whether it succeeds or fails (`None` records a failure).
#[derive(Default)]
pub struct PrincessPriceCache {
    excursions: HashMap<(String, String), Option<Vec<PublicProduct>>>,
    extras: HashMap<String, Option<Vec<PublicProduct>>>,
}

impl PrincessPriceCache {
    /// Returns whatever half succeeded; `Err` only when both failed.
    pub async fn products(
        &mut self,
        client: &PrincessGuestClient,
        voyage_code: &str,
        currency: &str,
    ) -> Result<HashMap<String, PublicProduct>, ApiError> {
        let r = self
            .products_with(
                voyage_code,
                currency,
                || client.fetch_excursions(voyage_code, currency),
                || client.fetch_extras(currency),
            )
            .await;
        r.ok_or_else(|| ApiError::Status {
            status: 502,
            body: format!("Princess fetch failed for {voyage_code}/{currency}"),
        })
    }

    /// Network-free core: fetch closures run at most once per key. `None` when
    /// both halves failed.
    pub(crate) async fn products_with<E, FE, FX, FutE, FutX>(
        &mut self,
        voyage_code: &str,
        currency: &str,
        fetch_ex: FE,
        fetch_extras: FX,
    ) -> Option<HashMap<String, PublicProduct>>
    where
        E: std::fmt::Display,
        FE: FnOnce() -> FutE,
        FX: FnOnce() -> FutX,
        FutE: std::future::Future<Output = Result<Vec<PublicProduct>, E>>,
        FutX: std::future::Future<Output = Result<Vec<PublicProduct>, E>>,
    {
        let ek = (voyage_code.to_string(), currency.to_string());
        if !self.excursions.contains_key(&ek) {
            let r = match fetch_ex().await {
                Ok(v) => Some(v),
                Err(e) => {
                    warn!(error = %e, voyage = voyage_code, currency, "princess excursions fetch failed");
                    None
                }
            };
            self.excursions.insert(ek.clone(), r);
        }
        if !self.extras.contains_key(currency) {
            let r = match fetch_extras().await {
                Ok(v) => Some(v),
                Err(e) => {
                    warn!(error = %e, currency, "princess extras fetch failed");
                    None
                }
            };
            self.extras.insert(currency.to_string(), r);
        }
        let ex = self.excursions[&ek].clone();
        let xt = self.extras[currency].clone();
        if ex.is_none() && xt.is_none() {
            return None;
        }
        Some(merge_products(
            ex.unwrap_or_default(),
            xt.unwrap_or_default(),
        ))
    }

    /// Like [`Self::products`], but the fleet-wide extras come from a shared,
    /// TTL'd cache (web paths). Excursions are still fetched per call.
    pub async fn products_shared(
        &mut self,
        client: &PrincessGuestClient,
        extras: &PrincessExtrasCache,
        voyage_code: &str,
        currency: &str,
    ) -> Result<HashMap<String, PublicProduct>, ApiError> {
        let r = self
            .products_with(
                voyage_code,
                currency,
                || client.fetch_excursions(voyage_code, currency),
                || async {
                    extras
                        .get(client, currency)
                        .await
                        .map(|v| v.as_ref().clone())
                },
            )
            .await;
        r.ok_or_else(|| ApiError::Status {
            status: 502,
            body: format!("Princess fetch failed for {voyage_code}/{currency}"),
        })
    }
}

/// How long shared fleet-wide extras stay fresh.
const EXTRAS_TTL: Duration = Duration::from_secs(6 * 3600);
/// After a failed extras fetch, don't refetch before this.
const EXTRAS_RETRY_AFTER: Duration = Duration::from_secs(15 * 60);

#[derive(Clone)]
enum ExtrasEntry {
    Ok {
        fetched_at: Instant,
        products: Arc<Vec<PublicProduct>>,
    },
    Failed {
        retry_after: Instant,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum ExtrasStep {
    /// Cached and fresh.
    Use,
    /// Absent, expired, or a failure whose retry-after has passed.
    Fetch,
    /// Failed recently: error without fetching.
    Blocked,
}

fn extras_step(entry: Option<&ExtrasEntry>, now: Instant) -> ExtrasStep {
    match entry {
        Some(ExtrasEntry::Ok { fetched_at, .. })
            if now.saturating_duration_since(*fetched_at) < EXTRAS_TTL =>
        {
            ExtrasStep::Use
        }
        Some(ExtrasEntry::Failed { retry_after }) if now < *retry_after => ExtrasStep::Blocked,
        _ => ExtrasStep::Fetch,
    }
}

type ExtrasSlot = Arc<tokio::sync::Mutex<Option<ExtrasEntry>>>;

/// Fleet-wide Princess extras per currency, shared across web requests and
/// fresh for 6 h. A failure is remembered only for 15 min. Concurrent callers
/// for one currency share a single fetch. (The scraper keeps its per-run
/// [`PrincessPriceCache`].)
#[derive(Default)]
pub struct PrincessExtrasCache {
    slots: std::sync::Mutex<HashMap<String, ExtrasSlot>>,
}

impl PrincessExtrasCache {
    fn slot(&self, currency: &str) -> ExtrasSlot {
        let mut m = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        m.entry(currency.to_string()).or_default().clone()
    }

    pub async fn get(
        &self,
        client: &PrincessGuestClient,
        currency: &str,
    ) -> Result<Arc<Vec<PublicProduct>>, ApiError> {
        self.get_with(currency, || client.fetch_extras(currency))
            .await
    }

    pub(crate) async fn get_with<F, Fut>(
        &self,
        currency: &str,
        fetch: F,
    ) -> Result<Arc<Vec<PublicProduct>>, ApiError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<PublicProduct>, ApiError>>,
    {
        let slot = self.slot(currency);
        let mut entry = slot.lock().await;
        match (extras_step(entry.as_ref(), Instant::now()), entry.as_ref()) {
            (ExtrasStep::Use, Some(ExtrasEntry::Ok { products, .. })) => {
                return Ok(products.clone())
            }
            (ExtrasStep::Blocked, _) => {
                return Err(ApiError::Status {
                    status: 503,
                    body: format!("Princess extras ({currency}) failed recently; retrying later"),
                })
            }
            _ => {}
        }
        match fetch().await {
            Ok(v) => {
                let v = Arc::new(v);
                *entry = Some(ExtrasEntry::Ok {
                    fetched_at: Instant::now(),
                    products: v.clone(),
                });
                Ok(v)
            }
            Err(e) => {
                *entry = Some(ExtrasEntry::Failed {
                    retry_after: Instant::now() + EXTRAS_RETRY_AFTER,
                });
                Err(e)
            }
        }
    }
}

/// Map a Princess product map to the shared fetch outcome. An empty catalog is
/// "nothing to record" (never a $0 price, never a failure).
pub fn princess_fetch_outcome(products: HashMap<String, PublicProduct>) -> PublicFetch {
    if products.is_empty() {
        PublicFetch::PlannerNotOpen
    } else {
        PublicFetch::Products(products.into_values().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bookings::login_outcome;
    use chrono::NaiveDate;
    use royaltracker_api::princess::PrincessCabin;

    fn prod(code: &str) -> PublicProduct {
        PublicProduct {
            category_id: "c".into(),
            category_name: "C".into(),
            product_code: code.into(),
            title: None,
            promo_cents: Some(1000),
            base_cents: None,
            promo_label: None,
            base_label: None,
            currency: Some("USD".into()),
            unit_label: None,
            child_cents: None,
        }
    }

    #[test]
    fn princess_empty_catalog_is_planner_not_open() {
        assert!(matches!(
            princess_fetch_outcome(HashMap::new()),
            PublicFetch::PlannerNotOpen
        ));
    }

    #[test]
    fn princess_nonempty_is_products() {
        let mut m = HashMap::new();
        m.insert("2323".to_string(), prod("2323"));
        assert!(matches!(princess_fetch_outcome(m), PublicFetch::Products(v) if v.len() == 1));
    }

    #[test]
    fn merge_prefers_excursion_and_extras_by_code() {
        let m = merge_products(vec![prod("SJD-100")], vec![prod("2323")]);
        assert!(m.contains_key("SJD-100") && m.contains_key("2323"));
    }

    #[test]
    fn merge_collision_prefers_excursion() {
        let mut ex = prod("X");
        ex.promo_cents = Some(111);
        let mut xt = prod("X");
        xt.promo_cents = Some(222);
        let m = merge_products(vec![ex], vec![xt]);
        assert_eq!(m["X"].promo_cents, Some(111));
    }

    #[tokio::test]
    async fn failed_fetch_attempted_once_and_partial_returned() {
        use std::cell::Cell;
        let ex_calls = Cell::new(0);
        let xt_calls = Cell::new(0);
        let mut cache = PrincessPriceCache::default();
        for _ in 0..3 {
            let r = cache
                .products_with(
                    "V1",
                    "USD",
                    || async {
                        ex_calls.set(ex_calls.get() + 1);
                        Ok::<_, String>(vec![prod("SJD-1")])
                    },
                    || async {
                        xt_calls.set(xt_calls.get() + 1);
                        Err::<Vec<PublicProduct>, _>("boom".to_string())
                    },
                )
                .await
                .expect("excursions succeeded");
            assert!(r.contains_key("SJD-1") && r.len() == 1);
        }
        assert_eq!((ex_calls.get(), xt_calls.get()), (1, 1));

        // Both failing: None, and still only one attempt per key.
        let calls = Cell::new(0);
        let mut c2 = PrincessPriceCache::default();
        for _ in 0..3 {
            let r = c2
                .products_with(
                    "V2",
                    "USD",
                    || async {
                        calls.set(calls.get() + 1);
                        Err::<Vec<PublicProduct>, _>("x".to_string())
                    },
                    || async {
                        calls.set(calls.get() + 1);
                        Err::<Vec<PublicProduct>, _>("y".to_string())
                    },
                )
                .await;
            assert!(r.is_none());
        }
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn extras_step_ttl_and_failure_backoff() {
        let now = Instant::now() + Duration::from_secs(100 * 3600);
        let ok = |age: Duration| ExtrasEntry::Ok {
            fetched_at: now - age,
            products: Arc::new(vec![]),
        };
        assert_eq!(extras_step(None, now), ExtrasStep::Fetch);
        assert_eq!(
            extras_step(Some(&ok(Duration::from_secs(3600))), now),
            ExtrasStep::Use
        );
        assert_eq!(
            extras_step(Some(&ok(EXTRAS_TTL + Duration::from_secs(1))), now),
            ExtrasStep::Fetch
        );
        let failed = |retry_after| ExtrasEntry::Failed { retry_after };
        assert_eq!(
            extras_step(Some(&failed(now + Duration::from_secs(60))), now),
            ExtrasStep::Blocked
        );
        assert_eq!(
            extras_step(Some(&failed(now - Duration::from_secs(1))), now),
            ExtrasStep::Fetch
        );
    }

    #[tokio::test]
    async fn shared_extras_fetched_once_and_failure_not_refetched() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let cache = PrincessExtrasCache::default();
        for _ in 0..3 {
            let v = cache
                .get_with("USD", || async {
                    calls.set(calls.get() + 1);
                    Ok(vec![prod("2323")])
                })
                .await
                .unwrap();
            assert_eq!(v.len(), 1);
        }
        assert_eq!(calls.get(), 1);

        // A failure is remembered (no refetch inside the retry-after window),
        // and is per currency.
        let fails = Cell::new(0);
        for _ in 0..3 {
            let r = cache
                .get_with("AUD", || async {
                    fails.set(fails.get() + 1);
                    Err(ApiError::Status {
                        status: 500,
                        body: String::new(),
                    })
                })
                .await;
            assert!(r.is_err());
        }
        assert_eq!(fails.get(), 1);
        assert!(cache
            .get_with("USD", || async { unreachable!() })
            .await
            .is_ok());
    }

    fn ctx() -> PrincessBookingContext {
        PrincessBookingContext {
            booking_id: "AB12CD".into(),
            ship_code: "SKY".into(),
            voyage_code: "X637".into(),
            pax_id: "P1".into(),
            nights: Some(7),
            sail_date: NaiveDate::from_ymd_opt(2027, 3, 1).unwrap(),
            currency: "USD".into(),
            cabin: None,
        }
    }

    #[test]
    fn booking_from_context_maps_fields() {
        let b = booking_from_context(&ctx(), 7);
        assert_eq!(b.brand, Brand::Princess);
        assert_eq!(b.reservation_id, "AB12CD");
        assert_eq!(b.account_id, "princess:7");
        assert_eq!(b.voyage_code.as_deref(), Some("X637"));
        assert_eq!(b.currency.as_deref(), Some("USD"));
        assert_eq!(b.passenger_id.as_deref(), Some("P1"));
        assert!(
            b.stateroom.is_none() && b.assigned_stateroom.is_none() && b.package_code.is_none()
        );
        assert!(b.deck_name.is_none() && b.cabin_category.is_none());
    }

    #[test]
    fn booking_from_context_carries_the_cabin() {
        let mut c = ctx();
        c.cabin = Some(PrincessCabin {
            number: "D123".into(),
            deck_name: Some("Dolphin".into()),
            category: None,
        });
        let b = booking_from_context(&c, 7);
        assert_eq!(b.stateroom.as_deref(), Some("D123"));
        assert_eq!(b.deck_name.as_deref(), Some("Dolphin"));
        assert_eq!(b.cabin_category, None);
        assert_eq!(b.assigned_stateroom, None, "Princess has no GTY recovery");
    }

    fn app_booking(room: Option<&str>, voyage: Option<&str>) -> PrincessAppBooking {
        PrincessAppBooking {
            booking_id: "AB12CD".into(),
            ship_code: "XP".into(),
            voyage_code: voyage.map(Into::into),
            sail_date: NaiveDate::from_ymd_opt(2027, 10, 9).unwrap(),
            nights: Some(7),
            room: room.map(Into::into),
        }
    }

    /// The booking as the website stored it: cabin with deck and category,
    /// its currency and passenger number.
    fn stored() -> Booking {
        let mut c = ctx();
        c.ship_code = "XP".into();
        c.voyage_code = "X742".into();
        c.currency = "CAD".into();
        c.cabin = Some(PrincessCabin {
            number: "L123".into(),
            deck_name: Some("Lido".into()),
            category: Some("Balcony".into()),
        });
        booking_from_context(&c, 7)
    }

    #[test]
    fn cabins_match_across_spellings_but_not_decks() {
        assert!(same_cabin("L123", "L123"));
        assert!(same_cabin("l 123", "L123"));
        assert!(
            same_cabin("123", "L123"),
            "the app may leave off the deck letter"
        );
        assert!(!same_cabin("C123", "D123"));
        assert!(!same_cabin("L125", "L123"));
        assert!(!same_cabin("", "L123"));
        assert!(!same_cabin("GTY", "L123"));
    }

    #[test]
    fn app_booking_keeps_what_the_website_knew() {
        let prior = stored();
        let b = booking_from_app(
            &app_booking(Some("L123"), Some("X742")),
            7,
            Some(&prior),
            "X742".into(),
            "CAD".into(),
        );
        assert_eq!(b.reservation_id, "AB12CD");
        assert_eq!(b.brand, Brand::Princess);
        assert_eq!(b.account_id, "princess:7");
        assert_eq!(b.ship_code, "XP");
        assert_eq!(b.nights, Some(7));
        assert_eq!(b.voyage_code.as_deref(), Some("X742"));
        assert_eq!(b.currency.as_deref(), Some("CAD"));
        assert_eq!(b.passenger_id.as_deref(), Some("P1"));
        assert_eq!(b.stateroom.as_deref(), Some("L123"));
        assert_eq!(b.deck_name.as_deref(), Some("Lido"));
        assert_eq!(b.cabin_category.as_deref(), Some("Balcony"));

        // No room from the app: the stored cabin stays, details and all.
        let b = booking_from_app(
            &app_booking(None, None),
            7,
            Some(&prior),
            "X742".into(),
            "CAD".into(),
        );
        assert_eq!(b.stateroom.as_deref(), Some("L123"));
        assert_eq!(b.deck_name.as_deref(), Some("Lido"));
    }

    #[test]
    fn app_booking_with_a_new_cabin_drops_the_old_details() {
        let b = booking_from_app(
            &app_booking(Some("L125"), Some("X742")),
            7,
            Some(&stored()),
            "X742".into(),
            "CAD".into(),
        );
        assert_eq!(b.stateroom.as_deref(), Some("L125"));
        assert_eq!(b.deck_name, None);
        assert_eq!(b.cabin_category, None);
    }

    #[test]
    fn first_app_booking_has_only_what_the_app_gives() {
        let b = booking_from_app(
            &app_booking(Some("L123"), Some("X742")),
            7,
            None,
            "X742".into(),
            "USD".into(),
        );
        assert_eq!(b.stateroom.as_deref(), Some("L123"));
        assert!(b.deck_name.is_none() && b.cabin_category.is_none());
        assert!(b.passenger_id.is_none());
        assert!(b.assigned_stateroom.is_none() && b.package_code.is_none());
        let b = booking_from_app(
            &app_booking(None, Some("X742")),
            7,
            None,
            "X742".into(),
            "USD".into(),
        );
        assert!(b.stateroom.is_none());
    }

    #[test]
    fn princess_discovery_no_booking_records_error() {
        let r = DiscoveryReport {
            persisted: 0,
            logins_ok: 1,
            errors: vec![PRINCESS_NO_BOOKING_MSG.into()],
        };
        assert_eq!(login_outcome(&r).as_deref(), Some(PRINCESS_NO_BOOKING_MSG));
    }
}
