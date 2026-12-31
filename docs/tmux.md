# odla in tmux

Odla runs in a plain terminal. The built-in [terminal adapter](extensions.md#terminal-adapters)
for tmux enables pane features when Odla starts inside a live tmux pane and can run
`tmux`. The setting below turns the adapter off in `~/.odla/init.lua`.

```lua
extensions.tmux = false
```

With the adapter active, the model gets `pane_run` and, with the
[`agents` extension](extensions.md), `agent`, [scouts](mcp.md#scouts) once set up,
and your own [types of agents](agents.md).

- `pane_run` starts a command in a pane, for servers and long builds. The model does
  not wait: when the command ends, it is told the exit code and the output, during
  other work or as a new turn. The panes are in a window named `<this window>/jobs`.
  They go on when odla stops or exits, and what ended meanwhile is told when the
  session is open again. You can type into them. Other panes in that window keep
  their place. A pane closes when its command ends, and what was printed is no longer in
  it. If you close it before, nothing is told.
- What a command prints goes to the pane and to a file in `~/.odla/jobs`, with the exit
  code, until the model is told. If the session is never opened again, that is removed
  after 30 days, once that tmux is gone. A program that draws on the whole screen
  leaves little of use there.
- An agent's pane is closed by the odla that started it, half a minute after
  its reply was collected, the same while it stays in the tree below, unless
  you are looking at it or wrote to the agent yourself since; once that odla
  is gone, its pane is closed anyway. If you close one, it is opened again when
  the model [asks it more](extensions.md). `/close-agents` closes this odla's
  reported agent panes at once, those you are not looking at. `/focus-agent %7`
  focuses one agent's pane, by the id its launch returned. Agents go in the
  same `<this window>/jobs` window as commands.
- `agent` gives a task to another odla in a pane, where you can follow and steer it. Its
  last reply reaches its parent [by itself](extensions.md), once the agents that it started are done.
  If something else that it started still runs, the reply says so, and another follows.
  An agent that is quit before that is told too. It has the model and effort its
  parent's session was opened with, and starts no agents like itself, only those with a [type](agents.md).
  With `cwd`, it works in another directory, such as another repository, and uses the
  instructions and skills from there besides your own, if you
  [trust](sessions.md#trusting-a-project) that project.
  With `fork`, it starts with a copy of the conversation so far, for work that needs
  much of it, such as a second look. The copy is a session of its own. In the same
  directory and with the same model, most of it comes from the provider's cache.

`odla "..."` has no later turn to be told anything in. There, `pane_wait` waits for a
pane and returns its output and exit code, or the reply of the agent in it.

While agents work, a tree above the prompt shows them, each below the one
that started it, with its pane, its status, for how long, its latest activity
with the call it runs, and its task. An agent that finished stays in the tree
for half a minute after its reply was collected, so its end can still be seen:

```
├─ agent %5 working for 2m 05s (reading files · read src/parser.rs) · Port the parser to the new API
│  └─ scout %7 working for 12s (searching · web_search tmux 3.6 release date) · When was tmux 3.6 released?
└─ scout %6 starting for 1s · Which crates read EXIF data?
```

The tree asks the socket of each working pane once per refresh for its current
`Who` snapshot. The optional `activity` field is a phase, and `doing` the call
it runs in a few words, as it is named everywhere else: its tool and its first
argument, shortened. It clears when that turn ends. An unavailable or older
peer still shows its tmux status. Activity is only for the display: it is not
saved or sent to the model. The final `Report` still reaches the parent as
before, and is printed in its chat as a report, with the model it ran on.

`/fork-pane` opens a [fork](sessions.md) of the session in a new pane of the same window,
also while the agent works, and goes there. It has the same model and effort. It is
yours, not an agent of this one: nothing is reported, and the pane closes when you quit.

`/diff` shows the uncommitted changes in a popup, and `/log` the whole session with
all that the tools returned; `q` closes it. The agent goes on meanwhile.

For status bars, sidebars and tmux-resurrect, odla sets options on its pane:

- `@pi_agent_status`: `ready`, `working`, or `done-unseen` when it finished out of
  view. The name is that of pi's extension, so that the same tools show both.
- `@odla_result`: `done <session file>` or `failed <error>` after each turn
- `@odla_topic`: what the session is about, in a line, when the `topic`
  extension supplied one (off with `extensions.topic = false`)
- `@odla_session_resurrect_v1`: the session to reopen, in base64url of JSON
