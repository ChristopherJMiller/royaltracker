use crate::graphql::{fetch_categories, fetch_products_in_category, Category, GraphqlProduct};
use royaltracker_types::Brand;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, instrument};

use crate::auth::{build_token_state, OAuthTokenResponse, TokenState};
use crate::catalog::ProductPrice;
use crate::error::ApiError;
use crate::{MOBILE_APP_KEY, MOBILE_USER_AGENT, WEB_APP_KEY};

#[derive(Debug, Clone)]
pub struct CruiseClientConfig {
    pub brand: Brand,
    pub username: String,
    pub password: String,
    /// Hardcoded `Authorization: Basic <client_id:secret>` payload from the JS bundle.
    /// Pulled from jdeath/CheckRoyalCaribbeanPrice during Phase 0. Configurable so it
    /// can be rotated without a rebuild when RCG updates the bundle.
    pub basic_auth_b64: String,
    pub app_key: String,
    pub user_agent: String,
}

/// UA must match the TLS fingerprint set by `EMULATED_PROFILE` / `EMULATED_PLATFORM`
/// below: Akamai Bot Manager fingerprints both and flags mismatches (this is what
/// broke us on 2026-05-17: Firefox UA on top of Chrome JA3 started getting
/// 403s/404s). Bump all three together.
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";
const EMULATED_PROFILE: wreq_util::Profile = wreq_util::Profile::Chrome149;
const EMULATED_PLATFORM: wreq_util::Platform = wreq_util::Platform::Linux;

impl CruiseClientConfig {
    pub fn web(brand: Brand, username: String, password: String, basic_auth_b64: String) -> Self {
        Self {
            brand,
            username,
            password,
            basic_auth_b64,
            app_key: WEB_APP_KEY.to_string(),
            user_agent: DEFAULT_USER_AGENT.to_string(),
        }
    }
}

pub struct CruiseClient {
    cfg: CruiseClientConfig,
    http: wreq::Client,
    /// Presents as the Android app; used only for `profileBookings`.
    app_http: wreq::Client,
    token: Arc<Mutex<Option<TokenState>>>,
    warmed: Arc<Mutex<bool>>,
}

/// Build the Chrome-emulated wreq client (TLS/JA3 fingerprint + cookie jar)
/// that gets past Akamai Bot Manager. Shared by the authed `CruiseClient` and
/// the public (appkey-only) client so both present the same browser fingerprint.
pub fn build_emulated_client() -> Result<wreq::Client, ApiError> {
    Ok(wreq::Client::builder()
        .emulation(
            wreq_util::Emulation::builder()
                .profile(EMULATED_PROFILE)
                .platform(EMULATED_PLATFORM)
                .build(),
        )
        .timeout(std::time::Duration::from_secs(30))
        .cookie_store(true)
        .build()?)
}

/// An okhttp-emulated client that presents as the Android app.
///
/// Since 2026-12-09 Akamai requires an `akamai-bm-telemetry` header (browser
/// sensor data) on `profileBookings` for the web appkey, and answers 403
/// without it. The app's appkey is not held to that, so this one call goes
/// out as the app: okhttp TLS fingerprint, app User-Agent, app key. Same
/// workaround as jdeath/CheckRoyalCaribbeanPrice (4162995).
pub fn build_app_client() -> Result<wreq::Client, ApiError> {
    Ok(wreq::Client::builder()
        .emulation(
            wreq_util::Emulation::builder()
                .profile(wreq_util::Profile::OkHttp4_12)
                .platform(wreq_util::Platform::Android)
                .build(),
        )
        .timeout(std::time::Duration::from_secs(30))
        .build()?)
}

/// Hit a brand homepage once to seed Akamai's `_abck` / `bm_sz` cookies before
/// making API calls from that jar. See `CruiseClient::warm_up` for the rationale.
pub async fn warm_up_host(
    http: &wreq::Client,
    user_agent: &str,
    host: &str,
) -> Result<(), ApiError> {
    let url = format!("https://{host}/");
    let resp = http
        .get(&url)
        .header("User-Agent", user_agent)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await?;
    // Drain the body so the connection can be reused.
    let _ = resp.text().await;
    Ok(())
}

impl CruiseClient {
    pub fn new(cfg: CruiseClientConfig) -> Result<Self, ApiError> {
        let http = build_emulated_client()?;
        let app_http = build_app_client()?;
        Ok(Self {
            cfg,
            http,
            app_http,
            token: Arc::new(Mutex::new(None)),
            warmed: Arc::new(Mutex::new(false)),
        })
    }

    pub fn brand(&self) -> Brand {
        self.cfg.brand
    }

    /// Hit the brand homepage once per client to seed the cookie jar with Akamai's
    /// `_abck` and `bm_sz` cookies. Without these, the OAuth POST gets a 403 from
    /// Bot Manager (observed 2026-05-17). The first request returns an untrusted
    /// `_abck=...~-1~...` but the origin still issues a JWT — Phase 0 confirmed
    /// the auth flow is "detect mode, not enforce."
    async fn warm_up(&self) -> Result<(), ApiError> {
        {
            let g = self.warmed.lock().await;
            if *g {
                return Ok(());
            }
        }
        warm_up_host(&self.http, &self.cfg.user_agent, self.cfg.brand.host()).await?;
        let mut g = self.warmed.lock().await;
        *g = true;
        Ok(())
    }

    #[instrument(skip(self), fields(brand = %self.cfg.brand))]
    pub async fn login(&self) -> Result<TokenState, ApiError> {
        self.warm_up().await?;

        let host = self.cfg.brand.host();
        let url = format!("https://{}/auth/oauth2/access_token", host);

        let form = [
            ("grant_type", "password"),
            ("username", self.cfg.username.as_str()),
            ("password", self.cfg.password.as_str()),
            ("scope", "openid profile email vdsid"),
        ];

        let resp = self
            .http
            .post(&url)
            .header(
                "Authorization",
                format!("Basic {}", self.cfg.basic_auth_b64),
            )
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("User-Agent", &self.cfg.user_agent)
            .header("Accept", "application/json, text/plain, */*")
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Origin", format!("https://{}", host))
            .header("Referer", format!("https://{}/account/signin", host))
            .form(&form)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ApiError::Status {
                status: status.as_u16(),
                body,
            });
        }

        let token: OAuthTokenResponse = resp.json().await?;
        let state = build_token_state(token)?;
        debug!(account_id = %state.account_id, "login succeeded");

        let mut guard = self.token.lock().await;
        *guard = Some(state.clone());
        Ok(state)
    }

    async fn ensure_token(&self) -> Result<TokenState, ApiError> {
        let needs_refresh = {
            let g = self.token.lock().await;
            match g.as_ref() {
                None => true,
                Some(t) => t.is_expired(chrono::Duration::seconds(60)),
            }
        };
        if needs_refresh {
            self.login().await
        } else {
            let g = self.token.lock().await;
            Ok(g.as_ref().expect("just checked").clone())
        }
    }

    fn auth_headers(&self, token: &TokenState) -> Vec<(&'static str, String)> {
        vec![
            ("Access-Token", token.access_token.clone()),
            ("AppKey", self.cfg.app_key.clone()),
            ("Account-Id", token.account_id.clone()),
            ("User-Agent", self.cfg.user_agent.clone()),
            ("Accept", "application/json".to_string()),
        ]
    }

    #[instrument(skip(self))]
    pub async fn list_bookings(&self) -> Result<Vec<BookingSummary>, ApiError> {
        self.list_bookings_for(self.cfg.brand).await
    }

    /// Fetch bookings filtered to a specific brand. Phase 0 verified the same JWT
    /// (issued via either auth host) works for both `?brand=R` and `?brand=C`.
    pub async fn list_bookings_for(&self, brand: Brand) -> Result<Vec<BookingSummary>, ApiError> {
        let token = self.ensure_token().await?;
        let url = format!(
            "https://{}/v1/profileBookings/enriched/{}?brand={}",
            brand.api_host(),
            token.account_id,
            brand.code()
        );

        // As the app, not the web client: see `build_app_client`.
        let resp = self
            .app_http
            .get(&url)
            .header("Access-Token", &token.access_token)
            .header("AppKey", MOBILE_APP_KEY)
            .header("Account-Id", &token.account_id)
            .header("User-Agent", MOBILE_USER_AGENT)
            .header("Accept", "application/json")
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            tracing::warn!(brand = ?brand, status = %status, body = %body, "list_bookings_for: non-success");
            return Err(ApiError::Status {
                status: status.as_u16(),
                body,
            });
        }

        let body_text = resp.text().await?;
        tracing::debug!(brand = ?brand, body_len = body_text.len(), body = %body_text, "list_bookings_for: raw body");

        let value: serde_json::Value = serde_json::from_str(&body_text)?;
        let bookings = match value.get("payload").and_then(|p| p.get("profileBookings")) {
            Some(b) => match serde_json::from_value::<Vec<BookingSummary>>(b.clone()) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(brand = ?brand, error = %e, "profileBookings deserialize failed");
                    Vec::new()
                }
            },
            None => {
                tracing::warn!(brand = ?brand, "profileBookings missing in response");
                Vec::new()
            }
        };
        tracing::info!(brand = ?brand, count = bookings.len(), "list_bookings_for: ok");
        Ok(bookings)
    }

    /// Fetch bookings across both brands. Returns a Vec of `(brand, summary)` pairs so
    /// callers can persist with the correct brand without losing it.
    /// Fetch the full product catalog (categories + paginated products) for a sailing.
    /// Uses the anonymous GraphQL endpoint — no JWT required, only `appkey`.
    /// Returns Vec<(category_id, category_name, product)>.
    pub async fn fetch_catalog(
        &self,
        ship_code: &str,
        sail_date: chrono::NaiveDate,
        passenger_id: Option<&str>,
        reservation_id: Option<&str>,
    ) -> Result<Vec<(Category, GraphqlProduct)>, ApiError> {
        let categories = fetch_categories(
            &self.http,
            &self.cfg.app_key,
            &self.cfg.user_agent,
            self.cfg.brand,
            ship_code,
            sail_date,
        )
        .await?;
        tracing::info!(count = categories.len(), "fetched categories");
        let mut out = Vec::new();
        for cat in categories {
            let products = fetch_products_in_category(
                &self.http,
                &self.cfg.app_key,
                &self.cfg.user_agent,
                self.cfg.brand,
                ship_code,
                sail_date,
                &cat.id,
                passenger_id,
                reservation_id,
                "USD",
            )
            .await?;
            tracing::info!(category = %cat.id, count = products.len(), "fetched products");
            for p in products {
                out.push((cat.clone(), p));
            }
        }
        Ok(out)
    }

    pub async fn list_all_bookings(&self) -> Result<Vec<(Brand, BookingSummary)>, ApiError> {
        let mut out = Vec::new();
        for brand in [Brand::Royal, Brand::Celebrity] {
            match self.list_bookings_for(brand).await {
                Ok(bs) => out.extend(bs.into_iter().map(|b| (brand, b))),
                Err(e) => tracing::warn!(brand = ?brand, error = %e, "list_bookings_for failed"),
            }
        }
        Ok(out)
    }

    /// Fetch a single product's personalized price from catalog/v2.
    /// Mirrors jdeath's headline call.
    #[instrument(skip(self))]
    pub async fn fetch_product_price(
        &self,
        ship_code: &str,
        category_prefix: &str,
        product_code: &str,
        reservation_id: &str,
        passenger_id: &str,
        start_date: chrono::NaiveDate,
    ) -> Result<ProductPrice, ApiError> {
        let token = self.ensure_token().await?;
        let url = format!(
            "https://{api}/en/{seg}/web/commerce-api/catalog/v2/{ship}/categories/{cat}/products/{prod}?reservationId={res}&passengerId={pax}&startDate={start}&currencyIso=USD",
            api = self.cfg.brand.api_host(),
            seg = self.cfg.brand.url_segment(),
            ship = ship_code,
            cat = category_prefix,
            prod = product_code,
            res = reservation_id,
            pax = passenger_id,
            start = start_date.format("%Y-%m-%d"),
        );

        let mut req = self.http.get(&url);
        for (k, v) in self.auth_headers(&token) {
            req = req.header(k, v);
        }
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ApiError::Status {
                status: status.as_u16(),
                body,
            });
        }

        let raw: serde_json::Value = resp.json().await?;
        Ok(ProductPrice::from_raw_for(raw, product_code))
    }

    /// Authenticated GET returning raw JSON. Shared by the order-history calls.
    async fn get_json(&self, url: &str) -> Result<serde_json::Value, ApiError> {
        let token = self.ensure_token().await?;
        let mut req = self.http.get(url);
        for (k, v) in self.auth_headers(&token) {
            req = req.header(k, v);
        }
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ApiError::Status {
                status: status.as_u16(),
                body,
            });
        }
        Ok(resp.json().await?)
    }

    /// Order-history summary for a reservation (`payload.myOrders[...]` plus
    /// `ordersOthersHaveBookedForMe`). Each purchased add-on (excursion, dining,
    /// drink package…) is stamped with the guest's *currently assigned* physical
    /// cabin — which is how the real room leaks even while the booking still
    /// shows "GTY". `sail_date_yyyymmdd` is the wire format with no dashes.
    pub async fn fetch_order_history(
        &self,
        brand: Brand,
        ship_code: &str,
        sail_date_yyyymmdd: &str,
        passenger_id: &str,
        reservation_id: &str,
    ) -> Result<serde_json::Value, ApiError> {
        let url = format!(
            "https://{api}/en/{seg}/web/commerce-api/calendar/v1/{ship}/orderHistory?passengerId={pax}&reservationId={res}&sailingId={ship}{sail}&currencyIso=USD&includeMedia=false",
            api = brand.api_host(),
            seg = brand.url_segment(),
            ship = ship_code,
            pax = passenger_id,
            res = reservation_id,
            sail = sail_date_yyyymmdd,
        );
        self.get_json(&url).await
    }

    /// Full detail for a single order (`payload.orderHistoryDetailItems[...]`),
    /// whose per-guest records carry `stateroomNumber`.
    pub async fn fetch_order_detail(
        &self,
        brand: Brand,
        ship_code: &str,
        sail_date_yyyymmdd: &str,
        order_code: &str,
        passenger_id: &str,
        reservation_id: &str,
    ) -> Result<serde_json::Value, ApiError> {
        let url = format!(
            "https://{api}/en/{seg}/web/commerce-api/calendar/v1/{ship}/orderHistory/{order}?passengerId={pax}&reservationId={res}&sailingId={ship}{sail}&currencyIso=USD&includeMedia=false",
            api = brand.api_host(),
            seg = brand.url_segment(),
            ship = ship_code,
            order = order_code,
            pax = passenger_id,
            res = reservation_id,
            sail = sail_date_yyyymmdd,
        );
        self.get_json(&url).await
    }

    /// Recover the *actually assigned* cabin behind a "GTY" booking.
    ///
    /// Walks the reservation's purchased add-on orders and reads the physical
    /// `stateroomNumber` stamped on the guest records — filtered to the
    /// reservation's *own* passengers (`own_passenger_ids`), because group/shared
    /// orders (e.g. a show booked for several cabins) list guests across multiple
    /// rooms. Stops at the first order that yields a single unambiguous room.
    /// Returns [`AssignedRoom::Hidden`] when Royal masks it, [`AssignedRoom::Unknown`] when
    /// nothing shows it (e.g. no add-ons purchased yet).
    #[instrument(skip(self, own_passenger_ids))]
    pub async fn discover_assigned_stateroom(
        &self,
        brand: Brand,
        ship_code: &str,
        sail_date_yyyymmdd: &str,
        reservation_id: &str,
        query_passenger_id: &str,
        own_passenger_ids: &HashSet<String>,
    ) -> Result<AssignedRoom, ApiError> {
        let hist = self
            .fetch_order_history(
                brand,
                ship_code,
                sail_date_yyyymmdd,
                query_passenger_id,
                reservation_id,
            )
            .await?;

        let mut order_codes: Vec<String> = Vec::new();
        if let Some(payload) = hist.get("payload") {
            for key in ["myOrders", "ordersOthersHaveBookedForMe"] {
                if let Some(arr) = payload.get(key).and_then(|v| v.as_array()) {
                    for o in arr {
                        if let Some(code) = o.get("orderCode").and_then(|v| v.as_str()) {
                            order_codes.push(code.to_string());
                        }
                    }
                }
            }
        }

        // Tally rooms seen for our own passengers across order details. The cheap,
        // common path exits after the first detail: a single cabin's own guests
        // can only carry one room.
        let mut tally = RoomTally::default();
        for code in order_codes {
            let detail = match self
                .fetch_order_detail(
                    brand,
                    ship_code,
                    sail_date_yyyymmdd,
                    &code,
                    query_passenger_id,
                    reservation_id,
                )
                .await
            {
                Ok(d) => d,
                Err(e) => {
                    debug!(order = %code, error = %e, "order detail failed; skipping");
                    continue;
                }
            };
            tally.add(&detail, own_passenger_ids);
            if tally.rooms.len() == 1 {
                break;
            }
        }

        // Ambiguous (details disagreed): the most-seen room wins.
        Ok(tally.into_room())
    }

    /// Resolve the cruisedeckplans deck-plan image URL for a ship + deck.
    ///
    /// Anonymous scrape of the public `deckbydeck.php` page: pulls the main
    /// `<img name="deckpic" src="...">` and resolves it to an absolute URL. The
    /// filename carries a per-ship version tag we can't predict, so we read it
    /// off the page (callers cache the result — deck plans never change).
    /// Returns `None` if the page or image can't be found.
    pub async fn fetch_deck_image_url(
        &self,
        ship_slug: &str,
        deck: u16,
    ) -> Result<Option<String>, ApiError> {
        let page = format!(
            "https://www.cruisedeckplans.com/ships/deckbydeck.php?ship={ship_slug}&deck={deck}"
        );
        let resp = self
            .http
            .get(&page)
            .header("User-Agent", &self.cfg.user_agent)
            .header(
                "Referer",
                format!("https://www.cruisedeckplans.com/ships/{ship_slug}"),
            )
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let html = resp.text().await?;
        let Some(rel) = extract_deckpic_src(&html) else {
            return Ok(None);
        };
        // Resolve the relative "../DP/ships/.../deckN-ver.webp" against the page.
        let abs = url::Url::parse(&page)
            .ok()
            .and_then(|base| base.join(&rel).ok())
            .map(|u| u.to_string());
        Ok(abs)
    }
}

/// Pull the `src` of the main deck-plan image
/// (`<img name="deckpic" ... src="...">`) out of a cruisedeckplans deck page.
/// Matches the double-quoted `src` attribute, not the single-quoted `.gif`
/// fallback inside the `onerror` handler.
fn extract_deckpic_src(html: &str) -> Option<String> {
    let anchor = html.find("name=\"deckpic\"")?;
    let start = html[..anchor].rfind("<img")?;
    let rel_end = html[start..].find('>')?;
    let tag = &html[start..start + rel_end];
    let s = tag.find("src=\"")? + "src=\"".len();
    let e = tag[s..].find('"')?;
    Some(tag[s..s + e].to_string())
}

/// Coerce a JSON id (string or number) to a `String` so passenger ids from
/// different endpoints compare equal regardless of wire type.
fn json_id(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// What order history says about a guarantee cabin's real room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignedRoom {
    /// The room our own guests are booked into.
    Room(String),
    /// Royal masks the room (since Nov 2026 it sends "*****").
    Hidden,
    /// No room on our guests' orders (nothing bought yet, or only "GTY").
    Unknown,
}

/// Rooms seen on our own guests across order details.
#[derive(Debug, Default)]
struct RoomTally {
    rooms: HashMap<String, u32>,
    masked: bool,
}

impl RoomTally {
    /// Count the room on each of an order detail's guests that belong to our own
    /// reservation. Placeholder rooms ("GTY"/"NONE"/blank) count as nothing; a
    /// room that isn't letters and digits is a masked one.
    fn add(&mut self, detail: &serde_json::Value, own: &HashSet<String>) {
        let Some(items) = detail
            .pointer("/payload/orderHistoryDetailItems")
            .and_then(|v| v.as_array())
        else {
            return;
        };
        for item in items {
            let Some(guests) = item.get("guests").and_then(|v| v.as_array()) else {
                continue;
            };
            for g in guests {
                let Some(id) = g.get("id").and_then(json_id) else {
                    continue;
                };
                if !own.contains(&id) {
                    continue;
                }
                if let Some(room) = g.get("stateroomNumber").and_then(|v| v.as_str()) {
                    let room = room.trim();
                    if room.is_empty()
                        || room.eq_ignore_ascii_case("GTY")
                        || room.eq_ignore_ascii_case("NONE")
                    {
                        continue;
                    }
                    if room.chars().all(|c| c.is_ascii_alphanumeric()) {
                        *self.rooms.entry(room.to_string()).or_insert(0) += 1;
                    } else {
                        self.masked = true;
                    }
                }
            }
        }
    }

    /// The most-seen real room; else hidden if Royal masked it.
    fn into_room(self) -> AssignedRoom {
        match self.rooms.into_iter().max_by_key(|(_, n)| *n) {
            Some((room, _)) => AssignedRoom::Room(room),
            None if self.masked => AssignedRoom::Hidden,
            None => AssignedRoom::Unknown,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct BookingSummary {
    /// Live API uses `bookingId`. Older docs / brief used `reservationId` — accept that too
    /// in case future schema changes.
    #[serde(default, alias = "bookingId")]
    pub reservation_id: Option<String>,
    #[serde(default)]
    pub ship_code: Option<String>,
    /// Sail date in the wire format `YYYYMMDD` (no dashes) per Phase 0 ground truth.
    #[serde(default)]
    pub sail_date: Option<String>,
    /// The JSON has BOTH `passengerId` and `masterPassengerId` with the same value.
    /// Map only `passengerId` to avoid serde's duplicate-field error when both keys
    /// land in the same payload.
    #[serde(default, alias = "passengerId")]
    pub primary_passenger_id: Option<String>,
    #[serde(default)]
    pub brand: Option<String>,
    #[serde(default)]
    pub royaltracker_name: Option<String>,
    #[serde(default)]
    pub number_of_nights: Option<i32>,
    #[serde(default)]
    pub package_code: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl BookingSummary {
    /// Stateroom as RCG displays it: a real cabin once assigned, or `"GTY"` while
    /// a guarantee cabin is unassigned. Lives in the flattened `extra` map.
    pub fn stateroom(&self) -> Option<String> {
        self.extra
            .get("stateroomNumber")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    /// True when the displayed stateroom is the "GTY" placeholder.
    pub fn is_gty(&self) -> bool {
        self.stateroom().as_deref() == Some("GTY")
    }

    /// Passenger ids belonging to *this* reservation, from `passengersInStateroom`
    /// (falling back to `passengers`). Used to filter guests on shared orders down
    /// to the ones that reveal this cabin's assignment.
    pub fn own_passenger_ids(&self) -> HashSet<String> {
        let mut ids = HashSet::new();
        for key in ["passengersInStateroom", "passengers"] {
            if let Some(arr) = self.extra.get(key).and_then(|v| v.as_array()) {
                for g in arr {
                    if let Some(id) = g.get("passengerId").and_then(json_id) {
                        ids.insert(id);
                    }
                }
            }
        }
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::{extract_deckpic_src, AssignedRoom, RoomTally};
    use std::collections::{HashMap, HashSet};

    fn detail_with_rooms(rooms: &[&str]) -> serde_json::Value {
        let guests: Vec<_> = rooms
            .iter()
            .enumerate()
            .map(|(i, r)| serde_json::json!({ "id": format!("p{i}"), "stateroomNumber": r }))
            .collect();
        serde_json::json!({ "payload": { "orderHistoryDetailItems": [ { "guests": guests } ] } })
    }

    fn scan(rooms: &[&str]) -> RoomTally {
        let own: HashSet<String> = (0..rooms.len()).map(|i| format!("p{i}")).collect();
        let mut tally = RoomTally::default();
        tally.add(&detail_with_rooms(rooms), &own);
        tally
    }

    #[test]
    fn real_rooms_are_counted() {
        assert_eq!(
            scan(&["9434", "9434"]).rooms,
            HashMap::from([("9434".to_string(), 2)])
        );
        assert_eq!(
            scan(&["9434"]).into_room(),
            AssignedRoom::Room("9434".into())
        );
    }

    #[test]
    fn placeholder_rooms_are_unknown() {
        assert_eq!(
            scan(&["GTY", "NONE", " "]).into_room(),
            AssignedRoom::Unknown
        );
        assert_eq!(scan(&[]).into_room(), AssignedRoom::Unknown);
    }

    #[test]
    fn masked_rooms_are_hidden() {
        // Royal began sending guarantee cabins masked in order history (Nov 2026).
        let t = scan(&["*****", "93**4"]);
        assert!(t.rooms.is_empty());
        assert_eq!(t.into_room(), AssignedRoom::Hidden);
    }

    #[test]
    fn a_real_room_beats_a_masked_one() {
        assert_eq!(
            scan(&["*****", "9434"]).into_room(),
            AssignedRoom::Room("9434".into())
        );
    }

    #[test]
    fn deckpic_src_skips_the_gif_fallback() {
        // As served on a cruisedeckplans Princess deck page (2026-10-26).
        let html = r##"<a href="x"><img style="float:left" alt="deck plan" name="deckpic" onerror="this.onerror=null; this.src='../DP/ships/Discovery-Princess/images/deck8-2026.gif'" src="../DP/ships/Discovery-Princess/images/deck8-2026.webp" style="border: 0px" usemap="#deckmap1"></a>"##;
        assert_eq!(
            extract_deckpic_src(html).as_deref(),
            Some("../DP/ships/Discovery-Princess/images/deck8-2026.webp")
        );
        assert_eq!(extract_deckpic_src("<img src=\"a.png\">"), None);
    }
}
