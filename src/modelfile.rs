//! Convert a Modelfile to the JSON fields of /api/create. Source paths are
//! resolved by the CLI only; parsing a request never reads server files.
use crate::store::Model;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::fmt::Write;

fn pair(input: &str) -> Result<(&str, &str)> {
    let (head, tail) = input
        .split_once(char::is_whitespace)
        .context("missing argument")?;
    ensure!(!tail.trim().is_empty(), "missing value after {head}");
    Ok((head, tail.trim_start()))
}

fn literal<'a>(
    input: &'a str,
    lines: &mut impl Iterator<Item = (usize, &'a str)>,
) -> Result<String> {
    if let Some(mut part) = input.strip_prefix("\"\"\"") {
        let mut result = String::new();
        loop {
            if let Some((end, rest)) = part.split_once("\"\"\"") {
                ensure!(rest.trim().is_empty(), "text after closing triple quotes");
                result.push_str(end);
                return Ok(result);
            }
            result.push_str(part);
            result.push('\n');
            part = lines.next().context("unterminated triple quotes")?.1;
        }
    }
    let value = input.trim_end();
    if value.starts_with('"') {
        ensure!(
            value.len() >= 2 && value.ends_with('"'),
            "unterminated quoted string"
        );
        // Accept literal backslashes in ordinary Modelfile paths.
        return Ok(
            serde_json::from_str(value).unwrap_or_else(|_| value[1..value.len() - 1].to_owned())
        );
    }
    Ok(value.to_owned())
}

pub(crate) fn set_parameter(options: &mut Value, name: &str, value: &str) -> Result<()> {
    let key = name.to_ascii_lowercase();
    if key == "stop" {
        ensure!(!value.is_empty(), "empty stop sequence");
        if options[&key].is_null() {
            options[&key] = json!([]);
        }
        options[&key]
            .as_array_mut()
            .context("stop must be an array")?
            .push(json!(value));
    } else {
        let parsed = match key.as_str() {
            "num_ctx" | "num_predict" | "top_k" | "seed" | "repeat_last_n" | "num_thread"
            | "num_gpu" | "num_batch" | "num_keep" | "mirostat" => {
                json!(
                    value
                        .parse::<i64>()
                        .with_context(|| format!("{name} requires an integer"))?
                )
            }
            "temperature" | "top_p" | "min_p" | "repeat_penalty" | "presence_penalty"
            | "frequency_penalty" | "typical_p" | "mirostat_tau" | "mirostat_eta" => {
                let n: f64 = value
                    .parse()
                    .with_context(|| format!("{name} requires a number"))?;
                ensure!(n.is_finite(), "{name} must be finite");
                json!(n)
            }
            _ => serde_json::from_str(value).unwrap_or_else(|_| json!(value)),
        };
        options[&key] = parsed;
    }
    Ok(())
}

pub fn parse(input: &str) -> Result<Value> {
    let mut fields = json!({});
    let mut messages = Vec::new();
    let mut lines = input.trim_start_matches('\u{feff}').lines().enumerate();
    while let Some((idx, raw)) = lines.next() {
        let line = raw.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut read = || -> Result<()> {
            let (command, arg) = pair(line)?;
            match command.to_ascii_lowercase().as_str() {
                "from" => {
                    ensure!(
                        fields["from"].is_null(),
                        "only single-file models are supported"
                    );
                    fields["from"] = json!(literal(arg, &mut lines)?);
                }
                "system" | "template" | "license" => {
                    let key = command.to_ascii_lowercase();
                    let value = literal(arg, &mut lines)?;
                    if key == "license" && fields[&key].is_string() {
                        fields[&key] = json!(format!(
                            "{}\n{value}",
                            fields[&key].as_str().unwrap_or_default()
                        ));
                    } else {
                        fields[&key] = json!(value);
                    }
                }
                "message" => {
                    let (role, content) = pair(arg)?;
                    let role = role.to_ascii_lowercase();
                    ensure!(
                        matches!(role.as_str(), "system" | "user" | "assistant"),
                        "invalid role {role}"
                    );
                    messages.push(json!({"role": role, "content": literal(content, &mut lines)?}));
                }
                "parameter" => {
                    let (key, val) = pair(arg)?;
                    set_parameter(&mut fields["parameters"], key, &literal(val, &mut lines)?)?;
                }
                _ => bail!("unsupported directive {command}"),
            }
            Ok(())
        };
        read().with_context(|| format!("Modelfile line {}", idx + 1))?;
    }
    ensure!(
        fields["from"]
            .as_str()
            .is_some_and(|x| !x.trim().is_empty()),
        "Modelfile requires FROM"
    );
    if !messages.is_empty() {
        fields["messages"] = json!(messages);
    }
    Ok(fields)
}

fn quoted(text: &str) -> String {
    if text.contains("\"\"\"") || text.ends_with('"') || text.contains('\r') {
        json!(text).to_string()
    } else {
        format!("\"\"\"{text}\"\"\"")
    }
}

/// A digest in FROM is reusable against the same server, including remotely.
/// Do not expose or assume a path on the machine running the server.
pub fn render(model: &Model) -> String {
    let mut out = format!("FROM {}\n", model.digest);
    for (key, value) in [
        ("TEMPLATE", &model.template),
        ("SYSTEM", &model.system),
        ("LICENSE", &model.license),
    ] {
        if !value.is_empty() {
            let _ = writeln!(out, "{key} {}", quoted(value));
        }
    }
    for (key, value) in model.parameters.as_object().into_iter().flatten() {
        if let Some(stops) = value.as_array().filter(|_| key == "stop") {
            for stop in stops {
                let _ = writeln!(out, "PARAMETER stop {stop}");
            }
        } else {
            let _ = writeln!(out, "PARAMETER {key} {value}");
        }
    }
    for msg in &model.messages {
        if let (Some(role), Some(text)) = (msg["role"].as_str(), msg["content"].as_str()) {
            let _ = writeln!(out, "MESSAGE {role} {}", quoted(text));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_preserves_multiline_content_and_stop_order() {
        let file = r#"
            # comment
            from "./my model.gguf"
            SYSTEM """First line
# a literal hash
中文 """
            MESSAGE user "hello there"
            MESSAGE assistant """line
two"""
            PARAMETER stop "<end>"
            PARAMETER stop "123"
            PARAMETER temperature .7
            PARAMETER num_predict -1
        "#;
        let parsed = parse(&file.replace('\n', "\r\n")).unwrap();
        assert_eq!(parsed["from"], "./my model.gguf");
        assert_eq!(parsed["system"], "First line\n# a literal hash\n中文 ");
        assert_eq!(parsed["messages"][1]["content"], "line\ntwo");
        assert_eq!(
            parsed["parameters"],
            json!({"stop":["<end>", "123"],"temperature":0.7,"num_predict":-1})
        );
    }

    #[test]
    fn parser_rejects_broken_and_unsupported_instructions() {
        for invalid in [
            "SYSTEM abc",
            "FROM ",
            "FROM a\nFROM b",
            "FROM a\nMESSAGE unknown text",
            "FROM a\nTEMPLATE \"\"\"unclosed",
            "FROM a\nPARAMETER num_ctx 0.3",
            "FROM a\nADAPTER file",
            "FROM a\nPARAMETER temperature NaN",
        ] {
            assert!(parse(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn round_trip_escaped_values() {
        let model = Model {
            digest: format!("sha256:{}", "a".repeat(64)),
            system: "line 1\nline 2 ends with \"".into(),
            template: "{{ .Prompt }}".into(),
            messages: vec![json!({"role":"user", "content":"quoted \"\"\"\ntext"})],
            parameters: json!({"stop":["\n","abc"],"num_ctx":4096}),
            ..Model::default()
        };
        let fields = parse(&render(&model)).unwrap();
        assert_eq!(fields["from"], model.digest);
        assert_eq!(fields["system"], model.system);
        assert_eq!(fields["messages"], json!(model.messages));
        assert_eq!(fields["parameters"], model.parameters);
    }
}
