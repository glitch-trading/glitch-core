#![forbid(unsafe_code)]

pub mod account;
pub mod binance;
mod client;
pub mod coinbase;
mod feed_http;
pub mod hyperliquid_history;
pub mod observe;
mod pacing;
mod plain_decimal;
pub mod solana;
pub mod ticks;
mod wire;

pub use client::{Network, PublicClient, RawResponse};
pub use feed_http::{FeedClient, FeedReply, FeedValidators, public_ipv4, valid_feed_url};
pub use pacing::{BudgetScope, RequestBudget};
pub use wire::{CandleWindow, InfoRequest};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("publisher feed URL is not permitted")]
    InvalidFeedUrl,
    #[error("declare one to three distinct Solana pool addresses")]
    InvalidSolanaPools,
    #[error("invalid DEX Screener discovery response")]
    InvalidSolanaDiscovery,
    #[error("discovery found no eligible recent Solana pools")]
    NoDiscoveredSolanaPools,
    #[error("invalid Coinbase product, granularity or historical window")]
    InvalidCoinbaseRequest,
    #[error("Coinbase window ledger failed integrity verification")]
    CoinbaseLedger,
    #[error("Coinbase page exceeds the remaining archive byte budget")]
    CoinbaseArchiveBudget,
    #[error("Coinbase candle response was quarantined: {0:?}")]
    CoinbaseQuarantine(glitch_data::archived_series::Quarantine),
    #[error("request budget must be between 1 and 1000")]
    InvalidBudget,
    #[error("public request budget exhausted")]
    BudgetExhausted,
    #[error("invalid public pacing state or wall clock moved backwards")]
    InvalidPacing,
    #[error("cannot locate the shared public pacing state")]
    MissingHome,
    #[error("public collection stopped after HTTP 429")]
    RateLimited,
    #[error("public collection stopped at a geographic restriction")]
    GeoBlocked,
    #[error("unexpected public HTTP status {0}")]
    HttpStatus(u16),
    #[error("request admission exceeded its observation window")]
    AdmissionDeadline,
    #[error("could not read public response body: {0}")]
    ResponseRead(std::io::Error),
    #[error("public response exceeds its byte limit")]
    ResponseTooLarge,
    #[error("invalid Solana RPC endpoint, interval or mint")]
    InvalidSolanaRequest,
    #[error("Solana RPC response is not a successful matching UTF-8 reply")]
    InvalidSolanaResponse,
    #[error(transparent)]
    Transport(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
