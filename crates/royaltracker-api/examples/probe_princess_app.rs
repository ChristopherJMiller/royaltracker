//! Credential-free check that the Princess app route (OceanNow) answers this
//! client: one sign-in with a made-up account, expecting the service's own
//! refusal (`rejected`), not a block. Never uses a real login.
//! nix develop -c cargo run -p royaltracker-api --example probe_princess_app

use royaltracker_api::princess::PrincessAppClient;
use royaltracker_api::ApiError;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let c = PrincessAppClient::new()?;
    let today = chrono::Utc::now().date_naive();
    match c
        .bookings("nobody@example.invalid", "not-a-password", today)
        .await
    {
        Ok(found) => println!("unexpected: signed in, {} bookings", found.len()),
        Err(e @ ApiError::Status { .. }) => {
            println!("refused: {} ({})", e.login_failure_kind().as_str(), e)
        }
        Err(e) => println!("error: {} ({e})", e.login_failure_kind().as_str()),
    }
    Ok(())
}
