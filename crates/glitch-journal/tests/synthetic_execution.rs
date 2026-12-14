use glitch_journal::synthetic::{
    Action, Capability, Config, Control, Denied, Grant, Permission, Review, RiskApproval,
};
use glitch_journal::{Binding, Market};

#[test]
fn admits_one_effect_and_denies_reuse_outside_the_reviewed_scope()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("control.db");
    let binding = Binding::new(Market::Hyperliquid, "synthetic", "fixture-account")?;
    let review = Review {
        source: [1; 32],
        plan: [2; 32],
        limits: [3; 32],
        revision: 1,
    };
    let config = Config {
        alias: "fixture",
        binding: &binding,
        review,
        permissions: &[
            Permission {
                operator: "alice",
                capability: Capability::Increase,
            },
            Permission {
                operator: "alice",
                capability: Capability::View,
            },
            Permission {
                operator: "bob",
                capability: Capability::Edit,
            },
        ],
    };
    let mut control = Control::open(&path, &config)?;
    let mut other = Control::open(&path, &config)?;
    let action = Action {
        id: [4; 32],
        alias: "fixture",
        binding: &binding,
        operator: "alice",
        review,
        capability: Capability::Increase,
        payload: [5; 32],
    };
    let risk = RiskApproval {
        action: &action,
        expires_at: 20,
    };
    assert!(matches!(
        control.authorize(&action, 10, 20),
        Err(Denied::Disabled)
    ));
    control.enable()?;
    other.enable()?;
    let grant: Grant = control.authorize(&action, 10, 20)?;
    assert!(matches!(
        control.record(&action, &grant, None, 10),
        Err(Denied::Risk)
    ));
    for changed in [
        Action {
            operator: "bob",
            ..action
        },
        Action {
            alias: "other",
            ..action
        },
        Action {
            review: Review {
                plan: [9; 32],
                ..review
            },
            ..action
        },
        Action {
            capability: Capability::Reduce,
            ..action
        },
        Action {
            payload: [9; 32],
            ..action
        },
    ] {
        assert!(control.record(&changed, &grant, Some(&risk), 10).is_err());
    }
    let foreign = Binding::new(Market::Hyperliquid, "mainnet", "fixture-account")?;
    assert!(
        control
            .record(
                &Action {
                    binding: &foreign,
                    ..action
                },
                &grant,
                Some(&risk),
                10
            )
            .is_err()
    );
    assert!(matches!(
        control.record(&action, &grant, Some(&risk), 20),
        Err(Denied::Expired)
    ));
    control.record(&action, &grant, Some(&risk), 10)?;
    assert!(matches!(
        other.record(&action, &grant, Some(&risk), 10),
        Err(Denied::Duplicate)
    ));
    assert!(control.recorded("alice", "fixture", action.id)?);
    assert!(control.recorded("bob", "fixture", action.id).is_err());
    assert!(control.recorded("alice", "other", action.id).is_err());
    control.disable()?;
    assert!(matches!(
        other.record(&action, &grant, Some(&risk), 10),
        Err(Denied::Disabled)
    ));
    other.enable()?;
    assert!(matches!(
        other.record(&action, &grant, Some(&risk), 10),
        Err(Denied::Scope)
    ));
    let restarted = Control::open(&path, &config)?;
    assert!(matches!(
        restarted.authorize(&action, 10, 20),
        Err(Denied::Disabled)
    ));
    assert!(restarted.recorded("alice", "fixture", action.id)?);
    assert!(
        Control::open(
            &path,
            &Config {
                binding: &foreign,
                ..config
            }
        )
        .is_err()
    );
    let updated = Config {
        review: Review {
            revision: 2,
            ..review
        },
        ..config
    };
    let reloaded = Control::open(&path, &updated)?;
    let updated_action = Action {
        review: updated.review,
        ..action
    };
    assert!(matches!(
        reloaded.authorize(&updated_action, 10, 20),
        Err(Denied::Disabled)
    ));
    assert!(matches!(other.enable(), Err(Denied::Scope)));
    assert!(other.recorded("alice", "fixture", action.id).is_err());
    assert!(reloaded.recorded("alice", "fixture", action.id)?);
    assert!(Control::open(&path, &config).is_err());
    Ok(())
}
