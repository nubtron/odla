# Sessions and instructions

A session goes on with the model and effort of its last message, also when it is
opened with `/resume`. `--model`, `ODLA_MODEL` and `--effort` come first. When that
model cannot be used, such as without its key, odla says so and uses the default,
or for `/resume` the current one. When a session is opened, odla repaints the last 200 messages into the terminal, for scrolling back, and says how many earlier ones it left out; those stay in the session, which `/log` shows whole. `replayed_messages` in `~/.odla/init.lua` sets how many, from the next start.

A session can be open in one odla at a time, as two would each go on without what the
other adds. The lock goes with the process, so a crash leaves none behind. A session file
whose header was never written whole holds no conversation: `--continue` passes over it
to the last saved session, and a reload carrying it starts it afresh. For a session that
is open elsewhere, `/resume` and `--resume` offer to fork it, and `--continue` and
`--session` do so with `--fork`: you go on in a copy with an id of its own. `--fork` also
works when the session is not open, and [`/fork-pane`](tmux.md) forks the current one.

A plain `odla` in a tmux pane also goes on in the session the pane's last odla
was in, when that odla ended without exiting — it was killed, crashed, or tmux
closed and restored the pane — and that session is in this directory and not
open elsewhere. An odla exited in the usual way clears the way for that, and
the next one starts new.

A fork has the conversation up to then, without a reply whose calls still run. The other
session is not changed, and keeps its triggers and what it runs in the background. Both
work on the same files, which the model is told. `/resume` lists a fork by the first
prompt you gave it, so not before there is one.

An [extension](extensions.md) can name a session. `/resume` then shows the name in place of
the first prompt, also for forks made after that. What `/resume` shows is kept beside the
session file in a `.title` file, so listing sessions need not read them all; deleting it
is harmless. A session file that cannot be read is left out of the list.

Odla reads both `AGENTS.md` and `CLAUDE.md` in `~/.odla`, `~/.agents` and
`~/.claude`. In a trusted project it then reads both in each directory from the
repository's root down to the current one, followed in each by `.claude/CLAUDE.md`
and `CLAUDE.local.md`. An `AGENTS.override.md` replaces that directory's `AGENTS.md`.

Links and identical instructions count once. A line like `@AGENTS.md` or
`@~/.agents/AGENTS.md` is dropped if that file is already loaded. The rest of
`CLAUDE.md` stays. Odla doesn't open additional files through imports.

Skills are directories with a `SKILL.md`. Odla looks in `.agents/skills` then
`.claude/skills` from the current directory up to the trusted repository's root,
then in `~/.odla/skills`, `~/.agents/skills` and `~/.claude/skills`. The first
skill with a given name wins, and links to the same file count once. Odla's own
`odla-config` skill, about configuring odla, is built in after all of those, so
one of yours with that name replaces it; it is read at
`odla://skills/odla-config/SKILL.md`, which is not a file path. The model sees their names and descriptions
and reads one when a task calls for it. `/<skill> <what to do>` uses one directly;
Tab completes its name, and `/skills` lists them. One with
`disable-model-invocation: true` is only for you.

## Summing up

When fewer than 16,384 tokens of the context are left, or beyond the model's
`compact_at`, older messages are replaced with a summary; `/compact` does that at any
time. The latest 20,000 tokens or so stay as they are, except when `/compact` has to
write a new summary. The session file keeps everything, and the summary tells the model
to look up details there with [`history`](scripts.md#the-session-itself). The model can also
ask for a summary itself, with `compact`. Messages that came in after a summary was
written ahead of time, but before it is used, stay word for word after it. They are
later than it, and where they say otherwise they supersede it, in particular its
"in progress" and "next" steps — the summary says so.

The last six messages, yours and the final replies of the agent, are also never
reworded: those that are among the older ones are quoted after the summary, with about
4,000 tokens for all. A long one is quoted without its middle.

If the conversation is too long for the model that sums it up, as after a change to one
with a smaller context, that model gets long tool results without their middle, and if
need be only the later part of the conversation. The summary then says so.

To save you the wait, the summary is written ahead of time, in the background, and
used later. From 60,000 tokens on, or a quarter of the limit if that is less:

| It is written | It is used |
|---|---|
| at 85% of the limit | at the limit |
| when you are away for 5/6 of `cache_minutes` | when you are back after `cache_minutes` |
| `summarize_after` minutes after the last reply, if you set it | in any of the other cases |
| when the decision model finds the task done | when it finds that your next prompt starts another |

`/compact` also uses one that is written, if no more than the window kept aside after
its cut has come since. If more has come, `/compact` writes a new summary including
it. A second `/compact` in a row does nothing.
A summary that is not used costs a request for nothing. One that waits is kept beside
the session file, in `.summary`, so it survives `/reload`. A session that is opened again after a finished reply is judged
then, if it has no summary yet, and the time you were away goes on counting.

After `cache_minutes` without a request, the provider has forgotten the conversation,
and reading all of it again costs full price. It is set to 30 for recent OpenAI
models: what OpenAI's API promises, and a guess for a ChatGPT plan. For others it is
not known, and nothing is done about breaks until you set it; 0 turns it off.

`summarize_after` in `init.lua` is a timer of your own, for any model. It is off unless
you set it. It has to be less than [`sleep_after`](usage.md#sleeping), as a session that
sleeps writes nothing:

```lua
summarize_after = 10                       -- minutes; 0 is never
summarize_after_unknown_cache_only = true  -- not for models that have `cache_minutes`
```

With the second line, it is only for models whose `cache_minutes` is not set, or 0.

The last row needs a `decision_model`. After a reply it is sent the start of your last
five messages, the end of the reply and the start of the last 20 tool calls, and with
a summary at hand, also your next prompt, which waits up to 1.5 seconds for it.
`compact_at_checkpoints = false` in `init.lua` turns this off.

`~/.odla/compactions.jsonl` notes each judgment with its probabilities, what was
done, and how much the provider still knew after a break. It names messages of the
session files and does not repeat them, and is there to tune this by. Each
judgment also names the configured decision model and the build it reported
(`built`), since a cutoff probed on one build is not evidence about another;
`scripts/decide-log.py` summarises the log by model, build and question for
recalibrating them.

There is no approval prompt for what the model does, and no sandbox: it runs commands as you.

## Trusting a project

A project's `AGENTS.md`, `CLAUDE.md` and skills tell the model what to do. The first
time you open odla in a project that has any, it asks whether you trust the
project, before it uses them. Without trust, it works with only your own
instructions and skills. The answer is for the whole repository, or for the
current directory outside one, and you can give it for all of the directory
above. `/trust` changes it.

Answers are kept in `~/.odla/trust.json`; the closest directory's counts. An
answer covers that directory and everything under it, including a repository
nested inside a trusted one: trusting a repository also trusts any clone
inside it, such as one under `tmp/`, without asking again there. To leave
such a nested repository out, give it its own answer; being the closest,
that one counts instead. With a
prompt as argument or on stdin, odla cannot ask, and leaves those files out
unless there is an answer. `--approve` and `--no-approve` decide for one run. An
agent that odla starts in the same project gets the same answer. In another one,
the answer kept for that counts. Without any, the agent does not ask, as you may not
be looking: it leaves the files out and is told to say so in its reply. To have all
your repositories covered, answer once for the directory above them.

This is not a sandbox: the model can still read such a file by itself, and what
its tools do is not limited.

The login and sessions are kept in `~/.odla` (`ODLA_HOME` changes that).

## Changed settings

Some settings run commands, get your keys or limit what agents may do. When one of them
changes in `init.lua` or `mcp.json`, odla shows the old and new values at the next start, `/reload`
or `/model`, and asks. Until you agree, what you approved before stays in use. These are:

- in `init.lua`: `api_key_command`, `base_url`, `decisions` and `cache_in_keychain`
  of providers, `reload`, `keys` that run a `!command`, `secrets = "plain"`,
  `exclude_tools` of agents, and `pr-guard`
- in `mcp.json`: all of each server

To remove a command, or to set a limit where there was none, needs no question. The first
time, what is there counts as approved. Where odla cannot ask, as with `odla "..."` or in an
agent that another one started, it says what is not used.

**This is a warning, not a boundary.** The answers are in `~/.odla/approved.json`, with a copy
of these settings. A program that runs as you, and so the model, can write that file too, or
your `~/.zshrc`. It catches changes made by accident or without thinking of this.

odla does not read `init.lua` or `mcp.json` at all if another user owns them or can write to
them or to their directory, as ssh does for its own files: `chmod go-w` sets that right.

## Secrets

If a Codex model says ChatGPT sign-in is required, use `/login`, or run `odla login` in a
shell, then `/retry`. `/login` opens the page and shows the code to enter there; Esc cancels.
With it you can also change to another account: this session goes on with the new one at once.

The ChatGPT sign-in and those to MCP servers are saved encrypted. The key is in the
system's keychain: the login keychain of macOS, or on Linux what `secret-tool` (of
libsecret) uses. So a program that searches your files for tokens finds none. One that
runs as you can still ask the keychain for the key. Sessions are not encrypted.

Over SSH the keychain may be locked; `security unlock-keychain` opens it. Where there is
none, set this in `~/.odla/init.lua` and sign in again. Sign-ins are then in files
that only you can read:

```lua
secrets = "plain" -- the default is `keychain`
```

Sessions themselves are not encrypted. The [`redact`](extensions.md) extension,
when set, keeps secrets out of a session by hiding them in tool results before
they are saved; without it, a token a command prints is part of the session.
