//! What a model response cost, from its token counts and list prices, so a thread's
//! cost can climb while the agent works. Claude Code only reports its own figure when the turn
//! ends; that figure replaces this estimate, so a price that is out of date here is only wrong
//! until then. Codex and Antigravity never report one, so theirs stays an estimate.
//!
//! Prices are first-party list prices in dollars per million tokens. No agent lists them, so
//! [`refresh`] reads them from models.dev when an agent's CLI changes, and daily. The table here
//! is for a model that isn't in that list, and for when it can't be read. A model in neither gets
//! no estimate.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::RwLock,
    time::{Duration, SystemTime},
};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Dollars per million tokens. A cache write costs 1.25 times input for five minutes and twice
/// input for an hour.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Rates {
    input: f64,
    output: f64,
    cache_read: f64,
}

/// A model's prices, and the dearer ones for a prompt over that many tokens, where it has them.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Price {
    rates: Rates,
    long: Option<(u64, Rates)>,
}

type Prices = HashMap<String, Price>;

const SOURCE: &str = "https://models.dev/api.json";

/// The makers whose models the agents run, by their names in [`SOURCE`].
const MAKERS: [&str; 3] = ["anthropic", "openai", "google"];

/// The prices last read from [`SOURCE`].
static FETCHED: RwLock<Option<Prices>> = RwLock::new(None);

fn cache_file() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| crate::store::home_dir().join(".cache"))
        .join("tj/prices.json")
}

/// Use the prices saved by an earlier run, if they aren't loaded yet. Whether they are older than
/// `max_age` (or missing), so due for a [`refresh`].
pub fn load_saved(max_age: Duration) -> bool {
    let file = cache_file();
    let mut fetched = FETCHED.write().unwrap_or_else(|e| e.into_inner());
    if fetched.is_none() {
        *fetched = std::fs::read(&file).ok().and_then(|text| serde_json::from_slice(&text).ok());
    }
    let saved = file.metadata().and_then(|m| m.modified()).ok();
    fetched.is_none() || saved.is_none_or(|at| SystemTime::now().duration_since(at).is_ok_and(|age| age >= max_age))
}

/// Read the current prices and save them for the next run. Blocking. On failure the known ones
/// stay in use.
pub fn refresh() -> anyhow::Result<()> {
    let prices = fetch()?;
    save(&cache_file(), &prices).unwrap_or_else(|err| eprintln!("tj: could not save model prices: {err:#}"));
    *FETCHED.write().unwrap_or_else(|e| e.into_inner()) = Some(prices);
    Ok(())
}

fn fetch() -> anyhow::Result<Prices> {
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--compressed", "--max-time", "30", "-H", "User-Agent: tj", SOURCE]).stdin(Stdio::null());
    crate::spawn_trace::record_cmd("pricing::fetch", &cmd);
    let out = cmd.output().context("could not run curl")?;
    anyhow::ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr).trim());
    parse_prices(&serde_json::from_slice(&out.stdout)?)
}

fn save(file: &Path, prices: &Prices) -> anyhow::Result<()> {
    std::fs::create_dir_all(file.parent().context("no cache folder")?)?;
    let temp = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec(prices)?)?;
    Ok(std::fs::rename(&temp, file)?)
}

/// The makers' models that have an input and an output price.
fn parse_prices(root: &Value) -> anyhow::Result<Prices> {
    fn rates(cost: &Value) -> Option<Rates> {
        let price = |key: &str| cost[key].as_f64().filter(|p| p.is_finite() && *p >= 0.0);
        let input = price("input")?;
        // Without a price of their own, cached tokens cost what others do.
        Some(Rates { input, output: price("output")?, cache_read: price("cache_read").unwrap_or(input) })
    }
    let mut prices = Prices::new();
    for maker in MAKERS {
        let models = root[maker]["models"].as_object().with_context(|| format!("no {maker} models in {SOURCE}"))?;
        let mut priced = false;
        for (id, model) in models {
            let cost = &model["cost"];
            let Some(base) = rates(cost) else { continue };
            let long = cost["tiers"].as_array().into_iter().flatten().find_map(|tier| {
                let size = (tier["tier"]["type"] == "context").then(|| tier["tier"]["size"].as_u64())??;
                Some((size, rates(tier)?))
            });
            prices.insert(id.clone(), Price { rates: base, long });
            priced = true;
        }
        anyhow::ensure!(priced, "no {maker} prices in {SOURCE}");
    }
    Ok(prices)
}

/// A model id as the makers write it: without the agent's additions ("[1m]", "[high]") or a
/// cloud's prefix ("us.anthropic.").
fn maker_id(model: &str) -> &str {
    let model = model.split('[').next().unwrap_or(model);
    model.find("claude-").map_or(model, |at| &model[at..])
}

/// The model's price in the fetched list, else in [`BUILT_IN`].
fn price_in(fetched: Option<&Prices>, model: &str) -> Option<Price> {
    let id = maker_id(model);
    let undated = id.rsplit_once('-').filter(|(_, d)| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()));
    let names = [Some(id), undated.map(|(name, _)| name)];
    let fetched = fetched.and_then(|prices| names.iter().flatten().find_map(|name| prices.get(*name)).copied());
    fetched.or_else(|| {
        let known = |name: &str| BUILT_IN.iter().find(|(known, ..)| *known == name);
        let (_, input, output, cache_read) = *names.iter().flatten().find_map(|name| known(name))?;
        let rates = Rates { input, output, cache_read };
        // Haiku 5.5 charges five times as much for a prompt over 100K tokens.
        let long = (names.contains(&Some("claude-haiku-5-5")))
            .then_some((HAIKU_5_5_LONG_PROMPT, Rates { input: 0.50, output: 2.50, cache_read: 0.05 }));
        Some(Price { rates, long })
    })
}

fn price(model: &str) -> Option<Price> {
    price_in(FETCHED.read().unwrap_or_else(|e| e.into_inner()).as_ref(), model)
}

/// Codex ACP 2.14 reports per-prompt model totals. Input excludes both cache
/// buckets and output already includes reasoning. Use standard short-context
/// API prices and 30-minute writes (https://developers.openai.com/api/docs/pricing).
pub fn codex_cost(reply: &Value) -> Option<f64> {
    let mut dollars = 0.0;
    for entry in reply["_meta"]["quota"]["model_usage"].as_array()? {
        let Rates { input, output, cache_read } = price(entry["model"].as_str()?)?.rates;
        let usage = &entry["token_count"];
        let count = |key: &str| usage[key].as_u64().unwrap_or_default() as f64;
        dollars += input * count("inputTokens")
            + output * count("outputTokens")
            + cache_read * count("cachedInputTokens")
            + 1.25 * input * count("cacheWriteInputTokens");
    }
    (dollars > 0.).then_some(dollars / 1_000_000.)
}

/// What an Antigravity turn cost, from the `usage` that ends it: the turn's totals, input without
/// the cached tokens. Like Codex's, they add up several requests, so the short-prompt prices apply.
pub fn antigravity_cost(model: &str, usage: &Value) -> Option<f64> {
    // The id can carry the thinking level, which doesn't change the price.
    let (model, _) = split_level(model);
    let Rates { input, output, cache_read } = price(model)?.rates;
    let count = |key: &str| usage[key].as_u64().unwrap_or_default();
    let (fresh, read, write) = (count("inputTokens"), count("cachedReadTokens"), count("cachedWriteTokens"));
    // Thinking is charged as output, and only the total says whether it's counted there already.
    let written = count("totalTokens").saturating_sub(fresh + read + write).max(count("outputTokens"));
    let dollars = input * fresh as f64
        + output * written as f64
        + cache_read * read as f64
        // Gemini caches at no extra charge; Claude's writes cost more than its input.
        + input * if model.starts_with("claude-") { 1.25 } else { 1.0 } * write as f64;
    (dollars > 0.).then_some(dollars / 1_000_000.)
}

/// `gemini-4-neon-high` is `gemini-4-neon` at the thinking level `high`.
pub fn split_level(model: &str) -> (&str, Option<&str>) {
    match model.rsplit_once('-') {
        Some((base, level)) if LEVELS.contains(&level) => (base, Some(level)),
        _ => (model, None),
    }
}

/// Antigravity's thinking levels, lowest first.
pub const LEVELS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// Input, output and cache read prices, by exact model id: a newer model must never be taken for
/// the one its name starts with (`claude-opus-5-6` for `claude-opus-5`).
const BUILT_IN: &[(&str, f64, f64, f64)] = &[
    ("claude-fable-5-2", 8.0, 40.0, 0.20),
    ("claude-mythos-5-2", 8.0, 40.0, 0.20),
    ("claude-fable-5-1", 10.0, 50.0, 0.25),
    ("claude-mythos-5-1", 10.0, 50.0, 0.25),
    ("claude-fable-5", 10.0, 50.0, 1.00),
    ("claude-mythos-5", 10.0, 50.0, 1.00),
    ("claude-opus-5-6", 4.0, 20.0, 0.20),
    ("claude-opus-5-5", 4.0, 20.0, 0.20),
    ("claude-opus-5", 5.0, 25.0, 0.50),
    ("claude-opus-4-8", 5.0, 25.0, 0.50),
    ("claude-opus-4-7", 5.0, 25.0, 0.50),
    ("claude-opus-4-6", 5.0, 25.0, 0.50),
    ("claude-opus-4-5", 5.0, 25.0, 0.50),
    ("claude-sonnet-5-6", 2.0, 10.0, 0.10),
    ("claude-sonnet-5-5", 2.0, 10.0, 0.10),
    ("claude-sonnet-5", 2.0, 10.0, 0.20),
    ("claude-sonnet-4-6", 3.0, 15.0, 0.30),
    ("claude-sonnet-4-5", 3.0, 15.0, 0.30),
    ("claude-haiku-5-5", 0.10, 0.50, 0.01),
    ("claude-haiku-4-5", 1.0, 5.0, 0.10),
    ("gpt-6.3-astra", 8.0, 40.0, 0.40),
    ("gpt-6.2-astra", 8.0, 40.0, 0.40),
    ("gpt-6.2-sol", 2.0, 10.0, 0.10),
    ("gpt-6.1-sol", 2.0, 10.0, 0.10),
    ("gpt-6.1-terra", 1.0, 5.0, 0.05),
    ("gpt-6-astra", 10.0, 50.0, 1.00),
    ("gpt-6-sol", 2.0, 10.0, 0.20),
    ("gpt-6-luna", 0.10, 0.50, 0.01),
    ("gpt-5.6-sol", 5.0, 30.0, 0.50),
    ("gpt-5.6-terra", 2.0, 12.0, 0.20),
    ("gpt-5.6-luna", 0.20, 1.20, 0.02),
    ("gpt-5.5", 5.0, 30.0, 0.50),
    ("gpt-5.4", 2.50, 15.0, 0.25),
    ("gemini-4-neon", 3.0, 15.0, 0.15),
    ("gemini-4-carbon", 4.0, 20.0, 0.20),
    ("gemini-4-argon", 4.0, 20.0, 0.20),
    ("gemini-4-hydrogen", 1.50, 7.50, 0.075),
    ("gemini-helium", 1.50, 7.50, 0.075),
    ("gemini-3.8-flash", 1.50, 7.50, 0.15),
];

const HAIKU_5_5_LONG_PROMPT: u64 = 100_000;

/// Tokens by how they're charged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    /// Prompt tokens that weren't cached.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    /// Written to the cache for five minutes (Codex: 30 minutes, at the same price).
    pub cache_write: u64,
    /// Written to the cache for an hour.
    pub cache_write_hour: u64,
}

impl Tokens {
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write + self.cache_write_hour
    }

    pub fn total(&self) -> u64 {
        self.prompt() + self.output
    }
}

/// What `tokens` cost on `model` in requests whose prompts were `prompt` tokens long. `None` for a
/// model whose prices aren't known.
pub fn token_cost(model: &str, tokens: &Tokens, prompt: u64, fast: bool) -> Option<f64> {
    let price = price(model)?;
    let rates = price.long.filter(|(over, _)| prompt > *over).map_or(price.rates, |(_, rates)| rates);
    let dollars = rates.input * tokens.input as f64
        + rates.output * tokens.output as f64
        + rates.cache_read * tokens.cache_read as f64
        + rates.input * 1.25 * tokens.cache_write as f64
        + rates.input * 2.0 * tokens.cache_write_hour as f64;
    // Fast mode is twice the price on every model that has it.
    Some(dollars * if fast { 2.0 } else { 1.0 } / 1_000_000.0)
}

/// What one response cost, from its `usage` as the Messages API reports it. `None` for a model
/// whose prices aren't known.
pub fn cost(model: &str, usage: &Value) -> Option<f64> {
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let written = count("cache_creation_input_tokens");
    // Claude Code caches for an hour; the split says so when it's there.
    let hour = usage["cache_creation"]["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0).min(written);
    let tokens = Tokens {
        input: count("input_tokens"),
        output: count("output_tokens"),
        cache_read: count("cache_read_input_tokens"),
        cache_write: written - hour,
        cache_write_hour: hour,
    };
    let fast = usage.get("speed").and_then(Value::as_str) == Some("fast");
    token_cost(model, &tokens, tokens.prompt(), fast)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn built_in(model: &str) -> Option<Rates> {
        price_in(None, model).map(|p| p.rates)
    }

    #[test]
    fn a_model_is_never_priced_as_an_older_one() {
        assert_eq!(built_in("claude-opus-5-6").unwrap().input, 4.0);
        assert_eq!(built_in("claude-opus-5").unwrap().input, 5.0);
        assert_eq!(built_in("claude-opus-5-99"), None);
        assert_eq!(built_in("claude-sonnet-5-6[1m]").unwrap().cache_read, 0.10);
        assert_eq!(built_in("claude-fable-5-1").unwrap().cache_read, 0.25);
        assert_eq!(built_in("us.anthropic.claude-opus-5-6").unwrap().input, 4.0);
        assert_eq!(built_in("claude-haiku-4-5-20251001").unwrap().input, 1.0);
        assert_eq!(built_in("gpt-6.3-astra[high]").unwrap().output, 40.0);
        assert_eq!(built_in("claude-3-5-sonnet"), None);
    }

    #[test]
    fn fetched_prices_come_before_the_built_in_ones() {
        let model = |cost: Value| json!({"models": {"new": {"cost": cost}, "free-text": {"cost": {"input": "?"}}}});
        let mut root = json!({
            "anthropic": {"models": {
                "claude-opus-5-6": {"cost": {"input": 3, "output": 12, "cache_read": 0.1}},
                "claude-haiku-9": {"cost": {"input": 1, "output": 2, "cache_read": 0.5, "tiers": [
                    {"input": 5, "output": 10, "cache_read": 2.5, "tier": {"type": "context", "size": 1000}}]}},
            }},
            "openai": model(json!({"input": 7, "output": 8})),
            "google": model(json!({"input": 1, "output": 1})),
        });
        let prices = parse_prices(&root).unwrap();
        let get = |id: &str| price_in(Some(&prices), id);
        assert_eq!(get("claude-opus-5-6[1m]").unwrap().rates, Rates { input: 3.0, output: 12.0, cache_read: 0.1 });
        assert_eq!(get("claude-haiku-9-20270101").unwrap().long.unwrap().0, 1000);
        assert_eq!(get("claude-opus-5").unwrap().rates.input, 5.0, "one that isn't listed falls back");
        assert_eq!(get("free-text"), None);
        // Saved and read back the same.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tj/prices.json");
        save(&file, &prices).unwrap();
        assert_eq!(serde_json::from_slice::<Prices>(&std::fs::read(&file).unwrap()).unwrap(), prices);
        // A list that lost a maker is refused as a whole.
        root["google"]["models"] = json!({});
        assert!(parse_prices(&root).is_err());
    }

    #[test]
    fn antigravity_turns_are_priced_at_any_thinking_level() {
        // From tests/fixtures/antigravity/files.jsonl.
        let mut usage = json!({"inputTokens": 15947, "outputTokens": 185, "cachedReadTokens": 19128,
            "cachedWriteTokens": 0, "thoughtTokens": 0, "totalTokens": 35260});
        let expected = (15947.0 * 3.0 + 185.0 * 15.0 + 19128.0 * 0.15) / 1e6;
        for id in ["gemini-4-neon", "gemini-4-neon-high"] {
            assert!((antigravity_cost(id, &usage).unwrap() - expected).abs() < 1e-12);
        }
        assert_eq!(antigravity_cost("gemini-pro-orchestrator", &usage), None);
        // Thinking that is counted apart from the output is charged like it.
        usage["thoughtTokens"] = json!(1000);
        usage["totalTokens"] = json!(36260);
        assert!((antigravity_cost("gemini-4-neon", &usage).unwrap() - expected - 0.015).abs() < 1e-12);
    }

    /// `cargo test live_prices -- --ignored --nocapture`
    #[test]
    #[ignore = "reads models.dev"]
    fn live_prices_agree_with_the_built_in_ones() {
        let prices = fetch().unwrap();
        println!("{} prices", prices.len());
        for (id, ..) in BUILT_IN {
            match prices.get(*id) {
                Some(live) => assert_eq!(live.rates, price_in(None, id).unwrap().rates, "{id}"),
                None => println!("{id} isn't listed"),
            }
        }
        assert_eq!(prices["claude-haiku-5-5"], price_in(None, "claude-haiku-5-5").unwrap());
    }

    #[test]
    fn fast_mode_and_long_haiku_prompts_cost_more() {
        let usage = json!({"input_tokens": 1_000_000});
        assert_eq!(cost("claude-opus-5-5", &usage), Some(4.0));
        assert_eq!(cost("claude-opus-5-5", &json!({"input_tokens": 1_000_000, "speed": "fast"})), Some(8.0));
        assert_eq!(cost("claude-haiku-5-5", &json!({"input_tokens": 1_000})), Some(0.0001));
        assert!((cost("claude-haiku-5-5", &usage).unwrap() - 0.5).abs() < 1e-12);
        assert_eq!(cost("gpt-5", &usage), None);
    }

    /// Every result in the recorded sessions says what each model cost since the last one, with
    /// the tokens it was charged for. The prices here have to come to the same amount.
    #[test]
    fn prices_match_what_claude_code_charged() {
        let mut checked = 0;
        for fixture in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/claude")).unwrap() {
            let text = std::fs::read_to_string(fixture.unwrap().path()).unwrap();
            for line in text.lines() {
                let record: Value = serde_json::from_str(line).unwrap();
                let Some(models) = record["msg"]["model_usage_since_last_result"].as_object() else { continue };
                for (model, u) in models {
                    let usage = json!({
                        "input_tokens": u["inputTokens"],
                        "output_tokens": u["outputTokens"],
                        "cache_read_input_tokens": u["cacheReadInputTokens"],
                        "cache_creation_input_tokens": u["cacheCreationInputTokens"],
                        "cache_creation": {"ephemeral_1h_input_tokens": u["cacheCreationEphemeral1hInputTokens"]},
                    });
                    // The long-prompt price is per request; a result adds several up.
                    let prompt = ["inputTokens", "cacheReadInputTokens", "cacheCreationInputTokens"];
                    if prompt.iter().map(|k| u[k].as_u64().unwrap()).sum::<u64>() > HAIKU_5_5_LONG_PROMPT {
                        continue;
                    }
                    let charged = u["costUSD"].as_f64().unwrap();
                    let priced = cost(model, &usage).unwrap();
                    assert!((priced - charged).abs() < 1e-9, "{model}: priced {priced}, charged {charged}");
                    checked += 1;
                }
            }
        }
        assert!(checked >= 5, "only {checked} results had per-model costs");
    }
}
