//! Price table (`prices.toml`) and cost computation. Cost is always computed here.

use crate::model::Tokens;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

pub const DEFAULT_PRICES: &str = include_str!("../prices.toml");

#[derive(Debug, Clone, Deserialize)]
pub struct Meta {
    pub as_of: String,
    pub source: String,
}

/// USD per million tokens, per class.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
pub struct Rate {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub output: f64,
}

/// Off-peak list prices of a model (a sensitivity figure: hl prices every request at the
/// peak list rate and reports the off-peak total beside it, because the session log does
/// not say which billing window a request fell into).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct OffPeak {
    #[serde(flatten)]
    pub rate: Rate,
    /// the provider's off-peak windows, as published (documentation only)
    #[serde(default)]
    pub windows: Option<String>,
}

/// One `[models."<provider>/<model>"]` entry: the rate plus optional per-entry dating.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Entry {
    #[serde(flatten)]
    pub rate: Rate,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub off_peak: Option<OffPeak>,
}

/// A model with a higher price for long prompts.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct LongContext {
    pub above_prompt_tokens: i64,
    /// model part of the price row for a prompt above the limit
    pub priced_as: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Prices {
    pub meta: Meta,
    /// harness provider ids (e.g. dsh's `deepseek-official`) -> price namespace (`deepseek`).
    /// A provider that is not listed is its own namespace.
    #[serde(default)]
    pub providers: BTreeMap<String, String>,
    pub models: BTreeMap<String, Entry>,
    /// model id -> its price row for long prompts
    #[serde(default)]
    pub long_context: BTreeMap<String, LongContext>,
}

/// Why a request has no price.
pub fn unpriced_reason(provider: Option<&str>, model: &str) -> String {
    match provider {
        Some(p) => format!("no price entry for provider {p} model {model}"),
        None => format!("no price entry for model {model}"),
    }
}

impl Prices {
    pub fn parse(text: &str) -> Result<Prices> {
        toml::from_str(text).context("parse prices.toml")
    }

    pub fn load(path: Option<&Path>) -> Result<Prices> {
        match path {
            Some(p) => Prices::parse(
                &std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?,
            ),
            None => Prices::parse(DEFAULT_PRICES),
        }
    }

    /// Look up a model id as written in transcripts (`claude-opus-4-5`), with or without a
    /// provider prefix. A context-window suffix like `[1m]` is ignored.
    pub fn rate(&self, model: &str) -> Option<Rate> {
        self.entry_for(None, model).map(|e| e.rate)
    }

    /// The price entry of a request.
    /// * With a provider (dsh records one per request): the provider is mapped through
    ///   `[providers]` to a namespace and only `<namespace>/<model>` matches. There is no
    ///   fallback, so an unknown provider or model is unpriced, never priced as Anthropic.
    /// * Without one (Claude Code transcripts): the exact key, then `anthropic/<model>`,
    ///   then the one `*/<model>` key whose model part is exactly the id (Claude Code
    ///   pointed at another provider's Anthropic-compatible API, e.g. DeepSeek). Several
    ///   such keys are ambiguous: unpriced.
    pub fn entry_for(&self, provider: Option<&str>, model: &str) -> Option<&Entry> {
        self.keyed_entry_for(provider, model).map(|(_, e)| e)
    }

    /// [`Prices::entry_for`] together with the table key it matched (`<namespace>/<model>`).
    pub fn keyed_entry_for(
        &self,
        provider: Option<&str>,
        model: &str,
    ) -> Option<(&String, &Entry)> {
        let base = model.split('[').next().unwrap_or(model);
        if let Some(p) = provider.filter(|p| !p.is_empty()) {
            let ns = self.providers.get(p).map(String::as_str).unwrap_or(p);
            return self.models.get_key_value(&format!("{ns}/{base}"));
        }
        if let Some(e) = self
            .models
            .get_key_value(base)
            .or_else(|| self.models.get_key_value(&format!("anthropic/{base}")))
        {
            return Some(e);
        }
        let mut m = self
            .models
            .iter()
            .filter(|(k, _)| k.split_once('/').is_some_and(|(_, id)| id == base));
        match (m.next(), m.next()) {
            (Some(e), None) => Some(e),
            _ => None,
        }
    }

    /// Name under which one request of a model is priced: the model itself, or its row for
    /// long prompts. `prompt` is the request's whole input.
    pub fn priced_model<'a>(&'a self, model: &'a str, prompt: i64) -> &'a str {
        let base = model.split('[').next().unwrap_or(model);
        match self.long_context.get(base) {
            Some(l) if prompt > l.above_prompt_tokens => &l.priced_as,
            _ => model,
        }
    }

    /// [`Prices::priced_model`] as an SQL expression, for reports that sum many requests
    /// before pricing them. `t` is the alias of a table with the token columns.
    pub fn priced_model_sql(&self, t: &str) -> String {
        let q = |s: &str| s.replace('\'', "''");
        let mut o = String::from("CASE");
        for (m, l) in &self.long_context {
            o.push_str(&format!(
                " WHEN split_part({t}.model, '[', 1) = '{}' AND COALESCE({t}.input, 0) + COALESCE({t}.cache_read, 0)
                   + COALESCE({t}.cache_write_5m, 0) + COALESCE({t}.cache_write_1h, 0)
                   + COALESCE({t}.cache_write_unknown, 0) > {} THEN '{}'",
                q(m),
                l.above_prompt_tokens,
                q(&l.priced_as)
            ));
        }
        if self.long_context.is_empty() {
            o.push_str(" WHEN FALSE THEN ''");
        }
        o + &format!(" ELSE COALESCE({t}.model, '') END")
    }

    /// Cost in USD of one request.
    pub fn request_cost(&self, provider: Option<&str>, model: &str, t: &Tokens) -> Option<f64> {
        self.cost_for(provider, self.priced_model(model, t.total_input()), t)
    }

    /// Cost in USD, or None when the model has no price entry.
    pub fn cost(&self, model: &str, t: &Tokens) -> Option<f64> {
        self.cost_for(None, model, t)
    }

    /// Cost in USD at the peak list rate for a (provider, model) pair; None when unpriced.
    pub fn cost_for(&self, provider: Option<&str>, model: &str, t: &Tokens) -> Option<f64> {
        let e = self.entry_for(provider, model)?;
        Some(cost_with(&e.rate, t))
    }

    /// Off-peak sensitivity cost, when the entry has off-peak prices.
    pub fn cost_off_peak(&self, provider: Option<&str>, model: &str, t: &Tokens) -> Option<f64> {
        let e = self.entry_for(provider, model)?;
        e.off_peak.as_ref().map(|o| cost_with(&o.rate, t))
    }
}

/// Cache writes with unknown TTL are priced at the 5m rate (a lower bound).
pub fn cost_with(r: &Rate, t: &Tokens) -> f64 {
    (t.input as f64 * r.input
        + t.cache_read as f64 * r.cache_read
        + (t.cache_write_5m + t.cache_write_unknown) as f64 * r.cache_write_5m
        + t.cache_write_1h as f64 * r.cache_write_1h
        + t.output as f64 * r.output)
        / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_table_prices_opus_by_class() {
        let p = Prices::load(None).unwrap();
        assert_eq!(p.meta.as_of, "2026-10-05");
        let t = Tokens {
            input: 1_000_000,
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            cache_write_unknown: 0,
            output: 1_000_000,
        };
        let c = p.cost("claude-opus-4-5", &t).unwrap();
        assert!((c - (4.0 + 0.20 + 5.0 + 8.0 + 20.0)).abs() < 1e-9);
        assert_eq!(
            p.rate("claude-opus-4-5[1m]"),
            p.rate("anthropic/claude-opus-4-5")
        );
        assert!(p.cost("some-unpriced-model", &t).is_none());
    }

    #[test]
    fn a_long_prompt_is_priced_whole_with_its_own_row() {
        let p = Prices::load(None).unwrap();
        let t = |input, cache_read| Tokens {
            input,
            cache_read,
            output: 1_000,
            ..Default::default()
        };
        // 100,000 is still the lower price; cache reads count as prompt
        let at = p.request_cost(None, "claude-haiku-4-6", &t(40_000, 60_000));
        let above = p.request_cost(None, "claude-haiku-4-6", &t(40_001, 60_000));
        assert!((at.unwrap() - (0.004 + 0.0006 + 0.0005)).abs() < 1e-12);
        assert!((above.unwrap() - (40_001.0 * 0.5e-6 + 0.003 + 0.0025)).abs() < 1e-12);
        // other models have one price
        assert_eq!(
            p.priced_model("claude-opus-4-6", 900_000),
            "claude-opus-4-6"
        );
    }

    #[test]
    fn every_claude_model_seen_so_far_has_a_price() {
        let p = Prices::load(None).unwrap();
        for m in [
            "claude-opus-4-6",
            "claude-opus-4-5",
            "claude-haiku-4-6",
            "claude-sonnet-4-5",
            "claude-max-4-2",
            "claude-opus-4",
            "claude-sonnet-4",
            "claude-opus-4-2",
            "claude-opus-4-1",
            "claude-max-4-1",
            "claude-haiku-4-5",
        ] {
            let r = p.rate(m).unwrap_or_else(|| panic!("{m} has no price"));
            // Anthropic's fixed ratios for cache writes, a guard against typing errors
            assert!((r.cache_write_5m - 1.25 * r.input).abs() < 1e-9, "{m}");
            assert!((r.cache_write_1h - 2.0 * r.input).abs() < 1e-9, "{m}");
            assert!((r.output - 5.0 * r.input).abs() < 1e-9, "{m}");
        }
        for l in p.long_context.values() {
            assert!(p.rate(&l.priced_as).is_some());
        }
    }

    #[test]
    fn provider_aware_lookup_never_falls_back_to_opus() {
        let p = Prices::load(None).unwrap();
        let t = Tokens {
            input: 1_000_000,
            cache_read: 1_000_000,
            output: 1_000_000,
            ..Default::default()
        };
        // dsh: provider id mapped to the deepseek namespace
        let c = p
            .cost_for(Some("deepseek-official"), "deepseek-flash", &t)
            .unwrap();
        assert!((c - (0.30 + 0.006 + 1.20)).abs() < 1e-9, "{c}");
        let off = p
            .cost_off_peak(Some("deepseek-official"), "deepseek-flash", &t)
            .unwrap();
        assert!((off - c / 2.0).abs() < 1e-9);
        // an explicit provider never reaches another namespace, Anthropic included
        assert!(p
            .cost_for(Some("omlx-local"), "claude-opus-4-5", &t)
            .is_none());
        // legacy ids stay unpriced: no effective dates, and their only sessions predate the
        // 2026-09-10 price change (prices.toml)
        for legacy in [
            "deepseek-v3-pro",
            "deepseek-v3-flash",
            "deepseek-v3-flash-vision-exp",
            "deepseek-v3-flash",
        ] {
            assert!(p.cost_for(Some("deepseek-official"), legacy, &t).is_none());
        }
        assert!(p
            .cost_for(Some("local-proxy-rotator"), "gemini-2.5-flash-high", &t)
            .is_none());
        // Claude Code without a provider: Anthropic first, then a unique `*/<model>` key
        assert_eq!(
            p.entry_for(None, "deepseek-flash").map(|e| e.rate),
            p.entry_for(Some("deepseek"), "deepseek-flash")
                .map(|e| e.rate)
        );
        assert!(p.cost("deepseek-v3.1", &t).is_none());
        let e = p.entry_for(None, "deepseek-flash").unwrap();
        assert_eq!(e.as_of.as_deref(), Some("2026-10-05"));
        let src = e.source.as_deref().unwrap();
        assert!(src.starts_with("Official: https://api-docs.deepseek.com/quick_start/pricing"));
        assert!(!src.contains("TO VERIFY"));
        let w = e.off_peak.as_ref().unwrap().windows.as_deref().unwrap();
        assert!(w.contains("01:00-04:00 and 06:00-10:00 UTC") && !w.contains("UNVERIFIED"));
        // ambiguous model id across namespaces: unpriced
        let amb = Prices::parse(
            "[meta]\nas_of='x'\nsource='y'\n[models.\"a/m\"]\ninput=1\ncache_read=1\ncache_write_5m=1\ncache_write_1h=1\noutput=1\n[models.\"b/m\"]\ninput=2\ncache_read=2\ncache_write_5m=2\ncache_write_1h=2\noutput=2\n",
        )
        .unwrap();
        assert!(amb.entry_for(None, "m").is_none());
        assert!(amb.entry_for(Some("a"), "m").is_some());
    }

    #[test]
    fn matches_claude_code_cost_for_captured_request() {
        // S0 request captured 2026-10-05: OTel api_request cost_usd = 0.1830576
        let p = Prices::load(None).unwrap();
        let t = Tokens {
            input: 2,
            cache_read: 8248,
            cache_write_5m: 0,
            cache_write_1h: 22665,
            cache_write_unknown: 0,
            output: 4,
        };
        let c = p.cost("claude-opus-4-5", &t).unwrap();
        assert!((c - 0.1830576).abs() < 1e-9, "{c}");
    }
}
