# Triggers

- Status: steps 1 and 2 are built, in `crates/odla-core/src/extension/triggers`. 2026-12-27.
- It replaced the extension `monitor`.

A trigger is "when X, if Y, do Z", attached to a session. It lets odla react to a
time or to something outside, without the model looking for it and without anyone typing.

```yaml
name: pr-comments
watch: "a script that lists the comments of PR 42, one per line"
every: 120
only_if: "Does this comment ask for a change to the code?"
prompt: "Address the new comments"
```

## Decided

- **It belongs to a session.** It runs while that session is open in an odla, and is
  kept on disk, so it survives `/reload` and closing and resuming. No launchd, no daemon.
  `/new` leaves the session, so its triggers wait until it is resumed.
- **The model sets it up** when asked in plain words, with a tool `trigger`. `/triggers`
  lists, pauses, runs and deletes them, and the status shows the next one.
- **Triggers do not expire.** They stay visible instead.
- **No confirmation.** It can do nothing that the session cannot do already.
- **No workflow language.** For several steps, the agent sets the next trigger at each
  step. The conversation holds the plan.

## When

| Kind | Fires | For |
| --- | --- | --- |
| `at` | once at a time, or on a schedule; local time | weekdays at 9, in an hour |
| `wait_for` | when a script begins to succeed. Exit 1 is "not yet" | CI is finished, the disk is nearly full |
| `watch` | when a script prints lines that it did not print before | comments, issues, errors in a log |
| `listen` | on each line of a command that keeps running | later, when there is a use for it |

- `wait_for` is what `monitor` was. It fires once and ends, or with `again` each time it
  becomes true again. Another exit code ends it, and the agent is told at once.
- `wait_for` looks once when it is made, for up to 5 seconds, and the agent sees what was
  printed. `gh` exits with 1 also without a network or a login, and that would look like
  "not yet" for ever. `/triggers` shows the last line of the last look for the same reason.
- `watch` takes its first look when it is made, as what is known already, so nothing fires
  for old lines and a mistake in the script shows at once. Exit 1 is a failed look, not
  "nothing there": `gh` exits with 1 when the network is down, and that must not make
  every old comment look new afterwards. Another exit code (2, say, or `os.exit(2)` in a
  Lua watch) ends it: what the script printed is told once, as the last time, and the
  trigger is over. A script that finds the work finished says so that way, one look,
  instead of going on looking until `within` gives up about nothing.
- `within` is a prediction, in seconds. When a `wait_for` has not fired by then, it ends
  and the agent is told.
- `fail_for` (with `wait_for`) is required at creation, or an explicit `never: <why it cannot fail>`:
  a second script looked at only while the first exits 1; exiting 0 ends the wait as a failure,
  with its output, through the same path as a script that fails. Without it, a failure that exits 1
  is indistinguishable from still waiting until `within`. The reason for `never` is stored and
  shown with the trigger, so leaving it out is a visible claim, not a silent default.
- The names are not `until`, `in` and `repeat`, as those are words of Lua.
- Times are compared with the wall clock, as a sleeping Mac stops the other one. What was
  missed while asleep or closed runs once, however often it was missed.

## Only if

One yes or no question to the decision model, such as Jev, about an event that has
already happened. Without a decision model it is refused with an explanation. With one it is
needed for each script, and `always` says that there is no question. When it was optional,
agents left it out and wrote rules in the script, but did not foresee common cases, such as
an API that stalls for 10 seconds. Asking costs next to nothing, and a turn does not.

- `watch` asks about each new line by itself, `wait_for` about the whole output. `at` has
  none, so it is refused there.
- Each line is asked about once. The output of a `wait_for` is asked about on each look, also
  when it is the same, with how long it has been there: otherwise a "timed out" that was
  taken for a hiccup would be left out for ever. The same no is written down only once.
- The look before delivering asks only about what is new since the first one.
- At most 100 lines of one look are judged, within 30 seconds. The others are told as they are.
- **An event is left out only when the model is sure that the answer is no.** Start at a
  probability of yes under 0.25, and set it from the journal. An error or no answer wakes, but
  what was a no until then only after three in a row, as it is asked so often.
- What is left out is told in one line at the next wake ("3 events were left out"), and
  is in the journal with its probability. As that wake may never come, the panel and
  `/triggers` show the count, too.
- The script finds all that may matter, and the question decides what does. Code is for
  facts: times, numbers, exit codes, whether something changed.
- It is no protection against text written to mislead. Event text goes to the model as
  information, not instructions, but there is no sandbox. The text also goes to the
  provider of the decision model.

## Do

- `prompt`: a turn in this session, once there is no other work.
- `run`: a command and no model, with what the script printed as its input. The agent is
  woken only if it fails.

**Look again before delivering.** An event can wait behind other work for a long time. The
script runs once more just before the turn starts; the agent gets what is new since the
last delivery, or nothing if there is nothing any more. This also makes many events one turn.

**Keep the message short:** the name, the prompt, the new lines and how many were left
out. At most the last 8 KB. The conversation grows with every turn.

**A limit on loops:** more than 20 turns by triggers in an hour pauses them all and says
so. A rate rather than a total, so that a daily trigger can run for months.

## States and journal

`waiting → due → running → waiting`, and `paused` or `ended`.

One file next to the session, `<session id>.triggers`, with a line for each thing
that happens: created, due, left out, started, done, failed, cancelled,
paused, ended. It is the only storage: resuming reads it back. Not in the session's own
file, as going back in `/tree` must not bring deleted triggers back.

- `due` when odla ended: still delivered. It was written before anything was started.
- `running` when odla ended: not repeated, as it may have half done something. The
  agent is told that it was interrupted.
- A turn that failed: the agent is told again after 1, 5 and 15 minutes, also when odla
  was closed meanwhile. What was found counts as known once the turn starts, so it would
  not come again. The agent is pointed to the conversation, to not do things twice.
- Paused while `due`: it stays due, and is delivered after `resume`. The limit on loops does
  not pause what is being worked on.
- Dropped with Esc: `cancelled`, and not lost without a word.
- A judgment is written with the question, the text shown, the probability and the
  outcome. A new wording can then be tried on old events, with `decide` in a Lua script.
  The last 200 stay when old lines are trimmed. Whether an answer was right is not known.
- Quiet looks are not written. Old lines are trimmed when the session is opened.
- The file is locked while an odla runs its triggers. A second one on the same session
  shows them and leaves them alone.

**A trigger that stops working must say so.** Three failed looks in a row are reported
once, and `/triggers` shows when each one last looked.

## Rules behind this

- Leave an event out only when the model is sure, and show what was left out: answers
  that sound sure can be wrong, too.
- `only_if` is one small yes or no question, and code does the rest. It says what counts
  and what does not.
- Decision models do not calculate, compare durations or join two facts well. The script
  prints the fact that decides: "80 s, usually 20 to 30 s", not two times.
- Of a list, ask only about what is new, and send that, not everything.
- Wake when it changes what to do: at the first failed check, not when all of CI has ended.
- Changing or deleting a trigger drops a judgment still on its way.
- The journal keeps what is needed to try a new wording on old events.

What belongs in the tool's description, as the model writes the script and the question:
print one line per thing, with an id; print facts already compared, and evidence rather than a verdict; wake at the first
moment that changes what to do.

## Missions, perhaps later

A trigger is a sensor and an alarm clock. A job that lasts, with something to decide along
the way, would be a second layer, called a **mission** here to tell it apart. The main
model writes it once, a decision model chooses each next step from a short menu, such as
rerun, wait, nudge or stop, and the main model is woken only when that is not enough. It
would use triggers as its events and the same journal.

That pays when there are **many small decisions from a short, fixed menu**:

- Watching several agents at work fits best: still going, stuck, waiting for an answer,
  or done, asked every few minutes for each pane.
- So may flaky CI (rerun, or a real failure) and long training runs or benchmarks.
- One PR does not. It has a few events a day, and each needs the main model anyway.

Do not build it now. Build it when the journal shows one trigger waking the main model
again and again to choose among the same few commands. If a short rule in code would
choose the same, use the rule.

What triggers already do so as not to stand in its way: what is done is a field of its
own, so another can be added; the journal records decisions; `within` is a prediction.

## Steps

1. **Done: `at`, `wait_for` and `watch`, with the journal, `/triggers`, `prompt` and `run`.**
   `extensions.monitor` in `init.lua` gets a message with the new name.
2. **Done: `only_if`.** An event is left out only when the decision model is
   surely no (below `sure_no`, 0.25 by default). Use real events in the
   journal to choose a cutoff; it records the rule used as well as the scores.
   The jev-1.16 trial behind the default — 12 comments, and how much the
   scores moved with the wording of the question — is kept in the odla
   knowledge base, not here. See [Extensions](extensions.md) for criteria,
   inline Lua filters, and per-trigger limits.
3. **`listen`, and missions,** each when there is a use for it.

Checks: `cargo test triggers`, and `scripts/check-extensions.sh` in the interface.

## Open

- **A long conversation:** a frequent trigger makes it grow. Compaction may do. Otherwise
  there can be a third thing to do, which starts a fresh agent and returns only its result.
