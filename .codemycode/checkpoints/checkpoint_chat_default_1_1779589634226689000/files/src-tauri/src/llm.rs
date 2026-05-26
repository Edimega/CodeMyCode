use crate::db::ChatMessage;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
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
    if let Some(output) = value.get("output").and_then(Value::as_array) {
        for item in output {
            if let Some(content) = item.get("content").and_then(Value::as_array) {
                for block in content {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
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
            let access_token = resolve_codex_access_token(config).await?;
            let model = if resolved_model.trim().is_empty() {
                "gpt-5.3-codex".to_string()
            } else {
                resolved_model
            };

            let mut input = Vec::new();
            if !system_prompt.trim().is_empty() {
                input.push(json!({
                    "role": "system",
                    "content": [{ "type": "input_text", "text": system_prompt }]
                }));
            }

            for msg in history {
                let role = if msg.sender == "user" { "user" } else { "assistant" };
                input.push(json!({
                    "role": role,
                    "content": [{ "type": "input_text", "text": msg.content }]
                }));
            }

            input.push(json!({
                "role": "user",
                "content": [{ "type": "input_text", "text": user_prompt }]
            }));

            let response = client
                .post("https://chatgpt.com/backend-api/codex/responses")
                .bearer_auth(access_token)
                .header(CONTENT_TYPE, "application/json")
                .json(&json!({
                    "model": model,
                    "input": input,
                    "stream": false,
                }))
                .send()
                .await
                .map_err(|e| format!("Failed to connect to ChatGPT Codex: {}", e))?;

            if !response.status().is_success() {
                let err_text = response.text().await.unwrap_or_default();
                return Err(format!("ChatGPT Codex returned error: {}", err_text));
            }

            let value: Value = response
                .json()
                .await
                .map_err(|e| format!("Failed to parse ChatGPT Codex response: {}", e))?;
            let content = response_text_from_value(&value)
                .ok_or_else(|| "ChatGPT Codex returned an empty response.".to_string())?;
            let usage = usage_with_fallback(
                response_usage_from_value(&value),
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
