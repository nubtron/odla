# Installing and reloading

## Installing the current checkout

From the repository root, run:

```sh
cargo publish-local
```

This builds the current checkout in release mode and replaces the installed
`odle` (usually `~/.cargo/bin/odle`). Make sure Cargo's bin directory is on
your `PATH`; `command -v odle` shows what your shell will run. This is a local
install, not a crates.io publish. Plain `cargo build --release` does not replace
the installed binary.

## Reloading while developing Odle

Build and run Odle from your checkout without replacing the installed binary:

```sh
cargo build --release
target/release/odle
```

Type `/reload` to rebuild and install from the checkout that built
the running binary, even when your session is in another directory. It includes
uncommitted changes and updates the same Cargo-installed binary as
`cargo publish-local`. On success, Odle says `Reloaded Odle.` and resumes the same
session in the same terminal with the current model and thinking effort. If Cargo fails, Odle
shows the diagnostics and stays open. While Cargo runs, a spinner and elapsed
time replace the input bar. Press Esc to cancel.

A reload waits until nothing would be lost: no turn, `!` command, open list or
background work of an extension. A draft goes along. It waits before the build, so
that this does not take up half of an edit, and again after it, in case a trigger or
another agent started a turn meanwhile. While it waits for the build, Esc cancels
it and leaves the work running. `/reload force` stops the turn or command instead of
waiting, and drops background work when it restarts. It is for this session only.

`/reload-quick` does the same, also with `all` or `force`, but with the `quick`
profile in `Cargo.toml`: optimised for less, so the binary is larger, but rebuilt in
seconds after an edit. It replaces the installed binary too; `/reload` puts a full
release build back.

Both also install `odle-ghost`, which a [sleeping](usage.md#sleeping) session needs. If it
is missing after a reload, as when the odle before did not know it, the new odle builds
and installs it at once.

`/reload all` or `/reload-quick all` builds once and then reloads all open sessions,
each into the same conversation. One that works, or has a draft or an open list,
does so once it is free, and one that sleeps wakes up for it. A stashed prompt is not waited for: it is in the editor
after. This reaches the sessions that `/agents` lists, so not those
that turned `agents` off or run an Odle from before it.

In an interactive session, you can also ask Odle to reload itself. The model
can call `reload()` in Lua (or the `reload` tool in separate mode). It runs the
same `/reload` flow, or `/reload-quick` with `quick` set to true, after the turn,
any queued work and background work finish. If you have an unsent or stashed draft,
Odle skips that reload rather than interrupting you. To reload with a draft, stash it with
Ctrl+S and type `/reload`: it is there again after.

Set `ODLE_RELOAD_FROM` before launching Odle to use a different checkout,
or if the original checkout was moved or is unavailable. Only point it at
code you trust: Cargo can run build scripts from that checkout.
