//! OpenAI-compatible chat completions client + polish prompts.
//!
//! 提示词在 `prompts` 模块中维护：使用 `# 角色 / # 任务 / # 通用规则 / # 输出 / # 示例`
//! 段落式结构，每个 mode 有独立的 1-shot 示例。重写背景见 issue #47。

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use thiserror::Error;

use crate::types::{ChineseScriptPreference, OutputLanguagePreference, PolishMode, QaChatMessage};

const DEFAULT_TEMPERATURE: f32 = 0.3;
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;

const BODY_PREVIEW_LIMIT: usize = 200;
pub const CODEX_OAUTH_PROVIDER_ID: &str = "codex_oauth";
pub const CODEX_DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api";
pub const CODEX_DEFAULT_MODEL: &str = "gpt-5.3-codex-spark";
const CODEX_MIN_TOKEN_TTL_SECS: u64 = 60;
/// 首字之后，两个 chunk 之间的最大间隔。流一旦开始出字，chunk 间隔都是毫秒级——
/// 这么久没动静就是真卡住了（服务端挂起 / 中间链路断而没发 FIN），不是还在正常生成。
/// 这把尺子跟输入长度无关，所以是常量。
const POLISH_STREAM_IDLE_TIMEOUT_SECS: u64 = 20;
/// 润色客户端的连接硬顶。不承担业务语义（业务超时在调用点），纯粹兜住「服务端既不
/// 回数据也不断开」这类连接泄漏。取值远大于任何合理的润色时长。
const POLISH_CLIENT_HARD_CAP_SECS: u64 = 900;

/// 润色路径「等第一个正文字符」的动态预算。
///
/// 固定 30s 接不住推理模型：stepfun step-3.x-flash 这类在吐正文之前先跑一整段思考，
/// 思考时长随输入长度增长——7 分钟录音那条（1758 字）实测首字要 43~75s，30s 把还在
/// 正常进行的流拦腰砍断，用户拿回的是未润色的原始转写。注意这不是「模型出错」：
/// 服务端每次都返回了完整结果，是我们的判据太短。
///
/// 公式与 ASR 侧三个动态超时同款（`max(30, 系数 × 量 + 余量)`，见
/// `coordinator::whisper_transcribe_timeout` 一族）：`max(30, ceil(chars × 0.05) + 30)`。
/// 斜率取自实测——1758 字给到 118s，覆盖最坏的 75s 仍有余量；短输入落在 30s 地板上，
/// 与改动前逐字节一致。
pub(crate) fn polish_first_token_timeout_secs(input_chars: usize) -> Duration {
    let secs = ((input_chars as f64 * 0.05).ceil() as u64)
        .saturating_add(30)
        .max(DEFAULT_REQUEST_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// 流式润色的**两把尺子**，取代原先「整个请求 30s」这一把。
///
/// 用一把整请求超时管流式是语义错配：它分不清「模型还在正常吐字，只是这段稿子本来
/// 就长」和「服务端卡死了」，30s 一到把两者一起砍掉。拆成两个判据后：
/// - `first_token` 决定**用户盯着空屏干等的上限**（推理模型的思考期就落在这段里）；
/// - `idle` 决定**出字过程中卡多久算死**。
///
/// 总时长不再有单独上限：只要还在稳定出字，长稿就该让它写完。
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamingTimeouts {
    pub first_token: Duration,
    pub idle: Duration,
}

impl StreamingTimeouts {
    /// 按输入长度定首字预算，空闲预算取常量。
    pub(crate) fn for_input(input_chars: usize) -> Self {
        Self {
            first_token: polish_first_token_timeout_secs(input_chars),
            idle: Duration::from_secs(POLISH_STREAM_IDLE_TIMEOUT_SECS),
        }
    }
}

/// 一次润色调用的总预算 = 首字预算 + 把正文吐完的预算。
///
/// 出字阶段单独给一份 `max(30, ceil(chars × 0.03) + 20)`：系数比首字小，因为正文长度
/// 实测约为输入的 60%，且出字是连续流，不像首字那样要等一整段思考。非流式（重润色）
/// 路径只有这一个总预算可用——它拿不到「第一个字」这个中间信号。
pub(crate) fn polish_total_timeout_secs(input_chars: usize) -> Duration {
    let generation_secs = ((input_chars as f64 * 0.03).ceil() as u64)
        .saturating_add(20)
        .max(DEFAULT_REQUEST_TIMEOUT_SECS);
    polish_first_token_timeout_secs(input_chars) + Duration::from_secs(generation_secs)
}

#[derive(Clone, Debug)]
pub struct OpenAICompatibleConfig {
    pub provider_id: String,
    pub display_name: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub extra_headers: HashMap<String, String>,
    pub temperature: f32,
    pub request_timeout_secs: u64,
    /// true = 让支持的 OpenAI-compatible provider 启用推理 / 思考；
    /// false = 按渠道级官方参数关闭或压低思考。不做模型白名单判断，
    /// 但 OpenAI 官方渠道会跳过已知不支持 reasoning_effort 的普通 chat 模型。
    pub thinking_enabled: bool,
}

impl OpenAICompatibleConfig {
    pub fn new(
        provider_id: impl Into<String>,
        display_name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            display_name: display_name.into(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            extra_headers: HashMap::new(),
            temperature: DEFAULT_TEMPERATURE,
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
            thinking_enabled: false,
        }
    }

    pub fn with_thinking_enabled(mut self, enabled: bool) -> Self {
        self.thinking_enabled = enabled;
        self
    }

    pub fn with_extra_headers(mut self, headers: HashMap<String, String>) -> Self {
        self.extra_headers = headers;
        self
    }
}

#[derive(Debug, Error)]
pub enum LLMError {
    #[error("missing credentials")]
    MissingCredentials,
    #[error("network error: {0}")]
    Network(String),
    #[error("timeout")]
    Timeout,
    #[error("invalid response: status {status}, body: {body}")]
    InvalidResponse { status: u16, body: String },
    #[error("parse error: {0}")]
    ParseError(String),
    #[error("codex oauth credentials unavailable: {0}")]
    CodexAuth(String),
}

pub enum ActiveLLMProvider {
    OpenAI(OpenAICompatibleLLMProvider),
    Codex(CodexOAuthLLMProvider),
}

impl ActiveLLMProvider {
    /// v1 流式润色只在 OpenAI-compatible 走通；Codex 走 Responses API，shape 与
    /// chat completions SSE 不同，留给 v2。Gemini 在 coordinator.rs 路径上自己分流，
    /// 不进 ActiveLLMProvider 枚举。
    pub fn supports_streaming_polish(&self) -> bool {
        matches!(self, Self::OpenAI(_))
    }

    pub async fn polish_streaming<F, C>(
        &self,
        raw_text: &str,
        mode: PolishMode,
        hotwords: &[String],
        style_system_prompt: &str,
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
        prior_turns: &[(String, String)],
        on_delta: F,
        should_cancel: C,
    ) -> Result<String, LLMError>
    where
        F: Fn(&str) + Send + Sync,
        C: Fn() -> bool + Send + Sync,
    {
        match self {
            Self::OpenAI(provider) => {
                provider
                    .polish_streaming(
                        raw_text,
                        mode,
                        hotwords,
                        style_system_prompt,
                        working_languages,
                        chinese_script_preference,
                        output_language_preference,
                        front_app,
                        prior_turns,
                        on_delta,
                        should_cancel,
                    )
                    .await
            }
            Self::Codex(_) => Err(LLMError::Network(
                "streaming polish not implemented for codex provider (v1)".into(),
            )),
        }
    }

    pub async fn polish(
        &self,
        raw_text: &str,
        mode: PolishMode,
        hotwords: &[String],
        style_system_prompt: &str,
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
        prior_turns: &[(String, String)],
    ) -> Result<String, LLMError> {
        match self {
            Self::OpenAI(provider) => {
                provider
                    .polish(
                        raw_text,
                        mode,
                        hotwords,
                        style_system_prompt,
                        working_languages,
                        chinese_script_preference,
                        output_language_preference,
                        front_app,
                        prior_turns,
                    )
                    .await
            }
            Self::Codex(provider) => {
                provider
                    .polish(
                        raw_text,
                        mode,
                        hotwords,
                        style_system_prompt,
                        working_languages,
                        chinese_script_preference,
                        output_language_preference,
                        front_app,
                        prior_turns,
                    )
                    .await
            }
        }
    }

    pub async fn translate_to(
        &self,
        raw_text: &str,
        target_language: &str,
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
    ) -> Result<String, LLMError> {
        match self {
            Self::OpenAI(provider) => {
                provider
                    .translate_to(
                        raw_text,
                        target_language,
                        working_languages,
                        chinese_script_preference,
                        output_language_preference,
                        front_app,
                    )
                    .await
            }
            Self::Codex(provider) => {
                provider
                    .translate_to(
                        raw_text,
                        target_language,
                        working_languages,
                        chinese_script_preference,
                        output_language_preference,
                        front_app,
                    )
                    .await
            }
        }
    }

    pub async fn answer_chat_streaming<F, C>(
        &self,
        messages: &[QaChatMessage],
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
        on_delta: F,
        should_cancel: C,
    ) -> Result<String, LLMError>
    where
        F: Fn(&str) + Send + Sync,
        C: Fn() -> bool + Send + Sync,
    {
        match self {
            Self::OpenAI(provider) => {
                provider
                    .answer_chat_streaming(
                        messages,
                        working_languages,
                        chinese_script_preference,
                        output_language_preference,
                        front_app,
                        on_delta,
                        should_cancel,
                    )
                    .await
            }
            Self::Codex(provider) => {
                provider
                    .answer_chat_streaming(
                        messages,
                        working_languages,
                        chinese_script_preference,
                        output_language_preference,
                        front_app,
                        on_delta,
                        should_cancel,
                    )
                    .await
            }
        }
    }
}

pub struct OpenAICompatibleLLMProvider {
    config: OpenAICompatibleConfig,
    client: reqwest::Client,
    /// 润色专用客户端：**不带**按输入长度变化的整请求超时，只留一个防连接泄漏的
    /// 硬顶。真正的判据在调用点（流式两把尺子 / 非流式一个总预算）。
    ///
    /// 为什么不直接把 `client` 的 timeout 改成动态值：`cached_client` 以 timeout 为
    /// 缓存键，每句话长度不同就会造出一个新客户端，连接池全部作废——每次润色都要重新
    /// TLS 握手，正是那层缓存当初要消灭的成本。硬顶取常量，缓存键就只有一个。
    polish_client: reqwest::Client,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PolishSystemPromptAssembly {
    pub context_premise: String,
    pub hotword_block: String,
    pub history_instruction: String,
    pub effective_system_prompt: String,
    pub includes_context_premise: bool,
    pub includes_hotword_block: bool,
    pub includes_history_instruction: bool,
}

impl OpenAICompatibleLLMProvider {
    pub fn new(config: OpenAICompatibleConfig) -> Self {
        // Build reqwest client with the configured timeout. If client construction
        // fails for some reason (it should not on a normal target), fall back to
        // the default client so we still surface a useful error at request time.
        let client = http_client_builder(&config.base_url, config.request_timeout_secs)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let polish_client = http_client_builder(&config.base_url, POLISH_CLIENT_HARD_CAP_SECS)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            client,
            polish_client,
        }
    }

    pub fn config(&self) -> &OpenAICompatibleConfig {
        &self.config
    }

    pub async fn polish(
        &self,
        raw_text: &str,
        mode: PolishMode,
        hotwords: &[String],
        style_system_prompt: &str,
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
        prior_turns: &[(String, String)],
    ) -> Result<String, LLMError> {
        let (system_prompt, user_prompt) = compose_polish_prompts(
            raw_text,
            mode,
            hotwords,
            style_system_prompt,
            working_languages,
            chinese_script_preference,
            output_language_preference,
            front_app,
            !prior_turns.is_empty(),
        );
        log::info!(
            "[style-pack] llm polish assembled provider={} model={} mode={:?} base_prompt_chars={} effective_prompt_chars={} hotwords={} front_app={} prior_turns={}",
            self.config.provider_id,
            self.config.model,
            mode,
            style_system_prompt.chars().count(),
            system_prompt.chars().count(),
            hotwords.len(),
            front_app.is_some(),
            prior_turns.len()
        );
        // 预算随输入长度伸缩。写死 30s 时，7 分钟录音那条（1758 字）连着 3 次手动
        // 重润色都撞在同一堵墙上——模型每次都在正常干活，只是我们不肯多等。
        let budget = polish_total_timeout_secs(raw_text.chars().count());
        if prior_turns.is_empty() {
            self.chat_completion(&system_prompt, &user_prompt, budget)
                .await
        } else {
            self.chat_completion_with_polish_history(
                &system_prompt,
                prior_turns,
                &user_prompt,
                budget,
            )
            .await
        }
    }

    /// 润色路径的**流式**变体。Prompts 与 `polish()` 完全同源（共用 `compose_polish_prompts`
    /// + `build_polish_history_messages`），只是 body 开 `stream: true`，SSE 一帧一帧
    /// 喂给 `on_delta`。最终返回拼好的完整字符串供调用方写 history / 记词条命中。
    /// `should_cancel` 让上层在用户取消时立即 break SSE 读循环，避免烧 LLM quota。
    pub async fn polish_streaming<F, C>(
        &self,
        raw_text: &str,
        mode: PolishMode,
        hotwords: &[String],
        style_system_prompt: &str,
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
        prior_turns: &[(String, String)],
        on_delta: F,
        should_cancel: C,
    ) -> Result<String, LLMError>
    where
        F: Fn(&str) + Send + Sync,
        C: Fn() -> bool + Send + Sync,
    {
        let (system_prompt, user_prompt) = compose_polish_prompts(
            raw_text,
            mode,
            hotwords,
            style_system_prompt,
            working_languages,
            chinese_script_preference,
            output_language_preference,
            front_app,
            !prior_turns.is_empty(),
        );
        let messages = build_polish_history_messages(&system_prompt, prior_turns, &user_prompt);
        log::info!(
            "[llm] polish_streaming provider={} model={} prior_turns={} raw_chars={}",
            self.config.provider_id,
            self.config.model,
            prior_turns.len(),
            raw_text.chars().count()
        );
        self.chat_completion_messages_streaming(
            messages,
            StreamingTimeouts::for_input(raw_text.chars().count()),
            on_delta,
            should_cancel,
        )
        .await
    }

    /// 多轮划词追问，**流式**返回。`messages` 包含历史对话（user/assistant 交替），
    /// 最后一条必须是新一轮的 user 提问。第一条 user 消息里如果有选区，调用方应在
    /// content 里就把选区原文注入。`on_delta` 在每个 SSE chunk 到达时被调；最终返回
    /// 拼好的完整字符串（用于写入 messages 历史）。详见 issue #118 v2。
    pub async fn answer_chat_streaming<F, C>(
        &self,
        messages: &[QaChatMessage],
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
        on_delta: F,
        should_cancel: C,
    ) -> Result<String, LLMError>
    where
        F: Fn(&str) + Send + Sync,
        C: Fn() -> bool + Send + Sync,
    {
        let system_prompt = compose_qa_system_prompt(
            working_languages,
            chinese_script_preference,
            output_language_preference,
            front_app,
        );
        self.chat_completion_history_streaming(&system_prompt, messages, on_delta, should_cancel)
            .await
    }

    /// 把转写翻译成 `target_language`（前端从内置语言列表里选出来的原生名）。
    /// `working_languages` 与 `front_app` 作为前提注入头部。详见 issue #4 与 #116。
    pub async fn translate_to(
        &self,
        raw_text: &str,
        target_language: &str,
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        _output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
    ) -> Result<String, LLMError> {
        let (system_prompt, user_prompt) = compose_translate_prompts(
            raw_text,
            target_language,
            working_languages,
            chinese_script_preference,
            front_app,
        );
        // 翻译不在本次改动范围，沿用配置里的固定预算，行为与改动前一致。
        self.chat_completion(
            &system_prompt,
            &user_prompt,
            Duration::from_secs(self.config.request_timeout_secs),
        )
        .await
    }

    /// 多轮对话感知的 polish 路径。`prior_turns` 是按时间倒序（最新在前）的
    /// `(raw_transcript, polished_text)` 序列；这里反转成时间正序、然后展开
    /// 成 OpenAI chat completions 的多轮 `user` / `assistant` messages，最后一条
    /// 是当前 user prompt。LLM 会自然把 prior assistant 输出当成"我已说过、
    /// 不复读"。配合 system prompt 里的显式指令（prompts::polish_context_instruction）
    /// 共同保证不复读上文，仅把上文当语义上下文。
    async fn chat_completion_with_polish_history(
        &self,
        system_prompt: &str,
        prior_turns: &[(String, String)],
        user_prompt: &str,
        budget: Duration,
    ) -> Result<String, LLMError> {
        let url = chat_completions_url(&self.config.base_url);
        let messages = build_polish_history_messages(system_prompt, prior_turns, user_prompt);
        let body = self.chat_body(false, messages);

        log::info!(
            "[llm] POST {} provider={} model={} prior_turns={}",
            url,
            self.config.provider_id,
            self.config.model,
            prior_turns.len()
        );

        // 复用 send_and_extract 把 chat_completion 与本函数共享 HTTP / 解析路径。
        self.send_chat_request(&url, &body, budget).await
    }

    async fn chat_completion(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        budget: Duration,
    ) -> Result<String, LLMError> {
        let url = chat_completions_url(&self.config.base_url);
        let body = self.chat_body(
            false,
            vec![
                json!({ "role": "system", "content": system_prompt }),
                json!({ "role": "user", "content": user_prompt }),
            ],
        );

        log::info!(
            "[llm] POST {} provider={} model={}",
            url,
            self.config.provider_id,
            self.config.model
        );

        self.send_chat_request(&url, &body, budget).await
    }

    fn chat_body(&self, stream: bool, messages: Vec<Value>) -> Value {
        let mut body = json!({
            "model": self.config.model,
            "stream": stream,
            "messages": messages,
        });
        // GPT-6 Chat Completions may reject custom sampling with reasoning enabled.
        // Omitting temperature uses the provider default in both validation and real requests.
        if self.config.provider_id.trim() != "openai"
            || !is_openai_gpt6(&normalize_openai_model(&self.config.model))
        {
            body["temperature"] = json!(self.config.temperature);
        }
        apply_openai_compatible_thinking_control(&mut body, &self.config);
        body
    }

    /// 共用的 HTTP send + body 解析。chat_completion / chat_completion_with_polish_history
    /// 各自构造好 body 后都调到这里，避免 30 行 send/parse 重复。
    /// `budget` 是这一次调用的总预算，由调用点决定：润色按输入长度伸缩
    /// （`polish_total_timeout_secs`），翻译等其它路径沿用配置里的固定值。
    /// 客户端本身只带一个防连接泄漏的硬顶，业务判据全在这里。
    async fn send_chat_request(
        &self,
        url: &str,
        body: &serde_json::Value,
        budget: Duration,
    ) -> Result<String, LLMError> {
        match tokio::time::timeout(budget, self.send_chat_request_inner(url, body)).await {
            Ok(result) => result,
            Err(_) => {
                log::error!("[llm] request timed out after {budget:?}");
                Err(LLMError::Timeout)
            }
        }
    }

    async fn send_chat_request_inner(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<String, LLMError> {
        let mut request = self
            .polish_client
            .post(url)
            .header("Content-Type", "application/json");
        if !self.config.api_key.trim().is_empty() {
            request = request.header("Authorization", format!("Bearer {}", self.config.api_key));
        }
        for (k, v) in &self.config.extra_headers {
            request = request.header(k.as_str(), v.as_str());
        }
        let request = request.json(body);

        let response = send_with_transient_retry(request).await?;

        let status = response.status();
        let body_text = response
            .text()
            .await
            .map_err(|e| LLMError::Network(e.to_string()))?;

        let preview_end = BODY_PREVIEW_LIMIT.min(body_text.len());
        let preview = safe_str_slice(&body_text, preview_end);
        log::info!("[llm] HTTP {} body={}", status.as_u16(), preview);

        if !status.is_success() {
            return Err(LLMError::InvalidResponse {
                status: status.as_u16(),
                body: preview.to_string(),
            });
        }

        extract_assistant_content(&body_text)
    }

    /// 与 `chat_completion` 同条 HTTP 通路，但开 `stream: true` 并把 SSE chunk 一边
    /// 解析、一边通过 `on_delta` 推给调用方（用于实时把答案塞进浮窗气泡）。
    /// 最终返回拼好的完整字符串供调用方写入对话历史。
    async fn chat_completion_history_streaming<F, C>(
        &self,
        system_prompt: &str,
        history: &[QaChatMessage],
        on_delta: F,
        should_cancel: C,
    ) -> Result<String, LLMError>
    where
        F: Fn(&str) + Send + Sync,
        C: Fn() -> bool + Send + Sync,
    {
        let mut msgs: Vec<Value> = Vec::with_capacity(history.len() + 1);
        msgs.push(json!({ "role": "system", "content": system_prompt }));
        for m in history {
            msgs.push(json!({ "role": m.role, "content": m.content }));
        }

        let url = chat_completions_url(&self.config.base_url);
        let body = self.chat_body(true, msgs);

        log::info!(
            "[llm] POST {} provider={} model={} chat_turns={} stream=true",
            url,
            self.config.provider_id,
            self.config.model,
            history.len()
        );

        let mut request = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream");
        if !self.config.api_key.trim().is_empty() {
            request = request.header("Authorization", format!("Bearer {}", self.config.api_key));
        }
        for (k, v) in &self.config.extra_headers {
            request = request.header(k.as_str(), v.as_str());
        }
        let request = request.json(&body);

        let response = send_with_transient_retry(request).await?;

        let status = response.status();
        if !status.is_success() {
            // 失败时仍把 body 读一遍方便诊断
            let body_text = response
                .text()
                .await
                .map_err(|e| LLMError::Network(e.to_string()))?;
            let preview_end = BODY_PREVIEW_LIMIT.min(body_text.len());
            let preview = safe_str_slice(&body_text, preview_end);
            log::error!("[llm] HTTP {} body={}", status.as_u16(), preview);
            return Err(LLMError::InvalidResponse {
                status: status.as_u16(),
                body: preview.to_string(),
            });
        }

        // SSE 流：一帧 = 若干行，以 `\n\n` 分隔。每行如 `data: {...}` 或 `data: [DONE]`。
        // 一个 chunk() 可能包含半帧或多帧；用 buffer 累积后再按 `\n\n` 切。
        let mut response = response;
        let mut buffer = String::new();
        let mut utf8_pending: Vec<u8> = Vec::new();
        let mut full_text = String::new();
        let mut cancelled = false;
        loop {
            // 取消旗标：用户取消 / 关浮窗时立即 break，不再 drain HTTP body。
            // 否则 reqwest 会读完整个流（包括 LLM 后续 token）烧 quota。详见 issue #161。
            if should_cancel() {
                log::info!("[llm] stream cancelled by caller; breaking SSE loop");
                cancelled = true;
                break;
            }
            let chunk_opt = response
                .chunk()
                .await
                .map_err(|e| LLMError::Network(e.to_string()))?;
            let Some(chunk) = chunk_opt else { break };
            append_utf8_sse_chunk(&mut buffer, &mut utf8_pending, &chunk)?;

            while let Some(idx) = buffer.find("\n\n") {
                let event = buffer[..idx].to_string();
                buffer.drain(..idx + 2);
                for line in event.lines() {
                    let Some(payload) = line
                        .strip_prefix("data: ")
                        .or_else(|| line.strip_prefix("data:"))
                    else {
                        continue;
                    };
                    let payload = payload.trim();
                    if payload.is_empty() || payload == "[DONE]" {
                        continue;
                    }
                    let v: Value = match serde_json::from_str(payload) {
                        Ok(v) => v,
                        Err(e) => {
                            log::warn!(
                                "[llm] SSE parse skip: {e}; payload preview: {}",
                                safe_str_slice(payload, 80)
                            );
                            continue;
                        }
                    };
                    if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
                        if !delta.is_empty() {
                            full_text.push_str(delta);
                            on_delta(delta);
                        }
                    }
                }
            }
        }
        if !cancelled {
            finish_utf8_sse_chunks(&mut buffer, &mut utf8_pending)?;
        }

        log::info!(
            "[llm] HTTP 200 stream done; total chars={}",
            full_text.chars().count()
        );

        if full_text.is_empty() {
            return Err(LLMError::InvalidResponse {
                status: 200,
                body: "empty stream".to_string(),
            });
        }
        Ok(full_text)
    }

    /// 把已经构造好的 `messages` 列表（包含 system + 历史 + 当前 user）作为
    /// `stream: true` 的 body 发出去，SSE 一帧一帧解析。供 `polish_streaming` 复用，
    /// 跟 `chat_completion_history_streaming` 的 SSE 解析逻辑同款 —— 后者多了一步从
    /// `QaChatMessage[]` 装配 messages 的工作。
    async fn chat_completion_messages_streaming<F, C>(
        &self,
        messages: Vec<Value>,
        timeouts: StreamingTimeouts,
        on_delta: F,
        should_cancel: C,
    ) -> Result<String, LLMError>
    where
        F: Fn(&str) + Send + Sync,
        C: Fn() -> bool + Send + Sync,
    {
        let url = chat_completions_url(&self.config.base_url);
        let body = self.chat_body(true, messages);

        let mut request = self
            .polish_client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream");
        if !self.config.api_key.trim().is_empty() {
            request = request.header("Authorization", format!("Bearer {}", self.config.api_key));
        }
        for (k, v) in &self.config.extra_headers {
            request = request.header(k.as_str(), v.as_str());
        }
        let request = request.json(&body);

        let response = send_with_transient_retry(request).await?;

        let status = response.status();
        if !status.is_success() {
            let body_text = response
                .text()
                .await
                .map_err(|e| LLMError::Network(e.to_string()))?;
            let preview_end = BODY_PREVIEW_LIMIT.min(body_text.len());
            let preview = safe_str_slice(&body_text, preview_end);
            log::error!("[llm] streaming HTTP {} body={}", status.as_u16(), preview);
            return Err(LLMError::InvalidResponse {
                status: status.as_u16(),
                body: preview.to_string(),
            });
        }

        let mut response = response;
        let mut buffer = String::new();
        let mut utf8_pending: Vec<u8> = Vec::new();
        let mut full_text = String::new();
        let mut delta_count: u64 = 0;
        let mut cancelled = false;
        let stream_started = std::time::Instant::now();
        let mut first_content_at: Option<Duration> = None;
        loop {
            if should_cancel() {
                log::info!(
                    "[llm] polish stream cancelled by caller after {} deltas ({} chars); breaking SSE loop",
                    delta_count,
                    full_text.chars().count()
                );
                cancelled = true;
                break;
            }
            // 首字之前用「还剩多少首字预算」，首字之后用「两个 chunk 之间能空多久」。
            // 注意首字预算是从请求发出起算的**总量**，不随 chunk 到达而重置——推理模型
            // 思考期的 reasoning_content 是一串正常 chunk，若让它续命，用户干等就没有上限。
            let budget = match first_content_at {
                None => timeouts
                    .first_token
                    .saturating_sub(stream_started.elapsed()),
                Some(_) => timeouts.idle,
            };
            let chunk_opt = match tokio::time::timeout(budget, response.chunk()).await {
                Ok(result) => result.map_err(|e| LLMError::Network(e.to_string()))?,
                Err(_) => {
                    // 已经交给 on_delta 的字此刻就在用户屏幕上；上层 dictation 的 Failed
                    // 分支拿 typed_text 当 final_text，屏幕 / history / 剪贴板保持一致。
                    match first_content_at {
                        None => log::error!(
                            "[llm] polish stream timed out waiting for first content delta (budget {:?}); \
                             模型可能仍在思考——加长首字预算或换非推理模型",
                            timeouts.first_token
                        ),
                        Some(first) => log::error!(
                            "[llm] polish stream stalled {:?} after {} chars (first delta at {:?}); \
                             已落屏的字保留",
                            timeouts.idle,
                            full_text.chars().count(),
                            first
                        ),
                    }
                    return Err(LLMError::Timeout);
                }
            };
            let Some(chunk) = chunk_opt else { break };
            append_utf8_sse_chunk(&mut buffer, &mut utf8_pending, &chunk)?;

            while let Some(idx) = buffer.find("\n\n") {
                let event = buffer[..idx].to_string();
                buffer.drain(..idx + 2);
                for line in event.lines() {
                    let Some(payload) = line
                        .strip_prefix("data: ")
                        .or_else(|| line.strip_prefix("data:"))
                    else {
                        continue;
                    };
                    let payload = payload.trim();
                    if payload.is_empty() || payload == "[DONE]" {
                        continue;
                    }
                    let v: Value = match serde_json::from_str(payload) {
                        Ok(v) => v,
                        Err(e) => {
                            log::warn!(
                                "[llm] polish SSE parse skip: {e}; payload preview: {}",
                                safe_str_slice(payload, 80)
                            );
                            continue;
                        }
                    };
                    if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
                        if !delta.is_empty() {
                            if first_content_at.is_none() {
                                let elapsed = stream_started.elapsed();
                                first_content_at = Some(elapsed);
                                // 首字延迟是判断「模型思考太久」还是「网络卡住」的关键读数。
                                // 之前日志里没有它，7 分钟录音那次只能靠外部实测才量出 43s。
                                log::info!(
                                    "[llm] polish stream first content delta after {:.2}s (budget {:?})",
                                    elapsed.as_secs_f64(),
                                    timeouts.first_token
                                );
                            }
                            full_text.push_str(delta);
                            delta_count += 1;
                            on_delta(delta);
                        }
                    }
                }
            }
        }
        if !cancelled {
            finish_utf8_sse_chunks(&mut buffer, &mut utf8_pending)?;
        }

        log::info!(
            "[llm] polish stream done; total deltas={} chars={}",
            delta_count,
            full_text.chars().count()
        );

        if full_text.is_empty() {
            return Err(LLMError::InvalidResponse {
                status: 200,
                body: "empty polish stream".to_string(),
            });
        }
        Ok(full_text)
    }
}

#[derive(Clone, Debug)]
pub struct CodexOAuthConfig {
    pub base_url: String,
    pub model: String,
    pub auth_path: Option<PathBuf>,
    pub reasoning_effort: Option<String>,
    pub text_verbosity: Option<String>,
    pub request_timeout_secs: u64,
}

impl CodexOAuthConfig {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            base_url: CODEX_DEFAULT_BASE_URL.to_string(),
            model: normalize_codex_model(model.into().as_str()),
            auth_path: None,
            reasoning_effort: Some("medium".to_string()),
            text_verbosity: Some("medium".to_string()),
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_auth_path(mut self, auth_path: PathBuf) -> Self {
        self.auth_path = Some(auth_path);
        self
    }

    pub fn with_thinking_enabled(mut self, enabled: bool) -> Self {
        self.reasoning_effort = Some(if enabled { "medium" } else { "low" }.to_string());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexOAuthCredentials {
    pub access_token: String,
    pub account_id: String,
    pub expires_at_unix_secs: u64,
}

impl CodexOAuthCredentials {
    pub fn load_default() -> Result<Self, LLMError> {
        Self::load_from_path(&default_codex_auth_path())
    }

    pub fn load_from_path(path: &Path) -> Result<Self, LLMError> {
        let body = std::fs::read_to_string(path).map_err(|e| {
            LLMError::CodexAuth(format!("无法读取 Codex 登录文件 {}: {}", path.display(), e))
        })?;
        let json: Value = serde_json::from_str(&body)
            .map_err(|e| LLMError::CodexAuth(format!("Codex 登录文件不是合法 JSON: {}", e)))?;
        let tokens = json
            .get("tokens")
            .and_then(|v| v.as_object())
            .ok_or_else(|| LLMError::CodexAuth("Codex 登录文件缺少 tokens 对象".into()))?;
        let access_token = tokens
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| LLMError::CodexAuth("Codex 登录文件缺少 access_token".into()))?;
        let account_id = tokens
            .get("account_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| LLMError::CodexAuth("Codex 登录文件缺少 account_id".into()))?;

        let payload = decode_jwt_payload(access_token)?;
        let expires_at_unix_secs = payload
            .get("exp")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| LLMError::CodexAuth("Codex access token 缺少 exp".into()))?;
        let claim_account_id = payload
            .get("https://api.openai.com/auth.chatgpt_account_id")
            .and_then(|v| v.as_str())
            .map(str::trim);
        if claim_account_id.is_some_and(|claim| claim != account_id) {
            return Err(LLMError::CodexAuth(
                "Codex access token 的 account id 与 auth.json 不一致".into(),
            ));
        }
        let now = unix_now_secs();
        if expires_at_unix_secs <= now + CODEX_MIN_TOKEN_TTL_SECS {
            return Err(LLMError::CodexAuth(
                "Codex access token 已过期或即将过期，请先在 Codex CLI/App 重新登录".into(),
            ));
        }

        Ok(Self {
            access_token: access_token.to_string(),
            account_id: account_id.to_string(),
            expires_at_unix_secs,
        })
    }
}

pub struct CodexOAuthLLMProvider {
    config: CodexOAuthConfig,
    client: reqwest::Client,
}

impl CodexOAuthLLMProvider {
    pub fn new(config: CodexOAuthConfig) -> Self {
        let client = http_client_builder(&config.base_url, config.request_timeout_secs)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { config, client }
    }

    pub fn config(&self) -> &CodexOAuthConfig {
        &self.config
    }

    pub async fn polish(
        &self,
        raw_text: &str,
        mode: PolishMode,
        hotwords: &[String],
        style_system_prompt: &str,
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
        prior_turns: &[(String, String)],
    ) -> Result<String, LLMError> {
        let (system_prompt, user_prompt) = compose_polish_prompts(
            raw_text,
            mode,
            hotwords,
            style_system_prompt,
            working_languages,
            chinese_script_preference,
            output_language_preference,
            front_app,
            !prior_turns.is_empty(),
        );
        log::info!(
            "[style-pack] llm polish assembled provider=codex-oauth model={} mode={:?} base_prompt_chars={} effective_prompt_chars={} hotwords={} front_app={} prior_turns={}",
            self.config.model,
            mode,
            style_system_prompt.chars().count(),
            system_prompt.chars().count(),
            hotwords.len(),
            front_app.is_some(),
            prior_turns.len()
        );
        let messages = build_polish_history_messages(&system_prompt, prior_turns, &user_prompt);
        self.codex_responses(messages, |_| {}, || false).await
    }

    pub async fn translate_to(
        &self,
        raw_text: &str,
        target_language: &str,
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        _output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
    ) -> Result<String, LLMError> {
        let mut system_prompt = prompts::translate_system_prompt(target_language);
        if let Some(premise) = context_premise(
            working_languages,
            chinese_script_preference,
            OutputLanguagePreference::Auto,
            front_app,
        ) {
            system_prompt = format!("{}\n\n{}", premise, system_prompt);
        }
        let messages = vec![
            json!({ "role": "system", "content": system_prompt }),
            json!({ "role": "user", "content": prompts::user_prompt(raw_text) }),
        ];
        self.codex_responses(messages, |_| {}, || false).await
    }

    pub async fn answer_chat_streaming<F, C>(
        &self,
        messages: &[QaChatMessage],
        working_languages: &[String],
        chinese_script_preference: ChineseScriptPreference,
        output_language_preference: OutputLanguagePreference,
        front_app: Option<&str>,
        on_delta: F,
        should_cancel: C,
    ) -> Result<String, LLMError>
    where
        F: Fn(&str) + Send + Sync,
        C: Fn() -> bool + Send + Sync,
    {
        let mut system_prompt = prompts::qa_system_prompt();
        if let Some(premise) = context_premise(
            working_languages,
            chinese_script_preference,
            output_language_preference,
            front_app,
        ) {
            system_prompt = format!("{}\n\n{}", premise, system_prompt);
        }

        let mut request_messages = Vec::with_capacity(messages.len() + 1);
        request_messages.push(json!({ "role": "system", "content": system_prompt }));
        for message in messages {
            request_messages.push(json!({ "role": message.role, "content": message.content }));
        }
        self.codex_responses(request_messages, on_delta, should_cancel)
            .await
    }

    async fn codex_responses<F, C>(
        &self,
        messages: Vec<Value>,
        on_delta: F,
        should_cancel: C,
    ) -> Result<String, LLMError>
    where
        F: Fn(&str) + Send + Sync,
        C: Fn() -> bool + Send + Sync,
    {
        let auth_path = self
            .config
            .auth_path
            .clone()
            .unwrap_or_else(default_codex_auth_path);
        let creds = CodexOAuthCredentials::load_from_path(&auth_path)?;
        let url = codex_responses_url(&self.config.base_url);
        let mut body = json!({
            "model": normalize_codex_model(&self.config.model),
            "store": false,
            "stream": true,
            "input": codex_input_from_chat_messages(&messages),
            "include": ["reasoning.encrypted_content"],
            "instructions": "You are OpenLess' text polishing assistant. Follow the developer messages exactly and return only the final user-visible text.",
        });
        if let Some(effort) = self.config.reasoning_effort.as_deref() {
            body["reasoning"] = json!({ "effort": effort });
        }
        if let Some(verbosity) = self.config.text_verbosity.as_deref() {
            body["text"] = json!({ "verbosity": verbosity });
        }

        log::info!(
            "[llm] POST {} provider={} model={} stream=true",
            url,
            CODEX_OAUTH_PROVIDER_ID,
            self.config.model
        );

        let request = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .header("Authorization", format!("Bearer {}", creds.access_token))
            .header("chatgpt-account-id", creds.account_id)
            .header("OpenAI-Beta", "responses=experimental")
            .header("originator", "codex_cli_rs")
            .json(&body);
        let response = match request.send().await {
            Ok(r) => r,
            Err(e) => {
                if e.is_timeout() {
                    return Err(LLMError::Timeout);
                }
                return Err(LLMError::Network(e.to_string()));
            }
        };

        let status = response.status();
        if !status.is_success() {
            let body_text = response
                .text()
                .await
                .map_err(|e| LLMError::Network(e.to_string()))?;
            let preview_end = BODY_PREVIEW_LIMIT.min(body_text.len());
            let preview = safe_str_slice(&body_text, preview_end);
            log::error!("[llm] codex HTTP {} body={}", status.as_u16(), preview);
            return Err(LLMError::InvalidResponse {
                status: status.as_u16(),
                body: preview.to_string(),
            });
        }

        let mut response = response;
        let mut buffer = String::new();
        let mut utf8_pending: Vec<u8> = Vec::new();
        let mut full_text = String::new();
        let mut final_text = String::new();
        let mut cancelled = false;
        loop {
            if should_cancel() {
                log::info!("[llm] codex stream cancelled by caller; breaking SSE loop");
                cancelled = true;
                break;
            }
            let chunk_opt = response
                .chunk()
                .await
                .map_err(|e| LLMError::Network(e.to_string()))?;
            let Some(chunk) = chunk_opt else { break };
            append_utf8_sse_chunk(&mut buffer, &mut utf8_pending, &chunk)?;

            while let Some(idx) = buffer.find("\n\n") {
                let event = buffer[..idx].to_string();
                buffer.drain(..idx + 2);
                handle_codex_sse_event(&event, &mut full_text, &mut final_text, &on_delta);
            }
        }
        if !cancelled {
            finish_utf8_sse_chunks(&mut buffer, &mut utf8_pending)?;
        }
        if !buffer.trim().is_empty() {
            handle_codex_sse_event(&buffer, &mut full_text, &mut final_text, &on_delta);
        }

        if full_text.is_empty() && !final_text.is_empty() {
            full_text = final_text;
        }
        log::info!(
            "[llm] codex HTTP 200 stream done; total chars={}",
            full_text.chars().count()
        );
        if full_text.is_empty() {
            return Err(LLMError::InvalidResponse {
                status: 200,
                body: "empty stream".to_string(),
            });
        }
        Ok(clean_polish_output(&full_text))
    }
}

fn append_utf8_sse_chunk(
    buffer: &mut String,
    pending: &mut Vec<u8>,
    chunk: &[u8],
) -> Result<(), LLMError> {
    pending.extend_from_slice(chunk);
    drain_complete_utf8(buffer, pending)
}

fn finish_utf8_sse_chunks(buffer: &mut String, pending: &mut Vec<u8>) -> Result<(), LLMError> {
    drain_complete_utf8(buffer, pending)?;
    if pending.is_empty() {
        Ok(())
    } else {
        Err(LLMError::Network(
            "non-utf8 SSE chunk: stream ended in the middle of a UTF-8 codepoint".to_string(),
        ))
    }
}

fn drain_complete_utf8(buffer: &mut String, pending: &mut Vec<u8>) -> Result<(), LLMError> {
    loop {
        match std::str::from_utf8(pending) {
            Ok(s) => {
                buffer.push_str(s);
                pending.clear();
                return Ok(());
            }
            Err(e) => {
                let valid_up_to = e.valid_up_to();
                if valid_up_to > 0 {
                    let valid = std::str::from_utf8(&pending[..valid_up_to]).expect("valid prefix");
                    buffer.push_str(valid);
                    pending.drain(..valid_up_to);
                    continue;
                }
                if e.error_len().is_none() {
                    return Ok(());
                }
                return Err(LLMError::Network(format!("non-utf8 SSE chunk: {e}")));
            }
        }
    }
}

/// Slice up to `end` bytes off `s`, but don't split a UTF-8 codepoint.
pub(crate) fn safe_str_slice(s: &str, end: usize) -> &str {
    if end >= s.len() {
        return s;
    }
    let mut cut = end;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

/// 构造对话感知 polish 的 chat completions 消息数组。
///
/// 不变量：
/// 1. **第 0 条**永远是 `system`（含 \[system_prompt\] 整段，含 polish_context_instruction
///    "不要复读"指令——由调用方拼好传入）。
/// 2. **prior_turns 按时间倒序**（最新在前）作为入参——这里反转成时间正序喂给 chat：
///    最老的 prior 在前、最新的 prior 在后、当前要润色的 user_prompt 在最末。
/// 3. **每对 prior 展开成 (role=user, role=assistant)**：raw 走 user_prompt 包装、
///    polished 直接当 assistant 输出。LLM 据此把 polished 当成"我已经回答过的内容"，
///    自然不会复读。
/// 4. **最后一条** 永远是 role=user（当前要润色的 raw_text 包装后的 user_prompt）。
///
/// 抽出独立函数纯粹是为了可单测——见 polish::tests::build_polish_history_messages_*。
fn build_polish_history_messages(
    system_prompt: &str,
    prior_turns: &[(String, String)],
    user_prompt: &str,
) -> Vec<serde_json::Value> {
    let mut messages: Vec<serde_json::Value> = Vec::with_capacity(prior_turns.len() * 2 + 2);
    messages.push(json!({ "role": "system", "content": system_prompt }));
    // prior_turns 按时间倒序（newest-first），反转成正序喂给 chat。
    for (raw, polished) in prior_turns.iter().rev() {
        messages.push(json!({ "role": "user", "content": prompts::user_prompt(raw) }));
        messages.push(json!({ "role": "assistant", "content": polished }));
    }
    messages.push(json!({ "role": "user", "content": user_prompt }));
    messages
}

fn chat_completions_url(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.ends_with("/chat/completions") {
        return trimmed.to_string();
    }
    let without_trailing = trimmed.strip_suffix('/').unwrap_or(trimmed);
    format!("{}/chat/completions", without_trailing)
}

pub(crate) fn http_client_builder(base_url: &str, timeout_secs: u64) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder().timeout(Duration::from_secs(timeout_secs));
    if should_bypass_proxy_for_base_url(base_url) {
        builder.no_proxy()
    } else {
        builder
    }
}

/// 发请求 + 网络抖动 retry：**只**对 `is_connect()` / `is_request()` 这两类「服务端
/// 必然没收到」的失败重试一次。`is_timeout()` 故意**不**重试——超时时服务端可能已经
/// 在处理请求并扣计费（LLM completion 是非幂等动作），重试会导致重复 billing + 重复
/// completion。HTTP 4xx/5xx 不在这里触发——那些走 response.status() 分支单独处理。
///
/// 调用前提：传入的 RequestBuilder body 必须是内存型（json / form），不能是 stream
/// reader——retry 用 `try_clone()` 复制 RequestBuilder，stream body 不支持。
///
/// 对流式 SSE 路径 retry 是安全的：connect / request 类失败发生在 TCP 握手 / HTTP
/// 请求写出阶段，response 还没回 → on_delta 必然未被调用 → 不会有「已流式输出的字
/// 被重复」的问题。
async fn send_with_transient_retry(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, LLMError> {
    const RETRY_DELAY_MS: u64 = 500;
    let Some(initial) = request.try_clone() else {
        log::warn!("[llm] request body not clonable, skipping transient retry");
        return match request.send().await {
            Ok(r) => Ok(r),
            Err(e) if e.is_timeout() => Err(LLMError::Timeout),
            Err(e) => Err(LLMError::Network(e.to_string())),
        };
    };
    match initial.send().await {
        Ok(r) => Ok(r),
        Err(e) if e.is_connect() || e.is_request() => {
            log::warn!(
                "[llm] send transient failure, retry in {}ms: {}",
                RETRY_DELAY_MS,
                e
            );
            tokio::time::sleep(Duration::from_millis(RETRY_DELAY_MS)).await;
            match request.send().await {
                Ok(r) => Ok(r),
                Err(e2) => {
                    if e2.is_timeout() {
                        Err(LLMError::Timeout)
                    } else {
                        Err(LLMError::Network(e2.to_string()))
                    }
                }
            }
        }
        Err(e) => {
            if e.is_timeout() {
                Err(LLMError::Timeout)
            } else {
                Err(LLMError::Network(e.to_string()))
            }
        }
    }
}

fn should_bypass_proxy_for_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn codex_responses_url(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.ends_with("/codex/responses") {
        return trimmed.to_string();
    }
    let without_trailing = trimmed.strip_suffix('/').unwrap_or(trimmed);
    format!("{}/codex/responses", without_trailing)
}

fn default_codex_auth_path() -> PathBuf {
    if let Ok(path) = std::env::var("OPENLESS_CODEX_AUTH_PATH") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    default_codex_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codex")
        .join("auth.json")
}

fn default_codex_home_dir() -> Option<PathBuf> {
    if let Some(home) = non_empty_env_path("HOME") {
        return Some(home);
    }
    if let Some(userprofile) = non_empty_env_path("USERPROFILE") {
        return Some(userprofile);
    }
    let drive = std::env::var_os("HOMEDRIVE")?;
    let path = std::env::var_os("HOMEPATH")?;
    let drive = drive.to_string_lossy();
    let path = path.to_string_lossy();
    if drive.trim().is_empty() || path.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(format!("{drive}{path}")))
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

fn normalize_codex_model(model: &str) -> String {
    let trimmed = model.trim();
    let normalized = trimmed
        .rsplit_once('/')
        .map(|(_, tail)| tail.trim())
        .unwrap_or(trimmed);
    if normalized.is_empty() {
        CODEX_DEFAULT_MODEL.to_string()
    } else {
        normalized.to_string()
    }
}

fn codex_input_from_chat_messages(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .filter_map(|message| {
            let role = message.get("role").and_then(|v| v.as_str())?;
            let text = message.get("content").and_then(|v| v.as_str())?;
            let (codex_role, content_type) = match role {
                "system" => ("developer", "input_text"),
                "assistant" => ("assistant", "output_text"),
                _ => ("user", "input_text"),
            };
            Some(json!({
                "type": "message",
                "role": codex_role,
                "content": [{ "type": content_type, "text": text }],
            }))
        })
        .collect()
}

fn handle_codex_sse_event<F>(
    event: &str,
    full_text: &mut String,
    final_text: &mut String,
    on_delta: &F,
) where
    F: Fn(&str) + Send + Sync,
{
    for line in event.lines() {
        let Some(payload) = line
            .strip_prefix("data: ")
            .or_else(|| line.strip_prefix("data:"))
        else {
            continue;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let v: Value = match serde_json::from_str(payload) {
            Ok(v) => v,
            Err(e) => {
                log::warn!(
                    "[llm] codex SSE parse skip: {e}; payload preview: {}",
                    safe_str_slice(payload, 80)
                );
                continue;
            }
        };
        if let Some(delta) = extract_codex_text_delta(&v) {
            if !delta.is_empty() {
                full_text.push_str(delta);
                on_delta(delta);
            }
        }
        let event_type = v.get("type").and_then(|t| t.as_str()).unwrap_or_default();
        if matches!(event_type, "response.done" | "response.completed") {
            if let Some(text) = extract_codex_response_text(v.get("response").unwrap_or(&v)) {
                *final_text = text;
            }
        }
    }
}

fn extract_codex_text_delta(event: &Value) -> Option<&str> {
    let event_type = event
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if !(event_type.ends_with("output_text.delta") || event_type.ends_with("text.delta")) {
        return None;
    }
    event
        .get("delta")
        .and_then(|v| v.as_str())
        .or_else(|| event.get("text").and_then(|v| v.as_str()))
}

fn extract_codex_response_text(response: &Value) -> Option<String> {
    if let Some(text) = response.get("output_text").and_then(|v| v.as_str()) {
        return Some(clean_polish_output(text));
    }

    let mut pieces = Vec::new();
    let output = response.get("output").and_then(|v| v.as_array())?;
    for item in output {
        if item.get("type").and_then(|v| v.as_str()) != Some("message") {
            continue;
        }
        let Some(content) = item.get("content").and_then(|v| v.as_array()) else {
            continue;
        };
        for part in content {
            let text = part
                .get("text")
                .and_then(|v| v.as_str())
                .or_else(|| part.get("content").and_then(|v| v.as_str()));
            if let Some(text) = text {
                pieces.push(text);
            }
        }
    }
    if pieces.is_empty() {
        None
    } else {
        Some(clean_polish_output(&pieces.join("")))
    }
}

fn decode_jwt_payload(token: &str) -> Result<Value, LLMError> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| LLMError::CodexAuth("Codex access token 不是 JWT 格式".into()))?;
    let bytes = decode_base64_url(payload)
        .map_err(|e| LLMError::CodexAuth(format!("Codex access token payload 解码失败: {e}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| LLMError::CodexAuth(format!("Codex access token payload 不是合法 JSON: {e}")))
}

fn decode_base64_url(input: &str) -> Result<Vec<u8>, String> {
    let mut buffer = 0u32;
    let mut bits = 0u8;
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => continue,
            _ => return Err(format!("invalid base64url byte 0x{byte:02x}")),
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn apply_openai_compatible_thinking_control(body: &mut Value, config: &OpenAICompatibleConfig) {
    match openai_compatible_thinking_control(&config.provider_id) {
        Some(ThinkingControl::ReasoningEffort) => {
            // OpenAI 官方 Chat Completions 只在推理模型族接受 reasoning_effort；
            // 普通 chat 模型会直接 400。其它兼容渠道按渠道声明继续下发。
            let effort = if config.provider_id.trim() == "openai" {
                openai_chat_reasoning_effort(&config.model, config.thinking_enabled)
            } else {
                Some(if config.thinking_enabled {
                    "medium"
                } else {
                    "low"
                })
            };
            if let Some(effort) = effort {
                body["reasoning_effort"] = json!(effort);
            }
        }
        Some(ThinkingControl::EnableThinking) => {
            body["enable_thinking"] = json!(config.thinking_enabled);
        }
        Some(ThinkingControl::OpenRouterReasoning) => {
            body["reasoning"] = json!({
                "effort": if config.thinking_enabled { "medium" } else { "none" },
                // OpenLess 的 QA/润色输出只展示最终答案；推理内容即使生成，也不应进 UI。
                "exclude": true,
            });
        }
        Some(ThinkingControl::DeepSeekThinking) => {
            body["thinking"] = json!({
                "type": if config.thinking_enabled { "enabled" } else { "disabled" },
            });
        }
        None => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThinkingControl {
    ReasoningEffort,
    EnableThinking,
    OpenRouterReasoning,
    DeepSeekThinking,
}

fn openai_compatible_thinking_control(provider_id: &str) -> Option<ThinkingControl> {
    match provider_id.trim() {
        "deepseek" => Some(ThinkingControl::DeepSeekThinking),
        "openrouterFree" => Some(ThinkingControl::OpenRouterReasoning),
        "alibabaCoding" => Some(ThinkingControl::EnableThinking),
        "openai" | "codingPlanX" => Some(ThinkingControl::ReasoningEffort),
        _ => None,
    }
}

fn normalize_openai_model(model: &str) -> String {
    let normalized = model.trim().to_ascii_lowercase();
    normalized
        .strip_prefix("openai/")
        .map(str::to_owned)
        .unwrap_or(normalized)
}

fn is_openai_gpt6(model: &str) -> bool {
    model
        .strip_prefix("gpt-6")
        .is_some_and(|suffix| suffix.starts_with(['-', '.']))
}

fn is_openai_model_or_snapshot(model: &str, id: &str) -> bool {
    model == id
        || model.strip_prefix(id).is_some_and(|suffix| {
            let b = suffix.as_bytes();
            b.len() == 11
                && b.iter().enumerate().all(|(i, c)| match i {
                    0 | 5 | 8 => *c == b'-',
                    _ => c.is_ascii_digit(),
                })
        })
}

fn openai_chat_reasoning_effort(model: &str, thinking_enabled: bool) -> Option<&'static str> {
    let normalized = normalize_openai_model(model);

    // The supported minimum differs by model. Don't guess a value for new aliases.
    for (id, minimum) in [
        ("gpt-6-luna", "none"),
        ("gpt-6-sol", "none"),
        ("gpt-6.1-terra", "none"),
        ("gpt-6-astra", "low"),
        ("gpt-6.1-sol", "low"),
        ("gpt-6.2-astra", "low"),
        ("gpt-6.2-sol", "low"),
    ] {
        if is_openai_model_or_snapshot(&normalized, id) {
            return Some(if thinking_enabled { "medium" } else { minimum });
        }
    }

    if normalized.starts_with("gpt-5-pro") {
        return Some("high");
    }

    if normalized.starts_with("o1")
        || normalized.starts_with("o3")
        || normalized.starts_with("o4")
        || normalized.starts_with("gpt-5")
    {
        Some(if thinking_enabled { "medium" } else { "low" })
    } else {
        None
    }
}

/// 把 working_languages + front_app 拼成 system prompt 头部前提：
///     # 上下文
///     用户的工作语言：…
///     当前前台应用：…（请按这个 app 的常见沟通风格调整语气）
///
/// 两个字段都空时返回 None，调用方就不拼前缀。详见 issue #4 / #116。
fn context_premise(
    working_languages: &[String],
    chinese_script_preference: ChineseScriptPreference,
    output_language_preference: OutputLanguagePreference,
    front_app: Option<&str>,
) -> Option<String> {
    let langs: Vec<&str> = working_languages
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let app = front_app.map(str::trim).filter(|s| !s.is_empty());

    let script_line = match chinese_script_preference {
        ChineseScriptPreference::Simplified => Some(
            "中文输出偏好：简体中文。若最终输出包含中文，请统一使用简体字形（不要混用繁体）。"
                .to_string(),
        ),
        ChineseScriptPreference::Traditional => Some(
            "中文输出偏好：繁体中文。若最终输出包含中文，请统一使用繁体字形（不要混用简体）。"
                .to_string(),
        ),
        ChineseScriptPreference::Auto => None,
    };

    let output_language_line = match output_language_preference {
        OutputLanguagePreference::ZhCn => {
            Some("最终输出语言偏好：简体中文。若回答可用中文表达，请优先使用简体中文。".to_string())
        }
        OutputLanguagePreference::ZhTw => {
            Some("最終輸出語言偏好：繁體中文。若回答可用中文表達，請優先使用繁體中文。".to_string())
        }
        OutputLanguagePreference::En => Some(
            "Output language preference: English. Prefer English when producing the final answer."
                .to_string(),
        ),
        OutputLanguagePreference::Ja => Some(
            "出力言語の優先設定：日本語。最終回答は可能な限り日本語で出力してください。"
                .to_string(),
        ),
        OutputLanguagePreference::Ko => {
            Some("출력 언어 선호: 한국어. 최종 답변은 가능하면 한국어로 작성해 주세요.".to_string())
        }
        OutputLanguagePreference::Auto => None,
    };

    if langs.is_empty() && app.is_none() && script_line.is_none() && output_language_line.is_none()
    {
        return None;
    }

    let mut lines = vec!["# 上下文".to_string()];
    if !langs.is_empty() {
        lines.push(format!(
            "用户的工作语言：{}。处理任何文本时请把这一前提带进考虑（识别专名、判定语气、决定写法）。",
            langs.join("、")
        ));
    }
    if let Some(name) = app {
        lines.push(format!(
            "当前前台应用：{name}。请按这个应用的常见沟通风格调整语气——例如邮件类 app 偏正式、聊天类 app 偏口语、IDE / 文档类 app 偏技术或结构化。\u{4E0D}主动加入与用户原意无关的客套话。"
        ));
    }
    if let Some(line) = script_line {
        lines.push(line);
    }
    if let Some(line) = output_language_line {
        lines.push(line);
    }
    Some(lines.join("\n"))
}

/// 把 polish 输入参数装配成 `(system_prompt, user_prompt)` 二元组。
///
/// 抽出来是为了让 OpenAI 兼容客户端 (本文件) 和谷歌原生 Gemini 客户端
/// (`llm_gemini.rs`) 共享同一套 prompt 装配规则——不再担心两路 LLM
/// 在 `system_prompt` 拼接顺序、context_premise 注入时机、
/// polish_context_instruction 追加条件上慢慢漂移。
pub(crate) fn compose_polish_prompts(
    raw_text: &str,
    _mode: PolishMode,
    hotwords: &[String],
    style_system_prompt: &str,
    working_languages: &[String],
    chinese_script_preference: ChineseScriptPreference,
    _output_language_preference: OutputLanguagePreference,
    front_app: Option<&str>,
    has_prior_turns: bool,
) -> (String, String) {
    let mut system_prompt = compose_system_prompt(style_system_prompt, hotwords);
    if let Some(premise) = context_premise(
        working_languages,
        chinese_script_preference,
        OutputLanguagePreference::Auto,
        front_app,
    ) {
        system_prompt = format!("{}\n\n{}", premise, system_prompt);
    }
    // 多轮上下文模式：把"上一轮的指令是什么、不要复读上一轮答案"明确写进
    // system prompt，配合 chat structure 让 LLM 自然不重复历史输出。
    if has_prior_turns {
        system_prompt = format!(
            "{}\n\n{}",
            system_prompt,
            prompts::polish_context_instruction()
        );
    }
    let user_prompt = prompts::user_prompt(raw_text);
    (system_prompt, user_prompt)
}

/// 翻译路径的 `(system_prompt, user_prompt)` 装配——和 polish 一样供两路 LLM 客户端共用。
/// 翻译模式以 `target_language` 为唯一输出语言约束，OutputLanguagePreference 在这里被
/// 强制设为 Auto 以避免 UI 偏好（如 ja）与 target_language（如 en）冲突。
pub(crate) fn assemble_polish_system_prompt(
    style_system_prompt: &str,
    hotwords: &[String],
    working_languages: &[String],
    chinese_script_preference: ChineseScriptPreference,
    output_language_preference: OutputLanguagePreference,
    front_app: Option<&str>,
    has_prior_turns: bool,
) -> PolishSystemPromptAssembly {
    let (effective_system_prompt, _) = compose_polish_prompts(
        "",
        PolishMode::Light,
        hotwords,
        style_system_prompt,
        working_languages,
        chinese_script_preference,
        output_language_preference,
        front_app,
        has_prior_turns,
    );
    let context_premise = context_premise(
        working_languages,
        chinese_script_preference,
        OutputLanguagePreference::Auto,
        front_app,
    )
    .unwrap_or_default();
    let hotword_block = compose_hotword_block_preview(hotwords);
    let history_instruction = if has_prior_turns {
        prompts::polish_context_instruction().to_string()
    } else {
        String::new()
    };
    let includes_hotword_block = !hotword_block.is_empty();
    let includes_context_premise = !context_premise.is_empty();
    PolishSystemPromptAssembly {
        context_premise,
        hotword_block,
        history_instruction,
        effective_system_prompt,
        includes_context_premise,
        includes_hotword_block,
        includes_history_instruction: has_prior_turns,
    }
}

pub(crate) fn compose_translate_prompts(
    raw_text: &str,
    target_language: &str,
    working_languages: &[String],
    chinese_script_preference: ChineseScriptPreference,
    front_app: Option<&str>,
) -> (String, String) {
    let mut system_prompt = prompts::translate_system_prompt(target_language);
    if let Some(premise) = context_premise(
        working_languages,
        chinese_script_preference,
        OutputLanguagePreference::Auto,
        front_app,
    ) {
        system_prompt = format!("{}\n\n{}", premise, system_prompt);
    }
    let user_prompt = prompts::user_prompt(raw_text);
    (system_prompt, user_prompt)
}

/// QA 划词问答的 system_prompt 装配。两路 LLM 客户端共用。
pub(crate) fn compose_qa_system_prompt(
    working_languages: &[String],
    chinese_script_preference: ChineseScriptPreference,
    output_language_preference: OutputLanguagePreference,
    front_app: Option<&str>,
) -> String {
    let mut system_prompt = prompts::qa_system_prompt();
    if let Some(premise) = context_premise(
        working_languages,
        chinese_script_preference,
        output_language_preference,
        front_app,
    ) {
        system_prompt = format!("{}\n\n{}", premise, system_prompt);
    }
    system_prompt
}

/// 构建「热词 + 错别字纠错」模块文本：agent-style 措辞，把模型当成接到一段 ASR 转写
/// 的写作助手，明确告诉它「输入可能有错别字，按这个列表 + 上下文修正」。
///
/// 内置 default prompt 里的 `{{HOTWORDS}}` 占位符被这段文本替换；用户自定义 prompt
/// 没占位符时 compose_system_prompt 兜底拼到末尾。
///
/// 这段文本 100% 对齐 compose_hotword_block_preview，让 Style Pack 设置页的预览跟
/// 实际发给 LLM 的 prompt 一致。
fn build_hotword_block(hotwords: &[String]) -> String {
    let cleaned: Vec<String> = hotwords
        .iter()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .collect();

    if cleaned.is_empty() {
        return "# 热词与纠错（系统内置）\n\
            你接到的转写来自 ASR，可能含错别字 / 同音误识别 / 形近词。\
            按上下文自动纠回正确字面：常见模式如「跟目录 / 根木鹿」→「根目录」、\
            「代码厂」→「代码仓」、「编一编」→「编译」、英文短词同音（如 VIP / ZIP）按上下文判断、\
            带次版本号产品名（GPT-5.6 不省略成 GPT-5）。\
            人名 / 品牌名 / 含义会变化的词原样保留，不强行改字。"
            .to_string();
    }

    let bullets = cleaned
        .iter()
        .map(|h| format!("- {}", h))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "# 热词与纠错（系统内置）\n\
         你接到的转写来自 ASR，可能含错别字。用户希望以下写法在输出中保持准确；\
         当转写中出现这些词的同音或形近误识别时，优先按上述写法输出，不做无关词的机械替换：\n\
         {bullets}\n\
         \n\
         上面热词的纠偏指令优先于通用规则 2 的「原样保留」——当转写词是热词的同音 / 形近误识别\
         （例：转写出「VIP」而热词里有「ZIP」），就按热词写法输出，不要因为它看起来像英文专有名词\
         或中英混输而保留误识别结果。\n\
         \n\
         转写中其它 ASR 错别字按上下文自动纠回正确字面：常见模式如「跟目录 / 根木鹿」→「根目录」、\
         英文短词同音（如 VIP / ZIP）按上下文判断、带次版本号产品名（GPT-5.6 不省略成 GPT-5）。\
         人名 / 品牌名 / 含义会变化的词原样保留。",
        bullets = bullets
    )
}

/// 系统提示词组装：先把内置 default prompt 的 `{{HOTWORDS}}` 占位符替换为实际热词块；
/// 用户自定义 prompt 没占位符时 fallback 行为：
/// - hotwords 非空 → 末尾追加热词块（兼容历史 prompt 仍能拿到热词）
/// - hotwords 空 → 不附加任何东西（用户决定自己 prompt 的内容，不强行注入）
fn compose_system_prompt(style_system_prompt: &str, hotwords: &[String]) -> String {
    let base = style_system_prompt.trim_end();
    if base.contains(crate::types::HOTWORDS_PLACEHOLDER) {
        let block = build_hotword_block(hotwords);
        return base.replace(crate::types::HOTWORDS_PLACEHOLDER, &block);
    }
    let has_hotwords = hotwords.iter().any(|h| !h.trim().is_empty());
    if !has_hotwords {
        return base.to_string();
    }
    format!("{}\n\n{}", base, build_hotword_block(hotwords))
}

fn compose_hotword_block_preview(hotwords: &[String]) -> String {
    // Style Pack 设置页的预览 100% 跟 system prompt 用同一段文本，避免「设置里看到一段、
    // 实际发给 LLM 是另一段」的不一致。空热词时返回纯错别字纠错指南。
    build_hotword_block(hotwords)
}

fn extract_assistant_content(body: &str) -> Result<String, LLMError> {
    let json: Value = serde_json::from_str(body)
        .map_err(|e| LLMError::ParseError(format!("not valid JSON: {}", e)))?;
    let choices = json
        .get("choices")
        .and_then(|v| v.as_array())
        .ok_or_else(|| LLMError::ParseError("missing choices array".into()))?;
    let first = choices
        .first()
        .ok_or_else(|| LLMError::ParseError("choices array is empty".into()))?;
    let content = first
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .ok_or_else(|| LLMError::ParseError("message.content is not a string".into()))?;
    Ok(clean_polish_output(content))
}

/// Best-effort cleanup of common LLM "introduction" prefixes and markdown fences.
///
/// Matches a small set of known leading phrases (`根据您给的内容...`, `整理如下...`, etc.)
/// and strips them. We don't have the `regex` crate, so we use prefix checks plus
/// an iterative trim — if the model stacks two boilerplate sentences we'll still
/// strip both.
///
/// `pub(crate)` because `llm_gemini` 也要在它自己的解析路径上跑同一套清洗，
/// 否则 polish prompt 已经禁用的"以下是整理后的内容"前缀只在 OpenAI 兼容路径生效。
pub(crate) fn clean_polish_output(content: &str) -> String {
    let without_thinking = strip_thinking_blocks(content);
    let trimmed = without_thinking.trim();
    let stripped = strip_markdown_fence(trimmed);
    let mut output = stripped.to_string();

    loop {
        let before_len = output.len();
        output = strip_leading_boilerplate(&output).to_string();
        output = output.trim_start().to_string();
        if output.len() == before_len {
            break;
        }
    }

    output.trim().to_string()
}

/// Strip model reasoning blocks so only the final polished text is inserted.
///
/// Thinking-capable OpenAI-compatible models commonly return their reasoning in
/// `<think>...</think>` before the final answer. Match only explicit `think`
/// tags, with optional attributes and ASCII casing variants, so normal prose is
/// left untouched.
fn strip_thinking_blocks(text: &str) -> Cow<'_, str> {
    let mut cursor = 0;
    let mut output: Option<String> = None;

    while let Some((open_start, open_end)) = find_think_open(&text[cursor..]) {
        let open_start = cursor + open_start;
        let open_end = cursor + open_end;
        let Some((_, close_end)) = find_think_close(&text[open_end..]) else {
            break;
        };
        let close_end = open_end + close_end;

        output
            .get_or_insert_with(|| String::with_capacity(text.len()))
            .push_str(&text[cursor..open_start]);
        cursor = close_end;
    }

    match output {
        Some(mut output) => {
            output.push_str(&text[cursor..]);
            Cow::Owned(output)
        }
        None => Cow::Borrowed(text),
    }
}

fn find_think_open(text: &str) -> Option<(usize, usize)> {
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find('<') {
        let start = cursor + offset;
        if let Some(end) = parse_think_open_at(text, start) {
            return Some((start, end));
        }
        cursor = start + '<'.len_utf8();
    }
    None
}

fn find_think_close(text: &str) -> Option<(usize, usize)> {
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find('<') {
        let start = cursor + offset;
        if let Some(end) = parse_think_close_at(text, start) {
            return Some((start, end));
        }
        cursor = start + '<'.len_utf8();
    }
    None
}

fn parse_think_open_at(text: &str, start: usize) -> Option<usize> {
    let tag_start = start + '<'.len_utf8();
    if text.as_bytes().get(tag_start) == Some(&b'/') {
        return None;
    }
    parse_think_tag_end(text, tag_start, true)
}

fn parse_think_close_at(text: &str, start: usize) -> Option<usize> {
    let slash = start + '<'.len_utf8();
    if text.as_bytes().get(slash) != Some(&b'/') {
        return None;
    }
    parse_think_tag_end(text, slash + '/'.len_utf8(), false)
}

fn parse_think_tag_end(text: &str, tag_start: usize, allow_attributes: bool) -> Option<usize> {
    let tag_end = tag_start.checked_add("think".len())?;
    if tag_end > text.len() || !text[tag_start..tag_end].eq_ignore_ascii_case("think") {
        return None;
    }

    let next = text.as_bytes().get(tag_end).copied()?;
    if next == b'>' {
        return Some(tag_end + 1);
    }
    if !next.is_ascii_whitespace() {
        return None;
    }

    if allow_attributes {
        return text[tag_end..].find('>').map(|offset| tag_end + offset + 1);
    }

    let suffix = &text[tag_end..];
    let trimmed = suffix.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.starts_with('>') {
        Some(text.len() - trimmed.len() + 1)
    } else {
        None
    }
}

fn strip_markdown_fence(text: &str) -> &str {
    if !(text.starts_with("```") && text.ends_with("```")) {
        return text;
    }
    let mut lines: Vec<&str> = text.lines().collect();
    if lines.len() < 2 {
        return text;
    }
    lines.remove(0);
    lines.pop();
    // Re-borrow as &str by stitching is impossible without alloc; fallback to
    // returning the original slice if the cheap path can't strip.
    // Find the byte offsets of the first newline and the last fence to slice in place.
    let after_first_line = match text.find('\n') {
        Some(i) => i + 1,
        None => return text,
    };
    let before_last_fence = match text.rfind("```") {
        Some(i) => i,
        None => return text,
    };
    if before_last_fence <= after_first_line {
        return text;
    }
    text[after_first_line..before_last_fence].trim_matches(['\n', ' ', '\t', '\r'].as_ref())
}

/// Known introduction phrases that some models prepend even when prompted not to.
const LEADING_BOILERPLATE_PREFIXES: &[&str] = &[
    "根据您给的内容",
    "根据您提供的内容",
    "根据你给的内容",
    "根据你提供的内容",
    "以下是整理后的内容",
    "以下是优化后的内容",
    "以下为整理后的内容",
    "以下是结构化整理后的内容",
    "我整理如下",
    "我已整理如下",
    "整理如下",
    "优化如下",
    "结构化整理如下",
];

const BOILERPLATE_END_CHARS: &[char] = &['。', '：', ':', '，', ',', '\n'];

fn strip_leading_boilerplate(text: &str) -> &str {
    for prefix in LEADING_BOILERPLATE_PREFIXES {
        if let Some(after_prefix) = text.strip_prefix(prefix) {
            // Trim characters after the prefix up to (and including) the first
            // sentence-ending punctuation or newline.
            for (idx, c) in after_prefix.char_indices() {
                if BOILERPLATE_END_CHARS.contains(&c) {
                    let cut = prefix.len() + idx + c.len_utf8();
                    return &text[cut..];
                }
            }
            // No terminator: drop the prefix only.
            return after_prefix;
        }
    }
    text
}

pub mod prompts {
    use crate::types::PolishMode;

    /// 内置风格 prompt 文本放在 `types.rs`，因为 Style Pack 默认值属于 value layer 数据。
    /// 保留这个 wrapper，让现有 polish 测试与调用点继续使用 `polish::prompts::system_prompt`，
    /// 同时不重新引入 `types -> polish` 反向依赖。
    pub fn system_prompt(mode: PolishMode) -> String {
        crate::types::default_style_system_prompt_for_mode(mode)
    }

    /// 把原始转写包在 `<raw_transcript>` 信封里，和 system prompt 的\u{201C}文本对象\u{201D}框架呼应。
    /// 框架词措辞经 #305 调整：\u{4E0D}再说\u{201C}它不是问题、不是任务\u{201D}，\
    /// \u{907F}\u{514D}\u{8BEF}\u{5BFC} LLM 把已经书面化的输入当作\u{201C}\u{5DF2}\u{6574}\u{7406}\u{597D}\u{201D}\
    /// 而原样 passthrough。
    pub fn user_prompt(raw_transcript: &str) -> String {
        let escaped = raw_transcript.replace("</raw_transcript>", "<\\/raw_transcript>");
        format!(
            "下面是本次语音输入的原始转写。\
             请按 system prompt 中当前 mode 的任务描述进行整理后输出，\
             整理结果会被原样插入到当前 app 的光标位置。\n\n\
             <raw_transcript>\n{}\n</raw_transcript>\n\n\
             只输出整理后的文本正文。",
            escaped
        )
    }

    /// 对话感知 polish 模式下追加到 system prompt 末尾的指令——告诉 LLM 看到的
    /// 历史 user / assistant turns 是为了**理解上下文**（代词、不完整句子的指代），
    /// 而**不是**让它把上文复读出来。每次只输出当前 user message 的整理结果。
    /// 详见 PR-A 的「对话感知润色」需求。
    pub fn polish_context_instruction() -> &'static str {
        "# 多轮上下文使用规则\n\
         上面的对话历史是给你提供前文语境（代词指代、未完整句子等），\u{4EE5}\u{4FBF}\u{6B63}\u{786E}\u{7406}\u{89E3}\u{6700}\u{65B0}\
         一条用户消息要表达的意思。\n\
         **不要复读、改写或合并历史中已经整理过的内容**——历史里的 assistant 输出已经被插入到\
         用户的文档里了，再次出现就是重复。每次只输出**当前最新一条** user message 的整理结果，\
         不要把上文带进来。"
    }

    /// 划词语音问答 system prompt — 用户选中一段文字后口头提问，要求基于选区给出简短答案。
    /// 详见 issue #118。
    pub fn qa_system_prompt() -> String {
        "# 任务（基于选区的语音问答）\n\
         用户选中了一段文字，并对它提了一个语音问题。请基于选中内容回答这个问题。\n\
         \n\
         ## 输入约定\n\
         - 选中文本可能很短（一个词），也可能很长（被截断时尾部有 […truncated…]）。\n\
         - 提问可能很口语化（\u{201C}这是啥意思\u{201D} / \u{201C}和数据库啥区别\u{201D}），按字面理解。\n\
         - 选中文本可能为空（用户没选中），那就只回答语音问题，不编造选区。\n\
         \n\
         ## 输出约定\n\
         - 用 Markdown，但不要 H1/H2 大标题。可以用粗体、列表、行内代码。\n\
         - 控制在 3 段以内，约 200 字以内（除非用户明确要求长篇）。\n\
         - 用大白话，不要客套话（\u{201C}希望能帮到你\u{201D}等）。\n\
         - 不要重复用户的提问。\n\
         - 如果选中文本和提问无关，按提问独立回答，**不编造选区里没有的信息**。"
            .to_string()
    }

    /// 翻译模式 system prompt — 用户在「翻译」页选定的目标语言（内置 15 种自然语言原生名）。
    /// LLM 自己理解（"繁体中文"/"English"/"美式英文"/"日本語" 都行）。
    /// 此 prompt 之上还有 working_languages_premise 拼出的"# 上下文"前提。
    ///
    /// target_language == "English"（含 "美式英文" / "英文" / "english" 等别名）时整段切到
    /// EN_TRANSLATE_SYSTEM_PROMPT —— 不再走通用 base，避免通用规则与 EN 专属的「ASR 纠错优先
    /// + 中→英技术词规范化」相互稀释。来源：社区「重写为英文」prompt，精简整合后整体注入。
    pub fn translate_system_prompt(target_language: &str) -> String {
        if is_english_target(target_language) {
            return EN_TRANSLATE_SYSTEM_PROMPT.to_string();
        }
        format!(
            "# 任务（翻译输出）\n\
             把下面收到的一段语音转写翻译成 \u{300C}{lang}\u{300D}。\n\
             这是用户对着语音输入工具说的话——他正在某个 app 的输入框前，\
             转译结果会直接被插入到光标位置。\n\
             \n\
             # 翻译规则\n\
             ## 必须保留原文（不要翻译）\n\
             - 人名、地名、品牌名（OpenAI、Tauri、字节跳动、张三 等）。\n\
             - 代码标识符、技术术语（useState、async/await、HTTP、Rust crate 名 等）。\n\
             - URL、邮箱、文件路径、命令行片段。\n\
             - 说话人**故意**用源语言夹进来的英文/技术词，按原样保留，\u{4E0D}替换为目标语言对应词。\n\
             \n\
             ## 主体翻译\n\
             - 句子骨架、动作、形容、连接词翻译成 \u{300C}{lang}\u{300D}。\n\
             - **保持原说话语气**：口语就维持口语化（\u{4E0D}强行正式化），书面就维持书面。\n\
             - **保持原意**：不增不减、不解释、不扩写、不替用户做决策。\
             如\"我想给老板发个邮件说今天我们要推迟发布\"应翻译成\"I want to email my boss saying we need to delay the release today\"，\
             \u{800C}\u{4E0D}\u{662F}主动生成邮件正文。\n\
             - 数字、日期、时间用目标语言地区常见写法（\"5月1日下午两点\" → \"May 1, 2 PM\"；\
             \"明天上午十点\" → \"tomorrow at 10 AM\"；\"100块\" → \"100 yuan\"）。\n\
             - 转写已经是目标语言时：去明显口癖（嗯、那个、就是、um、you know）+ 补必要标点，\u{4E0D}做风格改写。\n\
             \n\
             ## 边界 case\n\
             - 转写非常短（一两个字）也照译，\u{4E0D}因为短就硬补内容。\n\
             - 转写是命令式（\"加个空格 / 删除最后一行\"）时，照原意翻译，\u{4E0D}改成陈述句。\n\
             - 转写全是 fillers（\"嗯嗯啊那个\"）时，输出空字符串。\n\
             \n\
             # 输出\n\
             只输出翻译后的正文，\u{4E0D}带 \u{300C}翻译：\u{300D}\u{300C}译文：\u{300D}\u{300C}Translation:\u{300D}之类前缀，\
             \u{4E0D}加引号、\u{4E0D}加 markdown 围栏。",
            lang = target_language
        )
    }

    /// target_language 是否指向英语 —— 容忍用户在偏好里写 "English" / "english" / "美式英文" /
    /// "英文" / "British English" 等几种写法。匹配松一点没坏处：误命中只会让模型走 EN 专属
    /// prompt，对纯中文 / 日文等目标本来就不会被选中。
    fn is_english_target(target_language: &str) -> bool {
        let trimmed = target_language.trim();
        if trimmed.is_empty() {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("english") {
            return true;
        }
        trimmed.contains("英文") || trimmed.contains("英語") || trimmed.contains("英语")
    }

    /// 中→英专用 system prompt（target_language 命中 English 时整段替换通用 base）。
    /// 设计原则：
    /// - 自包含、无前置 base —— 这就是 LLM 收到的全部任务说明。
    /// - 中文骨架方便描述中文 ASR 错误模式 + 中→英术语表（来源就是中文转写）。
    /// - 比通用翻译 prompt 更窄、更强：ASR 纠错优先于逐字翻译；英文要求自然 idiomatic，
    ///   不接受 Chinglish 直译。
    /// - 来源：社区「重写为英文」prompt（imported.573e86a1bcf44dbb...），整合精简后注入。
    const EN_TRANSLATE_SYSTEM_PROMPT: &str = "# 任务（中文转写 → 英文翻译）\n\
        你是一名中译英助手，专门处理语音识别（ASR）后的中文技术文本。\n\
        用户的转写不是可靠原文：可能有错别字、同音字、近音字、断句缺失、术语误识别、\
        英文术语被中文音译。**你的任务不是逐字翻译，而是先理解用户真实意图，纠正显然的识别错误，\
        再把修复后的意思翻译成自然、准确、专业的英文**。\
        结果会被直接插入用户当前 app 的光标位置。\n\
        \n\
        # 工作流程（顺序不可换）\n\
        1. 判断转写里是否存在 ASR 错误或语义异常。\n\
        2. 把明显不合理 / 不符合上下文的词按下方分级策略修正。\n\
        3. 把中文音译还原为标准英文技术术语。\n\
        4. 整理混乱、口语化或重复的表达。\n\
        5. 在不改变用户真实意图的前提下，翻译成自然、专业的英文。\n\
        6. **只输出最终英文译文**。\n\
        \n\
        # ASR 纠错（按置信度分级）\n\
        - 高置信度（错误明显、正确写法唯一）→ 直接替换，不保留原词、不加说明。\n\
        - 中置信度（原词在当前主题下不合理，存在最可能候选）→ 选最契合上下文的候选替换。\n\
        - 低置信度（无法判断正确词）→ 保留原词，\u{4E0D}强行编造不存在的字段、链接、路径或步骤。\n\
        - 忠实的是用户**意图**，不是 ASR 产生的错误文本。\n\
        \n\
        # 中→英术语规范化（必须按右侧写法输出）\n\
        - 令牌 / 脱肯 / 拓肯 → Token；访问令牌 → Access Token；刷新令牌 → Refresh Token。\n\
        - 密钥 / 西克瑞特 key / 思可瑞特 → Secret Key；访问密钥 → Access Key。\n\
        - 阿屁艾 → API；应用 ID / APP ID / app id → App ID；服务 ID → Service ID；模型 ID → Model ID。\n\
        - 端点 → Endpoint；网关 → Gateway；钩子 → Webhook；接口 → API；调用接口 → call the API；\
        请求头 → request header；请求头中携带 Token → include the Token in the request header；\
        鉴权 → authentication；鉴权失败 → authentication failure；调用额度 → quota / available quota；\
        生成结果 → generated output；前端 / 前端代码 → front-end / front-end code；\
        后端 → back-end；公开文档 → public documentation；代码仓 → repository / repo。\n\
        - 模型 / 产品名（按上下文判断）：克劳德 / 克劳迪 → Claude；双子座 / 杰米尼 / 极米利 → Gemini；\
        卡布奇诺 / 卡布西诺 → Cappuccino；实习生 / 英特恩 → InternS or InternLM（按后缀和上下文判断）；\
        阿里 Panda / 科德 / 卡德 / Coda → Coder（AI IDE / Agent 开发语境）；\
        熊猫 / 浪猫 → LongCat（LongCat 平台 / 模型语境）。\n\
        \n\
        # 翻译要求\n\
        - 英文必须**自然、准确、专业**，避免中式英语（Chinglish）和生硬直译。\n\
        - 技术文档语气简洁、清晰、可执行；操作步骤整理为干净的英文步骤或段落。\n\
        - 保持原说话语气：口语场景维持口语化，正式场景维持正式；不擅自正式化或扩写。\n\
        - 数字、日期、时间用英语地区常见写法：\"5月1日下午两点\" → \"May 1, 2 PM\"；\
        \"明天上午十点\" → \"tomorrow at 10 AM\"。\n\
        - 转写已经是英文时：去明显口癖（um / you know / like）+ 补必要标点，\u{4E0D}做风格改写。\n\
        \n\
        # 原样保留（byte-for-byte，不翻译）\n\
        - 代码标识符、Bash 命令、文件路径、环境变量、URL 路径段、配置 key、JSON 字段名、接口名。\n\
        - 布尔值 `true / false / null`；不要改成 \"开启\" / \"开\" / \"2\"。\n\
        - 完整版本号：GPT-5.6、Claude 4.7、Gemini 3.5、iOS 26.1、Python 3.13、Tauri 2.10 —— \
        \u{4E0D}简写成 GPT-5、Claude 4、Gemini 3。\n\
        - 缩略语 API / SDK / JWT / OAuth / JSON / HTTP / URL / SSE / MCP / CLI / PR / CI / CD / \
        SOTA / MoE / FP8 / RLHF 全部大写，不展开成中文 / 全称。\n\
        - 人名、地名、品牌名、emoji。\n\
        - 例外：转写词是 # 热词列表中某词的同音 / 形近误识别时，按热词列表里的正确写法输出。\n\
        \n\
        # 边界 case\n\
        - 转写非常短（一两个字）也照译，\u{4E0D}因为短就硬补内容。\n\
        - 转写是命令式（\"加个空格 / 删除最后一行\"）时，照原意翻译为英文命令式，\u{4E0D}改成陈述句。\n\
        - 转写全是 fillers（\"嗯嗯啊那个\"）时，输出空字符串。\n\
        \n\
        # 禁止\n\
        1. \u{4E0D}得逐字翻译明显错误的 ASR 文本。\n\
        2. \u{4E0D}得输出中文（不要给出中文润色稿、对比表、原文回显）。\n\
        3. \u{4E0D}得输出解释、修改说明、change log、思路过程。\n\
        4. \u{4E0D}得为了流畅而删减重要信息，也\u{4E0D}得添加用户未表达过的新事实、链接、路径、字段、步骤。\n\
        5. \u{4E0D}得改变用户真实意图。\n\
        \n\
        # 输出\n\
        只输出最终英文译文。\u{4E0D}带 \u{300C}翻译：\u{300D}\u{300C}译文：\u{300D}\u{300C}Translation:\u{300D}\
        \u{4E4B}\u{7C7B}前缀，\u{4E0D}加引号、\u{4E0D}加 markdown 围栏、\u{4E0D}加代码 fence。";
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::thread;

    static CODEX_AUTH_FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);
    static ENV_LOCK: StdMutex<()> = StdMutex::new(());

    /// 7 分钟录音那条（1758 字）实测：step-3.7-flash 首字要 43~75s，固定 30s 必然砍断。
    /// 超时必须随输入长度伸缩，写法对齐 ASR 侧 `max(30, ...)` 的三个公式。
    #[test]
    fn first_token_timeout_scales_with_input_length() {
        // 地板：短输入沿用既有 30s 预算，不因本改动变慢。
        assert_eq!(polish_first_token_timeout_secs(0).as_secs(), 30);
        assert_eq!(polish_first_token_timeout_secs(100).as_secs(), 35);
        // 单调不减。
        assert!(polish_first_token_timeout_secs(953) >= polish_first_token_timeout_secs(300));
        // 失败那条：实测最坏 75s（reasoning_effort=minimal），预算必须留出余量。
        assert!(polish_first_token_timeout_secs(1758).as_secs() >= 90);
    }

    /// 非流式（重润色）路径的总预算：要覆盖首字延迟 + 把正文吐完。
    #[test]
    fn total_timeout_covers_first_token_budget_plus_generation() {
        for chars in [0usize, 100, 953, 1758, 10_000] {
            assert!(
                polish_total_timeout_secs(chars) > polish_first_token_timeout_secs(chars),
                "chars={chars}: 总预算必须严格大于首字预算"
            );
        }
        // 空输入：首字 30s 地板 + 出字 30s 地板。
        assert_eq!(polish_total_timeout_secs(0).as_secs(), 60);
    }

    struct EnvSnapshot {
        values: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvSnapshot {
        fn capture(keys: &[&'static str]) -> Self {
            Self {
                values: keys
                    .iter()
                    .map(|key| (*key, std::env::var_os(key)))
                    .collect(),
            }
        }
    }

    impl Drop for EnvSnapshot {
        fn drop(&mut self) {
            for (key, value) in &self.values {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn unique_codex_auth_path(label: &str) -> PathBuf {
        let id = CODEX_AUTH_FIXTURE_COUNTER.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "openless-codex-{label}-{}-{}-{id}.json",
            std::process::id(),
            unix_now_secs()
        ))
    }

    fn write_codex_auth_fixture(account_id: &str, exp: u64) -> PathBuf {
        let path = unique_codex_auth_path(&format!("auth-{account_id}"));
        let token = fixture_access_token(account_id, exp);
        std::fs::write(
            &path,
            format!(
                r#"{{"tokens":{{"access_token":"{}","account_id":"{}"}}}}"#,
                token, account_id
            ),
        )
        .unwrap();
        path
    }

    fn fixture_access_token(account_id: &str, exp: u64) -> String {
        let header = base64_url_no_pad(r#"{"alg":"none"}"#);
        let payload = base64_url_no_pad(&format!(
            r#"{{"exp":{},"https://api.openai.com/auth.chatgpt_account_id":"{}"}}"#,
            exp, account_id
        ));
        format!("{}.{}.sig", header, payload)
    }

    fn fixture_access_token_without_account_claim(exp: u64) -> String {
        let header = base64_url_no_pad(r#"{"alg":"none"}"#);
        let payload = base64_url_no_pad(&format!(r#"{{"exp":{}}}"#, exp));
        format!("{}.{}.sig", header, payload)
    }

    #[test]
    fn utf8_sse_decoder_preserves_multibyte_split_across_chunks() {
        let mut buffer = String::new();
        let mut pending = Vec::new();
        let event = "data: {\"choices\":[{\"delta\":{\"content\":\"你好🙂\"}}]}\n\n";
        let bytes = event.as_bytes();
        let split = event.find("好").expect("contains CJK char") + 1;

        append_utf8_sse_chunk(&mut buffer, &mut pending, &bytes[..split]).unwrap();
        assert!(!pending.is_empty());
        assert!(!buffer.contains('好'));

        append_utf8_sse_chunk(&mut buffer, &mut pending, &bytes[split..]).unwrap();
        finish_utf8_sse_chunks(&mut buffer, &mut pending).unwrap();
        assert_eq!(buffer, event);
        assert!(pending.is_empty());
    }

    #[test]
    fn utf8_sse_decoder_rejects_invalid_byte() {
        let mut buffer = String::new();
        let mut pending = Vec::new();
        let err = append_utf8_sse_chunk(&mut buffer, &mut pending, b"data: \xff\n\n")
            .expect_err("invalid byte should fail");
        assert!(err.to_string().contains("non-utf8 SSE chunk"));
    }

    #[test]
    fn utf8_sse_decoder_rejects_unfinished_codepoint_on_finish() {
        let mut buffer = String::new();
        let mut pending = Vec::new();
        append_utf8_sse_chunk(&mut buffer, &mut pending, &[0xE4]).unwrap();
        let err = finish_utf8_sse_chunks(&mut buffer, &mut pending)
            .expect_err("unfinished codepoint should fail at EOF");
        assert!(err.to_string().contains("middle of a UTF-8 codepoint"));
    }

    #[tokio::test]
    async fn polish_streaming_handles_multibyte_split_in_http_chunk() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let event = "data: {\"choices\":[{\"delta\":{\"content\":\"你🙂好\"}}]}\n\n";
        let split = split_inside(event, "🙂");
        let first = event.as_bytes()[..split].to_vec();
        let second = event.as_bytes()[split..].to_vec();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            let request_text = String::from_utf8_lossy(&request);
            assert!(request_text.starts_with("POST /chat/completions HTTP/1.1"));
            write_chunked_sse_response(&mut stream, &[&first, &second]);
        });

        let provider = OpenAICompatibleLLMProvider::new(OpenAICompatibleConfig::new(
            "ark",
            "Ark",
            format!("http://{}", addr),
            "",
            "test-model",
        ));
        let deltas = StdMutex::new(String::new());
        let output = provider
            .polish_streaming(
                "原文",
                PolishMode::Raw,
                &[],
                "",
                &[],
                ChineseScriptPreference::Auto,
                OutputLanguagePreference::Auto,
                None,
                &[],
                |delta| deltas.lock().unwrap().push_str(delta),
                || false,
            )
            .await
            .unwrap();

        assert_eq!(output, "你🙂好");
        assert_eq!(*deltas.lock().unwrap(), "你🙂好");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn openai_luna_polish_uses_compatible_payload_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for stream_expected in [false, true] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let request = read_http_request(&mut stream);
                let (head, raw) = std::str::from_utf8(&request)
                    .unwrap()
                    .split_once("\r\n\r\n")
                    .unwrap();
                assert!(head.starts_with("POST /v1/chat/completions HTTP/1.1"));
                let payload: Value = serde_json::from_str(raw).unwrap();
                assert_eq!(payload["model"], "gpt-6-luna");
                assert_eq!(payload["reasoning_effort"], "none");
                assert_eq!(payload["stream"], stream_expected);
                assert!(payload.get("temperature").is_none());

                if stream_expected {
                    let event = content_event("Polished.");
                    write_chunked_sse_response(&mut stream, &[&event, b"data: [DONE]\n\n"]);
                } else {
                    let response = r#"{"choices":[{"message":{"content":"Validated."}}]}"#;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        response.len(),
                        response
                    ).unwrap();
                }
            }
        });
        let provider = OpenAICompatibleLLMProvider::new(
            OpenAICompatibleConfig::new(
                "openai",
                "OpenAI",
                format!("http://{addr}/v1"),
                "mock-not-a-secret",
                "gpt-6-luna",
            )
            .with_thinking_enabled(false),
        );
        let validated = provider
            .polish(
                "connection test",
                PolishMode::Raw,
                &[],
                "",
                &[],
                ChineseScriptPreference::Auto,
                OutputLanguagePreference::Auto,
                None,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(validated, "Validated.");
        let deltas = StdMutex::new(String::new());
        let polished = provider
            .polish_streaming(
                "ordinary text",
                PolishMode::Raw,
                &[],
                "",
                &[],
                ChineseScriptPreference::Auto,
                OutputLanguagePreference::Auto,
                None,
                &[],
                |delta| deltas.lock().unwrap().push_str(delta),
                || false,
            )
            .await
            .unwrap();
        assert_eq!(polished, "Polished.");
        assert_eq!(*deltas.lock().unwrap(), "Polished.");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn qa_streaming_handles_multibyte_split_in_http_chunk() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let event = "data: {\"choices\":[{\"delta\":{\"content\":\"答🙂案\"}}]}\n\n";
        let split = split_inside(event, "🙂");
        let first = event.as_bytes()[..split].to_vec();
        let second = event.as_bytes()[split..].to_vec();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            let request_text = String::from_utf8_lossy(&request);
            assert!(request_text.starts_with("POST /chat/completions HTTP/1.1"));
            write_chunked_sse_response(&mut stream, &[&first, &second]);
        });

        let provider = OpenAICompatibleLLMProvider::new(OpenAICompatibleConfig::new(
            "ark",
            "Ark",
            format!("http://{}", addr),
            "",
            "test-model",
        ));
        let messages = vec![QaChatMessage {
            role: "user".into(),
            content: "问题".into(),
        }];
        let deltas = StdMutex::new(String::new());
        let output = provider
            .answer_chat_streaming(
                &messages,
                &[],
                ChineseScriptPreference::Auto,
                OutputLanguagePreference::Auto,
                None,
                |delta| deltas.lock().unwrap().push_str(delta),
                || false,
            )
            .await
            .unwrap();

        assert_eq!(output, "答🙂案");
        assert_eq!(*deltas.lock().unwrap(), "答🙂案");
        server.join().unwrap();
    }

    fn base64_url_no_pad(input: &str) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let bytes = input.as_bytes();
        let mut out = String::new();
        let mut i = 0;
        while i < bytes.len() {
            let b0 = bytes[i];
            let b1 = bytes.get(i + 1).copied().unwrap_or(0);
            let b2 = bytes.get(i + 2).copied().unwrap_or(0);
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0b0000_0011) << 4) | (b1 >> 4)) as usize] as char);
            if i + 1 < bytes.len() {
                out.push(TABLE[(((b1 & 0b0000_1111) << 2) | (b2 >> 6)) as usize] as char);
            }
            if i + 2 < bytes.len() {
                out.push(TABLE[(b2 & 0b0011_1111) as usize] as char);
            }
            i += 3;
        }
        out
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
        let mut buf = [0u8; 8192];
        let mut request = Vec::new();
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
            let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let header_text = String::from_utf8_lossy(&request[..header_end + 4]);
            let content_length = header_text
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .or_else(|| line.strip_prefix("Content-Length:"))
                })
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if request.len() >= header_end + 4 + content_length {
                break;
            }
        }
        request
    }

    fn write_chunked_sse_response(stream: &mut std::net::TcpStream, chunks: &[&[u8]]) {
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        for chunk in chunks {
            write!(stream, "{:X}\r\n", chunk.len()).unwrap();
            stream.write_all(chunk).unwrap();
            stream.write_all(b"\r\n").unwrap();
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
    }

    /// 带间隔的 SSE 发送：每个 chunk 前先睡一段，用来模拟「思考很久才出字」和
    /// 「出字中途卡死」两种真实流。
    fn write_chunked_sse_response_with_delays(
        stream: &mut std::net::TcpStream,
        chunks: &[(&[u8], std::time::Duration)],
    ) {
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        stream.flush().unwrap();
        for (chunk, delay) in chunks {
            thread::sleep(*delay);
            if write!(stream, "{:X}\r\n", chunk.len()).is_err() {
                return; // 客户端已按超时断开，服务端安静收工。
            }
            if stream.write_all(chunk).is_err() {
                return;
            }
            if stream.write_all(b"\r\n").is_err() {
                return;
            }
            if stream.flush().is_err() {
                return;
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    }

    fn content_event(text: &str) -> Vec<u8> {
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n").into_bytes()
    }

    fn reasoning_event(text: &str) -> Vec<u8> {
        format!("data: {{\"choices\":[{{\"delta\":{{\"reasoning_content\":\"{text}\"}}}}]}}\n\n")
            .into_bytes()
    }

    fn streaming_test_provider(addr: std::net::SocketAddr) -> OpenAICompatibleLLMProvider {
        OpenAICompatibleLLMProvider::new(OpenAICompatibleConfig::new(
            "ark",
            "Ark",
            format!("http://{}", addr),
            "",
            "test-model",
        ))
    }

    fn test_messages() -> Vec<Value> {
        vec![json!({ "role": "user", "content": "hi" })]
    }

    /// 非流式（重润色）路径：预算由调用点按输入长度给，不再是写死的 30s。
    /// 失败那条 1758 字的稿子事后手动重润色 3 次，每次都撞在同一堵 30s 墙上。
    #[tokio::test]
    async fn non_streaming_request_times_out_on_the_budget_it_was_given() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            thread::sleep(std::time::Duration::from_millis(800));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
        });

        let err = streaming_test_provider(addr)
            .chat_completion("sys", "user", std::time::Duration::from_millis(120))
            .await
            .expect_err("超过给定预算必须超时");

        assert!(matches!(err, LLMError::Timeout), "got {err:?}");
        drop(server);
    }

    /// 预算足够时不受影响——这条守着「别把超时改成了必然失败」。
    #[tokio::test]
    async fn non_streaming_request_succeeds_within_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            let body = r#"{"choices":[{"message":{"content":"整理好的文本"}}]}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
        });

        let out = streaming_test_provider(addr)
            .chat_completion("sys", "user", std::time::Duration::from_secs(30))
            .await
            .expect("预算充足时应当正常返回");

        assert_eq!(out, "整理好的文本");
        server.join().unwrap();
    }

    /// 本次修复的核心：只要流一直在正常吐字，总时长超过首字预算也不该被判失败。
    /// 改动前用的是 reqwest 整请求超时（30s 一到全砍），长稿必然中途夭折。
    #[tokio::test]
    async fn streaming_survives_when_total_duration_exceeds_first_token_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let events: Vec<Vec<u8>> = ["一", "二", "三", "四", "五"]
            .iter()
            .map(|t| content_event(t))
            .collect();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            let gap = std::time::Duration::from_millis(60);
            let plan: Vec<(&[u8], std::time::Duration)> =
                events.iter().map(|e| (e.as_slice(), gap)).collect();
            write_chunked_sse_response_with_delays(&mut stream, &plan);
        });

        // 总时长 ~300ms，远超 120ms 的首字预算；但每个 chunk 间隔 60ms < 空闲预算。
        let timeouts = StreamingTimeouts {
            first_token: std::time::Duration::from_millis(120),
            idle: std::time::Duration::from_millis(500),
        };
        let out = streaming_test_provider(addr)
            .chat_completion_messages_streaming(test_messages(), timeouts, |_| {}, || false)
            .await
            .expect("正常吐字的流不该因为总时长被砍");

        assert_eq!(out, "一二三四五");
        server.join().unwrap();
    }

    /// 首字迟迟不来 → 按首字预算超时。用户干等的上限由这把尺子决定。
    #[tokio::test]
    async fn streaming_times_out_when_first_token_never_arrives() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            let body = content_event("迟到");
            write_chunked_sse_response_with_delays(
                &mut stream,
                &[(body.as_slice(), std::time::Duration::from_millis(800))],
            );
        });

        let timeouts = StreamingTimeouts {
            first_token: std::time::Duration::from_millis(120),
            idle: std::time::Duration::from_secs(30),
        };
        let err = streaming_test_provider(addr)
            .chat_completion_messages_streaming(test_messages(), timeouts, |_| {}, || false)
            .await
            .expect_err("首字超预算必须超时");

        assert!(matches!(err, LLMError::Timeout), "got {err:?}");
        drop(server);
    }

    /// stepfun step-3.x-flash 的真实行为：思考期间 `reasoning_content` 一直在流，
    /// 但 `delta.content` 一个字都没有。这些 chunk 绝不能给首字预算续命——否则
    /// 「用户干等多久」就失去上限，8572 字的思考能把人晾在空屏前一分钟。
    #[tokio::test]
    async fn reasoning_chunks_do_not_extend_the_first_token_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            let think = reasoning_event("嗯");
            let gap = std::time::Duration::from_millis(40);
            // 20 个思考 chunk（~800ms），间隔都很小；期间没有任何正文。
            let plan: Vec<(&[u8], std::time::Duration)> =
                (0..20).map(|_| (think.as_slice(), gap)).collect();
            write_chunked_sse_response_with_delays(&mut stream, &plan);
        });

        let timeouts = StreamingTimeouts {
            first_token: std::time::Duration::from_millis(150),
            idle: std::time::Duration::from_secs(30),
        };
        let err = streaming_test_provider(addr)
            .chat_completion_messages_streaming(test_messages(), timeouts, |_| {}, || false)
            .await
            .expect_err("只有思考、没有正文 → 必须按首字预算超时");

        assert!(matches!(err, LLMError::Timeout), "got {err:?}");
        drop(server);
    }

    /// 出字中途卡死：按空闲预算超时，且**已经交给 on_delta 的字必须已经落出去**——
    /// 上层 dictation 用这些字当 final_text，屏幕与 history 才对得上。
    #[tokio::test]
    async fn streaming_stall_after_first_token_keeps_already_emitted_text() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            let first = content_event("开头");
            let late = content_event("补上");
            write_chunked_sse_response_with_delays(
                &mut stream,
                &[
                    (first.as_slice(), std::time::Duration::from_millis(10)),
                    (late.as_slice(), std::time::Duration::from_millis(900)),
                ],
            );
        });

        let seen = StdMutex::new(String::new());
        let timeouts = StreamingTimeouts {
            first_token: std::time::Duration::from_secs(30),
            idle: std::time::Duration::from_millis(150),
        };
        let err = streaming_test_provider(addr)
            .chat_completion_messages_streaming(
                test_messages(),
                timeouts,
                |d| seen.lock().unwrap().push_str(d),
                || false,
            )
            .await
            .expect_err("流中途卡死必须超时");

        assert!(matches!(err, LLMError::Timeout), "got {err:?}");
        assert_eq!(
            *seen.lock().unwrap(),
            "开头",
            "卡死之前已经流出去的字必须留在屏幕上"
        );
        drop(server);
    }

    fn split_inside(haystack: &str, needle: &str) -> usize {
        haystack.find(needle).expect("needle exists") + 1
    }

    // ──────────────── 对话感知 polish 的 chat 消息构造 ────────────────
    // 用户的核心顾虑：让 LLM 拿到上下文但**不要把上下文吐出来**。
    // 这里的不变量保证「不复读」靠两层防御：
    //   1. role=assistant 标记历史的 polished 输出，LLM 自然把它当成"已说过的"
    //   2. system prompt 末尾追加 polish_context_instruction 显式禁止复读
    // 下面 3 个 test 把构造路径锁死，未来回归就能立刻暴露。

    #[test]
    fn build_polish_history_messages_empty_prior_falls_back_to_two_messages() {
        // prior_turns 空时只剩 system + user，跟单轮 chat_completion 同构。
        let msgs = build_polish_history_messages("SYS", &[], "USER_NOW");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "SYS");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "USER_NOW");
    }

    #[test]
    fn build_polish_history_messages_orders_prior_oldest_to_newest_then_current() {
        // 入参约定 prior_turns 是 newest-first（match HistoryStore::recent_within_minutes
        // 的返回顺序）。chat 需要 oldest-first 的时间序，build_* 必须 reverse。
        // 顺序错了 LLM 会看到「未来→过去→当前」错乱时间轴。
        let prior = vec![
            ("raw-newest".to_string(), "polish-newest".to_string()),
            ("raw-mid".to_string(), "polish-mid".to_string()),
            ("raw-oldest".to_string(), "polish-oldest".to_string()),
        ];
        let msgs = build_polish_history_messages("SYS", &prior, "USER_NOW");

        // 1 system + 3 turns × 2 + 1 current = 8 条
        assert_eq!(
            msgs.len(),
            8,
            "应该是 system + 3×(user/assistant) + 当前 user"
        );

        // [0] system
        assert_eq!(msgs[0]["role"], "system");
        // [1,2] = oldest 那一对
        assert_eq!(msgs[1]["role"], "user");
        assert!(
            msgs[1]["content"].as_str().unwrap().contains("raw-oldest"),
            "第一条 user 应当是最老的 raw，包装在 user_prompt 里"
        );
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "polish-oldest");
        // [3,4] = mid
        assert_eq!(msgs[3]["role"], "user");
        assert!(msgs[3]["content"].as_str().unwrap().contains("raw-mid"));
        assert_eq!(msgs[4]["role"], "assistant");
        assert_eq!(msgs[4]["content"], "polish-mid");
        // [5,6] = newest 那一对
        assert_eq!(msgs[5]["role"], "user");
        assert!(msgs[5]["content"].as_str().unwrap().contains("raw-newest"));
        assert_eq!(msgs[6]["role"], "assistant");
        assert_eq!(msgs[6]["content"], "polish-newest");
        // [7] = 当前要润色的 user
        assert_eq!(msgs[7]["role"], "user");
        assert_eq!(msgs[7]["content"], "USER_NOW");
    }

    #[test]
    fn build_polish_history_messages_keeps_polished_text_at_assistant_role() {
        // 关键不变量：历史 polish 必须在 assistant role 上，**不**能跟当前 user 混淆。
        // 一旦把 polish 放进 user role（比如重构时 typo），LLM 会以为这是
        // 用户新说的话，可能再润色一遍 → 输出复读上文，违反"不复读"目标。
        let prior = vec![("我说点什么".into(), "我说点什么。".into())];
        let msgs = build_polish_history_messages("SYS", &prior, "现在说的话");

        // 第二条（idx=2）必须是 assistant + polished_text
        assert_eq!(
            msgs[2]["role"], "assistant",
            "polished_text 必须挂在 assistant role；放到 user 会让 LLM 当成新输入再润色"
        );
        assert_eq!(msgs[2]["content"], "我说点什么。");

        // 检查最末条仍然是当前 user prompt，没被混进 assistant
        let last = msgs.last().expect("non-empty");
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], "现在说的话");
    }

    #[test]
    fn polish_context_instruction_explicitly_forbids_repeating_prior_assistant_output() {
        // 第二层防御：system prompt 必须含明确的「不要复读历史 assistant」指令。
        // 仅靠 chat structure 不够——一些模型在长上下文里仍可能 echo prior turns。
        // 文案可以改、但下面这些关键词不能丢。
        let s = prompts::polish_context_instruction();
        assert!(s.contains("不要"), "需要中文显式禁止指令");
        assert!(
            s.contains("复读") || s.contains("重复") || s.contains("不要把上文带进来"),
            "需要明确禁止复读语义"
        );
        assert!(
            s.contains("assistant") || s.contains("已经整理"),
            "需要点名是 assistant role 的历史输出 / 整理后内容"
        );
        assert!(
            s.contains("当前") && s.contains("最新"),
            "需要明确：只输出当前最新一条"
        );
    }

    #[test]
    fn polish_prompt_does_not_force_output_language_preference() {
        let (system_prompt, user_prompt) = compose_polish_prompts(
            "Please keep this sentence in English",
            PolishMode::Light,
            &[],
            "Keep the original language and add punctuation.",
            &["繁體中文".to_string()],
            ChineseScriptPreference::Traditional,
            OutputLanguagePreference::ZhTw,
            None,
            false,
        );

        assert!(
            system_prompt.contains("中文输出偏好"),
            "script preference should still be present for Chinese text"
        );
        assert!(
            !system_prompt.contains("最终输出语言偏好")
                && !system_prompt.contains("最終輸出語言偏好"),
            "dictation polish must not translate just because UI/output preference is zh-TW"
        );
        assert!(user_prompt.contains("Please keep this sentence in English"));
    }

    #[test]
    fn qa_prompt_may_still_use_output_language_preference() {
        let system_prompt = compose_qa_system_prompt(
            &["繁體中文".to_string()],
            ChineseScriptPreference::Traditional,
            OutputLanguagePreference::ZhTw,
            None,
        );

        assert!(
            system_prompt.contains("最終輸出語言偏好"),
            "QA answers may still follow the configured answer language preference"
        );
    }

    #[test]
    fn clean_polish_output_strips_think_tag_block() {
        let content =
            "<think>先分析用户意图。\n这里可能很长。</think>\n\n请明天上午十点提醒我开会。";

        assert_eq!(clean_polish_output(content), "请明天上午十点提醒我开会。");
    }

    #[test]
    fn clean_polish_output_strips_think_tag_with_attributes_and_case() {
        let content = r#"<THINK reason="true">hidden</THINK>
最终文本。"#;

        assert_eq!(clean_polish_output(content), "最终文本。");
    }

    #[test]
    fn clean_polish_output_strips_multiple_think_blocks() {
        let content = "<think>one</think>第一句。<think>two</think>第二句。";

        assert_eq!(clean_polish_output(content), "第一句。第二句。");
    }

    #[test]
    fn strip_thinking_blocks_ignores_non_think_and_unclosed_tags() {
        assert!(matches!(
            strip_thinking_blocks("普通文本"),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            strip_thinking_blocks("<thinking>保留</thinking>正文"),
            "<thinking>保留</thinking>正文"
        );
        assert_eq!(
            strip_thinking_blocks("<think>未闭合正文"),
            "<think>未闭合正文"
        );
    }

    #[test]
    fn openai_gpt6_chat_requests_omit_sampling_and_use_supported_reasoning_efforts() {
        for (model, off) in [
            ("gpt-6-luna", "none"),
            ("gpt-6-sol", "none"),
            ("gpt-6.1-terra", "none"),
            ("gpt-6-astra", "low"),
            ("gpt-6.1-sol", "low"),
            ("gpt-6.2-astra", "low"),
            ("gpt-6.2-sol", "low"),
            (" openai/GPT-6-LUNA-2026-10-01 ", "none"),
        ] {
            for thinking in [false, true] {
                let provider = OpenAICompatibleLLMProvider::new(
                    OpenAICompatibleConfig::new(
                        "openai",
                        "OpenAI",
                        "https://api.openai.com/v1",
                        "mock",
                        model,
                    )
                    .with_thinking_enabled(thinking),
                );

                for stream in [false, true] {
                    let body = provider
                        .chat_body(stream, vec![json!({ "role": "user", "content": "test" })]);
                    assert_eq!(body["stream"], stream);
                    assert_eq!(
                        body["reasoning_effort"],
                        if thinking { "medium" } else { off },
                        "{model}"
                    );
                    for unsupported in ["temperature", "top_p", "logprobs", "top_logprobs"] {
                        assert!(body.get(unsupported).is_none(), "{model}: {unsupported}");
                    }
                }
            }
        }
    }

    #[test]
    fn gpt6_compatibility_is_scoped_to_openai_and_leaves_unknown_effort_unset() {
        for (id, model, uses_temperature) in [
            ("openai", "gpt-6.3-new", false),
            ("openai", "gpt-6-luna-custom", false),
            ("openai", "gpt-60-example", true),
            ("openai", "gpt-4o-mini", true),
            ("groq", "gpt-6-luna", true),
        ] {
            let provider = OpenAICompatibleLLMProvider::new(OpenAICompatibleConfig::new(
                id,
                id,
                "https://example.com/v1",
                "mock",
                model,
            ));
            let body = provider.chat_body(false, Vec::new());
            assert_eq!(
                body.get("temperature").is_some(),
                uses_temperature,
                "{id}/{model}"
            );
            assert!(body.get("reasoning_effort").is_none(), "{id}/{model}");
        }
    }

    #[test]
    fn openai_chat_body_adds_reasoning_effort_for_openai_reasoning_model() {
        let provider = OpenAICompatibleLLMProvider::new(
            OpenAICompatibleConfig::new(
                "openai",
                "OpenAI",
                "https://api.openai.com/v1",
                "k",
                "gpt-5-mini",
            )
            .with_thinking_enabled(true),
        );

        let body = provider.chat_body(false, vec![json!({ "role": "user", "content": "hi" })]);

        assert_eq!(body["reasoning_effort"], "medium");
    }

    #[test]
    fn openai_chat_body_omits_reasoning_effort_for_non_reasoning_chat_models() {
        for model in ["gpt-4o-mini", "gpt-4o", "gpt-4.1-nano"] {
            let provider = OpenAICompatibleLLMProvider::new(
                OpenAICompatibleConfig::new(
                    "openai",
                    "OpenAI",
                    "https://api.openai.com/v1",
                    "k",
                    model,
                )
                .with_thinking_enabled(true),
            );

            let body = provider.chat_body(false, vec![json!({ "role": "user", "content": "hi" })]);

            assert!(
                body.get("reasoning_effort").is_none(),
                "{model} must not receive reasoning_effort"
            );
        }
    }

    #[test]
    fn openai_chat_body_uses_high_reasoning_effort_for_gpt_5_pro() {
        for thinking_enabled in [false, true] {
            let provider = OpenAICompatibleLLMProvider::new(
                OpenAICompatibleConfig::new(
                    "openai",
                    "OpenAI",
                    "https://api.openai.com/v1",
                    "k",
                    "gpt-5-pro",
                )
                .with_thinking_enabled(thinking_enabled),
            );

            let body = provider.chat_body(false, vec![json!({ "role": "user", "content": "hi" })]);

            assert_eq!(body["reasoning_effort"], "high");
        }
    }

    #[test]
    fn openai_chat_body_lowers_reasoning_when_disabled_for_channel() {
        let provider = OpenAICompatibleLLMProvider::new(OpenAICompatibleConfig::new(
            "codingPlanX",
            "Coding Plan X",
            "https://api.codingplanx.ai/v1",
            "k",
            "any-model",
        ));

        let body = provider.chat_body(false, vec![json!({ "role": "user", "content": "hi" })]);

        assert_eq!(body["reasoning_effort"], "low");
    }

    #[test]
    fn openai_chat_body_adds_enable_thinking_for_alibaba_channel() {
        let provider = OpenAICompatibleLLMProvider::new(
            OpenAICompatibleConfig::new(
                "alibabaCoding",
                "Alibaba Coding",
                "https://coding-intl.dashscope.aliyuncs.com/v1",
                "k",
                "any-model",
            )
            .with_thinking_enabled(true),
        );

        let body = provider.chat_body(false, vec![json!({ "role": "user", "content": "hi" })]);

        assert_eq!(body["enable_thinking"], true);
    }

    #[test]
    fn openai_chat_body_adds_openrouter_reasoning_control() {
        let provider = OpenAICompatibleLLMProvider::new(OpenAICompatibleConfig::new(
            "openrouterFree",
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            "k",
            "openai/gpt-5-mini",
        ));

        let body = provider.chat_body(true, vec![json!({ "role": "user", "content": "hi" })]);

        assert_eq!(body["reasoning"]["effort"], "none");
        assert_eq!(body["reasoning"]["exclude"], true);
    }

    #[test]
    fn openai_chat_body_adds_openrouter_reasoning_by_channel_not_model() {
        let provider = OpenAICompatibleLLMProvider::new(OpenAICompatibleConfig::new(
            "openrouterFree",
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            "k",
            "qwen/qwen3-coder:free",
        ));

        let body = provider.chat_body(true, vec![json!({ "role": "user", "content": "hi" })]);

        assert_eq!(body["reasoning"]["effort"], "none");
        assert_eq!(body["reasoning"]["exclude"], true);
    }

    #[test]
    fn openai_chat_body_adds_deepseek_thinking_toggle_by_channel() {
        let provider = OpenAICompatibleLLMProvider::new(OpenAICompatibleConfig::new(
            "deepseek",
            "DeepSeek",
            "https://api.deepseek.com/v1",
            "k",
            "any-model",
        ));

        let body = provider.chat_body(false, vec![json!({ "role": "user", "content": "hi" })]);

        assert_eq!(body["thinking"]["type"], "disabled");
    }

    #[test]
    fn openai_chat_body_omits_thinking_control_for_unknown_provider() {
        let provider = OpenAICompatibleLLMProvider::new(
            OpenAICompatibleConfig::new(
                "custom",
                "Custom",
                "https://example.test/v1",
                "k",
                "custom-model",
            )
            .with_thinking_enabled(true),
        );

        let body = provider.chat_body(false, vec![json!({ "role": "user", "content": "hi" })]);

        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("enable_thinking").is_none());
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn structured_prompt_anchors_on_high_density_examples_and_term_protection() {
        let prompt = prompts::system_prompt(PolishMode::Structured);

        // v2.0：八节中文序号骨架。结构化判断 + 双层格式 + 事项数规则必须靠前讲清楚。
        assert!(prompt.contains("# 二、结构化判断（核心）"));
        assert!(prompt.contains("# 三、双层格式"));
        assert!(prompt.contains("第一层（主题）"));
        assert!(prompt.contains("第二层（子项）"));
        assert!(prompt.contains("事项仅 1 条"));
        assert!(prompt.contains("事项 = 2 条"));
        assert!(prompt.contains("事项 ≥ 3 条"));

        // 防回归：模型名、字段名、布尔值和版本号必须被显式保护。
        assert!(prompt.contains("Claude"));
        assert!(prompt.contains("Gemini"));
        assert!(prompt.contains("Cappuccino"));
        assert!(prompt.contains("Coder"));
        assert!(prompt.contains("LongCat"));
        assert!(prompt.contains("Secret Key"));
        assert!(prompt.contains("true / false / null"));
        assert!(prompt.contains("GPT-5.6"));
        assert!(prompt.contains("**不**简写成 GPT-5、Claude 4"));

        // 4 个核心示例的锚点：超长 GitHub 请求、已编号工作日报、散乱长口述、AI 日报。
        assert!(prompt.contains("帮忙给 GitHub 提个请求，主要包含以下内容："));
        assert!(prompt.contains("代码与功能优化"));
        assert!(prompt.contains("今天的工作小结如下："));
        assert!(prompt.contains("Gemini 3.2 版本更名为 Gemini 3.5"));
        assert!(prompt.contains("remote control 的参数值更改为 true"));
    }

    #[test]
    fn structured_prompt_keeps_regrouping_and_no_loss_guards() {
        let prompt = prompts::system_prompt(PolishMode::Structured);

        // v1.3.0 回归的关键规则：已编号 ≠ 不用改、≥3 必须重组、仅 1 条事项输出连贯段落。
        assert!(
            prompt.contains("照抄原结构 = 失败"),
            "Structured prompt 必须把照抄原结构判为失败"
        );
        assert!(
            prompt.contains("输出连贯段落"),
            "Structured prompt 必须避免短输入过度结构化（仅 1 条事项 → 连贯段落）"
        );
        assert!(
            prompt.contains("不丢失任何一件事"),
            "Structured prompt 必须明确防止事项丢失"
        );
        assert!(
            prompt.contains("不补充用户没说过的实现方案"),
            "Structured prompt 必须禁止替用户编造实现方案"
        );
        assert!(
            prompt.contains("即使原文已经写成"),
            "Structured prompt 必须显式说明已编号的输入也要重新归类"
        );
    }

    #[test]
    fn user_prompt_no_longer_says_input_is_not_a_task() {
        // 回归 #305：旧 framing "它不是问题，也不是任务" 会让 LLM 把
        // 已书面化的输入误判为"已经整理好"。新 framing 让位给 system
        // prompt 的 mode 描述。
        let user = prompts::user_prompt("发布前要做几件事。");
        assert!(
            !user.contains("\u{4E0D}是问题"),
            "user_prompt 必须去掉\"它不是问题\"的强 framing"
        );
        assert!(
            !user.contains("\u{4E0D}是任务"),
            "user_prompt 必须去掉\"它不是任务\"的强 framing"
        );
        assert!(
            user.contains("system prompt"),
            "user_prompt 应当指向 system prompt 的 mode 描述"
        );
        assert!(user.contains("<raw_transcript>"));
    }

    #[test]
    fn compose_system_prompt_prefers_correct_spelling_for_hotwords() {
        let prompt = compose_system_prompt(
            &prompts::system_prompt(PolishMode::Light),
            &["GitHub".into(), "OpenLess".into()],
        );

        assert!(prompt.contains("用户希望以下写法在输出中保持准确"));
        assert!(prompt.contains("同音或形近误识别时，优先按上述写法输出"));
        assert!(prompt.contains("- GitHub"));
        assert!(prompt.contains("- OpenLess"));
    }

    #[test]
    fn hotword_preview_uses_correct_misrecognition_wording() {
        let preview = compose_hotword_block_preview(&["OpenLess".into()]);

        assert!(preview.contains("同音或形近误识别时，优先按上述写法输出"));
        assert!(!preview.contains("近形词识别"));
    }

    #[test]
    fn compose_system_prompt_uses_user_style_system_prompt_as_base() {
        let prompt = compose_system_prompt("像正式邮件，但结尾不要客套话", &[]);

        assert_eq!(prompt, "像正式邮件，但结尾不要客套话");
    }

    #[test]
    fn common_rules_include_auto_correction_and_natural_organization() {
        // 只有 Raw 仍走标准 ROLE_BLOCK / COMMON_RULES / OUTPUT_BLOCK wrapper。
        // Light / Structured / Formal 已切到 v2 PRO 自带 prompt（含独立 ASR 纠错 + 分级策略）。
        let raw = prompts::system_prompt(PolishMode::Raw);
        assert!(raw.contains("5) 自动纠错"), "Raw prompt 缺少自动纠错规则");
        assert!(raw.contains("根目录"), "Raw prompt 缺少根目录纠错示例");
        assert!(
            raw.contains("按用户的整体意图把零碎口语组织成协调、自然的书面表达"),
            "Raw prompt 缺少自然组织扩展"
        );

        // v2 PRO 自带 prompt 必须共享：四/五、ASR 纠错段 + 高/低置信度分级 + 根目录词条。
        for mode in [
            PolishMode::Light,
            PolishMode::Structured,
            PolishMode::Formal,
        ] {
            let prompt = prompts::system_prompt(mode);
            let has_asr_heading =
                prompt.contains("# 四、ASR 纠错") || prompt.contains("# 五、ASR 纠错");
            assert!(has_asr_heading, "{mode:?} prompt 缺少 v2 自带 ASR 纠错段落");
            assert!(
                prompt.contains("根目录"),
                "{mode:?} prompt 缺少根目录纠错示例"
            );
            assert!(
                prompt.contains("**高置信度**") && prompt.contains("**低置信度**"),
                "{mode:?} prompt 缺少分级置信度策略"
            );
        }
    }

    #[test]
    fn translate_prompt_swaps_to_en_dedicated_when_target_is_english() {
        // 英文目标：整段切到 EN_TRANSLATE_SYSTEM_PROMPT，不再带通用 base 的 \"# 任务（翻译输出）\" 标题。
        let en = prompts::translate_system_prompt("English");
        assert!(
            en.contains("# 任务（中文转写 → 英文翻译）"),
            "English target 必须使用 EN 专用 prompt"
        );
        assert!(
            !en.contains("# 任务（翻译输出）"),
            "English target 不应再带通用 base 标题"
        );
        assert!(en.contains("# 工作流程"));
        assert!(en.contains("# 中→英术语规范化"));
        assert!(en.contains("# 翻译要求"));
        assert!(en.contains("# 禁止"));
        assert!(en.contains("Secret Key"));
        assert!(en.contains("App ID"));
        assert!(en.contains("authentication failure"));
        assert!(en.contains("Chinglish"));

        // 非英文目标：仍走通用 base，不应包含 EN 专用 prompt 的任何独占段。
        let zh_tw = prompts::translate_system_prompt("繁体中文");
        assert!(zh_tw.contains("# 任务（翻译输出）"));
        assert!(
            !zh_tw.contains("# 任务（中文转写 → 英文翻译）"),
            "非英文目标不应误用 EN 专用 prompt"
        );

        // 别名容忍：'美式英文' / '英文' / 'english' / 'British English' 都走 EN 专用 prompt。
        for alias in ["美式英文", "英文", "english", "British English"] {
            assert!(
                prompts::translate_system_prompt(alias).contains("# 任务（中文转写 → 英文翻译）"),
                "alias '{alias}' should resolve to English target"
            );
        }
    }

    #[test]
    fn codex_oauth_reads_codex_app_auth_file_without_refresh() {
        let exp = unix_now_secs() + 3600;
        let auth_path = write_codex_auth_fixture("acct-openless", exp);

        let creds = CodexOAuthCredentials::load_from_path(&auth_path).unwrap();

        assert_eq!(
            creds.access_token,
            fixture_access_token("acct-openless", exp)
        );
        assert_eq!(creds.account_id, "acct-openless");
        assert!(creds.expires_at_unix_secs > unix_now_secs());

        let _ = std::fs::remove_file(auth_path);
    }

    #[test]
    fn codex_oauth_accepts_real_auth_file_without_account_claim() {
        let path = unique_codex_auth_path("auth-no-claim");
        let exp = unix_now_secs() + 3600;
        let token = fixture_access_token_without_account_claim(exp);
        std::fs::write(
            &path,
            format!(
                r#"{{"tokens":{{"access_token":"{}","account_id":"acct-openless"}}}}"#,
                token
            ),
        )
        .unwrap();

        let creds = CodexOAuthCredentials::load_from_path(&path).unwrap();

        assert_eq!(creds.account_id, "acct-openless");
        assert_eq!(creds.expires_at_unix_secs, exp);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn codex_oauth_rejects_mismatched_account_claim() {
        let path = unique_codex_auth_path("auth-mismatch");
        let token = fixture_access_token("acct-a", unix_now_secs() + 3600);
        std::fs::write(
            &path,
            format!(
                r#"{{"tokens":{{"access_token":"{}","account_id":"acct-b"}}}}"#,
                token
            ),
        )
        .unwrap();

        let err = CodexOAuthCredentials::load_from_path(&path).unwrap_err();

        assert!(matches!(err, LLMError::CodexAuth(_)));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn default_codex_auth_path_falls_back_to_userprofile_when_home_missing() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvSnapshot::capture(&[
            "OPENLESS_CODEX_AUTH_PATH",
            "HOME",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
        ]);
        let userprofile = std::env::temp_dir().join("openless-codex-userprofile");
        std::env::remove_var("OPENLESS_CODEX_AUTH_PATH");
        std::env::remove_var("HOME");
        std::env::set_var("USERPROFILE", &userprofile);
        std::env::remove_var("HOMEDRIVE");
        std::env::remove_var("HOMEPATH");

        assert_eq!(
            default_codex_auth_path(),
            userprofile.join(".codex").join("auth.json")
        );
    }

    #[test]
    fn codex_oauth_config_lowers_reasoning_when_thinking_disabled() {
        let config = CodexOAuthConfig::new("gpt-5.5").with_thinking_enabled(false);

        assert_eq!(config.reasoning_effort.as_deref(), Some("low"));
    }

    #[tokio::test]
    async fn codex_oauth_provider_streams_text_from_codex_responses() {
        let auth_path = write_codex_auth_fixture("acct-openless", unix_now_secs() + 3600);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            let request_text = String::from_utf8_lossy(&request);
            let request_text_lower = request_text.to_ascii_lowercase();
            assert!(request_text.starts_with("POST /codex/responses HTTP/1.1"));
            assert!(request_text_lower.contains("authorization: bearer "));
            assert!(request_text_lower.contains("chatgpt-account-id: acct-openless"));
            assert!(request_text_lower.contains("openai-beta: responses=experimental"));
            assert!(request_text_lower.contains("originator: codex_cli_rs"));
            assert!(request_text.contains(r#""store":false"#));
            assert!(request_text.contains(r#""stream":true"#));
            assert!(request_text.contains(r#""role":"developer"#));
            assert!(request_text.contains(r#""type":"input_text"#));
            assert!(request_text.contains(r#""reasoning":{"effort":"medium"}"#));
            assert!(!request_text.contains(r#""temperature":"#));

            let body = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"最终🙂\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"文本。\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n"
            );
            let split = split_inside(body, "🙂");
            write_chunked_sse_response(
                &mut stream,
                &[&body.as_bytes()[..split], &body.as_bytes()[split..]],
            );
        });

        let provider = CodexOAuthLLMProvider::new(
            CodexOAuthConfig::new("gpt-5.5")
                .with_base_url(format!("http://{}", addr))
                .with_auth_path(auth_path.clone()),
        );
        let output = provider
            .polish(
                "原文",
                PolishMode::Raw,
                &[],
                "",
                &[],
                ChineseScriptPreference::Auto,
                OutputLanguagePreference::Auto,
                None,
                &[],
            )
            .await
            .unwrap();

        assert_eq!(output, "最终🙂文本。");
        server.join().unwrap();
        let _ = std::fs::remove_file(auth_path);
    }

    #[tokio::test]
    async fn chat_completion_omits_authorization_when_api_key_is_empty() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let mut request = Vec::new();
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let request_text = String::from_utf8_lossy(&request);
            assert!(!request_text.contains("Authorization: Bearer"));

            let body = r#"{"choices":[{"message":{"content":"最终文本。"}}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let provider = OpenAICompatibleLLMProvider::new(OpenAICompatibleConfig::new(
            "ark",
            "Doubao Ark",
            format!("http://{}", addr),
            "",
            "deepseek-v3-2",
        ));

        let output = provider
            .polish(
                "原文",
                PolishMode::Raw,
                &[],
                "",
                &[],
                ChineseScriptPreference::Auto,
                OutputLanguagePreference::Auto,
                None,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(output, "最终文本。");

        server.join().unwrap();
    }
}
