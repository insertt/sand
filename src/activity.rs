//! What the agents in sandboxes did, day by day: the requests they made, the
//! tokens those took and what they would cost at API prices.
//!
//! It is read from the conversation history sand keeps on the host for every
//! sandbox (`<data>/sandboxes/<name>/history`), so it covers every session,
//! terminal or native, and every sandbox, removed or not, whose history was
//! kept. Claude Code writes each API response to its transcript (one line per
//! content block, each carrying the response's usage), so a response counts
//! once, by its message and request ids, and a resumed session that copies
//! earlier lines into a new file does not count them again.
//!
//! Codex's rollouts are read too ([`codex`]).
//!
//! The history is writable from inside the sandbox: only regular files are
//! read (no links out of it), and a line too long to be a transcript's is
//! skipped unread.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

mod codex;

/// Where the agents' transcripts are, in a sandbox's history directory
/// (`.claude/projects` and `.codex/sessions`, as `session` names their host
/// directories).
pub(crate) const CLAUDE_PROJECTS: &str = ".claude_projects";
pub(crate) const CODEX_SESSIONS: &str = ".codex_sessions";
/// Whose transcript a file is.
#[derive(Clone, Copy, PartialEq)]
enum Agent {
    Claude,
    Codex,
}

/// A transcript, as far as it has been read.
#[derive(Default)]
struct Source {
    /// Whole lines only.
    at: u64,
    /// For a Codex rollout, what its lines so far said.
    rollout: codex::Rollout,
}

/// A transcript line longer than this is not one: it is skipped.
pub(crate) const MAX_LINE: usize = 16 << 20;
/// How deep transcripts are looked for under a projects directory
/// (`<project>/<session>/subagents/<agent>.jsonl` is 3).
const MAX_DEPTH: usize = 4;

/// One day's activity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Day {
    /// At API prices, in USD.
    pub cost: f64,
    pub requests: u64,
    pub tokens: u64,
}

impl Day {
    fn add(&mut self, other: &Day, sign: f64) {
        self.cost = (self.cost + sign * other.cost).max(0.0);
        let apply = |n: u64, d: u64| if sign > 0.0 { n + d } else { n.saturating_sub(d) };
        self.requests = apply(self.requests, other.requests);
        self.tokens = apply(self.tokens, other.tokens);
    }
}

/// The activity of the last days, as sandd sends it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    /// Today, in days since 1970-01-01 in the host's time zone.
    pub today: i32,
    /// The days with any activity, oldest first.
    pub days: Vec<(i32, Day)>,
    /// What of the last 30 days went through Vertex AI.
    #[serde(default)]
    pub vertex: Day,
}

impl Activity {
    pub fn day(&self, day: i32) -> Day {
        self.days.binary_search_by_key(&day, |(d, _)| *d).map(|i| self.days[i].1).unwrap_or_default()
    }

    /// The total of the days `from..=to`.
    pub fn total(&self, from: i32, to: i32) -> Day {
        let mut total = Day::default();
        for (_, day) in self.days.iter().filter(|(d, _)| (from..=to).contains(d)) {
            total.add(day, 1.0);
        }
        total
    }

    /// The day that cost the most (or, without costs, had the most requests).
    pub fn busiest(&self) -> Option<(i32, Day)> {
        self.days
            .iter()
            .copied()
            .filter(|(_, d)| d.requests > 0)
            .max_by(|(_, a), (_, b)| a.cost.total_cmp(&b.cost).then(a.requests.cmp(&b.requests)))
    }

    /// The days with activity, and the longest run of them in a row.
    pub fn streaks(&self) -> (usize, usize) {
        let active: Vec<i32> = self.days.iter().filter(|(_, d)| d.requests > 0).map(|(d, _)| *d).collect();
        let (mut longest, mut run) = (0, 0);
        for (i, day) in active.iter().enumerate() {
            run = if i > 0 && active[i - 1] + 1 == *day { run + 1 } else { 1 };
            longest = longest.max(run);
        }
        (active.len(), longest)
    }
}

/// A response's contribution, kept so that a later copy replaces it.
#[derive(Clone, Copy)]
struct Counted {
    day: i32,
    usage: Day,
    /// Vertex AI answered it.
    vertex: bool,
}

/// What has been read so far: sandd keeps it while it runs, and reads only
/// what the transcripts gained since.
#[derive(Default)]
pub struct Ledger {
    /// Each transcript, and how far it has been read.
    read: HashMap<PathBuf, Source>,
    /// Each response, by its ids.
    counted: HashMap<u64, Counted>,
    days: BTreeMap<i32, Day>,
    /// The part of `days` that went through Vertex AI.
    vertex: BTreeMap<i32, Day>,
}

impl Ledger {
    /// Reads what the transcripts of every sandbox under `sandboxes` gained.
    pub fn scan(&mut self, sandboxes: &Path) {
        let Ok(entries) = fs::read_dir(sandboxes) else { return };
        for entry in entries.flatten() {
            let history = entry.path().join("history");
            for (dir, agent) in [(CLAUDE_PROJECTS, Agent::Claude), (CODEX_SESSIONS, Agent::Codex)] {
                let mut files = Vec::new();
                transcripts(&history.join(dir), MAX_DEPTH, &mut files);
                // In order, so that what a Codex rollout copies counts where it began.
                files.sort();
                for file in files {
                    self.read_file(&file, agent);
                }
            }
        }
    }

    /// The activity of `today` and the `days - 1` days before it.
    pub fn activity(&self, today: i32, days: i32) -> Activity {
        let days = self
            .days
            .range(today - days + 1..=today)
            .filter(|(_, d)| d.requests > 0)
            .map(|(d, day)| (*d, *day))
            .collect();
        let mut vertex = Day::default();
        for (_, day) in self.vertex.range(today - 29..=today) {
            vertex.add(day, 1.0);
        }
        Activity { today, days, vertex }
    }

    fn read_file(&mut self, path: &Path, agent: Agent) {
        let Ok(meta) = fs::symlink_metadata(path) else { return };
        if !meta.file_type().is_file() {
            return;
        }
        let mut source = self.read.remove(path).unwrap_or_default();
        // Shorter than what was read: written anew, read again (its responses replace theirs).
        if meta.len() < source.at {
            source = Source::default();
        }
        let from = source.at;
        if meta.len() == from {
            self.read.insert(path.to_path_buf(), source);
            return;
        }
        let Ok(mut file) = fs::File::open(path) else {
            self.read.insert(path.to_path_buf(), source);
            return;
        };
        if file.seek(SeekFrom::Start(from)).is_err() {
            self.read.insert(path.to_path_buf(), source);
            return;
        }
        let mut reader = BufReader::with_capacity(1 << 16, file.take(meta.len() - from));
        let mut at = from;
        let mut line = Vec::new();
        // A line without its newline is being written: it is read next time.
        while let Ok(Some((taken, true))) = read_line(&mut reader, &mut line) {
            at += taken as u64;
            match agent {
                Agent::Claude => {
                    if let Some((key, counted)) = parse(&line) {
                        self.count(key, counted);
                    }
                }
                Agent::Codex => {
                    for change in codex::parse(&line, &mut source.rollout) {
                        match change {
                            codex::Change::Count(key, counted) => self.count(key, counted),
                            codex::Change::Uncount(key) => self.uncount(key),
                        }
                    }
                }
            }
        }
        source.at = at;
        self.read.insert(path.to_path_buf(), source);
    }

    fn uncount(&mut self, key: u64) {
        if let Some(before) = self.counted.remove(&key) {
            self.add(&before, -1.0);
        }
    }

    fn add(&mut self, counted: &Counted, sign: f64) {
        self.days.entry(counted.day).or_default().add(&counted.usage, sign);
        if counted.vertex {
            self.vertex.entry(counted.day).or_default().add(&counted.usage, sign);
        }
    }

    fn count(&mut self, key: u64, counted: Counted) {
        if let Some(before) = self.counted.insert(key, counted) {
            self.add(&before, -1.0);
        }
        self.add(&counted, 1.0);
    }
}

/// The `.jsonl` files under `dir`, real directories only.
pub(crate) fn transcripts(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() && depth > 0 {
            transcripts(&path, depth - 1, out);
        } else if kind.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
            out.push(path);
        }
    }
}

/// Reads one line into `line` (without its newline): the bytes it took, and
/// whether it ended with one. A line beyond `MAX_LINE` is consumed but left
/// empty.
pub(crate) fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<Option<(usize, bool)>> {
    line.clear();
    let mut taken = 0;
    let mut too_long = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(if taken == 0 { None } else { Some((taken, false)) });
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(at) => (at + 1, true),
            None => (buf.len(), false),
        };
        if !too_long {
            if line.len() + take > MAX_LINE {
                too_long = true;
                line.clear();
            } else {
                line.extend_from_slice(&buf[..take - usize::from(done)]);
            }
        }
        reader.consume(take);
        taken += take;
        if done {
            return Ok(Some((taken, true)));
        }
    }
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    uuid: Option<String>,
    /// Older Claude Code wrote the cost itself.
    #[serde(rename = "costUSD")]
    cost_usd: Option<f64>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation: Option<CacheCreation>,
    #[serde(default)]
    pub speed: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct CacheCreation {
    #[serde(default)]
    pub ephemeral_5m_input_tokens: u64,
    #[serde(default)]
    pub ephemeral_1h_input_tokens: u64,
}

/// A transcript line's response: who it is, and what it counts for.
fn parse(line: &[u8]) -> Option<(u64, Counted)> {
    let text = std::str::from_utf8(line).ok()?;
    if !text.contains("\"usage\"") || !text.contains("assistant") {
        return None;
    }
    let entry: Entry = serde_json::from_str(text).ok()?;
    if entry.kind.as_deref() != Some("assistant") {
        return None;
    }
    let message = entry.message?;
    let usage = message.usage?;
    let model = message.model.unwrap_or_default();
    if model == "<synthetic>" {
        return None;
    }
    let day = local_day(parse_timestamp(entry.timestamp.as_deref()?)?);
    let key = match (&message.id, &entry.request_id) {
        (None, None) => hash(&[entry.uuid.as_deref().unwrap_or(text)]),
        (id, request) => hash(&[id.as_deref().unwrap_or(""), request.as_deref().unwrap_or("")]),
    };
    let tokens =
        usage.input_tokens + usage.output_tokens + usage.cache_creation_input_tokens + usage.cache_read_input_tokens;
    let cost = entry.cost_usd.unwrap_or_else(|| cost(&model, &usage).unwrap_or(0.0));
    // Vertex AI's message ids say so.
    let vertex = message.id.as_deref().is_some_and(|id| id.starts_with("msg_vrtx_"));
    Some((key, Counted { day, usage: Day { cost, requests: 1, tokens }, vertex }))
}

fn hash(parts: &[&str]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

/// A model's API prices, in USD per million tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Price {
    input: f64,
    output: f64,
    cache_read: f64,
}

const fn price(input: f64, output: f64, cache_read: f64) -> Price {
    Price { input, output, cache_read }
}

/// Anthropic's API prices by model family, the more specific first. Cache
/// writes cost 1.25× the input for 5 minutes and 2× for an hour; fast mode
/// costs twice as much.
const PRICES: &[(&str, Price)] = &[
    ("fable-5-2", price(8.0, 40.0, 0.20)),
    ("mythos-5-2", price(8.0, 40.0, 0.20)),
    ("fable-5-1", price(10.0, 50.0, 0.25)),
    ("mythos-5-1", price(10.0, 50.0, 0.25)),
    ("fable-5", price(10.0, 50.0, 1.0)),
    ("mythos-5", price(10.0, 50.0, 1.0)),
    ("opus-5-5", price(4.0, 20.0, 0.20)),
    ("opus-5", price(5.0, 25.0, 0.50)),
    ("opus-4-8", price(5.0, 25.0, 0.50)),
    ("opus-4-7", price(5.0, 25.0, 0.50)),
    ("opus-4-6", price(5.0, 25.0, 0.50)),
    ("opus-4-5", price(5.0, 25.0, 0.50)),
    ("opus-4-1", price(15.0, 75.0, 1.50)),
    ("opus-4", price(15.0, 75.0, 1.50)),
    ("3-opus", price(15.0, 75.0, 1.50)),
    ("sonnet-5-5", price(2.0, 10.0, 0.10)),
    ("sonnet-5", price(2.0, 10.0, 0.20)),
    ("sonnet-4-6", price(3.0, 15.0, 0.30)),
    ("sonnet-4-5", price(3.0, 15.0, 0.30)),
    ("sonnet-4", price(3.0, 15.0, 0.30)),
    ("3-7-sonnet", price(3.0, 15.0, 0.30)),
    ("3-5-sonnet", price(3.0, 15.0, 0.30)),
    ("haiku-5-5", price(0.10, 0.50, 0.01)),
    ("haiku-4-5", price(1.0, 5.0, 0.10)),
    ("3-5-haiku", price(0.80, 4.0, 0.08)),
    ("3-haiku", price(0.25, 1.25, 0.03)),
];

/// The prices of `model` (`claude-opus-5-5`, `claude-sonnet-4-5-20250929`,
/// `us.anthropic.claude-…`, `claude-…@20250929`, `claude-…[1m]`).
fn price_of(model: &str) -> Option<Price> {
    let model = model.to_ascii_lowercase();
    PRICES.iter().find_map(|(family, price)| {
        let at = model.find(family)?;
        // `opus-4` is not `opus-4-5`: what follows is the end, a date or a tag.
        let rest = &model[at + family.len()..];
        let boundary = rest.is_empty()
            || rest.starts_with(['@', '[', ':'])
            || rest.strip_prefix('-').is_some_and(|r| r.len() >= 8 && r.bytes().take(8).all(|b| b.is_ascii_digit()))
            || rest.strip_prefix('-').is_some_and(|r| r.starts_with('v'));
        boundary.then_some(*price)
    })
}

/// What a response cost at API prices; `None` for a model sand has no price for.
pub fn cost(model: &str, usage: &Usage) -> Option<f64> {
    let mut price = price_of(model)?;
    let prompt = usage.input_tokens + usage.cache_creation_input_tokens + usage.cache_read_input_tokens;
    // Claude Haiku 5.5 costs five times as much beyond a 100K-token prompt.
    if model.contains("haiku-5-5") && prompt > 100_000 {
        price = Price { input: price.input * 5.0, output: price.output * 5.0, cache_read: price.cache_read * 5.0 };
    }
    let (write_5m, write_1h) = match &usage.cache_creation {
        Some(c) if c.ephemeral_5m_input_tokens + c.ephemeral_1h_input_tokens > 0 => {
            (c.ephemeral_5m_input_tokens, c.ephemeral_1h_input_tokens)
        }
        _ => (usage.cache_creation_input_tokens, 0),
    };
    let millions = |n: u64| n as f64 / 1e6;
    let usd = millions(usage.input_tokens) * price.input
        + millions(usage.output_tokens) * price.output
        + millions(write_5m) * price.input * 1.25
        + millions(write_1h) * price.input * 2.0
        + millions(usage.cache_read_input_tokens) * price.cache_read;
    Some(if usage.speed.as_deref() == Some("fast") { usd * 2.0 } else { usd })
}

// --- dates ---------------------------------------------------------------------

/// `2026-12-18T09:01:33.752Z` (or with an offset) as unix seconds.
pub(crate) fn parse_timestamp(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let s = text.get(from..from + len)?;
        s.bytes().all(|c| c.is_ascii_digit()).then(|| s.parse().ok())?
    };
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b' ') {
        return None;
    }
    let (year, month, day) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (hour, minute, second) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    let mut rest = &text[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        rest = frac.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest.as_bytes() {
        [] | [b'Z'] => 0,
        [sign @ (b'+' | b'-'), ..] if rest.len() >= 6 => {
            let (h, m): (i64, i64) = (rest.get(1..3)?.parse().ok()?, rest.get(4..6)?.parse().ok()?);
            (h * 3600 + m * 60) * if *sign == b'-' { -1 } else { 1 }
        }
        _ => return None,
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(days_from_civil(year, month, day) as i64 * 86400 + hour * 3600 + minute * 60 + second - offset)
}

/// Days since 1970-01-01 of a date (Howard Hinnant's algorithm).
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i32 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146097 + doe - 719468) as i32
}

/// The date of a day since 1970-01-01: (year, month 1–12, day 1–31).
pub fn civil_from_days(days: i32) -> (i64, u32, u32) {
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// The weekday of a day since 1970-01-01, Monday 0 to Sunday 6.
pub fn weekday(days: i32) -> u32 {
    // 1970-01-01 was a Thursday.
    (days + 3).rem_euclid(7) as u32
}

/// The day, in the host's time zone, of unix time `at`.
pub fn local_day(at: i64) -> i32 {
    (at + local_offset(at)).div_euclid(86400) as i32
}

/// Today, in the host's time zone.
pub fn today() -> i32 {
    local_day(crate::state::now() as i64)
}

/// How far the host's time zone is ahead of UTC at unix time `at`, in seconds.
#[cfg(unix)]
fn local_offset(at: i64) -> i64 {
    let time = at as _;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `localtime_r` writes only to `tm`, which lives for the call.
    if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff as i64
}

/// Windows: the days are UTC's.
#[cfg(not(unix))]
fn local_offset(_at: i64) -> i64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: &str, req: &str, ts: &str, output: u64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","requestId":"{req}","message":{{"id":"{id}","model":"claude-opus-5-5","usage":{{"input_tokens":10,"output_tokens":{output},"cache_creation_input_tokens":1000000,"cache_read_input_tokens":0,"cache_creation":{{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":1000000}}}}}}}}"#
        )
    }

    #[test]
    fn dates_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(days_from_civil(2026, 12, 18)), (2026, 12, 18));
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
        assert_eq!(weekday(days_from_civil(2026, 12, 9)), 2, "a Wednesday");
        assert_eq!(parse_timestamp("1970-01-02T00:00:01.5Z"), Some(86401));
        assert_eq!(parse_timestamp("1970-01-02T01:00:00+01:00"), Some(86400));
        assert_eq!(parse_timestamp("nope"), None);
    }

    #[test]
    fn models_find_their_prices() {
        assert_eq!(price_of("claude-opus-5-5"), Some(price(4.0, 20.0, 0.20)));
        assert_eq!(price_of("claude-opus-5"), Some(price(5.0, 25.0, 0.50)));
        assert_eq!(price_of("claude-opus-4-1-20250805"), Some(price(15.0, 75.0, 1.50)));
        assert_eq!(price_of("claude-opus-4-5-20251101"), Some(price(5.0, 25.0, 0.50)));
        assert_eq!(price_of("us.anthropic.claude-sonnet-4-5-20250929-v1:0"), Some(price(3.0, 15.0, 0.30)));
        assert_eq!(price_of("claude-sonnet-4-5@20250929"), Some(price(3.0, 15.0, 0.30)));
        assert_eq!(price_of("claude-sonnet-5-5[1m]"), Some(price(2.0, 10.0, 0.10)));
        assert_eq!(price_of("claude-3-5-haiku-20241022"), Some(price(0.80, 4.0, 0.08)));
        assert_eq!(price_of("gpt-5"), None);
    }

    #[test]
    fn a_response_costs_its_tokens_at_their_prices() {
        let usage = Usage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_creation_input_tokens: 2_000_000,
            cache_read_input_tokens: 1_000_000,
            cache_creation: Some(CacheCreation {
                ephemeral_5m_input_tokens: 1_000_000,
                ephemeral_1h_input_tokens: 1_000_000,
            }),
            speed: None,
        };
        let usd = cost("claude-opus-5-5", &usage).unwrap();
        assert!((usd - (4.0 + 20.0 + 5.0 + 8.0 + 0.2)).abs() < 1e-9, "{usd}");
        let fast = cost("claude-opus-5-5", &Usage { speed: Some("fast".into()), ..usage }).unwrap();
        assert!((fast - 2.0 * usd).abs() < 1e-9);
    }

    #[test]
    fn a_response_counts_once_across_its_lines_and_files() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("box").join("history").join(CLAUDE_PROJECTS).join("-p");
        fs::create_dir_all(projects.join("s1/subagents")).unwrap();
        let ts = "2026-12-09T12:00:00Z";
        // Two blocks of one response (the last carries its final usage), and another response.
        let first = format!("{}\n{}\n{}\n", line("m1", "r1", ts, 5), line("m1", "r1", ts, 10), line("m2", "r2", ts, 0));
        fs::write(projects.join("s1.jsonl"), &first).unwrap();
        // A resumed session repeats m1; a subagent adds m3; garbage and other entries are skipped.
        let resumed = format!("{}\nnot json\n{{\"type\":\"user\"}}\n", line("m1", "r1", ts, 10));
        fs::write(projects.join("s2.jsonl"), resumed).unwrap();
        fs::write(projects.join("s1/subagents/a.jsonl"), format!("{}\n", line("m3", "r3", ts, 0))).unwrap();

        let mut ledger = Ledger::default();
        ledger.scan(dir.path());
        let day = local_day(parse_timestamp(ts).unwrap());
        let activity = ledger.activity(day, 365);
        let got = activity.day(day);
        assert_eq!(got.requests, 3);
        assert_eq!(got.tokens, 3 * 1_000_010 + 10);
        // Each: 1M one-hour cache writes on Opus 5.5 ($8), and a little.
        assert!((got.cost - 24.0).abs() < 0.01, "{}", got.cost);

        // A line still being written waits; once whole, it counts; nothing is read twice.
        let partial = line("m4", "r4", ts, 0);
        let mut f = fs::OpenOptions::new().append(true).open(projects.join("s1.jsonl")).unwrap();
        std::io::Write::write_all(&mut f, &partial.as_bytes()[..40]).unwrap();
        ledger.scan(dir.path());
        assert_eq!(ledger.activity(day, 365).day(day).requests, 3);
        std::io::Write::write_all(&mut f, &partial.as_bytes()[40..]).unwrap();
        std::io::Write::write_all(&mut f, b"\n").unwrap();
        ledger.scan(dir.path());
        assert_eq!(ledger.activity(day, 365).day(day).requests, 4);
        assert_eq!(ledger.activity(day + 400, 365).days, vec![], "out of range");
    }

    #[test]
    fn what_vertex_answered_is_known_by_its_ids() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("box").join("history").join(CLAUDE_PROJECTS).join("-p");
        fs::create_dir_all(&projects).unwrap();
        let ts = "2026-12-09T12:00:00Z";
        let lines = [("msg_vrtx_1", 5), ("msg_vrtx_1", 10), ("msg_01", 0)].map(|(id, out)| line(id, "r", ts, out));
        fs::write(projects.join("s.jsonl"), lines.join("\n") + "\n").unwrap();
        let mut ledger = Ledger::default();
        ledger.scan(dir.path());
        let day = local_day(parse_timestamp(ts).unwrap());
        let activity = ledger.activity(day + 29, 365);
        assert_eq!((activity.day(day).requests, activity.vertex.requests), (2, 1));
        assert!(activity.vertex.cost > 0.0);
        assert_eq!(ledger.activity(day + 30, 365).vertex.requests, 0, "the last 30 days only");
    }

    #[test]
    fn codex_rollouts_count_with_claudes_and_forks_count_once() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("box").join("history").join(CODEX_SESSIONS).join("2026/12/09");
        fs::create_dir_all(&sessions).unwrap();
        let ts = "2026-12-09T12:00:00Z";
        let record = |id: &str| {
            format!(
                r#"{{"timestamp":"{ts}","type":"token_usage_record","payload":{{"response_id":"{id}","model":"gpt-6-sol","usage":{{"input_tokens":100000,"cached_input_tokens":0,"output_tokens":100000,"reasoning_output_tokens":0,"total_tokens":200000}}}}}}"#
            )
        };
        let rollout = format!(
            "{}\n{}\n{}\n",
            r#"{"timestamp":"2026-12-09T11:59:00Z","type":"session_meta","payload":{"id":"t"}}"#,
            record("resp_1"),
            record("resp_2")
        );
        fs::write(sessions.join("rollout-a.jsonl"), &rollout).unwrap();
        // A fork copies the history, then goes on.
        fs::write(sessions.join("rollout-b.jsonl"), format!("{rollout}{}\n", record("resp_3"))).unwrap();

        let mut ledger = Ledger::default();
        ledger.scan(dir.path());
        let day = local_day(parse_timestamp(ts).unwrap());
        let got = ledger.activity(day, 365).day(day);
        assert_eq!((got.requests, got.tokens), (3, 600_000));
        // Each: 0.1M input at $2 and 0.1M output at $10.
        assert!((got.cost - 3.0 * 1.2).abs() < 1e-9, "{}", got.cost);
    }

    #[cfg(unix)]
    #[test]
    fn links_out_of_the_history_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.jsonl");
        fs::write(&outside, format!("{}\n", line("m1", "r1", "2026-12-09T12:00:00Z", 0))).unwrap();
        let projects = dir.path().join("sb").join("box").join("history").join(CLAUDE_PROJECTS);
        fs::create_dir_all(&projects).unwrap();
        std::os::unix::fs::symlink(&outside, projects.join("x.jsonl")).unwrap();
        std::os::unix::fs::symlink(dir.path(), projects.join("up")).unwrap();
        let mut ledger = Ledger::default();
        ledger.scan(&dir.path().join("sb"));
        assert!(ledger.days.is_empty());
    }

    #[test]
    fn streaks_and_the_busiest_day() {
        let day = |cost: f64, requests: u64| Day { cost, requests, tokens: 0 };
        let days = vec![(1, day(1.0, 1)), (2, day(3.0, 2)), (3, day(1.0, 9)), (7, day(0.5, 1))];
        let a = Activity { today: 10, days, ..Default::default() };
        assert_eq!(a.streaks(), (4, 3));
        assert_eq!(a.busiest().map(|(d, _)| d), Some(2));
        assert_eq!(a.total(2, 7).requests, 12);
        assert_eq!(a.day(5), Day::default());
    }
}
