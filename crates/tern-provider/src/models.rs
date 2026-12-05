//! Dynamic model listing for OpenAI-compatible `/models` endpoints.
//!
//! Supports the standard `{"data":[...]}` envelope (including OpenRouter
//! pricing, context length and architecture metadata) as well as Pollinations'
//! bare JSON array shape.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::ACCEPT;
use serde::Deserialize;
use serde_json::Value;

use crate::deepseek::{DEFAULT_DEEPSEEK_BASE_URL, DeepSeekClient, read_limited};
use crate::types::{ApiError, ProviderError, default_model_capabilities};

/// One model advertised by a provider's `/models` endpoint.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RemoteModel {
    pub id: String,
    pub name: String,
    pub context_length: usize,
    /// USD per 1M prompt tokens.
    pub prompt_per_m: f64,
    /// USD per 1M completion tokens.
    pub output_per_m: f64,
    pub has_pricing: bool,
    pub is_free: bool,
    pub supports_vision: bool,
}

/// Optional interface implemented by providers that can list available models
/// dynamically (OpenRouter, OpenAI, Groq, Ollama, etc.).
#[async_trait]
pub trait ModelLister: Send + Sync {
    async fn list_models(&self) -> Result<Vec<RemoteModel>, ProviderError>;
}

#[async_trait]
impl ModelLister for DeepSeekClient {
    async fn list_models(&self) -> Result<Vec<RemoteModel>, ProviderError> {
        fetch_models(self).await
    }
}

impl DeepSeekClient {
    /// Fetches the available models from the provider's `/models` endpoint.
    ///
    /// This is the inherent convenience form of [`fetch_models`].
    pub async fn list_models(&self) -> Result<Vec<RemoteModel>, ProviderError> {
        fetch_models(self).await
    }

    pub(crate) fn models_endpoint(&self) -> String {
        let base = if self.base_url.is_empty() {
            DEFAULT_DEEPSEEK_BASE_URL
        } else {
            &self.base_url
        };
        let trimmed = base.trim_end_matches('/');
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("pollinations.ai")
            && let Some(index) = lower.find("/openai")
            && index > 0
        {
            return format!("{}/models", &trimmed[..index]);
        }
        format!("{trimmed}/models")
    }
}

/// Strips whitespace, control characters, ANSI escape sequences, and
/// non-ASCII characters from an API key so HTTP clients never reject the
/// `Authorization` header (for example after a Windows terminal paste).
pub fn sanitize_header_token(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut stripped = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b && index + 1 < bytes.len() && bytes[index + 1] == b'[' {
            let mut cursor = index + 2;
            while cursor < bytes.len() && (bytes[cursor].is_ascii_digit() || bytes[cursor] == b';')
            {
                cursor += 1;
            }
            if cursor < bytes.len() {
                index = cursor + 1;
                continue;
            }
        }
        stripped.push(bytes[index]);
        index += 1;
    }

    stripped
        .into_iter()
        .filter(|byte| (0x21..=0x7e).contains(byte))
        .map(char::from)
        .collect()
}

/// Fetches the available models from the provider's OpenAI-compatible
/// `GET /models` endpoint (including OpenRouter pricing, context length, and
/// free-tier metadata when present).
pub async fn fetch_models(client: &DeepSeekClient) -> Result<Vec<RemoteModel>, ProviderError> {
    let http = client.http_client_for(Some(Duration::from_secs(12)))?;
    let request = client.apply_headers(
        http.get(client.models_endpoint())
            .header(ACCEPT, "application/json"),
        true,
    );
    let mut response = request
        .send()
        .await
        .map_err(|err| ProviderError::Request(format!("fetch models: {err}")))?;
    let status = response.status().as_u16();
    let body = read_limited(&mut response, 8 << 20)
        .await
        .map_err(|err| ProviderError::Request(format!("read models response: {err}")))?;

    if status >= 400 {
        return Err(ProviderError::Api(ApiError {
            status_code: status,
            message: String::from_utf8_lossy(&body).trim().to_string(),
            error_type: String::new(),
            retryable: false,
            provider: client.provider_name.clone(),
            context_too_long: false,
            retry_after: None,
        }));
    }

    // Pollinations /models returns a bare JSON array of {name, description, vision}.
    if body.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'[') {
        let entries: Vec<PollinationsEntry> = serde_json::from_slice(&body)
            .map_err(|err| ProviderError::Decode(format!("decode models array: {err}")))?;
        let mut models = Vec::with_capacity(entries.len());
        let mut seen = std::collections::HashSet::new();
        for entry in entries {
            let id = entry.name.trim().to_string();
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            let caps = default_model_capabilities(&id);
            models.push(RemoteModel {
                id,
                name: entry.description.trim().to_string(),
                context_length: caps.context_window,
                prompt_per_m: 0.0,
                output_per_m: 0.0,
                has_pricing: true,
                is_free: true,
                supports_vision: entry.vision || caps.supports_vision,
            });
        }
        return Ok(models);
    }

    #[derive(Deserialize)]
    struct Payload {
        #[serde(default)]
        data: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        #[serde(default)]
        id: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        context_length: usize,
        #[serde(default)]
        pricing: Option<Pricing>,
        #[serde(default)]
        architecture: Option<Architecture>,
    }
    #[derive(Deserialize)]
    struct Pricing {
        #[serde(default)]
        prompt: Option<Value>,
        #[serde(default)]
        completion: Option<Value>,
    }
    #[derive(Deserialize)]
    struct Architecture {
        #[serde(default)]
        modality: String,
        #[serde(default)]
        input_modalities: Vec<String>,
    }
    #[derive(Deserialize)]
    struct PollinationsEntry {
        #[serde(default)]
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        vision: bool,
    }

    let payload: Payload = serde_json::from_slice(&body)
        .map_err(|err| ProviderError::Decode(format!("decode models response: {err}")))?;

    let mut models = Vec::with_capacity(payload.data.len());
    let mut seen = std::collections::HashSet::new();
    for entry in payload.data {
        let id = entry.id.trim().to_string();
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }

        let mut model = RemoteModel {
            id: id.clone(),
            name: entry.name.trim().to_string(),
            context_length: entry.context_length,
            ..RemoteModel::default()
        };
        if model.context_length == 0 {
            model.context_length = default_model_capabilities(&id).context_window;
        }

        // Vision detection from architecture metadata or model-family heuristics.
        if let Some(architecture) = &entry.architecture {
            if architecture.modality.to_ascii_lowercase().contains("image") {
                model.supports_vision = true;
            }
            if architecture
                .input_modalities
                .iter()
                .any(|modality| modality.trim().eq_ignore_ascii_case("image"))
            {
                model.supports_vision = true;
            }
        }
        if !model.supports_vision {
            model.supports_vision = default_model_capabilities(&id).supports_vision;
        }

        // OpenRouter and compatible APIs report per-token USD prices as
        // strings (for example "0.000003" or "0"). Convert to per-1M USD.
        if let Some(pricing) = &entry.pricing {
            let prompt_tokens = parse_flexible_float(pricing.prompt.as_ref());
            let completion_tokens = parse_flexible_float(pricing.completion.as_ref());
            if prompt_tokens.is_some() || completion_tokens.is_some() {
                let prompt_tokens = prompt_tokens.unwrap_or(0.0);
                let completion_tokens = completion_tokens.unwrap_or(0.0);
                model.has_pricing = true;
                model.prompt_per_m = prompt_tokens * 1_000_000.0;
                model.output_per_m = completion_tokens * 1_000_000.0;
                if prompt_tokens == 0.0 && completion_tokens == 0.0 {
                    model.is_free = true;
                }
            }
        }
        if id.to_ascii_lowercase().ends_with(":free") {
            model.is_free = true;
            model.has_pricing = true;
            model.prompt_per_m = 0.0;
            model.output_per_m = 0.0;
        }
        models.push(model);
    }
    Ok(models)
}

fn parse_flexible_float(raw: Option<&Value>) -> Option<f64> {
    let value = raw?;
    let text = match value {
        Value::Null => return None,
        Value::Number(number) => return number.as_f64(),
        Value::String(text) => text.trim().trim_matches('"').trim().to_string(),
        other => other.to_string(),
    };
    if text.is_empty() {
        return None;
    }
    text.parse::<f64>().ok()
}

/// Returns a curated starter list of models for a provider preset before or if
/// `GET /models` is unavailable.
pub fn fallback_models_for_provider(provider_name: &str) -> Vec<RemoteModel> {
    let model = |id: &str, context: usize| RemoteModel {
        id: id.to_string(),
        context_length: context,
        ..RemoteModel::default()
    };
    let free = |id: &str, context: usize, vision: bool| RemoteModel {
        id: id.to_string(),
        context_length: context,
        has_pricing: true,
        is_free: true,
        supports_vision: vision,
        ..RemoteModel::default()
    };
    let named = |id: &str, name: &str, context: usize, vision: bool| RemoteModel {
        id: id.to_string(),
        name: name.to_string(),
        context_length: context,
        has_pricing: true,
        is_free: true,
        supports_vision: vision,
        ..RemoteModel::default()
    };

    match provider_name.trim().to_ascii_lowercase().as_str() {
        "deepseek" => vec![
            RemoteModel {
                id: "deepseek-flash".into(),
                name: "DeepSeek V4.1 Flash".into(),
                context_length: 1_000_000,
                prompt_per_m: 0.30,
                output_per_m: 0.50,
                has_pricing: true,
                supports_vision: true,
                ..RemoteModel::default()
            },
            RemoteModel {
                id: "deepseek-v4-pro".into(),
                name: "DeepSeek V4 Pro".into(),
                context_length: 1_000_000,
                prompt_per_m: 1.50,
                output_per_m: 2.64,
                has_pricing: true,
                supports_vision: true,
                ..RemoteModel::default()
            },
            RemoteModel {
                id: "deepseek-chat".into(),
                name: "DeepSeek Chat".into(),
                context_length: 128_000,
                prompt_per_m: 0.27,
                output_per_m: 1.10,
                has_pricing: true,
                ..RemoteModel::default()
            },
            RemoteModel {
                id: "deepseek-reasoner".into(),
                name: "DeepSeek Reasoner".into(),
                context_length: 128_000,
                prompt_per_m: 0.55,
                output_per_m: 2.19,
                has_pricing: true,
                ..RemoteModel::default()
            },
        ],
        "gemini" => vec![
            named(
                "gemini-2.5-flash",
                "Gemini 2.5 Flash (free tier)",
                1_048_576,
                true,
            ),
            named(
                "gemini-2.5-pro",
                "Gemini 2.5 Pro (free tier)",
                1_048_576,
                true,
            ),
            named(
                "gemini-2.5-flash-lite",
                "Gemini 2.5 Flash-Lite (free tier)",
                1_048_576,
                true,
            ),
        ],
        "openrouter" => vec![
            free("deepseek/deepseek-r1:free", 163_840, false),
            free("deepseek/deepseek-chat-v3-0324:free", 163_840, false),
            free("qwen/qwen3-coder:free", 262_144, false),
            free("google/gemini-2.0-flash-exp:free", 1_048_576, true),
            free("meta-llama/llama-3.3-70b-instruct:free", 131_072, false),
            RemoteModel {
                id: "anthropic/claude-sonnet-4".into(),
                context_length: 200_000,
                prompt_per_m: 3.0,
                output_per_m: 15.0,
                has_pricing: true,
                supports_vision: true,
                ..RemoteModel::default()
            },
            RemoteModel {
                id: "openai/gpt-4.1".into(),
                context_length: 1_047_576,
                prompt_per_m: 2.0,
                output_per_m: 8.0,
                has_pricing: true,
                supports_vision: true,
                ..RemoteModel::default()
            },
            RemoteModel {
                id: "google/gemini-2.5-pro".into(),
                context_length: 1_048_576,
                prompt_per_m: 1.25,
                output_per_m: 10.0,
                has_pricing: true,
                supports_vision: true,
                ..RemoteModel::default()
            },
        ],
        "openai" => vec![
            RemoteModel {
                supports_vision: true,
                ..model("gpt-4.1", 1_047_576)
            },
            RemoteModel {
                supports_vision: true,
                ..model("gpt-4.1-mini", 1_047_576)
            },
            RemoteModel {
                supports_vision: true,
                ..model("o3", 200_000)
            },
            RemoteModel {
                supports_vision: true,
                ..model("o4-mini", 200_000)
            },
        ],
        "groq" => vec![
            model("llama-3.3-70b-versatile", 131_072),
            model("deepseek-r1-distill-llama-70b", 131_072),
            model("qwen-qwq-32b", 131_072),
        ],
        "xai" => vec![model("grok-3", 131_072), model("grok-3-mini", 131_072)],
        "mistral" => vec![
            model("mistral-large-latest", 131_072),
            model("codestral-latest", 262_144),
        ],
        "together" => vec![
            model("meta-llama/Llama-3.3-70B-Instruct-Turbo", 131_072),
            model("deepseek-ai/DeepSeek-V3", 131_072),
        ],
        "claude" | "anthropic" => vec![
            RemoteModel {
                supports_vision: true,
                ..model("claude-sonnet-4-5", 200_000)
            },
            RemoteModel {
                supports_vision: true,
                ..model("claude-opus-4-1", 200_000)
            },
            RemoteModel {
                supports_vision: true,
                ..model("claude-haiku-4-5", 200_000)
            },
        ],
        "ollama" => vec![
            free("qwen2.5-coder:14b", 32_768, false),
            free("deepseek-r1:14b", 65_536, false),
        ],
        "lmstudio" => vec![free("local-model", 32_768, false)],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestRequest, TestResponse, TestServer};
    use std::sync::Mutex;

    fn captured_requests() -> (
        std::sync::Arc<Mutex<Vec<TestRequest>>>,
        impl Fn(TestRequest) -> TestResponse + Send + Sync + 'static,
    ) {
        let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let handler = move |request: TestRequest| {
            captured.lock().unwrap().push(request);
            TestResponse::json(
                r#"{
                    "data": [
                        {
                            "id": "deepseek/deepseek-r1:free",
                            "name": "DeepSeek R1 (free)",
                            "context_length": 163840,
                            "pricing": {"prompt": "0", "completion": "0"},
                            "architecture": {"modality": "text->text"}
                        },
                        {
                            "id": "anthropic/claude-sonnet-4",
                            "name": "Claude Sonnet 4",
                            "context_length": 200000,
                            "pricing": {"prompt": "0.000003", "completion": "0.000015"},
                            "architecture": {"modality": "text+image->text"}
                        },
                        {
                            "id": "google/gemma-3-27b-it",
                            "context_length": 131072,
                            "pricing": {"prompt": "0", "completion": "0"}
                        }
                    ]
                }"#,
            )
        };
        (requests, handler)
    }

    #[tokio::test]
    async fn lists_openrouter_models_with_pricing_and_free_detection() {
        let (requests, handler) = captured_requests();
        let server = TestServer::spawn(handler).await;
        let client = DeepSeekClient::new_openai_compat(
            "openrouter",
            format!("{}/v1", server.base_url()),
            "sk-or-test",
            vec![
                (
                    "HTTP-Referer".to_string(),
                    "https://tern.disgusting.work".to_string(),
                ),
                ("X-Title".to_string(), "tern".to_string()),
            ],
        );

        let models = fetch_models(&client).await.expect("fetch models");
        {
            let requests = requests.lock().unwrap();
            let request = requests.first().expect("request recorded");
            assert_eq!(request.path, "/v1/models");
            assert_eq!(request.header("authorization"), Some("Bearer sk-or-test"));
            assert_eq!(
                request.header("http-referer"),
                Some("https://tern.disgusting.work")
            );
            assert_eq!(request.header("x-title"), Some("tern"));
        }

        assert_eq!(models.len(), 3);
        assert!(models[0].is_free);
        assert_eq!(models[0].prompt_per_m, 0.0);
        assert_eq!(models[0].context_length, 163_840);

        assert!(!models[1].is_free);
        assert!(models[1].has_pricing);
        assert!(
            (models[1].prompt_per_m - 3.0).abs() < 0.01,
            "{:?}",
            models[1]
        );
        assert!((models[1].output_per_m - 15.0).abs() < 0.01);
        assert!(models[1].supports_vision);

        assert!(models[2].is_free);
        assert_eq!(models[2].prompt_per_m, 0.0);
        assert!(models[2].name.is_empty());
        assert_eq!(models[2].context_length, 131_072);
    }

    #[tokio::test]
    async fn lists_pollinations_array_shape() {
        let server = TestServer::spawn(move |_request: TestRequest| {
            TestResponse::json(
                r#"[
                    {"name": "openai", "description": "OpenAI (free)", "vision": true},
                    {"name": "mistral", "description": "Mistral"},
                    {"name": "openai", "description": "duplicate"}
                ]"#,
            )
        })
        .await;
        let client = DeepSeekClient::new_openai_compat(
            "free",
            format!("{}/openai", server.base_url()),
            "",
            std::iter::empty(),
        );
        let models = fetch_models(&client).await.expect("fetch models");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "openai");
        assert_eq!(models[0].name, "OpenAI (free)");
        assert!(models[0].is_free);
        assert!(models[0].supports_vision);
        assert!(models[0].has_pricing);
        assert_eq!(models[1].id, "mistral");
        assert!(!models[1].supports_vision);
    }

    #[tokio::test]
    async fn reports_models_api_errors() {
        let server = TestServer::spawn(move |_request: TestRequest| {
            TestResponse::new(401, "invalid api key")
        })
        .await;
        let client = DeepSeekClient::new_openai_compat(
            "openrouter",
            server.base_url(),
            "bad",
            std::iter::empty(),
        );
        let error = fetch_models(&client).await.expect_err("must fail");
        match error {
            ProviderError::Api(api) => {
                assert_eq!(api.status_code, 401);
                assert_eq!(api.message, "invalid api key");
                assert_eq!(api.provider, "openrouter");
                assert!(!api.retryable);
            }
            other => panic!("expected API error, got {other:?}"),
        }
    }

    #[test]
    fn sanitizes_windows_paste_artifacts() {
        let dirty = "\u{feff}\x1b[200~ sk-or-v1-abc123\r\n\x00\x1b[201~ ";
        assert_eq!(sanitize_header_token(dirty), "sk-or-v1-abc123");
        assert_eq!(sanitize_header_token("sk-key\n"), "sk-key");
        assert_eq!(sanitize_header_token("   "), "");
        assert_eq!(sanitize_header_token("\x1b[31mred\x1b[0m"), "red");
    }

    #[tokio::test]
    async fn sends_sanitized_authorization_header() {
        let auth = std::sync::Arc::new(Mutex::new(Vec::new()));
        let captured = auth.clone();
        let server = TestServer::spawn(move |request: TestRequest| {
            captured
                .lock()
                .unwrap()
                .push(request.header("authorization").unwrap_or("").to_string());
            TestResponse::json(r#"{"data":[]}"#)
        })
        .await;

        let dirty = "\u{feff}\x1b[200~ sk-or-v1-abc123\r\n\x00\x1b[201~ ";
        let client = DeepSeekClient::new_openai_compat(
            "openrouter",
            format!("{}/v1", server.base_url()),
            dirty,
            std::iter::empty(),
        );
        let models = fetch_models(&client).await.expect("fetch models");
        assert!(models.is_empty());
        assert_eq!(auth.lock().unwrap().as_slice(), ["Bearer sk-or-v1-abc123"]);
    }

    #[tokio::test]
    async fn deduplicates_model_ids() {
        let server = TestServer::spawn(move |_request: TestRequest| {
            TestResponse::json(
                r#"{"data":[
                    {"id":"a","context_length":10},
                    {"id":"a","context_length":20},
                    {"id":"b"}
                ]}"#,
            )
        })
        .await;
        let client = DeepSeekClient::new_openai_compat(
            "openrouter",
            server.base_url(),
            "k",
            std::iter::empty(),
        );
        let models = fetch_models(&client).await.expect("fetch models");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].context_length, 10);
        assert_eq!(
            models[1].context_length,
            crate::types::DEFAULT_CONTEXT_WINDOW
        );
    }

    #[test]
    fn models_endpoint_variants() {
        let client = DeepSeekClient::default();
        assert_eq!(client.models_endpoint(), "https://api.deepseek.com/models");
        let client = DeepSeekClient::default().with_base_url("https://api.openai.com/v1/");
        assert_eq!(client.models_endpoint(), "https://api.openai.com/v1/models");
        let client = DeepSeekClient::default().with_base_url("https://text.pollinations.ai/openai");
        assert_eq!(
            client.models_endpoint(),
            "https://text.pollinations.ai/models"
        );
    }

    #[test]
    fn fallback_model_lists_cover_presets() {
        assert_eq!(fallback_models_for_provider("deepseek").len(), 4);
        assert_eq!(fallback_models_for_provider("gemini").len(), 3);
        assert_eq!(fallback_models_for_provider("openrouter").len(), 8);
        assert_eq!(fallback_models_for_provider("OPENAI").len(), 4);
        assert_eq!(fallback_models_for_provider(" groq ").len(), 3);
        assert_eq!(fallback_models_for_provider("xai").len(), 2);
        assert_eq!(fallback_models_for_provider("mistral").len(), 2);
        assert_eq!(fallback_models_for_provider("together").len(), 2);
        assert_eq!(fallback_models_for_provider("ollama").len(), 2);
        assert_eq!(fallback_models_for_provider("lmstudio").len(), 1);
        assert_eq!(fallback_models_for_provider("claude").len(), 3);
        assert_eq!(fallback_models_for_provider("anthropic").len(), 3);
        assert!(fallback_models_for_provider("nope").is_empty());

        let claude = fallback_models_for_provider("claude");
        assert_eq!(claude[0].id, "claude-sonnet-4-5");
        assert!(claude[0].supports_vision);

        let openai = fallback_models_for_provider("openai");
        assert_eq!(openai[0].id, "gpt-4.1");
        assert!(openai[0].supports_vision);
        assert!(!openai[0].has_pricing);
        let ollama = fallback_models_for_provider("ollama");
        assert!(ollama[0].is_free && ollama[0].has_pricing);
    }

    #[test]
    fn parse_flexible_float_accepts_strings_and_numbers() {
        let value = |raw: &str| serde_json::from_str::<Value>(raw).unwrap();
        assert_eq!(
            parse_flexible_float(Some(&value(r#""0.000003""#))),
            Some(0.000003)
        );
        assert_eq!(parse_flexible_float(Some(&value("0"))), Some(0.0));
        assert_eq!(parse_flexible_float(Some(&value(r#"" ""#))), None);
        assert_eq!(parse_flexible_float(Some(&value("null"))), None);
        assert_eq!(parse_flexible_float(Some(&value(r#""abc""#))), None);
        assert_eq!(parse_flexible_float(None), None);
    }

    #[test]
    fn no_auth_header_for_blank_key() {
        let client =
            DeepSeekClient::new_openai_compat("openai", "http://x", "", std::iter::empty());
        assert_eq!(client.auth_token(), None);
    }
}
