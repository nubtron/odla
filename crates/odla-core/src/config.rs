//! Settings for models and providers: `models.lua`, compiled in, with the
//! user's `~/.odla/init.lua` over it.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use rig_core::catalog::Pricing;
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer};
use serde_ignored::Path as FieldPath;
use serde_json::{Map, Value};

use crate::decision::Endpoint;
use crate::init;
use crate::model::{Effort, ServiceTier, Verbosity};
use crate::provider::Protocol;
use crate::secrets::ApiKeyCache;
use crate::tools::{self, ToolMode};

const BUILT_IN: &str = include_str!("../models.lua");

/// The roles that always have a model. `main` is `default_model`, `worker` does
/// a part of the work, and `flash` small things fast. `scout` looks things up
/// for others, and is `flash` if not set.
const ROLES: [&str; 4] = ["main", "worker", "flash", SCOUT];
pub const SCOUT: &str = "scout";
/// The type of an odla that has no other: the user's own, and the agents like it.
pub const MAIN: &str = "main";
/// What a type of agent cannot be called: this has a meaning in odla or in Lua.
const TAKEN: [&str; 13] =
    [MAIN, "agent", "command", "coroutine", "debug", "io", "json", "math", "os", "package", "string", "table", "utf8"];
/// Also a role, but its model does not chat.
const DECISION: &str = "decision";
/// In minutes.
const SLEEP_AFTER: f64 = 30.0;
/// In minutes.
const MCP_IDLE_AFTER: f64 = 10.0;

/// `None` for 0, which is never.
pub(crate) fn minutes(minutes: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(minutes * 60.0).ok().filter(|time| !time.is_zero())
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Logo {
    #[default]
    Big,
    Small,
}

/// The model, provider and agent settings from one file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct File {
    default_model: Option<String>,
    default_effort: Option<Effort>,
    selectable_models: Option<Vec<String>>,
    compaction_model: Option<String>,
    decision_model: Option<String>,
    compact_at_checkpoints: Option<bool>,
    /// In minutes; 0 is never.
    summarize_after: Option<f64>,
    summarize_after_unknown_cache_only: Option<bool>,
    /// In minutes; 0 is never.
    sleep_after: Option<f64>,
    /// In minutes; 0 is never.
    mcp_idle_after: Option<f64>,
    /// Whether the results of tools are shown at the start, as Ctrl+O toggles.
    show_results: Option<bool>,
    logo: Option<Logo>,
    /// Models by what they are for. These names go wherever a model is named.
    roles: BTreeMap<String, Role>,
    /// See [`Config::agents`].
    agents: BTreeMap<String, AgentType>,
    providers: BTreeMap<String, Provider>,
    /// For all models.
    defaults: Limits,
}

#[derive(Default)]
struct CheckedFile {
    file: File,
    unknown: Vec<String>,
}

impl<'de> Deserialize<'de> for CheckedFile {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let mut unknown = Vec::new();
        let file = serde_ignored::deserialize(from, |path| {
            // These sections are read by crate::settings instead.
            if !matches!(&path, FieldPath::Map { parent: FieldPath::Root, key }
                if matches!(key.as_str(), "extensions" | "keys" | "secrets" | "reload" | "terminal_workspace" | "replayed_messages"))
            {
                unknown.push(field_name(&path));
            }
        })?;
        unknown.sort_unstable();
        Ok(Self { file, unknown })
    }
}

fn field_name(path: &FieldPath<'_>) -> String {
    fn parts(path: &FieldPath<'_>, names: &mut Vec<String>) {
        match path {
            FieldPath::Root => (),
            FieldPath::Map { parent, key } => { parts(parent, names); names.push(key.escape_debug().to_string()); }
            FieldPath::Seq { parent, index } => { parts(parent, names); names.push(index.to_string()); }
            FieldPath::Some { parent } | FieldPath::NewtypeStruct { parent } | FieldPath::NewtypeVariant { parent } => parts(parent, names),
        }
    }
    let mut names = Vec::new();
    parts(path, &mut names);
    names.join(".")
}

/// The model for a role: `"provider/model"`, or a table to set its effort, too.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(remote = "Self")]
struct Role {
    model: String,
    /// Instead of the model's `default_effort`.
    effort: Option<Effort>,
}

/// A type of agent, which an odla starts for a part of its work.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct AgentType {
    /// What to use it for, for the model that can start it.
    pub about: Option<String>,
    /// `provider/model` or a role; that of the odla that starts it if not set.
    pub model: Option<String>,
    /// What `model` resolves to, as `provider/model`, where it can be told here. For showing what a started agent runs on.
    #[serde(skip)]
    pub model_name: Option<String>,
    /// What it is told to be, instead of a coding agent.
    pub prompt: Option<String>,
    /// `false`: it is not told of skills.
    pub skills: Option<bool>,
    /// Those that it does not get; see [`tools::without`].
    pub exclude_tools: Option<Vec<String>>,
    /// Whether the user's file has it, too.
    #[serde(skip)]
    pub by_user: bool,
}

// Read the table directly so serde_ignored can see its unknown fields.
impl<'de> Deserialize<'de> for Role {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct StringOrTable;
        impl<'de> Visitor<'de> for StringOrTable {
            type Value = Role;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a model name or a table with a model")
            }

            fn visit_str<E: serde::de::Error>(self, model: &str) -> Result<Role, E> {
                Ok(Role { model: model.to_owned(), effort: None })
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Role, M::Error> {
                Role::deserialize(MapAccessDeserializer::new(map))
            }
        }
        from.deserialize_any(StringOrTable)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Provider {
    /// rig's name for the API this speaks; the provider's own name if not set.
    vendor: Option<String>,
    base_url: Option<String>,
    /// The variable with the key; `<PROVIDER>_API_KEY` if not set.
    api_key_env: Option<String>,
    /// A shell command that prints the key, for when the variable is not set.
    api_key_command: Option<String>,
    cache_in_keychain: Option<bool>,
    /// Send the key as `Authorization: Bearer`, also where the vendor has a header
    /// of its own for it.
    bearer: Option<bool>,
    format: Option<Protocol>,
    /// The header that gets the session's id, for a gateway that keeps a
    /// conversation in one place by it.
    session_header: Option<String>,
    /// More headers for each request, for a gateway that wants them.
    headers: BTreeMap<String, String>,
    /// Where decision models are asked.
    decisions: Option<Endpoint>,
    /// Roles, unless set at the top, when the main model is from here.
    roles: BTreeMap<String, Role>,
    /// For all its models, over the `defaults` at the top.
    defaults: Limits,
    /// By name, without the provider.
    models: BTreeMap<String, Limits>,
}

impl Provider {
    fn apply(&mut self, over: &Provider) {
        let over = over.clone();
        self.vendor = over.vendor.or(self.vendor.take());
        self.base_url = over.base_url.or(self.base_url.take());
        self.api_key_env = over.api_key_env.or(self.api_key_env.take());
        self.api_key_command = over.api_key_command.or(self.api_key_command.take());
        self.cache_in_keychain = over.cache_in_keychain.or(self.cache_in_keychain);
        self.bearer = over.bearer.or(self.bearer);
        self.format = over.format.or(self.format);
        self.session_header = over.session_header.or(self.session_header.take());
        self.headers.extend(over.headers);
        self.decisions = over.decisions.or(self.decisions.take());
        self.roles.extend(over.roles);
        self.defaults.apply(&over.defaults);
        for (name, limits) in &over.models {
            self.models.entry(name.clone()).or_default().apply(limits);
        }
    }
}

/// In dollars per million tokens. All four are needed: without a price for the cache,
/// the cost would be too low, and nothing would say so.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
pub struct Price {
    /// Not from the cache.
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl From<Price> for Pricing {
    fn from(price: Price) -> Self {
        Self::new(price.input, price.output).with_cache_read(price.cache_read).with_cache_write(price.cache_write)
    }
}

/// Which endpoint a model uses within the OpenAI API family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiRoute {
    Chat,
    Responses,
}

/// What can be set for a model.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// What the interface calls the model; see [`ModelConfig::short_name`].
    pub short_name: Option<String>,
    /// The most tokens a request may hold.
    pub context_window: Option<u32>,
    /// The most tokens a reply may have. Claude's API has to be told.
    pub max_output_tokens: Option<u32>,
    /// Total time for one model request, including streaming.
    pub request_timeout_seconds: Option<NonZeroU32>,
    /// Sum up older messages beyond this many tokens, if not sooner.
    pub compact_at: Option<u64>,
    /// How long the provider remembers a conversation; 0 when that is not known.
    pub cache_minutes: Option<f64>,
    /// `lua`, the default: one tool that runs scripts. `separate`: one for each task.
    pub tools: Option<ToolMode>,
    /// Thinking effort to use instead of the global default for this model.
    pub default_effort: Option<Effort>,
    /// The efforts to choose from, where the catalog is wrong or does not say.
    pub efforts: Option<Vec<Effort>>,
    /// `false`: do not send an effort.
    pub reasoning: Option<bool>,
    /// How long its answers are; up to the model when not set. Not all have this.
    pub verbosity: Option<Verbosity>,
    /// The service tier to ask for, where the provider has tiers; see [`ServiceTier`].
    pub service_tier: Option<ServiceTier>,
    /// Whether it sees images, where the catalog is wrong or does not say.
    pub images: Option<bool>,
    /// For when the provider does not say what a call cost, instead of the catalog's.
    pub price: Option<Price>,
    /// Override the OpenAI endpoint rig would otherwise choose.
    pub openai_route: Option<OpenAiRoute>,
    /// Fields to add to each request.
    pub request: Option<Map<String, Value>>,
}

impl Limits {
    fn apply(&mut self, over: &Limits) {
        if over.short_name.is_some() {
            self.short_name.clone_from(&over.short_name);
        }
        self.context_window = over.context_window.or(self.context_window);
        self.max_output_tokens = over.max_output_tokens.or(self.max_output_tokens);
        self.request_timeout_seconds = over.request_timeout_seconds.or(self.request_timeout_seconds);
        self.compact_at = over.compact_at.or(self.compact_at);
        self.cache_minutes = over.cache_minutes.or(self.cache_minutes);
        self.tools = over.tools.or(self.tools);
        self.default_effort = over.default_effort.or(self.default_effort);
        if over.efforts.is_some() {
            self.efforts.clone_from(&over.efforts);
        }
        self.reasoning = over.reasoning.or(self.reasoning);
        self.verbosity = over.verbosity.or(self.verbosity);
        self.service_tier = over.service_tier.or(self.service_tier);
        self.images = over.images.or(self.images);
        self.price = over.price.or(self.price);
        self.openai_route = over.openai_route.or(self.openai_route);
        if over.request.is_some() {
            self.request.clone_from(&over.request);
        }
    }
}

/// A model with everything the files say about it and its provider.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelConfig {
    /// `provider/model`, as the user writes it.
    pub name: String,
    pub provider: String,
    pub vendor: String,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key_env: String,
    pub api_key_command: Option<String>,
    cache_in_keychain: bool,
    pub bearer: bool,
    pub format: Option<Protocol>,
    pub session_header: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub decisions: Option<Endpoint>,
    pub limits: Limits,
}

impl ModelConfig {
    /// The name to show where there is little room.
    pub fn short_name(&self) -> &str {
        self.limits.short_name.as_deref().unwrap_or_else(|| self.model.rsplit('/').next().unwrap_or(&self.model))
    }

    /// The provider's key. May wait for the command or the keychain.
    pub fn api_key(&self, refused: Option<&str>) -> anyhow::Result<String> {
        let name = &self.api_key_env;
        if let Some(key) = std::env::var(name).ok().filter(|key| !key.is_empty()) {
            return Ok(key);
        }
        let command = self.api_key_command.as_ref().with_context(|| format!("set {name} to use {}", self.provider))?;
        if !self.cache_in_keychain {
            return self.key_from_command(command);
        }
        ApiKeyCache::new(&self.provider, command).get(refused, || self.key_from_command(command))
            .with_context(|| format!("the API key of {} (cache_in_keychain)", self.provider))
    }

    fn key_from_command(&self, command: &str) -> anyhow::Result<String> {
        let output = Command::new(crate::sys::sh()).arg("-c").arg(command).stdin(Stdio::null()).output()
            .with_context(|| format!("running the api_key_command of {}", self.provider))?;
        let key = String::from_utf8(output.stdout).unwrap_or_default().trim().to_owned();
        // Its output is left out: it may have a key in it.
        ensure!(
            output.status.success() && !key.is_empty() && !key.contains(char::is_whitespace),
            "the api_key_command of {} printed no key ({}) {}",
            self.provider,
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(key)
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// The compiled-in file, then the user's.
    files: Vec<File>,
}

impl Config {
    pub fn load() -> anyhow::Result<Self> {
        Self::load_with_warnings().map(|(config, _)| config)
    }

    /// Read the user's settings and report fields this version does not know.
    pub fn load_with_warnings() -> anyhow::Result<(Self, Vec<String>)> {
        Self::load_from(&init::path())
    }

    /// Without the user's file.
    pub fn built_in() -> Self {
        let CheckedFile { file, unknown } = init::read(BUILT_IN).expect("the compiled-in models.lua is valid");
        assert!(unknown.is_empty(), "unknown fields in the compiled-in models.lua: {}", unknown.join(", "));
        Self { files: vec![file] }
    }

    fn load_from(path: &Path) -> anyhow::Result<(Self, Vec<String>)> {
        let mut files = Self::built_in().files;
        let CheckedFile { file, unknown } = init::load(path)?;
        files.push(file);
        let config = Self { files };
        config.agents().with_context(|| format!("in {}", path.display()))?;
        let warnings = unknown.into_iter().map(|field| format!("{}: ignoring unknown field `{field}`", path.display())).collect();
        Ok((config, warnings))
    }

    pub fn default_model(&self) -> &str {
        self.files.iter().rev().find_map(|file| file.default_model.as_deref()).expect("set in the compiled-in file")
    }

    /// An explicit user list replaces the built-in choices, in the order written.
    pub fn selectable_models(&self) -> &[String] {
        self.files.iter().rev().find_map(|file| file.selectable_models.as_deref()).unwrap_or_default()
    }

    pub fn default_effort(&self, model: &ModelConfig) -> Effort {
        model.limits.default_effort.or_else(|| self.files.iter().rev().find_map(|file| file.default_effort)).unwrap_or_default()
    }

    /// A separate model for summaries, unless the active model is already that model.
    pub fn compaction_model(&self, active: &ModelConfig) -> anyhow::Result<Option<ModelConfig>> {
        let name = self.files.iter().rev().find_map(|file| file.compaction_model.as_deref());
        let model = name.map(|name| self.model(name).context("invalid compaction_model")).transpose()?;
        Ok(model.filter(|model| model.name != active.name))
    }

    /// The model for quick judgments, if one is set.
    pub fn decision_model(&self) -> anyhow::Result<Option<ModelConfig>> {
        let set = |file: &File| file.roles.get(DECISION).map(|role| &role.model).or(file.decision_model.as_ref()).cloned();
        self.files.iter().rev().find_map(set).map(|name| self.model(&name)).transpose()
    }

    /// The types of agents by name, with the user's fields over the built-in ones.
    pub fn agents(&self) -> anyhow::Result<BTreeMap<String, AgentType>> {
        let mut types = BTreeMap::<String, AgentType>::new();
        for (at, file) in self.files.iter().enumerate() {
            for (name, over) in &file.agents {
                let set = types.entry(name.clone()).or_default();
                let over = over.clone();
                *set = AgentType {
                    about: over.about.or(set.about.take()),
                    model: over.model.or(set.model.take()),
                    prompt: over.prompt.or(set.prompt.take()),
                    skills: over.skills.or(set.skills),
                    exclude_tools: over.exclude_tools.or(set.exclude_tools.take()),
                    model_name: None,
                    by_user: at > 0,
                };
            }
        }
        for (name, set) in &types {
            let mut letters = name.chars();
            ensure!(
                letters.next().is_some_and(|c| c.is_ascii_lowercase()) && letters.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "agents: `{name}` has to be a name of a-z, 0-9 and `_`, as it is a function in scripts"
            );
            ensure!(!TAKEN.contains(&name.as_str()) && !tools::NAMES.contains(&name.as_str()), "agents.{name}: it needs another name");
            ensure!(set.about.is_some(), "agents.{name}: it needs an `about`, which tells the model what to use it for");
            // A mistake in a role is no reason not to start when only a built-in type has it.
            if let Some(model) = set.model.as_ref().filter(|_| set.by_user) {
                self.model(model).with_context(|| format!("agents.{name}"))?;
            }
        }
        for set in types.values_mut() {
            set.model_name = set.model.as_ref().and_then(|model| self.model(model).ok()).map(|resolved| resolved.name);
        }
        Ok(types)
    }

    /// Whether the decision model says where to sum up the conversation.
    pub fn compact_at_checkpoints(&self) -> bool {
        self.files.iter().rev().find_map(|file| file.compact_at_checkpoints).unwrap_or(true)
    }

    /// How long after the last reply of `model` to write a summary for later, if ever.
    /// This does not depend on when its provider forgets the conversation.
    pub fn summarize_after(&self, model: &ModelConfig) -> Option<Duration> {
        let unknown_only = self.files.iter().rev().find_map(|file| file.summarize_after_unknown_cache_only).unwrap_or(false);
        if unknown_only && model.limits.cache_minutes.is_some_and(|minutes| minutes > 0.0) {
            return None;
        }
        minutes(self.files.iter().rev().find_map(|file| file.summarize_after)?)
    }

    /// How long an odla is idle before a smaller program waits in its place, if ever.
    pub fn sleep_after(&self) -> Option<Duration> {
        minutes(self.files.iter().rev().find_map(|file| file.sleep_after).unwrap_or(SLEEP_AFTER))
    }

    /// How long an MCP server of the session may be idle before it is stopped, if ever.
    pub fn mcp_idle_after(&self) -> Option<Duration> {
        minutes(self.files.iter().rev().find_map(|file| file.mcp_idle_after).unwrap_or(MCP_IDLE_AFTER))
    }

    pub fn logo(&self) -> Logo {
        self.files.iter().rev().find_map(|file| file.logo).unwrap_or_default()
    }

    /// Whether the results of tools are shown at the start.
    pub fn show_results(&self) -> bool {
        self.files.iter().rev().find_map(|file| file.show_results).unwrap_or(false)
    }

    /// The model that has `role`: the user's choice, else the one that goes with
    /// the main model, else the main model.
    fn role(&self, role: &str) -> anyhow::Result<Role> {
        ensure!(role != DECISION, "a decision model answers questions and cannot chat");
        let main = self.default_model();
        let set = self.files.iter().rev().find_map(|file| file.roles.get(role)).cloned();
        let set = set.or_else(|| self.provider(main.split_once('/')?.0).roles.remove(role));
        let set = match set {
            Some(set) => set,
            None if role == SCOUT => return self.role("flash"),
            None if ROLES.contains(&role) => Role { model: main.to_owned(), effort: None },
            None => bail!("expected `provider/model` or a role, such as {}, got `{role}`", ROLES.join(", ")),
        };
        ensure!(set.model.contains('/'), "the model for {role} has to be `provider/model`, not `{}`", set.model);
        Ok(set)
    }

    fn provider(&self, name: &str) -> Provider {
        let mut set = Provider::default();
        for entry in self.files.iter().filter_map(|file| file.providers.get(name)) {
            set.apply(entry);
        }
        set
    }

    /// `name` is `provider/model`, or a role, whose effort is then the model's default.
    pub fn model(&self, name: &str) -> anyhow::Result<ModelConfig> {
        let named = if name.contains('/') { Role { model: name.to_owned(), effort: None } } else { self.role(name)? };
        let name = &named.model;
        let (provider, model) = name.split_once('/').context("a model has a provider")?;
        let set = self.provider(provider);
        let mut limits = Limits::default();
        // What is about fewer models wins, whichever file it is from.
        let general = self.files.iter().map(|file| &file.defaults);
        for entry in general.chain([&set.defaults]).chain(set.models.get(model)) {
            limits.apply(entry);
        }
        limits.default_effort = named.effort.or(limits.default_effort);
        let own = if provider == "codex" { "chatgpt" } else { provider };
        Ok(ModelConfig {
            name: name.into(),
            provider: provider.into(),
            vendor: set.vendor.unwrap_or_else(|| own.into()),
            model: model.into(),
            base_url: set.base_url,
            api_key_env: set.api_key_env.unwrap_or_else(|| variable(provider, "API_KEY")),
            api_key_command: set.api_key_command,
            cache_in_keychain: set.cache_in_keychain.unwrap_or_default(),
            bearer: set.bearer.unwrap_or_default(),
            format: set.format,
            session_header: set.session_header,
            headers: set.headers,
            decisions: set.decisions,
            limits,
        })
    }
}

/// `OPEN_ROUTER_API_KEY` for `open-router` and `API_KEY`.
pub(crate) fn variable(provider: &str, suffix: &str) -> String {
    format!("{}_{suffix}", provider.to_uppercase().replace('-', "_"))
}

/// Whether `pattern`, where `*` is any text, covers all of `name`.
pub(crate) fn matches(pattern: &str, name: &str) -> bool {
    let Some((start, rest)) = pattern.split_once('*') else { return pattern == name };
    let Some(name) = name.strip_prefix(start) else { return false };
    name.char_indices().map(|(at, _)| at).chain([name.len()]).any(|at| matches(rest, &name[at..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn config(text: &str) -> anyhow::Result<Config> {
        configured(text).map(|(config, _)| config)
    }

    fn configured(text: &str) -> anyhow::Result<(Config, Vec<String>)> {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("init.lua");
        fs::write(&path, text).unwrap();
        Config::load_from(&path)
    }

    #[test]
    fn stars_stand_for_any_text() {
        for (pattern, name, expected) in [
            ("a/b", "a/b", true),
            ("a/b", "a/bc", false),
            ("a/*", "a/b/c", true),
            ("a/gpt-6.*-astra", "a/gpt-6.2-astra", true),
            ("a/gpt-6.*-astra", "a/gpt-6.2-sol", false),
            ("*é*", "aéb", true),
            ("*", "", true),
        ] {
            assert_eq!(matches(pattern, name), expected, "{pattern} {name}");
        }
    }

    #[test]
    fn the_users_file_wins_field_by_field() {
        let config = config(
            "default_model = 'my-box/new'\n\
             defaults.compact_at = 100000\n\
             providers.codex = {models = {['gpt-6.2-sol'] = {compact_at = 300000, verbosity = 'low'}}}\n\
             providers['my-box'] = {\n\
               vendor = 'openrouter', base_url = 'http://box/v1', format = 'openai', session_header = 'x-session-id', bearer = true,\n\
               headers = {['X-Team'] = 'platform', ['X-Unset'] = os.getenv('ODLA_TEST_NOT_SET')},\n\
               defaults = {tools = 'lua', context_window = 1000000, request = {provider = {only = {'modal'}}}},\n\
               models = {small = {context_window = 5}},\n\
             }\n",
        )
        .unwrap();
        assert_eq!(config.default_model(), "my-box/new");
        let codex = config.model("codex/gpt-6.2-sol").unwrap();
        assert_eq!((codex.limits.context_window, codex.limits.compact_at), (Some(500_000), Some(300_000)));
        assert_eq!(codex.limits.verbosity, Some(Verbosity::Low));
        assert_eq!((codex.vendor.as_str(), codex.model.as_str()), ("chatgpt", "gpt-6.2-sol"));
        let new = config.model("my-box/new").unwrap();
        assert_eq!((new.vendor.as_str(), new.api_key_env.as_str()), ("openrouter", "MY_BOX_API_KEY"));
        assert_eq!((new.base_url.as_deref(), new.format), (Some("http://box/v1"), Some(Protocol::OpenAi)));
        assert_eq!((new.bearer, codex.bearer), (true, false));
        assert_eq!((new.session_header.as_deref(), codex.session_header), (Some("x-session-id"), None));
        assert_eq!((new.headers, codex.headers), (BTreeMap::from([("X-Team".into(), "platform".into())]), BTreeMap::new()));
        assert_eq!((new.limits.context_window, new.limits.compact_at), (Some(1_000_000), Some(100_000)));
        assert_eq!((new.limits.tools, codex.limits.tools), (Some(ToolMode::Lua), None));
        assert_eq!(new.limits.request.unwrap()["provider"]["only"][0], "modal");
        assert_eq!(config.model("my-box/small").unwrap().limits.context_window, Some(5));
        assert!(config.model("no-slash").is_err());
    }

    #[test]
    fn compaction_can_use_another_model() {
        let name = "openrouter/org/summary";
        let built_in = Config::built_in();
        let active = built_in.model(built_in.default_model()).unwrap();
        assert!(built_in.compaction_model(&active).unwrap().is_none());

        let custom = config(
            "compaction_model = 'openrouter/org/summary'\n\
             providers.openrouter = {models = {['org/summary'] = {default_effort = 'low'}}}",
        ).unwrap();
        let summary = custom.compaction_model(&active).unwrap().unwrap();
        assert_eq!(summary.name, name);
        assert_eq!(custom.default_effort(&summary), Effort::Low);
        assert!(custom.compaction_model(&summary).unwrap().is_none());
        let error = config("compaction_model = 'no-provider'").unwrap().compaction_model(&active).unwrap_err();
        assert!(format!("{error:#}").contains("invalid compaction_model: expected `provider/model`"));
    }

    #[test]
    fn how_long_a_provider_remembers_can_be_set() {
        let minutes = |config: &Config, name: &str| config.model(name).unwrap().limits.cache_minutes;
        let built_in = Config::built_in();
        assert_eq!((minutes(&built_in, "codex/gpt-6.2-sol"), minutes(&built_in, "a/b")), (Some(30.0), None));
        assert!(built_in.compact_at_checkpoints());
        let own = config(
            "compact_at_checkpoints = false\n\
             providers.codex = {defaults = {cache_minutes = 0}}\n\
             providers.a = {models = {b = {cache_minutes = 7.5}}}",
        )
        .unwrap();
        assert_eq!((minutes(&own, "codex/gpt-6.2-sol"), minutes(&own, "a/b")), (Some(0.0), Some(7.5)));
        assert!(!own.compact_at_checkpoints());
    }

    #[test]
    fn a_timer_for_summaries_can_leave_out_models_with_a_known_cache() {
        let after = |text: &str, name: &str| {
            let config = config(text).unwrap();
            config.summarize_after(&config.model(name).unwrap())
        };
        let (known, unknown, ten) = ("codex/gpt-6.2-sol", "a/b", Some(Duration::from_secs(600)));
        assert_eq!((after("", known), after("", unknown)), (None, None));
        assert_eq!((after("summarize_after = 0", unknown), after("summarize_after_unknown_cache_only = true", unknown)), (None, None));
        assert_eq!((after("summarize_after = 10", known), after("summarize_after = 10", unknown)), (ten, ten));
        let only = "summarize_after = 10\nsummarize_after_unknown_cache_only = true\n";
        assert_eq!((after(only, known), after(only, unknown)), (None, ten));
        // 0 turns the other timer off, so this one is all there is.
        assert_eq!(after(&format!("{only}providers.codex = {{defaults = {{cache_minutes = 0}}}}"), known), ten);
        assert_eq!(after(&format!("{only}providers.a = {{defaults = {{cache_minutes = 5}}}}"), unknown), None);
    }

    #[test]
    fn logo_sizes() {
        assert_eq!(config("").unwrap().logo(), Logo::Big);
        assert_eq!(config("logo = 'small'").unwrap().logo(), Logo::Small);
        assert_eq!(config("logo = 'big'").unwrap().logo(), Logo::Big);
        assert!(config("logo = 'huge'").is_err());
    }

    #[test]
    fn results_start_hidden_unless_asked() {
        assert!(!config("").unwrap().show_results());
        assert!(config("show_results = true").unwrap().show_results());
        assert!(!config("show_results = false").unwrap().show_results());
    }

    #[test]
    fn odla_sleeps_unless_told_not_to() {
        let after = |text: &str| config(text).unwrap().sleep_after();
        assert_eq!(after(""), Some(Duration::from_secs(1800)));
        assert_eq!((after("sleep_after = 0"), after("sleep_after = -1")), (None, None));
        assert_eq!(after("sleep_after = 1.5"), Some(Duration::from_secs(90)));
    }

    #[test]
    fn an_mcp_server_is_stopped_after_it_was_idle() {
        let after = |text: &str| config(text).unwrap().mcp_idle_after();
        assert_eq!(after(""), Some(Duration::from_secs(600)));
        assert_eq!((after("mcp_idle_after = 0"), after("mcp_idle_after = -1")), (None, None));
        assert_eq!(after("mcp_idle_after = 1.5"), Some(Duration::from_secs(90)));
    }

    #[test]
    fn a_price_has_all_its_parts() {
        let of = |price: &str| config(&format!("providers.a = {{models = {{b = {{price = {{{price}}}}}}}}}"));
        let price = of("input = 1.25, output = 10, cache_read = 0.125, cache_write = 0").unwrap().model("a/b").unwrap().limits.price;
        assert_eq!(price, Some(Price { input: 1.25, output: 10.0, cache_read: 0.125, cache_write: 0.0 }));
        let error = of("input = 1.25, output = 10").unwrap_err();
        assert!(format!("{error:#}").contains("missing field `cache_read`"), "{error:#}");
    }

    #[test]
    fn efforts_are_words() {
        let config = config("providers.a = {models = {b = {default_effort = 'xhigh', efforts = {'off', 'xhigh'}}}}").unwrap();
        let limits = config.model("a/b").unwrap().limits;
        assert_eq!((limits.default_effort, limits.efforts), (Some(Effort::XHigh), Some(vec![Effort::Off, Effort::XHigh])));
        for effort in Effort::ALL {
            assert_eq!(serde_json::to_value(effort).unwrap(), effort.name());
        }
    }

    #[test]
    fn a_service_tier_is_a_word() {
        let cfg = config("providers.a = {defaults = {service_tier = 'flex'}, models = {b = {service_tier = 'priority'}}}")
            .unwrap();
        assert_eq!(cfg.model("a/b").unwrap().limits.service_tier, Some(ServiceTier::Priority));
        let cfg = config("providers.a = {models = {b = {service_tier = 'flex'}}}").unwrap();
        assert_eq!(cfg.model("a/b").unwrap().limits.service_tier, Some(ServiceTier::Flex));
        assert!(config("providers.a = {models = {b = {service_tier = 'fastest'}}").is_err());
    }

    #[test]
    fn a_decision_model_needs_only_its_name_and_a_key() {
        assert!(Config::built_in().decision_model().unwrap().is_none());
        let config = config(
            "decision_model = 'openrouter/typesafe/jev-1.16'\n\
             providers.openrouter = {api_key_env = 'ODLA_TEST_UNSET', api_key_command = 'echo a-key'}",
        )
        .unwrap();
        let mut model = config.decision_model().unwrap().unwrap();
        assert_eq!(model.model, "typesafe/jev-1.16");
        assert!(model.decisions.as_ref().unwrap().url.starts_with("https://openrouter.ai/"));
        assert_eq!(model.api_key(None).unwrap(), "a-key");
        for (command, said) in [("echo secret words", "printed no key"), ("echo secret; echo why >&2; false", "why")] {
            model.api_key_command = Some(command.into());
            let error = format!("{:#}", model.api_key(None).unwrap_err());
            assert!(error.contains(said) && !error.contains("secret"), "{error}");
        }
        model.api_key_command = None;
        assert!(model.api_key(None).unwrap_err().to_string().contains("ODLA_TEST_UNSET"));
    }

    #[test]
    fn command_key_caching_is_opt_in_for_each_provider() {
        let config = config("providers.a = {cache_in_keychain = true}").unwrap();
        assert!(config.model("a/one").unwrap().cache_in_keychain);
        assert!(config.model("a/two").unwrap().cache_in_keychain);
        assert!(!config.model("b/one").unwrap().cache_in_keychain);
    }

    #[test]
    fn the_selectable_models_list_can_be_replaced_or_emptied() {
        let built_in = Config::built_in();
        assert_eq!(built_in.selectable_models().first().unwrap(), built_in.default_model());
        assert_eq!(config("-- no list yet").unwrap().selectable_models(), built_in.selectable_models());
        let custom = config("selectable_models = {'gateway/org/model', 'codex/gpt-6.2-sol'}").unwrap();
        assert_eq!(custom.selectable_models(), ["gateway/org/model", "codex/gpt-6.2-sol"]);
        assert!(config("selectable_models = {}").unwrap().selectable_models().is_empty());
    }

    #[test]
    fn a_role_is_the_users_or_goes_with_the_main_model() {
        let name = |config: &Config, role: &str| config.model(role).map(|model| model.name).map_err(|error| error.to_string());
        let config_of = |text: &str| config(text).unwrap();
        let built_in = Config::built_in();
        assert_eq!(name(&built_in, "main").unwrap(), "codex/gpt-6.2-sol");
        assert_eq!(name(&built_in, "worker").unwrap(), "codex/gpt-6.2-sol");
        assert_eq!(name(&built_in, "flash").unwrap(), "codex/gpt-6-luna");
        assert_eq!(name(&built_in, "scout").unwrap(), "codex/gpt-6-luna");
        assert_eq!(name(&config_of("roles.flash = 'a/b'"), "scout").unwrap(), "a/b");
        assert_eq!(name(&config_of("roles = {flash = 'a/b', scout = 'a/c'}"), "scout").unwrap(), "a/c");
        // Those of Codex are not for who uses another provider.
        let other = config_of("default_model = 'box/big' roles.review = 'box/r'");
        assert_eq!(name(&other, "flash").unwrap(), "box/big");
        assert_eq!(name(&other, "review").unwrap(), "box/r");
        let own = config_of(
            "default_model = 'box/big'\n\
             providers.box = {roles = {flash = 'box/small', worker = 'box/mid'}}\n\
             roles.worker = 'a/b'",
        );
        assert_eq!((name(&own, "flash").unwrap(), name(&own, "worker").unwrap()), ("box/small".into(), "a/b".into()));
        assert!(name(&built_in, "nope").unwrap_err().contains("main, worker, flash"));
        assert!(name(&config_of("roles.flash = 'small'"), "flash").unwrap_err().contains("not `small`"));
        assert!(name(&config_of("default_model = 'flash'"), "main").is_err());
        let compact = config_of("compaction_model = 'flash'");
        let summary = |active: &str| compact.compaction_model(&compact.model(active).unwrap()).unwrap().map(|model| model.name);
        assert_eq!((summary("main").as_deref(), summary("flash")), (Some("codex/gpt-6-luna"), None));
        let decision = config_of("roles.decision = 'openrouter/typesafe/jev-1.16'");
        assert_eq!(decision.decision_model().unwrap().unwrap().model, "typesafe/jev-1.16");
        assert!(name(&decision, "decision").unwrap_err().contains("cannot chat"));
    }

    #[test]
    fn a_role_can_have_an_effort_of_its_own() {
        let config = config(
            "roles.worker = {model = 'box/big', effort = 'high'}\n\
             roles.title = {model = 'box/big', effort = 'max'}\n\
             roles.flash = {model = 'box/small', effort = 'off'}\n\
             roles.review = {model = 'box/big'}\n\
             roles.decision = {model = 'box/judge'}\n\
             compaction_model = 'title'\n\
             providers.box = {models = {big = {default_effort = 'low'}}}\n\
             providers.codex = {roles = {check = {model = 'codex/gpt-6-luna', effort = 'xhigh'}}}",
        )
        .unwrap();
        let found = |name: &str| {
            let model = config.model(name).unwrap();
            (model.name.clone(), config.default_effort(&model))
        };
        for (name, model, effort) in [
            ("worker", "box/big", Effort::High),
            ("title", "box/big", Effort::Max),
            ("review", "box/big", Effort::Low),
            ("box/big", "box/big", Effort::Low),
            // It is `flash`, so also with that effort.
            ("scout", "box/small", Effort::Off),
            ("check", "codex/gpt-6-luna", Effort::XHigh),
        ] {
            assert_eq!(found(name), (model.into(), effort), "{name}");
        }
        assert_eq!(config.decision_model().unwrap().unwrap().model, "judge");
        let summary = config.compaction_model(&config.model("main").unwrap()).unwrap().unwrap();
        assert_eq!(config.default_effort(&summary), Effort::Max);
    }

    #[test]
    fn a_type_of_agent_is_built_in_or_the_users() {
        let built_in = &Config::built_in().agents().unwrap()["scout"];
        assert!(!built_in.by_user && built_in.prompt.as_ref().unwrap().starts_with("You are a scout"));
        // A scout reports back instead of asking the human.
        assert!(built_in.exclude_tools.as_ref().unwrap().iter().any(|tool| tool == "ask_user"));
        let types = config(
            "agents.scout = {model = 'a/b'}\n\
             agents.reviewer = {about = 'Reviews.', exclude_tools = {'bash', 'scout'}}",
        )
        .unwrap().agents().unwrap();
        // `model_name` is resolved from `model`, so it follows the override.
        let expected = AgentType { model: Some("a/b".into()), model_name: Some("a/b".into()), by_user: true, ..built_in.clone() };
        assert_eq!(types["scout"], expected);
        assert_eq!((types["reviewer"].by_user, &types["reviewer"].model), (true, &None));
        for (text, said) in [
            ("agents.x = {model = 'a/b'}", "`about`"),
            ("agents.x = {about = 'a', model = 'nope'}", "agents.x"),
            ("agents.main = {about = 'a'}", "another name"),
            ("agents.bash = {about = 'a'}", "another name"),
            ("agents['my-x'] = {about = 'a'}", "my-x"),
        ] {
            let error = format!("{:#}", config(text).unwrap_err());
            assert!(error.contains(said) && error.contains("init.lua"), "{text}: {error}");
        }
    }

    #[test]
    fn a_mistake_in_a_role_is_named() {
        for (role, said) in [
            ("{model = 'a/b', effort = 'hihg'}", "hihg"),
            ("{effort = 'high'}", "missing field `model`"),
            ("5", "5"),
        ] {
            let error = format!("{:#}", config(&format!("roles.worker = {role}")).unwrap_err());
            assert!(error.contains(said), "{role}: {error}");
        }
    }

    #[test]
    fn a_short_name_is_set_or_the_end_of_the_full_one() {
        let short = |config: &Config, name: &str| config.model(name).unwrap().short_name().to_owned();
        let built_in = Config::built_in();
        assert_eq!(short(&built_in, "codex/gpt-6.2-sol"), "Sol-6.2");
        assert_eq!(short(&built_in, "openrouter/deepseek/deepseek-v4.1-flash-1214"), "DS-4.1-flash");
        assert_eq!(short(&built_in, "openrouter/z-ai/glm-5.3-flash"), "glm-5.3-flash");
        let custom = config("providers.codex = {models = {['gpt-6.2-sol'] = {short_name = 'Sol'}}}").unwrap();
        assert_eq!(short(&custom, "codex/gpt-6.2-sol"), "Sol");
    }

    #[test]
    fn effort_defaults_to_high_for_sol_and_ember_and_medium_for_other_models() {
        let config = Config::built_in();
        for (name, effort) in [
            (config.default_model(), Effort::High),
            ("codex/gpt-6.1-sol", Effort::High),
            ("opencode-go/muse-ember-1.1", Effort::High),
            ("opencode-go/deepseek-v4.1-flash", Effort::Medium),
            ("codex/gpt-6.1-terra", Effort::Medium),
            ("openrouter/another-model", Effort::Medium),
        ] {
            assert_eq!(config.default_effort(&config.model(name).unwrap()), effort, "{name}");
        }
    }

    #[test]
    fn effort_can_be_overridden_globally_and_per_model() {
        let config = config(
            "default_effort = 'low'\nproviders.codex = {models = {['gpt-6.2-sol'] = {default_effort = 'medium'}}}",
        )
        .unwrap();
        for (name, effort) in [
            ("codex/gpt-6.2-sol", Effort::Medium),
            ("codex/gpt-6.1-sol", Effort::High),
            ("codex/gpt-6.1-terra", Effort::Low),
        ] {
            assert_eq!(config.default_effort(&config.model(name).unwrap()), effort, "{name}");
        }
    }

    #[test]
    fn the_example_is_valid_and_says_the_defaults() {
        let [unchanged, used] = init::example().map(|text| {
            let (config, warnings) = configured(&text).unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
            config
        });
        assert_eq!(unchanged.files[1].default_model, None);
        let [built_in, example] = &used.files[..] else { panic!() };
        assert_eq!((&example.default_model, example.default_effort), (&built_in.default_model, built_in.default_effort));
        for name in example.selectable_models.iter().flatten().chain(example.roles.values().map(|role| &role.model)) {
            used.model(name).unwrap();
        }
        assert!(used.decision_model().unwrap().is_some() && used.model("my-gateway/some-model").unwrap().base_url.is_some());
        assert_eq!(used.mcp_idle_after(), Some(Duration::from_secs(600)));
        assert!(used.model("my-gateway/some-model").unwrap().limits.price.is_some());
    }

    #[test]
    fn unknown_fields_warn_without_losing_known_settings() {
        let (config, warnings) = configured(r#"
            default_model = 'mine/wide'
            extension = {}
            roles.worker = {model = 'mine/wide', efort = 'high'}
            agents.reviewer = {about = 'Reviews.', exclude = {'bash'}}
            providers.mine = {
                future_cache = true,
                decisions = {url = 'https://example.test', format = 'openai', new_option = true},
                models = {wide = {
                    context_window = 100000,
                    context_windw = 5,
                    price = {input = 1, output = 2, cache_read = 0, cache_write = 0, new_option = true},
                    request = {vendor_option = 'on'},
                }},
            }
        "#).unwrap();
        let fields = [
            "agents.reviewer.exclude",
            "extension",
            "providers.mine.decisions.new_option",
            "providers.mine.future_cache",
            "providers.mine.models.wide.context_windw",
            "providers.mine.models.wide.price.new_option",
            "roles.worker.efort",
        ];
        assert_eq!(warnings.len(), fields.len(), "{warnings:?}");
        for (warning, field) in warnings.iter().zip(fields) {
            assert!(warning.ends_with(&format!("init.lua: ignoring unknown field `{field}`")), "{warning}");
        }
        assert_eq!(config.default_model(), "mine/wide");
        let model = config.model("worker").unwrap();
        assert_eq!(model.name, "mine/wide");
        assert_eq!(model.limits.context_window, Some(100000));
        assert_eq!(model.limits.request.unwrap()["vendor_option"], "on");
    }

    #[test]
    fn an_invalid_known_setting_still_fails() {
        let error = config("providers.a = {cache_in_keychain = {}, future_cache = true}").unwrap_err();
        assert!(format!("{error:#}").contains("expected a boolean"), "{error:#}");
    }

    #[test]
    fn an_empty_file_or_a_setting_for_another_loader_is_fine() {
        for text in ["", "-- nothing yet\n", "secrets = 'none' extensions.triggers = {evry = 5}"] {
            let (config, warnings) = configured(text).unwrap();
            assert_eq!(config.default_model(), "codex/gpt-6.2-sol");
            assert!(warnings.is_empty(), "{warnings:?}");
        }
        assert!(Config::load_from(Path::new("/no/such/file")).unwrap().1.is_empty());
    }
}
