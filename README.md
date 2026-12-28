# odle

A small coding agent for the terminal, made to use little memory when many sessions
are open at once.

It uses code mode: instead of calling tools one by one, the model writes
[Lua scripts](docs/scripts.md) that combine calls and filter their results, so that only
what it needs ends up in the context.

It is meant to be forked: keep your own [extensions](docs/extensions.md), in Rust, in
`crates/odle-core/src/extension/local`. odle itself never changes that directory, so you
can merge its updates without conflicts there.

It is named after the Odle, the peaks above Ortisei in the Dolomites. The name means
"needles" in Ladin: many thin ones, side by side.

```sh
cargo publish-local            # build this checkout and install it as `odle`
odle login                     # sign in to Codex with a ChatGPT account
odle                           # interactive
odle "fix the tests"           # do one thing and exit
odle -i "fix the tests"        # interactive, starting with this
odle -c                        # continue the last session here
odle -r                        # choose a session to continue
```

For other providers, set `<PROVIDER>_API_KEY` and pass `--model <provider>/<model>`.

**There is no approval prompt or sandbox: the model runs commands as you.**

In the interactive prompt, **Enter** sends, also to steer the agent while it works,
and **Alt+Enter** queues a follow-up. **Esc** stops the work, **Ctrl+L** picks a
model, **Shift+Tab** changes how much it thinks, and `/help` lists the commands.

Settings are in `~/.odle/init.lua`: copy [`init.lua.example`](init.lua.example) there to
start with. MCP servers are in `~/.odle/mcp.json`. Sessions and sign-ins are kept in
`~/.odle`, too.

## Documentation

- [Using odle](docs/usage.md): keys, commands, the session tree, long calls
- [Installing and reloading](docs/installing.md): `/reload` while developing odle
- [Models](docs/models.md): `init.lua`, providers, roles, effort, decision models
- [Sessions and instructions](docs/sessions.md): `AGENTS.md`, skills, summing up, trust, secrets
- [Scripts and tools](docs/scripts.md): code mode in Lua, `history` and `ask`, images
- [odle in tmux](docs/tmux.md): commands and other agents in panes
- [Types of agents](docs/agents.md): scouts, your own, leaving out tools
- [Extensions](docs/extensions.md): triggers, messages between agents, `pr-guard`, your own
- [MCP servers and scouts](docs/mcp.md): setting them up, signing in, looking things up
- [Layout of the code](docs/layout.md)

## License

[MIT](LICENSE)
