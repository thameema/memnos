//! Fact extraction, regex NER, developer signal extraction, and usage pricing (`extract.rs`).

use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedFact {
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub predicate: String,
    #[serde(default)]
    pub object: String,
    pub statement: String,
}

static PROPER_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\b[A-Z][a-zA-Z]{2,}\b").unwrap());
static PR_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\b(PR|MR|pull request|issue)\s*#?(\d{1,7})\b").unwrap());
static SHA_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\b(?:commit|sha|rev(?:ision)?)[ :@]+([0-9a-f]{7,40})\b").unwrap());
static VER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\bv(\d+\.\d+\.\d+(?:-[0-9A-Za-z.]+)?)\b|\b(?:version|released?|tagged?)\s+v?(\d+\.\d+(?:\.\d+)?)\b")
        .unwrap()
});

const STOP_ENTITIES: &[&str] = &[
    "The", "This", "That", "These", "Those", "There", "Then", "They", "Their", "Them", "And",
    "But", "For", "Not", "You", "Your", "Yours", "Our", "Out", "Are", "Was", "Were", "What",
    "When", "Where", "Which", "Who", "Why", "How", "Have", "Has", "Had", "Will", "Would", "Could",
    "Should", "Yeah", "Yes", "Hey", "Hi", "Hello", "Okay", "Sure", "Well", "Just", "Now", "Got",
    "Get", "Let", "Some", "Any", "All", "One", "Two", "Day", "Days", "Week", "Month", "Year",
    "Time", "Thing", "Things", "Really", "Maybe", "Did", "Does", "Can", "May", "Might", "Must",
    "Also", "Even", "Still", "Here", "Great", "Cool", "Thanks", "Thank", "Nice", "Update", "See",
    "Good", "Right", "Sorry",
];

pub fn extract_entities(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for m in PROPER_RE.find_iter(text) {
        let s = m.as_str();
        if STOP_ENTITIES.contains(&s) || !seen.insert(s.to_ascii_lowercase()) {
            continue;
        }
        out.push(s.to_string());
    }
    out
}

pub fn extract_developer_signals(text: &str) -> Vec<ExtractedFact> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |stmt: String| {
        if out.len() < 12 && seen.insert(stmt.clone()) {
            out.push(ExtractedFact {
                subject: String::new(),
                predicate: String::new(),
                object: String::new(),
                statement: stmt,
            });
        }
    };
    for cap in PR_RE.captures_iter(text) {
        let kind = &cap[1];
        let label = if kind.eq_ignore_ascii_case("pr") || kind.eq_ignore_ascii_case("mr") {
            kind.to_ascii_uppercase()
        } else {
            kind.to_ascii_lowercase()
        };
        push(format!("References {} #{}", label, &cap[2]));
    }
    for cap in SHA_RE.captures_iter(text) {
        push(format!("References commit {}", cap[1].to_ascii_lowercase()));
    }
    for cap in VER_RE.captures_iter(text) {
        let v = cap
            .get(1)
            .or_else(|| cap.get(2))
            .map(|m| m.as_str())
            .unwrap_or("");
        if !v.is_empty() {
            push(format!("Mentions version {}", v));
        }
    }
    out
}

pub fn estimate_cost_usd(model: &str, prompt_tokens: u32, completion_tokens: u32) -> f64 {
    let (pin, pout) = match model {
        "text-embedding-3-small" => (0.02, 0.0),
        "text-embedding-3-large" => (0.13, 0.0),
        "gpt-4o-mini" => (0.15, 0.60),
        "gpt-4.1-mini" => (0.40, 1.60),
        "gpt-4.1-nano" => (0.10, 0.40),
        "gpt-4o" => (2.50, 10.00),
        _ => (0.0, 0.0),
    };
    (prompt_tokens as f64 / 1_000_000.0) * pin + (completion_tokens as f64 / 1_000_000.0) * pout
}

/// Speaker-aware extraction profiles (parity with `core/service.py`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractProfile {
    Developer,
    DeveloperAssistant,
    Benchmark,
    Conversation,
}

impl ExtractProfile {
    pub fn from_str_opt(s: Option<&str>) -> Option<Self> {
        match s.map(str::trim).filter(|x| !x.is_empty()).map(str::to_ascii_lowercase).as_deref() {
            Some("developer") | Some("dev") => Some(Self::Developer),
            Some("developer_assistant") | Some("assistant") => Some(Self::DeveloperAssistant),
            Some("benchmark") => Some(Self::Benchmark),
            Some("conversation") | Some("chat") | Some("general") => Some(Self::Conversation),
            _ => None,
        }
    }
}

/// Resolve the extraction profile for a turn: explicit caller opt-in (`profile: "conversation"`,
/// `"developer"`, `"assistant"`, `"benchmark"`) takes priority; otherwise `assistant` uses
/// `DeveloperAssistant` and all other callers keep the default `Developer` profile for strict
/// backwards compatibility.
pub fn resolve_extract_profile(explicit: Option<&str>, speaker: Option<&str>) -> ExtractProfile {
    if let Some(p) = ExtractProfile::from_str_opt(explicit) {
        return p;
    }
    if is_assistant_speaker(speaker) {
        return ExtractProfile::DeveloperAssistant;
    }
    ExtractProfile::Developer
}

pub const EXTRACT_PROMPT_BENCHMARK: &str = concat!(
    "Extract EVERY atomic, self-contained FACT about any person, ",
    "project, or work item in this conversation — be EXHAUSTIVE, do not skip minor ",
    "details. Cover: hobbies & activities, experiences & events, preferences & ",
    "opinions, possessions, relationships & who they met, places been/lived, jobs & ",
    "education, plans, feelings/values, and decisions/outcomes/identifiers from work ",
    "discussions. PRESERVE identifiers VERBATIM in statements — ticket keys (ABC-123), ",
    "PR/MR numbers, version numbers, URLs, file/host names — never paraphrase them ",
    "away. List EACH distinct item separately (e.g. one fact per martial ",
    "art, per dessert, per country). RESOLVE relative dates ('yesterday','last ",
    "Saturday') to ABSOLUTE using DATE, and pronouns to named people. For each fact: ",
    "statement = a full self-contained sentence (with the date if known); subject = ",
    "the named person OR work item/system it's about; predicate = a short normalized ",
    "relation ('lives_in','works_at','did_activity','met_person','visited','likes'; ",
    "for work items: 'uses','status','is_blocked_by','can_handle','runs_on') or '' if ",
    "it doesn't fit; object = the value or ''. When a fact CHANGES or REVERSES a ",
    "previous state ('switched to','no longer','now handles'), fill subject and the ",
    "SAME predicate the prior fact would use, with the NEW value as object — e.g. 'we ",
    "switched the pipeline to MySQL' -> {\"subject\":\"pipeline\",\"predicate\":\"uses\",",
    "\"object\":\"MySQL\",\"statement\":\"The pipeline uses MySQL.\"}. EVERY fact object MUST ",
    "have all four keys. ALWAYS include a statement even when ",
    "subject/predicate/object are empty. JSON {\"facts\":[{\"subject\":\"\",\"predicate\":\"\",",
    "\"object\":\"\",\"statement\":\"...\"}]}."
);

pub const EXTRACT_TAIL: &str = concat!(
    "PRESERVE identifiers VERBATIM in statements — ticket keys (ABC-123), PR/issue numbers ",
    "(#123), version numbers, commit SHAs, URLs, file paths, host names, ports — never ",
    "paraphrase them away. RESOLVE relative dates ('yesterday','last Saturday') to ABSOLUTE ",
    "using DATE, and pronouns to the named person or system. For each fact: statement = a ",
    "full self-contained sentence (with the date if known); subject = the named person OR ",
    "work item/system it's about; predicate = a short normalized relation or '' if none ",
    "fits; object = the value or ''. When a fact CHANGES or REVERSES a previous state ",
    "('switched to','no longer','now handles','is now'), fill subject and the SAME predicate ",
    "the prior fact would use, with the NEW value as object — e.g. 'we switched the pipeline ",
    "to MySQL' -> {\"subject\":\"pipeline\",\"predicate\":\"uses\",\"object\":\"MySQL\",\"statement\":",
    "\"The pipeline uses MySQL.\"}. EVERY fact object MUST have all four keys. ALWAYS include ",
    "a statement even when subject/predicate/object are empty. JSON {\"facts\":[{\"subject\":\"\",",
    "\"predicate\":\"\",\"object\":\"\",\"statement\":\"...\"}]}."
);

pub fn who_clause(user_name: Option<&str>) -> String {
    if let Some(name) = user_name.map(str::trim).filter(|s| !s.is_empty()) {
        format!(
            "The human in this conversation is \"{name}\": resolve \"I\", \"me\", \"my\", \
             \"the user\" and \"the developer\" to \"{name}\" and use exactly \
             \"{name}\" as the subject of facts about them. "
        )
    } else {
        "Refer to the human in this conversation consistently with the subject \"user\" \
         (never \"I\", \"me\", \"the developer\", or a guessed name). "
            .to_string()
    }
}

pub fn extract_prompt(profile: ExtractProfile, date_iso: &str, user_name: Option<&str>) -> String {
    if profile == ExtractProfile::Benchmark {
        return format!("DATE: {}. {}", date_iso, EXTRACT_PROMPT_BENCHMARK);
    }
    let clean_user = user_name.map(str::trim).filter(|s| !s.is_empty());
    let who = who_clause(clean_user);
    match profile {
        ExtractProfile::DeveloperAssistant => {
            let human = match clean_user {
                Some(n) => format!("\"{}\"", n),
                None => "\"user\"".to_string(),
            };
            format!(
                "DATE: {date_iso}. The text below was written by an AI coding ASSISTANT (a reply or \
                 status report to the human it works for). Its full text is already stored \
                 verbatim, so do NOT log or summarize what the assistant did. Extract ONLY durable \
                 facts a future work session would need, and ONLY of these four kinds: \
                 (1) DECISIONS made — what was chosen, and why if stated; \
                 (2) concrete OUTCOMES/RESULTS — tests passed/failed with counts, root cause \
                 found, measured values, verdicts; \
                 (3) IDENTIFIERS tied to what they identify — PR/issue/ticket numbers, versions, \
                 commit SHAs, hostnames, ports, file paths, URLs; \
                 (4) explicit STATE CHANGES of a system or work item — deployed, merged, \
                 released, fixed, broken, blocked, reverted, 'X is now Y'. \
                 Do NOT extract: activity narration ('added', 'updated', 'ran', 'checked', \
                 'looked at', 'reviewed'), next-step plans or offers, explanations of how code \
                 works, restatements of the human's request, hedges or questions, or anything \
                 about the assistant itself. Most replies yield 0-5 facts; return \
                 {{\"facts\": []}} when nothing qualifies — never pad. \
                 subject = the work item / system / project the fact is about — NEVER \
                 'assistant', 'agent', 'Claude' or 'I'; use {human} only for a fact about the \
                 human. {who}\
                 predicate = one of 'decided', 'status', 'result', 'root_cause', 'version', \
                 'deployed_version', 'merged_as', 'fixed_in', 'is_blocked_by', 'uses', \
                 'runs_on', 'identifier', or ''. {EXTRACT_TAIL}"
            )
        }
        ExtractProfile::Developer => {
            format!(
                "DATE: {date_iso}. You maintain long-term memory for a software developer who works \
                 with an AI coding assistant. Extract the atomic, self-contained FACTS in this text \
                 that would still be worth knowing in a future session. {who}\
                 Cover: decisions and their rationale; preferences, conventions, rules and \
                 constraints the person states; plans and commitments; people, roles and \
                 relationships; projects, systems and tools and how they are configured or used; \
                 concrete outcomes, results and identifiers; and personal facts the person shares \
                 about themselves (home, work, family, schedule). List each distinct item \
                 separately, but do NOT extract small talk, greetings, the request itself restated \
                 as a fact ('the user asked to fix X'), or transient step-by-step narration. \
                 Suggested predicates: 'decided', 'prefers', 'rule', 'plans_to', 'works_at', \
                 'lives_in', 'role', 'uses', 'status', 'is_blocked_by', 'runs_on', 'version', \
                 'result'. {EXTRACT_TAIL}"
            )
        }
        ExtractProfile::Conversation => {
            let spk_clause = match clean_user {
                Some(n) if !n.eq_ignore_ascii_case("user") => format!(
                    "The current speaker is \"{n}\": resolve \"I\", \"me\", \"my\", \"myself\" to \"{n}\" \
                     and use \"{n}\" as subject for facts about them. Resolve \"you\"/\"your\" to the \
                     other participant named in the conversation or prior turns."
                ),
                _ => "Resolve every pronoun (\"I\", \"you\", \"he\", \"she\", \"they\", \"it\", \"there\") \
                     to the specific named person, organization, place, or entity from the turn or prior turns."
                    .to_string(),
            };
            format!(
                "SESSION DATE: {date_iso}. You maintain high-recall long-term episodic and semantic memory \
                 for a multi-party conversation. Extract EVERY atomic, self-contained FACT from the CURRENT TURN \
                 only (use PRIOR TURNS strictly to resolve pronouns, short replies, and references — do NOT \
                 re-extract facts that appear only in prior turns). {spk_clause} \
                 Capture ALL concrete details, even brief mentions: events, activities, locations, \
                 relationships, roles, organizations, artifacts/media/titles/objects (preserve exact names and \
                 descriptions of any attachments), career/education/goals, plans, preferences, values, counts, \
                 durations, and work decisions or identifiers. Emit ONE separate fact per distinct item so \
                 multi-item lists remain complete and individually retrievable. \
                 CRITICAL TEMPORAL RULES: Anchor every relative time phrase to SESSION DATE ({date_iso}): \
                 NEVER stamp an event described with 'yesterday', 'last week', 'last weekend', 'last month', \
                 'last year', or 'N ago' with SESSION DATE itself — ALWAYS compute the offset date from {date_iso}: \
                 convert 'yesterday'/'tomorrow'/'last Friday' to the exact calendar date (YYYY-MM-DD); \
                 for 'last week' write 'the week before {date_iso} (around <YYYY-MM-DD minus 7d>)'; \
                 for 'last weekend' write 'the weekend before {date_iso}'; \
                 for 'next month'/'last month' write the exact Month Year; \
                 for 'N years ago' preserve both 'N years ago' and the computed year. \
                 For each fact: statement = a complete, standalone sentence containing the subject name, concrete \
                 details, and resolved date when known; subject = the named person or entity; predicate = a clean \
                 normalized snake_case relation (e.g. 'did_activity', 'visited', 'lives_in', 'moved_from', \
                 'works_at', 'studies', 'likes', 'relationship_status', 'plans_to', 'met_person', 'feels', \
                 'owns', 'uses', 'decided'); object = the concrete value or ''. \
                 NEVER invent facts not supported by the text. EVERY fact object MUST have all four keys: \
                 JSON {{\"facts\":[{{\"subject\":\"\",\"predicate\":\"\",\"object\":\"\",\"statement\":\"...\"}}]}}."
            )
        }
        ExtractProfile::Benchmark => unreachable!(),
    }
}

const ASSISTANT_DROP_PREDICATES: &[&str] = &[
    "did_activity",
    "did",
    "performed",
    "performed_activity",
    "activity",
    "worked_on",
    "met_person",
    "met",
    "visited",
    "likes",
    "enjoys",
    "hobby",
    "experienced",
    "feels",
];

const ASSISTANT_HIGH_VALUE_PREDICATES: &[&str] = &[
    "decided",
    "status",
    "result",
    "root_cause",
    "version",
    "deployed_version",
    "merged_as",
    "fixed_in",
    "is_blocked_by",
    "identifier",
];

const SELF_SUBJECTS: &[&str] = &[
    "assistant",
    "the assistant",
    "agent",
    "the agent",
    "ai",
    "claude",
    "i",
    "me",
    "we",
    "bot",
    "model",
    "claude code",
];

static HARD_IDENT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(#\d+|\b[A-Z][A-Z0-9]+-\d+\b|\bv?\d+\.\d+(?:\.\d+)*\b|https?://|\bhost\d+\b|:\d{2,5}\b|\b(?:PR|MR|issue|ticket)\s*#?\d+\b)",
    )
    .unwrap()
});
static HEX_SHA_TOKEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\b[0-9a-fA-F]{7,40}\b").unwrap());
static STATE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(deployed|merged|released|shipped|fixed|reverted|rolled back|broken|blocked|unblocked|is now|are now|now (?:uses|runs|points|lives|returns)|switched to|no longer|decided|chose|chosen|root cause|pass(?:es|ed|ing)?|fail(?:s|ed|ing)?|green|resolved|migrated|upgraded|downgraded|deprecated)\b",
    )
    .unwrap()
});

fn has_hard_identifier(stmt: &str) -> bool {
    if HARD_IDENT_RE.is_match(stmt) {
        return true;
    }
    HEX_SHA_TOKEN_RE.find_iter(stmt).any(|m| {
        let b = m.as_str().as_bytes();
        b.iter().any(|c| c.is_ascii_digit())
            && b.iter().any(|c| matches!(c, b'a'..=b'f' | b'A'..=b'F'))
    })
}

pub fn is_assistant_speaker(speaker: Option<&str>) -> bool {
    speaker
        .map(|s| s.trim().eq_ignore_ascii_case("assistant"))
        .unwrap_or(false)
}

pub fn assistant_fact_cap() -> usize {
    env::var("MEMNOS_ASSISTANT_FACT_CAP")
        .ok()
        .and_then(|s| s.trim().parse::<isize>().ok())
        .map(|n| n.max(0) as usize)
        .unwrap_or(6)
}

/// Normalize an extracted predicate identically to Python's `core/service.py`:
/// `str(f.get("predicate", "")).strip().lower().replace(" ", "_")`.
pub fn normalize_predicate(raw: &str) -> String {
    raw.trim().to_lowercase().replace(' ', "_")
}

fn json_field_str(obj: &serde_json::Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

/// Parse and normalize the LLM's `{"facts": [...]}` payload with parity to
/// `core/service.py:_extract` (trims all fields, normalizes predicate to snake_case lowercase,
/// drops entries with empty statements).
pub fn parse_extracted_facts(raw_json: &Value) -> Result<Vec<ExtractedFact>, String> {
    let Some(facts_val) = raw_json.get("facts") else {
        return Ok(Vec::new());
    };
    let arr = facts_val
        .as_array()
        .ok_or_else(|| "extraction facts field is not a JSON array".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let statement = json_field_str(obj, "statement").trim().to_string();
        if statement.is_empty() {
            continue;
        }
        let subject = json_field_str(obj, "subject").trim().to_string();
        let predicate = normalize_predicate(&json_field_str(obj, "predicate"));
        let object = json_field_str(obj, "object").trim().to_string();
        out.push(ExtractedFact {
            subject,
            predicate,
            object,
            statement,
        });
    }
    Ok(out)
}

/// Deterministic narrowing of facts extracted from an ASSISTANT turn (parity with
/// `core/service.py:filter_assistant_facts`).
pub fn filter_assistant_facts_with_cap(
    facts: Vec<ExtractedFact>,
    cap: usize,
) -> Vec<ExtractedFact> {
    let mut kept: Vec<(u8, usize, ExtractedFact)> = Vec::new();
    for mut f in facts {
        let pred = normalize_predicate(&f.predicate);
        f.predicate = pred.clone();
        let subj = f.subject.trim().to_lowercase();
        if ASSISTANT_DROP_PREDICATES.contains(&pred.as_str()) {
            continue;
        }
        let high = ASSISTANT_HIGH_VALUE_PREDICATES.contains(&pred.as_str())
            && !SELF_SUBJECTS.contains(&subj.as_str());
        let signal = has_hard_identifier(&f.statement) || STATE_RE.is_match(&f.statement);
        if !(high || signal) {
            continue;
        }
        let tier = if high { 0 } else { 1 };
        let ord = kept.len();
        kept.push((tier, ord, f));
    }
    kept.sort_by_key(|(tier, ord, _)| (*tier, *ord));
    kept.into_iter().take(cap).map(|(_, _, f)| f).collect()
}

pub fn filter_assistant_facts(facts: Vec<ExtractedFact>) -> Vec<ExtractedFact> {
    filter_assistant_facts_with_cap(facts, assistant_fact_cap())
}

/// Deterministic classifier for wake-doorbell / hook-wrapper boilerplate that should not
/// remain live in semantic memory (used by the offline/idle memory optimizer).
pub fn is_wake_doorbell_noise(statement: &str) -> bool {
    let lower = statement.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower.contains("poll and process via memnos mcp") {
        return true;
    }
    if lower.starts_with("[memnos wake #") {
        return true;
    }
    if lower.contains("new memnos message (#")
        && (lower.contains("for @") || lower.contains("poll") || lower.contains("memnos mcp"))
    {
        return true;
    }
    if lower.contains("<memnos:recall")
        || lower.contains("<memnos:inbox")
        || lower.contains("<system_message>")
    {
        return true;
    }
    false
}

/// Deterministic classifier for low-signal assistant narration facts (inverse of
/// `filter_assistant_facts_with_cap`'s keep gate). Returns `true` when an assistant-sourced
/// fact uses a dropped narration predicate OR lacks both a high-value predicate and a hard
/// identifier / concrete state-change signal.
pub fn is_assistant_chatter_fact(subject: &str, predicate: &str, statement: &str) -> bool {
    let pred = normalize_predicate(predicate);
    if ASSISTANT_DROP_PREDICATES.contains(&pred.as_str()) {
        return true;
    }
    let subj = subject.trim().to_lowercase();
    let high = ASSISTANT_HIGH_VALUE_PREDICATES.contains(&pred.as_str())
        && !SELF_SUBJECTS.contains(&subj.as_str());
    let signal = has_hard_identifier(statement) || STATE_RE.is_match(statement);
    !(high || signal)
}

pub struct Extractor {
    pub model: String,
    api_key: Option<String>,
    base_url: String,
    user_name: Option<String>,
    http: Client,
}

impl Extractor {
    pub fn from_env(openai_key: Option<String>) -> Self {
        let extract_base = env::var("MEMNOS_EXTRACT_BASE_URL").ok().filter(|s| !s.is_empty());
        let key = openai_key
            .or_else(|| env::var("OPENAI_API_KEY").ok())
            .filter(|s| !s.trim().is_empty() && !s.starts_with("secret://"))
            .or_else(|| extract_base.as_ref().map(|_| "local".to_string()));
        let base_url = extract_base
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string())
            .trim_end_matches('/')
            .to_string();
        let model = env::var("MEMNOS_EXTRACT_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());
        let user_name = env::var("MEMNOS_USER_NAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let http = Client::builder()
            .timeout(Duration::from_secs(45))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            model,
            api_key: key,
            base_url,
            user_name,
            http,
        }
    }

    pub fn with_endpoint(
        model: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self::with_endpoint_and_user(model, base_url, api_key, None)
    }

    pub fn with_endpoint_and_user(
        model: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        user_name: Option<String>,
    ) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(45))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            model: model.into(),
            api_key: Some(api_key.into()),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            user_name: user_name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            http,
        }
    }

    pub fn enabled(&self) -> bool {
        self.api_key.is_some()
    }

    pub fn user_name(&self) -> Option<&str> {
        self.user_name.as_deref()
    }

    /// Extract atomic facts via the configured LLM endpoint using a speaker-aware extraction
    /// profile, propagating transport/HTTP/parse failures as `Err` so durable background workers
    /// can retry with backoff.
    pub async fn try_extract_facts_with_profile(
        &self,
        text: &str,
        date_iso: &str,
        profile: ExtractProfile,
    ) -> Result<(Vec<ExtractedFact>, u32, u32), String> {
        self.try_extract_facts_with_context(text, date_iso, profile, None, &[])
            .await
    }

    /// Extract atomic facts with optional speaker attribution and prior-turn coreference window.
    pub async fn try_extract_facts_with_context(
        &self,
        text: &str,
        date_iso: &str,
        profile: ExtractProfile,
        speaker: Option<&str>,
        prior_turns: &[(String, String)],
    ) -> Result<(Vec<ExtractedFact>, u32, u32), String> {
        let Some(ref key) = self.api_key else {
            return Ok((Vec::new(), 0, 0));
        };
        let effective_user = if profile == ExtractProfile::Conversation {
            speaker
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(self.user_name.as_deref())
        } else {
            self.user_name.as_deref()
        };
        let sys_prompt = extract_prompt(profile, date_iso, effective_user);
        let user_msg = if prior_turns.is_empty() {
            text.to_string()
        } else {
            let mut buf = String::from(
                "PRIOR TURNS (context only — resolve pronouns and references from these; do NOT re-extract facts stated only here):\n",
            );
            for (spk, body) in prior_turns {
                let s = if spk.trim().is_empty() { "speaker" } else { spk.trim() };
                let clipped: String = body.chars().take(450).collect();
                buf.push_str(&format!("- {}: {}\n", s, clipped));
            }
            buf.push_str(&format!(
                "\nCURRENT TURN (extract facts ONLY from this turn; speaker: {}; session date: {}):\n{}",
                speaker.unwrap_or("user"),
                date_iso,
                text
            ));
            buf
        };
        let resp = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(key)
            .json(&json!({
                "model": self.model,
                "temperature": 0.0,
                "max_tokens": 2000,
                "response_format": {"type": "json_object"},
                "messages": [
                    {"role": "system", "content": sys_prompt},
                    {"role": "user", "content": user_msg}
                ]
            }))
            .send()
            .await
            .map_err(|e| format!("extraction request failed: {}", e))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "extraction endpoint returned HTTP {}: {}",
                status,
                body.chars().take(300).collect::<String>()
            ));
        }
        let val = resp
            .json::<Value>()
            .await
            .map_err(|e| format!("extraction response JSON parse error: {}", e))?;
        let tin = val
            .get("usage")
            .and_then(|u| u.get("prompt_tokens"))
            .and_then(|t| t.as_u64())
            .unwrap_or(0) as u32;
        let tout = val
            .get("usage")
            .and_then(|u| u.get("completion_tokens"))
            .and_then(|t| t.as_u64())
            .unwrap_or(0) as u32;
        let content = val
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|s| s.as_str())
            .ok_or_else(|| "extraction response missing choices[0].message.content".to_string())?;
        let raw_json: Value = serde_json::from_str(content)
            .map_err(|e| format!("extraction content invalid JSON: {}", e))?;
        let parsed = parse_extracted_facts(&raw_json)?;
        Ok((parsed, tin, tout))
    }

    /// Synthesize a concise, dated factual narrative for a session/episode transcript at write/consolidation time.
    pub async fn summarize_episode(
        &self,
        transcript: &str,
        session_date: Option<&str>,
    ) -> Result<(String, u32, u32), String> {
        let Some(ref key) = self.api_key else {
            return Err("extractor not configured".into());
        };
        let clipped: String = transcript.chars().take(12000).collect();
        let date_hdr = session_date.unwrap_or("unknown");
        let sys = format!(
            "SESSION DATE: {date_hdr}. Summarize this conversation session into a dense, factual \
             episodic memory note (120-220 words). Explicitly include: (1) all participants by name, \
             (2) concrete events, activities, places, books/titles, possessions, relationships, and \
             decisions mentioned, (3) plans, preferences, and feelings, and (4) resolved absolute \
             calendar dates anchored to SESSION DATE ({date_hdr}) for any relative time phrases \
             ('yesterday', 'last week', 'next month', 'N years ago'). Write crisp plain prose with \
             no filler or meta-commentary."
        );
        let resp = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(key)
            .json(&json!({
                "model": self.model,
                "temperature": 0.0,
                "max_tokens": 450,
                "messages": [
                    {"role": "system", "content": sys},
                    {"role": "user", "content": clipped}
                ]
            }))
            .send()
            .await
            .map_err(|e| format!("episode summary request failed: {}", e))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "episode summary HTTP {}: {}",
                status,
                body.chars().take(200).collect::<String>()
            ));
        }
        let val = resp
            .json::<Value>()
            .await
            .map_err(|e| format!("episode summary JSON parse error: {}", e))?;
        let tin = val.get("usage").and_then(|u| u.get("prompt_tokens")).and_then(|t| t.as_u64()).unwrap_or(0) as u32;
        let tout = val.get("usage").and_then(|u| u.get("completion_tokens")).and_then(|t| t.as_u64()).unwrap_or(0) as u32;
        let summary = val
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if summary.is_empty() {
            return Err("empty episode summary".into());
        }
        Ok((summary, tin, tout))
    }

    /// Opt-in query decomposition for `mode: "deep"` recall: breaks a complex multi-hop or
    /// inferential question into 1-3 focused search sub-queries plus entity names.
    pub async fn decompose_query(&self, query: &str) -> Result<(Vec<String>, Vec<String>, u32, u32), String> {
        let Some(ref key) = self.api_key else {
            return Err("extractor not configured".into());
        };
        let sys = "Decompose a memory-retrieval query into 1 to 3 concise, targeted search queries \
                   that together cover every entity, relationship, event, or attribute needed to answer \
                   the question. For comparative or multi-hop questions, emit one sub-query per entity or \
                   hop. For inferential questions, emit sub-queries covering relevant background, preferences, \
                   and history. Also list the canonical names of key entities mentioned. \
                   Return ONLY JSON: {\"sub_queries\": [\"...\"], \"entities\": [\"...\"]}.";
        let resp = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(key)
            .json(&json!({
                "model": self.model,
                "temperature": 0.0,
                "max_tokens": 220,
                "response_format": {"type": "json_object"},
                "messages": [
                    {"role": "system", "content": sys},
                    {"role": "user", "content": query}
                ]
            }))
            .send()
            .await
            .map_err(|e| format!("decompose_query request failed: {}", e))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("decompose_query HTTP {}", status));
        }
        let val = resp
            .json::<Value>()
            .await
            .map_err(|e| format!("decompose_query JSON parse error: {}", e))?;
        let tin = val.get("usage").and_then(|u| u.get("prompt_tokens")).and_then(|t| t.as_u64()).unwrap_or(0) as u32;
        let tout = val.get("usage").and_then(|u| u.get("completion_tokens")).and_then(|t| t.as_u64()).unwrap_or(0) as u32;
        let content = val
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|s| s.as_str())
            .unwrap_or("{}");
        let parsed: Value = serde_json::from_str(content).unwrap_or_else(|_| json!({}));
        let sub_queries: Vec<String> = parsed
            .get("sub_queries")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .take(3)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let entities: Vec<String> = parsed
            .get("entities")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .take(6)
                    .map(|s| s.to_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        Ok((sub_queries, entities, tin, tout))
    }

    /// Opt-in Round-2 sufficiency & missing-hop check for `mode: "deep"` recall.
    /// Given the user's question and a compact preview of Round-1 retrieved memories,
    /// returns `(sufficient, follow_up_queries, extra_entities, prompt_tokens, completion_tokens)`.
    pub async fn check_recall_sufficiency(
        &self,
        query: &str,
        context_preview: &str,
    ) -> Result<(bool, Vec<String>, Vec<String>, u32, u32), String> {
        let Some(ref key) = self.api_key else {
            return Err("extractor not configured".into());
        };
        let sys = "You are checking whether a memory retrieval result already has enough evidence \
                   to fully answer a user's question. Be thorough on multi-hop, list, comparative, \
                   and inferential questions: if the question asks for multiple items, compares two \
                   entities, or requires a second-hop detail (e.g., an event date, location, preference, \
                   or related person mentioned indirectly) that is NOT yet complete in the retrieved \
                   snippet, set sufficient=false and emit 1 to 2 concise follow-up search queries \
                   targeting ONLY the missing piece(s) plus any newly discovered entity names. \
                   If the retrieved snippet already contains complete evidence, set sufficient=true \
                   with empty arrays. Return ONLY JSON: \
                   {\"sufficient\": true/false, \"follow_up_queries\": [\"...\"], \"entities\": [\"...\"]}.";
        let user_msg = format!(
            "Question: {}\n\nRetrieved snippet:\n{}",
            query,
            if context_preview.len() > 4000 {
                &context_preview[..context_preview.floor_char_boundary(4000)]
            } else {
                context_preview
            }
        );
        let resp = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(key)
            .json(&json!({
                "model": self.model,
                "temperature": 0.0,
                "max_tokens": 180,
                "response_format": {"type": "json_object"},
                "messages": [
                    {"role": "system", "content": sys},
                    {"role": "user", "content": user_msg}
                ]
            }))
            .send()
            .await
            .map_err(|e| format!("check_recall_sufficiency request failed: {}", e))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("check_recall_sufficiency HTTP {}", status));
        }
        let val = resp
            .json::<Value>()
            .await
            .map_err(|e| format!("check_recall_sufficiency JSON parse error: {}", e))?;
        let tin = val.get("usage").and_then(|u| u.get("prompt_tokens")).and_then(|t| t.as_u64()).unwrap_or(0) as u32;
        let tout = val.get("usage").and_then(|u| u.get("completion_tokens")).and_then(|t| t.as_u64()).unwrap_or(0) as u32;
        let content = val
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|s| s.as_str())
            .unwrap_or("{}");
        let parsed: Value = serde_json::from_str(content).unwrap_or_else(|_| json!({}));
        let sufficient = parsed.get("sufficient").and_then(|v| v.as_bool()).unwrap_or(true);
        let follow_ups: Vec<String> = parsed
            .get("follow_up_queries")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .take(2)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let entities: Vec<String> = parsed
            .get("entities")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .take(4)
                    .map(|s| s.to_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        Ok((sufficient, follow_ups, entities, tin, tout))
    }

    pub async fn try_extract_facts(
        &self,
        text: &str,
        date_iso: &str,
    ) -> Result<(Vec<ExtractedFact>, u32, u32), String> {
        self.try_extract_facts_with_profile(text, date_iso, ExtractProfile::Developer)
            .await
    }

    pub async fn extract_facts(&self, text: &str, date_iso: &str) -> (Vec<ExtractedFact>, u32, u32) {
        self.try_extract_facts(text, date_iso)
            .await
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn f(subject: &str, predicate: &str, object: &str, statement: &str) -> ExtractedFact {
        ExtractedFact {
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.into(),
            statement: statement.into(),
        }
    }

    #[test]
    fn prompt_profiles_match_python_golden_and_rules() {
        let body_sha = hex::encode(Sha256::digest(EXTRACT_PROMPT_BENCHMARK.as_bytes()));
        assert_eq!(
            body_sha,
            "76836fbacce8ac46e4d94cddb5ea871386fe9eea03f1fedb47fd81c92a5212f2",
            "benchmark prompt body must stay byte-identical to Python golden"
        );
        let full_bench = extract_prompt(ExtractProfile::Benchmark, "2026-01-01", None);
        let full_sha = hex::encode(Sha256::digest(full_bench.as_bytes()));
        assert_eq!(
            full_sha,
            "d38a9d7666622812d098ce8d0980734c9faffa1bf5991ef82cc9201d041cc77d",
            "full benchmark prompt must stay byte-identical to Python golden"
        );

        let p_dev = extract_prompt(ExtractProfile::Developer, "2026-09-24", Some("Alex Rivera"));
        let p_asst = extract_prompt(
            ExtractProfile::DeveloperAssistant,
            "2026-09-24",
            Some("Alex Rivera"),
        );
        for p in [&p_dev, &p_asst] {
            assert!(p.contains("\"Alex Rivera\""), "missing user_name clause");
            assert!(p.contains("resolve \"I\""), "missing pronoun resolution");
            assert!(
                p.contains("CHANGES or REVERSES a previous state"),
                "missing supersession change/reversal tail"
            );
            assert!(p.contains("switched the pipeline to MySQL"));
            for bad in ["EXHAUSTIVE", "martial", "dessert", "did_activity", "met_person"] {
                assert!(!p.contains(bad), "live prompt must not contain {bad}");
            }
        }
        assert!(p_asst.contains("AI coding ASSISTANT"));
        assert!(p_asst.contains("return {\"facts\": []}"));

        let p_anon = extract_prompt(ExtractProfile::Developer, "2026-09-24", None);
        assert!(p_anon.contains("subject \"user\""));

        let p_conv = extract_prompt(ExtractProfile::Conversation, "2023-05-25", Some("Jordan"));
        assert!(p_conv.contains("\"Jordan\""));
        assert!(p_conv.contains("SESSION DATE: 2023-05-25"));
        assert!(p_conv.contains("CRITICAL TEMPORAL RULES"));

        assert_eq!(resolve_extract_profile(Some("conversation"), Some("user")), ExtractProfile::Conversation);
        assert_eq!(resolve_extract_profile(Some("conversation"), Some("Jordan")), ExtractProfile::Conversation);
        assert_eq!(resolve_extract_profile(None, Some("assistant")), ExtractProfile::DeveloperAssistant);
        assert_eq!(resolve_extract_profile(None, Some("user")), ExtractProfile::Developer);
        assert_eq!(resolve_extract_profile(None, Some("git")), ExtractProfile::Developer);
        // Custom speaker names stay on Developer unless caller explicitly opts into profile:"conversation".
        assert_eq!(resolve_extract_profile(None, Some("Jordan")), ExtractProfile::Developer);
    }

    #[test]
    fn filter_assistant_facts_matches_python_allowlist_and_cap() {
        // Exact 17-fact status-report fixture from tests/test_speaker_aware_extraction.py
        let old_style = vec![
            f("user", "did_activity", "add brief card in vs-others section", "The user added a brief card in the vs-others section."),
            f("agent", "did_activity", "updated the hero copy", "The agent updated the hero copy."),
            f("assistant", "did_activity", "ran the full test suite", "The assistant ran the full test suite."),
            f("test suite", "result", "212 passed, 0 failed", "The full test suite result was 212 passed, 0 failed."),
            f("flaky recall test", "root_cause", "stale HNSW index after the schema reset", "The root cause of the flaky recall test was a stale HNSW index after the schema reset."),
            f("assistant", "fixed", "flaky recall test", "The assistant fixed the flaky recall test by recreating the index in the fixture."),
            f("PR #146", "status", "opened", "PR #146 was opened to fix issue #144."),
            f("PR #146", "status", "CI green", "CI is green for PR #146."),
            f("PR #146", "merged_as", "a1b2c3d", "PR #146 was merged as a1b2c3d."),
            f("memnos", "deployed_version", "v0.4.12", "v0.4.12 was deployed to host3."),
            f("compare.html", "includes", "brief card", "compare.html includes a brief card in the vs-others section."),
            f("hero section", "has", "updated copy", "The hero section has updated copy."),
            f("user", "likes", "brief cards", "The user likes brief cards."),
            f("assistant", "plans_to", "look at the dossier page", "The assistant plans to look at the dossier page."),
            f("dossier page", "is", "next", "The dossier page is the next item to look at."),
            f("agent", "did_activity", "opened PR #146", "The agent opened PR #146."),
            f("test fixture", "contains", "index recreation", "The test fixture contains the index recreation."),
        ];
        let kept = filter_assistant_facts_with_cap(old_style.clone(), 6);
        let stmts: Vec<&str> = kept.iter().map(|x| x.statement.as_str()).collect();
        assert_eq!(
            stmts,
            vec![
                "The full test suite result was 212 passed, 0 failed.",
                "The root cause of the flaky recall test was a stale HNSW index after the schema reset.",
                "PR #146 was opened to fix issue #144.",
                "CI is green for PR #146.",
                "PR #146 was merged as a1b2c3d.",
                "v0.4.12 was deployed to host3.",
            ]
        );
        // Custom cap respected
        assert_eq!(filter_assistant_facts_with_cap(old_style.clone(), 3).len(), 3);
        assert_eq!(filter_assistant_facts_with_cap(old_style, 0).len(), 0);
        // Bare file path without state change or hard ident is dropped
        let bare_file = vec![f("compare.html", "mentions", "foo", "compare.html contains layout markup.")];
        assert!(filter_assistant_facts_with_cap(bare_file, 6).is_empty());
        // Hex SHA requiring both digit and hex letter
        assert!(has_hard_identifier("Merged as a1b2c3d."));
        assert!(!has_hard_identifier("Merged as deadbeef."));
        assert!(!has_hard_identifier("Merged as 1234567."));
    }

    #[test]
    fn parse_and_filter_normalize_predicates_like_python() {
        let payload = json!({
            "facts": [
                {"subject": "  AcmeApp  ", "predicate": "  Deployed Version ", "object": " v0.2.6 ", "statement": "  AcmeApp deployed v0.2.6.  "},
                {"subject": "agent", "predicate": "Did Activity", "object": "ran tests", "statement": "The agent ran the test suite."},
                {"subject": "payments-sync", "predicate": "Is Blocked By", "object": "ticket #42", "statement": "payments-sync is blocked by ticket #42."},
                {"subject": "ignored", "predicate": "Uses", "object": null, "statement": "   "}
            ]
        });
        let parsed = parse_extracted_facts(&payload).unwrap();
        assert_eq!(parsed.len(), 3, "empty statement must be skipped");
        assert_eq!(parsed[0].subject, "AcmeApp");
        assert_eq!(parsed[0].predicate, "deployed_version");
        assert_eq!(parsed[0].object, "v0.2.6");
        assert_eq!(parsed[0].statement, "AcmeApp deployed v0.2.6.");
        assert_eq!(parsed[1].predicate, "did_activity");
        assert_eq!(parsed[2].predicate, "is_blocked_by");

        // Also verify filter_assistant_facts normalizes raw un-normalized inputs directly
        let raw_asst = vec![
            f("agent", "Did Activity", "ran tests", "The agent ran tests on PR #99."),
            f("flaky test", "Root Cause", "stale lock", "Root cause was a stale lock."),
        ];
        let kept = filter_assistant_facts_with_cap(raw_asst, 6);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].predicate, "root_cause");
    }

    #[test]
    fn wake_doorbell_and_assistant_chatter_classifiers() {
        assert!(is_wake_doorbell_noise(
            "New Memnos message (#2637) for @worker in proj:acme-app — poll and process via memnos MCP."
        ));
        assert!(is_wake_doorbell_noise(
            "User asked to poll and process via memnos MCP."
        ));
        assert!(is_wake_doorbell_noise(
            "Context included <memnos:recall namespace=\"proj:acme-app\">."
        ));
        assert!(!is_wake_doorbell_noise(
            "AcmeApp deployed v0.2.6 to staging after PR #42 merged."
        ));
        assert!(!is_wake_doorbell_noise(
            "Bug #212: new memnos message not delivered"
        ));

        // Assistant dropped predicate is chatter even with an identifier
        assert!(is_assistant_chatter_fact(
            "agent",
            "did_activity",
            "The agent opened PR #146."
        ));
        // Assistant narration without high-value predicate or signal is chatter
        assert!(is_assistant_chatter_fact(
            "assistant",
            "plans_to",
            "The assistant plans to look at the dossier page."
        ));
        // High-signal assistant facts must NOT be classified as chatter
        assert!(!is_assistant_chatter_fact(
            "AcmeApp",
            "deployed_version",
            "AcmeApp deployed v0.2.6 to host3."
        ));
        assert!(!is_assistant_chatter_fact(
            "payments-sync",
            "status",
            "PR #42 merged as a1b2c3d."
        ));
    }
}
