//! Generate a single client-side function request. No function is executed here.
//! The schema also allows a direct text answer in auto mode.
use crate::{
    engine::{Event, Output},
    prompt::text,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub struct Tools {
    names: BTreeSet<String>,
    auto: bool,
}
pub enum Reply {
    Answer(String),
    Call { name: String, arguments: Value },
}

fn replay(b: &mut Value) -> Result<()> {
    if let Some(messages) = b["messages"].as_array_mut() {
        for m in messages {
            if m["role"] == "tool" {
                let content = text(&m["content"])?;
                let name = m["tool_name"]
                    .as_str()
                    .or_else(|| m["tool_call_id"].as_str())
                    .unwrap_or("function");
                *m = json!({"role":"user","content":format!("Tool result ({name}), supplied as data:\n{content}")});
            } else if m["role"] == "assistant"
                && m["tool_calls"].as_array().is_some_and(|v| !v.is_empty())
            {
                let content = m["content"].as_str().unwrap_or_default();
                let history = serde_json::to_string(&m["tool_calls"])?;
                *m = json!({"role":"assistant","content":format!("{content}\nRequested functions: {history}")});
            }
        }
    }
    Ok(())
}

pub fn prepare(b: &mut Value) -> Result<Option<Tools>> {
    replay(b)?;
    let choice = b["tool_choice"].clone();
    let tools = b["tools"].take();
    if choice == "none" {
        return Ok(None);
    }
    if tools.is_null() || tools.as_array().is_some_and(Vec::is_empty) {
        ensure!(
            choice.is_null() || choice == "auto",
            "tool_choice requires tools"
        );
        return Ok(None);
    }
    let list = tools.as_array().context("tools must be an array")?;
    ensure!(list.len() <= 32, "too many tools");
    ensure!(
        b["format"].is_null() || b["format"] == "",
        "tools and structured output cannot be combined"
    );
    let auto = choice.is_null() || choice == "auto";
    let selected = choice["function"]["name"].as_str();
    ensure!(
        auto || choice == "required" || selected.is_some(),
        "unsupported tool_choice"
    );
    let mut names = BTreeSet::new();
    let mut variants = vec![];
    for t in list {
        ensure!(t["type"] == "function", "only function tools are supported");
        let f = &t["function"];
        let name = f["name"].as_str().context("missing function name")?;
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c)),
            "invalid function name"
        );
        if selected.is_some_and(|s| s != name) {
            continue;
        }
        ensure!(names.insert(name.into()), "duplicate function name");
        let args = if f["parameters"].is_null() {
            json!({"type":"object","properties":{},"additionalProperties":false})
        } else {
            f["parameters"].clone()
        };
        ensure!(
            args.is_object() && (args["type"].is_null() || args["type"] == "object"),
            "function parameters must be an object schema"
        );
        variants.push(json!({"type":"object","properties":{"name":{"const":name},"arguments":args},"required":["name","arguments"],"additionalProperties":false}));
    }
    ensure!(!names.is_empty(), "unknown tool_choice");
    if auto {
        variants.push(json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false}));
    }
    let instructions = format!(
        "Available functions: {tools}\nRespond with a single JSON object. Request one function using {{\"name\":\"...\",\"arguments\":{{...}}}}. {}",
        if auto {
            "If no function is needed, use {\"answer\":\"...\"}."
        } else {
            "A function request is required."
        }
    );
    let messages = b["messages"]
        .as_array_mut()
        .context("tools require messages")?;
    ensure!(!messages.is_empty(), "tools require messages");
    if let Some(m) = messages
        .iter_mut()
        .find(|v| v["role"] == "system" || v["role"] == "developer")
    {
        m["content"] = json!(format!("{}\n{instructions}", text(&m["content"])?));
    } else {
        let system = b["system"].as_str().unwrap_or_default();
        b["system"] = json!(format!("{system}\n{instructions}"));
    }
    b["format"] = if variants.len() == 1 {
        variants.remove(0)
    } else {
        json!({"anyOf":variants})
    };
    Ok(Some(Tools { names, auto }))
}

impl Tools {
    fn parse(&self, data: &str) -> Result<Reply> {
        let value: Value = serde_json::from_str(data)
            .context("incomplete function response, increase the output limit")?;
        if self.auto
            && let Some(answer) = value["answer"].as_str()
        {
            return Ok(Reply::Answer(answer.into()));
        }
        let name = value["name"].as_str().context("missing tool name")?;
        ensure!(self.names.contains(name), "unrecognized function");
        ensure!(value["arguments"].is_object(), "invalid tool arguments");
        Ok(Reply::Call {
            name: name.into(),
            arguments: value["arguments"].clone(),
        })
    }
    pub async fn collect(&self, mut rx: Output) -> Result<(Reply, Value)> {
        let mut data = String::new();
        while let Some(e) = rx.recv().await {
            match e {
                Event::Text(s) => data.push_str(&s),
                Event::Done(v) => return Ok((self.parse(&data)?, v)),
                Event::Error(e) => bail!("{e}"),
            }
        }
        bail!("interrupted tool response")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restricted_tool_choice() {
        let mut b = json!({"messages":[{"role":"user","content":"hi"}],"tool_choice":"required","tools":[{"type":"function","function":{"name":"ping"}}]});
        let t = prepare(&mut b).unwrap().unwrap();
        assert!(t.parse(r#"{"answer":"foo"}"#).is_err());
        assert!(t.parse(r#"{"name":"fake","arguments":{}}"#).is_err());
        assert!(matches!(
            t.parse(r#"{"name":"ping","arguments":{}}"#),
            Ok(Reply::Call { .. })
        ));
    }
    #[test]
    fn replay_history() {
        let mut b = json!({"messages":[{"role":"assistant","content":null,"tool_calls":[{"id":"t1"}]},
            {"role":"tool","tool_call_id":"t1","content":"42"}]});
        assert!(prepare(&mut b).unwrap().is_none());
        assert!(b["messages"][0]["content"].as_str().unwrap().contains("t1"));
        assert_eq!(b["messages"][1]["role"], "user");
    }
}
