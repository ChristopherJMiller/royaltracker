#[cfg(all(feature = "sqlite", feature = "postgres"))]
compile_error!("royaltracker-storage: enable exactly one of: sqlite, postgres");

#[cfg(not(any(feature = "sqlite", feature = "postgres")))]
compile_error!("royaltracker-storage: enable one of: sqlite, postgres");

mod repo;

#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "sqlite")]
mod sqlite;

pub use repo::{
    ActiveAccount, BookedChanges, CatalogEntry, DeckPlan, HistoryPoint, NewCruiseAccount,
    NewPublicChannel, NewUser, PriceRepo, PublicPriceDto, PublicSubscriber, PublicSubscriptionRow,
    SailingDiff, SailingKey, SailingSnapshot, ScrapeTarget, ShipRef, StorageError, SubscriberInfo,
};

#[cfg(feature = "postgres")]
pub use postgres::PostgresRepo as DefaultRepo;
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteRepo as DefaultRepo;

pub async fn connect(database_url: &str) -> Result<DefaultRepo, StorageError> {
    DefaultRepo::connect(database_url).await
}
