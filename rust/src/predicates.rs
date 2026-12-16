//! Predicate classification for bi-temporal supersession & contradiction detection (`core/predicates.py`).

use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::HashSet;

const SINGLE_VALUED_PREFIXES: &[&str] = &[
    "current_",
    "deployed_",
    "max_",
    "min_",
    "count_of",
];

const SINGLE_VALUED_PHRASES: &[&str] = &[
    "work_at",
    "works_at",
    "worked_at",
    "works_for",
    "works_as",
    "role_at",
    "job_title",
    "runs_on",
    "can_handle",
    "recommended_action",
    "lives_in",
    "live_in",
    "lives_at",
    "resides_in",
    "reside_in",
    "based_in",
    "located_in",
    "located_at",
    "home_city",
    "home_country",
    "home_address",
    "employed_by",
    "employed_at",
    "married_to",
    "is_married_to",
    "marital_status",
    "relationship_status",
];

const SINGLE_VALUED_EXACT: &[&str] = &[
    "uses",
    "recommended",
    "recommendation",
    "home",
    "based",
    "lives",
    "resides",
    "status",
    "rate",
];

const SINGLE_VALUED_TOKENS: &[&str] = &[
    "reside",
    "resides",
    "employer",
    "occupation",
    "age",
    "marital",
    "married",
    "spouse",
    "blocked",
    "capacity",
    "version",
    "quota",
    "threshold",
    "timeout",
    "limit",
];

const MULTI_VALUED_TOKENS: &[&str] = &[
    "visited",
    "visit",
    "did",
    "met",
    "meets",
    "likes",
    "liked",
    "like",
    "owns",
    "own",
    "attended",
    "attends",
    "watched",
    "read",
    "tried",
    "went",
    "ate",
    "played",
    "bought",
    "experienced",
    "activity",
    "hobby",
    "enjoys",
];

static QUANTIFIED_OBJ_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\s*(?:~|≈|<=|>=|<|>)?\s*[$€£]?\d[\d,.]*\s*(?:[a-zA-Z%/][\w\s/%.-]*)?$").unwrap()
});

static SPLIT_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[^a-z0-9]+").unwrap());

pub fn pred_tokens(pred: &str) -> HashSet<String> {
    SPLIT_RE
        .split(&pred.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

pub fn is_single_valued(pred: &str) -> bool {
    if pred.is_empty() {
        return false;
    }
    let p = pred.to_ascii_lowercase();
    if SINGLE_VALUED_EXACT.contains(&p.as_str()) {
        return true;
    }
    if SINGLE_VALUED_PREFIXES.iter().any(|pre| p.starts_with(pre)) {
        return true;
    }
    // Normalized underscore form for multi-token phrase matching (avoids substring hits like "age" in "encourages").
    let norm = SPLIT_RE
        .split(&p)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if SINGLE_VALUED_PHRASES.iter().any(|ph| {
        norm == *ph
            || norm.starts_with(&format!("{}_", ph))
            || norm.ends_with(&format!("_{}", ph))
            || norm.contains(&format!("_{}_", ph))
    }) {
        return true;
    }
    let toks = pred_tokens(&p);
    SINGLE_VALUED_TOKENS.iter().any(|t| toks.contains(*t))
}

pub fn supersedable(pred: &str, obj: Option<&str>) -> bool {
    if pred.is_empty() {
        return false;
    }
    if is_single_valued(pred) {
        return true;
    }
    if let Some(o) = obj {
        if QUANTIFIED_OBJ_RE.is_match(o) {
            let toks = pred_tokens(pred);
            return !MULTI_VALUED_TOKENS.iter().any(|m| toks.contains(*m));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_based_cues_avoid_substring_false_positives() {
        // Real single-valued predicates MUST remain supersedable
        for p in [
            "lives_in",
            "lives",
            "resides",
            "works_at",
            "works_for",
            "works_as",
            "current_role",
            "age",
            "marital_status",
            "relationship_status",
            "status",
            "deployed_version",
            "max_retries",
            "rate_limit",
            "uses",
            "is_blocked_by",
            "runs_on",
            "based_in",
        ] {
            assert!(is_single_valued(p), "expected {} to be single-valued", p);
        }
        // Multi-valued / unrelated predicates containing substrings like "age"/"live"/"home" MUST NOT supersede
        for p in [
            "encourages",
            "encouraged",
            "manages_team",
            "language_spoken",
            "delivered_to",
            "wants_to_live_near",
            "lives_for",
            "homework",
            "has_status_update",
            "likes",
            "did_activity",
            "visited",
        ] {
            assert!(!is_single_valued(p), "expected {} NOT to be single-valued", p);
        }
    }
}
