#![allow(clippy::unwrap_used)]

use glitch_num::{
    Dec, Instrument, Lots, Money, Price, Qty, RoundingMode, Ticks, py_context::PyContext,
};

fn dec(value: &str) -> Dec {
    Dec::parse(value).unwrap()
}

#[test]
fn canonical_text_preserves_quantum_and_sign() {
    for (input, expected) in [
        ("+001.2300", "1.2300"),
        ("10e1", "1.0E+2"),
        ("-0e-7", "-0E-7"),
        ("0.000001", "0.000001"),
        (".0000001", "1E-7"),
    ] {
        assert_eq!(dec(input).to_canonical_string(), expected);
    }
    for input in ["", ".", "1e", "NaN", "-Infinity", "1.2.3", "1\0"] {
        assert!(Dec::parse(input).is_err(), "{input:?}");
    }
    assert!(Dec::parse(&"1".repeat(97)).is_err());
}

#[test]
fn risk_validation_matches_adjusted_exponent_and_precision() {
    for input in ["1e24", "1e-24", "1.00000000000000000000000e-24"] {
        assert!(Price::new(dec(input)).is_ok(), "{input}");
    }
    for input in [
        "1e25",
        "1e-25",
        "1.000000000000000000000000",
        "-1",
        "-0",
        "0",
    ] {
        assert!(Price::new(dec(input)).is_err(), "{input}");
        assert!(Qty::new(dec(input)).is_err(), "{input}");
    }
    assert!(Money::new(dec("-1")).is_ok());
    assert!(Money::new(dec("-0e-25")).is_err());
    assert!(Instrument::new("BTC", 6).is_ok());
    assert!(Instrument::new("BTC", 7).is_err());
    assert!(Instrument::new("xyz:XYZ", 3).is_err());
}

#[test]
fn integer_units_reject_fractional_steps_and_overflow() {
    let qty = Qty::new(dec("1.2300")).unwrap();
    assert_eq!(Lots::from_dec_exact(&qty, -2).unwrap().get(), 123);
    assert!(Lots::from_dec_exact(&qty, -1).is_err());
    let price = Price::new(dec("1E+24")).unwrap();
    assert_eq!(
        Ticks::from_dec_exact(&price, 0).unwrap().get(),
        10_i128.pow(24)
    );
    assert!(Ticks::from_dec_exact(&price, -15).is_err());
}

#[test]
fn fee_and_lot_accounting_keep_rounding_explicit() {
    let ctx = PyContext::default28();
    let raw = ctx.div(&dec("10"), &dec("3")).unwrap();
    assert_eq!(
        raw.quantize(-3, RoundingMode::Down)
            .unwrap()
            .to_canonical_string(),
        "3.333"
    );
    let notional = ctx.mul(&dec("3.333"), &dec("3")).unwrap();
    let fee = ctx
        .div(&ctx.mul(&notional, &dec("2.5")).unwrap(), &dec("10000"))
        .unwrap();
    assert_eq!(
        ctx.add(&notional, &fee).unwrap().to_canonical_string(),
        "10.00149975"
    );
    assert_eq!(
        dec("-2.5")
            .quantize(0, RoundingMode::HalfEven)
            .unwrap()
            .to_canonical_string(),
        "-2"
    );
    assert_eq!(
        dec("-2.5")
            .quantize(0, RoundingMode::Up)
            .unwrap()
            .to_canonical_string(),
        "-3"
    );
}

#[test]
fn direct_quantum_rounding_uses_the_exact_ratio() {
    let lhs = dec("999999999999999999999999");
    let rhs = dec("999999999999999999999999.000001");
    assert_eq!(
        lhs.div_round(&rhs, -3, RoundingMode::Down)
            .unwrap()
            .to_canonical_string(),
        "0.999"
    );
    let nearly_half = dec(&format!("5{}1", "0".repeat(94)));
    let denominator = dec(&format!("1E+{}", 96));
    assert_eq!(
        nearly_half
            .div_round(&denominator, 0, RoundingMode::HalfEven)
            .unwrap()
            .to_canonical_string(),
        "1"
    );
    assert_eq!(
        dec("1.234")
            .mul_round(&dec("2.50"), -2, RoundingMode::HalfEven)
            .unwrap()
            .to_canonical_string(),
        "3.08"
    );
    assert!(dec("1").checked_add(&dec("1e-96")).is_err());
    assert_eq!(
        dec("1.0")
            .checked_sub(&dec("1.00"))
            .unwrap()
            .to_canonical_string(),
        "0.00"
    );
}

#[test]
fn explicit_context_enforces_exponent_bounds_and_traps() {
    use glitch_num::{NumError, py_context::Traps};

    let ctx = PyContext::new(3, RoundingMode::HalfEven, -2, 2, Traps::default()).unwrap();
    assert_eq!(
        ctx.div(&dec("1"), &dec("900"))
            .unwrap()
            .to_canonical_string(),
        "0.0011"
    );
    assert_eq!(
        ctx.mul(&dec("100"), &dec("10")).unwrap_err(),
        NumError::Overflow
    );
    assert_eq!(
        ctx.div(&dec("1"), &dec("0")).unwrap_err(),
        NumError::DivisionByZero
    );
    assert_eq!(
        ctx.div(&dec("0"), &dec("0")).unwrap_err(),
        NumError::InvalidOperation
    );
    assert_eq!(
        ctx.normalize(&dec("-0.0000"))
            .unwrap()
            .to_canonical_string(),
        "-0"
    );

    let traps = Traps {
        underflow: true,
        inexact: true,
        ..Traps::default()
    };
    let ctx = PyContext::new(3, RoundingMode::HalfEven, -2, 2, traps).unwrap();
    assert_eq!(
        ctx.div(&dec("1"), &dec("900")).unwrap_err(),
        NumError::Underflow
    );
    assert_eq!(
        ctx.div(&dec("1"), &dec("3")).unwrap_err(),
        NumError::Inexact
    );
    assert_eq!(
        ctx.quantize(&dec("0.00111"), -4, RoundingMode::Down)
            .unwrap_err(),
        NumError::Inexact
    );
    assert_eq!(
        ctx.div(&dec("1"), &dec("2")).unwrap().to_canonical_string(),
        "0.5"
    );
    assert!(PyContext::half_even(0).is_err());
    assert!(PyContext::half_even(97).is_err());
}

#[test]
fn square_root_rounds_up_to_the_requested_quantum() {
    for (input, exponent, expected) in [
        ("0", -2, "0.00"),
        ("4", -2, "2.00"),
        ("2", -2, "1.42"),
        ("0.0399999999999999999999999999", -1, "0.2"),
        ("0.0400000000000000000000000001", -1, "0.3"),
        ("1e-96", -24, "1E-24"),
    ] {
        assert_eq!(
            dec(input)
                .sqrt_ceil(exponent)
                .unwrap()
                .to_canonical_string(),
            expected,
        );
    }
    assert!(dec("-1").sqrt_ceil(-2).is_err());
}

#[test]
fn context_square_root_matches_cpython_and_rejects_negative_input() {
    let ctx = PyContext::default28();
    for (input, expected) in [
        ("2", "1.414213562373095048801688724"),
        ("0.0004", "0.02"),
        ("1E+2", "1E+1"),
    ] {
        assert_eq!(
            ctx.sqrt(&dec(input)).unwrap().to_canonical_string(),
            expected
        );
    }
    assert!(ctx.sqrt(&dec("-1")).is_err());
}
