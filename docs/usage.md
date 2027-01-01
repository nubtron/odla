# Using odla

In the interactive prompt, where you can [change the keys](#keys):

- **Enter** sends a prompt. While the agent is working, it steers the next model request, which does not wait for a [long call](#long-calls).
- **Shift+Enter** inserts a newline without sending. **Ctrl+J** also works.
- **Alt+Enter** queues a follow-up that starts after the current turn finishes.
- **Alt+Up** brings pending steering back to the editor without stopping the current turn or clearing follow-ups.
- **Shift+Tab** cycles how much the model thinks, through the levels it takes, for subsequent requests.
- **`/m` then Tab or Enter**, **Ctrl+L** or **`/model`** opens the model picker, also while the agent works. ✓ marks the current model, and each has the size of its context window behind it, as in the status bar. Use ↑/↓ right away or type to fuzzy-search the provider and model ID (`gptsol` matches `codex/gpt-6.2-sol`). Enter switches, Esc cancels. While the agent works, switching stops the work and goes on with it on the new model; prompts not yet taken up come back to the editor. `/model sol` opens it with that search, unless it names a [role](models.md#roles).
- **`/login`** signs in to Codex with a ChatGPT account, as `odla login` does in a shell; while the agent works, it starts once the work stops. See [Secrets](sessions.md#secrets).
- **Ctrl+V** pastes an image from the clipboard, as the path of a file. You can also drag one into the terminal, or name it. See [Images](scripts.md#images).
- **Ctrl+S** stashes what you typed, so you can send something else first, such as `/model`. It comes back after that, or with **Ctrl+S** in the empty editor or **`/unstash`**.
- **Ctrl+O** hides what tools gave and shows only the calls, or shows it again. The mark of a call that failed is red. What your own `!` commands print stays. Results start hidden, unless `show_results = true`
in `~/.odla/init.lua`. See [What is shown](#what-is-shown).
- **Ctrl+T** shows what the model thinks, dim and in italics, or hides it again, as at the start. See [What is shown](#what-is-shown).
- **Ctrl+E** toggles compact view, the default: it shows the chat with only the tool calls that are running — Lua, bash and the like — and no finished calls or what they gave and no thinking, as a view kept to the conversation and the current call while a long one runs. A call that just finished stays, grey, for ten seconds after it ends, until another runs; work that was not a call of this one coming back — an agent or a command in a pane, or a call that went on in the background — stays as a report, with its head and, when it failed or results are shown, what it gave; one that failed stays, with what it gave; your own `!` and `!!` commands stay too, with what they gave, as you ran them to see it. Notes and lists stay shown, in any colour, as they are often the only answer a command gave, as do the notes that older messages were summed up and that a big cache miss reread its tokens at full price, and settings that wait to be approved, whole, as the choices under them name their diff. It is not `/compact`, which sums up the conversation once the work in progress is done. See [What is shown](#what-is-shown).
- **`!git status`** runs a command and shows the model its output, with your next prompt or during the current turn. **`!!git status`** keeps it from the model. It runs at once, also while the agent works, for as long as it takes; **Esc** stops it. A prompt sent meanwhile to an idle agent waits for the output of a `!` command.
- **`/reply`** answers the last reply part by part, also while the agent works. It shows the paragraphs and list items of that reply: type below the marked one, and go to others with ↑/↓, Tab or Page Up/Down. **Enter** sends all answers as one prompt, each below a quote of its part, and **Alt+Enter** queues them. **Esc** moves them to the prompt, to add to them there; Ctrl+C drops them.
- **`/new`** or **`/clear`** starts a new session, stopping the work first while the agent works — as do `/resume` and choosing a branch in `/tree`. It leaves a separator (`── New session. ──`) in the scrollback, also
  in compact view, so the old session stays apart from the new one when scrolling back. Use `/resume` to return to a previous session.
- **`/retry`** asks for the reply that failed or was stopped, without adding a message. When none is missing it says so. While the agent works, it stops the work and asks again.
- **`/fork-pane`** goes on in a [copy of the session](sessions.md) in a new pane when a [terminal adapter](extensions.md#terminal-adapters) is active.
- **`/sleep`** takes less memory until the next key or message; see [Sleeping](#sleeping).
- **Ctrl+C** twice, **Ctrl+D** in the empty editor or **`/quit`** exits, and prints the command that resumes the session: `odla --session <id>`, for the same directory. The model's `exit` tool does the same, only when asked to (see the `exit` extension).
- **Esc** stops the work, but not [jobs](#long-calls); `/help` lists the commands.
- **Esc Esc** with an empty editor or **`/tree`** opens the current session's tree, also while the agent works (Esc Esc itself only when idle).

The agent you are talking to asks in the chat, and goes on when you reply. An agent
that another one started can instead open an `ask_user` dialog in its own pane:
nobody may be looking at it, and there its last reply would go only to the agent
that started it. Type an answer and press Enter, or dismiss it with Esc; to ask the
agent that started it, it has `agent_send` to `parent`. The built-in `scout` is not
given `ask_user`: it reports back instead of asking. `/agents` shows when another
odla is waiting for an answer, an approval or a trust decision, even during startup.
It does not show what the dialog says. Ordinary questions in the chat do not change
this status.

A new session starts with the Odles ("the needles" in Ladin) above the name `odla`.
With `logo = "big"` (the default in `~/.odla/init.lua`), it sits in an 11-row
sunset. `logo = "small"` uses the same mark on the terminal background in seven
rows. Below 46 columns odla uses Small either way; below 21 only the name fits.
Resumed sessions and those started by another agent skip the logo.

At the start, after `/new` and after `/trust`, the workspace line shows the
folder, branch and counts of instruction files, skills and MCP servers in use.
`/context` lists the files and servers by name. When there is room, a fresh
prompt also shows shortcuts and up to three recent sessions from this directory
until you send your first prompt. `/resume` opens the full list.

On the right of the bottom line are how full the context is, as a short line
filled to the share used beside the percentage, and what the models
cost in this session, at list prices, also with a ChatGPT plan. Both are there again
after `/reload` and `/resume`. The cost is that of all branches, but a fork starts
without what the session it is from had cost. That has
the replies the model [asked for](scripts.md#the-session-itself), the
[summaries](sessions.md#summing-up) and the
[decision model](models.md#a-decision-model), too, where the price is known; for a model
without one, [set it](models.md#prices). A reply that you stop, as with Esc, is not
counted, though its provider may charge for it: what it took is only known at its end. On the
left are the model with the size of its context window, the effort (`min`, `L`, `M`, `H`,
`XH` or `Max`), and the directory with its Git
branch, shortened when there is little room. Then come what extensions show.
`/stats` shows the tokens in use, how much of the last request came from the
provider's cache, and the output speed of the last reply. While the agent works,
the speed is also next to the spinner.
Green estimates the rate of incoming output while it is streaming; during a pause
it goes back to the last completed rate in grey. A completed rate normally times
the stream, not the wait for the first output or the final usage report. When hidden
reasoning or buffering makes that unreliable, `tok/s avg` includes the whole request.
When 20k tokens or more that should have come from the cache did not, a line says
so, why if that is known, and what the miss cost extra over reading those tokens
from the cache, when the price is known.
The session file keeps the token counts and cost of each reply, as `usage`, and other
calls that cost something as entries of the type `spent`. Older versions of Odla cannot
open a session that has those.

In the tree, `●` marks the current entry, in green; the lines of a fork are dim
with their arms in cyan, and each row is coloured by what it is: cyan for `You:`,
blue for `Odla:`, yellow for `Tools:` (its counts dim) and `!` commands, green
for summaries. Type to filter, move with ↑/↓ or
Page Up/Down, then press Enter to select or Esc to cancel. Choose a prompt to
edit and resend it, or a reply to continue after it. Consecutive tool calls share
one row up to the next fork. Select it to continue after the last result.
**Alt+Enter** instead of Enter also sums up what you leave, from where the branches
part, so that the model knows what was tried there. Esc stops that, and you stay
where you are. Branches stay in the same session file. Switching branches changes the
conversation, not files on disk.
Use the updated Odla to reopen branched sessions; older versions don't know
how to read branch markers.

Shift+Enter needs a terminal that reports modified Enter keys. In tmux, use
`set -s extended-keys on` and `set -s extended-keys-format csi-u`.

What you say stands on a band marked with `›`, with the local time at its edge. Below it,
`·` marks each step: what the agent says before it calls tools. `▸` marks a call, `✗` one
that failed, and `◌` work that comes back from the background or another pane. The answer
follows after an empty line, without a mark.
In compact view a step of one paragraph takes one line, cut at the end of a sentence or
clause, with the time its calls took and, from 70 columns on, the tools they used. It
moves into the scrollback when the next step starts. Leave compact view with **Ctrl+E** to
read all of it. In a session that was opened again, a script counts as `lua` rather than as
the tools it used.
The conversation has the colors of the logo; the status line, notes and what extensions
draw use the terminal's theme.
The editor is marked by `›`, with the status line under it; on a short screen that line sheds the window size, directory and cost, keeping the model, effort and context share; its bar and share turn yellow at the lower of 70% of the window and 272k tokens, and red at the lower of 90% and 500k. Code blocks have
colors in Lua, shell, Rust, Python, SQL, JSON, YAML, TOML, diffs, and languages like
JavaScript, Go, C and Java.

While the model writes a reply, the terminal shows a preview near the prompt.
The full reply goes into scrollback when that message finishes. `Tool input: name`
by the spinner means the model is writing arguments, not that the tool is running.

Tables that are too wide wrap inside their cells. Where the columns would get too
narrow to read, each row is shown as lines of `header: value` instead.
When the terminal or tmux pane gets wider or narrower, the conversation is wrapped
again. This clears the scrollback, also of what was there before odla started.
When stdin is not a terminal, each line of it is a prompt.

When a request fails, odla tries again as [codex](https://github.com/openai/codex) does:

- After most errors five times, waiting 0.2 seconds and then twice as long each time, or
  as long as the provider asks, however long that is — and a little longer, so that
  sessions told to retry at the same moment do not all do so. When the server failed
  before it began to reply, four quick tries come first, without a message.
- After "too many requests" five times too, as long as the provider asks. If it does not
  say, after 2, 4, 8, 16 and 32 seconds.
- Without a connection until there is one, after 5, 10, 20 and 40 seconds and then each
  minute.
- Not at all when a plan is used up: it says when that ends, if the provider does.
- Not at all when a model request exceeds its [time limit](models.md) (10 minutes by
  default, even if it is still streaming), or when a reply streams more than 256 KiB
  of tool arguments. Odla stops the request and does not run its unfinished calls.

A failure that keeps coming back is shown once — `↻ Trying again in 2 s (1): 429 Too Many Requests: …` — with `(and n more)` under it when the retries end, instead of the same line, and the provider's JSON body, again and again. Provider errors are shown with their status and in the provider's own words, without the JSON they arrived in.

**Esc** stops it. Summaries written ahead and `ask` give up after 40 seconds. When a request has given up, as with a 403, `/retry` sends it again, without adding the message you would otherwise have to type.

A model that makes the same call again and again is told so from the third on, and
the 20th ends the turn. Calls that take ten seconds or more do not count, as they
probably wait for something. Scripts that only print fixed text do nothing, whatever they
print: the extension [`loop-guard`](extensions.md) ends the turn at the fifth reply with these.

If odla is killed or crashes during a call, opening the session says so, and the
model is told that the call may have done its work or not, and to check first.

`--model` takes `codex/<model>`, or `<provider>/<model>` with `<PROVIDER>_API_KEY`
set, such as `openrouter/...` with `OPENROUTER_API_KEY`. `<PROVIDER>_BASE_URL`
sends either one elsewhere, such as to an AI gateway.

## What is shown

While Ctrl+O hides the results of tools, not even
the `…` that ends a call too long to show whole is printed. The model gets them
all the same. While Ctrl+T shows the thinking, it says `thinking shown`; else
only its last line is next to the spinner. While Ctrl+E is on, the chat stays —
prompts and replies, including the one being written —
but finished calls of the model are not shown — no call that is done, other
than one that failed, with what it gave, and nothing the model's tools gave —
and no thinking is shown. Your own `!` and `!!` commands stay, with what they
gave. Notes and lists stay, in any colour, as they are often the only answer a command
gave or the feedback on a key, as do the separator a `/new` leaves where the
session changed, settings that wait to be approved, whole, as the choices under
them name what changed, and the notes that older messages were summed up and
that a cache miss reread its tokens at full price, as they change what the
conversation holds and costs. Ctrl+O, Ctrl+T
and Ctrl+E work also while a picker, a question or settings to approve are
open, so what is behind them can be shown or hidden without answering first. What
is drawn of the work is what is running — the calls of the model,
a `!` command of yours — next to the spinner, anything waiting for an answer and
the prompt. When no call is running, the one that finished last stays, grey, for
ten seconds after it ended, dimming briefly before it disappears on terminals
that support faint text. Turning Ctrl+E off shows all that happened meanwhile,
kept as usual. All three stay that way
after `/new`, `/reload` and sleeping. Each new odla starts without results and
without thinking, unless `show_results = true` is set, but with compact on.

A call a script makes again and again in a row — a script watching for progress, say —
is shown once, with `(and n more)` under it when other things follow, rather than once
per time. The model's own calls, and your `!` commands, are shown each time.

There is one spinner for each call that runs at that moment, so `◐◐◐ 12s` means three at
the same time. Of more than eight, the rest is a number, as in `◐◐◐◐◐◐◐◐ +4 12s`. A script
that waits for its calls does not count, and there is one while the model writes. One that
is dim and stands still is of a call that cannot go on yet: it waits for you, as in a
dialog, for another call that changes the same file, or for what an extension waits for.

What there is of the thinking depends on the provider: some send all of it, some a summary,
as Codex does, and some nothing. Ctrl+T also shows that of earlier replies, though in a long
session the oldest may be gone.

To change what is already printed, odla clears the terminal and prints the session again,
as it does for another width. That takes what was in the scrollback before odla started,
too. Results from before `/reload`, `/resume` or sleeping do not come back in
scrollback. A [terminal adapter with popups](extensions.md#terminal-adapters) offers
`/log` to show them.

## Sleeping

An idle session can leave its place to `odla-ghost`, a program that takes about 1 MB. The
status bar then says `asleep`, and all else stays as it is. The first key brings odla back
in a moment and is not lost, as are keys typed while it is falling asleep, and so does a
message from another agent or `/reload all`.
Meanwhile no other odla can open the session, and `/agents` still lists it. If
`~/.odla/init.lua` has a mistake by then, waking odla goes on with the built-in
settings and shows the problem, rather than ending.

That happens after 30 minutes without anything happening, and `/sleep` does it at once.
For another time, set this in `~/.odla/init.lua`:

```lua
sleep_after = 10 -- minutes; 0 is never
```

A session stays awake while there is something that only it knows or looks after: a
stashed prompt, an open list, a job, a trigger, or a command or an agent in another pane.
So does one without a prompt yet. A panel that only shows its age, such as the recap, does not
keep it awake. A draft in the editor does not keep it awake: the draft
is kept, and the key that wakes it lands after it. An `api_key_command` runs again when
odla comes back, as at each start; what commands in `mcp.json` printed is kept. When the
size of the terminal changes, the ghost wakes odla only to wrap the text again for the
new size, and odla sleeps again unless a key or a message came meanwhile.

## Keys

`keys` in `~/.odla/init.lua` says what a key does in the prompt:

```lua
keys["f2"] = "/diff"             -- a command, also of an extension, or a skill
keys["alt+m"] = "/model sol"     -- with an argument
keys["alt+g"] = "!git status"    -- a command for the shell
keys["ctrl+s"] = false           -- nothing of odla's
keys["enter"] = "newline"        -- an action
keys["ctrl+enter"] = "submit"
```

A command runs as if you had typed and sent it, and leaves what is in the editor there.
The actions, with the keys they have unless you set those to something else:

| Action | Key | |
|---|---|---|
| `submit` | `enter` | send, or steer |
| `newline` | `shift+enter`, `ctrl+j` | insert a newline |
| `follow-up` | `alt+enter` | send once the turn is done |
| `recall` | `alt+up` | bring back pending steering |
| `next-effort` | `shift+tab` | think more, or least again |
| `stash` | `ctrl+s`, `ctrl+alt+s` | put aside what is typed, or bring it back |
| `paste-image` | `ctrl+v` | paste an image |
| `toggle-results` | `ctrl+o` | hide or show what tools gave |
| `toggle-thinking` | `ctrl+t` | show or hide what the model thinks |
| `toggle-compact` | `ctrl+e` | show the chat and the calls that are running, or everything again |
| `park-dialog` | `ctrl+g` | put a [script's dialog](scripts.md#dialogs-panels-and-charts) aside to write to the model, or bring it back |
| `exit` | `ctrl+d` | exit, if nothing is typed |

`ctrl+l` runs `/model`. Setting another key for something keeps the one it had: turn that
off with `false`. It then does what it does in the editor, if anything.

A key is `ctrl`, `alt` and `shift` as needed, and a character, `f1` to `f12`, `enter`,
`tab`, `space`, `backspace`, `delete`, `up`, `down`, `left`, `right`, `home`, `end`,
`pageup` or `pagedown`. A character needs `ctrl` or `alt`, as it is typed otherwise. Not
every terminal tells all of them apart, such as `ctrl+i` from `tab`.

Esc and Ctrl+C cannot be changed. The menu after a `/`, pickers and dialogs have fixed
keys; `/reply` uses yours for `submit`, `follow-up` and `newline`. `/help` lists what is
set, the keys that [extensions](extensions.md) suggest included. A mistake in one is shown
at the start and changes nothing else. After a change, use `/reload`.

## Long calls

The model waits for its calls, which costs nothing. But a call goes on without it, as a background
job, when you, a trigger or another agent write something meanwhile, when the model
asked for that (`background` of `bash`, for a server or when it has other work), or after
10 minutes. The model is told so, and does something else or ends its turn. The result
reaches it by itself, with its next request or as a new turn, however long that takes.
Until then the job may still change files.

The status shows how many background jobs there are, `/jobs` lists them with the last line that
each printed, and `/jobs stop 3` stops one; the model can do the same. While a background job
goes on after the model ended its turn, a dim line above the prompt says which job
it waits for and for how long, counted up every second, so the pane does not look
idle when a new turn is still to come; in a narrow pane the status bar gives up
plainer parts — the view toggles — before the count of jobs. Jobs are a part of odla:
they end when it exits or the session is left, and `/reload` waits for them. For
what should outlive it, there is [tmux](tmux.md). `odla "..."`, which does one thing and
exits, waits for each call.
