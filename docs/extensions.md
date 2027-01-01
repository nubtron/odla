# Extensions

These are parts of odla that can be turned off, or set up in
`~/.odla/init.lua`:

```lua
extensions.triggers = {every = 60, sure_no = 0.25, judging = 30, judged = 100}
-- `extensions.triggers = false` turns it off
extensions.agents = {limit = 50}   -- messages; see below
-- extensions.tmux = false       -- turn off the tmux integration
extensions["pr-guard"] = {allowed = {"me/my-project"}} -- off unless set; see below
extensions["worktree-guard"] = true -- off unless set; see below
extensions["provider-colors"] = {openrouter = "#a277d6"} -- colour of a provider's models; see below
-- extensions["pane-names"] = false     -- bare pane ids, as before; see below
extensions.recap = {after = 300, role = "flash"} -- seconds until a summary below the prompt; see below
```

A mistake in one of these turns off only the extension it is about, and is shown at the start
(`pr-guard` stays on, and refuses all).

A panic in an extension's hook is caught, so it cannot take down the turn or the calls
that follow it. The user is told once per extension what crashed and where, and that
hook is skipped for the rest of that call, while the other extensions are still asked.
A crash while looking at a call (`tool_call`, and `user_command` for `!`) refuses the
call instead, so a crashed guard cannot let through what it was to refuse; the model is
told what crashed. A tool that crashes for its own reasons says so the same way, in
`[The call crashed: …]`, with the panic's message and place. Work an extension starts
with `host.spawn` is not held to this: a panic there ends only that work.

- `triggers` tell the model at a time or when something happens outside, without spending
  turns on looking. Ask for them in plain words: "every weekday at 9, sum up my open
  PRs", "tell me when CI is done", "handle new comments on PR 42". The model sets one of
  three kinds with `trigger`:
  - `at`: once, or on a schedule in the five fields of cron, in local time,
    or in another timezone if you name one, such as "weekdays at 9, Rome time"
  - `wait_for`: when a script exits with 0. 1 is "not yet", and other codes a failure.
    `within` gives up after that many seconds without it, and `again` goes on after it fired.
    The model sees what the first look printed, as many commands exit with 1 on errors too.
    A failure that only exits 1 would look like still waiting, so `fail_for` is required with it:
    a second script, looked at only while the first is not there, whose exit 0 ends the wait as a
    failure with what it printed — or `never: <why it cannot fail>`, which is shown with the trigger.
    Both scripts get `$ODLA_WAITING`, the seconds waited so far, so `fail_for` can also end a wait
    that has gone stale (`test $ODLA_WAITING -gt 1800`): checking the thing waited for cannot fail
    one that never comes.
  - `watch`: when a script prints lines that it did not print before. Exit 1 is a failed
    look, and it goes on looking; another exit code ends it, with what it printed told
    once (`os.exit(2)` in Lua). `within` gives up after that many seconds without a new line.

  A slow script of either kind may set its own `timeout`: how long one look may take,
  instead of the session's `check_timeout` (for example, a network call that takes over a minute).

  A `watch` can also be in Lua, to look with an [MCP server](mcp.md) without the model:

  ```lua
  for _, item in ipairs(mcp.tracker.search{query = "is:open"}.data.items) do
    print(item.id, item.title)
  end
  ```

  Ask for it in the same way: "tell me when the tracker has a new issue". Its calls use the
  session's connection and sign-in, and extensions such as `pr-guard` see them. Each look
  starts anew, without globals of the last one. A server that is looked at more often than
  its idle time (ten minutes, unless `idleMinutes` or `mcp_idle_after` sets it; see
  [MCP servers](mcp.md)) does not stop.

  `allow` says who may reach the model through a `watch`: "do what I ask for in #ops, but
  only if the message is mine". The script prints one JSON object for each line, and `allow`
  is Lua that sees it as `event`:

  ```lua
  trigger("ops", {
    lua = true,
    watch = [[
      for _, m in ipairs(mcp.slack.history{channel = "C123"}.data.messages) do
        print(json.encode{user = m.user, ts = m.ts, text = m.text})
      end
    ]],
    allow = [[ return event.user == "U123" ]],
    prompt = "Do what the message asks for",
  })
  ```

  Only `true` lets a line through. What is not a JSON object, or makes the rule fail, is
  dropped, and you get a note the first time. It comes before `only_if`, so a decision
  model does not see the rest either. Neither the model nor the journal gets what was
  refused, or what a script printed that failed: `/triggers` only counts it. A `panel` does
  see it, as it is for you. The rule has the same small Lua as `keep` below, without tools.

  You are asked before the model changes such a rule or its script, or deletes the trigger.
  This is against a model that was talked into something, and no boundary: it can still set
  a trigger with another name, or read the channel itself if it has a tool for that. Leave
  out such tools, or say in the prompt not to, if that matters.

  `only_if` filters each new line of a `watch`, or everything `wait_for` printed on each
  look, with how long it has been there. With a [decision model](models.md#a-decision-model)
  set, give a filter or use `only_if = "always"` to let the script decide what matters.
  A string asks one yes/no question. A table can define both criteria and override the
  cutoff for that trigger:

  ```lua
  only_if = {
    ask = "Does this comment ask for a code change?",
    yes = "An unresolved request to change the code",
    no = "A status update, thanks, or a request that was already addressed",
    sure_no = 0.4,
  }
  ```

  A single question drops an event only when its probability of yes is **below** `sure_no`
  (default `0.25`). To combine several judgments, write a Lua condition in place:

  ```lua
  only_if = {
    questions = {
      change = "Does this comment ask for a code change?",
      failure = {ask = "Does it report a failing check?", yes = "A check is still failing", no = "No outstanding failure"},
    },
    keep = [[ return scores.change >= 0.45 or scores.failure >= 0.25 ]],
  }
  ```

  Questions are asked together for each event, one judgment each; an `ask`, `yes` or
  `no` may also be a table of named parts, as in [decision models](models.md#a-decision-model).
  `keep` returns `true` to keep it or `false`
  to drop it. It sees `event` (the text), `there_for` (elapsed seconds for `wait_for`, otherwise
  `nil`), and `scores` (probability of yes by question name). It has a fresh, bounded Lua VM
  with basic functions and `math`, `table`, and `utf8`, but no tools, file access or network.
  Omit `questions` to run a deterministic condition without a decision model. The cutoffs in
  the examples are illustrative; use your own events to choose them.

  `judging` (default 30 seconds) and `judged` (default 100 events) limit filtering per look.
  Set defaults in `extensions.triggers`, or override them on an individual trigger alongside
  `only_if`. A timeout, error or event over the cap is reported rather than silently dropped;
  for `wait_for` output previously rejected, it takes three looks without a result. A Lua
  filter with an unjudged event reports it instead of running the trigger's command.
  `/triggers` shows the effective limits, and `/triggers log` explains rejections. The
  journal keeps the questions, scores, rule and the build that judged them, where the
  provider reported one -- a cutoff is only as portable as the build it was chosen on. Events sent to a decision model go to
  its provider; a filter is not protection against misleading text.

  Instead of a turn, one can `run` a command; the model is told if it fails.

  Triggers belong to the session and fire while it is open in the interface. They
  survive `/reload`, and closing and resuming the session; `/new` leaves them with the
  old one. A time that was missed, also while the computer slept, fires once when it is
  back. During other work, the model is told with its next request, and does not finish
  a [long call](usage.md#long-calls) first. Esc drops what waits. If a turn that a trigger
  started fails, as when the provider is down, the model is told again after 1, 5 and 15
  minutes.

  Those of the session are shown above the prompt: what each waits for or its next time,
  what the last look got, and what it is for. With a `panel` the model draws more than that
  line: the state of each check, a trend, or whatever fits. It is Lua that runs after each look,
  without a turn, like a `run_parallel` script: the same Lua, standard library, tools and
  permissions, including `dialog` and `panel`. It returns a
  [view](scripts.md#dialogs-panels-and-charts), or gives one to `panel(key, view)`, and has
  `output`, `phase`, `why`, `name`, `now` and a small `state` to remember things in. Its tool
  calls go through the extensions' hooks as a script's do, and the user does not see them in the
  conversation. How a `wait_for` ended stays in view, big and green or red with an exclamation mark,
  until your next message, also when odla slept or was closed meanwhile; `/triggers delete`
  with its name takes it away. Without a `panel`, or if that fails, odla shows the end itself.
  With `quiet` the model is not told at all: "show me the CI of PR 42, no need to say anything".

  `/triggers` lists them in full, and
  `/triggers pause`, `resume`, `run` or `delete` with a name change one; `pause` and
  `resume` without a name are for all. What was due by then comes when it goes on. `/triggers log` shows what happened. It is kept
  in a journal next to the session's file, ending in `.triggers`.

  Scripts look every 30 seconds (`every`) for at most a minute (`check_timeout`, unless the
  trigger sets its own `timeout`), and a command may `run` for an hour (`run_timeout`). After
  triggers told the model 20 things within an hour (`limit`) all are paused, as one can set
  itself off. There is no
  sandbox: what a script prints, such as a stranger's comment, goes to a model that can
  run commands.

- `continuations` can suggest a one-shot trigger before the agent goes idle. For
  example, after the agent pushes a CI change, the first run may still be pending.
  In an ordinary interactive session with `trigger` available and a
  [decision model](models.md#a-decision-model) set, the extension can ask it whether
  the reply leaves a result pending and whether an external event could help. It
  asks at most once per user prompt after tool use, and skips the check while an
  odla background job already has a result to report later. A slow or unavailable
  decision model does not stop the turn.

  The configured provider sees bounded excerpts of the user prompt and assistant
  reply, plus active trigger names, but not raw tool arguments or output. The
  session records the suggestion if there is one. The main model chooses whether
  to set a trigger; the extension does not set one or run commands. Set
  `extensions.continuations = false` in `init.lua` to stop these automatic checks.

- `loop-guard` stops a model that runs scripts that do nothing, such as `print('starting')`,
  instead of what it says it does. From the second such reply in a row on, the model is told
  that nothing happened and how to call what it has. The fifth ends the turn, and you are told
  why. It goes by the text of the scripts, without another model: only those that print or
  return nothing but constants count. `extensions["loop-guard"] = false` turns it off.

- `exit` gives the model an `exit` tool that closes this odla, as `/quit` does, once the calls
  of that reply have their results and the session has them: the resume command is printed,
  and no further reply is made. Its description tells the model to use it only when the work
  is done and it was asked to exit when done, with its final answer in the same reply; prompts
  queued meanwhile are lost and background jobs end with odla. A scout does not get it, and
  there is no such tool in `odla "..."` or over ACP, where closing down is the client's to ask
  for. `extensions.exit = false` turns it off.

- [`tmux`](tmux.md) is the built-in terminal adapter. In a usable tmux pane it
  enables Odla's shared pane jobs, agent launches, popups, and session restoration.

- `topic` says what this session is about on its terminal pane, in a line, so
  that a sidebar or status bar can tell one session from another by more than
  its command. It is the name the session was given, or else its first prompt
  shortened, and it goes away when the session is left. A terminal adapter
  records it — in tmux as `@odla_topic` (see [tmux](tmux.md)). Set a model
  role to have the label reworded by a model instead, at the session's cost:
  `extensions.topic = {role = "flash"}`. The name or first prompt, bounded, is
  sent to that model. Turning it off may leave a stale label until the session
  is left. Set `extensions.topic = false` in `init.lua` to turn it off.

- `recap` shows a summary of this session below the prompt: what was asked for, what is done or in progress, and what is left. It is made by the `flash` role's model (set `role` to another) when its timer runs out — five minutes (`after`, in seconds) after the session opens or a prompt is typed, and again after a later prompt once that timer has fired — or at once with `/recap`, for which `alt+r` is suggested as a key. The cost is the session's. The timer stops when the session sleeps and starts again when it wakes. The panel shows its age — in seconds while it is under a minute old, and without seconds after that — and the summary in Markdown as written: the model is asked for at most 300 characters in all, counting spaces and markup, so the whole summary fits the panel and is shown whole. While the agent is working the panel is taken away; it comes back when the agent is idle. `/recap off` takes the panel away, and a timer that finds the session unchanged since the panel was made makes nothing. The summary is made from the conversation on its current branch, with tool results cut down. `after = 0` means only `/recap` makes one, and `extensions.recap = false` turns the extension off.

- `agents` lets open odlas send each other messages in any terminal. `agents` and
  `/agents` list them, and `agent_send` writes to one by its session ID, its pane if available, or
  as `parent`. With a [terminal adapter](#terminal-adapters), a message to a closed
  child opens it in a new pane with its conversation, model, and directory. A message reaches the other with its next request, or starts a new turn,
  and is marked as not from you. With `delivery = "followUp"` it waits until the other is
  done with its work. An agent that odla started reports to its parent after
  each turn. The model can send 20 messages (`limit`) until you say something, so that
  two agents do not go on for ever. Messages are not kept: one that waits is lost when
  its receiver ends, changes the session or is stopped with Esc. They go through a
  socket for each odla in `~/.odla/run`, which only you can use. It works on macOS and
  Linux, WSL included, between odlas with the same `ODLA_HOME`. The list shows when
  an odla is waiting for its user. It shows the kind of prompt, not its contents.
  During startup trust or settings approval it can be listed, but cannot take messages yet.

  With `claim`, the model says what it is about to work on, so that no other open session
  does the same. It is told when one has claimed it already, in whatever words: the
  [decision model](models.md#a-decision-model) compares the new claim with those of the other
  sessions, which sends them and their directories to its provider. Without one, or if it
  does not answer, the claims of the others are shown to the model, which compares them
  itself. Only the same text is refused without asking either. A `trigger` can have a `claim`
  too, for what it looks after: it is not set if another session has that, and its claim
  ends with it. A session has one claim besides those of its triggers. It goes when the
  model releases it, when another replaces it, or with `/claim release`; `/claim` shows it, and
  `/agents` those of the others. A session that is closed claims nothing, and has its claims
  again once it is opened. Claims are an agreement, not a lock: nothing stops a model that
  does not ask, and you can have it go on `anyway`. Agents that odla started cannot `claim`,
  as they work on what their parent has claimed.

- `pr-guard` keeps pull requests to the repositories in `allowed`. The model opens them
  with `create_pull_request`, which runs `gh`. For any other repository, a dialog shows
  what would be opened where, and you allow it once or deny it, with a reason if you
  like. Commands that open a pull request, and anything that makes a repository or a
  fork, are refused. With a mistake in its settings, or in `init.lua` as a whole, it
  refuses all pull requests. It goes by the text of a call, against accidents: a
  command put together from pieces, or in a file that is run, gets past it. What you run with `!` is up to you.

- `worktree-guard` is for sessions that start in one checkout and work in another
  [worktree](https://git-scm.com/docs/git-worktree) of it. It is off unless set:
  `extensions["worktree-guard"] = true`. Once the model has changed a file in another
  worktree of the same repository, `write` and `edit` with a relative path in the session's
  own checkout are refused, as they are mostly a `write` that should have been that of
  `workspace(dir)`. The model is told so, and can still change its own checkout with an
  absolute path. It sees only `write` and `edit`, not what `bash` or Lua's `io` change, and
  starts anew when the session is opened again, as after `/reload`.

  To keep a checkout for merging and building, and have all work done in other worktrees of
  it, name it in `protect`:

  ```lua
  extensions["worktree-guard"] = {
    protect = {"~/repos/my-project"},
    instead = "Take a slot with `scripts/slot.sh take <branch>`, and use `workspace(dir)`.",
  }
  ```

  Any `write` and `edit` there is then refused, by absolute path too, and so are commands that
  leave its default branch, such as `git switch feat/x`, `git checkout -b x` or
  `gh pr checkout 5`. The default is the branch of `origin/HEAD`, or else `main` and `master`.
  The model is told `instead`; without it, to use `git worktree add`. Going back to the
  default branch, `git merge`, `git pull` and `git checkout -- <file>` are allowed, and so is
  all work in the other worktrees. This goes by the text of a command, against accidents: it
  does not see other changes of files by `bash`, as with `sed -i`, nor what a script or Lua's
  `os.execute` does. What you run with `!` is up to you.

- `provider-colors` colours each provider's models alike in the status bar and
  in `/model`, so that the same model from two providers can be told apart:
  Ember from OpenRouter is not Ember from OpenCode Go. Codex, OpenAI,
  OpenRouter and OpenCode Go are picked by hand; any other provider gets a
  colour from a palette by its name, the same in every session. Set one by
  hand with a colour like `"#a277d6"`, as above, or turn it off with
  `extensions["provider-colors"] = false` for the plain blue every model had.
  A colour that is not like that turns only this extension off.

- `pane-names` gives each terminal pane a human-readable name, such as what
  runs there, the kind and task of the agent in it, or what its session is
  about, where a bare id such as `%113` would mean little. An agent pane is
  named by its task's first line — the agent tools ask for a task to begin
  with one short line naming it for a person — and a name cut for length
  stops at a word end, never in the middle of a word. It looks a pane up
  only when something shown mentions its id, keeps a name after its pane
  closes, and gets those of this session's closed job panes back from their
  records, so that an old reply still says which pane it meant. The id stays
  beside the name, and is what commands keep using. Without a terminal
  workspace there are no panes to name.

- `redact` hides secrets in tool results before the model sees them, so they
  reach neither the provider nor the session file. It is off unless set:
  `extensions.redact = true`, or a table with `values`, literal strings that
  are never shown. The values of secret-looking environment variables the
  session started with are hidden too, as are known token shapes (such as
  `sk-...` and `ghp_...`), the value of a keyword assignment such as
  `api_key = ...`, a `Bearer` token, a password in a URL, and a private key
  block. What a Lua script gets from its own calls is not changed, so a
  script can use a secret without printing it. It is not a sandbox: a
  script can encode a secret to get it past the scan. `extensions.redact = false`
  turns it off. Another extension can add patterns of its own at
  `session_start`, through `host.extension::<Redact>()` (see
  `crates/odla-core/src/extension/redact.rs`): `add_literals` for strings that
  are never shown and `add_prefixes` for token prefixes with a shortest
  length. The patterns then apply process-wide, and are a no-op while
  `redact` itself is not set. An extension that builds a result of its own
  can run the same hiding over it with `redact.scrub(output, host)`.

To add one, implement `Extension` in a module of `crates/odla-core/src/extension`
and add it to the list there. In a fork, use the directory `local` there, which odla
itself never changes, so that merges have no conflicts. It is made by a function that gets a
`Loader`: its settings, whether the session goes on between prompts, and with `agent` the
[type of agent](agents.md) that this odla is, such as `scout`. It can offer tools and commands, see what the agent
does, change or block calls, work in the background, and give the agent something to do:
`host.wake(text)` at its next step, `host.queue(text)` once its work is done. `Event::Used`
tells it the tokens and cost of every call of a model, with what the call was for,
also of those that an extension makes with `host.model(role)` or `host.decision_model()`.

`before_settle` sees the last reply to a user prompt before the agent goes idle.
Return text to give the agent one more step, or `None` to leave it alone. The
first suggestion wins and its reply is not checked again. New input or Esc
cancels the hook; keep any checks short so an ordinary reply can end promptly.

To see where tokens go, `model_called` gets each request as it is sent: the system prompt,
the tools and all messages, with what the call is for, the model's price and its context
window. `model_replied` gets the whole reply with its usage, or the error. Both have the same
`id`, as several calls can run at once; each retry has its own, and a call that is stopped has
no end. Questions to a decision model only come as `Event::Used`. The provider counts tokens
only for a request as a whole, so what a part of it took is an estimate by its length.
`context::load` and `skills::load` give the instruction files and skills that are in the
system prompt.

With `keys` it can suggest a key for a command, as `("alt+r", "/recap")`, in the form that
[`init.lua`](usage.md#keys) has. The user can set that key to something else or turn it
off, and choose another for the command. If odla or an extension before it uses the key
already, that stays.

What it shows is data, a `View` of `crates/odla-core/src/view.rs`: styled lines, code,
Markdown and labelled fields. The interface draws it, so an extension needs no change
there. A report card is `View::card(title, back, rows)` of `Field::new(label, value)`
rows: the interface sets each value beside its label, hanging under its start when
it wraps, stacks the label above it in a narrow pane, fills `back` to the edge of
the pane, and cuts whole rows when a panel has no room left, saying how many lines
went. `Chart::new(kind, series)` is a line, scatter, bar or spark chart: the interface
fits it to the width, and draws one with axes lower where a panel has less room.
`host.panel(key, place, view)` keeps one above or below the prompt until
`close_panel(key)`, such as a summary or the state of a monitor. Spinners and the
time since something started move by themselves.
`provider_color(provider)` in the trait says the colour a provider's models are shown in, such as in the status bar and `/model`; the first extension to give one wins, and `host.provider_color(provider)` asks them all. `provider-colors` is one such extension, and `host.extension::<ProviderColors>()` gives it to another extension. `pane_name(pane)` in the trait says a human-readable name for a terminal pane, such as `%5`; the first extension to give one wins, and `host.pane_name(pane)` asks them all. The interface shows it beside the id in the agents tree, in what opening a pane shows, and in shown replies, where core puts it after the id, so that no extension has to rewrite a reply to name a pane. `pane_names(panes)` in the trait gathers the names of the given panes now, for when the interface is about to show an id; `pane-names` does this from the workspace's panes, on demand for the ids mentioned, and remembers what it finds. The interface asks `pane_name` while it draws, so that must be quick.
`host.status(line)` puts a few words in the status bar, and `host.title(title)` names the
terminal's window or tab. `host.name_session(name)` names the session in `/resume`, for good
or until it is changed; `None` goes back to the first prompt. A `Span` can be a `link` to a web page, in terminals that
support that; tmux passes it on with `set -as terminal-features ",*:hyperlinks"`.

`host.state()` gives what the session uses now: its model and effort, the size of its
context and from where on that is summed up, what it cost, and whether the project is
trusted. It is a copy to read: changing it changes nothing. `host.cwd()` is its working
directory. `host.set_model(name)` changes the model, to a `provider/model` or a
[role](models.md#roles), once the work in progress is done. Wait for it with `.await` in a
command or in `host.spawn`, not in a tool, which is part of that work. Then `host.wake`
reaches the new model, and an error says why there is none, as always in `odla "..."`.
`host.end_turn(reason)`, in `tool_call` or `tool_result`, ends the turn as failed once the
running calls have their results, which the model sees with the next prompt.
In `tool_call`, `host.in_script()` says whether a Lua script made the call, not
the model itself.

`session::entries(path)` reads the file of a session, also one that is open, for reports on
it: `host.session()` gives the path of the current one, and `Session::list(cwd)` those of a
directory. It goes through the messages and summaries of all branches one by one, with the
time, the model, what the provider counted and which entry came before. `current` is
`false` on a branch that was left. Calls that made no message, such as `ask`, come as
`Spent`, without a time. To add up costs over several sessions, leave out what is `copied`:
a fork has it from another session. Read it in `tokio::task::spawn_blocking`, as a long
session takes a while.

`host.extension::<T>()` gives another extension by its type, to use what it offers, or
`None` when it is off. `Agents` lists the other odlas that are open with `peers()`, and
`send(host, to, text, delivery)` writes to one like `agent_send`, and also opens again an
agent that the session started and that was closed. The other is told which extension it
is from. The model's `limit` does not count these: an extension can send 1000 messages an
hour, which only stops one that is in a loop. `peers()` asks each odla, so do not call it
all the time. `Peer::waiting` is the kind of open user prompt, if any, independent of
`Peer::working`: a tool can be waiting mid-turn. `send` reports the status seen just
before sending, not whether the user has since answered.

`Triggers`, in `extension::triggers`, is another: `set(host, name, spec)` sets a trigger, so
that an extension that wakes the model at a time or for something outside needs no journal,
limit or list of its own. It is called `extension:name`, and is otherwise like one that the
model set: it can only prompt the model or run a command, and you and the model can pause
or delete it. Set triggers at `session_start` in `host.spawn`, since `set` checks the
script before returning. It returns `Some(Outset)` for a new or replaced trigger: a
watch's initial line count, a wait's first-look summary, or a time trigger's next
scheduled time. With the same `spec`, it returns `None` and does not run the script
again. A one-shot trigger that already fired is gone and is set anew.

`remove(host, name)` takes away one of the extension's own triggers. `list()` gives all
of the session's triggers, with `Info::looked` holding the optional timestamp and brief
summary from `/triggers`. This is the latest background look, separate from the first
look returned by `set`. It is not persisted and is cleared when the trigger is paused
or replaced. The trigger itself stays in the session when its extension is turned off.

Extensions use `Spec::only_if` with `OnlyIf::Plain`,
`OnlyIf::Question` (which can override `sure_no`), or `OnlyIf::Lua`. Set `Spec::judging`
and `Spec::judged` to override the configured defaults for that trigger, or leave them
`None` to inherit the user's settings.

`host.call_mcp(server, tool, arguments)` calls a tool of one of the session's
[MCP servers](mcp.md), over the connection that the model's calls use, so an extension
needs no server process or sign-in of its own. Other extensions see such a call and can
block it, like one of the model; the user does not see it. `host.mcp_tools(server)` lists
the tools with what they say about themselves, such as whether they only read. Both start
the server if it does not run, which can take a minute. In `tool_call` and `tool_result`
only `mcp_tools` works, as a call there would be looked at in turn. Servers only for scouts
are not among these, except in a scout. `host.hold_mcp(server, seconds)` keeps a server
that runs running for so many seconds from now, instead of after its idle time; `0`
undoes a hold. Neither it nor `host.stop_mcp(server)` starts one: `stop_mcp` stops it
now if nothing is using it, and the next tool call starts it again.

An extension can also carry a sign-in to an MCP server, for a browser that is
not on this computer. When the user signs in, `mcp_sign_in(sign_in, host)` is
asked once, with the server's name and the page to open. One that takes
`sign_in.answer()` — to hand the page to a helper by a browser elsewhere, say,
and take back the address it ends at — races the listener on this computer and
the user's own paste, and the first answer odla accepts ends the sign-in. Send
the address whole or from the path; the path and query are enough. The first
extension to take it wins, and if none does, nothing changes. It is for
compiled-in extensions, and the carrying itself must be spawned, never waited for.

`host.set_env(env)` changes the environment of all commands of the session, also in terminal
panes and with `!`, such as to use a project's virtual environment. `user_command` can
refuse what the user runs with `!`.

`host.when_left(work)` does something once the session is left, such as to write down what
is not saved yet: at an exit, `/new`, `/resume` or `/reload`, or on going elsewhere in the
tree, but not when only the model changes. It has a second. An exit and a reload wait for it.
Its counterpart is `session_start`. After a change of the model, `agent_replaced` comes
instead: what `host.wake` or `host.queue` gave the last agent may be lost.

Use `host.observe(work)` for a session observer that can be dropped during sleep.
If the observed work needs the session to stay awake, return an error explaining
why from `before_sleep`. `foreground_idle` runs once the front end has processed
a turn and has no prompts left to send. For a prompt sent to the model,
`wake_preview` can choose what text to show in the terminal.

## Terminal adapters

By default Odla tries enabled local adapters in order, followed by tmux. Set
`terminal_workspace` in `~/.odla/init.lua` to `"auto"` for that behavior, a
registered name such as `"tmux"` to use only that adapter, or `"none"` to turn
off workspace features. Use Lua's `os.getenv` to read an override for each launch.

~~~lua
terminal_workspace = os.getenv("ODLA_TERMINAL_WORKSPACE") or "auto"
~~~

With this setting, `ODLA_TERMINAL_WORKSPACE=none odla` opens Odla without a
workspace. Sessions, `bash`, and agent messaging still work. A named adapter
must be enabled and able to reach the current pane. `extensions.tmux = false`
disables tmux specifically.

`host.terminal_workspace()` gives an extension the active adapter, or `None`
when Odla has no workspace. The `extension::terminal::TerminalWorkspace` trait
lets it open, inspect, and close panes. An adapter may map a pane to a tab or
another terminal surface. Check `can_capture()` for command output and
`can_show_popup()` for popups. Record what a session is about with
`PaneChange::Topic`; clearing its pane takes the topic away.

For a terminal such as Warp or cmux, implement `TerminalWorkspace` in a module under
`crates/odla-core/src/extension/local/` and register its detector in
`local::TERMINAL_WORKSPACES` as `("name", module::detect)`. The detector receives
the settings and returns an adapter when it can reach the current pane.
`extensions.name = false` disables that adapter.

Use stable pane IDs within a terminal instance and make the panes, ownership
and status updates visible to other Odla processes in that instance. Odla uses
those operations for `/fork-pane`, agent launches, reporting and cleanup.
`pane_run` needs output capture, and `/diff` and `/log` need popups.

A tool that passes text to a shell declares those argument names with
`Tool::shell_arguments`. Odla excludes those tools when `bash` is excluded, and
`pr-guard` checks their shell arguments.

A tool says with `show` how its calls look, and can give its result a `view`, as `edit`
does with what it changed. `tool_result` can set that for the tools of others, too.

`show_reply` changes how a reply looks, such as to make `owner/repo#123` a clickable
Markdown link. It gets the whole saved assistant message's text as Markdown and returns
other Markdown, or `None` to leave it alone. Until the message is saved, the terminal shows
an untransformed preview. A stopped reply that was not saved is shown as-is. The session,
the model and `/reply` keep the original, and `odla "..."` prints that.

`ShownReply::id` is the same entry id live and on replay. `has_tool_calls` distinguishes
a reply that asks to run tools from one that just answers. On replay, `replay_before` holds
the preceding messages on the selected branch, including those too old to show. It is
`None` live. If an extension follows the conversation in `on_event` and needs context
at a particular reply, it can record that context by id when it sees `Event::Reply`.
`host.session()` already refers to the session being shown. The interface waits for this
hook, so don't read the session file or make network calls from it.

`host.ask(view, choices)` asks the user for one of some choices. For anything else,
`host.dialog()` gives an extension the place of the prompt and all keys, until it
drops it: it shows a `View`, waits for the next input, and shows another. `Input::Mouse { kind, x, y }` is mouse input (`MouseKind` says whether it is a press, release, drag, move or scroll, and with which button), 0-based columns and
rows from the top-left of the dialog as drawn; the mouse is captured while a dialog is open, and a front end
without one never sends it. `dialog.shown()` is what a front end last drew of it (`lines`, `clipped_rows`, `clipped_cols`), reported as `Input::Shown`, which `next()` never delivers; a front end that never reports one leaves it `None`. In
`crates/odla-core/src/dialog.rs` are buttons, lists, a text field and a canvas for
diagrams to use there. Ctrl+C always closes a dialog, and `odla "..."` has nobody to
ask, so an extension must know what to do without an answer. `Input::Cancelled` is
the user closing one with Ctrl+C, `Input::Closed` there being nobody to ask (or the
front end being gone): `host.dialog()` is `None` only for the second, and a dialog
closed before it was drawn is `Some` but already ended, which `closed_by_user()`
and `next()` say. Where it matters, tell the model which it was. Use `host.dialog_for(reason)`
to report a more specific reason to other odlas, such as `WaitReason::Approval`. Keys count only after a
short pause in typing, so that what is meant for the prompt does not answer.

Every extension sees in `on_event` when a dialog opens and closes, whichever asked:
`Event::Dialog` with `Step::Open` and `Step::Close`, and `Step::Parked` when the user puts
one aside or comes back to it, which `dialog.let_park()` allows. With `Event::Prompt` and `Event::Idle`,
one can tell another program whether odla works, is done or needs you. What you open
yourself, such as `/model`, is not a dialog.

When a call waits for something outside the terminal, such as an approval in a chat
channel, hold `host.waiting("approval in #ops")` meanwhile, in `tool_call` or a tool.
The call still becomes a [job](usage.md#long-calls), so that you and the model can go on,
but the model and `/jobs` are told what it waits for, and its spinner stands still.

`host.calls()` lists the calls that run now, those in a script and jobs included: what each
is, since when, the number of its job, and for `bash` the last 8 KiB that it printed, how
much that was in all and when the last of it came. So an extension can look from time to
time, in `host.spawn_idle`, whether a command waits for input or is stuck, and tell the
model with `host.wake(text)`. `call.stop(why)` stops one, and tells the model which
extension did and why; a script gets an error from its call, and can go on.
`Event::BecameJob` says that the model no longer waits for a call, and `Event::ToolEnd`
that it ended.
