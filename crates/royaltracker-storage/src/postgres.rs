use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use royaltracker_types::{
    AlertMode, BookedItem, Booking, Brand, CruiseAccount, CruiseLine, Diff, PaidUnit,
    PriceSnapshot, PublicChannelKind, Sailing, User, WatchedProduct,
};
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::{PgPool, Row};
use std::str::FromStr;

use crate::repo::{
    ActiveAccount, BookedChanges, CatalogEntry, DeckPlan, HistoryPoint, NewCruiseAccount,
    NewPublicChannel, NewUser, PriceRepo, PublicPriceDto, PublicSubscriber, PublicSubscriptionRow,
    SailingDiff, SailingKey, SailingSnapshot, ScrapeTarget, ShipRef, StorageError, SubscriberInfo,
};

fn scope_to_opt(s: String) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[derive(Clone)]
pub struct PostgresRepo {
    pool: PgPool,
}

impl PostgresRepo {
    pub async fn connect(url: &str) -> Result<Self, StorageError> {
        // `min_connections(1)` forces the TLS handshake + auth round-trip to
        // happen at pool init instead of on the first query. Without this,
        // sqlx's "slow statement" warning fires on the first INSERT of a
        // freshly-started job because cold connection setup (~1s on this
        // cluster) is counted as part of the statement's execution time —
        // server-side the INSERT itself runs in <100ms (verified via
        // pg_stat_statements).
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .min_connections(1)
            .connect(url)
            .await?;
        Ok(Self { pool })
    }
}

fn row_to_booking(r: &PgRow) -> Result<Booking, sqlx::Error> {
    let brand_s: String = r.try_get("brand")?;
    Ok(Booking {
        reservation_id: r.try_get("reservation_id")?,
        brand: Brand::from_str(&brand_s).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        account_id: r.try_get("account_id")?,
        ship_code: r.try_get("ship_code")?,
        sail_date: r.try_get("sail_date")?,
        passenger_id: r.try_get("passenger_id")?,
        nights: r.try_get("nights")?,
        package_code: r.try_get("package_code")?,
        stateroom: r.try_get("stateroom")?,
        assigned_stateroom: r.try_get("assigned_stateroom")?,
        assigned_hidden_since: r.try_get("assigned_hidden_since")?,
        voyage_code: r.try_get("voyage_code")?,
        currency: r.try_get("currency")?,
        deck_name: r.try_get("deck_name")?,
        cabin_category: r.try_get("cabin_category")?,
    })
}

fn row_to_user_pg(r: &PgRow) -> Result<User, StorageError> {
    Ok(User {
        id: r.try_get("id")?,
        telegram_chat_id: r.try_get("telegram_chat_id")?,
        telegram_username: r.try_get("telegram_username")?,
        active: r.try_get("active")?,
    })
}

fn row_to_account_pg(r: &PgRow) -> Result<CruiseAccount, StorageError> {
    let line_s: String = r.try_get("cruise_line")?;
    Ok(CruiseAccount {
        id: r.try_get("id")?,
        user_id: r.try_get("user_id")?,
        line: CruiseLine::from_str(&line_s).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        login: r.try_get("login")?,
        password_ct: r.try_get("password_ct")?,
        password_nonce: r.try_get("password_nonce")?,
        active: r.try_get("active")?,
        last_login_at: r.try_get("last_login_at")?,
        last_login_error: r.try_get("last_login_error")?,
        login_failures_in_row: r.try_get("login_failures_in_row")?,
    })
}

const ACCOUNT_COLS: &str = "a.id, a.user_id, a.cruise_line, a.login, a.password_ct, a.password_nonce, a.active, a.last_login_at, a.last_login_error, a.login_failures_in_row";

/// Brand names of a cruise line, for `brand::text = ANY($n)` guards.
fn brand_names(line: CruiseLine) -> Vec<String> {
    line.brands()
        .iter()
        .map(|b| b.as_str().to_string())
        .collect()
}

async fn upsert_sailing_on(
    conn: &mut sqlx::PgConnection,
    k: &SailingKey<'_>,
    currency: Option<&str>,
) -> Result<i64, StorageError> {
    let row = sqlx::query(
        r#"INSERT INTO sailings (brand, ship_code, sail_date, voyage_code, currency, active)
           VALUES ($1::brand_kind, $2, $3, $4, $5, TRUE)
           ON CONFLICT (brand, ship_code, sail_date, voyage_code) DO UPDATE SET
               active = TRUE,
               currency = COALESCE(EXCLUDED.currency, sailings.currency)
           RETURNING id"#,
    )
    .bind(k.brand.as_str())
    .bind(k.ship_code)
    .bind(k.sail_date)
    .bind(k.voyage_code.unwrap_or(""))
    .bind(currency)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row.try_get::<i64, _>("id")?)
}

#[async_trait]
impl PriceRepo for PostgresRepo {
    async fn migrate(&self) -> Result<(), StorageError> {
        sqlx::migrate!("../../migrations/postgres")
            .run(&self.pool)
            .await?;
        Ok(())
    }

    async fn upsert_user(&self, u: &NewUser<'_>) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"
            INSERT INTO users (telegram_chat_id, telegram_username, active)
            VALUES ($1, $2, TRUE)
            ON CONFLICT (telegram_chat_id) DO UPDATE SET
                telegram_username = EXCLUDED.telegram_username,
                active = TRUE,
                updated_at = now()
            RETURNING id
            "#,
        )
        .bind(u.telegram_chat_id)
        .bind(u.telegram_username)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn get_user_by_chat_id(&self, chat_id: i64) -> Result<Option<User>, StorageError> {
        let row = sqlx::query(
            "SELECT id, telegram_chat_id, telegram_username, active FROM users WHERE telegram_chat_id = $1",
        )
        .bind(chat_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_user_pg).transpose()
    }

    async fn deactivate_user(&self, chat_id: i64) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE users SET active = FALSE, updated_at = now() WHERE telegram_chat_id = $1",
        )
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;
        // Unregistering deletes the stored cruise logins: linking a line later
        // must not silently resume scraping with the old credentials.
        sqlx::query(
            "DELETE FROM cruise_accounts WHERE user_id IN (SELECT id FROM users WHERE telegram_chat_id = $1)",
        )
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn upsert_cruise_account(&self, a: &NewCruiseAccount<'_>) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"
            INSERT INTO cruise_accounts (user_id, cruise_line, login, password_ct, password_nonce, active)
            VALUES ($1, $2, $3, $4, $5, TRUE)
            ON CONFLICT (user_id, cruise_line) DO UPDATE SET
                login = EXCLUDED.login,
                password_ct = EXCLUDED.password_ct,
                password_nonce = EXCLUDED.password_nonce,
                active = TRUE,
                last_login_error = NULL,
                login_failures_in_row = 0,
                updated_at = now()
            RETURNING id
            "#,
        )
        .bind(a.user_id)
        .bind(a.line.as_str())
        .bind(a.login)
        .bind(a.password_ct)
        .bind(a.password_nonce)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn list_cruise_accounts(&self, user_id: i64) -> Result<Vec<CruiseAccount>, StorageError> {
        let rows = sqlx::query(&format!(
            "SELECT {ACCOUNT_COLS} FROM cruise_accounts a WHERE a.user_id = $1 ORDER BY a.cruise_line"
        ))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_account_pg).collect()
    }

    async fn list_active_cruise_accounts(&self) -> Result<Vec<ActiveAccount>, StorageError> {
        let rows = sqlx::query(&format!(
            r#"SELECT {ACCOUNT_COLS}, u.telegram_chat_id, u.telegram_username,
                      u.active AS user_active
               FROM cruise_accounts a
               JOIN users u ON u.id = a.user_id
               WHERE a.active = TRUE AND u.active = TRUE
               ORDER BY a.id"#
        ))
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| -> Result<ActiveAccount, StorageError> {
                let account = row_to_account_pg(r)?;
                Ok(ActiveAccount {
                    user: User {
                        id: account.user_id,
                        telegram_chat_id: r.try_get("telegram_chat_id")?,
                        telegram_username: r.try_get("telegram_username")?,
                        active: r.try_get("user_active")?,
                    },
                    account,
                })
            })
            .collect()
    }

    async fn remove_cruise_account(
        &self,
        user_id: i64,
        line: CruiseLine,
    ) -> Result<bool, StorageError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            r#"DELETE FROM booking_subscribers
               WHERE user_id = $1 AND reservation_id IN (
                   SELECT reservation_id FROM bookings WHERE brand::text = ANY($2))"#,
        )
        .bind(user_id)
        .bind(brand_names(line))
        .execute(&mut *tx)
        .await?;
        let res =
            sqlx::query("DELETE FROM cruise_accounts WHERE user_id = $1 AND cruise_line = $2")
                .bind(user_id)
                .bind(line.as_str())
                .execute(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    async fn record_login_outcome(
        &self,
        account_id: i64,
        error: Option<&str>,
        failed: bool,
    ) -> Result<i32, StorageError> {
        let streak: Option<i32> = sqlx::query_scalar(
            r#"UPDATE cruise_accounts SET last_login_at = now(), last_login_error = $1,
                   login_failures_in_row = CASE WHEN $2 THEN login_failures_in_row + 1 ELSE 0 END,
                   updated_at = now()
               WHERE id = $3
               RETURNING login_failures_in_row"#,
        )
        .bind(error)
        .bind(failed)
        .bind(account_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(streak.unwrap_or(0))
    }

    async fn upsert_booking(&self, b: &Booking) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await?;
        let sailing_id = upsert_sailing_on(
            &mut tx,
            &SailingKey {
                brand: b.brand,
                ship_code: &b.ship_code,
                sail_date: b.sail_date,
                voyage_code: b.voyage_code.as_deref(),
            },
            b.currency.as_deref(),
        )
        .await?;
        // The WHERE on the DO UPDATE makes the cross-line guard atomic: a row of
        // the other cruise line is left untouched and reports 0 rows affected.
        let res = sqlx::query(
            r#"
            INSERT INTO bookings (reservation_id, brand, account_id, ship_code, sail_date,
                                  passenger_id, nights, package_code, stateroom, assigned_stateroom,
                                  voyage_code, currency, sailing_id, deck_name, cabin_category,
                                  assigned_hidden_since)
            VALUES ($1, $2::brand_kind, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $15, $16, $17)
            ON CONFLICT (reservation_id) DO UPDATE SET
                brand = EXCLUDED.brand,
                account_id = EXCLUDED.account_id,
                ship_code = EXCLUDED.ship_code,
                sail_date = EXCLUDED.sail_date,
                passenger_id = EXCLUDED.passenger_id,
                nights = EXCLUDED.nights,
                package_code = EXCLUDED.package_code,
                -- Keep previously-discovered cabin details if this refresh couldn't find
                -- them (e.g. a transient order-history or summary error) rather than
                -- blanking them out. Deck and category describe the cabin, so they
                -- follow it: a refresh that names a cabin brings its own details.
                stateroom = COALESCE(EXCLUDED.stateroom, bookings.stateroom),
                deck_name = CASE WHEN EXCLUDED.stateroom IS NULL THEN bookings.deck_name
                                 ELSE EXCLUDED.deck_name END,
                cabin_category = CASE WHEN EXCLUDED.stateroom IS NULL THEN bookings.cabin_category
                                      ELSE EXCLUDED.cabin_category END,
                assigned_stateroom = COALESCE(EXCLUDED.assigned_stateroom, bookings.assigned_stateroom),
                -- Royal masking the room keeps the last one we saw, dated from the first
                -- morning it went hidden; a real room or an official assignment ends that.
                assigned_hidden_since = CASE
                    WHEN EXCLUDED.assigned_stateroom IS NOT NULL
                      OR (EXCLUDED.stateroom IS NOT NULL AND EXCLUDED.stateroom <> 'GTY') THEN NULL
                    ELSE COALESCE(bookings.assigned_hidden_since, EXCLUDED.assigned_hidden_since) END,
                voyage_code = EXCLUDED.voyage_code,
                currency = EXCLUDED.currency,
                sailing_id = EXCLUDED.sailing_id,
                updated_at = now()
            WHERE bookings.brand::text = ANY($14)
            "#,
        )
        .bind(&b.reservation_id)
        .bind(b.brand.as_str())
        .bind(&b.account_id)
        .bind(&b.ship_code)
        .bind(b.sail_date)
        .bind(&b.passenger_id)
        .bind(b.nights)
        .bind(&b.package_code)
        .bind(&b.stateroom)
        .bind(&b.assigned_stateroom)
        .bind(&b.voyage_code)
        .bind(&b.currency)
        .bind(sailing_id)
        .bind(brand_names(b.brand.line()))
        .bind(&b.deck_name)
        .bind(&b.cabin_category)
        .bind(b.assigned_hidden_since)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() == 0 {
            // Dropping the tx rolls back the sailing upsert too.
            return Err(StorageError::CrossLineConflict {
                reservation_id: b.reservation_id.clone(),
            });
        }
        tx.commit().await?;
        Ok(())
    }

    async fn list_bookings(&self) -> Result<Vec<Booking>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT reservation_id, brand::text AS brand, account_id, ship_code,
                      sail_date, passenger_id, nights, package_code, stateroom, assigned_stateroom, assigned_hidden_since,
                      voyage_code, currency, deck_name, cabin_category
               FROM bookings ORDER BY sail_date"#,
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(row_to_booking)
            .collect::<Result<_, _>>()
            .map_err(Into::into)
    }

    async fn list_bookings_for_user(&self, user_id: i64) -> Result<Vec<Booking>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT b.reservation_id, b.brand::text AS brand, b.account_id, b.ship_code,
                      b.sail_date, b.passenger_id, b.nights, b.package_code,
                      b.stateroom, b.assigned_stateroom, b.assigned_hidden_since, b.voyage_code, b.currency,
                      b.deck_name, b.cabin_category
               FROM bookings b
               JOIN booking_subscribers s ON s.reservation_id = b.reservation_id
               WHERE s.user_id = $1
               ORDER BY b.sail_date"#,
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(row_to_booking)
            .collect::<Result<_, _>>()
            .map_err(Into::into)
    }

    async fn subscribe_user_to_booking(
        &self,
        reservation_id: &str,
        user_id: i64,
    ) -> Result<(), StorageError> {
        sqlx::query(
            r#"INSERT INTO booking_subscribers (reservation_id, user_id)
               VALUES ($1, $2)
               ON CONFLICT DO NOTHING"#,
        )
        .bind(reservation_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn user_owns_reservation(
        &self,
        user_id: i64,
        reservation_id: &str,
    ) -> Result<bool, StorageError> {
        let row = sqlx::query(
            "SELECT 1 AS hit FROM booking_subscribers WHERE user_id = $1 AND reservation_id = $2",
        )
        .bind(user_id)
        .bind(reservation_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some())
    }

    async fn list_subscribers_for_reservation(
        &self,
        reservation_id: &str,
    ) -> Result<Vec<SubscriberInfo>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT u.id AS user_id, u.telegram_chat_id, u.telegram_username
               FROM booking_subscribers s
               JOIN users u ON u.id = s.user_id
               WHERE s.reservation_id = $1 AND u.active = TRUE"#,
        )
        .bind(reservation_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| -> Result<SubscriberInfo, StorageError> {
                Ok(SubscriberInfo {
                    user_id: r.try_get("user_id")?,
                    telegram_chat_id: r.try_get("telegram_chat_id")?,
                    telegram_username: r.try_get("telegram_username")?,
                })
            })
            .collect()
    }

    async fn upsert_watched(
        &self,
        reservation_id: &str,
        category_prefix: &str,
        product_code: &str,
        label: Option<&str>,
    ) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"
            INSERT INTO products_watched (reservation_id, category_prefix, product_code, label, active)
            VALUES ($1, $2, $3, $4, TRUE)
            ON CONFLICT (reservation_id, product_code) DO UPDATE SET
                label = COALESCE(EXCLUDED.label, products_watched.label),
                active = TRUE,
                dismissed_at = NULL
            RETURNING id
            "#,
        )
        .bind(reservation_id)
        .bind(category_prefix)
        .bind(product_code)
        .bind(label)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn list_active_watched(&self) -> Result<Vec<WatchedProduct>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT id, reservation_id, category_prefix, product_code, label, active,
                      alert_mode::text AS alert_mode, alert_threshold, alert_on_paid
               FROM products_watched WHERE active = TRUE"#,
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_watched_pg).collect()
    }

    async fn set_watch_alert(
        &self,
        watched_id: i64,
        mode: AlertMode,
        threshold: Option<f64>,
    ) -> Result<(), StorageError> {
        sqlx::query(
            "UPDATE products_watched SET alert_mode = $1::alert_mode_kind, alert_threshold = $2, alert_on_paid = FALSE WHERE id = $3",
        )
        .bind(mode.as_str())
        .bind(threshold)
        .bind(watched_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn deactivate_watched(&self, watched_id: i64) -> Result<(), StorageError> {
        sqlx::query(
            "UPDATE products_watched SET active = FALSE, dismissed_at = now() WHERE id = $1",
        )
        .bind(watched_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_watch_alert_on_paid(&self, watched_id: i64) -> Result<(), StorageError> {
        sqlx::query("UPDATE products_watched SET alert_on_paid = TRUE WHERE id = $1")
            .bind(watched_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn replace_booked_items(
        &self,
        reservation_id: &str,
        items: &[BookedItem],
    ) -> Result<BookedChanges, StorageError> {
        let mut tx = self.pool.begin().await?;
        let mut previous: std::collections::HashSet<String> =
            sqlx::query("SELECT product_code FROM booked_items WHERE reservation_id = $1")
                .bind(reservation_id)
                .fetch_all(&mut *tx)
                .await?
                .iter()
                .map(|r| r.try_get("product_code"))
                .collect::<Result<_, _>>()?;

        let mut changes = BookedChanges::default();
        for it in items {
            if !previous.remove(&it.product_code) {
                changes.added.push(it.clone());
            }
            // SET expressions see the old row, so the paid_total comparison
            // is against what was stored before this write.
            sqlx::query(
                r#"
                INSERT INTO booked_items (reservation_id, product_code, category_prefix, title, unit,
                                          adults, children, paid_total, paid_each, currency,
                                          last_alert_total, orders_read_at)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NULL, $11)
                ON CONFLICT (reservation_id, product_code) DO UPDATE SET
                    category_prefix  = EXCLUDED.category_prefix,
                    title            = EXCLUDED.title,
                    unit             = EXCLUDED.unit,
                    adults           = EXCLUDED.adults,
                    children         = EXCLUDED.children,
                    last_alert_total = CASE WHEN ABS(booked_items.paid_total - EXCLUDED.paid_total) > 0.005
                                            THEN NULL ELSE booked_items.last_alert_total END,
                    paid_total       = EXCLUDED.paid_total,
                    paid_each        = EXCLUDED.paid_each,
                    currency         = EXCLUDED.currency,
                    orders_read_at   = EXCLUDED.orders_read_at
                "#,
            )
            .bind(reservation_id)
            .bind(&it.product_code)
            .bind(&it.category_prefix)
            .bind(&it.title)
            .bind(it.unit.as_str())
            .bind(it.adults as i32)
            .bind(it.children as i32)
            .bind(it.paid_total)
            .bind(it.paid_each)
            .bind(&it.currency)
            .bind(it.orders_read_at)
            .execute(&mut *tx)
            .await?;
        }

        let mut removed: Vec<String> = previous.into_iter().collect();
        removed.sort();
        for code in &removed {
            sqlx::query("DELETE FROM booked_items WHERE reservation_id = $1 AND product_code = $2")
                .bind(reservation_id)
                .bind(code)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        changes.removed = removed;
        Ok(changes)
    }

    async fn list_booked_items(
        &self,
        reservation_id: &str,
    ) -> Result<Vec<BookedItem>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT reservation_id, product_code, category_prefix, title, unit, adults, children,
                      paid_total, paid_each, currency, last_alert_total, orders_read_at
               FROM booked_items WHERE reservation_id = $1 ORDER BY product_code"#,
        )
        .bind(reservation_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_booked_pg).collect()
    }

    async fn set_booked_last_alert(
        &self,
        reservation_id: &str,
        product_code: &str,
        total: f64,
    ) -> Result<(), StorageError> {
        sqlx::query(
            "UPDATE booked_items SET last_alert_total = $3 WHERE reservation_id = $1 AND product_code = $2",
        )
        .bind(reservation_id)
        .bind(product_code)
        .bind(total)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn ensure_booked_watch(
        &self,
        reservation_id: &str,
        category_prefix: &str,
        product_code: &str,
        label: &str,
    ) -> Result<Option<i64>, StorageError> {
        let existing = sqlx::query(
            "SELECT id, dismissed_at IS NOT NULL AS dismissed FROM products_watched WHERE reservation_id = $1 AND product_code = $2",
        )
        .bind(reservation_id)
        .bind(product_code)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = existing else {
            let row = sqlx::query(
                r#"INSERT INTO products_watched (reservation_id, category_prefix, product_code, label, active, alert_on_paid)
                   VALUES ($1, $2, $3, $4, TRUE, TRUE) RETURNING id"#,
            )
            .bind(reservation_id)
            .bind(category_prefix)
            .bind(product_code)
            .bind(label)
            .fetch_one(&self.pool)
            .await?;
            return Ok(Some(row.try_get("id")?));
        };
        if row.try_get::<bool, _>("dismissed")? {
            return Ok(None);
        }
        let id: i64 = row.try_get("id")?;
        sqlx::query(
            "UPDATE products_watched SET active = TRUE, alert_on_paid = TRUE WHERE id = $1",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(Some(id))
    }

    async fn release_booked_watch(
        &self,
        reservation_id: &str,
        product_code: &str,
    ) -> Result<(), StorageError> {
        sqlx::query(
            r#"UPDATE products_watched
               SET alert_on_paid = FALSE, alert_mode = 'any_drop'::alert_mode_kind, alert_threshold = NULL
               WHERE reservation_id = $1 AND product_code = $2 AND alert_on_paid"#,
        )
        .bind(reservation_id)
        .bind(product_code)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn insert_snapshot(&self, s: &PriceSnapshot) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"
            INSERT INTO price_snapshots (watched_id, fetched_at, adult_promo_price, child_promo_price, raw_response)
            VALUES ($1, $2, $3, $4, $5)
            RETURNING id
            "#,
        )
        .bind(s.watched_id)
        .bind(s.fetched_at)
        .bind(s.adult_promo_price)
        .bind(s.child_promo_price)
        .bind(&s.raw_response)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn latest_snapshot(
        &self,
        watched_id: i64,
    ) -> Result<Option<PriceSnapshot>, StorageError> {
        let row = sqlx::query(
            r#"
            SELECT watched_id, fetched_at, adult_promo_price, child_promo_price, raw_response
            FROM price_snapshots
            WHERE watched_id = $1
            ORDER BY fetched_at DESC
            LIMIT 1
            "#,
        )
        .bind(watched_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|r| {
            Ok::<_, StorageError>(PriceSnapshot {
                watched_id: r.try_get("watched_id")?,
                fetched_at: r.try_get("fetched_at")?,
                adult_promo_price: r.try_get("adult_promo_price")?,
                child_promo_price: r.try_get("child_promo_price")?,
                raw_response: r.try_get("raw_response")?,
            })
        })
        .transpose()
    }

    async fn insert_diff(&self, d: &Diff) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"
            INSERT INTO diffs (watched_id, detected_at, old_price, new_price, delta_pct, notified)
            VALUES ($1, $2, $3, $4, $5, $6)
            RETURNING id
            "#,
        )
        .bind(d.watched_id)
        .bind(d.detected_at)
        .bind(d.old_price)
        .bind(d.new_price)
        .bind(d.delta_pct)
        .bind(d.notified)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn unnotified_diffs(&self) -> Result<Vec<Diff>, StorageError> {
        let rows = sqlx::query(
            r#"
            SELECT id, watched_id, detected_at, old_price, new_price, delta_pct, notified
            FROM diffs
            WHERE notified = FALSE
            ORDER BY detected_at
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        rows.iter()
            .map(|r| -> Result<Diff, StorageError> {
                Ok(Diff {
                    watched_id: r.try_get("watched_id")?,
                    detected_at: r.try_get("detected_at")?,
                    old_price: r.try_get("old_price")?,
                    new_price: r.try_get("new_price")?,
                    delta_pct: r.try_get("delta_pct")?,
                    notified: r.try_get("notified")?,
                })
            })
            .collect()
    }

    async fn mark_notified(&self, ids: &[i64]) -> Result<(), StorageError> {
        if ids.is_empty() {
            return Ok(());
        }
        sqlx::query("UPDATE diffs SET notified = TRUE WHERE id = ANY($1)")
            .bind(ids)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn upsert_catalog_entry(&self, e: &CatalogEntry) -> Result<(), StorageError> {
        sqlx::query(
            r#"
            INSERT INTO catalog_cache (reservation_id, category_id, category_name,
                                       product_code, title, summary, starting_price, currency,
                                       price_label, base_price_label, unit_label)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            ON CONFLICT (reservation_id, category_id, product_code) DO UPDATE SET
                category_name    = EXCLUDED.category_name,
                title            = EXCLUDED.title,
                summary          = EXCLUDED.summary,
                starting_price   = EXCLUDED.starting_price,
                currency         = EXCLUDED.currency,
                price_label      = EXCLUDED.price_label,
                base_price_label = EXCLUDED.base_price_label,
                unit_label       = EXCLUDED.unit_label,
                fetched_at       = now()
            "#,
        )
        .bind(&e.reservation_id)
        .bind(&e.category_id)
        .bind(&e.category_name)
        .bind(&e.product_code)
        .bind(&e.title)
        .bind(&e.summary)
        .bind(e.starting_price)
        .bind(&e.currency)
        .bind(&e.price_label)
        .bind(&e.base_price_label)
        .bind(&e.unit_label)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn search_catalog(
        &self,
        user_id: i64,
        q: &str,
        limit: i64,
    ) -> Result<Vec<CatalogEntry>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT reservation_id, category_id, category_name, product_code,
                      title, summary, starting_price, currency,
                      price_label, base_price_label, unit_label
               FROM catalog_cache
               WHERE title ILIKE $1
                 AND reservation_id IN (
                     SELECT reservation_id FROM booking_subscribers WHERE user_id = $4)
               ORDER BY ts_rank(to_tsvector('english', title), plainto_tsquery('english', $2)) DESC,
                        title
               LIMIT $3"#,
        )
        .bind(format!("%{}%", q.replace('%', "\\%")))
        .bind(q)
        .bind(limit)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_catalog_pg).collect()
    }

    async fn list_catalog_by_reservation(
        &self,
        reservation_id: &str,
    ) -> Result<Vec<CatalogEntry>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT reservation_id, category_id, category_name, product_code,
                      title, summary, starting_price, currency,
                      price_label, base_price_label, unit_label
               FROM catalog_cache
               WHERE reservation_id = $1
               ORDER BY category_name, title"#,
        )
        .bind(reservation_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_catalog_pg).collect()
    }

    async fn snapshot_history(
        &self,
        watched_id: i64,
        limit: i64,
    ) -> Result<Vec<HistoryPoint>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT fetched_at, adult_promo_price
               FROM price_snapshots
               WHERE watched_id = $1
               ORDER BY fetched_at DESC
               LIMIT $2"#,
        )
        .bind(watched_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| -> Result<HistoryPoint, StorageError> {
                Ok(HistoryPoint {
                    fetched_at: r.try_get("fetched_at")?,
                    adult_promo_price: r.try_get("adult_promo_price")?,
                })
            })
            .collect()
    }

    async fn get_deck_plan(
        &self,
        brand: Brand,
        ship_code: &str,
        deck: i32,
    ) -> Result<Option<DeckPlan>, StorageError> {
        let row = sqlx::query(
            "SELECT brand::text AS brand, ship_code, deck, image_url, sourced_at FROM deck_plans WHERE brand = $1::brand_kind AND ship_code = $2 AND deck = $3",
        )
        .bind(brand.as_str())
        .bind(ship_code)
        .bind(deck)
        .fetch_optional(&self.pool)
        .await?;

        Ok(match row {
            Some(r) => {
                let brand_s: String = r.try_get("brand")?;
                Some(DeckPlan {
                    brand: parse_brand_pg(&brand_s)?,
                    ship_code: r.try_get("ship_code")?,
                    deck: r.try_get("deck")?,
                    image_url: r.try_get("image_url")?,
                    sourced_at: r.try_get("sourced_at")?,
                })
            }
            None => None,
        })
    }

    async fn upsert_deck_plan(&self, dp: &DeckPlan) -> Result<(), StorageError> {
        sqlx::query(
            r#"INSERT INTO deck_plans (brand, ship_code, deck, image_url, sourced_at)
               VALUES ($1::brand_kind, $2, $3, $4, $5)
               ON CONFLICT (brand, ship_code, deck) DO UPDATE SET
                   image_url = EXCLUDED.image_url,
                   sourced_at = EXCLUDED.sourced_at"#,
        )
        .bind(dp.brand.as_str())
        .bind(&dp.ship_code)
        .bind(dp.deck)
        .bind(&dp.image_url)
        .bind(dp.sourced_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ============================================================
    // Public tier
    // ============================================================

    async fn upsert_sailing(
        &self,
        k: &SailingKey<'_>,
        currency: Option<&str>,
    ) -> Result<i64, StorageError> {
        let mut conn = self.pool.acquire().await?;
        upsert_sailing_on(&mut conn, k, currency).await
    }

    async fn get_sailing(&self, k: &SailingKey<'_>) -> Result<Option<Sailing>, StorageError> {
        let row = sqlx::query(
            "SELECT id, brand::text AS brand, ship_code, sail_date, voyage_code, currency FROM sailings WHERE brand = $1::brand_kind AND ship_code = $2 AND sail_date = $3 AND voyage_code = $4",
        )
        .bind(k.brand.as_str())
        .bind(k.ship_code)
        .bind(k.sail_date)
        .bind(k.voyage_code.unwrap_or(""))
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_sailing_pg).transpose()
    }

    async fn list_sailings_to_scrape(&self) -> Result<Vec<ScrapeTarget>, StorageError> {
        // A sailing that has left can't sell add-ons any more (same rule as
        // `Booking::has_departed`), so it stops being swept on sail day.
        let today = Utc::now().date_naive();
        let rows = sqlx::query(
            r#"SELECT t.id AS tracked_id, s.brand::text AS brand, s.ship_code, s.sail_date,
                      t.product_code, t.category_prefix, t.account_scope, t.consecutive_failures,
                      s.voyage_code, s.currency
               FROM tracked_products t
               JOIN sailings s ON s.id = t.sailing_id
               WHERE t.active = TRUE AND s.active = TRUE AND t.account_scope = ''
                 AND s.sail_date > $1
               ORDER BY s.brand, s.ship_code, s.sail_date, s.voyage_code"#,
        )
        .bind(today)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_scrape_target_pg).collect()
    }

    async fn upsert_tracked_product(
        &self,
        sailing_id: i64,
        product_code: &str,
        category_prefix: &str,
        label: Option<&str>,
        account_scope: Option<&str>,
    ) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"INSERT INTO tracked_products (sailing_id, product_code, category_prefix, label, account_scope, active)
               VALUES ($1, $2, $3, $4, $5, TRUE)
               ON CONFLICT (sailing_id, product_code, account_scope) DO UPDATE SET
                   label = COALESCE(EXCLUDED.label, tracked_products.label),
                   category_prefix = EXCLUDED.category_prefix,
                   active = TRUE
               RETURNING id"#,
        )
        .bind(sailing_id)
        .bind(product_code)
        .bind(category_prefix)
        .bind(label)
        .bind(account_scope.unwrap_or(""))
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn record_public_price(
        &self,
        tracked_id: i64,
        snap: &SailingSnapshot,
    ) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"INSERT INTO sailing_price_snapshots
                   (tracked_id, fetched_at, adult_promo_price, child_promo_price, base_price, promo_present, raw_response)
               VALUES ($1, $2, $3, $4, $5, $6, $7)
               ON CONFLICT (tracked_id, fetched_at) DO UPDATE SET
                   adult_promo_price = EXCLUDED.adult_promo_price,
                   child_promo_price = EXCLUDED.child_promo_price,
                   base_price = EXCLUDED.base_price,
                   promo_present = EXCLUDED.promo_present,
                   raw_response = EXCLUDED.raw_response
               RETURNING id"#,
        )
        .bind(tracked_id)
        .bind(snap.fetched_at)
        .bind(snap.adult_promo_price)
        .bind(snap.child_promo_price)
        .bind(snap.base_price)
        .bind(snap.promo_present)
        .bind(&snap.raw_response)
        .fetch_one(&self.pool)
        .await?;
        sqlx::query(
            "UPDATE tracked_products SET consecutive_failures = 0, last_error = NULL, last_fetch_at = now(), last_success_at = now() WHERE id = $1",
        )
        .bind(tracked_id)
        .execute(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn latest_sailing_snapshot(
        &self,
        tracked_id: i64,
    ) -> Result<Option<SailingSnapshot>, StorageError> {
        let row = sqlx::query(
            r#"SELECT tracked_id, fetched_at, adult_promo_price, child_promo_price, base_price, promo_present, raw_response
               FROM sailing_price_snapshots
               WHERE tracked_id = $1
               ORDER BY fetched_at DESC
               LIMIT 1"#,
        )
        .bind(tracked_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_sailing_snapshot_pg).transpose()
    }

    async fn sailing_snapshot_history(
        &self,
        tracked_id: i64,
        limit: i64,
    ) -> Result<Vec<HistoryPoint>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT fetched_at, adult_promo_price FROM sailing_price_snapshots
               WHERE tracked_id = $1 ORDER BY fetched_at DESC LIMIT $2"#,
        )
        .bind(tracked_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| -> Result<HistoryPoint, StorageError> {
                Ok(HistoryPoint {
                    fetched_at: r.try_get("fetched_at")?,
                    adult_promo_price: r.try_get("adult_promo_price")?,
                })
            })
            .collect()
    }

    async fn note_fetch_failure(&self, tracked_id: i64, err: &str) -> Result<(), StorageError> {
        sqlx::query(
            "UPDATE tracked_products SET consecutive_failures = consecutive_failures + 1, last_error = $1, last_fetch_at = now() WHERE id = $2",
        )
        .bind(err)
        .bind(tracked_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_public_ships(&self) -> Result<Vec<ShipRef>, StorageError> {
        let rows = sqlx::query(
            "SELECT DISTINCT brand::text AS brand, ship_code FROM sailings WHERE active = TRUE ORDER BY ship_code",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_shipref_pg).collect()
    }

    async fn list_public_sailings(
        &self,
        brand: Brand,
        ship_code: &str,
    ) -> Result<Vec<NaiveDate>, StorageError> {
        let rows = sqlx::query(
            "SELECT sail_date FROM sailings WHERE brand = $1::brand_kind AND ship_code = $2 AND active = TRUE ORDER BY sail_date",
        )
        .bind(brand.as_str())
        .bind(ship_code)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| -> Result<NaiveDate, StorageError> { Ok(r.try_get("sail_date")?) })
            .collect()
    }

    async fn latest_sailing_prices(
        &self,
        k: &SailingKey<'_>,
    ) -> Result<Vec<PublicPriceDto>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT t.product_code, t.category_prefix, t.label,
                      sp.adult_promo_price, sp.base_price, sp.fetched_at, s.currency,
                      sp.unit_label
               FROM tracked_products t
               JOIN sailings s ON s.id = t.sailing_id
               LEFT JOIN LATERAL (
                   SELECT adult_promo_price, base_price, fetched_at,
                          raw_response->>'unit_label' AS unit_label
                   FROM sailing_price_snapshots
                   WHERE tracked_id = t.id ORDER BY fetched_at DESC LIMIT 1
               ) sp ON TRUE
               WHERE s.brand = $1::brand_kind AND s.ship_code = $2 AND s.sail_date = $3
                 AND s.voyage_code = $4
                 AND t.account_scope = '' AND t.active = TRUE
               ORDER BY t.category_prefix, t.label"#,
        )
        .bind(k.brand.as_str())
        .bind(k.ship_code)
        .bind(k.sail_date)
        .bind(k.voyage_code.unwrap_or(""))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_public_price_pg).collect()
    }

    async fn upsert_public_channel(&self, ch: &NewPublicChannel<'_>) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"INSERT INTO public_channels (kind, endpoint, p256dh, auth, device_token, verified)
               VALUES ($1::channel_kind, $2, $3, $4, $5, $6)
               ON CONFLICT (kind, endpoint) DO UPDATE SET
                   p256dh = EXCLUDED.p256dh,
                   auth = EXCLUDED.auth,
                   device_token = COALESCE(EXCLUDED.device_token, public_channels.device_token),
                   verified = (public_channels.verified OR EXCLUDED.verified),
                   last_seen_at = now()
               RETURNING id"#,
        )
        .bind(ch.kind.as_str())
        .bind(ch.endpoint)
        .bind(ch.p256dh)
        .bind(ch.auth)
        .bind(ch.device_token)
        .bind(ch.verified)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn subscribe_public(
        &self,
        channel_id: i64,
        tracked_id: i64,
        mode: AlertMode,
        threshold: Option<f64>,
    ) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"INSERT INTO public_subscriptions (channel_id, tracked_id, alert_mode, alert_threshold, active)
               VALUES ($1, $2, $3::alert_mode_kind, $4, TRUE)
               ON CONFLICT (channel_id, tracked_id) DO UPDATE SET
                   alert_mode = EXCLUDED.alert_mode,
                   alert_threshold = EXCLUDED.alert_threshold,
                   active = TRUE
               RETURNING id"#,
        )
        .bind(channel_id)
        .bind(tracked_id)
        .bind(mode.as_str())
        .bind(threshold)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn list_public_subscriptions_for(
        &self,
        tracked_id: i64,
    ) -> Result<Vec<PublicSubscriber>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT ps.id AS subscription_id, c.id AS channel_id, c.kind::text AS kind, c.endpoint,
                      c.p256dh, c.auth, ps.alert_mode::text AS alert_mode, ps.alert_threshold
               FROM public_subscriptions ps
               JOIN public_channels c ON c.id = ps.channel_id
               WHERE ps.tracked_id = $1 AND ps.active = TRUE"#,
        )
        .bind(tracked_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_public_subscriber_pg).collect()
    }

    async fn list_public_subscriptions_for_device(
        &self,
        device_token: &str,
    ) -> Result<Vec<PublicSubscriptionRow>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT ps.id AS subscription_id, ps.tracked_id, s.brand::text AS brand, s.ship_code, s.sail_date,
                      t.product_code, t.label, c.kind::text AS channel_kind,
                      ps.alert_mode::text AS alert_mode, ps.alert_threshold,
                      s.voyage_code, s.currency,
                      (SELECT adult_promo_price FROM sailing_price_snapshots
                       WHERE tracked_id = t.id ORDER BY fetched_at DESC LIMIT 1) AS latest_promo_price
               FROM public_subscriptions ps
               JOIN public_channels c ON c.id = ps.channel_id
               JOIN tracked_products t ON t.id = ps.tracked_id
               JOIN sailings s ON s.id = t.sailing_id
               WHERE c.device_token = $1 AND ps.active = TRUE
               ORDER BY s.sail_date"#,
        )
        .bind(device_token)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_public_sub_row_pg).collect()
    }

    async fn deactivate_public_subscription(
        &self,
        subscription_id: i64,
        device_token: &str,
    ) -> Result<bool, StorageError> {
        let res = sqlx::query(
            r#"UPDATE public_subscriptions SET active = FALSE
               WHERE id = $1 AND channel_id IN (
                   SELECT id FROM public_channels WHERE device_token = $2)"#,
        )
        .bind(subscription_id)
        .bind(device_token)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn deactivate_channel_by_endpoint(&self, endpoint: &str) -> Result<(), StorageError> {
        sqlx::query(
            r#"UPDATE public_subscriptions SET active = FALSE
               WHERE channel_id IN (SELECT id FROM public_channels WHERE endpoint = $1)"#,
        )
        .bind(endpoint)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn insert_sailing_diff(&self, d: &SailingDiff) -> Result<i64, StorageError> {
        let row = sqlx::query(
            r#"INSERT INTO sailing_diffs (tracked_id, detected_at, old_price, new_price, delta_pct, notified)
               VALUES ($1, $2, $3, $4, $5, $6) RETURNING id"#,
        )
        .bind(d.tracked_id)
        .bind(d.detected_at)
        .bind(d.old_price)
        .bind(d.new_price)
        .bind(d.delta_pct)
        .bind(d.notified)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("id")?)
    }

    async fn unnotified_sailing_diffs(&self) -> Result<Vec<SailingDiff>, StorageError> {
        let rows = sqlx::query(
            r#"SELECT id, tracked_id, detected_at, old_price, new_price, delta_pct, notified
               FROM sailing_diffs WHERE notified = FALSE ORDER BY detected_at"#,
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_sailing_diff_pg).collect()
    }

    async fn mark_sailing_notified(&self, ids: &[i64]) -> Result<(), StorageError> {
        if ids.is_empty() {
            return Ok(());
        }
        sqlx::query("UPDATE sailing_diffs SET notified = TRUE WHERE id = ANY($1)")
            .bind(ids)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

fn row_to_watched_pg(r: &PgRow) -> Result<WatchedProduct, StorageError> {
    let mode_s: String = r.try_get("alert_mode")?;
    Ok(WatchedProduct {
        id: r.try_get("id")?,
        reservation_id: r.try_get("reservation_id")?,
        category_prefix: r.try_get("category_prefix")?,
        product_code: r.try_get("product_code")?,
        label: r.try_get("label")?,
        active: r.try_get("active")?,
        alert_mode: AlertMode::from_str(&mode_s).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        alert_threshold: r.try_get("alert_threshold")?,
        alert_on_paid: r.try_get("alert_on_paid")?,
    })
}

fn row_to_booked_pg(r: &PgRow) -> Result<BookedItem, StorageError> {
    let unit_s: String = r.try_get("unit")?;
    Ok(BookedItem {
        reservation_id: r.try_get("reservation_id")?,
        category_prefix: r.try_get("category_prefix")?,
        product_code: r.try_get("product_code")?,
        title: r.try_get("title")?,
        unit: PaidUnit::from_str(&unit_s).map_err(|e| sqlx::Error::Decode(e.into()))?,
        adults: r.try_get::<i32, _>("adults")? as u32,
        children: r.try_get::<i32, _>("children")? as u32,
        paid_total: r.try_get("paid_total")?,
        paid_each: r.try_get("paid_each")?,
        currency: r.try_get("currency")?,
        last_alert_total: r.try_get("last_alert_total")?,
        orders_read_at: r.try_get("orders_read_at")?,
    })
}

fn row_to_catalog_pg(r: &PgRow) -> Result<CatalogEntry, StorageError> {
    Ok(CatalogEntry {
        reservation_id: r.try_get("reservation_id")?,
        category_id: r.try_get("category_id")?,
        category_name: r.try_get("category_name")?,
        product_code: r.try_get("product_code")?,
        title: r.try_get("title")?,
        summary: r.try_get("summary")?,
        starting_price: r.try_get("starting_price")?,
        currency: r.try_get("currency")?,
        price_label: r.try_get("price_label")?,
        base_price_label: r.try_get("base_price_label")?,
        unit_label: r.try_get("unit_label")?,
    })
}

fn parse_brand_pg(s: &str) -> Result<Brand, StorageError> {
    Brand::from_str(s).map_err(|e| StorageError::from(sqlx::Error::Decode(Box::new(e))))
}

fn row_to_sailing_pg(r: &PgRow) -> Result<Sailing, StorageError> {
    let brand_s: String = r.try_get("brand")?;
    Ok(Sailing {
        id: r.try_get("id")?,
        brand: parse_brand_pg(&brand_s)?,
        ship_code: r.try_get("ship_code")?,
        sail_date: r.try_get("sail_date")?,
        voyage_code: scope_to_opt(r.try_get("voyage_code")?),
        currency: r.try_get("currency")?,
    })
}

fn row_to_scrape_target_pg(r: &PgRow) -> Result<ScrapeTarget, StorageError> {
    let brand_s: String = r.try_get("brand")?;
    let scope: String = r.try_get("account_scope")?;
    Ok(ScrapeTarget {
        tracked_id: r.try_get("tracked_id")?,
        brand: parse_brand_pg(&brand_s)?,
        ship_code: r.try_get("ship_code")?,
        sail_date: r.try_get("sail_date")?,
        product_code: r.try_get("product_code")?,
        category_prefix: r.try_get("category_prefix")?,
        account_scope: scope_to_opt(scope),
        consecutive_failures: r.try_get("consecutive_failures")?,
        voyage_code: scope_to_opt(r.try_get("voyage_code")?),
        currency: r.try_get("currency")?,
    })
}

fn row_to_sailing_snapshot_pg(r: &PgRow) -> Result<SailingSnapshot, StorageError> {
    Ok(SailingSnapshot {
        tracked_id: r.try_get("tracked_id")?,
        fetched_at: r.try_get("fetched_at")?,
        adult_promo_price: r.try_get("adult_promo_price")?,
        child_promo_price: r.try_get("child_promo_price")?,
        base_price: r.try_get("base_price")?,
        promo_present: r.try_get("promo_present")?,
        raw_response: r.try_get("raw_response")?,
    })
}

fn row_to_shipref_pg(r: &PgRow) -> Result<ShipRef, StorageError> {
    let brand_s: String = r.try_get("brand")?;
    let ship_code: String = r.try_get("ship_code")?;
    let brand = parse_brand_pg(&brand_s)?;
    let ship_name = royaltracker_types::ship_name(brand, &ship_code).map(|s| s.to_string());
    Ok(ShipRef {
        brand,
        ship_code,
        ship_name,
    })
}

fn row_to_public_price_pg(r: &PgRow) -> Result<PublicPriceDto, StorageError> {
    let promo: Option<f64> = r.try_get("adult_promo_price")?;
    let base: Option<f64> = r.try_get("base_price")?;
    let fetched_at: Option<DateTime<Utc>> = r.try_get("fetched_at")?;
    let currency: Option<String> = r.try_get("currency")?;
    let cur = currency.as_deref();
    Ok(PublicPriceDto {
        product_code: r.try_get("product_code")?,
        category: r.try_get("category_prefix")?,
        title: r.try_get("label")?,
        promo_price: promo,
        base_price: base,
        price_label: promo.map(|v| royaltracker_types::format_money(v, cur)),
        base_price_label: base.map(|v| royaltracker_types::format_money(v, cur)),
        unit_label: r.try_get("unit_label")?,
        fetched_at,
        currency,
    })
}

fn row_to_public_subscriber_pg(r: &PgRow) -> Result<PublicSubscriber, StorageError> {
    let kind_s: String = r.try_get("kind")?;
    let mode_s: String = r.try_get("alert_mode")?;
    Ok(PublicSubscriber {
        subscription_id: r.try_get("subscription_id")?,
        channel_id: r.try_get("channel_id")?,
        kind: PublicChannelKind::from_str(&kind_s).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        endpoint: r.try_get("endpoint")?,
        p256dh: r.try_get("p256dh")?,
        auth: r.try_get("auth")?,
        alert_mode: AlertMode::from_str(&mode_s).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        alert_threshold: r.try_get("alert_threshold")?,
    })
}

fn row_to_public_sub_row_pg(r: &PgRow) -> Result<PublicSubscriptionRow, StorageError> {
    let brand_s: String = r.try_get("brand")?;
    let kind_s: String = r.try_get("channel_kind")?;
    let mode_s: String = r.try_get("alert_mode")?;
    Ok(PublicSubscriptionRow {
        subscription_id: r.try_get("subscription_id")?,
        tracked_id: r.try_get("tracked_id")?,
        brand: parse_brand_pg(&brand_s)?,
        ship_code: r.try_get("ship_code")?,
        sail_date: r.try_get("sail_date")?,
        product_code: r.try_get("product_code")?,
        label: r.try_get("label")?,
        channel_kind: PublicChannelKind::from_str(&kind_s)
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        alert_mode: AlertMode::from_str(&mode_s).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        alert_threshold: r.try_get("alert_threshold")?,
        latest_promo_price: r.try_get("latest_promo_price")?,
        voyage_code: scope_to_opt(r.try_get("voyage_code")?),
        currency: r.try_get("currency")?,
    })
}

fn row_to_sailing_diff_pg(r: &PgRow) -> Result<SailingDiff, StorageError> {
    Ok(SailingDiff {
        id: r.try_get("id")?,
        tracked_id: r.try_get("tracked_id")?,
        detected_at: r.try_get("detected_at")?,
        old_price: r.try_get("old_price")?,
        new_price: r.try_get("new_price")?,
        delta_pct: r.try_get("delta_pct")?,
        notified: r.try_get("notified")?,
    })
}
