mod acp;

#[cfg(target_os = "macos")]
mod memory;
mod tui;

use std::collections::BTreeMap;
use std::io::{BufWriter, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand};
use odla_core::approval;
use odla_core::agent::{Agent, Command, CompactionModel, Config, Event, Outcome};
use odla_core::message::{AssistantContent, Message, UserContent};
use odla_core::config::{self, AgentType, MAIN, ModelConfig};
use odla_core::context;
use odla_core::dialog::{Input, Step};
use odla_core::extension::{self, Extension, Host, forked_from, is_child, parent_session, started_by_another};
use odla_core::extension::panes::{self, Kind, Panes};
use odla_core::settings::Settings;
use odla_core::decision::DecisionModel;
use odla_core::mcp::{Server, Servers};
use odla_core::model::{Delta, Effort};
use odla_core::paths;
use odla_core::provider::{self, ModelInfo, RigClient};
use odla_core::session::{self, InUse, Session, Starter, Used};
use odla_core::skills;
use odla_core::tools::{self, Tool};
use odla_core::trust;
use tokio::io::{AsyncBufReadExt, BufReader};

/// A small coding agent.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    action: Option<Action>,
    /// Do this and exit. Without it, odla is interactive, or reads one prompt
    /// per line when stdin is not a terminal.
    prompt: Option<String>,
    /// Be interactive also when there is a prompt, which is then the first one
    #[arg(short, long)]
    interactive: bool,
    /// `codex/<model>`, or `<provider>/<model>` with <PROVIDER>_API_KEY set.
    /// The default is in ~/.odla/init.lua
    #[arg(short, long, env = "ODLA_MODEL")]
    model: Option<String>,
    /// How much to think, from `off` to `max`, instead of the model's default.
    /// Of the levels that the model does not take, the next one up is used
    #[arg(short, long)]
    effort: Option<Effort>,
    /// Continue the last session started in this directory
    #[arg(short, long)]
    r#continue: bool,
    /// With --continue or --session: go on in a copy with an id of its own, also
    /// while another odla has the session open
    #[arg(long, conflicts_with = "resume")]
    fork: bool,
    /// Choose a session started in this directory to continue
    #[arg(short, long, conflicts_with_all = ["continue", "session", "prompt"])]
    resume: bool,
    /// Continue the session with this id, started in this directory, or in this file
    #[arg(long, value_name = "ID|FILE", conflicts_with = "continue")]
    session: Option<PathBuf>,
    /// Trust this project's instructions and skills, this time
    #[arg(short, long)]
    approve: bool,
    /// Leave out this project's instructions and skills, this time
    #[arg(long, conflicts_with = "approve")]
    no_approve: bool,
    /// Be an agent of this type, such as `scout`, with its prompt, tools, MCP servers
    /// and model. More can be set in ~/.odla/init.lua
    #[arg(long, value_name = "TYPE")]
    agent: Option<String>,
    /// The same as `--agent scout`, for an odla from before there were other types
    #[arg(long, hide = true, conflicts_with = "agent")]
    scout: bool,
    /// Append this text to the system prompt, after the project's instructions
    /// and skills. `@FILE` takes the text from that file; `@@` is a literal `@`.
    /// May be given more than once
    #[arg(long, value_name = "TEXT|@FILE")]
    append_system_prompt: Vec<String>,
    /// Do not offer these tools, separated by commas. Without `bash`, there is no
    /// other way to run commands either, and no Lua scripts
    #[arg(long, value_name = "TOOLS", value_delimiter = ',')]
    exclude_tools: Vec<String>,
    /// Start with this in the editor; how /reload keeps a draft
    #[arg(long, hide = true)]
    draft: Option<String>,
    /// The draft above, in an open file with no name, as a sleeping or reloading
    /// odla passes it on: its text is in no command line for others to read.
    #[arg(long, hide = true, conflicts_with = "draft")]
    draft_fd: Option<i32>,
    /// The file of the odla that waits for this one, with the draft; see `tui::handover`
    #[cfg(windows)]
    #[arg(long, hide = true, conflicts_with = "draft")]
    handed: Option<std::path::PathBuf>,
    /// Say so when it starts; how /reload tells the new Odla it is one
    #[arg(long, hide = true)]
    reloaded: bool,
    /// Another odla asked for it; how /reload all tells this one to say nothing
    #[arg(long, hide = true)]
    by_other: bool,
    /// Start with the results of tools shown; how /reload keeps that
    #[arg(long, hide = true, conflicts_with = "hide_results")]
    show_results: bool,
    /// Start with them hidden, against show_results in init.lua
    #[arg(long, hide = true)]
    hide_results: bool,
    /// Start with the thinking shown, likewise
    #[arg(long, hide = true)]
    show_thinking: bool,
    /// Start showing only the calls that are running, likewise
    #[arg(long, hide = true, conflicts_with = "hide_compact")]
    compact: bool,
    /// Start with the chat and all calls shown, against the compact default
    #[arg(long, hide = true)]
    hide_compact: bool,
    /// What the odla left that slept in this process
    #[arg(long, hide = true, value_parser = |text: &str| serde_json::from_str::<tui::Woken>(text))]
    woken: Option<tui::Woken>,
    /// Who woke it: a connection to its socket
    #[arg(long, hide = true)]
    caller: Option<i32>,
    /// Woken only because the terminal changed size: wrap again, then sleep again
    #[arg(long, hide = true)]
    resized: bool,
}

#[derive(Subcommand)]
enum Action {
    /// Sign in to Codex with a ChatGPT account
    Login,
    /// Connect to the MCP servers in ~/.odla/mcp.json and say how that went
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    /// Print what the catalog says about models, for the running odla: a line for each
    /// vendor and model, empty when it knows nothing.
    #[command(name = "__model", hide = true)]
    Model { names: Vec<String> },
    /// Print the conversation in a session's file.
    #[command(name = "__log", hide = true)]
    Log { session: PathBuf },
    /// Serve sessions over the Agent Client Protocol on stdio, for clients such as Zed and bb
    Acp,
    /// Serve the local MCP servers for the odlas of this build that ask.
    #[command(name = "__mcp-broker", hide = true)]
    McpBroker {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        exe: String,
        #[arg(long)]
        config: String,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long)]
        idle_secs: Option<u64>,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Sign in to a server, in the browser
    Login { server: String },
    /// Forget the sign-in to a server
    Logout { server: String },
}

/// How long the model waits for a call before it is told that it goes on. Telling it
/// takes a request, while waiting costs nothing and ends when a message comes. So this
/// is only for what may never end, such as a server.
const PATIENCE: Duration = Duration::from_secs(600);

/// What stays the same when the model changes.
#[derive(Clone)]
struct Shared {
    /// Those for this session.
    mcp: Arc<Servers>,
    /// Those that its type does not get, which `/mcp` shows. Other types may.
    other_mcp: Arc<Servers>,
    /// Whether the session goes on between prompts.
    interactive: bool,
    /// The types of agents there are.
    types: Arc<BTreeMap<String, AgentType>>,
    /// Which of them this one is, if any.
    agent: Option<String>,
    /// As on the command line, besides those of its type.
    exclude_tools: Vec<String>,
    /// Text given at launch to append to the system prompt, already read.
    append_system_prompt: Option<String>,
    extensions: Vec<Arc<dyn Extension>>,
    panes: Option<Panes>,
    host: Host,
    /// What is wrong with the settings of these.
    problems: Vec<String>,
    /// What the interface shows of the work.
    shows: tui::Shows,
}

impl Shared {
    fn new(cwd: &Path, interactive: bool, types: BTreeMap<String, AgentType>, mcp_idle_after: Option<Duration>, agent: Option<String>, exclude_tools: Vec<String>, panes: Option<Panes>) -> anyhow::Result<Self> {
        let mut mcp = Servers::load(cwd, mcp_idle_after);
        let names: Vec<&str> = [MAIN].into_iter().chain(types.keys().map(String::as_str)).collect();
        let other_mcp = Arc::new(mcp.split(agent.as_deref().unwrap_or(MAIN), &names));
        let (extensions, more) = extension::load(&Settings::load(), interactive, agent.as_deref(), &names);
        // What is waiting for approval is shown as a diff by each front end, not here.
        let problems = mcp.problems.iter().cloned().chain(more).collect();
        let (mcp, types) = (Arc::new(mcp), Arc::new(types));
        let host = Host::with_mcp(model_info, Arc::clone(&mcp));
        let shared = Self { mcp, other_mcp, interactive, types, agent, exclude_tools, append_system_prompt: None, extensions, panes, host, problems, shows: tui::Shows::default() };
        shared.check_excluded()?;
        Ok(shared)
    }

    /// A misspelled name would leave a tool that should not be there.
    fn check_excluded(&self) -> anyhow::Result<()> {
        let of_extensions = self.extensions.iter().flat_map(|extension| extension.tools(&self.host)).map(|tool| tool.spec().name);
        let mut known: Vec<String> = tools::NAMES.map(Into::into).into_iter().chain(self.types.keys().cloned()).chain(panes::TOOL_NAMES.iter().map(|name| (*name).into())).chain(of_extensions).collect();
        known.sort();
        known.dedup();
        let of_types = self.types.iter().flat_map(|(name, agent)| agent.exclude_tools.iter().flatten().map(move |tool| (format!("agents.{name}"), tool)));
        for (place, tool) in of_types.chain(self.exclude_tools.iter().map(|tool| ("--exclude-tools".into(), tool))) {
            anyhow::ensure!(known.contains(tool), "{place}: there is no tool `{tool}` to exclude; there is {}", known.join(", "));
        }
        Ok(())
    }

    /// What is special about this one's type.
    fn agent_type(&self) -> Option<&AgentType> {
        self.types.get(self.agent.as_ref()?)
    }

    /// The arguments that make another odla one like this.
    fn arguments(&self) -> impl Iterator<Item = String> {
        let agent = self.agent.iter().map(|name| format!("--agent={name}"));
        let excluded = (!self.exclude_tools.is_empty()).then(|| format!("--exclude-tools={}", self.exclude_tools.join(",")));
        // A text starting with `@` would be read as a file again; `@@` is a literal `@`.
        let appended = self.append_system_prompt.iter().map(|text| format!("--append-system-prompt={}", if text.starts_with('@') { format!("@{text}") } else { text.clone() }));
        agent.chain(excluded).chain(appended)
    }

    /// The server called `name`, of those here or of the others.
    fn server(&self, name: &str) -> anyhow::Result<&Arc<Server>> {
        self.mcp.get(name).or_else(|_| self.other_mcp.get(name)).map_err(|_| {
            let names: Vec<&str> = self.mcp.iter().chain(self.other_mcp.iter()).map(|server| server.name.as_str()).collect();
            anyhow::anyhow!(
                "there is no MCP server `{name}`; there is {}",
                if names.is_empty() { "none".into() } else { names.join(", ") }
            )
        })
    }
}

/// What the user asked for when starting odla.
#[derive(Default)]
struct Asked {
    model: Option<String>,
    effort: Option<Effort>,
    /// That of the type of agent, instead of the default one.
    type_model: Option<String>,
}

impl Asked {
    /// That, else what the session `used` last, else the defaults.
    fn or(&self, used: Option<&Used>, config: &config::Config) -> anyhow::Result<(ModelConfig, Effort)> {
        let name = self.model.as_deref().or(used.map(|used| used.model.as_str())).or(self.type_model.as_deref());
        let name = name.unwrap_or(config.default_model());
        let model = config.model(name)?;
        let effort = self.effort.or(used.filter(|used| used.model == model.name).map(|used| used.effort));
        let effort = effort.unwrap_or_else(|| config.default_effort(&model));
        Ok((model, effort))
    }

    /// The same for a session to open at the start, and why its model cannot be
    /// used if so: without its key, say, the conversation can still go on.
    fn or_usable(&self, used: Option<&Used>, config: &config::Config) -> anyhow::Result<(ModelConfig, Effort)> {
        let Some(used) = used.filter(|used| self.model.is_none() && used.model != config.default_model()) else {
            return self.or(used, config);
        };
        let found = self.or(Some(used), config).and_then(|found| RigClient::from_config(&found.0, None).map(|_| found));
        found.or_else(|error| {
            eprintln!("warning: {}", not_restored(used, &error));
            self.or(None, config)
        })
    }
}

fn not_restored(used: &Used, error: &anyhow::Error) -> String {
    format!("Could not go on with {}, which this session used: {error:#}", used.model)
}

/// What an agent is started with.
struct Setup {
    model: ModelConfig,
    compaction_model: Option<CompactionModel>,
    /// Answers questions for the model, if one is set.
    decisions: Option<Arc<DecisionModel>>,
    /// They also say where to sum up the conversation.
    checkpoints: bool,
    /// How long after a reply to write a summary for later.
    summarize_after: Option<Duration>,
    /// How long it is idle before it sleeps.
    sleep_after: Option<Duration>,
    logo: config::Logo,
    shared: Shared,
    info: Option<ModelInfo>,
    effort: Effort,
    /// Those to choose from, least first.
    efforts: Vec<Effort>,
    cwd: PathBuf,
    /// Whether the user trusts the project in `cwd`; `None` if they did not say.
    trust: Option<bool>,
}

/// Ask a second odla about `model`; see [`model_infos`]. `None` leaves that to the
/// first reply.
fn model_info(model: &ModelConfig) -> Option<ModelInfo> {
    model_infos([model]).pop()?
}

/// The same for several at once, in their order. Loading the catalog here would cost
/// this process 8 MB for as long as it runs. Empty when the other one fails.
fn model_infos<'a>(models: impl IntoIterator<Item = &'a ModelConfig>) -> Vec<Option<ModelInfo>> {
    let names = models.into_iter().flat_map(|model| [&model.vendor, &model.model]);
    let output = paths::executable().and_then(|program| std::process::Command::new(program).args(["__model", "--"]).args(names).output());
    let text = output.map(|output| String::from_utf8_lossy(&output.stdout).into_owned()).unwrap_or_default();
    text.lines().map(ModelInfo::from_json).collect()
}

/// The most tokens that `model` can read: as `init.lua` says, else the catalog.
fn context_window(model: &ModelConfig, info: Option<&ModelInfo>) -> Option<u64> {
    model.limits.context_window.map(u64::from).or_else(|| info?.context_window())
}

fn decision_model(config: &config::Config, host: &Host) -> anyhow::Result<Option<Arc<DecisionModel>>> {
    config.decision_model()?.map(|model| Ok(Arc::new(DecisionModel::new(model, host.clone())?))).transpose()
}

impl Setup {
    fn new(model: ModelConfig, config: &config::Config, effort: Effort, cwd: PathBuf, shared: Shared, trust: Option<bool>) -> anyhow::Result<Self> {
        let decisions = decision_model(config, &shared.host)?;
        let compaction_model = if let Some(summary) = config.compaction_model(&model)? {
            let client = RigClient::from_config(&summary, model_info(&summary))
                .with_context(|| format!("setting up compaction_model {}", summary.name))?;
            Some(CompactionModel { client: Arc::new(client), effort: config.default_effort(&summary) })
        } else {
            None
        };
        let info = model_info(&model);
        let efforts = provider::efforts(&model, info.as_ref());
        let effort = effort.within(&efforts).unwrap_or(effort);
        let summarize_after = config.summarize_after(&model);
        Ok(Self { summarize_after, info, model, shared, compaction_model, decisions, checkpoints: config.compact_at_checkpoints(), sleep_after: config.sleep_after(), logo: config.logo(), effort, efforts, cwd, trust })
    }

    fn trusted(&self) -> bool {
        self.trust == Some(true)
    }

    /// Whether the project has files to trust, and the user did not say.
    fn unanswered(&self) -> bool {
        self.trust.is_none() && !trust::files(&self.cwd).is_empty()
    }

    /// The argument that gives another odla the same answer.
    fn trust_argument(&self) -> &'static str {
        if self.trusted() { "--approve" } else { "--no-approve" }
    }

    /// The system prompt, with the instruction files and skills as they are now.
    fn system(&self) -> String {
        let agent = self.shared.agent_type();
        let task = agent.and_then(|agent| agent.prompt.as_deref()).unwrap_or(
            "You are odla, a coding agent working in the user's terminal. Use the tools to inspect and change \
             files and to run commands. Read a file before you edit it. Check your work when you can. Be concise.",
        );
        let agents = if self.shared.panes.is_some() {
            "Agents started in panes work while you do, and do not block you: start several at once for independent \
             questions or side tasks, then do other work. When nothing is left that does not need their replies, end \
             your turn: each reply wakes you, and steering and triggers still reach you meanwhile. To be woken with \
             words of your own when one reports, use when_done.\n\n"
        } else { "" };
        let mut system = format!("{task}\n\nEach round of calls costs time. Before one, think of everything you can already do that does \
             not need another result, such as files to read, searches, commands and checks, and do it all at once. \
             Tool calls of one reply run at the same time, so make one that needs another only once you have its result.\n\n\
             {agents}Working directory: {}", self.cwd.display());
        for file in context::load(&self.cwd, self.trusted()) {
            system += &format!("\n\n# Instructions from {}\n\n{}", file.path.display(), file.text.trim());
        }
        if !agent.is_some_and(|agent| agent.skills == Some(false)) {
            if self.unanswered() && is_child() {
                system += "\n\nThis project has its own instructions or skills, which you were not given because the user has \
                           not said whether to trust it. Say so in your final reply, and that /trust in an odla opened in \
                           this directory changes it.";
            }
            let skills = skills::describe(&skills::load(&self.cwd, self.trusted()).found);
            if !skills.is_empty() {
                system += &format!("\n\n{skills}");
            }
        }
        if let Some(appended) = &self.shared.append_system_prompt {
            system += &format!("\n\n{appended}");
        }
        system
    }

    fn new_session(&self) -> Session {
        let mut session = Session::create(&self.cwd);
        session.starter = parent_session().map(|session| Box::new(Starter { session, agent: self.shared.agent.clone() }));
        session
    }

    fn spawn(&self, session: Session, history: Vec<Message>) -> anyhow::Result<Agent> {
        Ok(Agent::spawn(self.agent_config()?, session, history))
    }

    fn agent_config(&self) -> anyhow::Result<Config> {
        let mut extensions = self.shared.extensions.clone();
        if let Some(panes) = &self.shared.panes {
            extensions.push(Arc::new(panes.with_launch(self.agents()?, self.launch_arguments(None))));
        }
        Ok(Config {
            model: Arc::new(RigClient::from_config(&self.model, self.info.clone())?),
            model_name: self.model.name.clone(),
            compaction_model: self.compaction_model.clone(),
            decisions: self.decisions.clone(),
            compact_at_checkpoints: self.checkpoints,
            summarize_after: self.summarize_after,
            compaction_log: Some(odla_core::paths::compactions()),
            tools: self.tools(),
            tool_mode: self.model.limits.tools.unwrap_or_default(),
            exclude_tools: {
                let of_type = self.shared.agent_type().and_then(|agent| agent.exclude_tools.as_ref());
                of_type.into_iter().flatten().chain(&self.shared.exclude_tools).cloned().collect()
            },
            extensions,
            host: self.shared.host.clone(),
            effort: self.effort,
            system: self.system(),
            cwd: self.cwd.clone(),
            cache_of: forked_from(),
            patience: self.shared.interactive.then_some(PATIENCE),
            trusted: self.trusted(),
        })
    }

    fn sync_fork_arguments(&self) {
        if let Some(panes) = self.shared.host.extension::<Panes>() {
            panes.set_fork_arguments(self.launch_arguments(None));
        }
    }

    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut tools = tools::builtin(self.shared.interactive);
        let host = || self.shared.host.clone();
        tools.push(Arc::new(tools::History(host())));
        if self.shared.interactive {
            tools.push(Arc::new(tools::Jobs(host())));
        }
        // The user is with this one in chat. An agent started by another is in a pane
        // nobody may be looking at, and peers can see that it is waiting for an answer.
        if self.shared.interactive && started_by_another() {
            tools.push(Arc::new(tools::AskUser(host())));
        }
        if self.shared.interactive {
            tools.push(Arc::new(tools::Ui));
        }
        tools.push(Arc::new(tools::Status { host: host(), mcp: Some(Arc::clone(&self.shared.mcp)) }));
        tools.push(Arc::new(tools::Ask(host())));
        tools.push(Arc::new(tools::Compact(host())));
        if let Some(model) = &self.decisions {
            tools.push(Arc::new(tools::Decide(Arc::clone(model))));
        }
        if !self.shared.mcp.is_empty() {
            tools.push(Arc::new(tools::Mcp { servers: Arc::clone(&self.shared.mcp), decisions: self.decisions.clone() }));
        }
        tools
    }

    /// Those that the model can start. An agent started by another starts only those
    /// that have a type, which start nothing, so that this comes to an end.
    fn agents(&self) -> anyhow::Result<Vec<Kind>> {
        if self.shared.agent.is_some() {
            return Ok(Vec::new());
        }
        let program = paths::executable()?.to_str().context("odla's path is not text")?.to_owned();
        let command = |more: &[&str]| [&[program.as_str(), "-i"], more].concat().into_iter().map(str::to_owned).collect();
        // A fork gets the same descriptions as its parent, and is told in other ways.
        let child = started_by_another();
        let mut agents = Vec::new();
        if !child {
            agents.push(Kind {
                name: "agent".into(),
                model: self.model.name.clone(),
                about: "Give a task to another agent like you. Use it for separate work that is large, or to fan \
                        out independent tasks at once; it costs as much as you do, so the task is worth delegating."
                    .into(),
                command: command(&["--model", &self.model.name, "--effort", self.effort.name()]),
                trust: self.trust_argument(),
                peer: true,
            });
        }
        for (name, agent) in &*self.shared.types {
            let servers = Servers::describe(self.shared.other_mcp.iter().filter(|server| !server.config.excludes(name)));
            let mut about = agent.about.clone().unwrap_or_default();
            if child {
                // Its reply goes to its parent when its turn ends and none of these works.
                about += " Your last reply goes to who started you only once the agents you started are done.";
            }
            if !servers.is_empty() {
                about += &format!(" Its MCP servers, which you do not have:{servers}\n ");
            }
            // Always with a model, as ODLA_MODEL may be set.
            let model = match &agent.model {
                Some(model) => vec!["--model", model],
                None => vec!["--model", &self.model.name, "--effort", self.effort.name()],
            };
            let shown = agent.model_name.clone().or_else(|| agent.model.clone()).unwrap_or_else(|| self.model.name.clone());
            agents.push(Kind {
                name: name.clone(),
                about,
                model: shown,
                command: command(&[&["--agent", name], &model[..]].concat()),
                trust: self.trust_argument(),
                peer: false,
            });
        }
        Ok(agents)
    }

    fn context_window(&self) -> Option<u64> {
        context_window(&self.model, self.info.as_ref())
    }
}

/// The text `--append-system-prompt` adds, read once at launch: `@FILE` from that
/// file, `@@` for a literal `@`. Whitespace at the ends goes, as with instruction files.
fn appended(texts: &[String]) -> anyhow::Result<Option<String>> {
    let mut parts = Vec::new();
    for text in texts {
        let text = match text.strip_prefix('@') {
            Some(file) if !file.starts_with('@') => {
                anyhow::ensure!(!file.is_empty(), "--append-system-prompt @ needs a file");
                std::fs::read_to_string(file).with_context(|| format!("reading `{file}` for --append-system-prompt"))?
            }
            _ => text.strip_prefix('@').map_or_else(|| text.clone(), |text| text.to_owned()),
        };
        let text = text.trim();
        if !text.is_empty() {
            parts.push(text.to_owned());
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
}

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    memory::spare();
    odla()?;
    // Only now is all of this odla gone, such as the lock on the session.
    #[cfg(windows)]
    tui::handover::go_on()?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn odla() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.action {
        Some(Action::Login) => {
            provider::login(|url, code| println!("Open {url}\nand enter the code {code}")).await?;
            println!("Signed in.");
            return Ok(());
        }
        Some(Action::Model { names }) => {
            for name in names.as_chunks().0 {
                let [vendor, model] = name;
                println!("{}", ModelInfo::load(vendor, model).map(|info| info.to_json()).unwrap_or_default());
            }
            return Ok(());
        }
        Some(Action::Mcp { action }) => return mcp(action).await,
        Some(Action::Acp) => return acp::run(Asked { model: cli.model, effort: cli.effort, type_model: None }, cli.exclude_tools, appended(&cli.append_system_prompt)?).await,
        Some(Action::Log { session }) => return log(&session),
        Some(Action::McpBroker { socket, exe, config, cwd, idle_secs }) => {
            return odla_core::mcp::broker::run(odla_core::mcp::broker::Args { socket, exe, config, cwd, idle_secs }).await;
        }
        None => {}
    }

    // Read before anything else, so no file is left open for what this odla runs,
    // and no early return leaves it unread: the draft is lost then either way,
    // but here at least it is known.
    let draft = match cli.draft_fd {
        // SAFETY: only a sleeping or reloading odla of ours passes this, with a
        // file open for this process alone.
        Some(fd) => Some(unsafe { tui::take_draft(fd) }.context("reading the draft left for this odla")?),
        None => cli.draft,
    };
    #[cfg(windows)]
    let draft = match cli.handed {
        Some(file) => tui::handover::take_draft(file).context("reading what the odla before left")?,
        None => draft,
    };

    // A woken odla starts in the terminal its sleeping self left (cursor hidden,
    // bracketed paste on); put it back if it ends before the interface starts.
    let mut wake_guard = cli.woken.is_some().then(tui::WakeGuard::new);
    let _lock = match &cli.woken {
        // SAFETY: only `odla-ghost` passes this, with files that are open for us.
        Some(woken) => unsafe { odla_core::sleep::wake(&woken.left, cli.caller)? },
        None => None,
    };
    let cwd = std::env::current_dir()?;
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    anyhow::ensure!(terminal || !cli.interactive, "--interactive needs a terminal");
    let interactive = terminal && (cli.prompt.is_none() || cli.interactive);
    let (panes, workspace_warning) = match extension::detect_terminal_workspace(&Settings::load()).await {
        Ok(workspace) => (workspace.map(|workspace| Panes::new(workspace, interactive, cli.prompt.is_some())), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let path = match cli.session {
        Some(name) => Some(Session::find(&cwd, &name)?),
        None if cli.r#continue => Some(Session::latest(&cwd)?.context("no session to continue in this directory")?),
        // A pane whose odla ended without clearing its marker (it was replaced
        // by a reload, killed, or the terminal restored it) goes on in that session.
        None if !cli.fork && !cli.resume && cli.woken.is_none() && !is_child() && interactive => match &panes {
            Some(panes) => panes.resume(&cwd).await,
            None => None,
        },
        None => None,
    };
    let path = match path {
        Some(path) if cli.fork => Some(Session::copy(&path, &cwd)?),
        None if cli.fork => anyhow::bail!("--fork needs --continue or --session"),
        path => path,
    };
    let opened = path.map(|path| {
        // A session a reload carries may not have a file yet, or only one
        // whose header was never written whole.
        if Session::has_header(&path) { Session::open(&path) } else { Ok((Session::fresh_at(&path, &cwd), Vec::new())) }
    }).transpose().map_err(|error| {
        if error.is::<InUse>() { anyhow::anyhow!("{error} With --fork, you go on in a copy.") } else { error }
    })?;
    // Nobody may be there when another agent, or a message to one that slept, started it.
    let session = opened.as_ref().map(|(session, _)| session.id.as_str());
    if interactive && !is_child() && cli.woken.is_none() && !tui::approval::at_start(Some((&cwd, session, panes.as_ref().map(|panes| panes.workspace().current_pane())))).await? {
        return Ok(());
    }
    let (config, warnings) = match config::Config::load_with_warnings() {
        Ok(found) => found,
        // A sleeping session has nobody to fix the file, and must not end for it:
        // go on with the built-in settings, and say why where problems are shown.
        Err(error) if cli.woken.is_some() => (config::Config::built_in(), vec![format!("Using the built-in settings instead: {error:#}")]),
        Err(error) => return Err(error),
    };
    let types = config.agents()?;
    let agent = cli.agent.or(cli.scout.then(|| config::SCOUT.into()));
    let type_model = match &agent {
        Some(name) => {
            let names = || types.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
            types.get(name).with_context(|| format!("there is no type of agent `{name}`; there is {}", names()))?.model.clone()
        }
        None => None,
    };
    let asked = Asked { model: cli.model, effort: cli.effort, type_model };
    let used = opened.as_ref().and_then(|(session, _)| session.used.as_ref());
    let (model, effort) = asked.or_usable(used, &config)?;
    let trust = match (cli.approve, cli.no_approve) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => trust::saved(&cwd).unwrap_or_else(|error| {
            eprintln!("warning: {error:#}");
            None
        }),
    };
    let append_system_prompt = appended(&cli.append_system_prompt)?;
    let mut shared = Shared::new(&cwd, interactive, types, config.mcp_idle_after(), agent, cli.exclude_tools, panes.clone())?;
    shared.append_system_prompt = append_system_prompt;
    shared.problems.extend(warnings);
    shared.problems.extend(workspace_warning);
    shared.shows = tui::Shows { results: cli.show_results || (!cli.hide_results && config.show_results()), thinking: cli.show_thinking, compact: cli.compact || !cli.hide_compact };
    shared.host.set_compact_view(shared.shows.compact);
    let (mcp, host) = (Arc::clone(&shared.mcp), shared.host.clone());
    let setup = Setup::new(model, &config, effort, cwd, shared, trust)?;
    let before = match cli.woken {
        Some(woken) => tui::Before::Asleep(woken.seen, cli.resized),
        None if cli.reloaded => tui::Before::Reload(cli.by_other),
        None => tui::Before::Nothing,
    };
    if interactive && let Some(guard) = &mut wake_guard {
        guard.disarm();
    }
    let result = start(setup, opened, cli.prompt, draft, before, interactive, cli.resume.then_some(asked)).await;
    host.close().await;
    if let Some(panes) = panes {
        panes.shutdown().await;
    }
    mcp.close().await;
    result
}

async fn start(
    setup: Setup,
    opened: Option<(Session, Vec<Message>)>,
    prompt: Option<String>,
    draft: Option<String>,
    before: tui::Before,
    interactive: bool,
    resume: Option<Asked>,
) -> anyhow::Result<()> {
    if interactive {
        let start = match (opened, resume) {
            (Some((session, history)), _) => tui::Start::Open(Box::new(session), history),
            (None, Some(asked)) => tui::Start::Pick(asked),
            (None, None) => tui::Start::New,
        };
        return tui::run(setup, start, prompt, draft, before).await;
    }
    anyhow::ensure!(resume.is_none(), "--resume needs a terminal; use --continue or --session");
    let (session, history) = opened.unwrap_or_else(|| (setup.new_session(), Vec::new()));
    let waiting = approval::problem();
    for problem in setup.shared.problems.iter().chain(waiting.iter()) {
        eprintln!("warning: {problem}");
    }
    if setup.unanswered() {
        eprintln!("warning: this project's instructions and skills are left out: use --approve, or answer once in an interactive odla");
    }
    let mut agent = setup.spawn(session, history)?;

    if let Some(prompt) = prompt {
        return match run(&mut agent, prompt).await? {
            Outcome::Done => Ok(()),
            Outcome::Aborted => anyhow::bail!("aborted"),
            Outcome::Failed(error) => anyhow::bail!(error),
        };
    }
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        if let Outcome::Failed(error) = run(&mut agent, line).await? {
            eprintln!("error: {error}");
        }
    }
    Ok(())
}

async fn mcp(action: Option<McpAction>) -> anyhow::Result<()> {
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if terminal && !is_child() && !tui::approval::at_start(None).await? {
        return Ok(());
    }
    // The idle time does not matter here: what it starts is closed below, and the
    // user's init.lua is not loaded for it.
    let servers = Servers::load(&std::env::current_dir()?, config::Config::built_in().mcp_idle_after());
    for problem in servers.problems.iter().chain(&approval::problem()) {
        eprintln!("warning: {problem}");
    }
    match action {
        Some(McpAction::Login { server }) => {
            let mut show = |page: &str| {
                open_page(page);
                println!("Sign in at this page:\n\n{page}\n\nIf the browser is on another computer, paste the address that it ends at here.");
            };
            let pasted = async {
                match BufReader::new(tokio::io::stdin()).lines().next_line().await {
                    Ok(Some(line)) => line,
                    // There is nobody to paste.
                    _ => std::future::pending().await,
                }
            };
            servers.get(&server)?.login(&mut show, Box::pin(pasted)).await?;
            println!("Signed in.");
            // The read of stdin cannot be stopped, and would hold up the exit.
            std::process::exit(0);
        }
        Some(McpAction::Logout { server }) => {
            println!("{}", if servers.get(&server)?.logout()? { "Signed out." } else { "There was no sign-in." });
        }
        None if servers.is_empty() => println!("There are no MCP servers in {}", odla_core::paths::mcp().display()),
        None => {
            let connected = servers.iter().map(|server| async move { (server, server.connect().await) });
            for (server, connected) in futures::future::join_all(connected).await {
                match connected {
                    Ok(connected) => println!("{}: {} tools", server.name, connected.tools.len()),
                    Err(error) => println!("{}: {error:#}", server.name),
                }
            }
            servers.close().await;
        }
    }
    Ok(())
}

/// Open `page` in the browser, unless that would be on another computer.
fn open_page(page: &str) {
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return;
    }
    let program = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let quiet = std::process::Stdio::null;
    // Without a browser, the page is there to copy.
    let _ = std::process::Command::new(program).arg(page).stdin(quiet()).stdout(quiet()).stderr(quiet()).spawn();
}

/// Print the conversation in the file at `session`, for a pager.
fn log(session: &Path) -> anyhow::Result<()> {
    let mut out = BufWriter::new(std::io::stdout().lock());
    let print = |message: Message| -> std::io::Result<()> {
        match message {
            Message::User { content } => {
                for part in content {
                    match part {
                        UserContent::Text(text) => match session::ran(&text.text) {
                            Some((command, output)) => writeln!(out, "\x1b[33m● ! {command}\x1b[0m\n{output}\n")?,
                            None => writeln!(out, "\x1b[1;36m› {}\x1b[0m\n", skills::typed(&text.text))?,
                        },
                        UserContent::ToolResult(result) => {
                            for part in &result.content {
                                writeln!(out, "{}\n", part.to_text("").trim_end())?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Message::Assistant(message) => {
                for part in &message.content {
                    match part {
                        AssistantContent::Text(text) => writeln!(out, "{}\n", text.text.trim_end())?,
                        AssistantContent::ToolCall(call) => {
                            let name = call.function.name.as_str();
                            // A script is easier to read as it is.
                            let about = tools::lua::text(name, &call.function.arguments)
                                .map_or_else(|| call.function.arguments_json().to_string(), |code| format!("\n{code}"));
                            writeln!(out, "\x1b[33m● {name} {about}\x1b[0m")?;
                        }
                        _ => {}
                    }
                }
            }
            Message::System { .. } => {}
        }
        Ok(())
    };
    match session::messages(session)?.try_for_each(print).and_then(|()| out.flush()) {
        // The pager was closed.
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

/// How long until the next try, which may be hours when a provider asks for that.
fn length(wait: Duration) -> String {
    match wait.as_secs() {
        0..10 => format!("{:.1} s", wait.as_secs_f64()),
        seconds @ 10..120 => format!("{seconds} s"),
        seconds => format!("{} min", seconds.div_ceil(60)),
    }
}

/// Send one prompt and print what happens. Replies go to stdout, the rest to
/// stderr. Ctrl-C stops the work.
async fn run(agent: &mut Agent, prompt: String) -> anyhow::Result<Outcome> {
    agent.send(Command::Prompt(prompt));
    let mut stdout = std::io::stdout();
    loop {
        let event = tokio::select! {
            event = agent.next() => event.context("the agent stopped unexpectedly")?,
            _ = tokio::signal::ctrl_c() => {
                agent.send(Command::Abort);
                continue;
            }
        };
        match event {
            Event::Delta(Delta::Text(text)) => {
                write!(stdout, "{text}")?;
                stdout.flush()?;
            }
            Event::Prompt { .. } | Event::PromptsCancelled(_) | Event::ShellEnd { .. } | Event::Status { .. } | Event::Title { .. } | Event::Panel { .. } | Event::Restart(_) | Event::Delta(_) | Event::Used { .. } | Event::Exit => {}
            // Dropping it tells the extension that this cannot be done.
            Event::SetModel { .. } => {}
            // Nobody is there to ask.
            Event::Dialog { id, step } => if step == Step::Open {
                agent.send(Command::Dialog { id, input: Input::Closed });
            },
            Event::Reply { .. } => writeln!(stdout)?,
            Event::ToolStart(call) => {
                let arguments: String = call.function.arguments_json().chars().take(200).collect();
                eprintln!("> {} {arguments}", call.function.name.as_str());
            }
            Event::ToolEnd { output, .. } if output.is_error => {
                eprintln!("  failed: {}", output.text.trim_end().lines().last().unwrap_or_default());
            }
            Event::ToolEnd { .. } | Event::BecameJob { .. } => {}
            Event::Retry { attempt, wait, error } => eprintln!("\nretry {attempt} in {}: {error}", length(wait)),
            Event::Compacting => eprintln!("summing up the conversation"),
            Event::Compacted { .. } | Event::Left { .. } => {}
            Event::Warning(text) => eprintln!("warning: {text}"),
            Event::Note(text) => eprintln!("{text}"),
            Event::Idle(outcome) => return Ok(outcome),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::appended;

    fn texts(given: &[&str]) -> Vec<String> {
        given.iter().map(|text| (*text).to_owned()).collect()
    }

    #[test]
    fn appended_reads_files_and_joins_texts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("role.md");
        std::fs::write(&file, "  From the file.\n").unwrap();
        let given = texts(&[&format!("@{}", file.display()), "Plain.", "@@at"]);
        assert_eq!(appended(&given).unwrap().as_deref(), Some("From the file.\n\nPlain.\n\n@at"));
        assert_eq!(appended(&texts(&["", "  \n"])).unwrap(), None);
        let missing = texts(&[&format!("@{}", dir.path().join("nope.md").display())]);
        let error = appended(&missing).unwrap_err();
        assert!(format!("{error:#}").contains("nope.md"), "{error:#}");
        assert!(appended(&texts(&["@"])).is_err());
    }
}

