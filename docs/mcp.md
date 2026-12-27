# MCP servers and scouts

## MCP servers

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
[encrypted](sessions.md#secrets) in `~/.odle/mcp-auth`, are shared by all odles, and renew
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
With a [decision model](models.md#a-decision-model), that is what judges them: the task and
the names and descriptions of the server's tools are sent to its provider. Without
one, or when it fails, the search goes by the words of the task, which finds much
less.

Nothing asks before a tool is used, whatever it does: hide those that the model
should not have, or leave them out of `scope`. Resources, prompts and the old SSE
transport are not supported.

## Scouts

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

A scout uses the model with the [role](models.md#roles) `scout`. It reads your instruction
files, but no skills, and has none of your other servers. It gets no tools to edit
files or to start agents. That is not a sandbox: it still has `bash`, and is only
told to change nothing.

`odle --scout "when was tmux 3.6 released?"` does the same from a shell. A scout
lists such a server in `/mcp` like any other, and other sessions mark it `scouts
only`; `odle mcp` tries it and `odle mcp login` signs in.
