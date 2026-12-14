use glitch_polymarket::{Market, Side};

use crate::instrument_catalog::{
    CatalogAdapter, Instrument, InstrumentId, Operation, PredictionMetadata, Product,
};

#[derive(Clone, Copy, Debug)]
pub struct PredictionSnapshot<'a> {
    pub slug: &'a str,
    pub question: &'a str,
    pub condition: &'a str,
    pub expiry_ms: u64,
    pub outcomes: [(&'a str, &'a str); 2],
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum DiscoveryError {
    #[error("expected a lowercase market slug and a nonempty market question")]
    Metadata,
    #[error("expected exactly one Up and one Down outcome")]
    Outcomes,
    #[error("prediction condition, expiry or outcome token differs from the pinned market")]
    Identity,
}

#[derive(Debug)]
pub struct PredictionListing([Instrument; 2]);

impl PredictionListing {
    pub fn resolve(
        market: &Market,
        snapshot: PredictionSnapshot<'_>,
    ) -> Result<Self, DiscoveryError> {
        if !(1..=128).contains(&snapshot.slug.len())
            || !snapshot
                .slug
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || snapshot.question.len() > 1024
            || snapshot.question.trim().is_empty()
            || snapshot.question.chars().any(char::is_control)
        {
            return Err(DiscoveryError::Metadata);
        }
        let (up, down) = match snapshot.outcomes {
            [("Up", up), ("Down", down)] | [("Down", down), ("Up", up)] => (up, down),
            _ => return Err(DiscoveryError::Outcomes),
        };
        let spec = market.spec();
        if snapshot.condition != spec.condition_id
            || snapshot.expiry_ms != spec.end_ms
            || up != market.token_for(Side::Up)
            || down != market.token_for(Side::Down)
        {
            return Err(DiscoveryError::Identity);
        }

        Ok(Self([("Up", up), ("Down", down)].map(
            |(outcome, token)| {
                let mut instrument = Instrument::data_listing(
                    InstrumentId {
                        venue: "polymarket".into(),
                        network: "polygon".into(),
                        native_id: token.into(),
                        product: Product::Binary {
                            condition_id: spec.condition_id.clone(),
                            outcome_token: token.into(),
                        },
                    },
                    spec.asset.clone(),
                    "payout".into(),
                    vec![Operation::Discovery],
                );
                instrument.expiry_ms = Some(spec.end_ms);
                instrument.tick = Some(spec.tick_size.to_string());
                instrument.minimum_size = Some(spec.min_shares.to_string());
                instrument.prediction = Some(PredictionMetadata {
                    slug: snapshot.slug.into(),
                    question: snapshot.question.into(),
                    outcome,
                });
                instrument
            },
        )))
    }
}

impl CatalogAdapter for PredictionListing {
    fn instruments(&self) -> Result<Vec<Instrument>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.0.to_vec())
    }
}
