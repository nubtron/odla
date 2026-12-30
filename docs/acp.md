# odla as an ACP agent

Clients that speak the [Agent Client Protocol](https://agentclientprotocol.com) —
Zed, JetBrains IDEs, and [bb](https://getbb.app) — can drive odla over stdio:

```sh
odla acp
```

The client spawns that command and talks JSON-RPC to it: `initialize`,
`session/new`, `session/prompt` with streamed `session/update`s (text,
thinking, and tool calls with their results), `session/cancel`,
`session/set_model`, and `session/load`, which replays the session's history
before answering. Sessions are odla's own: the session id is the one
`/resume` knows, the model and effort come from `~/.odla/init.lua` (or
`--model`/`--effort`, where the client passes them), and tools, MCP servers
from `~/.odla/mcp.json`, skills and instructions all work as in the terminal.
Sign in once with `odla login`, or set the provider's `<PROVIDER>_API_KEY`,
as usual: ACP has no sign-in of its own here.

Two choices to know about. A session the client starts is trusted, as with
`--approve`: the client launched odla in your project, so the project's
instructions and skills are of that project. And odla runs its tools without
asking, in the terminal and here alike, so there are no permission prompts;
anything that does ask the user a question is turned away.

Not supported, and not advertised: image or audio prompts, client-provided
MCP servers and client filesystem or terminal delegation (odla's servers are
its own), and steering a prompt that is already running — a second prompt on
a working session is refused as busy, and the client can send it again when
the turn ends.

## In bb

bb's ACP provider takes user-configured agents as a `customAgents` setting
(a JSON array). For odla:

```json
[{"id": "odla", "displayName": "Odla", "command": "odla", "args": ["acp"]}]
```

Add `"env": {"ODLA_MODEL": "codex/<model>"}` if another model than the
default should start. Threads then run on odla like on any other provider,
with the model picker taking odla's `selectable_models`.

## In Zed and JetBrains IDEs

```json
{
  "agent_servers": {
    "Odla": {"type": "custom", "command": "odla", "args": ["acp"]}
  }
}
```

JetBrains IDEs read the same `agent_servers`, without `type`, from `~/.jetbrains/acp.json`.
