# Types of agents

The model can start other agents in [tmux](tmux.md). `agent` is one like itself. Others
have a type, with a prompt, a model and tools of their own. `scout` is built in; set up
more in `~/.odla/init.lua`:

```lua
agents.reviewer = {
  about = "Review a change and report what is wrong with it.",
  model = "worker",
  prompt = "You review changes. Report only what is wrong, with file and line.",
  exclude_tools = {"write", "edit", "bash"},
}
```

The model then has `reviewer(task)`. Like `agent`, it opens a pane that you can follow,
and the last reply comes by itself. `odla --agent reviewer "..."` does the same from a
shell. An agent that has a type starts no others.

In the chat it was started from, its call shows the task and the model it runs on, and
what it opened when results are shown. When it reports, that comes back in the same
chat as a report: the sentence it was told with, and its reply under it when results are
shown, or always when it failed. While it works it is in the tree above the prompt
(see [tmux](tmux.md)). `when_done(pane, prompt)` wakes the agent that started it
with that prompt, then the report, when the pane reports, without blocking it
meanwhile. `agent_stop(pane)` closes a pane it started, with no report; its
session can be opened again with `agent_send`.

With `cwd`, it works in another directory, such as a worktree, with the instructions and
skills from there if you [trust](sessions.md#trusting-a-project) that project. Unlike
`agent`, it cannot start with a copy of the conversation (`fork`): with another prompt or
model, all of that would be read again at full price, and a scout would have it at hand
while it reads the pages of strangers.

- `about` tells the model that can start it what it is for. It has to be there.
- `model` is `provider/model` or a [role](models.md#roles). If not set, it is that of the
  odla that starts it.
- `prompt` replaces the start of the system prompt. Your instruction files still follow.
- `skills = false` leaves out the skills.
- `exclude_tools` are the tools that it does not get. A name that odla does not know is
  an error.

An agent started by another also gets `ask_user` (see [usage](usage.md)); leave it
out with `exclude_tools` for one that should only report back, as the built-in
`scout` does.

What you set for `scout` goes over what is built in, field by field.

MCP servers go to every type, unless one says otherwise with
[`excludeAgents`](mcp.md#which-agents-get-a-server).

## Appending to the system prompt

`odla --append-system-prompt @role.md "..."` appends text to the system prompt, after the
project's instructions and skills, with or without a type of agent. `@FILE` takes the text
from that file; without `@` it is the text itself (`@@` for a text that starts with `@`).
Give the flag more than once to append more than one text, in the order given. It is text
the caller passed, so leaving out the project's instructions with `--no-approve` leaves
this in. It is kept across `/reload` and a fork of the session. Agents that this odla
starts do not get it: they get their type's `prompt`, or their task as their first prompt.

## Leaving out tools

`odla --exclude-tools write,edit,bash` starts an odla without these tools, whatever its
type. They are never offered, also those of extensions. It is for this odla only: an
agent that it starts has the tools of its own type, so exclude `agent` too if that matters.

Without `bash`, there is also no `pane_run` and no `trigger`, which run commands, and the
model gets [each tool by itself](scripts.md) instead of scripts, as a script can write files and load
C code. Without `write` and `edit` but with `bash`, scripts stay: a command could
change files anyway, so tell such an agent not to in its `prompt`.

Without `mcp`, there is no `trigger` either, as it can look with a server.

This is not a sandbox. MCP servers do what they do, and `agent_send` can ask another
agent for something: exclude `mcp` and `agent_send` if that matters.
