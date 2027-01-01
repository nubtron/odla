//! Model providers, on top of rig. A provider is three independent choices:
//!
//! - the protocol, which rig picks from the vendor (Codex: Responses,
//!   OpenRouter: Chat Completions) unless [`Endpoint::protocol`] overrides it;
//! - the [`Endpoint`] it is sent to;
//! - the [`Auth`] it is sent with.
//!
//! An AI gateway is therefore a vendor's protocol with another base URL and key.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, bail};
use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use rig_core::catalog::{Catalog, ModelFacts, ModelSpec, ReasoningSupport};
use rig_core::completion::options::{CacheRetention, Effort as RigEffort, GenerationOptions, Reasoning, ServiceTier as RigServiceTier, Verbosity as RigVerbosity};
use rig_core::completion::{CompletionRequest, FinishReason, ToolDefinition};
use rig_core::driver::DynModel;
use rig_core::error::{ErrorKind, ErrorReport, ProviderError};
use rig_core::http_client::{self, DynHttpClient, Exchange, HttpMiddleware};
use rig_core::message::Message;
use rig_core::operation::Completion;
use rig_core::providers::auth::{AuthContext, AuthError, DeviceCodeHandler, FileTokenStore};
use rig_core::providers::chatgpt::auth::{AuthSource, Authenticator};
use rig_core::providers::openai::responses_api::SystemInstructionsPlacement;
use rig_core::providers::openai::wire::{OpenAIConfig, Route};
use rig_core::providers::openrouter::extension::OpenRouterOptions;
use rig_core::providers::registry::{ProviderConfig, ProviderId};
use rig_core::streaming::{Item, StreamEvent};
use serde_json::{Value, json};

pub use rig_core::providers::registry::Format as Protocol;

use crate::config::{Limits, ModelConfig, OpenAiRoute, variable};
use crate::duration;
use crate::images;
use crate::model::{Delta, Effort, ModelClient, ModelError, Pricing, ReplyTime, Request, Retry, ServiceTier, Turn, Usage, Verbosity, compaction_limit};
use crate::paths;
use crate::secrets::SealedStore;

#[derive(Clone, Debug)]
pub struct Endpoint {
    /// rig's vendor name: `chatgpt`, `openrouter`, `openai`...
    pub vendor: String,
    pub base_url: Option<String>,
    pub protocol: Option<Protocol>,
}

/// The headers that the user set for a provider.
struct ExtraHeaders(HeaderMap);

impl HttpMiddleware for ExtraHeaders {
    fn before_request_headers<'a>(&'a self, _: Exchange<'a>, headers: &'a mut HeaderMap) -> BoxFuture<'a, http_client::Result<()>> {
        // In place of one of the same name that rig sets.
        for (name, value) in &self.0 {
            headers.insert(name, value.clone());
        }
        Box::pin(async { Ok(()) })
    }
}

/// Sends the key as a bearer token instead of in the vendor's own header. rig can
/// do this for Claude's format, but not for Gemini's. The last header is Azure's.
struct Bearer;

impl HttpMiddleware for Bearer {
    fn before_request_headers<'a>(&'a self, _: Exchange<'a>, headers: &'a mut HeaderMap) -> BoxFuture<'a, http_client::Result<()>> {
        for name in ["x-api-key", "x-goog-api-key", "api-key"] {
            if let Some(key) = headers.remove(name) {
                let mut value = HeaderValue::from_bytes(&[b"Bearer ", key.as_bytes()].concat()).expect("it was a valid header");
                value.set_sensitive(true);
                headers.insert(AUTHORIZATION, value);
            }
        }
        Box::pin(async { Ok(()) })
    }
}

/// The shared client, which sends the key and adds headers as set for the provider
/// of `config`.
pub(crate) fn http(config: &ModelConfig) -> anyhow::Result<DynHttpClient> {
    let mut http = rig_reqwest::shared();
    // First, so that it leaves the headers of the user alone.
    if config.bearer {
        http = http.with_middleware(Bearer);
    }
    if config.headers.is_empty() {
        return Ok(http);
    }
    let mut headers = HeaderMap::new();
    for (name, value) in &config.headers {
        // The value is left out of the error: it may be a secret.
        let wrong = || format!("the header `{name}` of {} is not valid", config.provider);
        let mut value = HeaderValue::from_str(value).with_context(wrong)?;
        value.set_sensitive(true);
        headers.insert(HeaderName::from_bytes(name.as_bytes()).with_context(wrong)?, value);
    }
    Ok(http.with_middleware(ExtraHeaders(headers)))
}

/// The key of a provider, which may last only an hour or so when a command prints it.
pub struct Key {
    config: ModelConfig,
    /// Locked while the command runs, so that requests at the same time run it once.
    held: tokio::sync::Mutex<Option<String>>,
}

impl Key {
    pub(crate) fn new(config: ModelConfig) -> Self {
        Self { config, held: Default::default() }
    }

    /// The key, asked for when it is first needed.
    pub(crate) async fn get(&self) -> anyhow::Result<String> {
        let mut held = self.held.lock().await;
        if held.is_none() {
            *held = Some(self.ask(None).await?);
        }
        Ok(held.clone().expect("just set"))
    }

    /// Another key after the provider refused this one, or `None` if there is no other.
    pub(crate) async fn renew(&self, refused: &str) -> anyhow::Result<Option<String>> {
        let mut held = self.held.lock().await;
        // Unless another request got a new one meanwhile.
        if held.as_deref().is_none_or(|key| key == refused) {
            *held = Some(self.ask(Some(refused.to_owned())).await.context("the key was refused, and there is no new one")?);
        }
        Ok(held.clone().filter(|key| key != refused))
    }

    async fn ask(&self, refused: Option<String>) -> anyhow::Result<String> {
        // A command that gets the key may wait for the user.
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || config.api_key(refused.as_deref())).await?
    }
}

#[derive(Clone)]
pub enum Auth {
    /// The ChatGPT login made by `/login` or `odla login`, refreshed as needed.
    ChatGpt(Authenticator),
    ApiKey(String),
    /// The key that is set for a provider, got anew when it is refused.
    Configured(Arc<Key>),
}

impl Auth {
    async fn resolve(&self, http: &DynHttpClient) -> Result<AuthContext, ModelError> {
        match self {
            Self::ChatGpt(auth) => auth.auth_context(http).await.map_err(chatgpt_sign_in_error),
            Self::ApiKey(key) => Ok(with_key(key.clone())),
            Self::Configured(key) => key.get().await.map(with_key).map_err(no_key),
        }
    }

    /// Whether there is another credential than `refused` to try.
    async fn renew(&self, refused: &AuthContext) -> Result<bool, ModelError> {
        match self {
            Self::Configured(key) => Ok(key.renew(refused.api_key.expose()).await.map_err(no_key)?.is_some()),
            _ => Ok(false),
        }
    }
}

fn chatgpt_sign_in_error(error: AuthError) -> ModelError {
    // rig gives missing and expired sign-ins the same message, with directions
    // for an app that has a Settings screen.
    if matches!(&error, AuthError::Message(text) if text.starts_with("ChatGPT sign-in required.")) {
        return ModelError::fatal("ChatGPT sign-in required. Use /login, or run `odla login` in a shell, then retry.");
    }
    let offline = is_offline(&error);
    let message = format!("Could not check your ChatGPT sign-in: {error}");
    let report = rig_core::client::signed_in::failed_sign_in(error);
    ModelError { message, ..to_error(report, offline) }
}

fn with_key(key: String) -> AuthContext {
    AuthContext { api_key: key.into(), account_id: None, api_base: None }
}

fn no_key(error: anyhow::Error) -> ModelError {
    ModelError::fatal(format!("{error:#}"))
}

type Show = Box<dyn Fn(&str, &str) + Send + Sync>;

/// What shows the page and the code of the sign-in that runs.
static SHOW: Mutex<Option<Show>> = Mutex::new(None);

/// The same one for all models: it remembers the token until that expires, so with
/// one each, those in use would go on with the old account after a new sign-in.
fn chatgpt() -> Authenticator {
    static SHARED: OnceLock<Authenticator> = OnceLock::new();
    let show = DeviceCodeHandler::new(|prompt| {
        if let Some(show) = &*SHOW.lock().unwrap() {
            show(&prompt.verification_uri, &prompt.user_code);
        }
    });
    // A request does not start a sign-in by itself.
    SHARED.get_or_init(|| Authenticator::new(AuthSource::OAuth, SealedStore(FileTokenStore::new(paths::auth())), show, false)).clone()
}

/// Sign in to ChatGPT with a code entered in any browser. `show` gets the page
/// to open and the code. The models in use go on with the new sign-in.
pub async fn login(show: impl Fn(&str, &str) + Send + Sync + 'static) -> anyhow::Result<()> {
    *SHOW.lock().unwrap() = Some(Box::new(show));
    chatgpt().sign_in_with_device_code(&rig_reqwest::shared()).await?;
    Ok(())
}

/// What rig's catalog says about one model.
///
/// The catalog lists every model there is and takes about 8 MB once loaded, so
/// a program that stays open should get this from a short-lived process:
/// [`ModelInfo::load`] there, then [`ModelInfo::from_json`] here.
#[derive(Clone, Debug)]
pub struct ModelInfo {
    spec: ModelSpec,
    /// The catalog's rows that rig may ask for besides the model's own: the
    /// same model as OpenAI lists it. Asking for any other loads the catalog.
    related: Catalog,
}

/// The window assumed for a model that the catalog does not list. When it is
/// less, the provider says so and the conversation is summed up then.
const UNLISTED_WINDOW: u32 = 1_000_000;
/// And the efforts: about all models that think take these.
const UNLISTED_EFFORTS: [Effort; 3] = [Effort::Low, Effort::Medium, Effort::High];

impl ModelInfo {
    /// `None` when rig does not know the vendor. Loads the catalog.
    pub fn load(vendor: &str, model: &str) -> Option<Self> {
        let mut spec = match Catalog::builtin().resolve(&format!("{vendor}/{model}")) {
            Ok(found) => found.spec.clone(),
            Err(_) => {
                let mut spec = ModelSpec::new(ProviderId::catalog(vendor)?, model)
                    .with_context_window(UNLISTED_WINDOW)
                    .with_tools(true)
                    .with_reasoning(ReasoningSupport::Unknown { default: None });
                spec.input.image = true;
                spec
            }
        };
        let plain = model.rsplit('/').next().unwrap_or(model);
        let related = Catalog::builtin().resolve(&format!("openai/{plain}")).ok().map(|found| found.spec.clone());
        // The catalog has none for a plan: what the same calls cost with the API.
        if vendor == "chatgpt" {
            spec.pricing = spec.pricing.or(related.as_ref().and_then(|row| row.pricing));
        }
        Some(Self::new(spec, related))
    }

    fn new(spec: ModelSpec, related: Option<ModelSpec>) -> Self {
        let mut rows = Catalog::default();
        rows.insert(spec.clone());
        if let Some(related) = related {
            rows.insert(related);
        }
        Self { spec, related: rows }
    }

    pub fn to_json(&self) -> String {
        let related = self.related.iter().find(|row| **row != self.spec);
        serde_json::to_string(&(&self.spec, related)).expect("a model spec is plain data")
    }

    pub fn from_json(json: &str) -> Option<Self> {
        let (spec, related) = serde_json::from_str(json).ok()?;
        Some(Self::new(spec, related))
    }

    /// These facts with what `config` says instead.
    fn configured(mut self, config: &ModelConfig) -> anyhow::Result<Self> {
        let mut spec = self.spec.clone();
        if let Some(window) = config.limits.context_window {
            spec.context_window = Some(window);
            spec.max_input_tokens = None;
        }
        if let Some(efforts) = &config.limits.efforts {
            let mut levels: Vec<RigEffort> = efforts.iter().copied().filter_map(to_level).collect();
            levels.sort_by_key(|level| level.as_str().parse::<Effort>().ok());
            let can_disable = efforts.contains(&Effort::Off);
            spec.reasoning = ReasoningSupport::Listed { levels, budget: None, can_disable, default: None };
        }
        if let Some(price) = config.limits.price {
            spec.pricing = Some(price.into());
        }
        if let Some(format) = config.format {
            spec.provider = ProviderId::new(&config.vendor, format)
                .with_context(|| format!("{} does not speak the {} format", config.vendor, format.as_str()))?;
        }
        // Claude's API refuses a request that does not say how long the reply may be.
        if config.limits.max_output_tokens.is_none()
            && let Some(ProviderConfig::Anthropic(api)) = spec.provider.config("")
            && api.dialect.default_max_tokens(&ModelFacts::new(spec.clone()), &config.model).is_none()
        {
            bail!(
                "it is not known how long a reply of {0} may be. Say so in {1}: `providers[{2:?}] = {{models = {{[{3:?}] = {{max_output_tokens = ...}}}}}}`",
                config.name,
                crate::init::path().display(),
                config.provider,
                config.model
            );
        }
        self.related.insert(spec.clone());
        self.spec = spec;
        Ok(self)
    }

    pub fn context_window(&self) -> Option<u64> {
        self.spec.input_limit().map(u64::from)
    }

    fn efforts(&self) -> Vec<Effort> {
        match &self.spec.reasoning {
            ReasoningSupport::None => Vec::new(),
            // The first choice is to say nothing. The others are named as ours.
            known @ ReasoningSupport::Listed { .. } => known.choices().iter().filter_map(|choice| choice.name.parse().ok()).collect(),
            _ => UNLISTED_EFFORTS.into(),
        }
    }
}

/// The efforts that `config` can be used with, least first. `info` is what the
/// catalog says about it. Empty when the model takes none.
pub fn efforts(config: &ModelConfig, info: Option<&ModelInfo>) -> Vec<Effort> {
    if config.limits.reasoning == Some(false) {
        return Vec::new();
    }
    if let Some(mut efforts) = config.limits.efforts.clone() {
        efforts.sort();
        return efforts;
    }
    info.map_or_else(|| UNLISTED_EFFORTS.into(), ModelInfo::efforts)
}

pub struct RigClient {
    name: String,
    model: String,
    endpoint: Endpoint,
    auth: Auth,
    info: Option<ModelInfo>,
    limits: Limits,
    /// Instead of the vendor's own, if it has one.
    session_header: Option<&'static str>,
    /// For the model only: a login goes to someone else, who must not get the
    /// provider's headers.
    http: DynHttpClient,
    /// The model connected with the last credential, kept until that changes.
    connected: Mutex<Option<(AuthContext, DynModel<Completion>)>>,
}

impl RigClient {
    pub fn new(endpoint: Endpoint, model: impl Into<String>, auth: Auth) -> Self {
        let model = model.into();
        Self {
            name: format!("{}/{model}", endpoint.vendor),
            model,
            endpoint,
            auth,
            info: None,
            limits: Limits::default(),
            session_header: None,
            http: rig_reqwest::shared(),
            connected: Mutex::default(),
        }
    }

    /// Connect with these facts instead of loading the catalog.
    pub fn with_info(mut self, info: Option<ModelInfo>) -> Self {
        self.info = info;
        self
    }

    /// The model `config` describes: `codex` with the ChatGPT login, others
    /// with a key from the environment or a command. `<PROVIDER>_BASE_URL` redirects any.
    pub fn from_config(config: &ModelConfig, info: Option<ModelInfo>) -> anyhow::Result<Self> {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let auth = if config.provider == "codex" {
            Auth::ChatGpt(chatgpt())
        } else {
            // Now, so that a missing key is an error before the first request.
            let held = Some(config.api_key(None)?).into();
            Auth::Configured(Arc::new(Key { config: config.clone(), held }))
        };
        let base_url = var(&variable(&config.provider, "BASE_URL")).or_else(|| config.base_url.clone());
        let info = info.map(|info| info.configured(config)).transpose()?;
        // With facts, the format is in them.
        let protocol = if info.is_some() { None } else { config.format };
        let endpoint = Endpoint { vendor: config.vendor.clone(), base_url, protocol };
        let mut client = Self::new(endpoint, &config.model, auth).with_info(info);
        client.limits = config.limits.clone();
        client.http = http(config)?;
        // rig takes only names that last. This is a few bytes for each change of model.
        client.session_header = config.session_header.clone().map(|name| &*name.leak());
        Ok(client)
    }

    /// `usage` with its cost, where that can be known. rig leaves it out for a plan,
    /// such as ChatGPT's, even when the model has a price.
    fn priced(&self, mut usage: Usage) -> Usage {
        if usage.cost.is_none() {
            usage.cost = self.price().and_then(|price| price.cost(&usage));
        }
        usage
    }

    /// The model, and the credential it is connected with.
    async fn connect(&self) -> Result<(DynModel<Completion>, AuthContext), ModelError> {
        let context = self.auth.resolve(&rig_reqwest::shared()).await?;
        if let Some((held, model)) = &*self.connected.lock().unwrap()
            && *held == context
        {
            return Ok((model.clone(), context));
        }
        let unknown = || ModelError::fatal(format!("rig cannot connect to {}", self.endpoint.vendor));
        let (mut spec, catalog) = match &self.info {
            Some(ModelInfo { spec, related }) => (spec.clone(), related),
            None => (ModelInfo::load(&self.endpoint.vendor, &self.model).ok_or_else(unknown)?.spec, Catalog::builtin()),
        };
        if let Some(protocol) = self.endpoint.protocol {
            spec.provider = ProviderId::new(&self.endpoint.vendor, protocol).ok_or_else(unknown)?;
        }
        let mut config = spec.provider.config(context.api_key.clone()).ok_or_else(unknown)?;
        if let Some(url) = self.endpoint.base_url.as_ref().or(context.api_base.as_ref()) {
            config = config.with_base_url(url);
        }
        if let ProviderConfig::OpenAi(openai) = &mut config {
            openai.account_id = context.account_id.clone().or(openai.account_id.take());
            lead_with_system(openai);
            if let Some(route) = self.limits.openai_route {
                openai.route = Some(match route {
                    OpenAiRoute::Chat => Route::Chat,
                    OpenAiRoute::Responses => Route::Responses,
                });
            }
        } else if self.limits.openai_route.is_some() {
            return Err(ModelError::fatal("`openai_route` is only for the openai format"));
        }
        if self.session_header.is_some() {
            match &mut config {
                ProviderConfig::OpenAi(openai) => openai.dialect.quirks.session_header = self.session_header,
                ProviderConfig::Anthropic(claude) => claude.dialect.quirks.session_header = self.session_header,
                _ => return Err(ModelError::fatal("`session_header` is not for the gemini format")),
            }
        }
        let facts = ModelFacts::new(spec).with_catalog(catalog);
        let model = config.completion_model(&self.model, self.http.clone(), facts);
        *self.connected.lock().unwrap() = Some((context.clone(), model.clone()));
        Ok((model, context))
    }
}

/// Send the system prompt as the first item of the input, not as the top-level
/// `instructions` of the Responses format: from GPT-6.2 on, OpenAI puts those after
/// the conversation, so they are never read from the cache. The other formats have
/// one place for it, which comes first. pi does the same.
fn lead_with_system(config: &mut OpenAIConfig) {
    let responses = &mut config.dialect.quirks.responses;
    // Who takes no `system` role in the input, as ChatGPT, has `developer` for it.
    // The others all take `system`, also gateways to models that are not OpenAI's.
    if responses.system_instructions == SystemInstructionsPlacement::AllInstructions {
        responses.system_role = "developer";
    }
    config.system_instructions = Some(SystemInstructionsPlacement::InputSystemMessages);
    // rig has a line of its own for ChatGPT, which needs none.
    config.instructions = None;
}

/// rig's name for `effort`, which has another way to say `off`.
fn to_level(effort: Effort) -> Option<RigEffort> {
    Some(match effort {
        Effort::Off => return None,
        Effort::Minimal => RigEffort::Minimal,
        Effort::Low => RigEffort::Low,
        Effort::Medium => RigEffort::Medium,
        Effort::High => RigEffort::High,
        Effort::XHigh => RigEffort::XHigh,
        Effort::Max => RigEffort::Max,
    })
}

/// How to ask for `effort`, or for what is closest to it that the model takes.
fn reasoning(effort: Effort, info: Option<&ModelInfo>) -> Option<Reasoning> {
    let effort = match info {
        Some(info) => effort.within(&info.efforts())?,
        None => effort,
    };
    // Some models take a number of tokens instead, which rig knows.
    if let Some(choice) = info.and_then(|info| info.spec.reasoning.named(effort.name()).ok()) {
        return choice.reasoning;
    }
    Some(to_level(effort).map_or(Reasoning::Off, Reasoning::from))
}

/// Claude caches only when asked to. Others do it by themselves, and OpenRouter
/// may have fewer hosts for a request that asks.
fn asks_for_cache(name: &str) -> bool {
    name.starts_with("anthropic/") || name.starts_with("openrouter/anthropic/")
}

fn to_rig(name: &str, vendor: &str, request: Request, limits: &Limits, info: Option<&ModelInfo>) -> Result<CompletionRequest, ModelError> {
    let mut tools = Vec::with_capacity(request.tools.len());
    for tool in request.tools {
        let name = tool
            .name
            .as_str()
            .try_into()
            .map_err(|_| ModelError::fatal(format!("invalid tool name `{}`", tool.name)))?;
        tools.push(Arc::new(ToolDefinition::new(name, tool.description, tool.parameters)));
    }
    let mut out = CompletionRequest::new("");
    out.chat_history = Vec::with_capacity(request.messages.len() + 1);
    out.chat_history.push(Arc::new(Message::system(request.system)));
    let sees = limits.images.or(info.map(|info| info.spec.input.image)).unwrap_or(true);
    out.chat_history.extend(request.messages.into_iter().map(|message| images::load(message, sees)));
    out.tools = tools;
    // OpenRouter has its own name for the key: it keeps a session on one host.
    out = out.provider_option(OpenRouterOptions::new().session_id(&request.session_id));
    out.options = GenerationOptions::new().cache_key(request.session_id);
    if asks_for_cache(name) {
        out.options = out.options.cache(CacheRetention::Short);
    }
    let mut params = limits.request.clone();
    if limits.reasoning != Some(false) && let Some(reasoning) = reasoning(request.effort, info) {
        // rig 0.47 does not map typed reasoning for this gateway. Send the
        // field of the model's endpoint, leaving explicit request fields alone.
        if let ("opencode-go", Some(route)) = (vendor, limits.openai_route) {
            if let Reasoning::Effort(level) = reasoning {
                let (field, value) = match route {
                    OpenAiRoute::Chat => ("reasoning_effort", json!(level.as_str())),
                    OpenAiRoute::Responses => ("reasoning", json!({"effort": level.as_str()})),
                };
                params.get_or_insert_with(Default::default).entry(field).or_insert(value);
            }
        } else {
            out.options = out.options.reasoning(reasoning);
        }
    }
    if let Some(tier) = limits.service_tier {
        out.options = out.options.service_tier(match tier {
            ServiceTier::Auto => RigServiceTier::Auto,
            ServiceTier::Default => RigServiceTier::Default,
            ServiceTier::Flex => RigServiceTier::Flex,
            ServiceTier::Priority => RigServiceTier::Priority,
        });
    }
    if let Some(verbosity) = limits.verbosity {
        out.options = out.options.verbosity(match verbosity {
            Verbosity::Low => RigVerbosity::Low,
            Verbosity::Medium => RigVerbosity::Medium,
            Verbosity::High => RigVerbosity::High,
        });
    }
    out.max_tokens = limits.max_output_tokens.map(u64::from);
    out.additional_params = params.map(Value::Object);
    Ok(out)
}

fn failed(error: ProviderError) -> ModelError {
    // Its `source` leaves this one out.
    let offline = matches!(&error, ProviderError::Http(error) if is_offline(&**error));
    to_error(error.report(), offline)
}

/// Whether there was no connection at all, as opposed to one that broke.
fn is_offline(error: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(error), |error| error.source())
        .filter_map(|error| error.downcast_ref::<reqwest::Error>())
        .any(reqwest::Error::is_connect)
}

fn to_error(report: ErrorReport, offline: bool) -> ModelError {
    // What the provider said, in its words, without the JSON it came in.
    let message = clean_message(&report);
    let overflow = is_overflow(&message) || is_overflow(&report.message);
    let now = SystemTime::now();
    let mut wait = report.retry_after(now);
    let code = report.code.as_deref();
    let mut retry = match report.http_status {
        _ if !report.retryable || overflow => Retry::Never,
        _ if offline => Retry::Online,
        // The plan with OpenCode is used up, or its budget. It does not say until when.
        _ if matches!(code, Some("GoUsageLimitError" | "FreeUsageLimitError" | "BudgetLimitError")) => Retry::Never,
        Some(429) => Retry::Busy,
        _ if code == Some("server_is_overloaded") => Retry::Busy,
        _ => Retry::Soon,
    };
    let quick = report.kind == ErrorKind::Http || report.http_status.is_some_and(|status| status >= 500);
    // A ChatGPT plan that is used up looks like any other 429. It says when it is not.
    if matches!(code, Some("usage_limit_reached" | "usage_not_included")) {
        let body = report.provider_response_json().ok().flatten();
        let resets = body.as_ref().and_then(|body| body.pointer("/error/resets_at")?.as_u64());
        // An absurd `resets_at` overflows `SystemTime`; that is no wait, not a panic.
        wait = resets.map(|at| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(at)).map_or(Duration::ZERO, |reset| reset.duration_since(now).unwrap_or_default()));
        retry = Retry::Never;
    }
    ModelError { message, retry, quick, overflow, wait, usage: None }
}

/// `report`'s message with a provider error body replaced by the words in
/// it: rig's message carries the body verbatim, JSON and all, and a 429
/// that is retried five times would dump it five times. The status leads,
/// so the common failures read the same whatever shape a provider sent.
fn clean_message(report: &ErrorReport) -> String {
    let text = report.provider_response_json().ok().flatten().and_then(|body| said(&body));
    let Some(text) = text.map(|text| text.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|text| !text.is_empty()) else {
        return report.message.clone();
    };
    let mut message = match report.provider_response_status() {
        Some(status) => {
            let number = status.as_u16();
            let reason = status.canonical_reason().unwrap_or_default();
            if text.eq_ignore_ascii_case(reason) || text.starts_with(&format!("{number} ")) {
                if text.eq_ignore_ascii_case(reason) { format!("{number} {reason}") } else { text }
            } else if text.starts_with(reason) {
                format!("{number} {text}")
            } else if reason.is_empty() {
                format!("{number}: {text}")
            } else {
                format!("{number} {reason}: {text}")
            }
        }
        None => text,
    };
    if let Some(id) = report.provider_request_id().filter(|id| !message.contains(id)) {
        // rig appended this to its message; keep it, it is what support asks for.
        message += &format!(" (request id: {id})");
    }
    message
}

/// The words in a provider error body, for the shapes they come in:
/// `error.message` (OpenAI, Anthropic, OpenRouter, Gemini), an `error`
/// string, a bare `message`, RFC 7807 `detail` or `title`, and the first
/// of an `errors` list.
fn said(body: &Value) -> Option<String> {
    const WHERE: &[&str] = &["/error/message", "/errors/0/message", "/error", "/message", "/errors/0/detail", "/detail", "/errors/0/title", "/title", "/response/error/message"];
    WHERE.iter().find_map(|at| match body.pointer(at) {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    })
}

/// Providers have no common code for a request that is too long, only words.
fn is_overflow(message: &str) -> bool {
    let message = message.to_lowercase();
    if message.contains("rate limit") || message.contains("too many requests") {
        return false;
    }
    [
        "exceeds the context window",
        "context window exceeded",
        "context_window_exceeded",
        "context_length_exceeded",
        "context length exceeded",
        "maximum context length",
        "prompt is too long",
        "prompt too long",
        "input is too long",
        "reduce the length of the messages",
        "exceeds the maximum number of tokens",
        "exceeds the available context size",
    ]
    .iter()
    .any(|words| message.contains(words))
}

#[async_trait]
impl ModelClient for RigClient {
    fn name(&self) -> &str {
        &self.name
    }

    fn context_window(&self) -> Option<u64> {
        self.info.as_ref()?.context_window()
    }

    fn compact_at(&self) -> Option<u64> {
        self.context_window().map(compaction_limit).into_iter().chain(self.limits.compact_at).min()
    }

    fn price(&self) -> Option<Pricing> {
        let listed = || self.info.as_ref()?.spec.pricing;
        self.limits.price.map(Into::into).or_else(listed)
    }

    fn cache_lifetime(&self) -> Option<Duration> {
        let minutes = self.limits.cache_minutes.filter(|minutes| *minutes > 0.0)?;
        Duration::try_from_secs_f64(minutes * 60.0).ok()
    }

    async fn stream(
        &self,
        request: Request,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<Turn, ModelError> {
        let seconds = self.limits.request_timeout_seconds.map_or(600, |seconds| u64::from(seconds.get()));
        let limit = Duration::from_secs(seconds);
        tokio::time::timeout(limit, self.complete(request, on_delta)).await
            .map_err(|_| ModelError::fatal(format!("Stopped: model request exceeded {}.", duration::human(limit))))?
    }
}

/// The argument text is buffered until a tool call completes. Bound it even
/// when the provider keeps streaming and its idle timeout never fires.
const TOOL_ARGUMENT_LIMIT: usize = 256 * 1024;

impl RigClient {
    async fn complete(
        &self,
        request: Request,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<Turn, ModelError> {
        let request = to_rig(&self.name, &self.endpoint.vendor, request, &self.limits, self.info.as_ref())?;
        let (model, used) = self.connect().await?;
        let mut asked = Instant::now();
        let mut stream = model.stream(request.clone()).map_err(failed)?;
        let mut next = stream.next().await;
        // Nothing was shown yet, so with a new key it can start over.
        if let Some(Err(error)) = &next
            && error.report().http_status == Some(401)
            && self.auth.renew(&used).await?
        {
            let model = self.connect().await?.0;
            asked = Instant::now();
            stream = model.stream(request).map_err(failed)?;
            next = stream.next().await;
        }
        let mut started = false;
        let (mut first, mut last) = (None, asked);
        let mut reasoned = 0;
        let mut argument_bytes = 0;
        while let Some(item) = next {
            let item = item.map_err(|error| {
                let error = failed(error);
                ModelError { quick: error.quick && !started, ..error }
            })?;
            started = true;
            let delta = match item {
                Item::Event(StreamEvent::Text { text, .. }) => Some(Delta::Text(text)),
                Item::Event(StreamEvent::Reasoning { text, .. }) => {
                    reasoned += text.chars().count() as u64;
                    Some(Delta::Reasoning(text))
                }
                Item::Event(StreamEvent::Start { name: Some(name), .. }) => Some(Delta::ToolInput(name.to_string())),
                Item::Event(StreamEvent::Arguments { json, .. }) => {
                    argument_bytes += json.len();
                    if argument_bytes > TOOL_ARGUMENT_LIMIT {
                        return Err(ModelError::fatal("Stopped: model sent more than 256 KiB of tool arguments in one reply."));
                    }
                    Some(Delta::Arguments(json))
                }
                _ => None,
            };
            if let Some(delta) = delta {
                let has_text = match &delta {
                    Delta::Text(text) | Delta::Reasoning(text) | Delta::Arguments(text) => !text.is_empty(),
                    Delta::ToolInput(_) => false,
                };
                if has_text {
                    last = Instant::now();
                    first.get_or_insert(last);
                }
                on_delta(delta);
            }
            next = stream.next().await;
        }
        let response = stream.finish().await.map_err(failed)?;
        let whole = asked.elapsed();
        if let Some(error) = &response.error {
            return Err(ModelError::fatal(error.clone()));
        }
        let usage = self.priced(response.usage);
        let streamed = first.map_or(Duration::ZERO, |first| last - first);
        // Hidden tokens count in usage, but we can't time them from the stream.
        let hidden = usage.reasoning_tokens.unwrap_or_default().saturating_sub(reasoned / 4);
        let secret = hidden > usage.output_tokens.unwrap_or_default() / 4;
        // A short burst after a long wait may have been buffered. Don't let a
        // late usage or completion packet make that burst look like streaming.
        let time = if secret || streamed < ReplyTime::MIN_SAMPLE || streamed * 10 < last - asked {
            ReplyTime::EndToEnd(whole)
        } else {
            ReplyTime::Streamed(streamed)
        };
        let message = response.message().ok_or_else(|| ModelError {
            retry: Retry::Soon,
            usage: Some(Box::new(usage)),
            ..ModelError::fatal(format!("{} sent an empty reply", self.model))
        })?;
        Ok(Turn {
            truncated: response.finish_reason() == Some(FinishReason::Length),
            usage,
            time,
            message,
        })
    }
}

#[cfg(test)]
mod tests {
    use rig_core::providers::auth::MemoryTokenStore;

    use super::*;

    #[tokio::test]
    async fn missing_chatgpt_sign_in_points_to_odla_login() {
        let auth = Auth::ChatGpt(Authenticator::new(AuthSource::OAuth, MemoryTokenStore::default(), DeviceCodeHandler::default(), false));
        let error = auth.resolve(&rig_reqwest::shared()).await.unwrap_err();
        assert_eq!(error.message, "ChatGPT sign-in required. Use /login, or run `odla login` in a shell, then retry.");
        assert!(matches!(error.retry, Retry::Never));
    }

    #[test]
    fn a_provider_error_body_is_shown_in_its_words_without_the_json() {
        let report = |status, body: &str| ErrorReport {
            kind: ErrorKind::Http,
            retryable: true,
            message: format!("status {status}: {body}"),
            code: None,
            http_status: Some(status),
            refusal: false,
            source_chain: Vec::new(),
            request_id: None,
            provider_response: Some(rig_core::ProviderResponseError::without_status(body.to_owned())),
        };
        let busy = to_error(report(429, r#"{"error":{"message":"Slow down,\n please.","type":"rate_limit_error"}}"#), false);
        assert_eq!(busy.message, "429 Too Many Requests: Slow down, please.");
        assert!(matches!(busy.retry, Retry::Busy));
        // A title that only repeats the status is not said twice.
        let listed = to_error(report(429, r#"{"errors":[{"status":"429","title":"Too Many Requests"}]}"#), false);
        assert_eq!(listed.message, "429 Too Many Requests");
        // No words in the body: rig's message stands.
        let bare = to_error(report(503, "\"\\u00e9chec\""), false);
        assert_eq!(bare.message, "status 503: \"\\u00e9chec\"");
    }

    #[test]
    fn a_temporary_chatgpt_auth_failure_does_not_ask_for_login() {
        let transport = http_client::Error::transient(std::io::Error::other("connection reset"));
        let error = chatgpt_sign_in_error(AuthError::Http(transport));
        assert!(error.message.starts_with("Could not check your ChatGPT sign-in:"));
        assert!(error.message.contains("connection reset"));
        assert!(!error.message.contains("login"));
        assert!(matches!(error.retry, Retry::Soon));
    }
}
