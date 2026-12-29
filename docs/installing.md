# Installing and reloading

## Installing the current checkout

In the directory of odla, the one with `crates`, run:

```sh
cargo publish-local
```

This builds the current checkout in release mode and replaces the installed
`odla` (usually `~/.cargo/bin/odla`). Make sure Cargo's bin directory is on
your `PATH`; `command -v odla` shows what your shell will run. This is a local
install, not a crates.io publish. Plain `cargo build --release` does not replace
the installed binary.

## Upgrading from Odle

Odla keeps its settings, sessions, triggers and sign-ins in `~/.odla`. If only
`~/.odle` exists, Odla uses it until you move it. `ODLA_HOME` overrides the
location; the old `ODLE_HOME` also works if `ODLA_HOME` is unset.

1. Install `odla` and `odla-ghost` from a trusted checkout as above. Update any
   scripts and custom `reload.command` to use the new commands and paths.
2. Let work finish, record the session IDs shown by `/agents`, and quit every
   open Odle or Odla session, including sleeping ones. Back up `~/.odle`, then
   move it to `~/.odla` if the destination does not already exist. Don't merge
   two state directories blindly. Update any absolute paths in settings or
   trigger scripts that refer to the old location.
3. From each session's working directory, use `odla --session <id>` to open the
   exact conversation, or `odla --resume` to pick one. The key for existing sign-ins is
   copied to the new keychain entry when needed; no sign-in files are rewritten.
   Remove the old binaries only after verifying that your sessions work.

If you only want to switch binaries, first leave the old state in place. Start
Odla with the same state directory and run `/reload-quick all` from it. Avoid
running `/reload all` from Odle: its builder looks for the old executable name.

## In a larger repository

odla can be in any directory of another repository. Add it with `git subtree`, from the
root of that repository, so that it can get updates; a plain copy works too, without those:

```sh
git subtree add --squash --prefix tools/odla https://github.com/nubtron/odla.git main
```

Then run all commands of these pages in that directory:

```sh
scripts/subtree.sh pull                 # merge the updates of odla
scripts/subtree.sh push fix/something   # push your changes to it, to open a pull request
```

With `--squash`, each update is one commit and a merge. Without it, the repository gets all
of odla's history too; `pull` goes on in the way that you added it.

`push` sends only the commits that change odla, and of those only that part, but with their
whole messages and authors.

To exchange changes with a fork of odla instead, name it in a file `.odla-subtrees` at the
root of the repository, and commit that. Each copy of odla can have its own:

```ini
[subtree "tools/odla"]
    remote = https://github.com/me/odla.git
```

- **Merge updates with a merge commit.** Git finds the last update by its commits, so if a
  pull request with one is squashed or rebased, a later `pull` can fail or conflict.
- **Mention it in the `AGENTS.md` at the root**, such as "Before changing `tools/odla`, read
  `tools/odla/AGENTS.md`": agents started at the root do not load that one.

`/reload` finds the directory by itself. A slot of `scripts/slot.sh` is a worktree of the
whole repository, and `take` prints the path of odla in it. The main branch is that of
`origin`, or the one set with `git config odla.main <branch>`. If five worktrees are too many, run
`git config odla.slotCount <number>`. Such settings are only for your clone.

If a `Cargo.toml` above it has a `[workspace]` whose `members` match directories of odla,
add odla's to its `exclude`: odla is a workspace of its own.

## Reloading while developing Odla

Build and run Odla from your checkout without replacing the installed binary:

```sh
cargo build --release
target/release/odla
```

Type `/reload` to rebuild and install from the checkout that built
the running binary, even when your session is in another directory. It includes
uncommitted changes and updates the same Cargo-installed binary as
`cargo publish-local`. On success, Odla says `Reloaded Odla.` and resumes the same
session in the same terminal with the current model and thinking effort, without
printing the history again. If Cargo fails, Odla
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

Both also install `odla-ghost`, which a [sleeping](usage.md#sleeping) session needs. If it
is missing after a reload, as when the odla before did not know it, the new odla builds
and installs it at once.

Type `/reload`, `/effort` or `/jobs` and a space and it offers what each
takes — `all` and `force`, the model's effort levels with the one in use
marked, or `stop` for the number that follows; Tab completes the one marked,
as it does a command name.

`/reload all` or `/reload-quick all` builds once and then reloads all open sessions,
each into the same conversation. One that works, or has a draft or an open list,
does so once it is free, and one that sleeps wakes up for it. A stashed prompt is not waited for: it is in the editor
after. This reaches the sessions that `/agents` lists, so not those
that turned `agents` off or run an Odla from before it.

In an interactive session, you can also ask Odla to reload itself. The model
can call `reload()` in Lua (or the `reload` tool in separate mode). It runs the
same `/reload` flow, or `/reload-quick` with `quick` set to true, after the turn,
any queued work and background work finish. If you have an unsent or stashed draft,
Odla skips that reload rather than interrupting you. To reload with a draft, stash it with
Ctrl+S and type `/reload`: it is there again after.

### Another checkout or build

`reload` in `~/.odla/init.lua` changes where the new odla comes from. It is read at each
reload, so a change needs no restart:

```lua
reload.from = "~/repos/my-odla"
reload.command = "git pull --ff-only >&2 && scripts/my-build.sh"
```

- `from` is the directory of odla to use, as when the original one was moved. `ODLA_RELOAD_FROM`,
  set before launching Odla, goes before it. Only point them at code you trust: Cargo can
  run build scripts from that checkout.
- `command` runs in a shell in that directory instead of Cargo, for all of the above. The
  last line it prints has to be the path of the new `odla`, from that directory or
  absolute. `ODLA_RELOAD` is `quick` for `/reload-quick`, else `release`. If it fails, Odla
  shows what it wrote to stderr, or else to stdout, and stays open. It cannot ask you
  anything, and Esc stops all that it started. It also has to put `odla-ghost` beside
  `odla`, or sessions cannot sleep.

Both are [asked about](sessions.md#changed-settings) once when they change.

When to reload, and what is kept, cannot be set: `/reload all` counts on every session
doing the same.
