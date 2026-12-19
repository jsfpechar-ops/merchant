//! The Deterministic Number Validator (`docs/AGENTIC.md` §5 "How it stays truthful").
//!
//! Every number a draft answer shows must be traceable to a tool result in the same conversation.
//! The validator is deliberately strict and purely textual: it never re-renders or rounds a figure
//! on the model's behalf, it only refuses drafts whose numbers are not in the evidence.

use serde_json::Value;
use std::collections::BTreeSet;

/// One numeric literal found in a draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftNumber {
    pub raw: String,
    pub normalized: String,
}

/// Extracts every integer, decimal, percentage and currency amount from `text`.
pub fn extract_numbers(text: &str) -> Vec<DraftNumber> {
    let chars: Vec<char> = text.chars().collect();
    let mut numbers = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if !chars[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        let mut raw = String::new();
        let mut has_decimal = false;
        while index < chars.len() {
            let ch = chars[index];
            if ch.is_ascii_digit() {
                raw.push(ch);
                index += 1;
                continue;
            }
            if (ch == ' ' || ch == '\u{a0}' || ch == ',' || ch == '.') && !raw.is_empty() {
                let following = chars[index + 1..]
                    .iter()
                    .take_while(|candidate| candidate.is_ascii_digit())
                    .count();
                let after = chars.get(index + 1 + following);
                let is_grouping = following == 3 && !after.is_some_and(char::is_ascii_digit);
                if is_grouping && !has_decimal {
                    index += 1;
                    continue;
                }
                if (ch == '.' || ch == ',') && !has_decimal && (1..=2).contains(&following) {
                    raw.push('.');
                    has_decimal = true;
                    index += 1;
                    continue;
                }
            }
            break;
        }
        if raw.is_empty() {
            index = start + 1;
            continue;
        }
        let raw_literal: String = chars[start..index].iter().collect();
        numbers.push(DraftNumber {
            raw: raw_literal,
            normalized: normalize_number(&raw),
        });
    }
    numbers
}

/// Canonical form: no grouping separators, decimal point, no trailing zeros.
///
/// A separator is a decimal point only when it is the last separator and exactly one or two
/// digits follow it: `1.299` is one thousand two hundred ninety-nine, `12,50` is twelve and a
/// half, and `2.5` stays two and a half.
pub fn normalize_number(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_digit() || *ch == '.' || *ch == ',')
        .collect();
    let separator_positions: Vec<(usize, char)> = cleaned
        .char_indices()
        .filter(|(_, ch)| *ch == '.' || *ch == ',')
        .collect();

    let mut integer = cleaned.clone();
    let mut fraction = String::new();
    if let Some((position, _)) = separator_positions.last() {
        let following_digits = cleaned[position + 1..]
            .chars()
            .filter(char::is_ascii_digit)
            .count();
        let is_decimal = (1..=2).contains(&following_digits);
        if is_decimal {
            integer = cleaned[..*position].to_string();
            fraction = cleaned[position + 1..].to_string();
        }
    }
    let integer: String = integer.chars().filter(char::is_ascii_digit).collect();
    let integer = integer.trim_start_matches('0');
    let integer = if integer.is_empty() {
        "0".to_string()
    } else {
        integer.to_string()
    };
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        integer
    } else {
        format!("{integer}.{fraction}")
    }
}

/// The unit a stored number is expressed in, taken from its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    /// A count, a duration or an id.
    Plain,
    /// Basis points: `250` may be written `2.5 %`.
    BasisPoints,
    /// Integer minor units: `1_884_500` may be written `18 845.00`.
    Minor,
}

fn unit_of(key: &str) -> Unit {
    if key.ends_with("_bps") || key.ends_with("_bp") {
        Unit::BasisPoints
    } else if key.ends_with("_minor") {
        Unit::Minor
    } else {
        Unit::Plain
    }
}

/// Every figure the tool outputs can support, with the unit conversions a human writer uses.
pub fn grounded_numbers(tool_outputs: &[Value]) -> BTreeSet<String> {
    let mut grounded = BTreeSet::new();
    for output in tool_outputs {
        collect(output, Unit::Plain, &mut grounded);
    }
    grounded
}

fn collect(value: &Value, unit: Unit, grounded: &mut BTreeSet<String>) {
    match value {
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                add_integer(integer, unit, grounded);
            } else if let Some(unsigned) = number.as_u64() {
                if let Ok(integer) = i64::try_from(unsigned) {
                    add_integer(integer, unit, grounded);
                }
            }
            grounded.insert(normalize_number(&number.to_string()));
        }
        Value::String(text) => {
            for number in extract_numbers(text) {
                grounded.insert(number.normalized);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect(item, unit, grounded);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                for number in extract_numbers(key) {
                    grounded.insert(number.normalized);
                }
                collect(item, unit_of(key), grounded);
            }
        }
        Value::Null | Value::Bool(_) => {}
    }
}

fn add_integer(value: i64, unit: Unit, grounded: &mut BTreeSet<String>) {
    grounded.insert(value.to_string());
    grounded.insert(normalize_number(&value.to_string()));
    let magnitude = value.unsigned_abs();
    match unit {
        Unit::Plain => {}
        Unit::BasisPoints => {
            // 250 bp is 2.5 %, and 2.50 % renders the same when normalized.
            grounded.insert(format!("{}.{:02}", value / 100, magnitude % 100));
            grounded.insert(normalize_number(&format!(
                "{}.{:02}",
                value / 100,
                magnitude % 100
            )));
            if magnitude.is_multiple_of(100) {
                grounded.insert((value / 100).to_string());
            }
        }
        Unit::Minor => {
            grounded.insert(format!("{}.{:02}", value / 100, magnitude % 100));
            grounded.insert(normalize_number(&format!(
                "{}.{:02}",
                value / 100,
                magnitude % 100
            )));
            if magnitude.is_multiple_of(100) {
                grounded.insert((value / 100).to_string());
            }
        }
    }
}

/// `Ok(())` when every number in `draft` is supported by `tool_outputs`, otherwise the list of
/// ungrounded literals as they appear in the draft.
pub fn validate_grounded_numbers(draft: &str, tool_outputs: &[Value]) -> Result<(), Vec<String>> {
    let grounded = grounded_numbers(tool_outputs);
    let mut ungrounded: Vec<String> = Vec::new();
    for number in extract_numbers(draft) {
        let supported = grounded.contains(&number.normalized) || grounded.contains(&number.raw);
        if !supported && !ungrounded.contains(&number.raw) {
            ungrounded.push(number.raw);
        }
    }
    if ungrounded.is_empty() {
        Ok(())
    } else {
        Err(ungrounded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn integers_decimals_percentages_and_prices_are_extracted() {
        let numbers: Vec<String> = extract_numbers(
            "You received 43 clicks, a 5.2% CTR, 1 299 Kč of revenue and 12,5 % more orders.",
        )
        .into_iter()
        .map(|number| number.raw)
        .collect();
        assert_eq!(
            numbers,
            vec!["43", "5.2", "1 299", "12,5"],
            "raw literals are kept for the error message"
        );
    }

    #[test]
    fn grouping_separators_and_decimals_normalize() {
        assert_eq!(normalize_number("1 299"), "1299");
        assert_eq!(normalize_number("1.299"), "1299");
        assert_eq!(normalize_number("0,50"), "0.5");
        assert_eq!(normalize_number("2.50"), "2.5");
        assert_eq!(normalize_number("000"), "0");
    }

    #[test]
    fn the_documented_failure_case_is_rejected_and_named() {
        let tool_outputs = vec![json!({ "clicks": 42 })];
        let error = validate_grounded_numbers("You received 43 clicks (5.2% CTR)", &tool_outputs)
            .expect_err("both numbers are invented");
        assert!(error.contains(&"43".to_string()));
        assert!(error.contains(&"5.2".to_string()));
    }

    #[test]
    fn grounded_figures_pass_in_all_their_usual_renderings() {
        let tool_outputs = vec![json!({
            "clicks": 38_400,
            "ctr_bps": 250,
            "revenue_minor": 1_884_500,
            "currency": "CZK"
        })];
        for draft in [
            "Clicks: 38 400.",
            "CTR was 2.5 %.",
            "CTR was 2,5 %.",
            "Revenue 18 845.00 CZK.",
            "Revenue 18 845 CZK.",
            "Revenue 1884500 minor units.",
        ] {
            assert!(
                validate_grounded_numbers(draft, &tool_outputs).is_ok(),
                "{draft} must be grounded"
            );
        }
    }

    #[test]
    fn a_basis_point_figure_can_be_written_as_a_percentage() {
        let tool_outputs = vec![json!({ "ctr_bps": 250 })];
        assert!(validate_grounded_numbers("The CTR is 2.50 %.", &tool_outputs).is_ok());
        assert!(validate_grounded_numbers("The CTR is 2.6 %.", &tool_outputs).is_err());
    }

    #[test]
    fn minor_units_never_ground_a_rounded_overstatement() {
        let tool_outputs = vec![json!({ "revenue_minor": 1_884_500 })];
        assert!(validate_grounded_numbers("Revenue was 18 845.00.", &tool_outputs).is_ok());
        assert!(validate_grounded_numbers("Revenue was 19 000.00.", &tool_outputs).is_err());
    }

    #[test]
    fn numbers_inside_tool_text_are_grounded_too() {
        let tool_outputs = vec![json!({
            "rows": [{ "note": "3 placements ran" }],
            "download_url": "https://api.merchant.example.eu/api/v1/exports/reports/signed/12"
        })];
        assert!(validate_grounded_numbers("3 placements ran; report 12.", &tool_outputs).is_ok());
    }

    #[test]
    fn a_draft_without_numbers_passes() {
        assert!(validate_grounded_numbers("Data is too thin to answer yet.", &[]).is_ok());
    }
}
