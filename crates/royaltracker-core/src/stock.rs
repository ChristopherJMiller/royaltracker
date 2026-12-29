//! Stock alerts: a watched item that comes back in stock, or one dropping to
//! its last few seats. Judged by comparing the run's snapshot with the one
//! before it, so each change alerts once.

use royaltracker_types::{PriceSnapshot, Stock, StockLevel};

#[derive(Debug, Clone, PartialEq)]
pub enum StockAlert {
    /// Was sold out, can be booked again.
    BackInStock(Stock),
    /// Was in stock, now the line's own "low stock".
    SellingOut(Stock),
}

/// The alert, if any, for one watch this run. A booked item gets none: the
/// cabin already has it. Nothing alerts without a snapshot before this one,
/// so adding a watch never pings.
pub fn stock_alert(
    previous: Option<&PriceSnapshot>,
    current: &PriceSnapshot,
    booked: bool,
) -> Option<StockAlert> {
    if booked {
        return None;
    }
    let was = Stock::from_raw(&previous?.raw_response)?;
    let now = Stock::from_raw(&current.raw_response)?;
    match (was.level, now.level) {
        (StockLevel::SoldOut, StockLevel::InStock | StockLevel::Low) => {
            Some(StockAlert::BackInStock(now))
        }
        (StockLevel::InStock, StockLevel::Low) => Some(StockAlert::SellingOut(now)),
        _ => None,
    }
}

/// The alert's (headline, message), plain text. `price` is formatted with
/// its unit already, e.g. "$129.00 per person".
pub fn stock_alert_text(
    alert: &StockAlert,
    label: &str,
    itinerary: &str,
    price: Option<&str>,
) -> (String, String) {
    let (headline, stock) = match alert {
        StockAlert::BackInStock(s) => (format!("🟢 Back in stock: {label}"), s),
        StockAlert::SellingOut(s) => (format!("⏳ Selling out: {label}"), s),
    };
    let details: Vec<String> = [price.map(str::to_owned), stock.describe()]
        .into_iter()
        .flatten()
        .collect();
    let mut text = format!("{headline}\n🚢 {itinerary}");
    if !details.is_empty() {
        text.push('\n');
        text.push_str(&details.join(" · "));
    }
    (headline, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    fn snap(status: &str, inventory: i64, departures: &[i64]) -> PriceSnapshot {
        let offerings: Vec<_> = departures
            .iter()
            .map(|n| json!({ "active": true, "stock": { "stockLevel": n } }))
            .collect();
        let reason = (status == "outOfStock").then_some("SOLD_OUT");
        PriceSnapshot {
            watched_id: 1,
            fetched_at: Utc::now(),
            adult_promo_price: None,
            child_promo_price: None,
            raw_response: json!({ "payload": {
                "inventory": inventory,
                "stock": { "stockLevelStatus": status },
                "bookingEligibility": { "reason": reason },
                "bookingOfferingData": { "offerings": offerings } } }),
        }
    }

    #[test]
    fn back_in_stock() {
        let a = stock_alert(
            Some(&snap("outOfStock", 0, &[])),
            &snap("inStock", 12, &[4, 8]),
            false,
        );
        assert!(matches!(a, Some(StockAlert::BackInStock(s)) if s.left == Some(12)));
        // Coming back with only a few seats is still "back in stock".
        let a = stock_alert(
            Some(&snap("outOfStock", 0, &[])),
            &snap("lowStock", 2, &[2]),
            false,
        );
        assert!(matches!(a, Some(StockAlert::BackInStock(_))));
    }

    #[test]
    fn selling_out_alerts_on_the_drop_only() {
        let a = stock_alert(
            Some(&snap("inStock", 14, &[14])),
            &snap("lowStock", 8, &[8]),
            false,
        );
        assert!(matches!(a, Some(StockAlert::SellingOut(s)) if s.left == Some(8)));
        assert_eq!(
            stock_alert(
                Some(&snap("lowStock", 8, &[8])),
                &snap("lowStock", 2, &[2]),
                false
            ),
            None
        );
    }

    #[test]
    fn quiet_cases() {
        let sold_out = snap("outOfStock", 0, &[]);
        let in_stock = snap("inStock", 40, &[40]);
        // Selling out entirely, staying put, a booked item, a brand-new watch.
        assert_eq!(stock_alert(Some(&in_stock), &sold_out, false), None);
        assert_eq!(stock_alert(Some(&sold_out), &sold_out, false), None);
        assert_eq!(stock_alert(Some(&sold_out), &in_stock, true), None);
        assert_eq!(stock_alert(None, &in_stock, false), None);
        // A Princess snapshot says nothing about stock.
        let mut princess = in_stock.clone();
        princess.raw_response = json!({ "code": "WIFI" });
        assert_eq!(stock_alert(Some(&princess), &in_stock, false), None);
    }

    #[test]
    fn message() {
        let a = stock_alert(
            Some(&snap("outOfStock", 0, &[])),
            &snap("inStock", 12, &[4, 8]),
            false,
        )
        .unwrap();
        let (headline, text) = stock_alert_text(
            &a,
            "Fjord Valley",
            "Celebrity Apex · 7 nights",
            Some("$129.00 per person"),
        );
        assert_eq!(headline, "🟢 Back in stock: Fjord Valley");
        assert_eq!(
            text,
            "🟢 Back in stock: Fjord Valley\n🚢 Celebrity Apex · 7 nights\n$129.00 per person · 12 left (4 · 8 per departure)"
        );
        let a = StockAlert::SellingOut(Stock {
            level: StockLevel::Low,
            left: Some(2),
            departures: vec![],
        });
        let (_, text) = stock_alert_text(&a, "Kayak", "Apex", None);
        assert_eq!(text, "⏳ Selling out: Kayak\n🚢 Apex\nOnly 2 left");
    }
}
