use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};

use crate::config::normalize_model_name;
use crate::error::{GemseekError, Result};
use crate::types::{ChunkPayload, FileKind};

const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1";
const MAX_ATTEMPTS: usize = 5;

/// Result of a single Gemini embedding API call.
#[derive(Debug, Clone)]
pub struct EmbedResult {
    pub values: Vec<f32>,
    pub prompt_tokens: u64,
}

/// Async client for the Gemini `embedContent` REST endpoint.
#[derive(Clone)]
pub struct GeminiClient {
    http: reqwest::Client,
    api_key: String,
    model: String,
    dimensions: usize,
    base_url: String,
}

impl std::fmt::Debug for GeminiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiClient")
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field("dimensions", &self.dimensions)
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl GeminiClient {
    pub fn new(api_key: String, model: String, dimensions: usize) -> Result<Self> {
        let trimmed_key = api_key.trim().to_string();
        if trimmed_key.is_empty() {
            return Err(GemseekError::MissingApiKey);
        }
        let normalized_model = normalize_model_name(&model)?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()?;

        Ok(Self {
            http,
            api_key: trimmed_key,
            model: normalized_model,
            dimensions,
            base_url: DEFAULT_BASE_URL.to_string(),
        })
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    pub fn is_embedding_2(&self) -> bool {
        self.model.starts_with("gemini-embedding-2")
    }

    /// Generates an embedding for a local file chunk.
    pub async fn embed_document(
        &self,
        kind: FileKind,
        rel_path: &str,
        payload: &ChunkPayload,
    ) -> Result<EmbedResult> {
        let mut task_type = None;
        let mut title = None;

        let parts = match payload {
            ChunkPayload::Text(text) => {
                let formatted = format_document_text(&self.model, rel_path, text);
                if !self.is_embedding_2() {
                    task_type = Some("RETRIEVAL_DOCUMENT");
                    title = Some(rel_path);
                }
                vec![ApiPart::Text { text: formatted }]
            }
            ChunkPayload::InlineData { mime_type, data } => {
                if !self.is_embedding_2() {
                    return Err(GemseekError::InvalidConfig(format!(
                        "Model `{}` only supports text; `{}` ({kind}) requires `gemini-embedding-2`.",
                        self.model, rel_path
                    )));
                }
                let encoded = BASE64_STANDARD.encode(data);
                vec![ApiPart::InlineData {
                    inline_data: ApiInlineData {
                        mime_type: mime_type.as_str(),
                        data: encoded,
                    },
                }]
            }
        };

        let body = EmbedContentRequest {
            content: ApiContent { parts },
            task_type,
            title,
            output_dimensionality: self.dimensions,
        };

        self.send_embed(&body, false).await
    }

    /// Generates an embedding for a text, image, audio, video, or multimodal search query.
    pub async fn embed_query(
        &self,
        query: Option<&str>,
        media: &[(String, Vec<u8>)],
        kinds_filter: &[FileKind],
    ) -> Result<EmbedResult> {
        let clean_query = query.map(str::trim).filter(|s| !s.is_empty());
        if clean_query.is_none() && media.is_empty() {
            return Err(GemseekError::InvalidConfig(
                "Search query cannot be empty".to_string(),
            ));
        }

        let mut parts = Vec::new();
        let mut task_type = None;

        if !media.is_empty() {
            if !self.is_embedding_2() {
                return Err(GemseekError::InvalidConfig(format!(
                    "Multimodal media search requires `gemini-embedding-2`, not `{}`.",
                    self.model
                )));
            }
            if let Some(q) = clean_query {
                parts.push(ApiPart::Text {
                    text: q.to_string(),
                });
            }
            for (mime_type, data) in media {
                parts.push(ApiPart::InlineData {
                    inline_data: ApiInlineData {
                        mime_type: mime_type.as_str(),
                        data: BASE64_STANDARD.encode(data),
                    },
                });
            }
        } else if let Some(q) = clean_query {
            let formatted = format_query_text(&self.model, q, kinds_filter);
            if !self.is_embedding_2() {
                task_type = Some("RETRIEVAL_QUERY");
            }
            parts.push(ApiPart::Text { text: formatted });
        }

        let body = EmbedContentRequest {
            content: ApiContent { parts },
            task_type,
            title: None,
            output_dimensionality: self.dimensions,
        };

        self.send_embed(&body, true).await
    }

    async fn send_embed(
        &self,
        body: &EmbedContentRequest<'_>,
        retry_short_429: bool,
    ) -> Result<EmbedResult> {
        let url = format!("{}/models/{}:embedContent", self.base_url, self.model);

        for attempt in 0..MAX_ATTEMPTS {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            let key_header = HeaderValue::from_str(&self.api_key).map_err(|_| {
                GemseekError::InvalidConfig("API key contains invalid header characters".into())
            })?;
            headers.insert("x-goog-api-key", key_header);

            let resp = match self
                .http
                .post(&url)
                .headers(headers)
                .json(body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    if attempt + 1 < MAX_ATTEMPTS
                        && (err.is_timeout() || err.is_connect() || err.is_request())
                    {
                        tokio::time::sleep(backoff_delay(attempt, None)).await;
                        continue;
                    }
                    let scrubbed = scrub_secret(&err.to_string(), &self.api_key);
                    return Err(GemseekError::Runtime(format!(
                        "HTTP request failed: {scrubbed}"
                    )));
                }
            };

            let status = resp.status().as_u16();
            let resp_headers = resp.headers().clone();
            let retry_after = parse_retry_after(&resp_headers);

            if resp.status().is_success() {
                let parsed: EmbedContentResponse = resp.json().await?;
                let mut values = parsed.embedding.values;
                if values.is_empty() {
                    return Err(GemseekError::Runtime(
                        "Gemini API returned an empty embedding vector".to_string(),
                    ));
                }
                l2_normalize(&mut values);
                let prompt_tokens = parsed
                    .usage_metadata
                    .and_then(|u| u.prompt_token_count)
                    .unwrap_or(0);
                return Ok(EmbedResult {
                    values,
                    prompt_tokens,
                });
            }

            let raw_body = resp.text().await.unwrap_or_default();

            if status == 429 {
                let parsed = crate::rate_limit::classify_quota_error(
                    &resp_headers,
                    &raw_body,
                    &self.api_key,
                );
                if retry_short_429
                    && parsed.kind != crate::types::QuotaKind::Rpd
                    && parsed.retry_after_secs <= 15
                    && attempt < 2
                {
                    tokio::time::sleep(Duration::from_secs(parsed.retry_after_secs)).await;
                    continue;
                }
                return Err(GemseekError::RateLimited {
                    kind: parsed.kind,
                    retry_after_secs: parsed.retry_after_secs,
                    resume_at_unix: parsed.resume_at_unix,
                    message: parsed.message,
                });
            }

            let api_message = extract_error_message(&raw_body, &self.api_key);

            if is_retryable_status(status) && attempt + 1 < MAX_ATTEMPTS {
                tokio::time::sleep(backoff_delay(attempt, retry_after)).await;
                continue;
            }

            return Err(GemseekError::Api {
                status,
                message: api_message,
            });
        }

        Err(GemseekError::Runtime(
            "Exhausted Gemini API retries".to_string(),
        ))
    }
}

/// Formats document text with the recommended `gemini-embedding-2` asymmetric retrieval prefix.
pub fn format_document_text(model: &str, rel_path: &str, text: &str) -> String {
    if model.starts_with("gemini-embedding-2") {
        let title = if rel_path.trim().is_empty() {
            "none"
        } else {
            rel_path.trim()
        };
        format!("title: {title} | text: {text}")
    } else {
        text.to_string()
    }
}

/// Formats query text with the recommended `gemini-embedding-2` retrieval task prefix.
pub fn format_query_text(model: &str, query: &str, kinds_filter: &[FileKind]) -> String {
    if model.starts_with("gemini-embedding-2") {
        let task = if kinds_filter == [FileKind::Code] {
            "code retrieval"
        } else {
            "search result"
        };
        format!("task: {task} | query: {query}")
    } else {
        query.to_string()
    }
}

/// Normalizes a vector in-place to unit L2 length (no-op if norm is zero).
pub fn l2_normalize(values: &mut [f32]) {
    let norm_sq: f64 = values.iter().map(|&v| (v as f64) * (v as f64)).sum();
    if norm_sq > 0.0 {
        let inv = 1.0 / norm_sq.sqrt();
        for v in values {
            *v = ((*v as f64) * inv) as f32;
        }
    }
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 500 | 502 | 503 | 504)
}

fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|s| s.clamp(1, 60))
}

fn backoff_delay(attempt: usize, retry_after_secs: Option<u64>) -> Duration {
    if let Some(secs) = retry_after_secs {
        return Duration::from_secs(secs);
    }
    let exp_secs = (1u64 << attempt).min(30);
    let jitter_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.subsec_nanos() % 350) as u64)
        .unwrap_or(50);
    Duration::from_secs(exp_secs) + Duration::from_millis(jitter_ms)
}

fn extract_error_message(raw_body: &str, api_key: &str) -> String {
    #[derive(Deserialize)]
    struct ErrWrapper {
        error: Option<ErrBody>,
    }
    #[derive(Deserialize)]
    struct ErrBody {
        message: Option<String>,
    }

    let parsed = serde_json::from_str::<ErrWrapper>(raw_body)
        .ok()
        .and_then(|w| w.error)
        .and_then(|e| e.message);

    let msg = parsed.unwrap_or_else(|| {
        let trimmed = raw_body.trim();
        if trimmed.is_empty() {
            "empty error response".to_string()
        } else {
            trimmed.chars().take(400).collect()
        }
    });
    scrub_secret(&msg, api_key)
}

fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "[REDACTED]")
}

#[derive(Serialize)]
struct EmbedContentRequest<'a> {
    content: ApiContent<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_type: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    output_dimensionality: usize,
}

#[derive(Serialize)]
struct ApiContent<'a> {
    parts: Vec<ApiPart<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ApiPart<'a> {
    Text { text: String },
    InlineData { inline_data: ApiInlineData<'a> },
}

#[derive(Serialize)]
struct ApiInlineData<'a> {
    mime_type: &'a str,
    data: String,
}

#[derive(Deserialize)]
struct EmbedContentResponse {
    embedding: EmbeddingData,
    #[serde(default, rename = "usageMetadata")]
    usage_metadata: Option<UsageMetadata>,
}

#[derive(Deserialize)]
struct EmbeddingData {
    values: Vec<f32>,
}

#[derive(Deserialize)]
struct UsageMetadata {
    #[serde(default, rename = "promptTokenCount")]
    prompt_token_count: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_gemini_2_prompts_properly() {
        assert_eq!(
            format_document_text("gemini-embedding-2", "src/auth.rs", "fn verify() {}"),
            "title: src/auth.rs | text: fn verify() {}"
        );
        assert_eq!(
            format_document_text("gemini-embedding-2", "", "hello"),
            "title: none | text: hello"
        );
        assert_eq!(
            format_query_text("gemini-embedding-2", "verify jwt", &[]),
            "task: search result | query: verify jwt"
        );
        assert_eq!(
            format_query_text("gemini-embedding-2", "verify jwt", &[FileKind::Code]),
            "task: code retrieval | query: verify jwt"
        );
        assert_eq!(
            format_query_text(
                "gemini-embedding-2",
                "verify jwt",
                &[FileKind::Code, FileKind::Text]
            ),
            "task: search result | query: verify jwt"
        );
    }

    #[test]
    fn gemini_001_does_not_inject_gemini_2_prefixes() {
        assert_eq!(
            format_document_text("gemini-embedding-001", "a.txt", "hello"),
            "hello"
        );
        assert_eq!(
            format_query_text("gemini-embedding-001", "hello", &[FileKind::Code]),
            "hello"
        );
    }

    #[test]
    fn l2_normalize_produces_unit_vector() {
        let mut v = vec![3.0f32, 4.0];
        l2_normalize(&mut v);
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-6);
        assert!((v[0] - 0.6).abs() < 1e-6);
        assert!((v[1] - 0.8).abs() < 1e-6);
    }

    #[test]
    fn request_serialization_omits_task_type_for_gemini_2() {
        let req = EmbedContentRequest {
            content: ApiContent {
                parts: vec![ApiPart::Text {
                    text: "task: search result | query: test".to_string(),
                }],
            },
            task_type: None,
            title: None,
            output_dimensionality: 768,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("task_type").is_none());
        assert_eq!(json["output_dimensionality"], 768);
        assert_eq!(
            json["content"]["parts"][0]["text"],
            "task: search result | query: test"
        );
    }

    #[test]
    fn gemini_client_debug_redacts_api_key() {
        let client = GeminiClient::new(
            "TEST_FAKE_SECRET_KEY_123456".to_string(),
            "gemini-embedding-2".to_string(),
            768,
        )
        .unwrap();
        let formatted = format!("{client:?}");
        assert!(formatted.contains("[REDACTED]"));
        assert!(!formatted.contains("TEST_FAKE_SECRET_KEY_123456"));
    }
}
