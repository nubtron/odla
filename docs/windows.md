# Windows

odla runs on Windows without WSL. In WSL it is as on Linux, and this page does not apply.

- **[Git for Windows](https://git-scm.com/downloads/win)** is needed: commands run in its
  Bash, also those in `init.lua` and `mcp.json`. In Lua scripts, `os.execute` and
  `io.popen` use `cmd.exe`, as Lua does there.
- To build odla, [NASM](https://www.nasm.us) has to be on the `PATH`, besides Rust with
  the MSVC tools.
- Keys and sign-ins are kept in the Credential Manager, where macOS has the keychain.

What differs:

- A command that reaches its time limit stops with all that it started, also with `&`.
  Elsewhere what was started with `&` goes on.
- There is no `/sleep`, and sessions do not sleep by themselves. `odla-ghost.exe`, which
  Cargo installs too, does nothing.
- [`/reload`](installing.md#reloading-while-developing-odla) starts the new odla beside the
  one that the shell started, which waits until the end and takes about 2 MB. There are
  never more than these two.
- A program that runs cannot be overwritten, so `/reload` renames the installed one to
  `odla-old-<number>.exe`. A later reload removes it, once no session runs it. The same
  goes for `reload.command`: it can write to where odla is installed.
- Keys come one by one from the terminal, also when they are pasted. Lines that come at once
  are taken for a paste, and are not sent.
- [Panes of tmux](tmux.md) need tmux, which Windows does not have.
