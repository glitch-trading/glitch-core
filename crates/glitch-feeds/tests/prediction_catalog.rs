#![allow(clippy::unwrap_used)]

use glitch_feeds::{
    instrument_catalog::{AdmissionError, Catalog, Operation, Product},
    prediction_catalog::{DiscoveryError, PredictionListing, PredictionSnapshot},
};
use glitch_polymarket::{Market, MarketSpec};

const CONDITION: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn market() -> Market {
    Market::new(MarketSpec {
        asset: "BTC".into(),
        condition_id: CONDITION.into(),
        up_token: "12".into(),
        down_token: "34".into(),
        start_ms: 100_000,
        end_ms: 400_000,
        strike: "100".parse().unwrap(),
        oracle: "chainlink_twap60".into(),
        twap_seconds: 60,
        rule_hash: "b".repeat(64),
        tick_size: "0.01".parse().unwrap(),
        min_shares: "5".parse().unwrap(),
        fee_rate: "0.02".parse().unwrap(),
        fee_exponent: 1,
        up_inclusive: true,
    })
    .unwrap()
}

fn snapshot<'a>(outcomes: [(&'a str, &'a str); 2]) -> PredictionSnapshot<'a> {
    PredictionSnapshot {
        slug: "btc-updown-example",
        question: "Will BTC end up?",
        condition: CONDITION,
        expiry_ms: 400_000,
        outcomes,
    }
}

#[test]
fn reordered_names_keep_the_same_pin_and_catalog_revision() {
    let market = market();
    let first =
        PredictionListing::resolve(&market, snapshot([("Up", "12"), ("Down", "34")])).unwrap();
    let reordered =
        PredictionListing::resolve(&market, snapshot([("Down", "34"), ("Up", "12")])).unwrap();
    let first = Catalog::discover(&[&first]).unwrap();
    let reordered = Catalog::discover(&[&reordered]).unwrap();
    assert_eq!(first.revision(), reordered.revision());
    let up = reordered
        .instruments()
        .find(|row| row.prediction.as_ref().unwrap().outcome == "Up")
        .unwrap();
    assert_eq!(
        up.id.product,
        Product::Binary {
            condition_id: CONDITION.into(),
            outcome_token: "12".into(),
        }
    );
    let json = serde_json::to_value(up).unwrap();
    assert_eq!(
        json.get("prediction"),
        Some(&serde_json::json!({
            "slug": "btc-updown-example",
            "question": "Will BTC end up?",
            "outcome": "Up",
        }))
    );
    assert_eq!(up.expiry_ms, Some(400_000));
    assert_eq!(up.minimum_size.as_deref(), Some("5"));
    assert_eq!(
        reordered.revalidate(first.revision(), &up.id, &[Operation::Discovery]),
        Ok(())
    );
    assert_eq!(
        reordered.revalidate(first.revision(), &up.id, &[Operation::LimitOrder]),
        Err(AdmissionError::Unsupported(Operation::LimitOrder))
    );
}

#[test]
fn rejects_changed_condition_token_or_expiry() {
    let market = market();
    let valid = snapshot([("Up", "12"), ("Down", "34")]);
    let other_condition = format!("0x{}", "c".repeat(64));
    for changed in [
        PredictionSnapshot {
            condition: &other_condition,
            ..valid
        },
        PredictionSnapshot {
            outcomes: [("Up", "34"), ("Down", "12")],
            ..valid
        },
        PredictionSnapshot {
            outcomes: [("Up", "56"), ("Down", "34")],
            ..valid
        },
        PredictionSnapshot {
            expiry_ms: valid.expiry_ms + 1,
            ..valid
        },
    ] {
        assert_eq!(
            PredictionListing::resolve(&market, changed).unwrap_err(),
            DiscoveryError::Identity
        );
    }
}

#[test]
fn rejects_invalid_ids_even_when_the_snapshot_matches_the_pin() {
    for (condition, up, down) in [
        ("bad", "12", "34"),
        (CONDITION, "bad", "34"),
        (CONDITION, "12", "bad"),
        (CONDITION, "12", "12"),
    ] {
        let row = PredictionSnapshot {
            condition,
            ..snapshot([("Up", up), ("Down", down)])
        };
        assert_eq!(
            row.pinned("BTC", condition, row.expiry_ms, up, down)
                .unwrap_err(),
            DiscoveryError::Identity
        );
    }
}

#[test]
fn rejects_unsupported_or_repeated_names() {
    let market = market();
    for outcomes in [[("Yes", "12"), ("No", "34")], [("Up", "12"), ("Up", "34")]] {
        assert_eq!(
            PredictionListing::resolve(&market, snapshot(outcomes)).unwrap_err(),
            DiscoveryError::Outcomes
        );
    }
}

#[test]
fn rejects_url_in_place_of_slug_and_blank_question() {
    let market = market();
    let valid = snapshot([("Up", "12"), ("Down", "34")]);
    for invalid in [
        PredictionSnapshot {
            slug: "https://example.net/market",
            ..valid
        },
        PredictionSnapshot {
            question: " ",
            ..valid
        },
    ] {
        assert_eq!(
            PredictionListing::resolve(&market, invalid).unwrap_err(),
            DiscoveryError::Metadata
        );
    }
}
