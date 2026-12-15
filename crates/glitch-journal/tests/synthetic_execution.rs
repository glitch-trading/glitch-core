use glitch_journal::synthetic::{
    Action, Capability, Config, Control, Denied, Grant, Permission, Review, RiskApproval,
};
use glitch_journal::{Binding, Market};

#[test]
fn admits_one_effect_and_denies_reuse_outside_the_reviewed_scope()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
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
    let action = Action {
        id: [4; 32],
        alias: "fixture",
        binding: &binding,
        operator: "alice",
        review,
        capability: Capability::Increase,
        payload: [5; 32],
    };
    check_revocation(&dir, &config, action)
}

fn assert_disabled<'a>(control: &Control<'a>, action: Action<'a>) {
    assert!(matches!(
        control.authorize(&action, 10, 20),
        Err(Denied::Disabled)
    ));
}

fn grant_increase<'a>(
    control: &mut Control<'a>,
    other: &mut Control<'a>,
    action: Action<'a>,
) -> Result<Grant<'a>, Denied> {
    let risk = RiskApproval {
        action: &action,
        expires_at: 20,
    };
    control.enable()?;
    other.enable()?;
    let grant: Grant = control.authorize(&action, 10, 20)?;
    assert!(matches!(
        control.record(&action, &grant, None, 10),
        Err(Denied::Risk)
    ));
    assert_eq!(
        other.record(&action, &grant, Some(&risk), 10),
        Err(Denied::Scope)
    );
    Ok(grant)
}

fn check_revocation<'a>(
    dir: &tempfile::TempDir,
    config: &'a Config<'a>,
    action: Action<'a>,
) -> Result<(), Box<dyn std::error::Error>> {
    let review = config.review;
    let path = dir.path().join("control.db");
    let mut control = Control::open(&path, config)?;
    let mut other = Control::open(&path, config)?;
    let risk = RiskApproval {
        action: &action,
        expires_at: 20,
    };
    assert_disabled(&control, action);
    let grant = grant_increase(&mut control, &mut other, action)?;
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
    let mut restarted = Control::open(&path, config)?;
    assert!(matches!(
        restarted.authorize(&action, 10, 20),
        Err(Denied::Disabled)
    ));
    restarted.enable()?;
    let mut separate = Control::open(&dir.path().join("separate.db"), config)?;
    separate.enable()?;
    for unrelated in [&mut restarted, &mut separate] {
        assert!(matches!(
            unrelated.record(&action, &grant, Some(&risk), 10),
            Err(Denied::Scope)
        ));
        assert!(!unrelated.recorded("alice", "fixture", action.id)?);
    }
    control.record(&action, &grant, Some(&risk), 10)?;
    let other_grant = other.authorize(&action, 10, 20)?;
    assert!(matches!(
        other.record(&action, &other_grant, Some(&risk), 10),
        Err(Denied::Duplicate)
    ));
    assert!(control.recorded("alice", "fixture", action.id)?);
    assert!(control.recorded("bob", "fixture", action.id).is_err());
    assert!(control.recorded("alice", "other", action.id).is_err());
    let pending = Action {
        id: [6; 32],
        ..action
    };
    let pending_grant = grant_increase(&mut other, &mut control, pending)?;
    let pending_risk = RiskApproval {
        action: &pending,
        expires_at: 20,
    };
    assert!(!other.recorded("alice", "fixture", pending.id)?);
    control.disable()?;
    assert_disabled(&control, action);
    assert_eq!(
        other.record(&pending, &pending_grant, Some(&pending_risk), 10),
        Err(Denied::Disabled)
    );
    assert!(other.recorded("alice", "fixture", action.id)?);
    assert!(!other.recorded("alice", "fixture", pending.id)?);
    other.enable()?;
    assert_eq!(
        other.record(&pending, &pending_grant, Some(&pending_risk), 10),
        Err(Denied::Scope)
    );
    let restarted = Control::open(&path, config)?;
    assert!(matches!(
        restarted.authorize(&action, 10, 20),
        Err(Denied::Disabled)
    ));
    assert!(restarted.recorded("alice", "fixture", action.id)?);
    assert!(!restarted.recorded("alice", "fixture", pending.id)?);
    assert!(
        Control::open(
            &path,
            &Config {
                binding: &foreign,
                ..*config
            }
        )
        .is_err()
    );
    let updated = Config {
        review: Review {
            revision: 2,
            ..review
        },
        ..*config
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
    assert_disabled(&control, action);
    assert_eq!(control.enable(), Err(Denied::Scope));
    assert!(other.recorded("alice", "fixture", action.id).is_err());
    assert!(reloaded.recorded("alice", "fixture", action.id)?);
    assert!(!reloaded.recorded("alice", "fixture", pending.id)?);
    assert!(Control::open(&path, config).is_err());
    Ok(())
}

#[test]
fn rejects_permission_changes_without_a_revision_and_revokes_stale_handles()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("control.db");
    let binding = Binding::new(Market::Hyperliquid, "synthetic", "fixture-account")?;
    let config = Config {
        alias: "fixture",
        binding: &binding,
        review: Review {
            source: [1; 32],
            plan: [2; 32],
            limits: [3; 32],
            revision: 1,
        },
        permissions: &[
            Permission {
                operator: "alice",
                capability: Capability::Increase,
            },
            Permission {
                operator: "bob",
                capability: Capability::View,
            },
        ],
    };
    let malformed = Config {
        permissions: &[Permission {
            operator: "alice\tview",
            capability: Capability::Increase,
        }],
        ..config
    };
    assert!(matches!(
        Control::open(&path, &malformed),
        Err(Denied::Scope)
    ));
    let mut stale = Control::open(&path, &config)?;
    let reordered = Config {
        permissions: &[
            Permission {
                operator: "bob",
                capability: Capability::View,
            },
            Permission {
                operator: "alice",
                capability: Capability::Increase,
            },
        ],
        ..config
    };
    Control::open(&path, &reordered)?;
    stale.enable()?;
    let action = Action {
        id: [4; 32],
        alias: config.alias,
        binding: &binding,
        operator: "alice",
        review: config.review,
        capability: Capability::Increase,
        payload: [5; 32],
    };
    let grant = stale.authorize(&action, 10, 20)?;
    let risk = RiskApproval {
        action: &action,
        expires_at: 20,
    };
    stale.record(&action, &grant, Some(&risk), 10)?;

    let mut revoked = Config {
        permissions: &[Permission {
            operator: "carol",
            capability: Capability::View,
        }],
        ..config
    };
    assert!(matches!(Control::open(&path, &revoked), Err(Denied::Scope)));
    assert!(stale.recorded("bob", config.alias, action.id)?);

    revoked.review.revision += 1;
    let mut reloaded = Control::open(&path, &revoked)?;
    assert_eq!(
        stale.recorded("bob", config.alias, action.id),
        Err(Denied::Scope)
    );
    assert_eq!(
        stale.record(&action, &grant, Some(&risk), 10),
        Err(Denied::Scope)
    );
    assert!(reloaded.recorded("carol", config.alias, action.id)?);
    let revised_action = Action {
        review: revoked.review,
        ..action
    };
    assert!(matches!(
        reloaded.authorize(&revised_action, 10, 20),
        Err(Denied::Disabled)
    ));
    reloaded.enable()?;
    assert!(matches!(
        reloaded.authorize(&revised_action, 10, 20),
        Err(Denied::Scope)
    ));
    Ok(())
}

#[test]
fn legacy_journal_requires_a_new_policy_revision_and_keeps_receipts()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("control.db");
    let binding = Binding::new(Market::Hyperliquid, "synthetic", "fixture-account")?;
    let mut config = Config {
        alias: "fixture",
        binding: &binding,
        review: Review {
            source: [1; 32],
            plan: [2; 32],
            limits: [3; 32],
            revision: 1,
        },
        permissions: &[Permission {
            operator: "alice",
            capability: Capability::View,
        }],
    };
    drop(Control::open(&path, &config)?);
    let id = [4_u8; 32];
    let legacy = rusqlite::Connection::open(&path)?;
    legacy.execute_batch(
        "ALTER TABLE synthetic_control DROP COLUMN permissions; PRAGMA user_version = 1;",
    )?;
    legacy.execute("INSERT INTO synthetic_actions VALUES (?1)", [id.as_slice()])?;
    drop(legacy);

    assert!(matches!(Control::open(&path, &config), Err(Denied::Scope)));
    config.review.revision += 1;
    let migrated = Control::open(&path, &config)?;
    assert!(migrated.recorded("alice", config.alias, id)?);
    drop(migrated);
    assert!(Control::open(&path, &config)?.recorded("alice", config.alias, id)?);
    Ok(())
}
