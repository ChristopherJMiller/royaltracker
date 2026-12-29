mod auth;
mod catalog;
mod client;
mod error;
mod graphql;
mod login_failure;
mod orders;
pub mod princess;
mod public;
pub mod scrub;

pub use auth::{decode_account_id, TokenState};
pub use catalog::ProductPrice;
pub use client::{
    build_emulated_client, warm_up_host, AssignedRoom, BookingSummary, CruiseClient,
    CruiseClientConfig, DEFAULT_USER_AGENT,
};
pub use error::ApiError;
pub use graphql::{parse_money_cents, Category, GraphqlProduct};
pub use login_failure::LoginFailureKind;
pub use orders::{parse_order_detail, parse_order_summary, OrderLine, OrderRef};
pub use public::{
    is_bot_challenge, PacingConfig, PublicClient, PublicClientConfig, PublicFetch, PublicProduct,
};

pub const WEB_APP_KEY: &str = "hyNNqIPHHzaLzVpcICPdAdbFV8yvTsAm";
pub const MOBILE_APP_KEY: &str = "cdCNc04srNq4rBvKofw1aC50dsdSaPuc";
/// The Android app's User-Agent, sent with `MOBILE_APP_KEY`. Same value as
/// jdeath/CheckRoyalCaribbeanPrice (7036b6e, 2026-12-09).
pub const MOBILE_USER_AGENT: &str =
    "royal/1.82.1 (com.rccl.royalcaribbean; build:2593; android 15) okhttp/4.12.1";
