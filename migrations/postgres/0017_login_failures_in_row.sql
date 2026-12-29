-- Failed sign-ins in a row, wherever attempted (daily run, Mini App, /test);
-- 0 after one that worked, "signed in but no booking" included. The scraper
-- tells a user only from the second, and an outage or block only once.
-- Seeded from the last outcome: an account whose last sign-in failed starts
-- at 1 (its streak is at least that long).
ALTER TABLE cruise_accounts ADD COLUMN IF NOT EXISTS login_failures_in_row INT NOT NULL DEFAULT 0;
UPDATE cruise_accounts SET login_failures_in_row = 1
WHERE last_login_error IS NOT NULL
  AND last_login_error <> 'Signed in to Princess, but couldn''t open a booking — multi-booking accounts aren''t supported yet.';
