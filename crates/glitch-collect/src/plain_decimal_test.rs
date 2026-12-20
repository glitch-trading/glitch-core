use super::plain_decimal;

#[test]
fn accepts_plain_decimals_within_digit_limits() {
    for (text, signed) in [
        ("0", false),
        ("98.5", false),
        ("-0.0001", true),
        ("12.34", true),
    ] {
        let value = plain_decimal(text, 4, signed).map(|value| value.to_canonical_string());
        assert_eq!(value.as_deref(), Some(text));
    }
}

#[test]
fn rejects_signs_exponents_and_excess_digits() {
    for (text, signed) in [
        ("-1", false),
        ("+1", true),
        ("--1", true),
        ("-", true),
        ("", false),
        (".5", false),
        ("5.", false),
        ("1e3", false),
        ("NaN", true),
        ("12345", false),
        ("1.23456", true),
    ] {
        assert!(plain_decimal(text, 4, signed).is_none(), "{text:?}");
    }
}
