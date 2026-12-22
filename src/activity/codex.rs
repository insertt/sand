//! Codex's rollouts (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`).
//!
//! Codex writes a `token_usage_record` for each completed response, with its
//! id, its model and its usage: a response counts once by its id, also when a
//! fork copies it into another rollout. Rollouts of older Codex have none:
//! there a response is a `token_count` event whose running total grew (the
//! event is sent again for other reasons, a rate limit's update, with the same
//! total), priced as the model of the last `turn_context`, and counted once by
//! that total. A rollout with records leaves its `token_count`s aside; the one
//! counted just before its first record was that record's response.
//!
//! Prices are OpenAI's standard ones; a rollout does not say which service
//! tier (flex, priority) a response was served at.

use serde::Deserialize;

use super::{Counted, Day, hash, local_day, parse_timestamp};

/// How long before a rollout's first record a `token_count` may be of the
/// same response, and so taken back.
const SAME_RESPONSE: i64 = 60;
/// Beyond this many input tokens (cached included) a request is billed at
/// the long-context rates.
const LONG_CONTEXT: u64 = 272_000;

/// What a rollout has said so far that later lines depend on.
#[derive(Default)]
pub(super) struct Rollout {
    /// The model of its last `turn_context`.
    model: Option<String>,
    /// The running total of its last `token_count`.
    total: u64,
    /// It has `token_usage_record`s.
    records: bool,
    /// The last `token_count` counted, and when, until a record comes.
    pending: Option<(u64, i64)>,
}

/// What one line changes.
pub(super) enum Change {
    Count(u64, Counted),
    /// A response counted twice: its first count is taken back.
    Uncount(u64),
}

#[derive(Deserialize)]
struct Line {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub cached_input_tokens: i64,
    #[serde(default)]
    pub cache_write_input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(default)]
    pub reasoning_output_tokens: i64,
    #[serde(default)]
    pub total_tokens: i64,
}

impl Usage {
    fn key(&self) -> [i64; 6] {
        [
            self.input_tokens,
            self.cached_input_tokens,
            self.cache_write_input_tokens,
            self.output_tokens,
            self.reasoning_output_tokens,
            self.total_tokens,
        ]
    }
}

#[derive(Deserialize)]
struct Record {
    response_id: String,
    model: Option<String>,
    usage: Usage,
}

#[derive(Deserialize)]
struct TokenCount {
    info: Option<Info>,
}

#[derive(Deserialize)]
struct Info {
    total_token_usage: Usage,
    last_token_usage: Usage,
}

/// What `line` of a rollout changes, given what the rollout said before.
pub(super) fn parse(line: &[u8], rollout: &mut Rollout) -> Vec<Change> {
    let Ok(text) = std::str::from_utf8(line) else { return vec![] };
    // Most lines are messages and tool calls: only these three matter.
    if !(text.contains("token_usage_record") || text.contains("token_count") || text.contains("turn_context")) {
        return vec![];
    }
    let Ok(line) = serde_json::from_str::<Line>(text) else { return vec![] };
    let Some(payload) = line.payload else { return vec![] };
    let at = line.timestamp.as_deref().and_then(parse_timestamp);
    match line.kind.as_deref() {
        Some("turn_context") => {
            if let Some(model) = payload["model"].as_str() {
                rollout.model = Some(model.to_string());
            }
            vec![]
        }
        Some("token_usage_record") => {
            let (Ok(record), Some(at)) = (serde_json::from_value::<Record>(payload), at) else { return vec![] };
            let mut changes = Vec::new();
            if !rollout.records {
                rollout.records = true;
                if let Some((key, counted_at)) = rollout.pending.take()
                    && (at - counted_at).abs() <= SAME_RESPONSE
                {
                    changes.push(Change::Uncount(key));
                }
            }
            let model = record.model.or_else(|| rollout.model.clone()).unwrap_or_default();
            let key = hash(&["codex", &record.response_id]);
            changes.push(Change::Count(key, counted(at, &model, &record.usage)));
            changes
        }
        Some("event_msg") if payload["type"] == "token_count" && !rollout.records => {
            let (Ok(TokenCount { info: Some(info) }), Some(at)) = (serde_json::from_value(payload), at) else {
                return vec![];
            };
            let total = info.total_token_usage.total_tokens.max(0) as u64;
            let grew = total > rollout.total;
            // A smaller total starts again (a new thread's): later ones grow from it.
            rollout.total = total;
            if !grew || info.last_token_usage.total_tokens <= 0 {
                return vec![];
            }
            let key = hash(&["codex-total", &format!("{:?}", info.total_token_usage.key())]);
            rollout.pending = Some((key, at));
            let model = rollout.model.clone().unwrap_or_default();
            vec![Change::Count(key, counted(at, &model, &info.last_token_usage))]
        }
        _ => vec![],
    }
}

fn counted(at: i64, model: &str, usage: &Usage) -> Counted {
    let tokens = usage.total_tokens.max(0) as u64;
    let cost = cost(model, usage).unwrap_or(0.0);
    Counted { day: local_day(at), usage: Day { cost, requests: 1, tokens }, vertex: false }
}

/// A model's standard rates in USD per million tokens, and those of its
/// long context (beyond `LONG_CONTEXT` input tokens), when it has them.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Price {
    input: f64,
    output: f64,
    cached: f64,
    /// A cache write; `None` bills it as input.
    write: Option<f64>,
    long: Option<(f64, f64, f64, Option<f64>)>,
}

const fn short(input: f64, output: f64, cached: f64) -> Price {
    Price { input, output, cached, write: None, long: None }
}

const fn tiered(short: (f64, f64, f64, f64), long: (f64, f64, f64, f64)) -> Price {
    Price {
        input: short.0,
        output: short.1,
        cached: short.2,
        write: Some(short.3),
        long: Some((long.0, long.1, long.2, Some(long.3))),
    }
}

/// OpenAI's standard prices (developers.openai.com/api/docs/pricing,
/// December 2026): input, output, cached input and the 30-minute cache write,
/// short context then long. Models no longer listed there keep the prices
/// they had (the GPT-5 Codex models cost what their GPT-5 did).
const PRICES: &[(&str, Price)] = &[
    ("gpt-6.3-astra", tiered((8.0, 40.0, 0.40, 10.0), (16.0, 60.0, 0.80, 20.0))),
    ("gpt-6.2-astra", tiered((8.0, 40.0, 0.40, 10.0), (16.0, 60.0, 0.80, 20.0))),
    ("gpt-6-astra", tiered((10.0, 50.0, 1.00, 12.5), (20.0, 75.0, 2.00, 25.0))),
    ("gpt-6.2-sol", tiered((2.0, 10.0, 0.10, 2.5), (4.0, 15.0, 0.20, 5.0))),
    ("gpt-6.1-sol", tiered((2.0, 10.0, 0.10, 2.5), (4.0, 15.0, 0.20, 5.0))),
    ("gpt-6-sol", tiered((2.0, 10.0, 0.20, 2.5), (4.0, 15.0, 0.40, 5.0))),
    ("gpt-6.1-terra", tiered((1.0, 5.0, 0.05, 1.25), (2.0, 7.5, 0.10, 2.5))),
    ("gpt-6-luna", tiered((0.10, 0.50, 0.01, 0.125), (0.20, 0.75, 0.02, 0.25))),
    ("gpt-5.6-sol", tiered((5.0, 30.0, 0.50, 6.25), (10.0, 45.0, 1.00, 12.5))),
    ("gpt-5.6-terra", tiered((2.0, 12.0, 0.20, 2.5), (4.0, 18.0, 0.40, 5.0))),
    ("gpt-5.6-luna", tiered((0.20, 1.20, 0.02, 0.25), (0.40, 1.80, 0.04, 0.5))),
    ("gpt-5.5", Price { long: Some((10.0, 45.0, 1.00, None)), ..short(5.0, 30.0, 0.50) }),
    ("gpt-5.4-mini", short(0.75, 4.50, 0.075)),
    ("gpt-5.4-nano", short(0.20, 1.25, 0.02)),
    ("gpt-5.4", Price { long: Some((5.0, 22.5, 0.50, None)), ..short(2.5, 15.0, 0.25) }),
    ("gpt-5.3-codex", short(1.75, 14.0, 0.175)),
    ("gpt-5.2-codex", short(1.75, 14.0, 0.175)),
    ("gpt-5.2", short(1.75, 14.0, 0.175)),
    ("gpt-5.1-codex-mini", short(0.25, 2.0, 0.025)),
    ("gpt-5.1-codex-max", short(1.25, 10.0, 0.125)),
    ("gpt-5.1-codex", short(1.25, 10.0, 0.125)),
    ("gpt-5.1", short(1.25, 10.0, 0.125)),
    ("gpt-5-codex-mini", short(0.25, 2.0, 0.025)),
    ("gpt-5-codex", short(1.25, 10.0, 0.125)),
    ("gpt-5-mini", short(0.25, 2.0, 0.025)),
    ("gpt-5-nano", short(0.05, 0.40, 0.005)),
    ("gpt-5", short(1.25, 10.0, 0.125)),
    ("gpt-4.1-mini", short(0.40, 1.60, 0.10)),
    ("gpt-4.1", short(2.0, 8.0, 0.50)),
    ("gpt-4o-mini", short(0.15, 0.60, 0.075)),
    ("gpt-4o", short(2.50, 10.0, 1.25)),
];

/// The prices of `model`: its own, or of the model it is a dated snapshot
/// of (`gpt-5-2025-08-07`), behind a provider's prefix (`openai/gpt-5.5`).
fn price_of(model: &str) -> Option<Price> {
    let model = model.to_ascii_lowercase();
    let model = model.rsplit('/').next().unwrap_or(&model);
    PRICES.iter().find_map(|(name, price)| {
        let rest = model.strip_prefix(name)?;
        let dated = rest.strip_prefix('-').is_some_and(|d| {
            d.len() == 10
                && d.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() })
        });
        (rest.is_empty() || dated).then_some(*price)
    })
}

/// What a response cost at OpenAI's standard prices; `None` for a model sand
/// has no price for.
pub fn cost(model: &str, usage: &Usage) -> Option<f64> {
    let price = price_of(model)?;
    let input = usage.input_tokens.max(0) as u64;
    let (rate_in, rate_out, rate_cached, rate_write) = match price.long {
        Some(long) if input > LONG_CONTEXT => long,
        _ => (price.input, price.output, price.cached, price.write),
    };
    let cached = usage.cached_input_tokens.max(0) as u64;
    let written = usage.cache_write_input_tokens.max(0) as u64;
    // Input counts the cached and written tokens too.
    let fresh = input.saturating_sub(cached + written);
    let millions = |n: u64| n as f64 / 1e6;
    Some(
        millions(fresh) * rate_in
            + millions(cached) * rate_cached
            + millions(written) * rate_write.unwrap_or(rate_in)
            + millions(usage.output_tokens.max(0) as u64) * rate_out,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: i64, cached: i64, output: i64) -> Usage {
        Usage {
            input_tokens: input,
            cached_input_tokens: cached,
            output_tokens: output,
            total_tokens: input + output,
            ..Usage::default()
        }
    }

    #[test]
    fn models_find_their_prices() {
        assert_eq!(price_of("gpt-5.5").map(|p| p.input), Some(5.0));
        assert_eq!(price_of("gpt-6-sol").map(|p| p.cached), Some(0.20));
        assert_eq!(price_of("gpt-6.1-sol").map(|p| p.cached), Some(0.10));
        assert_eq!(price_of("gpt-5-2025-08-07").map(|p| p.input), Some(1.25));
        assert_eq!(price_of("openai/gpt-5.1-codex-max").map(|p| p.input), Some(1.25));
        assert_eq!(price_of("gpt-5.4-mini").map(|p| p.input), Some(0.75), "not gpt-5.4's");
        assert_eq!(price_of("gpt-5.6"), None, "not a listed model");
        assert_eq!(price_of("gpt-5-turbo"), None);
    }

    #[test]
    fn a_response_costs_its_fresh_cached_and_written_tokens_and_its_output() {
        // 1M input of which 600K cached and 100K written, 100K output, on GPT-6.2 Sol.
        let mut u = usage(1_000_000, 600_000, 100_000);
        u.cache_write_input_tokens = 100_000;
        let usd = cost("gpt-6.2-sol", &u).unwrap();
        // Over 272K input: long rates. 0.3M×4 + 0.6M×0.2 + 0.1M×5 + 0.1M×15.
        assert!((usd - (1.2 + 0.12 + 0.5 + 1.5)).abs() < 1e-9, "{usd}");
        let small = cost("gpt-6.2-sol", &usage(100_000, 50_000, 10_000)).unwrap();
        assert!((small - (0.05 * 2.0 + 0.05 * 0.1 + 0.01 * 10.0)).abs() < 1e-9, "{small}");
        assert_eq!(cost("mystery", &u), None);
    }

    fn line(kind: &str, ts: &str, payload: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"timestamp": ts, "type": kind, "payload": payload})).unwrap()
    }

    fn token_count(ts: &str, total: &Usage, last: &Usage) -> Vec<u8> {
        let u = |u: &Usage| {
            serde_json::json!({"input_tokens": u.input_tokens, "cached_input_tokens": u.cached_input_tokens,
                "output_tokens": u.output_tokens, "reasoning_output_tokens": 0, "total_tokens": u.total_tokens})
        };
        line(
            "event_msg",
            ts,
            serde_json::json!({"type": "token_count", "info": {"total_token_usage": u(total), "last_token_usage": u(last)},
                "rate_limits": null}),
        )
    }

    fn counts(changes: &[Change]) -> Vec<(bool, f64)> {
        changes
            .iter()
            .map(|c| match c {
                Change::Count(_, c) => (true, c.usage.cost),
                Change::Uncount(_) => (false, 0.0),
            })
            .collect()
    }

    #[test]
    fn old_rollouts_count_each_growth_of_the_total_as_the_last_model() {
        let mut r = Rollout::default();
        let ts = "2026-12-09T12:00:00Z";
        assert!(parse(&line("turn_context", ts, serde_json::json!({"model": "gpt-5"})), &mut r).is_empty());
        let one = usage(1_000_000, 0, 0);
        let c = parse(&token_count(ts, &one, &one), &mut r);
        assert_eq!(counts(&c), [(true, 1.25)]);
        // Sent again with the same total (a rate limit's update): nothing new.
        assert!(parse(&token_count(ts, &one, &one), &mut r).is_empty());
        let two = usage(1_000_000, 0, 1_000_000);
        let c = parse(&token_count(ts, &usage(2_000_000, 0, 1_000_000), &two), &mut r);
        assert_eq!(counts(&c), [(true, 11.25)]);
        // Messages and garbage change nothing.
        assert!(parse(br#"{"type":"response_item","payload":{"type":"message"}}"#, &mut r).is_empty());
        assert!(parse(b"token_count but not json", &mut r).is_empty());
    }

    #[test]
    fn records_count_by_response_and_replace_the_token_count_of_their_response() {
        let mut r = Rollout::default();
        let u = usage(1_000_000, 0, 0);
        let first = parse(&token_count("2026-12-09T12:00:00Z", &u, &u), &mut r);
        let Change::Count(legacy, _) = first[0] else { panic!() };
        let record = |id: &str, ts: &str| {
            line(
                "token_usage_record",
                ts,
                serde_json::json!({"thread_id": "t", "turn_id": "1", "session_id": "s", "root_turn_id": "1",
                "response_id": id, "model": "gpt-5.5",
                "usage": {"input_tokens": 200_000, "cached_input_tokens": 0, "output_tokens": 0,
                          "reasoning_output_tokens": 0, "total_tokens": 200_000},
                "turn_token_usage": {}, "thread_token_usage": {}}),
            )
        };
        let c = parse(&record("resp_1", "2026-12-09T12:00:01Z"), &mut r);
        assert!(matches!(c[0], Change::Uncount(k) if k == legacy), "the same response, counted once");
        assert_eq!(counts(&c[1..]), [(true, 1.0)]);
        // Once records come, token counts are theirs.
        assert!(parse(&token_count("2026-12-09T12:00:02Z", &usage(2_000_000, 0, 0), &u), &mut r).is_empty());
        let again = parse(&record("resp_1", "2026-12-09T12:00:01Z"), &mut Rollout::default());
        let (Change::Count(a, _), Change::Count(b, _)) = (&c[1], &again[0]) else { panic!() };
        assert_eq!(a, b, "a forked copy has the same key");
    }
}
