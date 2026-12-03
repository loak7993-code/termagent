use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::providers::{
    gemini_contents, http_error, sse, ChatOutcome, ChatRequest, ProviderSpec,
};
use crate::types::{Delta, Usage};

pub async fn stream(
    spec: &ProviderSpec,
    req: &ChatRequest,
    cancel: &CancellationToken,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<ChatOutcome> {
    let body = payload(req);
    let url = format!("{}/interactions", spec.base_url);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| Error::Http(e.to_string()))?;
    
    let fut = client
        .post(url)
        .header("x-goog-api-key", &spec.api_key)
        .header("accept", "text/event-stream")
        .json(&body)
        .send();
        
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(Error::Cancelled),
        r = fut => r.map_err(|e| Error::Http(format!("request: {e}")))?,
    };
    
    if !resp.status().is_success() {
        return Err(http_error(resp).await);
    }

    let mut out = ChatOutcome::default();
    let mut failure: Option<Error> = None;

    let res = sse::read_sse(resp, cancel, |data| {
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return Ok(());
        };
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("gemini error")
                .to_string();
            failure = Some(Error::api(200, msg.clone()));
            return Err(Error::api(200, msg));
        }
        
        if let Some(u) = v.get("usage") {
            out.usage = Usage {
                input: u.get("total_input_tokens").and_then(Value::as_u64).unwrap_or(0),
                output: u.get("total_output_tokens").and_then(Value::as_u64).unwrap_or(0),
            };
        }
        
        if let Some(steps) = v.get("steps").and_then(Value::as_array) {
            for step in steps {
                if step.get("type").and_then(Value::as_str) == Some("thought") {
                    continue;
                }
                if let Some(content) = step.get("content").and_then(Value::as_array) {
                    for part in content {
                        if part.get("type").and_then(Value::as_str) == Some("text") {
                            if let Some(t) = part.get("text").and_then(Value::as_str) {
                                out.text.push_str(t);
                                on_delta(Delta {
                                    text: Some(t.to_string()),
                                    reasoning: None,
                                });
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    })
    .await;

    if let Err(e) = res {
        if matches!(e, Error::Cancelled) {
            return Err(e);
        }
        return Err(failure.unwrap_or(e));
    }
    Ok(out)
}

fn payload(req: &ChatRequest) -> Value {
    let (system, contents) = gemini_contents(&req.messages);
    
    let mut input_text = String::new();
    if let Some(contents_array) = contents.as_array() {
        for c in contents_array {
            if let Some(parts) = c.get("parts").and_then(Value::as_array) {
                for p in parts {
                    if let Some(text) = p.get("text").and_then(Value::as_str) {
                        input_text.push_str(text);
                        input_text.push('\n');
                    }
                }
            }
        }
    }

    let mut body = json!({
        "model": req.model,
        "input": input_text.trim(),
        "stream": true,
    });
    
    if !system.trim().is_empty() {
        body["system_instruction"] = json!({"text": system.trim_end()});
    }
    
    if req.reasoning && req.effort != Effort::Auto {
        let budget = req.effort.budget();
        body["generation_config"] = json!({"thinking_budget": budget});
    }
    
    body
}
