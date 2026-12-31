//! Credential-free check that Princess price reads still get through: the
//! guest (SLAS) token and one fleet-wide extras search, as the scraper does.
//! nix develop -c cargo run -p royaltracker-api --example probe_princess_prices

use royaltracker_api::princess::PrincessGuestClient;
use royaltracker_api::{ApiError, PacingConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pacing = PacingConfig {
        max_retries: 0,
        ..PacingConfig::default()
    };
    let c = PrincessGuestClient::new(pacing)?;
    match c.fetch_extras("USD").await {
        Ok(products) => println!("extras USD: OK, {} products", products.len()),
        Err(ApiError::Status { status, body }) => {
            let akamai = body.contains("Access Denied");
            println!(
                "extras USD: HTTP {status}{}",
                if akamai {
                    " (Akamai Access Denied)"
                } else {
                    ""
                }
            );
        }
        Err(e) => println!("extras USD: error {e}"),
    }
    Ok(())
}
