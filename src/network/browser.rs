//! Tern accepts *any* browser block in the window. Only operate on the PiPs
//! opened by this worker, while they are still attached to our pane.
use super::{Answer, Outcome, Tern, Worker};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    Open { url: String },
    Snapshot { block: u64 },
    Screenshot { block: u64 },
    Act { block: u64, action: String, r#ref: String, text: Option<String> },
    Close { block: u64 },
}

fn command(tern: &Tern, operation: Value) -> Result<Value, String> {
    let output = tern(&["browser", &operation.to_string(), "--timeout", "12"])
        .map_err(|_| "Tern browser command failed or timed out")?;
    let mut reply: Value = serde_json::from_str(&output).map_err(|_| "Invalid Tern browser response")?;
    reply.get_mut("ok").map(Value::take).ok_or_else(|| "Tern browser request failed".into())
}

fn web(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !host.is_empty()
        && !host.contains('@')
        && !url.contains('\\')
        && url.len() <= 1024
        && url.bytes().all(|b| b.is_ascii_graphic())
}

fn address(tern: &Tern, owner: u64, block: u64) -> Result<String, String> {
    let reply = command(tern, json!({"op":"blocks"}))?;
    reply["blocks"]
        .as_array()
        .and_then(|list| list.iter().find(|page| page["block"] == block && page["owner"] == owner))
        .and_then(|page| page["url"].as_str())
        .filter(|url| web(url))
        .map(str::to_owned)
        .ok_or_else(|| "Preview closed, detached, or no longer on an HTTP(S) page".into())
}

impl Worker {
    pub(super) fn browser(&mut self, input: Option<&Value>) -> Outcome {
        let Some(tern) = &self.tern else { return super::not_in_tern() };
        let Some(owner) = self.asker_pane().and_then(|s| s.parse::<u64>().ok()) else { return super::not_in_tern() };
        let Some(request) = input.and_then(|v| serde_json::from_value::<Request>(v.clone()).ok()) else {
            return Outcome::failed("Invalid preview request".into());
        };
        let result = (|| -> Result<String, String> {
            let approve = |description: String| {
                let question = format!("Sandbox '{}' asks for a Tern browser action.\n\n{description}", self.sandbox);
                match (self.confirm)(&question) {
                    Answer::Allow => Ok(()),
                    Answer::Unavailable(why) => Err(why),
                    _ => Err("Browser action declined".into()),
                }
            };
            let (block, description, op) = match request {
                Request::Open { url } => {
                    if !web(&url) {
                        return Err("Supply an HTTP(S) URL without credentials".into());
                    }
                    approve(format!("Open {url} using Tern’s browser data for agent pages?"))?;
                    let reply = command(tern, json!({"op":"open","owner":owner,"url":url}))?;
                    let id = reply["block"].as_u64().ok_or("Missing browser block id")?;
                    self.previews.insert(id);
                    return Ok(json!({"block":id}).to_string());
                }
                Request::Snapshot { block } => (
                    block,
                    "Share the page structure and text".into(),
                    json!({"op":"snapshot","block":block,"nodes":400}),
                ),
                Request::Screenshot { block } => (
                    block,
                    "Share a screenshot".into(),
                    json!({"op":"capture","block":block,"format":"jpeg","quality":80}),
                ),
                Request::Close { block } => (block, "Close the preview".into(), json!({"op":"close","block":block})),
                Request::Act { block, action, r#ref: target, text } => {
                    if target.is_empty() || target.len() > 80 || !target.bytes().all(|b| b.is_ascii_graphic()) {
                        return Err("Use an element ref from a fresh snapshot".into());
                    }
                    let mut op = json!({"op":"act","block":block,"action":action,"ref":target});
                    let mut description = format!("{action} element {target}");
                    match (action.as_str(), text) {
                        ("click" | "check" | "uncheck" | "hover" | "scroll", None) => {}
                        ("fill" | "select", Some(value)) if value.len() <= 512 => {
                            description.push_str(&format!(" with {:?}", value));
                            op["text"] = Value::String(value);
                        }
                        _ => return Err("Unsupported preview action or invalid text".into()),
                    }
                    (block, description, op)
                }
            };
            if !self.previews.contains(&block) {
                return Err("Use a preview opened by this session".into());
            }
            let url = address(tern, owner, block)?;
            approve(format!("{description} in preview {block}?\n\n{url}"))?;
            if address(tern, owner, block)? != url {
                return Err("Preview changed while awaiting permission".into());
            }
            let closing = op["op"] == "close";
            let capture = op["op"] == "capture";
            let reading = op["op"] != "act";
            let result = command(tern, op)?;
            if closing {
                self.previews.remove(&block);
                return Ok("Preview closed".into());
            }
            if reading && (address(tern, owner, block)? != url || result["url"].as_str().is_some_and(|s| s != url)) {
                return Err("Preview changed during capture".into());
            }
            let output = if capture {
                result["data"].as_str().ok_or("Missing screenshot data")?.to_owned()
            } else {
                result.to_string()
            };
            if output.len() > 2 * 1024 * 1024 {
                return Err("Preview response exceeds 2 MiB".into());
            }
            Ok(output)
        })();
        match result {
            Ok(text) => Outcome::read("Tern browser action completed".into(), text),
            Err(why) => Outcome::failed(why),
        }
    }
}
