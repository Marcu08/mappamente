//! Blocking HTTP clients for OpenAI-compatible and Anthropic providers.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::Url;
use reqwest::blocking::{Client, Response};
use serde::Serialize;
use serde_json::Value;

use crate::error::{AiError, Result};
use crate::provider::{Protocol, ProviderSettings};

/// Total request timeout, including the model response.
pub const REQUEST_TIMEOUT_SECS: u64 = 120;

/// Maximum output tokens requested from Anthropic.
pub const MAX_OUTPUT_TOKENS: u32 = 8_192;

/// Hard limit for one provider response body, independent of any
/// `Content-Length` header. A legitimate AI plan is far below this; the limit
/// turns a broken or hostile provider into a bounded, explicit error instead of
/// an unbounded allocation.
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Chat role sent to providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The user's request.
    User,
    /// A previous assistant reply.
    Assistant,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// One conversation message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatMessage {
    /// Who wrote the message.
    pub role: Role,
    /// Plain text body.
    pub content: String,
}

impl ChatMessage {
    /// Creates a user message.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
        }
    }

    /// Creates an assistant message.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
        }
    }
}

/// One provider request.
#[derive(Clone, Debug)]
pub struct ChatRequest {
    /// Provider, model and endpoint settings.
    pub settings: ProviderSettings,
    /// System prompt, including the current map.
    pub system: String,
    /// Conversation messages, oldest first.
    pub messages: Vec<ChatMessage>,
}

/// Token usage reported by the provider, when available.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// Input/prompt tokens.
    pub input: Option<u64>,
    /// Output/completion tokens.
    pub output: Option<u64>,
}

/// A successful provider response.
#[derive(Clone, Debug)]
pub struct ChatResponse {
    /// Text returned by the model.
    pub text: String,
    /// Token usage, when the provider reports it.
    pub usage: TokenUsage,
}

/// One model advertised by a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    /// Model id sent in chat requests.
    pub id: String,
    /// Human-readable name, when the provider reports one.
    pub name: Option<String>,
}

/// Name of the native tool offered to providers that support tool calling.
pub const MAP_TOOL_NAME: &str = "apply_map_plan";

/// JSON schema for the single map-planning tool.
#[must_use]
pub fn map_tool_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "reply": {
                "type": "string",
                "description": "Short answer for the user."
            },
            "actions": {
                "type": "array",
                "description": "Ordered map actions; empty when no change is needed.",
                "items": {
                    "type": "object",
                    "properties": {
                        "op": {
                            "type": "string",
                            "enum": [
                                "add_node", "add_tree", "add_subtree_from_markdown",
                                "update_node", "set_node_link", "add_cross_link",
                                "remove_cross_link", "set_cross_link_label", "move_node",
                                "delete_node", "set_layout", "set_title", "set_theme"
                            ]
                        },
                        "parent_id": { "type": "string" },
                        "node_id": { "type": "string" },
                        "from_id": { "type": "string" },
                        "to_id": { "type": "string" },
                        "new_parent_id": { "type": "string" },
                        "text": { "type": "string" },
                        "note": { "type": "string" },
                        "link": { "type": "string" },
                        "label": { "type": "string" },
                        "color": { "type": "string" },
                        "collapsed": { "type": "boolean" },
                        "index": { "type": "integer", "minimum": 0 },
                        "temp_id": { "type": "string" },
                        "node": { "type": "object" },
                        "markdown": { "type": "string" },
                        "layout": { "type": "string" },
                        "title": { "type": "string" },
                        "theme": { "type": "string" }
                    },
                    "required": ["op"]
                }
            }
        },
        "required": ["actions"]
    })
}

const MAP_TOOL_DESCRIPTION: &str = "Apply the requested changes to the live mind map. Return a short reply and the ordered list of map actions. Use an empty actions list for questions or when no change is needed. Prefer add_tree for a new multi-node branch; add_node with temp_id lets later actions refer to the new node. update_node changes at least one field. set_node_link attaches an external URL/local path; add_cross_link/remove_cross_link/set_cross_link_label manage connectors between two branches (labels up to 500 characters). Colors use #RRGGBB or #RRGGBBAA. Layouts are radial, logical, tree or down. delete_node is destructive and limited to explicitly requested removals.";

fn openai_tools() -> Value {
    serde_json::json!([{
        "type": "function",
        "function": {
            "name": MAP_TOOL_NAME,
            "description": MAP_TOOL_DESCRIPTION,
            "parameters": map_tool_schema()
        }
    }])
}

fn anthropic_tools() -> Value {
    serde_json::json!([{
        "name": MAP_TOOL_NAME,
        "description": MAP_TOOL_DESCRIPTION,
        "input_schema": map_tool_schema()
    }])
}

/// Reusable blocking HTTP client.
pub struct ProviderClient {
    client: Client,
}

impl ProviderClient {
    /// Builds a client with the project user agent, a timeout and no redirects
    /// (so an API key cannot be forwarded to another endpoint).
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .user_agent(concat!("mappamente/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(network_error)?;
        Ok(Self { client })
    }

    /// Sends one request and parses the provider response.
    pub fn send(&self, request: &ChatRequest) -> Result<ChatResponse> {
        let endpoint = endpoint(&request.settings)?;
        let response = match request.settings.protocol {
            Protocol::OpenAiCompatible => self.send_openai(endpoint, request)?,
            Protocol::Anthropic => self.send_anthropic(endpoint, request)?,
            Protocol::OpenCodeServer => self.send_opencode(endpoint, request)?,
        };
        let status = response.status();
        let body = read_response_body(response)?;
        if !status.is_success() {
            return Err(status_error(&request.settings, status.as_u16(), &body));
        }
        match request.settings.protocol {
            Protocol::OpenAiCompatible => parse_openai(&body),
            Protocol::Anthropic => parse_anthropic(&body),
            Protocol::OpenCodeServer => parse_opencode(&body),
        }
    }

    /// Sends one request using provider-native tool calling and incremental
    /// streaming when the provider supports it.
    ///
    /// The final response text is always a JSON plan (either streamed content
    /// or the arguments of the `apply_map_plan` tool call); `on_delta` receives
    /// human-readable text deltas as they arrive. Non-streaming JSON responses
    /// are accepted as a fallback so simple mock/local endpoints keep working.
    pub fn send_streaming(
        &self,
        request: &ChatRequest,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ChatResponse> {
        let cancel = AtomicBool::new(false);
        self.send_streaming_cancellable(request, &cancel, on_delta)
    }

    /// Like [`Self::send_streaming`], but stops as soon as `cancel` is set.
    ///
    /// Cancellation is observed between response reads and SSE events, so the
    /// caller can abandon a slow stream without waiting for the final plan.
    pub fn send_streaming_cancellable(
        &self,
        request: &ChatRequest,
        cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ChatResponse> {
        if cancel.load(Ordering::Relaxed) {
            return Err(AiError::Cancelled);
        }
        let endpoint = endpoint(&request.settings)?;
        match request.settings.protocol {
            Protocol::OpenAiCompatible => {
                let response = self.send_openai_streaming(endpoint, request)?;
                finish_stream(
                    response,
                    &request.settings,
                    cancel,
                    on_delta,
                    stream_openai,
                    parse_openai,
                )
            }
            Protocol::Anthropic => {
                let response = self.send_anthropic_streaming(endpoint, request)?;
                finish_stream(
                    response,
                    &request.settings,
                    cancel,
                    on_delta,
                    stream_anthropic,
                    parse_anthropic,
                )
            }
            Protocol::OpenCodeServer => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(AiError::Cancelled);
                }
                let response = self.send_opencode(endpoint, request)?;
                let status = response.status();
                let body = read_response_body_with_cancel(response, Some(cancel))?;
                if !status.is_success() {
                    return Err(status_error(&request.settings, status.as_u16(), &body));
                }
                let response = parse_opencode(&body)?;
                if cancel.load(Ordering::Relaxed) {
                    return Err(AiError::Cancelled);
                }
                on_delta(&response.text);
                Ok(response)
            }
        }
    }

    /// Fetches the models the configured key can use.
    ///
    /// Only the credentials and base URL are sent; map contents never leave the
    /// app during model discovery.
    pub fn models(&self, settings: &ProviderSettings) -> Result<Vec<ModelInfo>> {
        let endpoint = models_endpoint(settings)?;
        let mut builder = self.client.get(endpoint);
        match settings.protocol {
            Protocol::OpenAiCompatible => {
                if let Some(key) = api_key(settings) {
                    builder = builder.bearer_auth(key);
                }
            }
            Protocol::Anthropic => {
                builder = builder.header("anthropic-version", "2023-06-01");
                if let Some(key) = api_key(settings) {
                    builder = builder.header("x-api-key", key);
                }
            }
            Protocol::OpenCodeServer => {
                if let Some(key) = api_key(settings) {
                    builder = builder.basic_auth("opencode", Some(key));
                }
            }
        }
        let response = builder.send().map_err(network_error)?;
        let status = response.status();
        let body = read_response_body(response)?;
        if !status.is_success() {
            return Err(AiError::Http {
                provider: settings.name.clone(),
                status: status.as_u16(),
                message: provider_message(&body),
            });
        }
        parse_models(&body)
    }

    fn send_openai(&self, endpoint: Url, request: &ChatRequest) -> Result<Response> {
        let body = openai_body(request);
        let mut builder = self.client.post(endpoint).json(&body);
        if let Some(key) = api_key(&request.settings) {
            builder = builder.bearer_auth(key);
        }
        if let Some(session) = session_id(&request.settings) {
            builder = builder.header("x-opencode-session", session);
        }
        builder.send().map_err(network_error)
    }

    fn send_anthropic(&self, endpoint: Url, request: &ChatRequest) -> Result<Response> {
        let body = anthropic_body(request);
        let mut builder = self
            .client
            .post(endpoint)
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        if let Some(key) = api_key(&request.settings) {
            builder = builder.header("x-api-key", key);
        }
        builder.send().map_err(network_error)
    }

    fn send_openai_streaming(&self, endpoint: Url, request: &ChatRequest) -> Result<Response> {
        let body = openai_stream_body(request);
        let mut builder = self.client.post(endpoint).json(&body);
        if let Some(key) = api_key(&request.settings) {
            builder = builder.bearer_auth(key);
        }
        if let Some(session) = session_id(&request.settings) {
            builder = builder.header("x-opencode-session", session);
        }
        builder.send().map_err(network_error)
    }

    fn send_anthropic_streaming(&self, endpoint: Url, request: &ChatRequest) -> Result<Response> {
        let body = anthropic_stream_body(request);
        let mut builder = self
            .client
            .post(endpoint)
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        if let Some(key) = api_key(&request.settings) {
            builder = builder.header("x-api-key", key);
        }
        builder.send().map_err(network_error)
    }

    fn send_opencode(&self, endpoint: Url, request: &ChatRequest) -> Result<Response> {
        let prompt = opencode_prompt(request);
        let model = opencode_model(&request.settings.model);
        let body = OpenCodeBody {
            prompt: &prompt,
            model,
        };
        let mut builder = self.client.post(endpoint).json(&body);
        if let Some(key) = api_key(&request.settings) {
            builder = builder.basic_auth("opencode", Some(key));
        }
        builder.send().map_err(network_error)
    }
}

/// Validates the settings and builds the provider endpoint URL.
pub fn endpoint(settings: &ProviderSettings) -> Result<Url> {
    if settings.model.trim().is_empty() && settings.protocol != Protocol::OpenCodeServer {
        return Err(AiError::InvalidSettings("the model is empty".to_owned()));
    }
    if settings.protocol == Protocol::OpenCodeServer
        && !settings.model.trim().is_empty()
        && !settings.model.contains('/')
    {
        return Err(AiError::InvalidSettings(
            "OpenCode local models must use the provider/model form, e.g. opencode/gpt-5"
                .to_owned(),
        ));
    }
    if settings.needs_key && api_key(settings).is_none() {
        return Err(AiError::MissingApiKey {
            provider: settings.name.clone(),
            env: settings.key_env.clone(),
        });
    }
    if settings.base_url.trim().is_empty() {
        return Err(AiError::InvalidSettings(
            "the base URL is empty; enter the provider endpoint".to_owned(),
        ));
    }

    let base = parse_base(settings)?;

    let mut base = base.as_str().trim_end_matches('/').to_owned();
    let path = match settings.protocol {
        Protocol::OpenAiCompatible => {
            if base.ends_with("/chat/completions") {
                return parse_endpoint(&base);
            }
            "/chat/completions"
        }
        Protocol::Anthropic => {
            if base.ends_with("/messages") {
                return parse_endpoint(&base);
            }
            if base.ends_with("/v1") {
                "/messages"
            } else {
                "/v1/messages"
            }
        }
        Protocol::OpenCodeServer => {
            if base.ends_with("/api/experimental/generate/text") {
                return parse_endpoint(&base);
            }
            if base.ends_with("/api") {
                "/experimental/generate/text"
            } else {
                "/api/experimental/generate/text"
            }
        }
    };
    base.push_str(path);
    parse_endpoint(&base)
}

/// Builds the URL used to list the models available to the configured key.
pub fn models_endpoint(settings: &ProviderSettings) -> Result<Url> {
    if settings.needs_key && api_key(settings).is_none() {
        return Err(AiError::MissingApiKey {
            provider: settings.name.clone(),
            env: settings.key_env.clone(),
        });
    }
    let base = parse_base(settings)?;
    let mut base = base.as_str().trim_end_matches('/').to_owned();
    match settings.protocol {
        Protocol::OpenAiCompatible => {
            if let Some(root) = base.strip_suffix("/chat/completions") {
                base = root.to_owned();
            }
            if !base.ends_with("/models") {
                base.push_str("/models");
            }
        }
        Protocol::Anthropic => {
            if let Some(root) = base.strip_suffix("/messages") {
                base = root.to_owned();
            }
            if !base.ends_with("/models") {
                if base.ends_with("/v1") {
                    base.push_str("/models");
                } else {
                    base.push_str("/v1/models");
                }
            }
            base.push_str("?limit=1000");
        }
        Protocol::OpenCodeServer => {
            return Err(AiError::InvalidSettings(
                "the local OpenCode server has no standard model list; enter a model as provider/model"
                    .to_owned(),
            ));
        }
    }
    parse_endpoint(&base)
}

fn parse_base(settings: &ProviderSettings) -> Result<Url> {
    if settings.base_url.trim().is_empty() {
        return Err(AiError::InvalidSettings(
            "the base URL is empty; enter the provider endpoint".to_owned(),
        ));
    }
    let base = Url::parse(settings.base_url.trim())
        .map_err(|error| AiError::InvalidSettings(format!("invalid base URL: {error}")))?;
    if !matches!(base.scheme(), "http" | "https") {
        return Err(AiError::InvalidSettings(
            "the base URL must use http or https".to_owned(),
        ));
    }
    if base.scheme() == "http" && !is_loopback(&base) {
        return Err(AiError::InvalidSettings(
            "plain http is only allowed for localhost; use https for remote providers".to_owned(),
        ));
    }
    if !base.username().is_empty() || base.password().is_some() {
        return Err(AiError::InvalidSettings(
            "do not put credentials in the base URL; use the API key field".to_owned(),
        ));
    }
    if base.query().is_some() || base.fragment().is_some() {
        return Err(AiError::InvalidSettings(
            "the base URL cannot contain a query or fragment".to_owned(),
        ));
    }
    Ok(base)
}

fn parse_endpoint(value: &str) -> Result<Url> {
    Url::parse(value)
        .map_err(|error| AiError::InvalidSettings(format!("invalid endpoint URL: {error}")))
}

fn is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_matches(['[', ']']);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn api_key(settings: &ProviderSettings) -> Option<&str> {
    settings
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
}

fn session_id(settings: &ProviderSettings) -> Option<&str> {
    settings
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|session| !session.is_empty())
}

#[derive(Serialize)]
struct OpenAiBody<'a> {
    model: &'a str,
    messages: Vec<OpenAiMessage<'a>>,
    tools: Value,
}

#[derive(Serialize)]
struct OpenAiMessage<'a> {
    role: &'static str,
    content: &'a str,
}

fn openai_body<'a>(request: &'a ChatRequest) -> OpenAiBody<'a> {
    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    messages.push(OpenAiMessage {
        role: "system",
        content: &request.system,
    });
    messages.extend(request.messages.iter().map(|message| OpenAiMessage {
        role: message.role.as_str(),
        content: &message.content,
    }));
    OpenAiBody {
        model: request.settings.model.trim(),
        messages,
        tools: openai_tools(),
    }
}

#[derive(Serialize)]
struct AnthropicBody<'a> {
    model: &'a str,
    max_tokens: u32,
    system: &'a str,
    messages: Vec<AnthropicMessage<'a>>,
    tools: Value,
}

#[derive(Serialize)]
struct AnthropicMessage<'a> {
    role: &'static str,
    content: &'a str,
}

fn anthropic_body<'a>(request: &'a ChatRequest) -> AnthropicBody<'a> {
    AnthropicBody {
        model: request.settings.model.trim(),
        max_tokens: MAX_OUTPUT_TOKENS,
        system: &request.system,
        messages: request
            .messages
            .iter()
            .map(|message| AnthropicMessage {
                role: message.role.as_str(),
                content: &message.content,
            })
            .collect(),
        tools: anthropic_tools(),
    }
}

#[derive(Serialize)]
struct OpenAiStreamBody<'a> {
    model: &'a str,
    messages: Vec<OpenAiMessage<'a>>,
    stream: bool,
    tools: Value,
}

fn openai_stream_body<'a>(request: &'a ChatRequest) -> OpenAiStreamBody<'a> {
    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    messages.push(OpenAiMessage {
        role: "system",
        content: &request.system,
    });
    messages.extend(request.messages.iter().map(|message| OpenAiMessage {
        role: message.role.as_str(),
        content: &message.content,
    }));
    OpenAiStreamBody {
        model: request.settings.model.trim(),
        messages,
        stream: true,
        tools: openai_tools(),
    }
}

#[derive(Serialize)]
struct AnthropicStreamBody<'a> {
    model: &'a str,
    max_tokens: u32,
    system: &'a str,
    messages: Vec<AnthropicMessage<'a>>,
    stream: bool,
    tools: Value,
}

fn anthropic_stream_body<'a>(request: &'a ChatRequest) -> AnthropicStreamBody<'a> {
    AnthropicStreamBody {
        model: request.settings.model.trim(),
        max_tokens: MAX_OUTPUT_TOKENS,
        system: &request.system,
        messages: request
            .messages
            .iter()
            .map(|message| AnthropicMessage {
                role: message.role.as_str(),
                content: &message.content,
            })
            .collect(),
        stream: true,
        tools: anthropic_tools(),
    }
}

#[derive(Serialize)]
struct OpenCodeBody<'a> {
    prompt: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<OpenCodeModel<'a>>,
}

#[derive(Serialize)]
struct OpenCodeModel<'a> {
    #[serde(rename = "providerID")]
    provider_id: &'a str,
    id: &'a str,
}

fn opencode_model(model: &str) -> Option<OpenCodeModel<'_>> {
    let (provider_id, id) = model.trim().split_once('/')?;
    if provider_id.is_empty() || id.is_empty() {
        return None;
    }
    Some(OpenCodeModel { provider_id, id })
}

fn opencode_prompt(request: &ChatRequest) -> String {
    let mut prompt = String::with_capacity(request.system.len() + 256);
    prompt.push_str("System instructions:\n");
    prompt.push_str(&request.system);
    prompt.push_str("\n\nConversation:\n");
    for message in &request.messages {
        match message.role {
            Role::User => prompt.push_str("User: "),
            Role::Assistant => prompt.push_str("Assistant: "),
        }
        prompt.push_str(&message.content);
        prompt.push('\n');
    }
    prompt
}

fn parse_opencode(body: &str) -> Result<ChatResponse> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| AiError::InvalidResponse(format!("OpenCode JSON error: {error}")))?;
    if let Some(message) = provider_error_value(&value) {
        return Err(AiError::InvalidResponse(message));
    }
    let text = value
        .pointer("/data/text")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| AiError::InvalidResponse("OpenCode response has no data.text".to_owned()))?;
    Ok(ChatResponse {
        text,
        usage: TokenUsage::default(),
    })
}

fn parse_models(body: &str) -> Result<Vec<ModelInfo>> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| AiError::InvalidResponse(format!("model list JSON error: {error}")))?;
    if let Some(message) = provider_error_value(&value) {
        return Err(AiError::InvalidResponse(message));
    }
    let entries = value
        .pointer("/data")
        .and_then(Value::as_array)
        .or_else(|| value.pointer("/models").and_then(Value::as_array))
        .or_else(|| value.as_array())
        .ok_or_else(|| {
            AiError::InvalidResponse("the model list response has no data array".to_owned())
        })?;
    let mut models = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in entries {
        if let Some(kind) = entry.get("type").and_then(Value::as_str)
            && !matches!(kind, "chat" | "model" | "text")
        {
            continue;
        }
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| entry.get("model").and_then(Value::as_str))
            .or_else(|| entry.get("name").and_then(Value::as_str))
            .or_else(|| entry.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let Some(id) = id else {
            continue;
        };
        if !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let name = entry
            .get("display_name")
            .and_then(Value::as_str)
            .or_else(|| entry.get("name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|name| !name.is_empty() && *name != id)
            .map(str::to_owned);
        models.push(ModelInfo {
            id: id.to_owned(),
            name,
        });
    }
    models.sort_by_key(|a| a.id.to_ascii_lowercase());
    Ok(models)
}

fn parse_openai(body: &str) -> Result<ChatResponse> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| AiError::InvalidResponse(format!("OpenAI JSON error: {error}")))?;
    if let Some(message) = provider_error_value(&value) {
        return Err(AiError::InvalidResponse(message));
    }
    let text = value
        .pointer("/choices/0/message/tool_calls/0/function/arguments")
        .and_then(Value::as_str)
        .filter(|arguments| !arguments.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            value
                .pointer("/choices/0/message/content")
                .and_then(content_text)
        })
        .or_else(|| {
            value
                .pointer("/choices/0/text")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            value
                .pointer("/output_text")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .ok_or_else(|| {
            AiError::InvalidResponse("OpenAI response has no message content".to_owned())
        })?;
    if text.trim().is_empty() {
        return Err(AiError::InvalidResponse(
            "OpenAI returned an empty message".to_owned(),
        ));
    }
    Ok(ChatResponse {
        text,
        usage: TokenUsage {
            input: value
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64),
            output: value
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64),
        },
    })
}

fn parse_anthropic(body: &str) -> Result<ChatResponse> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| AiError::InvalidResponse(format!("Anthropic JSON error: {error}")))?;
    if let Some(message) = provider_error_value(&value) {
        return Err(AiError::InvalidResponse(message));
    }
    let tool_text = value
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks.iter().find_map(|block| {
                (block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && block.get("name").and_then(Value::as_str) == Some(MAP_TOOL_NAME))
                .then(|| block.get("input"))
                .flatten()
                .map(Value::to_string)
            })
        });
    let text = tool_text
        .filter(|text| !text.trim().is_empty() && text.trim() != "null")
        .or_else(|| {
            value
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|block| block.get("text").and_then(Value::as_str))
                        .collect::<String>()
                })
                .filter(|text| !text.trim().is_empty())
        })
        .ok_or_else(|| {
            AiError::InvalidResponse("Anthropic response has no text content".to_owned())
        })?;
    Ok(ChatResponse {
        text,
        usage: TokenUsage {
            input: value.pointer("/usage/input_tokens").and_then(Value::as_u64),
            output: value
                .pointer("/usage/output_tokens")
                .and_then(Value::as_u64),
        },
    })
}

fn content_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => (!text.is_empty()).then(|| text.clone()),
        Value::Array(parts) => {
            let text = parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| part.as_str())
                })
                .collect::<Vec<_>>()
                .join("");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn provider_error_value(value: &Value) -> Option<String> {
    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
}

fn provider_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body)
        && let Some(message) = provider_error_value(&value)
    {
        return truncate(&message);
    }
    truncate(body)
}

fn truncate(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() > 800 {
        text.chars().take(800).collect::<String>() + "…"
    } else {
        text.to_owned()
    }
}

fn status_error(settings: &ProviderSettings, status: u16, body: &str) -> AiError {
    let mut message = provider_message(body);
    if status == 402 && settings.id == "opencode" {
        message.push_str(
            " — this is the pay-as-you-go Console balance. If you have an OpenCode Go subscription, select the \"OpenCode Go\" provider: a Go key does not draw from the Console balance.",
        );
    }
    AiError::Http {
        provider: settings.name.clone(),
        status,
        message,
    }
}

fn is_event_stream(response: &Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"))
}

type StreamParser = fn(Response, &AtomicBool, &mut dyn FnMut(&str)) -> Result<ChatResponse>;

fn finish_stream(
    response: Response,
    settings: &ProviderSettings,
    cancel: &AtomicBool,
    on_delta: &mut dyn FnMut(&str),
    stream: StreamParser,
    parse: fn(&str) -> Result<ChatResponse>,
) -> Result<ChatResponse> {
    if cancel.load(Ordering::Relaxed) {
        return Err(AiError::Cancelled);
    }
    let status = response.status();
    if !status.is_success() {
        let body = read_response_body_with_cancel(response, Some(cancel))?;
        return Err(status_error(settings, status.as_u16(), &body));
    }
    if is_event_stream(&response) {
        stream(response, cancel, on_delta)
    } else {
        let body = read_response_body_with_cancel(response, Some(cancel))?;
        parse(&body)
    }
}

fn bounded_lines(
    response: Response,
    cancel: &AtomicBool,
) -> Result<impl Iterator<Item = Result<String>>> {
    if let Some(length) = response.content_length()
        && length > MAX_RESPONSE_BYTES as u64
    {
        return Err(AiError::ResponseTooLarge {
            limit: MAX_RESPONSE_BYTES,
        });
    }
    let mut reader = BufReader::new(response.take((MAX_RESPONSE_BYTES + 1) as u64));
    Ok(std::iter::from_fn(move || {
        if cancel.load(Ordering::Relaxed) {
            return Some(Err(AiError::Cancelled));
        }
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(Ok(line)),
            Err(error) => Some(Err(AiError::Network(error.to_string()))),
        }
    }))
}

#[derive(Default)]
struct ToolCallAccum {
    arguments: String,
}

fn stream_openai(
    response: Response,
    cancel: &AtomicBool,
    on_delta: &mut dyn FnMut(&str),
) -> Result<ChatResponse> {
    let mut total = 0usize;
    let mut text = String::new();
    let mut usage = TokenUsage::default();
    let mut calls: BTreeMap<usize, ToolCallAccum> = BTreeMap::new();
    for line in bounded_lines(response, cancel)? {
        let line = line?;
        total += line.len();
        if total > MAX_RESPONSE_BYTES {
            return Err(AiError::ResponseTooLarge {
                limit: MAX_RESPONSE_BYTES,
            });
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        if data == "[DONE]" {
            break;
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|error| AiError::InvalidResponse(format!("invalid SSE event: {error}")))?;
        if let Some(message) = provider_error_value(&value) {
            return Err(AiError::InvalidResponse(message));
        }
        if let Some(input) = value
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
        {
            usage.input = Some(input);
        }
        if let Some(output) = value
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64)
        {
            usage.output = Some(output);
        }
        if let Some(delta) = value
            .pointer("/choices/0/delta/content")
            .and_then(content_text)
            && !delta.is_empty()
        {
            text.push_str(&delta);
            on_delta(&delta);
        }
        if let Some(tool_calls) = value
            .pointer("/choices/0/delta/tool_calls")
            .and_then(Value::as_array)
        {
            for call in tool_calls {
                let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let entry = calls.entry(index).or_default();
                if let Some(arguments) = call.pointer("/function/arguments").and_then(Value::as_str)
                {
                    entry.arguments.push_str(arguments);
                    if !arguments.is_empty() {
                        on_delta(arguments);
                    }
                }
            }
        }
    }
    if let Some(call) = calls
        .values()
        .find(|call| !call.arguments.trim().is_empty())
    {
        text = call.arguments.clone();
    }
    if text.trim().is_empty() {
        return Err(AiError::InvalidResponse(
            "OpenAI stream ended without content".to_owned(),
        ));
    }
    Ok(ChatResponse { text, usage })
}

#[derive(Default)]
struct AnthropicBlock {
    tool: bool,
    name: String,
    partial_json: String,
    start_input: Option<String>,
}

fn stream_anthropic(
    response: Response,
    cancel: &AtomicBool,
    on_delta: &mut dyn FnMut(&str),
) -> Result<ChatResponse> {
    let mut total = 0usize;
    let mut text = String::new();
    let mut usage = TokenUsage::default();
    let mut blocks: BTreeMap<usize, AnthropicBlock> = BTreeMap::new();
    for line in bounded_lines(response, cancel)? {
        let line = line?;
        total += line.len();
        if total > MAX_RESPONSE_BYTES {
            return Err(AiError::ResponseTooLarge {
                limit: MAX_RESPONSE_BYTES,
            });
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|error| AiError::InvalidResponse(format!("invalid SSE event: {error}")))?;
        match value.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                if let Some(input) = value
                    .pointer("/message/usage/input_tokens")
                    .and_then(Value::as_u64)
                {
                    usage.input = Some(input);
                }
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let block = value.get("content_block");
                let entry = blocks.entry(index).or_default();
                if block
                    .and_then(|block| block.get("type"))
                    .and_then(Value::as_str)
                    == Some("tool_use")
                {
                    entry.tool = true;
                    if let Some(name) = block
                        .and_then(|block| block.get("name"))
                        .and_then(Value::as_str)
                    {
                        entry.name = name.to_owned();
                    }
                    if let Some(input) = block.and_then(|block| block.get("input"))
                        && input.as_object().is_some_and(|map| !map.is_empty())
                    {
                        entry.start_input = Some(input.to_string());
                    }
                } else if let Some(initial) = block
                    .and_then(|block| block.get("text"))
                    .and_then(Value::as_str)
                    && !initial.is_empty()
                {
                    text.push_str(initial);
                    on_delta(initial);
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = value.get("delta");
                match delta
                    .and_then(|delta| delta.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                {
                    "text_delta" => {
                        if let Some(part) = delta
                            .and_then(|delta| delta.get("text"))
                            .and_then(Value::as_str)
                            && !part.is_empty()
                        {
                            text.push_str(part);
                            on_delta(part);
                        }
                    }
                    "input_json_delta" => {
                        let entry = blocks.entry(index).or_default();
                        entry.tool = true;
                        if let Some(fragment) = delta
                            .and_then(|delta| delta.get("partial_json"))
                            .and_then(Value::as_str)
                        {
                            entry.partial_json.push_str(fragment);
                            if !fragment.is_empty() {
                                on_delta(fragment);
                            }
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(output) = value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    usage.output = Some(output);
                }
            }
            "error" => {
                if let Some(message) = provider_error_value(&value) {
                    return Err(AiError::InvalidResponse(message));
                }
            }
            "message_stop" => break,
            _ => {}
        }
    }
    let tool_text = blocks
        .values()
        .find(|block| {
            block.tool
                && (block.name.is_empty() || block.name == MAP_TOOL_NAME)
                && (!block.partial_json.trim().is_empty() || block.start_input.is_some())
        })
        .map(|block| {
            if !block.partial_json.trim().is_empty() {
                block.partial_json.clone()
            } else {
                block.start_input.clone().unwrap_or_default()
            }
        });
    let final_text = tool_text
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(text);
    if final_text.trim().is_empty() {
        return Err(AiError::InvalidResponse(
            "Anthropic stream ended without content".to_owned(),
        ));
    }
    Ok(ChatResponse {
        text: final_text,
        usage,
    })
}
///
/// `Content-Length` is only an early rejection hint: a missing, chunked or
/// false header is still bounded by the `Take` reader, which stops after one
/// byte past the limit instead of buffering an arbitrary body.
fn read_response_body(response: Response) -> Result<String> {
    read_response_body_with_cancel(response, None)
}

fn read_response_body_with_cancel(
    response: Response,
    cancel: Option<&AtomicBool>,
) -> Result<String> {
    if let Some(length) = response.content_length()
        && length > MAX_RESPONSE_BYTES as u64
    {
        return Err(AiError::ResponseTooLarge {
            limit: MAX_RESPONSE_BYTES,
        });
    }
    let capacity = response
        .content_length()
        .unwrap_or(0)
        .min(MAX_RESPONSE_BYTES as u64) as usize;
    let mut body = Vec::with_capacity(capacity);
    let mut limited = response.take((MAX_RESPONSE_BYTES + 1) as u64);
    let mut buffer = [0u8; 8192];
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(AiError::Cancelled);
        }
        let read = limited
            .read(&mut buffer)
            .map_err(|error| AiError::Network(error.to_string()))?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
        if body.len() > MAX_RESPONSE_BYTES {
            return Err(AiError::ResponseTooLarge {
                limit: MAX_RESPONSE_BYTES,
            });
        }
    }
    String::from_utf8(body)
        .map_err(|_| AiError::InvalidResponse("the AI response is not valid UTF-8".to_owned()))
}

fn network_error(error: reqwest::Error) -> AiError {
    AiError::Network(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use crate::provider::{PRESETS, ProviderPreset, preset_by_id};

    fn settings(preset: &ProviderPreset) -> ProviderSettings {
        let mut settings = ProviderSettings::from_preset(preset);
        settings.api_key = Some("test-key".to_owned());
        settings
    }

    #[test]
    fn builds_openai_and_anthropic_endpoints() {
        let openai = settings(preset_by_id("openai").unwrap());
        assert_eq!(
            endpoint(&openai).unwrap().as_str(),
            "https://api.openai.com/v1/chat/completions"
        );

        let anthropic = settings(preset_by_id("anthropic").unwrap());
        assert_eq!(
            endpoint(&anthropic).unwrap().as_str(),
            "https://api.anthropic.com/v1/messages"
        );

        let opencode = settings(preset_by_id("opencode").unwrap());
        assert_eq!(
            endpoint(&opencode).unwrap().as_str(),
            "https://opencode.ai/inference/openai/v1/chat/completions"
        );

        let opencode_go = settings(preset_by_id("opencode-go").unwrap());
        assert_eq!(
            endpoint(&opencode_go).unwrap().as_str(),
            "https://opencode.ai/inference/go/openai/v1/chat/completions"
        );

        let mut local = settings(preset_by_id("opencode-local").unwrap());
        local.model.clear();
        local.api_key = None;
        assert_eq!(
            endpoint(&local).unwrap().as_str(),
            "http://localhost:4096/api/experimental/generate/text"
        );
    }

    #[test]
    fn builds_model_list_endpoints() {
        let mut openai = settings(preset_by_id("openai").unwrap());
        assert_eq!(
            models_endpoint(&openai).unwrap().as_str(),
            "https://api.openai.com/v1/models"
        );
        openai.base_url = "https://example.com/v1/chat/completions".to_owned();
        assert_eq!(
            models_endpoint(&openai).unwrap().as_str(),
            "https://example.com/v1/models"
        );

        let anthropic = settings(preset_by_id("anthropic").unwrap());
        assert_eq!(
            models_endpoint(&anthropic).unwrap().as_str(),
            "https://api.anthropic.com/v1/models?limit=1000"
        );

        let go = settings(preset_by_id("opencode-go").unwrap());
        assert_eq!(
            models_endpoint(&go).unwrap().as_str(),
            "https://opencode.ai/inference/go/openai/v1/models"
        );

        let mut local = ProviderSettings::from_preset(preset_by_id("opencode-local").unwrap());
        local.api_key = None;
        assert!(models_endpoint(&local).is_err());

        let mut no_key = ProviderSettings::from_preset(preset_by_id("openai").unwrap());
        no_key.api_key = None;
        assert!(matches!(
            models_endpoint(&no_key),
            Err(AiError::MissingApiKey { .. })
        ));
    }

    #[test]
    fn parses_model_lists_and_skips_non_chat_models() {
        let body = r#"{"data":[
            {"id":"glm-5.3-flash","name":"GLM-5.3-Flash","type":"chat"},
            {"id":"text-embedding-3-small","type":"embedding"},
            {"id":"b","display_name":"Bee","type":"model"},
            {"id":"a"},
            "c",
            {"id":"GLM-5.3-Flash"}
        ]}"#;
        let models = parse_models(body).unwrap();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c", "glm-5.3-flash"]);
        assert_eq!(models[3].name.as_deref(), Some("GLM-5.3-Flash"));
        assert_eq!(models[1].name.as_deref(), Some("Bee"));

        assert!(parse_models(r#"{"data":[]}"#).unwrap().is_empty());
        assert!(parse_models(r#"{"error":{"message":"bad key"}}"#).is_err());
    }

    #[test]
    fn accepts_local_http_and_rejects_remote_http() {
        let mut local = settings(preset_by_id("ollama").unwrap());
        local.api_key = None;
        local.needs_key = false;
        assert!(endpoint(&local).is_ok());

        let mut remote = settings(preset_by_id("openai").unwrap());
        remote.base_url = "http://api.openai.com/v1".to_owned();
        let error = endpoint(&remote).unwrap_err();
        assert!(error.to_string().contains("localhost"));
    }

    #[test]
    fn rejects_missing_keys_and_empty_models() {
        let mut openai = ProviderSettings::from_preset(preset_by_id("openai").unwrap());
        openai.api_key = None;
        assert!(matches!(
            endpoint(&openai),
            Err(AiError::MissingApiKey { .. })
        ));

        let mut missing_model = settings(preset_by_id("openai").unwrap());
        missing_model.model.clear();
        assert!(matches!(
            endpoint(&missing_model),
            Err(AiError::InvalidSettings(_))
        ));
    }

    #[test]
    fn request_bodies_include_system_and_history() {
        let request = ChatRequest {
            settings: settings(preset_by_id("openai").unwrap()),
            system: "system".to_owned(),
            messages: vec![ChatMessage::user("hello"), ChatMessage::assistant("hi")],
        };
        let openai = serde_json::to_value(openai_body(&request)).unwrap();
        assert_eq!(openai["model"], "gpt-5.2");
        assert_eq!(openai["messages"][0]["role"], "system");
        assert_eq!(openai["messages"][1]["content"], "hello");
        assert_eq!(openai["messages"][2]["role"], "assistant");

        let anthropic = serde_json::to_value(anthropic_body(&request)).unwrap();
        assert_eq!(anthropic["system"], "system");
        assert_eq!(anthropic["max_tokens"], MAX_OUTPUT_TOKENS);
        assert_eq!(anthropic["messages"][0]["role"], "user");
        assert_eq!(anthropic["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn parses_openai_string_and_array_content() {
        let body = r#"{"choices":[{"message":{"content":"hello"}}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#;
        let response = parse_openai(body).unwrap();
        assert_eq!(response.text, "hello");
        assert_eq!(response.usage.input, Some(3));
        assert_eq!(response.usage.output, Some(2));

        let body = r#"{"choices":[{"message":{"content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}}]}"#;
        assert_eq!(parse_openai(body).unwrap().text, "ab");
    }

    #[test]
    fn parses_anthropic_text_blocks() {
        let body = r#"{"content":[{"type":"text","text":"hello"},{"type":"tool_use","id":"x"}],"usage":{"input_tokens":4,"output_tokens":1}}"#;
        let response = parse_anthropic(body).unwrap();
        assert_eq!(response.text, "hello");
        assert_eq!(response.usage.input, Some(4));
        assert_eq!(response.usage.output, Some(1));
    }

    #[test]
    fn opencode_local_prompt_model_and_response() {
        let mut provider = ProviderSettings::from_preset(preset_by_id("opencode-local").unwrap());
        provider.model = "opencode/gpt-5".to_owned();
        let request = ChatRequest {
            settings: provider,
            system: "system".to_owned(),
            messages: vec![ChatMessage::user("hello")],
        };

        let prompt = opencode_prompt(&request);
        assert!(prompt.contains("System instructions:\nsystem"));
        assert!(prompt.contains("User: hello"));

        let model = opencode_model(&request.settings.model).unwrap();
        assert_eq!(model.provider_id, "opencode");
        assert_eq!(model.id, "gpt-5");
        let body = serde_json::to_value(OpenCodeBody {
            prompt: &prompt,
            model: Some(model),
        })
        .unwrap();
        assert_eq!(body["model"]["providerID"], "opencode");
        assert_eq!(body["model"]["id"], "gpt-5");
        assert!(body["prompt"].as_str().unwrap().contains("User: hello"));

        assert_eq!(
            parse_opencode(r#"{"data":{"text":"hello"}}"#).unwrap().text,
            "hello"
        );
    }

    #[test]
    fn surfaces_provider_error_messages() {
        let error = parse_openai(r#"{"error":{"message":"bad key"}}"#).unwrap_err();
        assert!(error.to_string().contains("bad key"));
        assert_eq!(provider_message(r#"{"error":{"message":"nope"}}"#), "nope");
        assert!(provider_message("plain failure").contains("plain failure"));
    }

    #[test]
    fn all_cloud_presets_validate_with_a_key() {
        for preset in PRESETS {
            if preset.id == "custom" {
                continue;
            }
            assert!(
                endpoint(&settings(preset)).is_ok(),
                "{} endpoint failed",
                preset.id
            );
        }
    }

    #[test]
    fn requests_include_the_map_tool_and_streaming_flag() {
        let request = ChatRequest {
            settings: settings(preset_by_id("openai").unwrap()),
            system: "system".to_owned(),
            messages: vec![ChatMessage::user("hello")],
        };
        let openai = serde_json::to_value(openai_body(&request)).unwrap();
        assert_eq!(openai["tools"][0]["type"], "function");
        assert_eq!(openai["tools"][0]["function"]["name"], MAP_TOOL_NAME);
        assert!(
            openai["tools"][0]["function"]["parameters"]["properties"]["actions"]["items"]
                ["properties"]["op"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .any(|op| op == "set_node_link")
        );
        let stream = serde_json::to_value(openai_stream_body(&request)).unwrap();
        assert_eq!(stream["stream"], true);
        assert_eq!(stream["tools"][0]["function"]["name"], MAP_TOOL_NAME);

        let anthropic = serde_json::to_value(anthropic_body(&request)).unwrap();
        assert_eq!(anthropic["tools"][0]["name"], MAP_TOOL_NAME);
        assert!(
            anthropic["tools"][0]["input_schema"]["properties"]["actions"].is_object(),
            "anthropic tool schema"
        );
        let stream = serde_json::to_value(anthropic_stream_body(&request)).unwrap();
        assert_eq!(stream["stream"], true);
        assert_eq!(stream["tools"][0]["name"], MAP_TOOL_NAME);
    }

    #[test]
    fn parses_native_tool_calls_as_plans() {
        let arguments = r#"{"reply":"linked","actions":[{"op":"set_node_link","node_id":"n1","link":"https://example.com"}]}"#;
        let body = serde_json::json!({
            "choices": [{"message": {"content": null, "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": MAP_TOOL_NAME, "arguments": arguments}
            }]}}]
        })
        .to_string();
        assert_eq!(parse_openai(&body).unwrap().text, arguments);

        let anthropic = serde_json::json!({
            "content": [
                {"type": "text", "text": "Working on it"},
                {"type": "tool_use", "id": "toolu_1", "name": MAP_TOOL_NAME,
                 "input": {"reply": "linked", "actions": []}}
            ]
        })
        .to_string();
        let parsed = parse_anthropic(&anthropic).unwrap();
        let plan: crate::action::Plan = serde_json::from_str(&parsed.text).unwrap();
        assert_eq!(plan.reply, "linked");
        assert!(plan.actions.is_empty());

        let other_tool = r#"{"content":[{"type":"tool_use","id":"x","name":"other","input":{"x":1}},{"type":"text","text":"fallback"}]}"#;
        assert_eq!(parse_anthropic(other_tool).unwrap().text, "fallback");
    }

    fn serve_once(content_type: &'static str, body: String) -> (String, thread::JoinHandle<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut request_body = vec![0u8; length];
            reader.read_exact(&mut request_body).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n{body}"
            )
            .unwrap();
            stream.flush().unwrap();
            serde_json::from_slice(&request_body).unwrap()
        });
        (format!("http://{address}/v1"), handle)
    }

    fn request_for(base_url: &str, preset_id: &str) -> ChatRequest {
        let mut settings = settings(preset_by_id(preset_id).unwrap());
        settings.base_url = base_url.to_owned();
        ChatRequest {
            settings,
            system: "system".to_owned(),
            messages: vec![ChatMessage::user("hello")],
        }
    }

    #[test]
    fn streams_openai_content_and_native_tool_arguments() {
        let body = [
            r#"data: {"choices":[{"delta":{"content":"{\"reply\":\"hel"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"lo\",\"actions\":[]}"}}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
            "data: [DONE]",
            "",
        ]
        .join("\n\n");
        let (base, server) = serve_once("text/event-stream", body);
        let request = request_for(&base, "openai");
        let mut deltas = Vec::new();
        let response = ProviderClient::new()
            .unwrap()
            .send_streaming(&request, &mut |delta| deltas.push(delta.to_owned()))
            .unwrap();
        assert_eq!(response.text, r#"{"reply":"hello","actions":[]}"#);
        assert_eq!(response.usage.input, Some(3));
        assert_eq!(response.usage.output, Some(2));
        assert_eq!(deltas.concat(), response.text);
        let sent = server.join().unwrap();
        assert_eq!(sent["stream"], true);
        assert_eq!(sent["tools"][0]["function"]["name"], MAP_TOOL_NAME);

        let body = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"reply\":\"made\","}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"actions\":[]}"}}]}}]}"#,
            "data: [DONE]",
            "",
        ]
        .join("\n\n");
        let (base, server) = serve_once("text/event-stream", body);
        let request = request_for(&base, "openai");
        let mut deltas = Vec::new();
        let response = ProviderClient::new()
            .unwrap()
            .send_streaming(&request, &mut |delta| deltas.push(delta.to_owned()))
            .unwrap();
        assert_eq!(response.text, r#"{"reply":"made","actions":[]}"#);
        assert_eq!(deltas.concat(), response.text);
        assert_eq!(server.join().unwrap()["stream"], true);
    }

    #[test]
    fn streaming_can_be_cancelled_before_and_during_a_response() {
        let request = request_for("http://127.0.0.1:9/v1", "openai");
        let cancelled = AtomicBool::new(true);
        let error = ProviderClient::new()
            .unwrap()
            .send_streaming_cancellable(&request, &cancelled, &mut |_| {})
            .unwrap_err();
        assert!(matches!(error, AiError::Cancelled));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            write!(
                stream,
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"hel\"}}}}]}}\n\n"
            )
            .unwrap();
            stream.flush().unwrap();
            thread::sleep(Duration::from_millis(250));
            let _ = stream.write_all(b"data: [DONE]\n\n");
        });
        let request = request_for(&format!("http://{address}/v1"), "openai");
        let cancelled = AtomicBool::new(false);
        let mut deltas = Vec::new();
        let error = ProviderClient::new()
            .unwrap()
            .send_streaming_cancellable(&request, &cancelled, &mut |delta| {
                deltas.push(delta.to_owned());
                cancelled.store(true, Ordering::Relaxed);
            })
            .unwrap_err();
        assert!(matches!(error, AiError::Cancelled));
        assert_eq!(deltas, ["hel"]);
        server.join().unwrap();
    }

    #[test]
    fn streams_anthropic_text_and_tool_input() {
        let body = [
            r#"event: message_start"#,
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":5}}}"#,
            "",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            "",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            "",
            r#"data: {"type":"message_delta","usage":{"output_tokens":4}}"#,
            "",
            r#"data: {"type":"message_stop"}"#,
            "",
        ]
        .join("\n");
        let (base, server) = serve_once("text/event-stream", body);
        let request = request_for(&base, "anthropic");
        let mut deltas = Vec::new();
        let response = ProviderClient::new()
            .unwrap()
            .send_streaming(&request, &mut |delta| deltas.push(delta.to_owned()))
            .unwrap();
        assert_eq!(response.text, "hi");
        assert_eq!(deltas, ["hi"]);
        assert_eq!(response.usage.input, Some(5));
        assert_eq!(response.usage.output, Some(4));
        let sent = server.join().unwrap();
        assert_eq!(sent["stream"], true);
        assert_eq!(sent["tools"][0]["name"], MAP_TOOL_NAME);

        let body = [
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"apply_map_plan","input":{}}}"#,
            "",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"reply\":\"ok\","}}"#,
            "",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"actions\":[]}"}}"#,
            "",
            r#"data: {"type":"message_stop"}"#,
            "",
        ]
        .join("\n");
        let (base, server) = serve_once("text/event-stream", body);
        let request = request_for(&base, "anthropic");
        let mut deltas = Vec::new();
        let response = ProviderClient::new()
            .unwrap()
            .send_streaming(&request, &mut |delta| deltas.push(delta.to_owned()))
            .unwrap();
        assert_eq!(response.text, r#"{"reply":"ok","actions":[]}"#);
        assert_eq!(deltas.concat(), response.text);
        server.join().unwrap();
    }
}
