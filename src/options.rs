//! Shared request validation and sampler construction.
#[cfg(any(feature = "inference", test))]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
#[cfg(feature = "inference")]
use llama_cpp_2::{model::LlamaModel, sampling::LlamaSampler as Sampler};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(any(feature = "inference", test))]
use std::time::Duration;

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Options {
    pub num_ctx: u32,
    pub num_thread: i32,
    pub num_batch: u32,
    pub num_predict: i32,
    pub num_gpu: i32,
    pub num_keep: i32,
    pub stop: Vec<String>,
    seed: i64,
    top_k: i32,
    top_p: f32,
    min_p: f32,
    typical_p: f32,
    temperature: f32,
    repeat_penalty: f32,
    repeat_last_n: i32,
    presence_penalty: f32,
    frequency_penalty: f32,
    mirostat: i32,
    mirostat_eta: f32,
    mirostat_tau: f32,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            num_ctx: 4096,
            num_thread: std::thread::available_parallelism().map_or(4, |n| n.get().min(8) as i32),
            num_batch: 512,
            num_predict: -1,
            num_gpu: -1,
            num_keep: 0,
            stop: Vec::new(),
            seed: -1,
            top_k: 40,
            top_p: 0.9,
            min_p: 0.,
            typical_p: 1.,
            temperature: 0.8,
            repeat_penalty: 1.1,
            repeat_last_n: 64,
            presence_penalty: 0.,
            frequency_penalty: 0.,
            mirostat: 0,
            mirostat_eta: 0.1,
            mirostat_tau: 5.,
        }
    }
}

pub fn merge(mut base: Value, extra: &Value) -> Result<Value> {
    if base.is_null() {
        base = json!({});
    }
    if !extra.is_null() {
        base.as_object_mut()
            .context("expected parameter map")?
            .extend(
                extra
                    .as_object()
                    .context("options must be an object")?
                    .clone(),
            );
    }
    Ok(base)
}

impl Options {
    pub fn parse(base: &Value, extra: &Value) -> Result<Self> {
        let mut opts = merge(base.clone(), extra)?;
        if let Some(stop) = opts["stop"].as_str() {
            opts["stop"] = json!([stop]);
        }
        let s: Self = serde_json::from_value(opts).context("invalid inference options")?;
        macro_rules! check {
            ($($name:ident: $range:expr),+ $(,)?) => {
                $(ensure!(($range).contains(&s.$name), concat!("invalid ", stringify!($name), " (expected ", stringify!($range), ")"));)+
            }
        }
        check!(num_ctx:32..=32768, num_gpu:-1..=10000, num_thread:1..=256,
            num_batch:1..=8192, num_predict:-2..=32768, num_keep:-1..=32768, repeat_last_n:-1..=32768,
            temperature:0.0..=5.0, top_k:0..=1000000, top_p:0.0..=1.0, typical_p:0.0..=1.0,
            min_p:0.0..=1.0, repeat_penalty:0.001..=100.0, frequency_penalty:-100.0..=100.0,
            presence_penalty:-100.0..=100.0,seed:-1..=4294967295,mirostat:0..=2,
            mirostat_tau:0.001..=100.0,mirostat_eta:0.001..=10.0);
        ensure!(
            s.stop.len() <= 64 && s.stop.iter().all(|t| !t.is_empty() && t.len() <= 1024),
            "invalid stop sequences"
        );
        Ok(s)
    }
    #[cfg(feature = "inference")]
    pub fn sampler(&self, model: &LlamaModel, format: &Value) -> Result<Sampler> {
        let mut chain = Vec::new();
        if !format.is_null() && format != "" {
            let schema = match format {
                Value::Object(_) => format.to_string(),
                Value::String(s) if s == "json" => {
                    r#"{"type":"object","additionalProperties":true}"#.to_owned()
                }
                _ => bail!("format must be json or a JSON Schema object"),
            };
            ensure!(schema.len() <= 65536, "schema is too large");
            let grammar = llama_cpp_2::json_schema_to_grammar(&schema)?;
            chain.push(Sampler::grammar(model, &grammar, "root")?);
        }
        let vocab = model.vocab().n_tokens();
        let n = if self.repeat_last_n < 0 {
            self.num_ctx as i32
        } else {
            self.repeat_last_n
        };
        if n != 0 {
            chain.push(Sampler::penalties(
                vocab,
                n,
                self.repeat_penalty,
                self.frequency_penalty,
                self.presence_penalty,
            ));
        }
        let seed = self.seed as u32;
        if self.temperature == 0. {
            chain.push(Sampler::greedy());
        } else if self.mirostat != 0 {
            chain.push(Sampler::temp(self.temperature));
            chain.push(if self.mirostat == 1 {
                Sampler::mirostat(vocab, seed, self.mirostat_tau, self.mirostat_eta, 100)
            } else {
                Sampler::mirostat_v2(seed, self.mirostat_tau, self.mirostat_eta)
            });
        } else {
            chain.extend([
                Sampler::top_k(self.top_k),
                Sampler::typical(self.typical_p, 1),
                Sampler::top_p(self.top_p, 1),
                Sampler::min_p(self.min_p, 1),
                Sampler::temp(self.temperature),
                Sampler::dist(seed),
            ]);
        }
        Ok(Sampler::chain_simple(chain))
    }
}

#[cfg(any(feature = "inference", test))]
pub fn keep_alive(v: &Value) -> Result<Option<Duration>> {
    let d = match v {
        Value::Null => Duration::from_secs(300),
        Value::Number(n) => {
            let s = n.as_f64().context("invalid keep_alive")?;
            if s < 0. {
                return Ok(None);
            }
            Duration::try_from_secs_f64(s)?
        }
        Value::String(s) if s.starts_with('-') => {
            let rest = &s[1..];
            ensure!(
                rest.parse::<u64>().is_ok() || crate::time_compat::parse_duration(rest).is_ok(),
                "invalid keep_alive"
            );
            return Ok(None);
        }
        Value::String(s) if s == "0" => Duration::ZERO,
        Value::String(s) => crate::time_compat::parse_duration(s).context("invalid keep_alive")?,
        _ => bail!("keep_alive must be seconds or a duration"),
    };
    ensure!(
        d <= Duration::from_secs(315360000),
        "use -1 for indefinite keep_alive"
    );
    Ok(Some(d))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn options_merge() {
        let o = Options::parse(
            &json!({"stop":"END","num_ctx":256}),
            &json!({"num_ctx":512}),
        )
        .unwrap();
        assert_eq!(o.num_ctx, 512);
        assert_eq!(o.stop, vec!["END"]);
        for bad in [
            json!({"stop":[""]}),
            json!({"num_ctx":0}),
            json!({"temperature":-0.5}),
            json!({"num_thread":-2}),
        ] {
            assert!(Options::parse(&Value::Null, &bad).is_err());
        }
    }
    #[test]
    fn lifetimes() {
        assert_eq!(
            keep_alive(&json!("5m")).unwrap(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(keep_alive(&json!(-1)).unwrap(), None);
        assert_eq!(keep_alive(&json!("0")).unwrap(), Some(Duration::ZERO));
        assert!(keep_alive(&json!("oops")).is_err());
        assert_eq!(
            keep_alive(&Value::Null).unwrap(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            keep_alive(&json!(1.25)).unwrap(),
            Some(Duration::new(1, 250_000_000))
        );
        assert_eq!(keep_alive(&json!("-2h30m")).unwrap(), None);
        assert_eq!(
            keep_alive(&json!("3650d")).unwrap(),
            Some(Duration::from_secs(315_360_000))
        );
        for invalid in [
            json!("1"),
            json!("-oops"),
            json!("10y"),
            json!(315_360_001),
            json!("18446744073709551615s 1s"),
        ] {
            assert!(keep_alive(&invalid).is_err(), "{invalid}");
        }
    }
}
