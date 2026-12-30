# MCP servers and scouts

## MCP servers

They go in `~/.odla/mcp.json`, in the format of other clients, so entries can be
copied. Odla reads only that file, never one in a project, as an entry can run
any program.

```json
{
  "mcpServers": {
    "jira": {"url": "https://mcp.atlassian.com/v1/mcp/authv2", "description": "Issues and wiki pages"},
    "slack": {
      "url": "https://mcp.slack.com/mcp", "idleMinutes": 60,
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

When a server is new or changed, odla [asks](sessions.md#changed-settings) before it uses that.

`odla mcp` tries them all. `odla mcp login <server>` signs in, in the browser.
`/mcp` (or `/mc` then Tab or Enter) lists them, to search as you type, like /model:
what each is for, where it is, and whether it needs a sign-in or is running, those
that need a sign-in first. A coloured dot at the left of each says how it stands
in this session: green filled when it is running, yellow filled when it waits for
a sign-in, red filled when its last start failed, and empty when it has not
started yet. Enter on one signs in or out, lists its tools while it
runs, or shows its details, including why its last start failed; `/mcp <server>`
opens the same for one server, and
`/mcp login <server>` signs in without the list, also within a session. If the browser is on
another computer, paste the address that it ends at. Sign-ins are kept
[encrypted](sessions.md#secrets) in `~/.odla/mcp-auth`, are shared by all odlas, and renew
themselves. When a server refuses a renewal, that sign-in is forgotten instead, so
`/mcp` offers **Sign in** again rather than saying you are signed in.

Do not write keys into `mcp.json`. `${NAME}` stands for an environment variable, and a
value that starts with `!` for what a command prints, such as `op read` above, or the
keychain of macOS:

```sh
security add-generic-password -a "$USER" -s brave -w     # asks for the key
```

It is then `"!security find-generic-password -s brave -w"`.

What a command prints is kept in memory, never in a file, until odla ends or
reloads. So one that asks you, as `op read` may, does so once, also when a server
starts again. Scouts and other agents get it from the odla that started them. If a
server does not start with a value that was kept, the command runs again. A command
that prints nothing within three minutes is stopped, so one that hangs does not hold
its lock — and everyone waiting for it — for ever.

Atlassian lets odla register itself, as does Datadog, whose sign-in page
is at another address and whose answer carries no `iss`; such an answer is
accepted, and one with a wrong `iss` still is not. Slack and Google take only
an app that you or an administrator registered, with
`http://127.0.0.1:<callbackPort>/callback` as its
redirect address (`callbackUrl` sets another). `scope` limits what odla may do.

A server starts when one of its tools is first used, and stops after ten minutes
without use. A server sets its own time with `idleMinutes` in its entry, in minutes:
`0` is never, while the session is open. `mcp_idle_after` in `~/.odla/init.lua` sets
it for all of them:

```lua
mcp_idle_after = 60 -- minutes; 0 is never
```

### One broker for a local server

Odlas of the same build share a broker for each local (`command`) server:
the first odla that wants one starts a small `__mcp-broker` process beside
itself, and every odla of that build, with the same `mcp.json` and working
directory, calls the one server through it instead of starting its own
copy. A server program can take more memory than odla itself, so one copy
for many odlas is the saving; its idle time counts from the last use by any
of them. The broker is keyed by a hash of the odla executable, so odlas of
different builds never share one and never need a protocol in common: each
build has its own broker while it runs. Remote (`url`) servers connect
directly, as before.

The broker stops the servers and exits when the last odla using it ends or
sleeps, as a closing odla would. If no broker can be started or reached,
the odla connects directly. Set `ODLA_NO_MCP_BROKER=1` in the environment
to never use one.

The model sees only the names and descriptions of servers, and looks
their tools up:

```lua
print(mcp.help("ours", "find a page about something"))
for _, page in ipairs(mcp.ours.search{query = "holidays"}.data.pages) do print(page.title) end
```

A server with up to 40 tools lists them all. A larger one says what its tools are
about, and `mcp.help` finds the ten that best fit a task, or those about one word.
With a [decision model](models.md#a-decision-model), that is what judges them: the task and
the names and descriptions of the server's tools are sent to its provider. Without
one, or when it fails, the search goes by the words of the task, which finds much
less.

Nothing asks before a tool is used, whatever it does: hide those that the model
should not have, or leave them out of `scope`. Resources, prompts and the old SSE
transport are not supported.

## Which agents get a server

Every [type of agent](agents.md) gets a server, unless the server excludes it. An odla
without a type, such as your own, is `main`:

```json
{
  "mcpServers": {
    "brave": {
      "excludeAgents": ["main"],
      "description": "Web search",
      "command": "npx", "args": ["-y", "@brave/brave-search-mcp-server@2.2.0"],
      "env": {"BRAVE_API_KEY": "!op read op://vault/brave/key"}
    },
    "gmail": {"excludeAgents": ["scout"], "url": "https://mcp.example.com/mcp"}
  }
}
```

A new server reaches scouts too, which read pages that strangers wrote: exclude `scout`
from those with something private. A server that excludes a type that does not exist is
for nobody, and odla says so at the start. `"scout": true`, from before there were other
types, is the same as excluding `main`.

An odla sees only the names and descriptions of the servers that others have, and never
starts them. `/mcp` marks them, such as `not for main`, and puts them last; `odla mcp` tries them and
`odla mcp login` signs in.

An agent that another started asks that one for what a server's `!` command prints, so the
user is asked once. The other serves it only for a server that the asker's type gets, and
only commands that are in `mcp.json` that way; it runs nothing else it is sent.

## Scouts

A scout is an odla with a small model that finds something out and reports the facts:
where things are and how they connect in a codebase, or what sources on the web say.
The searching fills its context, not yours. In tmux, the model always gets `scout(task)`;
servers that only scouts have are named in its description. Several can run at once, for
separate questions. An agent can start scouts too, and gets their reports itself. What
`init.lua` sets for `agents.scout` goes over the built-in scout, field by field.

The model can ask a scout or another agent more with `agent_send`. It still knows what
it found, also after its pane was closed, and its answer comes back like the first.

A scout uses the model with the [role](models.md#roles) `scout`. It reads your instruction
files, but no skills. It gets no tools to edit files or to start agents. That is not a
sandbox: it still has `bash`, and is only told to change nothing.

`odla --agent scout "when was tmux 3.6 released?"` does the same from a shell.
