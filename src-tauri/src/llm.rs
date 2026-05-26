use crate::db::ChatMessage;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum LlmProvider {
    OpenAi,
    OpenRouter,
    Gemini,
    Antigravity,
    CodexOAuth,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct LlmConfig {
    pub provider: LlmProvider,
    #[serde(default)]
    pub openai_key: String,
    #[serde(default)]
    pub openrouter_key: String,
    #[serde(default)]
    pub gemini_key: String,
    #[serde(default)]
    pub antigravity_key: String,
    #[serde(default)]
    pub codex_access_token: String,
    #[serde(default)]
    pub codex_refresh_token: String,
    #[serde(default)]
    pub codex_expires_at: i64,
    #[serde(default)]
    pub codex_account_id: String,
    #[serde(default)]
    pub last_workspace_path: String,
    pub model: String,
}

#[derive(Serialize, Deserialize)]
struct OpenAiMessage {
    role: String,
    content: String,
}

#[derive(Serialize)]
struct OpenAiRequest {
    model: String,
    messages: Vec<OpenAiMessage>,
    temperature: f32,
}

#[derive(Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessage,
}

#[derive(Deserialize)]
struct OpenAiResponse {
    choices: Vec<OpenAiChoice>,
    usage: Option<LlmUsage>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct LlmUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub content: String,
    pub usage: LlmUsage,
}

// Gemini specific models JSON
#[derive(Serialize, Deserialize)]
struct GeminiPart {
    text: String,
}

#[derive(Serialize, Deserialize)]
struct GeminiContent {
    role: String,
    parts: Vec<GeminiPart>,
}

#[derive(Serialize)]
struct GeminiSystemInstruction {
    parts: Vec<GeminiPart>,
}

#[derive(Serialize)]
struct GeminiRequest {
    contents: Vec<GeminiContent>,
    #[serde(rename = "systemInstruction")]
    system_instruction: Option<GeminiSystemInstruction>,
}

#[derive(Deserialize)]
struct GeminiCandidate {
    content: GeminiContent,
}

#[derive(Deserialize)]
struct GeminiResponse {
    candidates: Option<Vec<GeminiCandidate>>,
    #[serde(rename = "usageMetadata")]
    usage_metadata: Option<GeminiUsageMetadata>,
}

#[derive(Deserialize)]
struct GeminiUsageMetadata {
    #[serde(rename = "promptTokenCount")]
    prompt_token_count: Option<u32>,
    #[serde(rename = "candidatesTokenCount")]
    candidates_token_count: Option<u32>,
    #[serde(rename = "totalTokenCount")]
    total_token_count: Option<u32>,
}

pub fn estimate_tokens(text: &str) -> u32 {
    if text.trim().is_empty() {
        return 0;
    }

    ((text.chars().count() as f32) / 4.0).ceil() as u32
}

fn estimated_input_tokens(system_prompt: &str, user_prompt: &str, history: &[ChatMessage]) -> u32 {
    let history_tokens: u32 = history
        .iter()
        .map(|message| estimate_tokens(&message.content))
        .sum();

    estimate_tokens(system_prompt)
        .saturating_add(estimate_tokens(user_prompt))
        .saturating_add(history_tokens)
}

fn usage_with_fallback(
    usage: Option<LlmUsage>,
    system_prompt: &str,
    user_prompt: &str,
    history: &[ChatMessage],
    content: &str,
) -> LlmUsage {
    let prompt_fallback = estimated_input_tokens(system_prompt, user_prompt, history);
    let completion_fallback = estimate_tokens(content);

    let mut resolved = usage.unwrap_or_default();
    if resolved.prompt_tokens == 0 {
        resolved.prompt_tokens = prompt_fallback;
    }
    if resolved.completion_tokens == 0 {
        resolved.completion_tokens = completion_fallback;
    }
    if resolved.total_tokens == 0 {
        resolved.total_tokens = resolved
            .prompt_tokens
            .saturating_add(resolved.completion_tokens);
    }
    resolved
}

fn current_unix_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

async fn response_body_lossy(
    response: reqwest::Response,
    error_prefix: &str,
) -> Result<String, String> {
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("{}: {}", error_prefix, e))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Deserialize)]
struct CodexTokenResponse {
    access_token: String,
}

async fn refresh_codex_access_token(config: &LlmConfig) -> Result<String, String> {
    if config.codex_refresh_token.is_empty() {
        return Err(
            "ChatGPT Codex session expired. Connect ChatGPT again in settings.".to_string(),
        );
    }

    let client = reqwest::Client::new();
    let response = client
        .post("https://auth.openai.com/oauth/token")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", "app_EMoamEEZ73f0CkXaXp7hrann"),
            ("refresh_token", config.codex_refresh_token.as_str()),
        ])
        .send()
        .await
        .map_err(|e| format!("Failed to refresh ChatGPT Codex token: {}", e))?;

    if !response.status().is_success() {
        let err_text = response.text().await.unwrap_or_default();
        return Err(format!("ChatGPT Codex token refresh failed: {}", err_text));
    }

    let token: CodexTokenResponse = response
        .json()
        .await
        .map_err(|e| format!("Failed to parse ChatGPT Codex refresh response: {}", e))?;

    Ok(token.access_token)
}

async fn resolve_codex_access_token(config: &LlmConfig) -> Result<String, String> {
    if config.codex_access_token.is_empty() {
        return Err(
            "ChatGPT is not connected. Open settings and connect ChatGPT Codex OAuth.".to_string(),
        );
    }

    if config.codex_expires_at > current_unix_ts() + 60 {
        return Ok(config.codex_access_token.clone());
    }

    refresh_codex_access_token(config).await
}

fn response_text_from_value(value: &Value) -> Option<String> {
    if let Some(text) = value.get("output_text").and_then(Value::as_str) {
        return Some(text.to_string());
    }

    if let Some(choice_text) = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
    {
        return Some(choice_text.to_string());
    }

    let mut parts = Vec::new();
    collect_response_text_parts(value, &mut parts);

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn collect_response_text_parts(value: &Value, parts: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(text) = map.get("output_text").and_then(Value::as_str) {
                if !text.trim().is_empty() {
                    parts.push(text.to_string());
                    return;
                }
            }

            for key in ["text", "content", "delta"] {
                if let Some(text) = map.get(key).and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        parts.push(text.to_string());
                    }
                }
            }

            for key in [
                "response", "item", "message", "part", "output", "content", "choices", "delta",
            ] {
                if let Some(next) = map.get(key) {
                    collect_response_text_parts(next, parts);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_response_text_parts(item, parts);
            }
        }
        _ => {}
    }
}

fn response_usage_from_value(value: &Value) -> Option<LlmUsage> {
    let usage = value.get("usage")?;
    let prompt_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default() as u32;
    let completion_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default() as u32;
    let total_tokens = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens) as u64)
        as u32;

    Some(LlmUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
    })
}

fn codex_error_from_value(value: &Value) -> Option<String> {
    let error = value.get("error").or_else(|| {
        value
            .get("response")
            .and_then(|response| response.get("error"))
    })?;

    if let Some(message) = error.as_str() {
        return Some(message.to_string());
    }

    error
        .get("message")
        .or_else(|| error.get("detail"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| Some(error.to_string()))
}

fn sse_events(text: &str) -> Vec<(String, String)> {
    let mut events = Vec::new();
    let mut event_name = String::new();
    let mut data_lines: Vec<String> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if !data_lines.is_empty() {
                events.push((event_name.clone(), data_lines.join("\n")));
                event_name.clear();
                data_lines.clear();
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("event:") {
            event_name = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim_start().to_string());
        }
    }

    if !data_lines.is_empty() {
        events.push((event_name, data_lines.join("\n")));
    }

    events
}

fn codex_stream_response_from_text(text: &str) -> Result<(String, Option<LlmUsage>), String> {
    let trimmed = text.trim();

    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("Failed to parse ChatGPT Codex JSON response: {}", e))?;
        if let Some(error) = codex_error_from_value(&value) {
            return Err(error);
        }
        let content = response_text_from_value(&value)
            .ok_or_else(|| "ChatGPT Codex returned an empty response.".to_string())?;
        return Ok((content, response_usage_from_value(&value)));
    }

    let mut content = String::new();
    let mut usage = None;
    let mut final_value: Option<Value> = None;
    let mut last_value: Option<Value> = None;
    let mut last_non_empty_text: Option<String> = None;
    let mut event_types: Vec<String> = Vec::new();

    for (event_name, data) in sse_events(trimmed) {
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }

        let value: Value = serde_json::from_str(data)
            .map_err(|e| format!("Failed to parse ChatGPT Codex stream event: {}", e))?;
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event_name.as_str());
        if !event_type.is_empty() {
            event_types.push(event_type.to_string());
        }
        let is_error_event = event_type.contains("error") || event_type.ends_with(".failed");

        if is_error_event {
            if let Some(error) = codex_error_from_value(&value) {
                return Err(error);
            }
        }

        if event_type.ends_with(".delta") || event_name.ends_with(".delta") {
            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                content.push_str(delta);
            } else if let Some(delta_text) = response_text_from_value(&value) {
                content.push_str(&delta_text);
            }
        } else if let Some(text) = response_text_from_value(&value) {
            if !text.trim().is_empty() {
                last_non_empty_text = Some(text);
            }
        }

        if let Some(response) = value.get("response") {
            if event_type == "response.completed" || event_name == "response.completed" {
                final_value = Some(response.clone());
            }
            if usage.is_none() {
                usage = response_usage_from_value(response);
            }
        }

        if usage.is_none() {
            usage = response_usage_from_value(&value);
        }
        last_value = Some(value);
    }

    if content.trim().is_empty() {
        if let Some(value) = final_value.as_ref().or(last_value.as_ref()) {
            content = response_text_from_value(value).unwrap_or_default();
        }
        if content.trim().is_empty() {
            content = last_non_empty_text.unwrap_or_default();
        }
    }

    if content.trim().is_empty() {
        let event_summary = if event_types.is_empty() {
            "no parseable SSE events".to_string()
        } else {
            event_types.join(", ")
        };
        Err(format!(
            "ChatGPT Codex returned an empty streamed response. Stream event types: {}",
            event_summary
        ))
    } else {
        Ok((content, usage))
    }
}

fn codex_instructions(system_prompt: &str) -> String {
    let trimmed = system_prompt.trim();
    if trimmed.is_empty() {
        "You are CodeMyCode, a coding agent that helps inspect, modify, and explain the selected workspace.".to_string()
    } else {
        trimmed.to_string()
    }
}

fn codex_input_items(user_prompt: &str, history: Vec<ChatMessage>) -> Vec<Value> {
    let mut input = Vec::new();

    for msg in history {
        let role = if msg.sender == "user" {
            "user"
        } else {
            "assistant"
        };
        let content_type = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        input.push(json!({
            "role": role,
            "content": [{ "type": content_type, "text": msg.content }]
        }));
    }

    input.push(json!({
        "role": "user",
        "content": [{ "type": "input_text", "text": user_prompt }]
    }));

    input
}

fn codex_request_body(
    model: String,
    system_prompt: &str,
    user_prompt: &str,
    history: Vec<ChatMessage>,
    stream: bool,
) -> Value {
    json!({
        "model": model,
        "instructions": codex_instructions(system_prompt),
        "input": codex_input_items(user_prompt, history),
        "stream": stream,
        "store": false,
    })
}

pub async fn call_llm(
    system_prompt: &str,
    user_prompt: &str,
    history: Vec<ChatMessage>,
    config: &LlmConfig,
) -> Result<LlmResponse, String> {
    let client = reqwest::Client::new();
    let history_for_usage = history.clone();

    let resolved_provider = config.provider.clone();
    let resolved_model = config.model.clone();

    match resolved_provider {
        LlmProvider::OpenAi | LlmProvider::OpenRouter => {
            let (url, auth_token) = match resolved_provider {
                LlmProvider::OpenAi => {
                    ("https://api.openai.com/v1/chat/completions", &config.openai_key)
                }
                LlmProvider::OpenRouter => {
                    ("https://openrouter.ai/api/v1/chat/completions", &config.openrouter_key)
                }
                _ => unreachable!(),
            };

            if auth_token.is_empty() {
                return Err("API key is empty for the selected provider.".to_string());
            }

            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {}", auth_token))
                    .map_err(|_| "Invalid authorization token format")?,
            );

            // OpenRouter extra headers
            if let LlmProvider::OpenRouter = resolved_provider {
                headers.insert("HTTP-Referer", HeaderValue::from_static("http://localhost:1420"));
                headers.insert("X-Title", HeaderValue::from_static("CodeMyCode"));
            }

            let mut messages = Vec::new();
            messages.push(OpenAiMessage {
                role: "system".to_string(),
                content: system_prompt.to_string(),
            });

            for msg in history {
                let role = if msg.sender == "user" { "user" } else { "assistant" };
                messages.push(OpenAiMessage {
                    role: role.to_string(),
                    content: msg.content.clone(),
                });
            }

            messages.push(OpenAiMessage {
                role: "user".to_string(),
                content: user_prompt.to_string(),
            });

            let req_body = OpenAiRequest {
                model: resolved_model,
                messages,
                temperature: 0.2,
            };

            let response = client
                .post(url)
                .headers(headers)
                .json(&req_body)
                .send()
                .await
                .map_err(|e| format!("Failed to send request to LLM: {}", e))?;

            if !response.status().is_success() {
                let err_text = response.text().await.unwrap_or_default();
                return Err(format!("LLM Provider returned error status: {}", err_text));
            }

            let res_json: OpenAiResponse = response
                .json()
                .await
                .map_err(|e| format!("Failed to parse LLM JSON: {}", e))?;

            if let Some(choice) = res_json.choices.first() {
                let content = choice.message.content.clone();
                let usage = usage_with_fallback(
                    res_json.usage,
                    system_prompt,
                    user_prompt,
                    &history_for_usage,
                    &content,
                );
                Ok(LlmResponse { content, usage })
            } else {
                Err("Empty choice list returned from LLM".to_string())
            }
        }

        LlmProvider::Gemini => {
            if config.gemini_key.is_empty() {
                return Err("Google Gemini API key is empty.".to_string());
            }

            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
                resolved_model, config.gemini_key
            );

            let mut contents = Vec::new();

            // Map history
            for msg in history {
                let role = if msg.sender == "user" { "user" } else { "model" };
                contents.push(GeminiContent {
                    role: role.to_string(),
                    parts: vec![GeminiPart { text: msg.content.clone() }],
                });
            }

            // Append current prompt
            contents.push(GeminiContent {
                role: "user".to_string(),
                parts: vec![GeminiPart { text: user_prompt.to_string() }],
            });

            let system_instruction = if !system_prompt.is_empty() {
                Some(GeminiSystemInstruction {
                    parts: vec![GeminiPart { text: system_prompt.to_string() }],
                })
            } else {
                None
            };

            let req_body = GeminiRequest {
                contents,
                system_instruction,
            };

            let response = client
                .post(&url)
                .header(CONTENT_TYPE, "application/json")
                .json(&req_body)
                .send()
                .await
                .map_err(|e| format!("Failed to connect to Google Gemini: {}", e))?;

            if !response.status().is_success() {
                let err_text = response.text().await.unwrap_or_default();
                return Err(format!("Gemini API returned error: {}", err_text));
            }

            let res_json: GeminiResponse = response
                .json()
                .await
                .map_err(|e| format!("Failed to parse Gemini response: {}", e))?;

            if let Some(candidates) = res_json.candidates {
                if let Some(candidate) = candidates.first() {
                    if let Some(part) = candidate.content.parts.first() {
                        let content = part.text.clone();
                        let provider_usage = res_json.usage_metadata.map(|usage| {
                            let prompt_tokens = usage.prompt_token_count.unwrap_or_default();
                            let completion_tokens = usage.candidates_token_count.unwrap_or_default();
                            let total_tokens = usage.total_token_count
                                .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));

                            LlmUsage {
                                prompt_tokens,
                                completion_tokens,
                                total_tokens,
                            }
                        });
                        let usage = usage_with_fallback(
                            provider_usage,
                            system_prompt,
                            user_prompt,
                            &history_for_usage,
                            &content,
                        );
                        return Ok(LlmResponse { content, usage });
                    }
                }
            }
            Err("Empty response from Google Gemini API".to_string())
        }

        LlmProvider::CodexOAuth => {
            let codex_client = reqwest::Client::builder()
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .build()
                .map_err(|e| format!("Failed to initialize ChatGPT Codex HTTP client: {}", e))?;
            let access_token = resolve_codex_access_token(config).await?;
            let model = if resolved_model.trim().is_empty() {
                "gpt-5.3-codex".to_string()
            } else {
                resolved_model
            };

            let req_body =
                codex_request_body(model.clone(), system_prompt, user_prompt, history.clone(), true);

            let mut request = codex_client
                .post("https://chatgpt.com/backend-api/codex/responses")
                .bearer_auth(&access_token)
                .header(CONTENT_TYPE, "application/json")
                .header("Accept", "text/event-stream")
                .header(ACCEPT_ENCODING, "identity")
                .header("originator", "codemycode")
                .header("User-Agent", "CodeMyCode");

            if !config.codex_account_id.trim().is_empty() {
                request = request.header("ChatGPT-Account-Id", config.codex_account_id.trim());
            }

            let response = request
                .json(&req_body)
                .send()
                .await
                .map_err(|e| format!("Failed to connect to ChatGPT Codex: {}", e))?;

            if !response.status().is_success() {
                let err_text = response_body_lossy(response, "Failed to read ChatGPT Codex error body")
                    .await
                    .unwrap_or_default();
                return Err(format!("ChatGPT Codex returned error: {}", err_text));
            }

            let stream_text =
                response_body_lossy(response, "Failed to read ChatGPT Codex stream").await?;
            let (content, provider_usage) = match codex_stream_response_from_text(&stream_text) {
                Ok(parsed) => parsed,
                Err(stream_err) if stream_err.contains("empty streamed response") => {
                    let fallback_body =
                        codex_request_body(model, system_prompt, user_prompt, history, false);
                    let mut fallback_request = codex_client
                        .post("https://chatgpt.com/backend-api/codex/responses")
                        .bearer_auth(&access_token)
                        .header(CONTENT_TYPE, "application/json")
                        .header("Accept", "application/json")
                        .header(ACCEPT_ENCODING, "identity")
                        .header("originator", "codemycode")
                        .header("User-Agent", "CodeMyCode");

                    if !config.codex_account_id.trim().is_empty() {
                        fallback_request = fallback_request
                            .header("ChatGPT-Account-Id", config.codex_account_id.trim());
                    }

                    let fallback_response = fallback_request
                        .json(&fallback_body)
                        .send()
                        .await
                        .map_err(|e| format!("Failed to retry ChatGPT Codex without stream: {}", e))?;

                    if !fallback_response.status().is_success() {
                        let err_text = response_body_lossy(
                            fallback_response,
                            "Failed to read ChatGPT Codex retry error body",
                        )
                        .await
                        .unwrap_or_default();
                        return Err(format!(
                            "{}; non-stream retry returned error: {}",
                            stream_err, err_text
                        ));
                    }

                    let fallback_text = response_body_lossy(
                        fallback_response,
                        "Failed to read ChatGPT Codex retry response",
                    )
                    .await?;
                    codex_stream_response_from_text(&fallback_text).map_err(|fallback_err| {
                        format!(
                            "{}; non-stream retry also failed: {}",
                            stream_err, fallback_err
                        )
                    })?
                }
                Err(err) => return Err(err),
            };
            let usage = usage_with_fallback(
                provider_usage,
                system_prompt,
                user_prompt,
                &history_for_usage,
                &content,
            );

            Ok(LlmResponse { content, usage })
        }

        LlmProvider::Antigravity => Err(
            "Antigravity provider is not implemented yet. Choose OpenAI Platform, OpenRouter, Gemini, or ChatGPT Codex OAuth.".to_string()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{codex_request_body, codex_stream_response_from_text};
    use crate::db::ChatMessage;

    fn message(sender: &str, content: &str) -> ChatMessage {
        ChatMessage {
            id: None,
            chat_id: "chat-a".to_string(),
            turn_id: Some(1),
            sender: sender.to_string(),
            content: content.to_string(),
            timestamp: "now".to_string(),
        }
    }

    #[test]
    fn codex_oauth_body_uses_required_instructions_field() {
        let body = codex_request_body(
            "gpt-5.3-codex".to_string(),
            "system rules",
            "current task",
            vec![
                message("user", "previous prompt"),
                message("ceo", "previous answer"),
            ],
            true,
        );

        assert_eq!(body["instructions"], "system rules");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["input"].as_array().unwrap().len(), 3);
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(body["input"][1]["role"], "assistant");
        assert_eq!(body["input"][1]["content"][0]["type"], "output_text");
        assert_ne!(body["input"][0]["role"], "system");
    }

    #[test]
    fn codex_oauth_body_has_fallback_instructions() {
        let body = codex_request_body("gpt-5.3-codex".to_string(), "   ", "task", Vec::new(), true);

        assert!(body["instructions"]
            .as_str()
            .unwrap()
            .contains("CodeMyCode"));
        assert_eq!(body["store"], false);
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn codex_oauth_body_can_disable_streaming() {
        let body = codex_request_body(
            "gpt-5.3-codex".to_string(),
            "system rules",
            "task",
            Vec::new(),
            false,
        );

        assert_eq!(body["stream"], false);
    }

    #[test]
    fn codex_oauth_stream_parses_delta_events_and_usage() {
        let stream = r#"event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":"hello "}

event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":"world"}

event: response.completed
data: {"type":"response.completed","response":{"usage":{"input_tokens":7,"output_tokens":2,"total_tokens":9},"output":[{"content":[{"text":"ignored fallback"}]}]}}

data: [DONE]
"#;

        let (content, usage) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "hello world");
        let usage = usage.unwrap();
        assert_eq!(usage.prompt_tokens, 7);
        assert_eq!(usage.completion_tokens, 2);
        assert_eq!(usage.total_tokens, 9);
    }

    #[test]
    fn codex_oauth_stream_reads_object_delta_text() {
        let stream = r#"event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":{"text":"object delta"}}

data: [DONE]
"#;

        let (content, _) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "object delta");
    }

    #[test]
    fn codex_oauth_stream_falls_back_to_completed_response_text() {
        let stream = r#"event: response.completed
data: {"type":"response.completed","response":{"output":[{"content":[{"text":"final response"}]}]}}
"#;

        let (content, _) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "final response");
    }

    #[test]
    fn codex_oauth_stream_reads_output_item_done_text() {
        let stream = r#"event: response.output_item.done
data: {"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"item response"}]}}

event: response.completed
data: {"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":2,"total_tokens":7},"output":[]}}

data: [DONE]
"#;

        let (content, usage) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "item response");
        assert_eq!(usage.unwrap().total_tokens, 7);
    }

    #[test]
    fn codex_oauth_stream_reads_output_text_done_text() {
        let stream = r#"event: response.output_text.done
data: {"type":"response.output_text.done","text":"done response"}

data: [DONE]
"#;

        let (content, _) = codex_stream_response_from_text(stream).unwrap();

        assert_eq!(content, "done response");
    }

    #[test]
    fn codex_oauth_stream_reports_error_event() {
        let stream = r#"event: response.failed
data: {"type":"response.failed","response":{"error":{"message":"bad request"}}}
"#;

        let err = codex_stream_response_from_text(stream).unwrap_err();

        assert_eq!(err, "bad request");
    }
}
