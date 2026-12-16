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
        let spec = market.spec();
        let mut rows = snapshot.pinned(
            &spec.asset,
            &spec.condition_id,
            spec.end_ms,
            market.token_for(Side::Up),
            market.token_for(Side::Down),
        )?;
        for row in &mut rows {
            row.tick = Some(spec.tick_size.to_string());
            row.minimum_size = Some(spec.min_shares.to_string());
        }
        Ok(Self(rows))
    }
}

impl PredictionSnapshot<'_> {
    pub fn pinned(
        self,
        base: &str,
        condition: &str,
        expiry_ms: u64,
        up_token: &str,
        down_token: &str,
    ) -> Result<[Instrument; 2], DiscoveryError> {
        let snapshot = self;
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
        if snapshot.condition != condition
            || snapshot.expiry_ms != expiry_ms
            || up != up_token
            || down != down_token
            || !glitch_polymarket::valid_outcome_ids(condition, up, down)
            || !matches!(base, "BTC" | "ETH" | "SOL")
        {
            return Err(DiscoveryError::Identity);
        }
        Ok([("Up", up), ("Down", down)].map(|(outcome, token)| {
            let mut instrument = Instrument::data_listing(
                InstrumentId {
                    venue: "polymarket".into(),
                    network: "polygon".into(),
                    native_id: token.into(),
                    product: Product::Binary {
                        condition_id: condition.into(),
                        outcome_token: token.into(),
                    },
                },
                base.into(),
                "payout".into(),
                vec![Operation::Discovery],
            );
            instrument.expiry_ms = Some(expiry_ms);
            instrument.prediction = Some(PredictionMetadata {
                slug: snapshot.slug.into(),
                question: snapshot.question.into(),
                outcome,
            });
            instrument
        }))
    }
}

impl CatalogAdapter for PredictionListing {
    fn instruments(&self) -> Result<Vec<Instrument>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.0.to_vec())
    }
}
