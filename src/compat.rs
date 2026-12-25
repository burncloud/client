//! Stateless, text-only adapters for OpenAI Responses and Anthropic Messages.
//! All generation still uses the local chat engine. No API keys are forwarded.
use crate::prompt;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use time::OffsetDateTime;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Extra {
    Responses,
    Messages,
}

fn conversation(kind: Extra, b: &Value) -> Result<Vec<Value>> {
    let mut messages = Vec::new();
    let input = match kind {
        Extra::Responses => {
            if !b["instructions"].is_null() {
                let system = b["instructions"]
                    .as_str()
                    .context("instructions must be a string")?;
                messages.push(json!({"role":"system","content":system}));
            }
            if let Some(user) = b["input"].as_str() {
                messages.push(json!({"role":"user","content":user}));
                return Ok(messages);
            }
            b["input"]
                .as_array()
                .context("input must be text or an array of messages")?
        }
        Extra::Messages => {
            if !b["system"].is_null() {
                messages.push(json!({"role":"system", "content":prompt::text(&b["system"])?}));
            }
            b["messages"]
                .as_array()
                .context("messages must be an array")?
        }
    };
    ensure!(!input.is_empty(), "supply at least one message");
    for item in input {
        ensure!(
            item["type"].is_null() || item["type"] == "message",
            "only text message items are supported"
        );
        ensure!(
            item["tool_calls"].is_null() && item["images"].is_null(),
            "only text messages are supported"
        );
        let role = item["role"]
            .as_str()
            .context("each message requires a role")?;
        match role {
            "user" | "assistant" => (),
            "system" | "developer" if kind == Extra::Responses => (),
            _ => bail!("unsupported message role: {role}"),
        }
        let text = prompt::text(&item["content"])?;
        messages.push(json!({"role":role,"content":text}));
    }
    Ok(messages)
}

fn responses_options(b: &Value, out: &mut Value) -> Result<()> {
    for key in [
        "previous_response_id",
        "conversation",
        "prompt",
        "top_logprobs",
    ] {
        ensure!(
            b[key].is_null(),
            "{key} is not supported by stateless text generation"
        );
    }
    for key in ["store", "background"] {
        ensure!(b[key].is_null() || b[key] == false, "{key} must be false");
    }
    if !b["reasoning"].is_null() {
        ensure!(
            b["reasoning"]["effort"] == "none" && b["reasoning"]["summary"].is_null(),
            "reasoning output is not supported"
        );
        out["think"] = json!(false);
    }
    if !b["think"].is_null() {
        ensure!(b["think"] == false, "reasoning output is not supported");
        out["think"] = json!(false);
    }
    if !b["truncation"].is_null() {
        ensure!(
            b["truncation"] == "auto" || b["truncation"] == "disabled",
            "truncation must be auto or disabled"
        );
    }
    out["truncate"] = json!(b["truncation"] == "auto");
    let format = &b["text"]["format"];
    if !format.is_null() {
        match format["type"].as_str() {
            Some("text") => (),
            Some("json_object") => out["format"] = json!("json"),
            Some("json_schema") => {
                ensure!(
                    format["schema"].is_object(),
                    "expected text.format.schema object"
                );
                out["format"] = format["schema"].clone();
            }
            _ => bail!("expected text.format.type text, json_object or json_schema"),
        }
    }
    Ok(())
}

fn anthropic_options(b: &Value, out: &mut Value) -> Result<()> {
    if !b["thinking"].is_null() {
        ensure!(
            b["thinking"]["type"] == "disabled",
            "extended thinking is not supported"
        );
        out["think"] = json!(false);
    }
    if !b["stop_sequences"].is_null() {
        ensure!(
            b["stop_sequences"]
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string)),
            "stop_sequences must be an array of strings"
        );
        out["options"]["stop"] = b["stop_sequences"].clone();
    }
    if !b["top_k"].is_null() {
        ensure!(b["top_k"].is_u64(), "top_k must be a non-negative integer");
        out["options"]["top_k"] = b["top_k"].clone();
    }
    let format = &b["output_config"]["format"];
    if !format.is_null() {
        ensure!(
            format["type"] == "json_schema" && format["schema"].is_object(),
            "expected output_config.format JSON schema"
        );
        out["format"] = format["schema"].clone();
    }
    Ok(())
}

/// Replace the input only after validation. In particular, fields such as
/// `raw` or `template` cannot leak through from a different API.
pub fn prepare(kind: Extra, body: &mut Value) -> Result<()> {
    ensure!(
        body["model"].as_str().is_some_and(|s| !s.trim().is_empty()),
        "model is required"
    );
    ensure!(
        body["tools"].is_null() || body["tools"].as_array().is_some_and(Vec::is_empty),
        "tools are not supported by this text-only endpoint"
    );
    let tool = &body["tool_choice"];
    ensure!(
        tool.is_null() || tool == "none" || tool == "auto" || tool["type"] == "none",
        "tool_choice is not supported"
    );
    ensure!(
        body["stream"].is_null() || body["stream"].is_boolean(),
        "stream must be a boolean"
    );
    let mut out = json!({
        "model":body["model"], "messages":conversation(kind,body)?,
        "options":{}, "stream":body["stream"]==true,"truncate":false,
    });
    for key in ["temperature", "top_p"] {
        if !body[key].is_null() {
            ensure!(body[key].is_number(), "{key} must be numeric");
            out["options"][key] = body[key].clone();
        }
    }
    let limit = match kind {
        Extra::Messages => {
            anthropic_options(body, &mut out)?;
            "max_tokens"
        }
        Extra::Responses => {
            responses_options(body, &mut out)?;
            "max_output_tokens"
        }
    };
    if kind == Extra::Messages || !body[limit].is_null() {
        ensure!(
            body[limit].as_u64().is_some_and(|n| n > 0),
            "{limit} must be a positive integer"
        );
        out["options"]["num_predict"] = body[limit].clone();
    }
    if !body["keep_alive"].is_null() {
        out["keep_alive"] = body["keep_alive"].clone();
    }
    *body = out;
    Ok(())
}

pub fn render(kind: Extra, model: &str, text: &str, metrics: &Value) -> Value {
    StreamState::new(kind, model).payload(text, Some(metrics))
}

pub struct StreamState {
    kind: Extra,
    model: String,
    message_id: String,
    response_id: String,
    created: i64,
    sequence: u64,
    text: String,
}

fn part(text: &str) -> Value {
    json!({"type":"output_text", "text":text, "annotations":[], "logprobs":[]})
}

impl StreamState {
    pub fn new(kind: Extra, model: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let now = OffsetDateTime::now_utc();
        let id = format!(
            "{:x}_{:x}",
            crate::time_compat::timestamp_micros(now),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        Self {
            kind,
            model: model.to_owned(),
            message_id: format!("msg_{id}"),
            response_id: format!("resp_{id}"),
            created: now.unix_timestamp(),
            sequence: 0,
            text: String::new(),
        }
    }

    /// Both API protocols use a consistent ID from the first event through
    /// completion. The initial event has no generated text or token counts.
    fn payload(&self, text: &str, metrics: Option<&Value>) -> Value {
        let finished = metrics.is_some();
        let stats = metrics.unwrap_or(&Value::Null);
        let clipped = stats["done_reason"] == "length";
        let input = stats["prompt_eval_count"].as_u64().unwrap_or(0);
        let output = stats["eval_count"].as_u64().unwrap_or(0);
        if self.kind == Extra::Messages {
            let stop = if !finished {
                None
            } else if clipped {
                Some("max_tokens")
            } else if stats["stop_sequence"].is_string() {
                Some("stop_sequence")
            } else {
                Some("end_turn")
            };
            return json!({
                "id":self.message_id,"type":"message","role":"assistant","model":self.model,
                "content":if finished {json!([{"type":"text","text":text}])}else{json!([])},
                "usage":{"input_tokens":input,"output_tokens":output},
                "stop_reason":stop,"stop_sequence":stats["stop_sequence"]
            });
        }
        let status = if !finished {
            "in_progress"
        } else if clipped {
            "incomplete"
        } else {
            "completed"
        };
        let mut result = json!({
            "id":self.response_id, "object":"response","created_at":self.created,"model":self.model,
            "status":status,"output":[],"error":null,"usage":null,"completed_at":null,
            "incomplete_details":null,"tools":[],"parallel_tool_calls":false,
            "tool_choice":"none","store":false,"previous_response_id":null,"metadata":{}
        });
        if finished {
            if clipped {
                result["incomplete_details"] = json!({"reason":"max_output_tokens"});
            } else {
                result["completed_at"] = json!(OffsetDateTime::now_utc().unix_timestamp());
            }
            result["output"] = json!([{
                "type":"message","id":self.message_id,"role":"assistant","status":status,"content":[part(text)]
            }]);
            result["usage"] = json!({
                "input_tokens":input,"output_tokens":output,"total_tokens":input.saturating_add(output),
                "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens_details":{"reasoning_tokens":0}
            });
        }
        result
    }

    fn frame(&mut self, event: &str, mut data: Value) -> String {
        data["type"] = json!(event);
        if self.kind == Extra::Responses {
            data["sequence_number"] = json!(self.sequence);
            self.sequence += 1;
        }
        format!("event: {event}\ndata: {data}\n\n")
    }

    pub fn start(&mut self) -> String {
        let initial = self.payload("", None);
        if self.kind == Extra::Messages {
            let mut frames = self.frame("message_start", json!({"message":initial}));
            frames += &self.frame(
                "content_block_start",
                json!({"index":0,"content_block":{"type":"text","text":""}}),
            );
            return frames;
        }
        let mut frames = self.frame("response.created", json!({"response":initial}));
        frames += &self.frame("response.in_progress", json!({"response":initial}));
        frames += &self.frame(
            "response.output_item.added",
            json!({
                "output_index":0, "item":{"type":"message","id":self.message_id,
                "role":"assistant","status":"in_progress","content":[]}
            }),
        );
        frames += &self.frame(
            "response.content_part.added",
            json!({
                "output_index":0, "content_index":0,"item_id":self.message_id,"part":part("")
            }),
        );
        frames
    }

    pub fn delta(&mut self, text: &str) -> String {
        if self.kind == Extra::Messages {
            return self.frame(
                "content_block_delta",
                json!({"index":0,"delta":{"type":"text_delta","text":text}}),
            );
        }
        self.text.push_str(text);
        self.frame("response.output_text.delta",json!({
            "output_index":0,"content_index":0,"item_id":self.message_id,"delta":text,"logprobs":[]
        }))
    }

    pub fn finish(&mut self, metrics: &Value) -> String {
        let result = self.payload(&self.text, Some(metrics));
        if self.kind == Extra::Messages {
            let mut frames = self.frame("content_block_stop", json!({"index":0}));
            // Tokenization completes inside the engine. Use the real cumulative
            // counts here, including prompt tokens unavailable at message_start.
            frames+=&self.frame("message_delta",json!({
                "delta":{"stop_reason":result["stop_reason"],"stop_sequence":result["stop_sequence"]},
                "usage":result["usage"]
            }));
            frames += &self.frame("message_stop", json!({}));
            return frames;
        }
        let item = &result["output"][0];
        let mut frames=self.frame("response.output_text.done",json!({
            "output_index":0,"content_index":0,"item_id":self.message_id,"text":self.text,"logprobs":[]
        }));
        frames+=&self.frame("response.content_part.done",json!({
            "output_index":0,"content_index":0,"item_id":self.message_id,"part":item["content"][0]
        }));
        frames += &self.frame(
            "response.output_item.done",
            json!({"output_index":0,"item":item}),
        );
        let terminal = if result["status"] == "completed" {
            "response.completed"
        } else {
            "response.incomplete"
        };
        frames += &self.frame(terminal, json!({"response":result}));
        frames
    }

    pub fn error(&mut self, message: &str) -> String {
        let fields = match self.kind {
            Extra::Messages => json!({"error":{"type":"api_error","message":message}}),
            Extra::Responses => json!({"code":"server_error","message":message,"param":null}),
        };
        self.frame("error", fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(wire: &str) -> Vec<Value> {
        wire.trim_end()
            .split("\n\n")
            .map(|event| {
                let (kind, line) = event.split_once('\n').unwrap();
                let value: Value =
                    serde_json::from_str(line.strip_prefix("data: ").unwrap()).unwrap();
                assert_eq!(kind.strip_prefix("event: ").unwrap(), value["type"]);
                value
            })
            .collect()
    }

    #[test]
    fn responses_request() {
        let mut b = json!({
            "model":"llama", "input":[{"role":"user","content":[{"type":"input_text","text":"Hi"}]}],
            "instructions":"be concise","store":false,"max_output_tokens":16,"temperature":0.25,
            "text":{"format":{"type":"json_schema","schema":{"type":"object"}}},
            "truncation":"auto","raw":true
        });
        prepare(Extra::Responses, &mut b).unwrap();
        assert_eq!(
            b,
            json!({
                "model":"llama", "messages":[{"role":"system","content":"be concise"},{"role":"user","content":"Hi"}],
                "stream":false,"truncate":true,"options":{"temperature":0.25,"num_predict":16},"format":{"type":"object"}
            })
        );
        let mut simple = json!({"model":"m","input":"hi"});
        prepare(Extra::Responses, &mut simple).unwrap();
        assert_eq!(simple["messages"][0]["content"], "hi");
        assert_eq!(simple["truncate"], false);
    }

    #[test]
    fn messages_request() {
        let mut b = json!({
            "model":"m","messages":[{"role":"user","content":"first"},{"role":"assistant","content":"past"},
            {"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}],
            "system":[{"type":"text","text":"sys"}],
            "stream":true,"max_tokens":12,"stop_sequences":["end"],"top_k":25
        });
        prepare(Extra::Messages, &mut b).unwrap();
        assert_eq!(b["messages"][0], json!({"role":"system","content":"sys"}));
        assert_eq!(b["messages"][3]["content"], "ab");
        assert_eq!(b["stream"], true);
        assert_eq!(
            b["options"],
            json!({"num_predict":12,"stop":["end"],"top_k":25})
        );
    }

    #[test]
    fn reject_non_text_requests_without_mutating_input() {
        for (kind, original) in [
            (
                Extra::Responses,
                json!({"model":"m","input":"hi","previous_response_id":"resp_a"}),
            ),
            (
                Extra::Responses,
                json!({"model":"m","input":"hi","store":true}),
            ),
            (
                Extra::Responses,
                json!({"model":"m","input":[{"type":"function_call"}]}),
            ),
            (
                Extra::Responses,
                json!({"model":"m","input":"hi","tools":[{"type":"web_search"}]}),
            ),
            (
                Extra::Messages,
                json!({"model":"m","max_tokens":10,"messages":[{"role":"user","content":[{"type":"image"}]}]}),
            ),
            (
                Extra::Messages,
                json!({"model":"m","messages":[{"role":"user","content":"hi"}]}),
            ),
        ] {
            let mut b = original.clone();
            assert!(prepare(kind, &mut b).is_err());
            assert_eq!(original, b);
        }
    }

    #[test]
    fn openai_stream_has_stable_ids_ordered_sequences_and_complete_text() {
        let stats = json!({"prompt_eval_count":10,"eval_count":3,"done_reason":"length"});
        let mut state = StreamState::new(Extra::Responses, "m");
        let wire =
            state.start() + &state.delta("a\n\n") + &state.delta("答") + &state.finish(&stats);
        let events = decode(&wire);
        assert_eq!(events.len(), 10);
        for (i, event) in events.iter().enumerate() {
            assert_eq!(event["sequence_number"], i);
        }
        assert_eq!(events[0]["type"], "response.created");
        assert_eq!(events[0]["response"]["id"], events[9]["response"]["id"]);
        assert_eq!(events[2]["item"]["id"], events[4]["item_id"]);
        assert_eq!(events[6]["text"], "a\n\n答");
        assert_eq!(events[8]["item"], events[9]["response"]["output"][0]);
        assert_eq!(events[9]["type"], "response.incomplete");
        assert_eq!(
            events[9]["response"]["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert_eq!(events[9]["response"]["usage"]["total_tokens"], 13);
        assert_eq!(
            events[9]["response"]["usage"]["input_tokens_details"]["cache_write_tokens"],
            0
        );
        let normal = render(
            Extra::Responses,
            "m",
            "answer",
            &json!({"done_reason":"stop"}),
        );
        assert_eq!(normal["status"], "completed");
        assert_eq!(normal["output"][0]["content"][0]["text"], "answer");
    }

    #[test]
    fn messages_stream_and_error_shapes() {
        let stats = json!({"prompt_eval_count":5,"eval_count":2,"done_reason":"stop"});
        let mut state = StreamState::new(Extra::Messages, "m");
        let events = decode(&(state.start() + &state.delta("你好") + &state.finish(&stats)));
        assert_eq!(events.len(), 6);
        assert_eq!(events[0]["type"], "message_start");
        assert_eq!(events[2]["delta"]["text"], "你好");
        assert_eq!(events[4]["delta"]["stop_reason"], "end_turn");
        assert_eq!(
            events[4]["usage"],
            json!({"input_tokens":5,"output_tokens":2})
        );
        assert_eq!(events[5]["type"], "message_stop");
        let normal = render(Extra::Messages, "m", "answer", &stats);
        assert_eq!(normal["content"][0]["text"], "answer");
        assert_eq!(normal["usage"], events[4]["usage"]);
        let failed = decode(&StreamState::new(Extra::Messages, "m").error("oops"));
        assert_eq!(failed[0]["error"]["message"], "oops");
    }
}
