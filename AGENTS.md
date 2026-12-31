# Working on odla

odla is a small coding agent in Rust. `README.md` says what it does, and
`docs/layout.md` how the code is laid out. You may well be running in odla while
you change it.

## What matters

- **Memory.** Many sessions are open at once, so what an idle one holds counts.
  Load things when they are needed and drop them after; keep large data out of
  long-lived structs. rig's catalog takes 8 MB, so a second process reads it.
- **Small.** Prefer less code and few dependencies. Say why when adding one.
- **Greenfield, before 1.0.** Do not preserve backwards compatibility: prefer a
  clean break over shims or dual support, and drop superseded formats, APIs and
  settings rather than carrying them. Revisit only at 1.0.
- **No rebuild for settings.** What differs per model belongs in `models.lua`, and
  the settings of the user and of extensions in `~/.odla/init.lua`.
- **Extensions for what not everyone needs.** See `crates/odla-core/src/extension`.
  They run on the thread of the interface, so they must never block it.
- **Let the model use what it knows.** In Lua scripts, standard Lua should work as
  usual; explain in the tool's description only what is ours.
- `odla-core` has no user interface: front ends use only `Command` and `Event`.

## How pi does it

odla follows [pi](https://github.com/earendil-works/pi) in much of its behaviour.
Look in its source, in a checkout of your own, before designing something pi already
has. In `packages/`:

- `coding-agent/src/core`: sessions, compaction, skills, models, keys and tools
- `coding-agent/docs`: what users see; `coding-agent/src/modes`: the interface
- `agent/src`: the agent loop; `ai/src`: providers; `codemode`: scripts as tools

Take the behaviour, not the size: see "What matters".

## Where to work

Paths and commands here are from the directory of this file, which may be inside a larger
repository. Several sessions work here at once, so make changes in a slot, a worktree that is
kept between tasks, not in the main checkout. It starts with the dependencies built:

```sh
scripts/slot.sh take feat/something   # prints the path of the slot to work in
scripts/slot.sh free slot-1           # your own, once its branch is in main
scripts/slot.sh                       # which are taken, and by what
scripts/slot.sh check                 # exit 0 when a slot can be taken
```

Free a slot when you are done: a build takes about 2 GB, and a free slot none.
To keep the slots on another drive, create a folder there and, before the first `take`,
run `git config odla.slots <folder>`; it holds for that clone only. So does
`git config odla.slotCount <number>`, for another number of slots than 5.
When none is free, say so rather than add a worktree or free someone else's. To
wait instead, set a trigger with `wait_for` = `scripts/slot.sh check`, `only_if`
= 'always' and a prompt naming the branch to take; if that take fails because
another agent was first, set the trigger again.
`/reload` builds the checkout that the running binary came from, and a slot soon
has another branch: install only from the main checkout.

## Checks

Do not make release builds (`cargo build --release`, `cargo publish-local`): they
take minutes, more when several sessions build at once. They are for `/reload`,
and for when the user asks for a release. The debug build is enough for the
tests: after an edit it takes seconds on a fast machine, the first in a slot
longer.

If linking takes seconds on Linux, install mold and set it in `~/.cargo/config.toml` of
that machine, not here, as builds fail where it is missing. All Rust projects there then
use it, and `RUSTFLAGS` in the environment turns it off:

```toml
[target.x86_64-unknown-linux-gnu]   # or aarch64-
rustflags = ["-Clink-arg=-fuse-ld=mold"]
```

When asked to reload, only reload: call `reload` at once, without running tests
or clippy first. The build of the reload shows whether it compiles.

While you edit, run only clippy: it compiles nothing to machine code and links
nothing, which is what takes long on some machines. Then run these once, before
saying that a change is done:

```sh
cargo clippy --all-targets --message-format=short   # no warnings
cargo test
```

Only this needs an optimised build, with the profile of `/reload-quick`:

```sh
cargo build --profile quick
scripts/measure-memory.sh target/quick/odla   # when memory may change; its limits are
                                                # loose, so compare with the same profile
```

Clippy gives all warnings at once, one per line in that format. Read the whole list,
without `head` or `tail`, fix everything on it, and only then run it again. Errors can
hide those of the crates that depend on the broken one, so then a second list may come.

The tests in `crates/odla-cli/tests/checks` run the built program: each has a home, a
terminal and a mock server of its own, and uses no quota. Name a part to run only that:

```sh
cargo test -p odla --test checks                      # all of them, in seconds
cargo test -p odla --test checks mcp::                # or acp, agents, builds (/reload), chat (the
                                                      # interface), extensions, once (`odla "..."`),
                                                      # panes (tmux), sleep, trust
```

One that fails shows what its terminal had. In a new one, wait for what should appear
(`shows`, `until`, `idle`) rather than sleep, and have the mock wait (`release`) for what
is to happen during a reply. `agents` and `panes` need tmux. Do not send prompts to a real
model from a test or script without asking.

`bash` in `odla "..."` stops after 120 seconds unless it is given a longer `timeout`;
the first build in a new worktree may need one.

## Rules

- Test changes with the binaries in `target`. Do not run `cargo install` unless
  asked: the installed `odla` is what is used to work on this repository.
- Commit a change in the slot once it is done and the checks pass, without asking.
  First read `git status` and the diff, to commit only what belongs to the change:
  no work of others, stray files or secrets.
- Wait for the user's confirmation before merging into `main` and pushing that: say
  what the change does and how the checks went, and ask. A confirmation is for that
  change only. Look at what else the push would send, too.
- A commit is one change that builds and passes the tests, with a message like
  those in `git log`.
- Update the page in `docs/` when behaviour changes. Keep `README.md` short: a start,
  and links to those pages.
- Comments say why, or what is not obvious, in plain words.
