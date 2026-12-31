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
- `/sleep` does not work, and sessions do not sleep by themselves.
- `/reload` does not work. Close odla, run `cargo publish-local`, and go on with `odla -c`.
- Keys come one by one from the terminal, also when they are pasted. Lines that come at once
  are taken for a paste, and are not sent.
- [Panes of tmux](tmux.md) need tmux, which Windows does not have.
