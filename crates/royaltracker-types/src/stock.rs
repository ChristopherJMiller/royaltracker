//! Stock of an RCG (Royal Caribbean, Celebrity) add-on, read from the product
//! response a price snapshot stores (`raw_response`), so every snapshot ever
//! taken can say it, not only new ones.
//!
//! Live shape (Celebrity shore excursions, 2026-12-22):
//!   payload.stock.stockLevelStatus  "inStock" | "lowStock" | "outOfStock"
//!   payload.inventory               seats left across every departure; 9999 =
//!                                   not limited (Wi-Fi, drinks)
//!   payload.bookingEligibility      { allowed: false, reason: "SOLD_OUT" } when sold out
//!   payload.bookingOfferingData.offerings[].stock.stockLevel
//!                                   seats left in each departure (time slot)
//!
//! "lowStock" is the line's own call: 8 seats or fewer that day, while 14 was
//! still "inStock". A Princess snapshot has no such fields and reads as `None`.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StockLevel {
    InStock,
    Low,
    SoldOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stock {
    pub level: StockLevel,
    /// Seats (or units) left across every departure. `None` when the line
    /// doesn't limit the item.
    pub left: Option<u32>,
    /// Seats left in each departure, in the line's order; empty unless the
    /// item has more than one. The line doesn't name them (offering ids end
    /// `-A`, `-B`, ...).
    pub departures: Vec<u32>,
}

/// How RCG reports an item it doesn't limit.
const UNLIMITED: i64 = 9999;

fn limited(v: &serde_json::Value) -> Option<u32> {
    v.as_i64()
        .filter(|n| (0..UNLIMITED).contains(n))
        .and_then(|n| u32::try_from(n).ok())
}

impl Stock {
    /// `None` when the response says nothing about stock.
    pub fn from_raw(raw: &serde_json::Value) -> Option<Self> {
        let p = raw.get("payload")?;
        let status = p
            .pointer("/stock/stockLevelStatus")
            .and_then(|v| v.as_str());
        let reason = p
            .pointer("/bookingEligibility/reason")
            .and_then(|v| v.as_str());
        let level = match (status, reason) {
            (_, Some("SOLD_OUT")) | (Some("outOfStock"), _) => StockLevel::SoldOut,
            (Some("lowStock"), _) => StockLevel::Low,
            (Some("inStock"), _) => StockLevel::InStock,
            _ => return None,
        };
        if level == StockLevel::SoldOut {
            return Some(Self {
                level,
                left: Some(0),
                departures: Vec::new(),
            });
        }
        let departures: Vec<u32> = p
            .pointer("/bookingOfferingData/offerings")
            .and_then(|o| o.as_array())
            .map(|offerings| {
                offerings
                    .iter()
                    .filter(|o| o.get("active").and_then(|a| a.as_bool()).unwrap_or(true))
                    .filter_map(|o| o.pointer("/stock/stockLevel").and_then(limited))
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            level,
            left: p.get("inventory").and_then(limited),
            departures: if departures.len() > 1 {
                departures
            } else {
                Vec::new()
            },
        })
    }

    pub fn bookable(&self) -> bool {
        self.level != StockLevel::SoldOut
    }

    /// The most seats in any one departure: what a group can book together.
    pub fn most_in_one_departure(&self) -> Option<u32> {
        self.departures.iter().copied().max().or(self.left)
    }

    /// "Only 2 left", "41 left (1 · 15 · 25 per departure)", "Sold out";
    /// `None` for an item the line doesn't limit.
    pub fn describe(&self) -> Option<String> {
        if self.level == StockLevel::SoldOut {
            return Some("Sold out".to_string());
        }
        let left = self.left?;
        let mut s = if self.level == StockLevel::Low {
            format!("Only {left} left")
        } else {
            format!("{left} left")
        };
        if !self.departures.is_empty() {
            let each: Vec<String> = self.departures.iter().map(u32::to_string).collect();
            s.push_str(&format!(" ({} per departure)", each.join(" · ")));
        }
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn offering(id: &str, left: i64) -> serde_json::Value {
        json!({ "id": id, "active": true,
                "stock": { "stockLevel": left, "stockLevelStatus": "inStock" } })
    }

    /// Celebrity FM44, 2026-12-22.
    #[test]
    fn sold_out() {
        let raw = json!({ "status": 200, "payload": {
            "inventory": 0,
            "stock": { "stockLevel": 0, "stockLevelStatus": "outOfStock" },
            "bookingEligibility": { "allowed": false, "reason": "SOLD_OUT" },
            "bookingOfferingData": { "offerings": [] } } });
        let s = Stock::from_raw(&raw).unwrap();
        assert_eq!(
            s,
            Stock {
                level: StockLevel::SoldOut,
                left: Some(0),
                departures: vec![]
            }
        );
        assert!(!s.bookable());
        assert_eq!(s.describe().as_deref(), Some("Sold out"));
    }

    /// Celebrity YNV1: out of stock with another reason is still sold out.
    #[test]
    fn out_of_stock_with_another_reason() {
        let raw = json!({ "payload": {
            "inventory": 0,
            "stock": { "stockLevel": 0, "stockLevelStatus": "outOfStock" },
            "bookingEligibility": { "reason": "NO_STARTING_FROM_PRICE" } } });
        assert_eq!(Stock::from_raw(&raw).unwrap().level, StockLevel::SoldOut);
    }

    /// Celebrity OL50: the line's own "lowStock", one seat left.
    #[test]
    fn low() {
        let raw = json!({ "payload": {
            "inventory": 1,
            "stock": { "stockLevel": 1, "stockLevelStatus": "lowStock" },
            "bookingEligibility": { "allowed": true, "reason": null },
            "bookingOfferingData": { "offerings": [ offering("OL50-AX20270507-A", 1) ] } } });
        let s = Stock::from_raw(&raw).unwrap();
        assert_eq!(
            s,
            Stock {
                level: StockLevel::Low,
                left: Some(1),
                departures: vec![]
            }
        );
        assert_eq!(s.describe().as_deref(), Some("Only 1 left"));
    }

    /// Celebrity BN97: 41 seats, but one departure has a single one.
    #[test]
    fn departures() {
        let raw = json!({ "payload": {
            "inventory": 41,
            "stock": { "stockLevel": 9999, "stockLevelStatus": "inStock" },
            "bookingEligibility": { "allowed": true },
            "bookingOfferingData": { "offerings": [
                offering("BN97-AX20270507-A", 1),
                offering("BN97-AX20270507-B", 15),
                offering("BN97-AX20270507-C", 25),
                { "id": "BN97-AX20270507-D", "active": false, "stock": { "stockLevel": 40 } } ] } } });
        let s = Stock::from_raw(&raw).unwrap();
        assert_eq!(s.left, Some(41));
        assert_eq!(s.departures, vec![1, 15, 25]); // the inactive one is not on sale
        assert_eq!(s.most_in_one_departure(), Some(25));
        assert_eq!(
            s.describe().as_deref(),
            Some("41 left (1 · 15 · 25 per departure)")
        );
    }

    /// Celebrity Y9VA (drinks and Wi-Fi): 9999 means not limited.
    #[test]
    fn unlimited() {
        let raw = json!({ "payload": {
            "inventory": 9999,
            "stock": { "stockLevel": 9999, "stockLevelStatus": "inStock" },
            "bookingOfferingData": { "offerings": [ offering("Y9VA", 9999) ] } } });
        let s = Stock::from_raw(&raw).unwrap();
        assert_eq!(
            s,
            Stock {
                level: StockLevel::InStock,
                left: None,
                departures: vec![]
            }
        );
        assert_eq!(s.describe(), None);
        assert!(s.bookable());
    }

    #[test]
    fn princess_or_no_stock_fields_is_none() {
        assert_eq!(
            Stock::from_raw(&json!({ "code": "WIFI", "promo_cents": 1999 })),
            None
        );
        assert_eq!(Stock::from_raw(&json!({ "payload": { "id": "X" } })), None);
    }

    #[test]
    fn serializes_for_the_mini_app() {
        let s = Stock {
            level: StockLevel::Low,
            left: Some(2),
            departures: vec![],
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            json!({ "level": "low", "left": 2, "departures": [] })
        );
    }
}
