//! End-to-end DB round-trip for the public tier: sailing → tracked product →
//! snapshot → channel → subscription → fan-out → device manage → deactivate.
//! Runs only under the sqlite feature.
#![cfg(feature = "sqlite")]

use chrono::{NaiveDate, Utc};
use royaltracker_storage::{connect, NewPublicChannel, PriceRepo, SailingKey, SailingSnapshot};
use royaltracker_types::{AlertMode, Brand, PublicChannelKind};

async fn repo() -> impl PriceRepo {
    let r = connect("sqlite::memory:").await.unwrap();
    r.migrate().await.unwrap();
    r
}

#[tokio::test]
async fn public_subscription_roundtrip() {
    let r = repo().await;
    let date = NaiveDate::from_ymd_opt(2027, 5, 7).unwrap();
    let key = SailingKey {
        brand: Brand::Royal,
        ship_code: "OA",
        sail_date: date,
        voyage_code: None,
    };

    // Sailing + tracked product (public scope).
    let sailing_id = r.upsert_sailing(&key, None).await.unwrap();
    assert!(r.get_sailing(&key).await.unwrap().is_some());
    let tracked_id = r
        .upsert_tracked_product(
            sailing_id,
            "3222",
            "beverage",
            Some("Deluxe Beverage"),
            None,
        )
        .await
        .unwrap();
    // Idempotent: same (sailing, product, scope) → same row.
    let again = r
        .upsert_tracked_product(sailing_id, "3222", "beverage", None, None)
        .await
        .unwrap();
    assert_eq!(tracked_id, again);

    // Record a price, then it shows in the public lookup.
    r.record_public_price(
        tracked_id,
        &SailingSnapshot {
            tracked_id,
            fetched_at: Utc::now(),
            adult_promo_price: Some(87.99),
            child_promo_price: None,
            base_price: Some(110.0),
            promo_present: true,
            raw_response: serde_json::Value::Null,
        },
    )
    .await
    .unwrap();
    let prices = r.latest_sailing_prices(&key).await.unwrap();
    assert_eq!(prices.len(), 1);
    assert_eq!(prices[0].promo_price, Some(87.99));

    // Channel + subscription.
    let channel_id = r
        .upsert_public_channel(&NewPublicChannel {
            kind: PublicChannelKind::Email,
            endpoint: "erin@example.com",
            p256dh: None,
            auth: None,
            device_token: Some("dev-abc"),
            verified: false,
        })
        .await
        .unwrap();
    let sub_id = r
        .subscribe_public(channel_id, tracked_id, AlertMode::AnyDrop, None)
        .await
        .unwrap();

    // Fan-out sees the subscriber.
    let subs = r.list_public_subscriptions_for(tracked_id).await.unwrap();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].endpoint, "erin@example.com");

    // Device manage sees exactly this subscription.
    let mine = r
        .list_public_subscriptions_for_device("dev-abc")
        .await
        .unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].subscription_id, sub_id);
    assert_eq!(mine[0].latest_promo_price, Some(87.99));

    // Device-scoped deactivate: wrong device can't remove it; right one can.
    assert!(!r
        .deactivate_public_subscription(sub_id, "someone-else")
        .await
        .unwrap());
    assert!(r
        .deactivate_public_subscription(sub_id, "dev-abc")
        .await
        .unwrap());
    assert!(r
        .list_public_subscriptions_for(tracked_id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn fetch_failure_increments_counter() {
    let r = repo().await;
    let date = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
    let key = SailingKey {
        brand: Brand::Celebrity,
        ship_code: "AX",
        sail_date: date,
        voyage_code: None,
    };
    let sid = r.upsert_sailing(&key, None).await.unwrap();
    let tid = r
        .upsert_tracked_product(sid, "Y8UG", "drinks", None, None)
        .await
        .unwrap();

    // A tracked product with no snapshot is due to be scraped.
    let due = r.list_sailings_to_scrape().await.unwrap();
    assert!(due.iter().any(|t| t.tracked_id == tid));

    r.note_fetch_failure(tid, "boom").await.unwrap();
    r.note_fetch_failure(tid, "boom2").await.unwrap();
    let due2 = r.list_sailings_to_scrape().await.unwrap();
    let t = due2.iter().find(|t| t.tracked_id == tid).unwrap();
    assert_eq!(t.consecutive_failures, 2);

    // A successful record resets the counter.
    r.record_public_price(
        tid,
        &SailingSnapshot {
            tracked_id: tid,
            fetched_at: Utc::now(),
            adult_promo_price: Some(100.0),
            child_promo_price: None,
            base_price: Some(120.0),
            promo_present: true,
            raw_response: serde_json::Value::Null,
        },
    )
    .await
    .unwrap();
    let due3 = r.list_sailings_to_scrape().await.unwrap();
    let t3 = due3.iter().find(|t| t.tracked_id == tid).unwrap();
    assert_eq!(t3.consecutive_failures, 0);
}

#[tokio::test]
async fn public_prices_use_sailing_currency_and_unit_label() {
    let r = repo().await;
    let date = NaiveDate::from_ymd_opt(2027, 1, 2).unwrap();
    let snap = |tracked_id, price: f64, raw: serde_json::Value| SailingSnapshot {
        tracked_id,
        fetched_at: Utc::now(),
        adult_promo_price: Some(price),
        child_promo_price: None,
        base_price: None,
        promo_present: true,
        raw_response: raw,
    };

    // Princess AUD voyage with a per-day unit in the snapshot's raw_response.
    let pk = SailingKey {
        brand: Brand::Princess,
        ship_code: "ST",
        sail_date: date,
        voyage_code: Some("4702A"),
    };
    let sid = r.upsert_sailing(&pk, Some("AUD")).await.unwrap();
    let tid = r
        .upsert_tracked_product(sid, "WIFI-1", "extras", Some("Wi-Fi"), None)
        .await
        .unwrap();
    r.record_public_price(
        tid,
        &snap(
            tid,
            24.94,
            serde_json::json!({"unit_label": "per person / day"}),
        ),
    )
    .await
    .unwrap();
    let p = r.latest_sailing_prices(&pk).await.unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].price_label.as_deref(), Some("AUD 24.94"));
    assert_eq!(p[0].unit_label.as_deref(), Some("per person / day"));

    // RCG (NULL currency) keeps "$" and has no unit.
    let rk = SailingKey {
        brand: Brand::Royal,
        ship_code: "OA",
        sail_date: date,
        voyage_code: None,
    };
    let rid = r.upsert_sailing(&rk, None).await.unwrap();
    let rt = r
        .upsert_tracked_product(rid, "3222", "beverage", Some("Bev"), None)
        .await
        .unwrap();
    r.record_public_price(rt, &snap(rt, 87.99, serde_json::Value::Null))
        .await
        .unwrap();
    let p = r.latest_sailing_prices(&rk).await.unwrap();
    assert_eq!(p[0].price_label.as_deref(), Some("$87.99"));
    assert_eq!(p[0].unit_label, None);
}

#[tokio::test]
async fn sailings_stop_being_swept_on_sail_day() {
    let r = repo().await;
    let today = chrono::Utc::now().date_naive();
    let mut ids = Vec::new();
    for (i, date) in [
        today - chrono::Days::new(1),
        today,
        today + chrono::Days::new(1),
    ]
    .into_iter()
    .enumerate()
    {
        let key = SailingKey {
            brand: Brand::Royal,
            ship_code: "ST",
            sail_date: date,
            voyage_code: None,
        };
        let sid = r.upsert_sailing(&key, None).await.unwrap();
        ids.push(
            r.upsert_tracked_product(sid, &format!("P{i}"), "drinks", None, None)
                .await
                .unwrap(),
        );
    }
    let due: Vec<i64> = r
        .list_sailings_to_scrape()
        .await
        .unwrap()
        .iter()
        .map(|t| t.tracked_id)
        .collect();
    assert_eq!(due, vec![ids[2]], "only the sailing that hasn't left yet");
}
