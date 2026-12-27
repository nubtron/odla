# odle

A small coding agent in Rust, made to use little memory when many sessions are
open at once.

It is named after the Odle, the peaks above Ortisei in the Dolomites. The name means
"needles" in Ladin: many thin ones, side by side.

```sh
cargo build --release
target/release/odle login            # sign in to Codex with a ChatGPT account
target/release/odle "fix the tests"  # do one thing and exit
target/release/odle                  # interactive
target/release/odle -i "fix the tests" # interactive, starting with this
target/release/odle -c               # continue the last session here
target/release/odle -r               # choose a session to continue
```

In the interactive prompt:

- **Enter** sends a prompt. While the agent is working, it steers the next model request, which does not wait for a [long call](#long-calls).
- **Shift+Enter** inserts a newline without sending. **Ctrl+J** also works.
- **Alt+Enter** queues a follow-up that starts after the current turn finishes.
- **Alt+Up** brings pending steering back to the editor without stopping the current turn or clearing follow-ups.
- **Shift+Tab** cycles how much the model thinks, through the levels it takes, for subsequent requests.
- **`/m` then Tab or Enter**, **Ctrl+L** or **`/model`** opens the model picker when idle. ✓ marks the current model. Use ↑/↓ right away or type to fuzzy-search the provider and model ID (`gptsol` matches `codex/gpt-6.2-sol`). Enter switches, Esc cancels. `/model sol` opens it with that search, unless it names a [role](#roles).
- **Ctrl+V** pastes an image from the clipboard, as the path of a file. You can also drag one into the terminal, or name it. See [Images](#images).
- **Ctrl+S** stashes what you typed, so you can send something else first, such as `/model`. It comes back after that, or with **Ctrl+S** in the empty editor or **`/unstash`**.
- **`!git status`** runs a command and shows the model its output, with your next prompt or during the current turn. **`!!git status`** keeps it from the model. It runs at once, also while the agent works, for as long as it takes; **Esc** stops it. A prompt sent meanwhile to an idle agent waits for the output of a `!` command.
- **`/reply`** answers the last reply part by part, also while the agent works. It shows the paragraphs and list items of that reply: type below the marked one, and go to others with ↑/↓, Tab or Page Up/Down. **Enter** sends all answers as one prompt, each below a quote of its part, and **Alt+Enter** queues them. **Esc** moves them to the prompt, to add to them there; Ctrl+C drops them.
- **`/new`** or **`/clear`** starts a new session when idle. Use `/resume` to return to a previous session.
- **Ctrl+C** twice, **Ctrl+D** in the empty editor or **`/quit`** exits, and prints the command that resumes the session: `odle --session <id>`, for the same directory.
- **Esc** stops the work, but not [jobs](#long-calls); `/help` lists the commands.
- **Esc Esc** with an empty editor or **`/tree`** opens the current session's tree when idle.

The bar at the bottom shows how full the context is and, inside it, what the replies
cost since the session was opened, at list prices, also with a ChatGPT plan. That has
the replies the model [asked for](#the-session-itself), too. Next to
it are the model, the effort, the output speed (an estimate in green during a reply),
the tokens in use, how much of the last request came from the provider's cache, what
extensions show, and the directory with its Git branch. When 20k tokens or more that
should have come from the cache did not, a line says so, and why if that is known.
The session file keeps the token counts of each reply, as `usage`.

In the tree, `●` marks the current entry. Type to filter, move with ↑/↓ or
Page Up/Down, then press Enter to select or Esc to cancel. Choose a prompt to
edit and resend it, or a reply to continue after it. Consecutive tool calls share
one row up to the next fork. Select it to continue after the last result.
**Alt+Enter** instead of Enter also sums up what you leave, from where the branches
part, so that the model knows what was tried there. Esc stops that, and you stay
where you are. Branches stay in the same session file. Switching branches changes the
conversation, not files on disk.
Use the updated Odle to reopen branched sessions; older versions don't know
how to read branch markers.

Shift+Enter needs a terminal that reports modified Enter keys. In tmux, use
`set -s extended-keys on` and `set -s extended-keys-format csi-u`.

Tables that are too wide wrap inside their cells. Where the columns would get too
narrow to read, each row is shown as lines of `header: value` instead.
When the terminal or tmux pane gets wider or narrower, the conversation is wrapped
again. This clears the scrollback, also of what was there before odle started.
When stdin is not a terminal, each line of it is a prompt.

When the provider or the network is down, odle tries again after 2, 4, 8, 16 and 32
seconds and then each minute, for 15 minutes. It waits longer if the provider says so,
but fails at once if that is beyond the 15 minutes, as with a plan that is used up.
**Esc** stops it.

A model that makes the same call again and again is told so from the third on, and
the 20th ends the turn. Calls that take ten seconds or more do not count, as they
probably wait for something.

If odle is killed or crashes during a call, opening the session says so, and the
model is told that the call may have done its work or not, and to check first.

`--model` takes `codex/<model>`, or `<provider>/<model>` with `<PROVIDER>_API_KEY`
set, such as `openrouter/...` with `OPENROUTER_API_KEY`. `<PROVIDER>_BASE_URL`
sends either one elsewhere, such as to an AI gateway.

### Long calls

The model does not wait for a call that takes more than 30 seconds, or during which
you, a trigger or another agent write something. It is told that the call goes on as a
job, and does something else or ends its turn. The result reaches it by itself, with
its next request or as a new turn, however long that takes. Until then the job may
still change files.

The status shows how many jobs there are, `/jobs` lists them and `/jobs stop 3` stops
one; the model can do the same. Jobs are a part of odle: they end when it exits or
the session is left, and `/reload` waits for them. For what should outlive it, there
is [tmux](#in-tmux). `odle "..."`, which does one thing and exits, waits for each call.

## Installing the current checkout

From the repository root, run:

```sh
cargo publish-local
```

This builds the current checkout in release mode and replaces the installed
`odle` (usually `~/.cargo/bin/odle`). Make sure Cargo's bin directory is on
your `PATH`; `command -v odle` shows what your shell will run. This is a local
install, not a crates.io publish. Plain `cargo build --release` does not replace
the installed binary.

## Reloading while developing Odle

Build and run Odle from your checkout without replacing the installed binary:

```sh
cargo build --release
target/release/odle
```

Type `/reload` to rebuild and install from the checkout that built
the running binary, even when your session is in another directory. It includes
uncommitted changes and updates the same Cargo-installed binary as
`cargo publish-local`. On success, Odle resumes the same session in the same
terminal with the current model and thinking effort. If Cargo fails, Odle
shows the diagnostics and stays open. While Cargo runs, a spinner and elapsed
time replace the input bar. Press Esc to cancel.

A reload waits until nothing would be lost: no turn, `!` command, open list or
background work of an extension. A draft goes along. It waits before the build, so
that this does not take up half of an edit, and again after it, in case a trigger or
another agent started a turn meanwhile. While it waits for the build, Esc cancels
it and leaves the work running. `/reload force` stops the turn or command instead of
waiting, and drops background work when it restarts. It is for this session only.

`/reload-quick` does the same, also with `all` or `force`, but with the `quick`
profile in `Cargo.toml`: optimised for less, so the binary is larger, but rebuilt in
seconds after an edit. It replaces the installed binary too; `/reload` puts a full
release build back.

`/reload all` or `/reload-quick all` builds once and then reloads all open sessions,
each into the same conversation. One that works, or has a draft or an open list,
does so once it is free. A stashed prompt is not waited for: it is in the editor
after. This reaches the sessions that `/agents` lists, so not those
that turned `agents` off or run an Odle from before it.

In an interactive session, you can also ask Odle to reload itself. The model
can call `reload()` in Lua (or the `reload` tool in separate mode). It runs the
same `/reload` flow, or `/reload-quick` with `quick` set to true, after the turn,
any queued work and background work finish. If you have an unsent or stashed draft,
Odle skips that reload rather than interrupting you. To reload with a draft, stash it with
Ctrl+S and type `/reload`: it is there again after.

Set `ODLE_RELOAD_FROM` before launching Odle to use a different checkout,
or if the original checkout was moved or is unavailable. Only point it at
code you trust: Cargo can run build scripts from that checkout.

## In tmux

odle leaves to tmux what would otherwise need code and memory of its own. In a
tmux pane, the model gets two more tools, and `scout` once [set up](#scouts):

- `tmux_run` starts a command in a pane, for servers and long builds. The model does
  not wait: when the command ends, it is told the exit code and the output, during
  other work or as a new turn. The panes are in a window named `<this window>/jobs`.
  They go on when odle stops or exits, and what ended meanwhile is told when the
  session is open again. You can type into them. Other panes in that window keep
  their place. If a pane is closed before its command ends, nothing is told.
- A pane that ended is closed after its result was told, at the end of the turn. If it
  ended after you quit odle, it stays until the session is open again. Agents that
  reported are closed too, but for the last 3, and those as well when you quit odle. One
  is opened again when the model [asks it more](#extensions). Nothing is closed that you
  are looking at, nor an agent that you wrote to yourself or that still runs something.
- `agent` gives a task to another odle in a pane, where you can follow and steer it. Its
  last reply reaches its parent [by itself](#extensions), once its own scouts are done.
  If something else that it started still runs, the reply says so, and another follows.
  An agent that is quit before that is told too. It has the model and effort its
  parent's session was opened with, and starts no agents itself, only [scouts](#scouts).
  With `cwd`, it works in another directory, such as another repository, and uses the
  instructions and skills from there besides your own, if you
  [trust](#trusting-a-project) that project.
  With `fork`, it starts with a copy of the conversation so far, for work that needs
  much of it, such as a second look. The copy is a session of its own. In the same
  directory and with the same model, most of it comes from the provider's cache.

`odle "..."` has no later turn to be told anything in. There, `tmux_wait` waits for a
pane and returns its output and exit code, or the reply of the agent in it.

While agents or scouts work, a tree above the prompt shows them, each below the one
that started it, with its pane, its status and its task:

```
├─ agent %5 working · Port the parser to the new API
│  └─ scout %7 working · When was tmux 3.6 released?
└─ scout %6 starting · Which crates read EXIF data?
```

`/diff` shows the uncommitted changes in a popup, and `/log` the whole session with
all that the tools returned; `q` closes it. The agent goes on meanwhile.

For status bars, sidebars and tmux-resurrect, odle sets options on its pane:

- `@pi_agent_status`: `ready`, `working`, or `done-unseen` when it finished out of
  view. The name is that of pi's extension, so that the same tools show both.
- `@odle_result`: `done <session file>` or `failed <error>` after each turn
- `@odle_session_resurrect_v1`: the session to reopen, in base64url of JSON

## Models

Most models need no settings: their limits come from rig's catalog, and one it
does not list is taken to have a 1M context. `~/.odle/init.lua` changes that
without a rebuild. It is read at each start and by `/model`:

```lua
default_model = "codex/gpt-6.2-sol"
default_effort = "medium"

selectable_models = {        -- exact provider/model IDs, in picker order
  "codex/gpt-6.2-sol",
  "codex/gpt-6.3-astra",
  "codex/gpt-6.1-terra",
  "codex/gpt-6-luna",
}

defaults.compact_at = 272000 -- for all models: sum up older messages beyond this many tokens

providers.codex = {
  defaults = {cache_minutes = 30},     -- for all of its models; see "Summing up"
  models = {
    ["gpt-6.2-sol"] = {
      short_name = "Sol-6.2",          -- for the status bar; else the end of the model's name
      default_effort = "high",         -- override the thinking default for this model
    },
  },
}

providers.openrouter = {
  models = {
    ["z-ai/glm-5.3-flash"] = {
      request = {provider = {only = {"baseten/fp8"}, allow_fallbacks = false}}, -- fields added to each request
    },
  },
}

local big = {
  context_window = 200000,
  max_output_tokens = 64000,           -- for a reply; Claude's API needs it if the catalog does not list the model
}
providers["my-gateway"] = {
  vendor = "openrouter",               -- the API it speaks, by rig's name
  base_url = "https://gateway.example/v1",
  api_key_env = "GATEWAY_KEY",         -- MY_GATEWAY_API_KEY if not set
  session_header = "x-session-id",     -- if it wants the session's id in a header, to keep a conversation in one place
  models = {
    ["some-model"] = extend(big, {
      reasoning = false,               -- do not send an effort
      verbosity = "low",               -- shorter answers: low, medium or high; see "Verbosity"
    }),
    ["other-model"] = extend(big, {
      efforts = {"off", "low", "high", "max"}, -- if the catalog is wrong or does not list it
      images = false,                  -- the same, for whether it sees images
      tools = "separate",              -- not one tool that runs scripts; see below
    }),
  },
}
```

A model has the `defaults` of all models, then those of its provider, then what is
set under its own name; the last one wins. So to change what odle itself sets for a
model, set it for that model. Your file adds to what comes with odle, field by field.

The file is a Lua 5.4 script. What it assigns is a setting, and a name that odle does
not know is an error, so use `local` for your own. `extend(parent, more)` gives a
copy of a table with more fields. `defaults`, `roles`, `providers` and `extensions` are
there to add to. The script has tables, strings, maths and `os.getenv`, for what differs
between machines, but no files, commands, `print` or `pcall`, and has to end within 2 seconds.
This is against accidents and is not a sandbox: `api_key_command` runs in your shell.
Odle never reads such a file from a project.

The entries that come with odle are in `crates/odle-core/models.lua`.
Whatever the provider, the system prompt goes before the conversation, so that it is
read from the provider's cache.
The built-in picker offers one Codex model per OpenAI family: Sol, Astra, Terra,
and Luna. Your `selectable_models` list replaces these choices. It controls only
the picker: `/model provider/model` and `--model provider/model` still accept
models outside the list. Switching models keeps your conversation and does not
change `default_model` for new launches.

### Roles

A role names a model by what it is for, and works wherever a model is named:
`/model flash`, `--model worker`, `compaction_model = "flash"`. Extensions ask for models by role.

```lua
roles = {
  worker = "codex/gpt-6.2-sol",              -- parts of the work
  flash = "codex/gpt-6-luna",                -- small things, fast
  scout = "codex/gpt-6-luna",                -- looks things up; `flash` if not set
  decision = "openrouter/typesafe/jev-1.16", -- the same as decision_model, below
  review = "codex/gpt-6.3-astra",            -- any other name you like
}
```

`main` is always `default_model`. The first two lines are what you get without
setting anything when that is a Codex model; a provider's `roles` say this for its
own. A `worker` or `flash` that is not set is `main`.

### Effort

The levels are `off`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`. Odle
offers those that the catalog, or `efforts` in `init.lua`, lists for the model;
for one that is in neither, `low`, `medium` and `high`. When a default or `--effort`
is not among them, the next one up is used, or else the highest.

Codex Sol models default to `high`; other models fall back to the top-level
`default_effort` (`medium` unless changed). `--effort` overrides the default at
startup. `/model` uses the selected model's configured default, and `/effort`
or Shift+Tab can change it for subsequent requests.

### Verbosity

`verbosity` sets how long the answers of a model are, apart from its thinking. It is
a field of OpenAI's API, not a line in the prompt, and Odle sends none unless you
set it, here for all Codex models:

```lua
providers.codex = {defaults = {verbosity = "low"}}
```

It also applies to the summaries that the model writes. A request to a model or
provider without this setting, such as Claude, fails and says so.

### A compaction model

By default, automatic compaction, `/compact` and summaries of branches use the active
model and effort.
To use a different model for summaries, add this to `~/.odle/init.lua`:

```lua
compaction_model = "codex/gpt-6.1-terra"
```

A separate model uses its own `default_effort`, not the active session's effort.
If the configured model is already active, Odle uses the current session effort.
A smaller context window can make Odle compact earlier to give the summary room.
It receives the older text of your conversation, including tool calls and
results, so only configure a provider you're comfortable sending that history to.

### A decision model

Decision models, such as TypeSafe's Jev, answer questions with probabilities and
write no text. They are fast and cost next to nothing. With one set, the model
gets `decide`, to sort or filter many things without reading them itself:

```lua
decision_model = "openrouter/typesafe/jev-1.16"
providers.openrouter = {
  api_key_command = "op read op://vault/openrouter/key", -- if OPENROUTER_API_KEY is not set
}
```

```lua
local lines = {}
for line in io.popen("rg -n token src"):lines() do lines[#lines + 1] = line end
for i, answer in ipairs(decide(lines, {auth = "Is this code about signing in?"}, {each = true})) do
  if answer.auth > 0.5 then print(lines[i]) end
end
```

A question is a text, for yes or no, or `{ask=, options=}` or `{ask=, levels=}`. It
is the same for every model, so another one takes only another name, such as
`openrouter/openai/gpt-6-luna-decisions`, or `openai/gpt-6-luna` with an OpenAI key.
A provider that is not built in needs its endpoint, in one of two formats:

```lua
providers["my-box"] = {
  decisions = {url = "http://box/v1/systemone", format = "system_one"}, -- or openai
}
```

None is set at first, because what it judges is sent to its provider. Odle also
asks it where to [sum up](#summing-up) the conversation.

### Extensions

These are parts of odle that can be turned off, or set up in
`~/.odle/init.lua`:

```lua
extensions.triggers = {every = 60} -- seconds; `extensions.triggers = false` turns it off
extensions.agents = {limit = 50}   -- messages; see below
extensions["pr-guard"] = {allowed = {"me/my-project"}} -- off unless set; see below
```

A mistake in one of these turns off only the extension it is about, and is shown at the start
(`pr-guard` stays on, and refuses all).

- `triggers` tell the model at a time or when something happens outside, without spending
  turns on looking. Ask for them in plain words: "every weekday at 9, sum up my open
  PRs", "tell me when CI is done", "handle new comments on PR 42". The model sets one of
  three kinds with `trigger`:
  - `at`: once, or on a schedule in the five fields of cron, in local time
  - `wait_for`: when a script exits with 0. 1 is "not yet", and other codes a failure.
    `within` gives up after some seconds, and `again` goes on after it fired. The model
    sees what the first look printed, as many commands exit with 1 on errors too.
  - `watch`: when a script prints lines that it did not print before

  Instead of a turn, one can `run` a command; the model is told only if it fails.

  Triggers belong to the session and fire while it is open in the interface. They
  survive `/reload`, and closing and resuming the session; `/new` leaves them with the
  old one. A time that was missed, also while the computer slept, fires once when it is
  back. During other work, the model is told with its next request, and does not finish
  a [long call](#long-calls) first. Esc drops what waits. If a turn that a trigger
  started fails, as when the provider is down, the model is told again after 1, 5 and 15
  minutes.

  Those of the session are shown above the prompt: what each waits for or its next time,
  what the last look got, and what it is for. `/triggers` lists them in full, and
  `/triggers pause`, `resume`, `run` or `delete` with a name change one; `pause` and
  `resume` without a name are for all. `/triggers log` shows what happened. It is kept
  in a journal next to the session's file, ending in `.triggers`.

  Scripts look every 30 seconds (`every`) for at most a minute (`check_timeout`), and a
  command may `run` for an hour (`run_timeout`). After triggers told the model 20 things
  within an hour (`limit`) all are paused, as one can set itself off. There is no
  sandbox: what a script prints, such as a stranger's comment, goes to a model that can
  run commands.

- `agents` lets open odles send each other messages, in tmux or not. `agents` and
  `/agents` list them, and `agent_send` writes to one by its tmux pane, its session, or
  as `parent`. An agent that odle started can be closed: a message to its session opens
  it again in a new pane, with all it knew, its model and its directory. A message reaches the other with its next request, or starts a new turn,
  and is marked as not from you. An agent that odle started reports to its parent after
  each turn. The model can send 20 messages (`limit`) until you say something, so that
  two agents do not go on for ever. Messages are not kept: one that waits is lost when
  its receiver ends, changes the session or is stopped with Esc. They go through a
  socket for each odle in `~/.odle/run`, which only you can use. It works on macOS and
  Linux, WSL included, between odles with the same `ODLE_HOME`.

- `pr-guard` keeps pull requests to the repositories in `allowed`. The model opens them
  with `create_pull_request`, which runs `gh`. For any other repository, a dialog shows
  what would be opened where, and you allow it once or deny it, with a reason if you
  like. Commands that open a pull request, and anything that makes a repository or a
  fork, are refused. With a mistake in its settings, or in `init.lua` as a whole, it
  refuses all pull requests. It goes by the text of a call, against accidents: a
  command put together from pieces, or in a file that is run, gets past it. What you run with `!` is up to you.

To add one, implement `Extension` in a module of `crates/odle-core/src/extension`
and add it to the list there. In a fork, use the directory `local` there, which odle
itself never changes, so that merges have no conflicts. It can offer tools and commands, see what the agent
does, change or block calls, work in the background, and wake the agent.

What it shows is data, a `View` of `crates/odle-core/src/view.rs`: styled lines, code
and Markdown. The interface draws it, so an extension needs no change there.
`host.panel(key, place, view)` keeps one above or below the prompt until
`close_panel(key)`, such as a summary or the state of a monitor. Spinners and the
time since something started move by themselves.
`host.status(line)` puts a few words in the status bar, and `host.title(title)` names the
terminal's window or tab. A `Span` can be a `link` to a web page, in terminals that
support that; tmux passes it on with `set -as terminal-features ",*:hyperlinks"`.

`host.set_env(env)` changes the environment of all commands of the session, also in tmux
panes and with `!`, such as to use a project's virtual environment. `user_command` can
refuse what the user runs with `!`.

A tool says with `show` how its calls look, and can give its result a `view`, as `edit`
does with what it changed. `tool_result` can set that for the tools of others, too.

`host.ask(view, choices)` asks the user for one of some choices. For anything else,
`host.dialog()` gives an extension the place of the prompt and all keys, until it
drops it: it shows a `View`, waits for the next input, and shows another. In
`crates/odle-core/src/dialog.rs` are buttons, lists, a text field and a canvas for
diagrams to use there. Ctrl+C always closes a dialog, and `odle "..."` has nobody to
ask, so an extension must know what to do without an answer. Keys count only after a
short pause in typing, so that what is meant for the prompt does not answer.

### MCP servers

They go in `~/.odle/mcp.json`, in the format of other clients, so entries can be
copied. Odle reads only that file, never one in a project, as an entry can run
any program.

```json
{
  "mcpServers": {
    "jira": {"url": "https://mcp.atlassian.com/v1/mcp/authv2", "description": "Issues and wiki pages"},
    "slack": {
      "url": "https://mcp.slack.com/mcp",
      "oauth": {
        "clientId": "...", "clientSecret": "!op read op://vault/slack/secret",
        "callbackPort": 3118, "scope": "search:read.public channels:history"
      }
    },
    "drive": {
      "url": "https://drivemcp.googleapis.com/mcp/v1",
      "oauth": {
        "clientId": "...", "clientSecret": "${DRIVE_SECRET}",
        "scope": "https://www.googleapis.com/auth/drive.readonly"
      }
    },
    "ours": {"url": "https://mcp.example.com/mcp", "headers": {"Authorization": "Bearer ${OUR_TOKEN}"}},
    "local": {"command": "npx", "args": ["-y", "some-server"], "toolExposure": {"delete_*": "hidden"}}
  }
}
```

`odle mcp` tries them all. `odle mcp login <server>` signs in, in the browser;
`/mcp` (or `/mc` then Tab or Enter) and `/mcp login <server>` do so within a session. If the browser is on
another computer, paste the address that it ends at. Sign-ins are kept
[encrypted](#secrets) in `~/.odle/mcp-auth`, are shared by all odles, and renew
themselves.

Do not write keys into `mcp.json`. `${NAME}` stands for an environment variable, and a
value that starts with `!` for what a command prints, such as `op read` above, or the
keychain of macOS:

```sh
security add-generic-password -a "$USER" -s brave -w     # asks for the key
```

It is then `"!security find-generic-password -s brave -w"`.

What a command prints is kept in memory, never in a file, until odle ends or
reloads. So one that asks you, as `op read` may, does so once, also when a server
starts again. Scouts and other agents get it from the odle that started them. If a
server does not start with a value that was kept, the command runs again.

Atlassian lets odle register itself. Slack and Google take only an app that you or
an administrator registered, with `http://127.0.0.1:<callbackPort>/callback` as its
redirect address (`callbackUrl` sets another). `scope` limits what odle may do.

A server starts when one of its tools is first used, and stops after ten minutes
without use. The model sees only the names and descriptions of servers, and looks
their tools up:

```lua
print(mcp.help("ours", "find a page about something"))
for _, page in ipairs(mcp.ours.search{query = "holidays"}.data.pages) do print(page.title) end
```

A server with up to 40 tools lists them all. A larger one says what its tools are
about, and `mcp.help` finds the ten that best fit a task, or those about one word.
With a [decision model](#a-decision-model), that is what judges them: the task and
the names and descriptions of the server's tools are sent to its provider. Without
one, or when it fails, the search goes by the words of the task, which finds much
less.

Nothing asks before a tool is used, whatever it does: hide those that the model
should not have, or leave them out of `scope`. Resources, prompts and the old SSE
transport are not supported.

### Scouts

A scout is an odle with a small model that looks something up and reports the
facts with their sources. The searches fill its context, not yours. It has the
servers in `mcp.json` with `"scout": true`, and no other odle does. Your own
sessions see only the names and descriptions of these, and never start them:

```json
{
  "mcpServers": {
    "brave": {
      "scout": true,
      "description": "Web search",
      "command": "npx", "args": ["-y", "@brave/brave-search-mcp-server@2.2.0"],
      "env": {"BRAVE_API_KEY": "!op read op://vault/brave/key"}
    }
  }
}
```

With at least one such server, and in tmux, the model gets `scout(task)`. Like
`agent`, it opens a pane that you can follow, and the report comes by itself, during
other work or as a new turn. Several can run at once. An agent can start scouts too, and gets
their reports itself.

The model can ask a scout or another agent more with `agent_send`. It still knows what
it found, also after its pane was closed, and its answer comes back like the first.

A scout uses the model with the [role](#roles) `scout`. It reads your instruction
files, but no skills, and has none of your other servers. It gets no tools to edit
files or to start agents. That is not a sandbox: it still has `bash`, and is only
told to change nothing.

`odle --scout "when was tmux 3.6 released?"` does the same from a shell. A scout
lists such a server in `/mcp` like any other, and other sessions mark it `scouts
only`; `odle mcp` tries it and `odle mcp login` signs in.

### Scripts instead of tools

The model gets one tool, which runs a Lua 5.4 script. It can combine calls and
filter their results before printing or returning just what it needs. Each tool
call in a script is shown and passes the extensions, like any other. The script
is shown in colour, as are shell commands, and `lua` and `bash` code blocks in
replies. Lua's standard library is there too, and `os.execute`
and `io.popen` count as calls of `bash`; files changed through `io` and `os` are
not shown and do not pass the extensions.

`workspace(dir)` gives the script `read`, `write`, `edit`, `glob` and `bash`
relative to that directory, without changing where other calls run:

```lua
local repo = workspace("../another checkout")
sources = repo.glob("crates/**/*.rs")
repo.bash("cargo check", {check = true})
return #sources
```

`glob(pattern, {cwd = dir})` returns sorted file names relative to `dir`.
`**` searches recursively. Name hidden directories explicitly; `.gitignore`
doesn't apply. `bash` also takes `cwd`. Nonzero exits return a `code` as usual
unless `check = true` asks to raise an error instead. So does a command stopped at its
`timeout`: `timed_out` is true, `code` is 124, and `output` has what it printed until then.

A command can return up to 16 MiB to Lua. If the output is longer, `result.truncated`
is true and `result.path` names a temporary file with the whole output. The script's
own output to the model is limited to 50 KiB or 2,000 lines. Of longer output, either
kind, the start and the end are kept, half of the limit each. A line between them says
how much was cut, from which line on, and which file has all of it.

Lua globals, including functions and tables, last between scripts in the live
session. The next script can use `sources` above, but not the local `repo`.
Use `local` for temporary data and `sources = nil` to release a saved value.
Nothing is saved to disk. Reopening a session or reloading starts fresh.
Odle resets Lua if more than 8 MiB of Lua memory remains after garbage collection, or
if a script hangs where it cannot be stopped. Stopping a script otherwise keeps them.

All scripts share these globals. A call pauses only the script that made it, so another
one can run meanwhile and change them. `local` variables are safe from that. A call
from a function given to `table.sort`, `string.gsub` or another C function holds up
the other scripts too, as Lua cannot pause there.

`tools: separate` gives a model each tool by itself instead, including `glob`
and `bash` with `cwd`, but not the Lua helpers.

### The session itself

The model also has tools about its own session:

```lua
for _, found in ipairs(history("cargo error")) do print(found.entry, found.who, found.text) end
print(history(12))                       -- all of an entry
local s = status()                       -- model, effort, context, limit, cost, session
local notes = ask("List the errors, a line for each.", read("build.log"))
local each = ask("Sum this up in a line.", {read("a.md"), read("b.md")}, {each = true})
compact()
```

- `history` searches what was said and done, also what was [summed up](#summing-up), but
  not branches that were left. It reads the session's file each time and holds nothing.
- `ask` gets one reply from the model with the [role](#roles) `flash`, or with
  `{model = "worker"}` from that one, which sees only the instruction and the text, and
  has no tools. With `each`, 16 run at the same time, and one that failed is
  `{error=}`. The text goes to that model's provider. If you set no such role, it can be
  your main model, at its price. There are at most 2,000 replies until your next prompt.
- `compact` has older messages summed up before the next request, as the model may know
  best when it is done with a part of the work. It is refused while the conversation is
  too small for that to help: under 60,000 tokens, or a quarter of the limit.

A scout has only `history`.

### Images

`read` shows the model an image: PNG, JPEG, GIF or WebP. One with more than 2000
pixels on a side, or larger than 3.5 MB, is first made smaller, with `sips` on macOS
and ImageMagick elsewhere. Copies are kept in `~/.odle/images`, which sessions
refer to: without them, an old conversation goes on without its images. A model that
does not see images gets a note in their place. The interface does not draw them.

## Sessions and instructions

A session goes on with the model and effort of its last message, also when it is
opened with `/resume`. `--model`, `ODLE_MODEL` and `--effort` come first. When that
model cannot be used, such as without its key, odle says so and uses the default,
or for `/resume` the current one.

A session can be open in one odle at a time, as two would each go on without what the
other adds. Another one that is to open it says so and leaves it alone. The lock goes
with the process, so a crash leaves none behind.

Odle reads both `AGENTS.md` and `CLAUDE.md` in `~/.odle`, `~/.agents` and
`~/.claude`. In a trusted project it then reads both in each directory from the
repository's root down to the current one, followed in each by `.claude/CLAUDE.md`
and `CLAUDE.local.md`. An `AGENTS.override.md` replaces that directory's `AGENTS.md`.

Links and identical instructions count once. A line like `@AGENTS.md` or
`@~/.agents/AGENTS.md` is dropped if that file is already loaded. The rest of
`CLAUDE.md` stays. Odle doesn't open additional files through imports.

Skills are directories with a `SKILL.md`. Odle looks in `.agents/skills` then
`.claude/skills` from the current directory up to the trusted repository's root,
then in `~/.odle/skills`, `~/.agents/skills` and `~/.claude/skills`. The first
skill with a given name wins, and links to the same file count once. The model sees their names and descriptions
and reads one when a task calls for it. `/<skill> <what to do>` uses one directly;
Tab completes its name, and `/skills` lists them. One with
`disable-model-invocation: true` is only for you.

### Summing up

When fewer than 16,384 tokens of the context are left, or beyond the model's
`compact_at`, older messages are replaced with a summary; `/compact` does that at any
time. The latest 20,000 tokens or so stay as they are, except when `/compact` has to
write a new summary. The session file keeps everything, and the summary tells the model
to look up details there with [`history`](#the-session-itself). The model can also
ask for a summary itself, with `compact`.

The last six messages, yours and the final replies of the agent, are also never
reworded: those that are among the older ones are quoted after the summary, with about
4,000 tokens for all. A long one is quoted without its middle.

If the conversation is too long for the model that sums it up, as after a change to one
with a smaller context, that model gets long tool results without their middle, and if
need be only the later part of the conversation. The summary then says so.

To save you the wait, the summary is written ahead of time, in the background, and
used later. From 60,000 tokens on, or a quarter of the limit if that is less:

| It is written | It is used |
|---|---|
| at 85% of the limit | at the limit |
| when you are away for 5/6 of `cache_minutes` | when you are back after `cache_minutes` |
| when the decision model finds the task done | when it finds that your next prompt starts another |

`/compact` also uses one that is written. A summary that is not used costs a request
for nothing. One that waits is kept beside the session file, in `.summary`, so it
survives `/reload`. A session that is opened again after a finished reply is judged
then, if it has no summary yet, and the time you were away goes on counting.

After `cache_minutes` without a request, the provider has forgotten the conversation,
and reading all of it again costs full price. It is set to 30 for recent OpenAI
models: what OpenAI's API promises, and a guess for a ChatGPT plan. For others it is
not known, and breaks do nothing until you set it; 0 turns it off.

The last row needs a `decision_model`. After a reply it is sent the start of your last
five messages, the end of the reply and the start of the last 20 tool calls, and with
a summary at hand, also your next prompt, which waits up to 1.5 seconds for it.
`compact_at_checkpoints = false` in `init.lua` turns this off.

`~/.odle/compactions.jsonl` notes each judgment with its probabilities, what was
done, and how much the provider still knew after a break. It names messages of the
session files and does not repeat them, and is there to tune this by.

There is no approval prompt or sandbox: the model runs commands as you.

### Trusting a project

A project's `AGENTS.md`, `CLAUDE.md` and skills tell the model what to do. The first
time you open odle in a project that has any, it asks whether you trust the
project, before it uses them. Without trust, it works with only your own
instructions and skills. The answer is for the whole repository, or for the
current directory outside one, and you can give it for all of the directory
above. `/trust` changes it.

Answers are kept in `~/.odle/trust.json`; the closest directory's counts. With a
prompt as argument or on stdin, odle cannot ask, and leaves those files out
unless there is an answer. `--approve` and `--no-approve` decide for one run. An
agent that odle starts in the same project gets the same answer. In another one,
the answer kept for that counts. Without any, the agent does not ask, as you may not
be looking: it leaves the files out and is told to say so in its reply. To have all
your repositories covered, answer once for the directory above them.

This is not a sandbox: the model can still read such a file by itself, and what
its tools do is not limited.

The login and sessions are kept in `~/.odle` (`ODLE_HOME` changes that).

### Secrets

`odle login` and sign-ins to MCP servers are saved encrypted. The key is in the
system's keychain: the login keychain of macOS, or on Linux what `secret-tool` (of
libsecret) uses. So a program that searches your files for tokens finds none. One that
runs as you can still ask the keychain for the key. Sessions are not encrypted.

Over SSH the keychain may be locked; `security unlock-keychain` opens it. Where there is
none, set this in `~/.odle/init.lua` and sign in again. Sign-ins are then in files
that only you can read:

```lua
secrets = "plain" -- the default is `keychain`
```

## Layout

- `crates/odle-core`: the agent, without any user interface
  - `agent`: the loop; front ends use only its `Command` and `Event`
  - `model`: what the agent needs from a model
  - `provider`: that, on top of [rig](https://github.com/0xPlaygrounds/rig):
    a protocol, an endpoint and a way to authenticate
  - `decision`: decision models
  - `mcp`: MCP servers and signing in to them, on top of
    [rmcp](https://github.com/modelcontextprotocol/rust-sdk)
  - `init`: running `init.lua`
  - `config`: what it and `models.lua` say about models
  - `context`: instruction files
  - `skills`: finding skills, and adding one to a prompt
  - `trust`: which projects may bring instructions and skills
  - `images`: those that the model is shown
  - `tools`: read, write, edit, glob, bash, `tmux`, `decide`, `ask`, `mcp`,
    those about the session, and `lua` to call them from a script
  - `extension`: what extensions can do, and those there are; all are compiled in
  - `settings`: the rest of `init.lua`
  - `secrets`: encrypting sign-ins, with a key in the system's keychain
  - `session`: conversations as JSON lines
- `crates/odle-cli`: the `odle` command, and in `tui` its terminal interface,
  which prints finished lines to the terminal's own scrollback, and all of them again
  when the width changes. On Linux with glibc the interface asks the allocator
  to return unused heap pages when the session goes idle.
  - `memory`: on macOS, map large buffers directly so freeing them returns the
    pages to the system between turns
- `scripts`: checks of the built program: the interface in tmux, and memory use

## License

[MIT](LICENSE)
