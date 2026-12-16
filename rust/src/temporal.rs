//! Temporal query analysis & event-date parsing (`core/temporal.py` parity).

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc, Weekday};
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::HashSet;
use std::env;

#[derive(Debug, Clone, Default)]
pub struct TemporalIntent {
    pub temporal: bool,
    pub current: bool,
    pub order: Option<&'static str>,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub matched_pattern: Option<String>,
}

static IS_TEMPORAL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(when|what year|what month|what day|how long|how many (days|weeks|months|years)|before|after|first|last|earliest|latest|recent|recently|ago|date|since|until|current(ly)?|now|these days|nowadays|january|february|march|april|may|june|july|august|september|october|november|december|anymore|previous(ly)?|earlier|still|sequence|timeline|progression|outdated|deprecated|newest|evolve[ds]?|evolving|used to|no longer|what changed|history of|over time|back when|back in|at the time|prior to|subsequent to|when did|latest version|out of date)\b|\bchronolog").unwrap()
});

static CURRENT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(current(ly)?|now|these days|nowadays|latest|most recent|still)\b").unwrap()
});

static ORDER_FIRST_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\b(first|earliest|initial(ly)?|originally|begin)\b").unwrap());
static ORDER_LAST_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\b(last|latest|most recent|final|recently)\b").unwrap());
static YEAR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\b(19|20)\d\d\b").unwrap());
static ISO_DATE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\b(\d{4})-(\d{2})-(\d{2})\b").unwrap());
static PROPER_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\b[A-Z][a-zA-Z]{2,}\b").unwrap());

const QSTOP: &[&str] = &[
    "What", "When", "Where", "Which", "Who", "Why", "How", "Did", "Does", "Has", "Have", "Was",
    "Were", "Is", "Are", "The", "Tell", "Give", "List",
];

const MONTHS: &[(&str, u32)] = &[
    ("january", 1),
    ("february", 2),
    ("march", 3),
    ("april", 4),
    ("may", 5),
    ("june", 6),
    ("july", 7),
    ("august", 8),
    ("september", 9),
    ("october", 10),
    ("november", 11),
    ("december", 12),
];

const MONTH_NAMES: &[&str] = &[
    "January", "February", "March", "April", "May", "June", "July", "August", "September",
    "October", "November", "December",
];

static DMY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(\d{1,2})\s+(january|february|march|april|may|june|july|august|september|october|november|december),?\s+((?:19|20)\d\d)\b").unwrap()
});
static MDY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(january|february|march|april|may|june|july|august|september|october|november|december)\s+(\d{1,2}),?\s+((?:19|20)\d\d)\b").unwrap()
});
static MY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(january|february|march|april|may|june|july|august|september|october|november|december),?\s+((?:19|20)\d\d)\b").unwrap()
});
static AGO_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(a|an|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|\d{1,3})\s+(day|days|week|weeks|month|months|year|years)\s+ago\b").unwrap()
});
static LAST_WDAY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(last|this past|previous)\s+(monday|tuesday|wednesday|thursday|friday|saturday|sunday)\b").unwrap()
});

fn month_num(name: &str) -> Option<u32> {
    let low = name.to_ascii_lowercase();
    MONTHS.iter().find_map(|(n, m)| if *n == low { Some(*m) } else { None })
}

fn word_to_i64(tok: &str) -> Option<i64> {
    match tok.to_ascii_lowercase().as_str() {
        "a" | "an" | "one" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        "ten" => Some(10),
        "eleven" => Some(11),
        "twelve" => Some(12),
        s => s.parse::<i64>().ok(),
    }
}

fn shift_month(year: i32, month: u32, delta_months: i32) -> (i32, u32) {
    let total = (year * 12 + (month as i32 - 1)) + delta_months;
    let ny = total.div_euclid(12);
    let nm = (total.rem_euclid(12) + 1) as u32;
    (ny, nm)
}

pub fn parse_event_date(text: &str, fallback: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    if let Some(cap) = ISO_DATE_RE.captures(text) {
        let y: i32 = cap[1].parse().ok()?;
        let m: u32 = cap[2].parse().ok()?;
        let d: u32 = cap[3].parse().ok()?;
        if let Some(nd) = NaiveDate::from_ymd_opt(y, m, d) {
            if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
                return Some(Utc.from_utc_datetime(&ndt));
            }
        }
    }
    if let Some(cap) = DMY_RE.captures(text) {
        let d: u32 = cap[1].parse().ok()?;
        let m: u32 = month_num(&cap[2])?;
        let y: i32 = cap[3].parse().ok()?;
        if let Some(nd) = NaiveDate::from_ymd_opt(y, m, d) {
            if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
                return Some(Utc.from_utc_datetime(&ndt));
            }
        }
    }
    if let Some(cap) = MDY_RE.captures(text) {
        let m: u32 = month_num(&cap[1])?;
        let d: u32 = cap[2].parse().ok()?;
        let y: i32 = cap[3].parse().ok()?;
        if let Some(nd) = NaiveDate::from_ymd_opt(y, m, d) {
            if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
                return Some(Utc.from_utc_datetime(&ndt));
            }
        }
    }
    if let Some(cap) = MY_RE.captures(text) {
        let m: u32 = month_num(&cap[1])?;
        let y: i32 = cap[2].parse().ok()?;
        if let Some(nd) = NaiveDate::from_ymd_opt(y, m, 1) {
            if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
                return Some(Utc.from_utc_datetime(&ndt));
            }
        }
    }
    fallback
}

static YESTERDAY_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\byesterday\b").unwrap());
static TOMORROW_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\btomorrow\b").unwrap());
static LAST_WEEKEND_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\blast\s+weekend\b").unwrap());
static LAST_WEEK_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\blast\s+week\b").unwrap());
static NEXT_WEEK_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\bnext\s+week\b").unwrap());
static LAST_MONTH_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\blast\s+month\b").unwrap());
static NEXT_MONTH_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\bnext\s+month\b").unwrap());
static LAST_YEAR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\blast\s+year\b").unwrap());
static NEXT_YEAR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\bnext\s+year\b").unwrap());

/// Deterministic zero-LLM post-grounding for unresolved relative date expressions in extracted
/// statements (used on Conversation profile). Only annotates when no explicit 4-digit year is present.
pub fn ground_relative_dates(stmt: &str, observed: DateTime<Utc>) -> String {
    if YEAR_RE.is_match(stmt) || stmt.trim().is_empty() {
        return stmt.to_string();
    }
    let obs_date = observed.date_naive();
    let obs_fmt = format!("{} {} {}", obs_date.day(), MONTH_NAMES[(obs_date.month() - 1) as usize], obs_date.year());
    let mut notes: Vec<String> = Vec::new();

    if YESTERDAY_RE.is_match(stmt) {
        let d = obs_date - Duration::days(1);
        notes.push(format!("date: {} {} {} ({})", d.day(), MONTH_NAMES[(d.month() - 1) as usize], d.year(), d.format("%Y-%m-%d")));
    } else if TOMORROW_RE.is_match(stmt) {
        let d = obs_date + Duration::days(1);
        notes.push(format!("date: {} {} {} ({})", d.day(), MONTH_NAMES[(d.month() - 1) as usize], d.year(), d.format("%Y-%m-%d")));
    } else if LAST_WEEKEND_RE.is_match(stmt) {
        notes.push(format!("the weekend before {}", obs_fmt));
    } else if LAST_WEEK_RE.is_match(stmt) {
        let d = obs_date - Duration::days(7);
        notes.push(format!("the week before {} (~{})", obs_fmt, d.format("%Y-%m-%d")));
    } else if NEXT_WEEK_RE.is_match(stmt) {
        let d = obs_date + Duration::days(7);
        notes.push(format!("the week after {} (~{})", obs_fmt, d.format("%Y-%m-%d")));
    } else if LAST_MONTH_RE.is_match(stmt) {
        let (ny, nm) = shift_month(obs_date.year(), obs_date.month(), -1);
        notes.push(format!("{} {}", MONTH_NAMES[(nm - 1) as usize], ny));
    } else if NEXT_MONTH_RE.is_match(stmt) {
        let (ny, nm) = shift_month(obs_date.year(), obs_date.month(), 1);
        notes.push(format!("{} {}", MONTH_NAMES[(nm - 1) as usize], ny));
    } else if LAST_YEAR_RE.is_match(stmt) {
        notes.push(format!("{}", obs_date.year() - 1));
    } else if NEXT_YEAR_RE.is_match(stmt) {
        notes.push(format!("{}", obs_date.year() + 1));
    } else if let Some(cap) = LAST_WDAY_RE.captures(stmt) {
        let target = match cap[2].to_ascii_lowercase().as_str() {
            "monday" => Some(Weekday::Mon),
            "tuesday" => Some(Weekday::Tue),
            "wednesday" => Some(Weekday::Wed),
            "thursday" => Some(Weekday::Thu),
            "friday" => Some(Weekday::Fri),
            "saturday" => Some(Weekday::Sat),
            "sunday" => Some(Weekday::Sun),
            _ => None,
        };
        if let Some(tw) = target {
            let cur = obs_date.weekday().num_days_from_monday() as i64;
            let tgt = tw.num_days_from_monday() as i64;
            let back = if cur > tgt { cur - tgt } else { 7 - (tgt - cur) };
            let d = obs_date - Duration::days(back.max(1));
            notes.push(format!("{} {} {} ({})", d.day(), MONTH_NAMES[(d.month() - 1) as usize], d.year(), d.format("%Y-%m-%d")));
        }
    } else if let Some(cap) = AGO_RE.captures(stmt) {
        if let Some(n) = word_to_i64(&cap[1]) {
            let unit = cap[2].to_ascii_lowercase();
            if unit.starts_with("day") {
                let d = obs_date - Duration::days(n);
                notes.push(format!("{} {} {} ({})", d.day(), MONTH_NAMES[(d.month() - 1) as usize], d.year(), d.format("%Y-%m-%d")));
            } else if unit.starts_with("week") {
                let d = obs_date - Duration::days(n * 7);
                notes.push(format!("~{} {} {} ({})", d.day(), MONTH_NAMES[(d.month() - 1) as usize], d.year(), d.format("%Y-%m-%d")));
            } else if unit.starts_with("month") {
                let (ny, nm) = shift_month(obs_date.year(), obs_date.month(), -(n as i32));
                notes.push(format!("{} {}", MONTH_NAMES[(nm - 1) as usize], ny));
            } else if unit.starts_with("year") {
                notes.push(format!("{} (relative to {})", obs_date.year() - n as i32, obs_fmt));
            }
        }
    }

    if notes.is_empty() {
        stmt.to_string()
    } else {
        format!("{} [{}]", stmt.trim_end(), notes.join("; "))
    }
}

pub fn query_entities(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for m in PROPER_RE.find_iter(query) {
        let s = m.as_str();
        if QSTOP.contains(&s) || !seen.insert(s.to_ascii_lowercase()) {
            continue;
        }
        out.push(s.to_string());
    }
    out
}

pub fn analyze(query: &str, now: DateTime<Utc>) -> TemporalIntent {
    let mut t = TemporalIntent::default();
    let low = query.to_ascii_lowercase();
    let year: Option<i32> = YEAR_RE
        .find(query)
        .and_then(|m| m.as_str().parse::<i32>().ok());
    let month: Option<u32> = MONTHS.iter().find_map(|(name, num)| {
        let re = Regex::new(&format!(r"\b{}\b", name)).ok()?;
        if re.is_match(&low) {
            Some(*num)
        } else {
            None
        }
    });

    let auto_arm = env::var("MEMNOS_TEMPORAL_AUTO_ARM").unwrap_or_else(|_| "1".to_string()) != "0";
    if auto_arm {
        if let Some(m) = IS_TEMPORAL_RE.find(query) {
            t.temporal = true;
            t.matched_pattern = Some(m.as_str().to_ascii_lowercase());
        }
    }
    if year.is_some() || month.is_some() {
        t.temporal = true;
        if t.matched_pattern.is_none() {
            t.matched_pattern = Some(match (year, month) {
                (Some(y), _) => format!("year={}", y),
                (_, Some(m)) => format!("month={}", m),
                _ => String::new(),
            });
        }
    }
    if !t.temporal {
        return t;
    }
    t.current = CURRENT_RE.is_match(query);
    if ORDER_FIRST_RE.is_match(query) {
        t.order = Some("asc");
    } else if ORDER_LAST_RE.is_match(query) {
        t.order = Some("desc");
    }
    if let (Some(y), Some(m)) = (year, month) {
        if let Some(nd) = NaiveDate::from_ymd_opt(y, m, 1) {
            t.start = Some(Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0).unwrap()));
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            if let Some(end_nd) = NaiveDate::from_ymd_opt(ny, nm, 1) {
                t.end = Some(Utc.from_utc_datetime(&end_nd.and_hms_opt(0, 0, 0).unwrap()));
            }
        }
    } else if let Some(y) = year {
        if let (Some(s), Some(e)) = (
            NaiveDate::from_ymd_opt(y, 1, 1),
            NaiveDate::from_ymd_opt(y + 1, 1, 1),
        ) {
            t.start = Some(Utc.from_utc_datetime(&s.and_hms_opt(0, 0, 0).unwrap()));
            t.end = Some(Utc.from_utc_datetime(&e.and_hms_opt(0, 0, 0).unwrap()));
        }
    } else if let Some(m) = month {
        let y = if m <= now.month() {
            now.year()
        } else {
            now.year() - 1
        };
        if let Some(nd) = NaiveDate::from_ymd_opt(y, m, 1) {
            t.start = Some(Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0).unwrap()));
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            if let Some(end_nd) = NaiveDate::from_ymd_opt(ny, nm, 1) {
                t.end = Some(Utc.from_utc_datetime(&end_nd.and_hms_opt(0, 0, 0).unwrap()));
            }
        }
    }
    t
}

/// Semver parser `(major, minor, patch)` for `/corpus/check` & `/corpus/deviation` version bounds.
pub fn parse_semver(raw: &str) -> Result<(u32, u32, u32), String> {
    let s = raw.trim().trim_start_matches('v').trim_start_matches('V');
    let core = s.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err(format!("invalid semver {:?} (expected X.Y or X.Y.Z)", raw));
    }
    let maj: u32 = parts[0]
        .parse()
        .map_err(|_| format!("invalid major version in {:?}", raw))?;
    let min: u32 = parts[1]
        .parse()
        .map_err(|_| format!("invalid minor version in {:?}", raw))?;
    let pat: u32 = if parts.len() == 3 {
        parts[2]
            .parse()
            .map_err(|_| format!("invalid patch version in {:?}", raw))?
    } else {
        0
    };
    Ok((maj, min, pat))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_natural_english_event_dates() {
        let d1 = parse_event_date("Deployed on 8 May 2023 in us-east", None).unwrap();
        assert_eq!(d1.format("%Y-%m-%d").to_string(), "2023-05-08");
        let d2 = parse_event_date("Meeting scheduled for June 9, 2023", None).unwrap();
        assert_eq!(d2.format("%Y-%m-%d").to_string(), "2023-06-09");
        let d3 = parse_event_date("Planned for July 2023", None).unwrap();
        assert_eq!(d3.format("%Y-%m-%d").to_string(), "2023-07-01");
    }

    #[test]
    fn grounds_unresolved_relative_dates_without_touching_explicit_years() {
        let obs = Utc.with_ymd_and_hms(2023, 5, 25, 13, 0, 0).unwrap();
        let g1 = ground_relative_dates("Team plans to launch next month.", obs);
        assert!(g1.contains("June 2023"), "got: {}", g1);

        let g2 = ground_relative_dates("Signed up for the workshop yesterday.", obs);
        assert!(g2.contains("24 May 2023") && g2.contains("2023-05-24"), "got: {}", g2);

        let g3 = ground_relative_dates("Gave a talk last week.", obs);
        assert!(g3.contains("the week before 25 May 2023"), "got: {}", g3);

        let g4 = ground_relative_dates("Already dated 2023-05-24 yesterday.", obs);
        assert_eq!(g4, "Already dated 2023-05-24 yesterday.");
    }
}
