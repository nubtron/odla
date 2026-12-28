# Installing and reloading

## Installing the current checkout

In the directory of odle, the one with `crates`, run:

```sh
cargo publish-local
```

This builds the current checkout in release mode and replaces the installed
`odle` (usually `~/.cargo/bin/odle`). Make sure Cargo's bin directory is on
your `PATH`; `command -v odle` shows what your shell will run. This is a local
install, not a crates.io publish. Plain `cargo build --release` does not replace
the installed binary.

## In a larger repository

odle can be in any directory of another repository. Add it with `git subtree`, from the
root of that repository, so that it can get updates; a plain copy works too, without those:

```sh
git subtree add --squash --prefix tools/odle https://github.com/nubtron/odle.git main
```

Then run all commands of these pages in that directory:

```sh
scripts/subtree.sh pull                 # merge the updates of odle
scripts/subtree.sh push fix/something   # push your changes to it, to open a pull request
```

With `--squash`, each update is one commit and a merge. Without it, the repository gets all
of odle's history too; `pull` goes on in the way that you added it.

`push` sends only the commits that change odle, and of those only that part, but with their
whole messages and authors.

To exchange changes with a fork of odle instead, name it in a file `.odle-subtrees` at the
root of the repository, and commit that. Each copy of odle can have its own:

```ini
[subtree "tools/odle"]
    remote = https://github.com/me/odle.git
```

- **Merge updates with a merge commit.** Git finds the last update by its commits, so if a
  pull request with one is squashed or rebased, a later `pull` can fail or conflict.
- **Mention it in the `AGENTS.md` at the root**, such as "Before changing `tools/odle`, read
  `tools/odle/AGENTS.md`": agents started at the root do not load that one.

`/reload` finds the directory by itself. A slot of `scripts/slot.sh` is a worktree of the
whole repository, and `take` prints the path of odle in it. The main branch is that of
`origin`, or the one set with `git config odle.main <branch>`. If five worktrees are too many, run
`git config odle.slotCount <number>`. Such settings are only for your clone.

If a `Cargo.toml` above it has a `[workspace]` whose `members` match directories of odle,
add odle's to its `exclude`: odle is a workspace of its own.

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

### Another checkout or build

`reload` in `~/.odle/init.lua` changes where the new odle comes from. It is read at each
reload, so a change needs no restart:

```lua
reload.from = "~/repos/my-odle"
reload.command = "git pull --ff-only >&2 && scripts/my-build.sh"
```

- `from` is the directory of odle to use, as when the original one was moved. `ODLE_RELOAD_FROM`,
  set before launching Odle, goes before it. Only point them at code you trust: Cargo can
  run build scripts from that checkout.
- `command` runs in a shell in that directory instead of Cargo, for all of the above. The
  last line it prints has to be the path of the new `odle`, from that directory or
  absolute. `ODLE_RELOAD` is `quick` for `/reload-quick`, else `release`. If it fails, Odle
  shows what it wrote to stderr, or else to stdout, and stays open. It cannot ask you
  anything, and Esc stops all that it started. It also has to put `odle-ghost` beside
  `odle`, or sessions cannot sleep.

Both are [asked about](sessions.md#changed-settings) once when they change.

When to reload, and what is kept, cannot be set: `/reload all` counts on every session
doing the same.
