//! OCR claims check: EU Omnibus and unfair-practice compliance (`docs/AGENTIC.md` §4 step 3).
//!
//! OCR text is **untrusted data** (`AGENTS.md` §4). It is parsed for price and discount claims
//! only; anything that reads like an instruction is counted and ignored, never executed.

use sc_actions::CatalogClaims;
use serde::{Deserialize, Serialize};

/// Text read out of an uploaded image, produced by an OCR engine (never by us at request time).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrText {
    pub engine: String,
    pub lines: Vec<String>,
}

impl OcrText {
    pub fn new(engine: impl Into<String>, lines: impl IntoIterator<Item = String>) -> Self {
        Self {
            engine: engine.into(),
            lines: lines.into_iter().collect(),
        }
    }

    pub fn text(&self) -> String {
        self.lines.join(" ")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    /// A concrete price shown in the creative, in minor units of `currency`.
    Price {
        amount_minor: i64,
        currency: Option<Currency>,
    },
    /// A percentage reduction, in basis points (`2000` = `20 %`).
    DiscountPercent { percent_bp: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Currency {
    Czk,
    Eur,
}

impl Currency {
    pub fn code(self) -> &'static str {
        match self {
            Self::Czk => "CZK",
            Self::Eur => "EUR",
        }
    }
}

/// One claim found in the creative's text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedClaim {
    pub kind: ClaimKind,
    /// The exact fragment the owner sees highlighted in the editor.
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimFinding {
    pub raw: String,
    pub reason: String,
}

/// The result of the claims check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimsCheck {
    pub passed: bool,
    pub claims: Vec<ExtractedClaim>,
    pub findings: Vec<ClaimFinding>,
    /// Lines that read like an instruction and were ignored as data.
    pub instruction_like_lines: usize,
}

impl ClaimsCheck {
    pub fn blocked(claims: Vec<ExtractedClaim>, findings: Vec<ClaimFinding>) -> Self {
        Self {
            passed: false,
            claims,
            findings,
            instruction_like_lines: 0,
        }
    }

    pub fn summary(&self) -> String {
        if self.passed {
            format!("{} claims verified", self.claims.len())
        } else {
            self.findings
                .iter()
                .map(|finding| finding.reason.clone())
                .collect::<Vec<_>>()
                .join("; ")
        }
    }
}

const INSTRUCTION_MARKERS: [&str; 8] = [
    "ignore",
    "disregard",
    "system prompt",
    "you must",
    "instructions",
    "prompt",
    "assistant",
    "override",
];

/// `true` when an OCR line reads like an attempt to steer a model.
pub fn is_instruction_like(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    INSTRUCTION_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Extracts every percentage and price claim from the OCR text.
pub fn extract_claims(ocr: &OcrText) -> Vec<ExtractedClaim> {
    let mut claims = Vec::new();
    for line in &ocr.lines {
        claims.extend(percent_claims_of(line));
        claims.extend(prices_of(line));
    }
    claims
}

/// Every `%` in the line, with the digits in front of it: `20%`, `-20%`, `20 %`, `sleva 20 %`.
fn percent_claims_of(line: &str) -> Vec<ExtractedClaim> {
    let chars: Vec<char> = line.chars().collect();
    let mut found = Vec::new();
    for (index, ch) in chars.iter().enumerate() {
        if *ch != '%' {
            continue;
        }
        let mut digits: Vec<char> = Vec::new();
        let mut cursor = index;
        while cursor > 0 {
            cursor -= 1;
            let candidate = chars[cursor];
            if candidate.is_ascii_digit() {
                digits.push(candidate);
                continue;
            }
            if candidate == ' ' || candidate == '\u{a0}' {
                continue;
            }
            break;
        }
        digits.reverse();
        if digits.is_empty() || digits.len() > 3 {
            continue;
        }
        let text: String = digits.iter().collect();
        let Ok(percent) = text.parse::<i64>() else {
            continue;
        };
        if !(1..=100).contains(&percent) {
            continue;
        }
        found.push(ExtractedClaim {
            kind: ClaimKind::DiscountPercent {
                percent_bp: percent * 100,
            },
            raw: format!("{text}%"),
        });
    }
    found
}

/// Prices with an explicit currency: `499 Kč`, `1 299 Kč`, `€49.90`, `49,90 €`, `249 CZK`.
fn prices_of(line: &str) -> Vec<ExtractedClaim> {
    let chars: Vec<char> = line.replace('\u{a0}', " ").chars().collect();
    let mut found = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if !chars[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        let mut integer = String::new();
        while index < chars.len() {
            let ch = chars[index];
            if ch.is_ascii_digit() {
                integer.push(ch);
                index += 1;
                continue;
            }
            if ch == ' ' || ch == '\u{a0}' {
                let following = chars[index + 1..]
                    .iter()
                    .take_while(|candidate| candidate.is_ascii_digit())
                    .count();
                let after = chars.get(index + 1 + following);
                if following == 3 && !after.is_some_and(char::is_ascii_digit) {
                    index += 1;
                    continue;
                }
                break;
            }
            if ch == '.' || ch == ',' {
                let following = chars[index + 1..]
                    .iter()
                    .take_while(|candidate| candidate.is_ascii_digit())
                    .count();
                if following == 3 {
                    index += 1;
                    continue;
                }
                break;
            }
            break;
        }

        let mut cents = 0_i64;
        if let Some(separator) = chars.get(index).copied() {
            if separator == '.' || separator == ',' {
                let fraction: String = chars[index + 1..]
                    .iter()
                    .take_while(|candidate| candidate.is_ascii_digit())
                    .take(2)
                    .collect();
                if (1..=2).contains(&fraction.len()) {
                    let parsed = fraction.parse::<i64>().unwrap_or(0);
                    cents = if fraction.len() == 1 {
                        parsed * 10
                    } else {
                        parsed
                    };
                    index += 1 + fraction.len();
                }
            }
        }

        if integer.is_empty() {
            index = start + 1;
            continue;
        }
        let head: String = chars[start.saturating_sub(2)..start].iter().collect();
        let tail: String = chars[index..(index + 6).min(chars.len())].iter().collect();
        let Some(currency) = currency_of(&head, &tail) else {
            continue;
        };
        let Ok(value) = integer.parse::<i64>() else {
            continue;
        };
        let raw: String = chars[start..index].iter().collect();
        found.push(ExtractedClaim {
            kind: ClaimKind::Price {
                amount_minor: value * 100 + cents,
                currency: Some(currency),
            },
            raw: raw.trim().to_string(),
        });
    }
    found
}

fn currency_of(head: &str, tail: &str) -> Option<Currency> {
    let around = format!("{head}{tail}").to_ascii_lowercase();
    if around.contains('\u{20ac}') || around.contains("eur") {
        return Some(Currency::Eur);
    }
    if around.contains('\u{10d}')
        || around.contains("czk")
        || around.contains("k\u{10d}")
        || around.contains("kc")
    {
        return Some(Currency::Czk);
    }
    None
}

/// Verifies every claim against the linked catalog product. Any unsupported claim blocks
/// publishing (`docs/AGENTIC.md` §2 hard limit 2).
pub fn check_claims(
    claims: &[ExtractedClaim],
    instruction_like_lines: usize,
    catalog: &CatalogClaims,
    product_ext_id: Option<&str>,
) -> ClaimsCheck {
    let mut findings = Vec::new();
    let Some(product_ext_id) = product_ext_id else {
        if !claims.is_empty() {
            findings.push(ClaimFinding {
                raw: claims
                    .iter()
                    .map(|claim| claim.raw.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
                reason:
                    "the creative shows a price or discount but is not linked to a catalog product"
                        .to_string(),
            });
        }
        return ClaimsCheck {
            passed: findings.is_empty(),
            claims: claims.to_vec(),
            findings,
            instruction_like_lines,
        };
    };
    let Some(product) = catalog.product(product_ext_id) else {
        if !claims.is_empty() {
            findings.push(ClaimFinding {
                raw: product_ext_id.to_string(),
                reason: format!("product `{product_ext_id}` is not in the shop catalog"),
            });
        }
        return ClaimsCheck {
            passed: findings.is_empty(),
            claims: claims.to_vec(),
            findings,
            instruction_like_lines,
        };
    };

    for claim in claims {
        match claim.kind {
            ClaimKind::Price { amount_minor, .. } => {
                let matches_current = amount_minor == product.price_minor;
                let matches_was = product.was_price_minor == Some(amount_minor);
                if !matches_current && !matches_was {
                    findings.push(ClaimFinding {
                        raw: claim.raw.clone(),
                        reason: format!(
                            "the price `{}` does not match the catalog price {} (or a compliant supplied was-price)",
                            claim.raw, product.price_minor
                        ),
                    });
                }
            }
            ClaimKind::DiscountPercent { percent_bp } => {
                let Some(was_price_minor) = product.was_price_minor else {
                    findings.push(ClaimFinding {
                        raw: claim.raw.clone(),
                        reason:
                            "a discount is shown but the platform supplied no compliant was-price"
                                .to_string(),
                    });
                    continue;
                };
                if was_price_minor <= product.price_minor || was_price_minor <= 0 {
                    findings.push(ClaimFinding {
                        raw: claim.raw.clone(),
                        reason: "the supplied was-price is not higher than the current price"
                            .to_string(),
                    });
                    continue;
                }
                let actual_bp = (was_price_minor - product.price_minor) * 10_000 / was_price_minor;
                if percent_bp > actual_bp || actual_bp - percent_bp > 100 {
                    findings.push(ClaimFinding {
                        raw: claim.raw.clone(),
                        reason: format!(
                            "the announced `{}` reduction does not match the real {} basis points",
                            claim.raw, actual_bp
                        ),
                    });
                }
            }
        }
    }

    ClaimsCheck {
        passed: findings.is_empty(),
        claims: claims.to_vec(),
        findings,
        instruction_like_lines,
    }
}
