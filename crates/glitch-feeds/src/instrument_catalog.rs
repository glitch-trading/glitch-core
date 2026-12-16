use std::collections::BTreeMap;

use glitch_engine::position_plan::{EventStream, Instrument as PlanInstrument};
pub use glitch_engine::position_plan::{InstrumentId, Product};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Discovery,
    Quotes,
    Candles,
    Depth,
    Trades,
    Funding,
    PaperModeling,
    MarketOrder,
    LimitOrder,
    AccountReads,
    Cancellation,
    Reconciliation,
}

impl From<EventStream> for Operation {
    fn from(stream: EventStream) -> Self {
        match stream {
            EventStream::CandleClose => Self::Candles,
            EventStream::BookUpdate => Self::Depth,
            EventStream::Trade => Self::Trades,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TradingState {
    Active,
    Disabled,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PredictionMetadata {
    pub slug: String,
    pub question: String,
    pub outcome: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PoolMetadata {
    pub chain_id: u64,
    pub pool_id: String,
    pub base_token: String,
    pub base_decimals: u32,
    pub quote_token: String,
    pub quote_decimals: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Instrument {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool: Option<PoolMetadata>,
    pub id: InstrumentId,
    pub base: String,
    pub quote: String,
    pub collateral: Option<String>,
    pub tick: Option<String>,
    pub quantity_step: Option<String>,
    pub minimum_size: Option<String>,
    pub minimum_notional: Option<String>,
    pub multiplier: Option<String>,
    pub expiry_ms: Option<u64>,
    pub trading_state: TradingState,
    pub operations: Vec<Operation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prediction: Option<PredictionMetadata>,
}

impl Instrument {
    pub fn data_listing(
        id: InstrumentId,
        base: String,
        quote: String,
        operations: Vec<Operation>,
    ) -> Self {
        Self {
            id,
            base,
            quote,
            collateral: None,
            tick: None,
            quantity_step: None,
            minimum_size: None,
            minimum_notional: None,
            multiplier: None,
            expiry_ms: None,
            trading_state: TradingState::Unknown,
            operations,
            prediction: None,
            source_state: None,
            pool: None,
        }
    }
}

pub trait CatalogAdapter {
    fn instruments(&self) -> Result<Vec<Instrument>, Box<dyn std::error::Error + Send + Sync>>;
}

pub struct Catalog {
    revision: String,
    unavailable_adapters: usize,
    instruments: BTreeMap<InstrumentId, Instrument>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AdmissionError {
    #[error("catalog revision changed; refresh the preview")]
    RevisionChanged,
    #[error("instrument is unavailable")]
    Unavailable,
    #[error("instrument does not support {0:?}")]
    Unsupported(Operation),
    #[error("instrument is not active for execution")]
    Inactive,
    #[error("instrument quote unit differs from the plan")]
    QuoteMismatch,
}

impl Catalog {
    pub fn discover(adapters: &[&dyn CatalogAdapter]) -> Result<Self, serde_json::Error> {
        let mut listings = BTreeMap::new();
        let mut unavailable_adapters = 0;
        for adapter in adapters {
            let Ok(instruments) = adapter.instruments() else {
                unavailable_adapters += 1;
                continue;
            };
            for mut instrument in instruments {
                if let Product::Future { expiry_ms } = instrument.id.product {
                    instrument.expiry_ms = Some(expiry_ms);
                }
                instrument.operations.sort_unstable();
                instrument.operations.dedup();
                listings
                    .entry(instrument.id.clone())
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(instrument));
            }
        }
        let instruments: BTreeMap<_, _> = listings
            .into_iter()
            .filter_map(|(id, listing)| Some((id, listing?)))
            .collect();
        let rows: Vec<_> = instruments.values().collect();
        let revision = glitch_canon::sha256_hex(&serde_json::to_vec(&rows)?);
        Ok(Self {
            revision,
            unavailable_adapters,
            instruments,
        })
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }

    pub fn unavailable_adapters(&self) -> usize {
        self.unavailable_adapters
    }

    pub fn instruments(&self) -> impl Iterator<Item = &Instrument> {
        self.instruments.values()
    }

    pub fn revalidate(
        &self,
        preview_revision: &str,
        id: &InstrumentId,
        required: &[Operation],
    ) -> Result<(), AdmissionError> {
        self.admit(preview_revision, id, required).map(|_| ())
    }

    pub fn revalidate_binding(
        &self,
        preview_revision: &str,
        binding: &PlanInstrument,
        required: Operation,
    ) -> Result<(), AdmissionError> {
        let instrument = self.admit(preview_revision, &binding.id, &[required])?;
        if instrument.quote != binding.quote_unit {
            return Err(AdmissionError::QuoteMismatch);
        }
        Ok(())
    }

    fn admit(
        &self,
        preview_revision: &str,
        id: &InstrumentId,
        required: &[Operation],
    ) -> Result<&Instrument, AdmissionError> {
        if self.revision != preview_revision {
            return Err(AdmissionError::RevisionChanged);
        }
        let instrument = self
            .instruments
            .get(id)
            .ok_or(AdmissionError::Unavailable)?;
        for operation in required {
            if !instrument.operations.contains(operation) {
                return Err(AdmissionError::Unsupported(*operation));
            }
            if matches!(
                operation,
                Operation::MarketOrder | Operation::LimitOrder | Operation::Cancellation
            ) && instrument.trading_state != TradingState::Active
            {
                return Err(AdmissionError::Inactive);
            }
        }
        Ok(instrument)
    }
}
