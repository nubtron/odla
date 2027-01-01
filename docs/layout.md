# Layout of the code

- `crates/odla-core`: the agent, without any user interface
  - `agent`: the loop; front ends use only its `Command` and `Event`
  - `model`: what the agent needs from a model
  - `provider`: that, on top of [rig](https://github.com/0xPlaygrounds/rig):
    a protocol, an endpoint and a way to authenticate
  - `decision`: decision models
  - `mcp`: MCP servers and signing in to them, on top of
    [rmcp](https://github.com/modelcontextprotocol/rust-sdk)
  - `init`: running `init.lua`
  - `config`: what it and `models.lua` say about models and types of agents
  - `context`: instruction files
  - `skills`: finding skills, and adding one to a prompt
  - `approval`: settings that wait for the user to agree to them
  - `trust`: which projects may bring instructions and skills
  - `images`: those that the model is shown
  - `duration`: how long something took, written as the two largest units
  - `tools`: read, write, edit, glob, bash, `decide`, `ask`, `mcp`, dialogs of scripts (`ui`),
    those about the session, and `run_parallel` to call them from scripts
  - `extension`: compiled-in extensions, shared pane workflows, and the terminal adapter interface
    - `agents`: messages between open odlas, and in `claims` what each one works on
    - `triggers`: `state` sets and shows them, `tend` is the task of one, `look` runs its
      script, `describe` puts it in words, and `tools` are those of the model
  - `settings`: the rest of `init.lua`
  - `secrets`: encrypting sign-ins, with a key in the system's keychain
  - `session`: conversations as JSON lines
  - `sleep`: the open files that an idle odla leaves to `odla-ghost` and gets back
- `crates/odla-cli`: the `odla` command, and in `tui` its terminal interface,
  which prints finished lines to the terminal's own scrollback, and all of them again
  when the width changes. On Linux with glibc the interface asks the allocator
  to return unused heap pages when the session goes idle.
  - `memory`: on macOS, map large buffers directly so freeing them returns the
    pages to the system between turns, and start odla again at once with
    `MallocSpaceEfficient` set, which does the same for small ones
  - `tui/run`: the loop of the interface. What it holds is `App`, in `tui/mod.rs`, whose
    methods are in `open` (sessions, models and servers), `conversation` (what is printed
    for good), `draw` (what is below that), `events` (what the agent does), `input` (what
    the user types) and `commands` (those with a slash)
  - `tui/raw`: the modes of the terminal, and reading what is typed
  - `tui/logo`: the logo at the start of a new session
  - `tui/look`: the colors of the conversation
  - `tui/picture`: a PNG of a dialog, for the model to see its colors
  - `acp`: the Agent Client Protocol front end (`odla acp`), for clients such as Zed and bb
  - `bin/odla-ghost`: a program of its own that waits in the place of an idle odla, and
    becomes odla again. It uses only the standard library and libc, to stay at 1 MB
  - `tests/checks`: tests that run the built program in a terminal, or in a tmux of
    their own, against a server that stands in for a provider
- `scripts`: the slots to work in, memory use, and what decision models answered

## CI

GitHub Actions runs Clippy and the workspace tests on Linux for pushes to
`main` and pull requests targeting `main`. PRs can reuse the compiled dependency
cache from `main`; only pushes to `main` save it.
