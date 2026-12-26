//! One generation loop, with different encoders for NDJSON, JSON, and SSE.
use crate::{
    api::{App, frames, json},
    compat::{self, Extra, StreamState},
    engine::{Event, Output},
    store::Model,
    tools::{self, Reply},
};
use anyhow::{Context, Result, bail, ensure};
use axum::{body::Body, response::Response};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::atomic::{AtomicU64, Ordering},
};
use time::OffsetDateTime;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Chat,
    Generate,
    OpenChat,
    OpenText,
    Other(Extra),
}
impl Kind {
    fn native(self) -> bool {
        matches!(self, Self::Generate | Self::Chat)
    }
    fn chat(self) -> bool {
        !matches!(self, Self::Generate | Self::OpenText)
    }
}

fn openai_input(kind: Kind, b: &mut Value) -> Result<()> {
    ensure!(b["n"].is_null() || b["n"] == 1, "only n=1 is supported");
    ensure!(
        b["logprobs"].is_null() || b["logprobs"] == false,
        "logprobs not supported"
    );
    ensure!(b["echo"] != true, "echo not supported");
    let mut options = json!({});
    for field in [
        "seed",
        "temperature",
        "top_p",
        "stop",
        "presence_penalty",
        "frequency_penalty",
        "top_k",
        "min_p",
        "repeat_penalty",
    ] {
        if !b[field].is_null() {
            options[field] = b[field].clone();
        }
    }
    for key in ["max_tokens", "max_completion_tokens"] {
        if !b[key].is_null() {
            ensure!(b[key].as_u64().is_some_and(|n| n > 0), "invalid {key}");
            options["num_predict"] = b[key].clone();
        }
    }
    if kind == Kind::OpenText {
        ensure!(
            b["prompt"].is_string(),
            "completions require one text prompt"
        );
        b["raw"] = json!(b["suffix"].is_null());
    }
    if !b["response_format"].is_null() {
        match b["response_format"]["type"].as_str() {
            Some("text") => (),
            Some("json_object") => b["format"] = json!("json"),
            Some("json_schema") => {
                let schema = &b["response_format"]["json_schema"]["schema"];
                ensure!(schema.is_object(), "expected JSON schema");
                b["format"] = schema.clone();
            }
            _ => bail!("unsupported response_format"),
        }
    }
    b["options"] = options;
    Ok(())
}

pub async fn infer(app: App, m: Model, path: &str, b: Value, name: &str) -> Result<Response> {
    infer_with_consent(app, m, path, b, name, None).await
}

pub async fn infer_shared(
    app: App,
    m: Model,
    b: Value,
    name: &str,
    epoch: u64,
) -> Result<Response> {
    infer_with_consent(app, m, "/v1/chat/completions", b, name, Some(epoch)).await
}

async fn infer_with_consent(
    app: App,
    m: Model,
    path: &str,
    mut b: Value,
    name: &str,
    shared: Option<u64>,
) -> Result<Response> {
    let weights = app.store.path(&m.digest)?;
    let kind = match path {
        "/api/generate" => Kind::Generate,
        "/api/chat" => Kind::Chat,
        "/v1/chat/completions" => Kind::OpenChat,
        "/v1/completions" => Kind::OpenText,
        "/v1/messages" => Kind::Other(Extra::Messages),
        "/v1/responses" => Kind::Other(Extra::Responses),
        "/api/embed" | "/api/embeddings" | "/v1/embeddings" => {
            if path == "/api/embeddings" {
                b["input"] = b["prompt"].clone();
            }
            let encoding = b["encoding_format"].as_str().unwrap_or("float");
            ensure!(
                matches!(encoding, "float" | "base64"),
                "invalid encoding format"
            );
            let as_bytes = encoding == "base64";
            let mut out = app.engine.submit(m, weights, b, true)?;
            return match next(&mut out).await? {
                Event::Done(metrics) => Ok(json(embeddings(path, name, metrics, as_bytes))),
                _ => bail!("unexpected embedding response"),
            };
        }
        _ => bail!("unsupported endpoint"),
    };
    let stream = b["stream"].as_bool().unwrap_or(kind.native());
    let include_usage = b["stream_options"]["include_usage"] == true;
    match kind {
        Kind::Other(extra) => compat::prepare(extra, &mut b)?,
        Kind::OpenChat | Kind::OpenText => openai_input(kind, &mut b)?,
        _ => (),
    }
    let tool_mode = if matches!(kind, Kind::Chat | Kind::OpenChat) {
        if !b["tools"].is_null() && b["system"].is_null() {
            b["system"] = json!(m.system);
        }
        tools::prepare(&mut b)?
    } else {
        ensure!(
            b["tools"].is_null() || b["tools"].as_array().is_some_and(Vec::is_empty),
            "tools require a chat endpoint"
        );
        None
    };
    ensure!(
        b["images"].is_null() || b["images"].as_array().is_some_and(Vec::is_empty),
        "image input is not supported"
    );
    ensure!(
        b["think"].is_null() || b["think"] == false,
        "separate reasoning output is not supported"
    );
    ensure!(
        b["logprobs"].is_null() || b["logprobs"] == false,
        "logprobs are not supported"
    );
    if kind.chat() {
        ensure!(
            b["messages"].is_array() || (kind.native() && b["messages"].is_null()),
            "messages must be an array"
        );
        ensure!(
            kind.native() || b["messages"].as_array().is_some_and(|m| !m.is_empty()),
            "messages cannot be empty"
        );
        ensure!(
            b["prompt"].is_null() && b["raw"] != true,
            "unexpected prompt or raw on chat request"
        );
    } else {
        ensure!(
            b["prompt"].is_null() || b["prompt"].is_string(),
            "prompt must be a string"
        );
        ensure!(
            b["messages"].is_null(),
            "use the chat endpoint for messages"
        );
    }
    let mut rx = if let Some(epoch) = shared {
        app.engine.submit_shared(m, weights, b, epoch)?
    } else {
        app.engine.submit(m, weights, b, false)?
    };
    let mut wire = Wire::new(kind, name, include_usage);
    wire.shared_billing = shared.is_some();
    if let Some(tools) = tool_mode {
        let (reply, metrics) = tools.collect(rx).await?;
        return Ok(wire.tool_response(reply, metrics, stream));
    }
    if stream {
        let first = next(&mut rx).await?;
        return Ok(wire.streaming(first, rx));
    }
    let mut text = String::new();
    loop {
        match next(&mut rx).await? {
            Event::Text(s) => text.push_str(&s),
            Event::Done(metrics) => return Ok(json(wire.full(&text, metrics))),
            Event::Error(e) => bail!("{e}"),
        }
    }
}

async fn next(rx: &mut Output) -> Result<Event> {
    match rx.recv().await.context("inference interrupted")? {
        Event::Error(e) => bail!("{e}"),
        v => Ok(v),
    }
}

fn embeddings(path: &str, name: &str, mut v: Value, as_bytes: bool) -> Value {
    let count = &v["prompt_eval_count"];
    match path {
        "/api/embeddings" => json!({"embedding":v["embeddings"][0]}),
        "/v1/embeddings" => {
            let data: Vec<_> = v["embeddings"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(i, item)| {
                    let value = if as_bytes {
                        let bytes: Vec<u8> = item
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_f64)
                            .flat_map(|x| (x as f32).to_le_bytes())
                            .collect();
                        json!(STANDARD.encode(bytes))
                    } else {
                        item.clone()
                    };
                    json!({"object":"embedding","embedding":value,"index":i})
                })
                .collect();
            json!({"data":data,"model":name,"object":"list","usage":{"prompt_tokens":count,"total_tokens":count}})
        }
        _ => {
            v["model"] = json!(name);
            v
        }
    }
}
fn usage(v: &Value, shared_billing: bool) -> Value {
    let a = v["prompt_eval_count"].as_u64().unwrap_or(0);
    let b = v["eval_count"].as_u64().unwrap_or(0);
    let mut usage = json!({"prompt_tokens":a,"completion_tokens":b,"total_tokens":a+b});
    if shared_billing {
        // Every Engine generation creates a new inference context and decodes all
        // prompt tokens. Shared Worker supports only plain text; no separate audio,
        // reasoning, prediction or cached-input accounting is performed.
        usage["prompt_tokens_details"] = json!({"cached_tokens":0,"audio_tokens":0});
        usage["completion_tokens_details"] = json!({"reasoning_tokens":0,"audio_tokens":0,
            "accepted_prediction_tokens":0,"rejected_prediction_tokens":0});
    }
    usage
}

struct Wire {
    kind: Kind,
    name: String,
    id: String,
    created: i64,
    include_usage: bool,
    shared_billing: bool,
    extra: Option<StreamState>,
}
impl Wire {
    fn new(kind: Kind, name: &str, include_usage: bool) -> Self {
        static ID: AtomicU64 = AtomicU64::new(1);
        let now = OffsetDateTime::now_utc();
        let prefix = if kind.chat() { "chatcmpl" } else { "cmpl" };
        let extra = if let Kind::Other(k) = kind {
            Some(StreamState::new(k, name))
        } else {
            None
        };
        Self {
            kind,
            name: name.into(),
            id: format!(
                "{prefix}-{}-{}",
                crate::time_compat::timestamp_micros(now),
                ID.fetch_add(1, Ordering::Relaxed)
            ),
            created: now.unix_timestamp(),
            include_usage,
            shared_billing: false,
            extra,
        }
    }
    fn native(&self, text: &str, metrics: Option<Value>) -> Value {
        let done = metrics.is_some();
        let mut v = metrics.unwrap_or_else(|| json!({}));
        v["created_at"] = json!(crate::time_compat::rfc3339_nanos(OffsetDateTime::now_utc()));
        v["model"] = json!(self.name);
        v["done"] = json!(done);
        if self.kind.chat() {
            v["message"] = json!({"role":"assistant","content":text});
        } else {
            v["response"] = json!(text);
        }
        v
    }
    fn open(&self, choice: Option<Value>, stream: bool) -> Value {
        let object = match (self.kind.chat(), stream) {
            (true, true) => "chat.completion.chunk",
            (true, false) => "chat.completion",
            _ => "text_completion",
        };
        let choices: Vec<_> = choice.into_iter().collect();
        json!({"object":object,"id":self.id,"model":self.name,"created":self.created,"choices":choices})
    }
    fn full(&mut self, text: &str, metrics: Value) -> Value {
        if self.kind.native() {
            return self.native(text, Some(metrics));
        }
        if let Kind::Other(k) = self.kind {
            return compat::render(k, &self.name, text, &metrics);
        }
        let mut choice = json!({"index":0,"finish_reason":metrics["done_reason"],"logprobs":null});
        if self.kind.chat() {
            choice["message"] = json!({"role":"assistant","content":text});
        } else {
            choice["text"] = json!(text);
        }
        let mut v = self.open(Some(choice), false);
        v["usage"] = usage(&metrics, self.shared_billing);
        v
    }
    // Buffer constrained tool JSON until its syntax and function name are known.
    fn tool_response(&mut self, reply: Reply, mut metrics: Value, stream: bool) -> Response {
        let sse = !self.kind.native();
        let mut chunks = self.start();
        match reply {
            Reply::Answer(text) => {
                if !stream {
                    return json(self.full(&text, metrics));
                }
                chunks += &self.part(Event::Text(text));
            }
            Reply::Call { name, arguments } => {
                let id = format!("call_{}", self.id);
                let call = if sse {
                    metrics["done_reason"] = json!("tool_calls");
                    json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}})
                } else {
                    json!({"function":{"index":0,"name":name,"arguments":arguments}})
                };
                if !stream {
                    let mut v = self.full("", metrics);
                    let msg = if sse {
                        &mut v["choices"][0]["message"]
                    } else {
                        &mut v["message"]
                    };
                    msg["tool_calls"] = json!([call]);
                    return json(v);
                }
                if sse {
                    let mut delta = call;
                    delta["index"] = json!(0);
                    let frame = self.open(
                        Some(
                            json!({"index":0,"delta":{"tool_calls":[delta]},"finish_reason":null}),
                        ),
                        true,
                    );
                    chunks += &format!("data: {frame}\n\n");
                } else {
                    let mut v = self.native("", None);
                    v["message"]["tool_calls"] = json!([call]);
                    chunks += &format!("{v}\n");
                }
            }
        }
        chunks += &self.part(Event::Done(metrics));
        frames(sse, Body::from(chunks))
    }
    fn start(&mut self) -> String {
        if let Some(e) = &mut self.extra {
            return e.start();
        }
        if self.kind == Kind::OpenChat {
            let frame=self.open(Some(json!({"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null})),true);
            format!("data: {frame}\n\n")
        } else {
            String::new()
        }
    }
    fn part(&mut self, event: Event) -> String {
        if let Event::Error(error) = event {
            if let Some(e) = &mut self.extra {
                return e.error(&error);
            }
            if self.kind.native() {
                return format!("{}\n", json!({"error":error}));
            }
            return format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"error":{"message":error,"type":"server_error"}})
            );
        }
        let (text, metrics) = match event {
            Event::Text(s) => (s, None),
            Event::Done(m) => (String::new(), Some(m)),
            _ => unreachable!(),
        };
        if self.kind.native() {
            return format!("{}\n", self.native(&text, metrics));
        }
        if let Some(e) = &mut self.extra {
            return match metrics {
                Some(m) => e.finish(&m),
                None => e.delta(&text),
            };
        }
        let mut choice = json!({"index":0,"finish_reason":metrics.as_ref().map(|m|&m["done_reason"]),"logprobs":null});
        if self.kind.chat() {
            choice["delta"] = if metrics.is_none() {
                json!({"content":text})
            } else {
                json!({})
            };
        } else {
            choice["text"] = json!(text);
        }
        let mut v = self.open(Some(choice), true);
        if self.include_usage {
            v["usage"] = Value::Null;
        }
        let mut line = format!("data: {v}\n\n");
        if let Some(m) = metrics {
            if self.include_usage {
                let mut u = self.open(None, true);
                u["usage"] = usage(&m, self.shared_billing);
                line.push_str(&format!("data: {u}\n\n"));
            }
            line.push_str("data: [DONE]\n\n");
        }
        line
    }
    fn streaming(mut self, first: Event, mut rx: Output) -> Response {
        let sse = !self.kind.native();
        let s = async_stream::stream! {
            let start=self.start();
            if !start.is_empty(){yield Ok::<_,Infallible>(start);}
            let mut event=first;
            loop{
                let done=!matches!(event,Event::Text(_));
                yield Ok(self.part(event));
                if done{break;}
                event=rx.recv().await.unwrap_or_else(||Event::Error("inference interrupted".into()));
            }
        };
        frames(sse, Body::from_stream(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sse_openai() {
        let mut w = Wire::new(Kind::OpenChat, "demo", true);
        let line = w.start()
            + &w.part(Event::Text("测试\n".into()))
            + &w.part(Event::Done(
                json!({"done_reason":"stop","eval_count":2,"prompt_eval_count":4}),
            ));
        let records: Vec<_> = line
            .split("\n\n")
            .filter_map(|s| s.strip_prefix("data: "))
            .collect();
        assert_eq!(records.last().unwrap(), &"[DONE]");
        let v: Vec<Value> = records[..4]
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(v[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(v[1]["choices"][0]["delta"]["content"], "测试\n");
        assert_eq!(v[2]["choices"][0]["finish_reason"], "stop");
        assert_eq!(v[3]["usage"]["total_tokens"], 6);
    }
    #[test]
    fn shared_worker_exact_metering_schema_in_json_and_sse() {
        let metrics = json!({"done_reason":"stop","eval_count":2,"prompt_eval_count":4});
        let mut w = Wire::new(Kind::OpenChat, "demo", true);
        let local = w.full("ok", metrics.clone());
        assert!(local["usage"].get("prompt_tokens_details").is_none());
        w.shared_billing = true;
        let full = w.full("ok", metrics.clone());
        let expected = json!({"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,
            "prompt_tokens_details":{"cached_tokens":0,"audio_tokens":0},
            "completion_tokens_details":{"reasoning_tokens":0,"audio_tokens":0,
                "accepted_prediction_tokens":0,"rejected_prediction_tokens":0}});
        assert_eq!(full["usage"], expected);
        let records = w.part(Event::Done(metrics));
        let usage: Vec<_> = records
            .split("\n\n")
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|v| v.get("usage").filter(|u| !u.is_null()).cloned())
            .collect();
        assert_eq!(usage, vec![expected]);
        assert!(records.ends_with("data: [DONE]\n\n"));
    }

    #[test]
    fn native_stream() {
        let mut w = Wire::new(Kind::Generate, "demo", false);
        let chunk = w.part(Event::Text("one\ntwo".into()));
        assert_eq!(chunk.lines().count(), 1);
        let v: Value = serde_json::from_str(&chunk).unwrap();
        assert_eq!(v["response"], "one\ntwo");
        assert_eq!(v["done"], false);
    }
}
