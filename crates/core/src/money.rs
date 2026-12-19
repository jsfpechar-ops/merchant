//! Integer-only money parsing shared by every catalog connector.
//!
//! Prefer [`parse_decimal_to_minor`] over any float round trip: `"19.99".parse::<f64>() * 100.0`
//! can land on `1998.9999999999998` and silently mis-price a product (`AGENTS.md` §4).

/// Parses a decimal price string into integer minor units without any floating point.
///
/// Accepts `1299,90`, `1299.90`, `1 299,50` (including NBSP/NNBSP thousands separators) and
/// truncates extra fractional digits, so a feed cannot inject a rounding surprise.
pub fn parse_decimal_to_minor(raw: &str, decimals: u8) -> anyhow::Result<i64> {
    if decimals > 6 {
        anyhow::bail!("unsupported decimal scale {decimals}");
    }
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '\u{a0}' && *ch != '\u{202f}')
        .collect();
    let normalized = cleaned.replace(',', ".");
    if normalized.is_empty() {
        anyhow::bail!("price is empty");
    }

    let mut parts = normalized.splitn(2, '.');
    let whole = parts.next().unwrap_or_default();
    let fraction = parts.next().unwrap_or("");
    if whole.is_empty() && fraction.is_empty() {
        anyhow::bail!("price has no digits");
    }
    if !whole.chars().all(|ch| ch.is_ascii_digit())
        || !fraction.chars().all(|ch| ch.is_ascii_digit())
    {
        anyhow::bail!("price contains a non-numeric character");
    }

    let scale = 10i128.pow(u32::from(decimals));
    let whole_value: i128 = if whole.is_empty() {
        0
    } else {
        whole
            .parse::<i128>()
            .map_err(|_| anyhow::anyhow!("price integer part is too large"))?
    };

    let mut fraction_value: i128 = 0;
    for index in 0..usize::from(decimals) {
        let digit = fraction
            .as_bytes()
            .get(index)
            .map(|byte| i128::from(*byte - b'0'))
            .unwrap_or(0);
        fraction_value = fraction_value * 10 + digit;
    }

    let total = whole_value
        .checked_mul(scale)
        .and_then(|value| value.checked_add(fraction_value))
        .ok_or_else(|| anyhow::anyhow!("price overflows minor units"))?;
    i64::try_from(total).map_err(|_| anyhow::anyhow!("price is outside the i64 minor-unit range"))
}

/// ISO-4217 minor-unit exponent used across formatting and connector price parsers.
pub fn currency_decimals(currency: &str) -> u8 {
    match currency.trim().to_ascii_uppercase().as_str() {
        "JPY" | "KRW" | "ISK" | "VND" => 0,
        "BHD" | "KWD" | "OMR" => 3,
        _ => 2,
    }
}

/// Renders minor units for a browser: `1299,00 CZK`, never a float.
///
/// `unsigned_abs` keeps `i64::MIN` representable, so a corrupt ledger row can never panic a
/// render, and the currency's own scale decides how many fraction digits are printed.
pub fn format_money_minor(minor: i64, currency: &str) -> String {
    let sign = if minor < 0 { "-" } else { "" };
    let absolute: u64 = minor.unsigned_abs();
    let decimals = currency_decimals(currency);
    let scale = 10u64.pow(u32::from(decimals));
    let whole = absolute / scale;
    let fraction = absolute % scale;
    if decimals == 0 {
        format!("{sign}{whole} {currency}")
    } else {
        let width = usize::from(decimals);
        format!("{sign}{whole},{fraction:0width$} {currency}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_parsing_is_pure_integer_math() {
        assert_eq!(parse_decimal_to_minor("1299,90", 2).ok(), Some(129_990));
        assert_eq!(parse_decimal_to_minor("1299.90", 2).ok(), Some(129_990));
        assert_eq!(parse_decimal_to_minor("1 299,50", 2).ok(), Some(129_950));
        assert_eq!(parse_decimal_to_minor("0,05", 2).ok(), Some(5));
        assert_eq!(parse_decimal_to_minor("7", 2).ok(), Some(700));
        assert_eq!(parse_decimal_to_minor("1,999", 2).ok(), Some(199));
    }

    #[test]
    fn junk_is_rejected() {
        for raw in ["", "abc", "12,3,4", "-5", "1e5", ",", "1299.00 CZK"] {
            assert!(parse_decimal_to_minor(raw, 2).is_err(), "{raw} must fail");
        }
    }

    #[test]
    fn money_rendering_never_uses_floats() {
        assert_eq!(format_money_minor(129_900, "CZK"), "1299,00 CZK");
        assert_eq!(format_money_minor(5, "EUR"), "0,05 EUR");
        assert_eq!(format_money_minor(-250, "CZK"), "-2,50 CZK");
    }

    #[test]
    fn the_extreme_minor_unit_value_renders_without_panicking() {
        assert_eq!(
            format_money_minor(i64::MIN, "CZK"),
            "-92233720368547758,08 CZK"
        );
        assert_eq!(
            format_money_minor(i64::MAX, "CZK"),
            "92233720368547758,07 CZK"
        );
    }

    #[test]
    fn currency_decimals_follow_iso_4217() {
        assert_eq!(currency_decimals("JPY"), 0);
        assert_eq!(currency_decimals("CZK"), 2);
        assert_eq!(currency_decimals("KWD"), 3);
        assert_eq!(currency_decimals(" czk "), 2);
        assert_eq!(format_money_minor(129_900, "JPY"), "129900 JPY");
        assert_eq!(format_money_minor(129_900, "KWD"), "129,900 KWD");
    }
}
