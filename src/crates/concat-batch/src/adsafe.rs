// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Deterministic Facebook ad-policy safety net for `ad_safe` mode.
//!
//! Catches banned health/body-effect claims, time-span promises, before/after
//! framing, body-attacking questions, medicine comparisons, fake scarcity,
//! and phone-number prompts while allowing the product's own name.

use std::sync::OnceLock;

use regex::Regex;

/// Case-insensitive word-boundary patterns covering Facebook's Personal
/// Health & Appearance and Misleading Claims policies.
const PATTERNS: &[&str] = &[
    r"\bweight[- ]?loss\b",
    r"\blose weight\b",
    r"\bslimming\b",
    r"\bfat[- ]?(?:burn\w*|reduc\w*)\b",
    r"\bbelly fat\b",
    r"\bdetox\w*\b",
    r"\btoxins?\b",
    r"\bwater retention\b",
    r"\bswelling\b",
    r"\bweight control\b",
    r"\bmetabolism\b",
    r"\bfeeling heavy\b",
    r"\bbloated\b",
    r"\boverweight\b",
    r"\bin (?:just )?\d+ (?:days?|nights?|weeks?)\b",
    r"\b\d+[- ]?(?:days?|nights?|weeks?)\b",
    r"\bbefore (?:and|&) after\b",
    r"\bbefore/after\b",
    r"\bno pills\b",
    r"\bfirst \d+ (?:people|orders|customers)\b",
    r"\bonly today\b",
    r"\bphone number\b",
];

fn compiled() -> &'static [Regex] {
    static RULES: OnceLock<Vec<Regex>> = OnceLock::new();
    RULES.get_or_init(|| {
        PATTERNS
            .iter()
            .map(|p| Regex::new(&format!("(?i){p}")).expect("valid adsafe regex"))
            .collect()
    })
}

/// Removes every case-insensitive occurrence of each non-empty entry in
/// `allow` (such as the product name) from `text`, replacing it with a space
/// so adjacent words do not merge.
fn strip_allowed(text: &str, allow: &[&str]) -> String {
    let mut cleaned = text.to_owned();
    for entry in allow {
        let needle = entry.trim();
        if needle.is_empty() {
            continue;
        }
        let pattern = format!("(?i){}", regex::escape(needle));
        if let Ok(re) = Regex::new(&pattern) {
            cleaned = re.replace_all(&cleaned, " ").into_owned();
        }
    }
    cleaned
}

/// Returns the distinct banned matches found in `text`, ignoring any
/// occurrence of the strings in `allow` (typically the product name).
pub fn hits(text: &str, allow: &[&str]) -> Vec<String> {
    let cleaned = strip_allowed(text, allow);
    let mut found = Vec::new();
    for re in compiled() {
        for m in re.find_iter(&cleaned) {
            let s = m.as_str().to_owned();
            if !found
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(&s))
            {
                found.push(s);
            }
        }
    }
    found
}

/// Returns every non-empty trimmed line of `text` that triggers at least one
/// banned pattern (ignoring `allow`).
pub fn offending_lines(text: &str, allow: &[&str]) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !hits(line, allow).is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Review note format added to `result.json` when a flagged line still
/// remains after the one-shot retry.
pub fn review_note(text: &str) -> String {
    format!("câu có thể vi phạm chính sách quảng cáo: {}", text.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_unsafe_example_from_spec_is_caught() {
        let unsafe_examples = [
            "Slimming & Fat-Reducing Foot Patch",
            "weight-loss patch",
            "Feel lighter & more confident in just 7 nights!",
            "Refresh your body in 7 days",
            "7-DAY NIGHTTIME WELLNESS ROUTINE!",
            "Can't lose weight? Stop and listen.",
            "Tried everything yet still feeling heavy?",
            "Natural Herbal Ingredients ▪ No Pills, Wake Up Refreshed",
            "Detox mechanism through skin",
            "Thermal effect weight control",
            "Reduces water retention & swelling",
            "FIRST 20 PEOPLE: 50% OFF + BUY 3 GET 1 FREE!",
            "LEAVE YOUR PHONE NUMBER IN THE COMMENTS TO ORDER!",
            "MESSAGE OUR PAGE WITH YOUR PHONE NUMBER!",
            "Real before and after results!",
            "Boosts your metabolism and removes toxins",
            "Burn belly fat fast — only today!",
        ];
        for sample in unsafe_examples {
            assert!(
                !hits(sample, &[]).is_empty(),
                "expected hit for unsafe sample: {sample:?}"
            );
        }
    }

    #[test]
    fn every_safe_example_from_spec_passes() {
        let safe_examples = [
            "Deep Cleansing Herbal Foot Patch",
            "Wake Up Feeling Light & Refreshed!",
            "Your simple bedtime habit - use it while you sleep!",
            "NIGHTTIME SELF-CARE ROUTINE!",
            "Your Nightly Self-Care Moment",
            "Looking for an easy night routine?",
            "Natural Herbal Ingredients - Wake Up Refreshed",
            "Simple Peel-and-Stick Night Routine",
            "50% OFF + BUY 3 GET 1 FREE + FREE SHIPPING!",
            "50% OFF + BUY 3 GET 1 FREE",
            "MESSAGE US NOW TO ORDER!",
            "Working on a slimmer waistline and a lighter, fitter you?",
            "Pair it with balanced meals and daily movement",
            "Your body goals start with a relaxing nighttime ritual.",
        ];
        for sample in safe_examples {
            assert!(
                hits(sample, &[]).is_empty(),
                "unexpected hit for safe sample {sample:?}: {:?}",
                hits(sample, &[])
            );
        }
    }

    #[test]
    fn product_name_allow_list_exempts_the_product_name() {
        assert!(
            hits(
                "Try Deep Cleansing Herbal Foot Patch tonight!",
                &["Deep Cleansing Herbal Foot Patch"]
            )
            .is_empty()
        );
        // Even if the product's own name contains a flagged word, keeping the
        // product name does not count as a hit, while an extra claim still does.
        assert!(
            hits(
                "Order Herbal Detox Foot Patch today!",
                &["Herbal Detox Foot Patch"]
            )
            .is_empty()
        );
        assert!(
            !hits(
                "Herbal Detox Foot Patch — lose weight fast!",
                &["Herbal Detox Foot Patch"]
            )
            .is_empty()
        );
    }

    #[test]
    fn offending_lines_and_review_note() {
        let post =
            "Wake up feeling refreshed!\n\nFIRST 20 PEOPLE: 50% OFF!\nMESSAGE US NOW TO ORDER!";
        assert_eq!(
            offending_lines(post, &[]),
            vec!["FIRST 20 PEOPLE: 50% OFF!".to_owned()]
        );
        assert_eq!(
            review_note("FIRST 20 PEOPLE: 50% OFF!"),
            "câu có thể vi phạm chính sách quảng cáo: FIRST 20 PEOPLE: 50% OFF!"
        );
    }
}
