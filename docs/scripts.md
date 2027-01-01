# Scripts and tools

## Scripts instead of tools

The model gets one tool, `run_parallel`, which runs a list of Lua 5.4 scripts at the
same time and returns the output of each. Taking a list makes the model think of all
that it can already do, rather than do one thing per reply. What depends on something
else goes after it in the same script. A script can combine calls and
filter their results before printing or returning just what it needs. Each tool
call in a script is shown and passes the extensions, like any other. The script
is shown in colour, as are shell commands, and `lua` and `bash` code blocks in
replies. Lua's standard library is there too, and `os.execute`
and `io.popen` count as calls of `bash`; files changed through `io` and `os` are
not shown and do not pass the extensions. All scripts of a call are parsed before any
of them runs, so if one does not parse, none of that call has run. The error then says what
Lua has instead of some common mistakes: a shell command as the script, a table like
`{timeout: 120}`, and `]]` within `[[...]]`.

In a quoted string, an escape that Lua does not have keeps its backslash instead of being an
error: `bash("grep 'a\|b' file")` passes `\|` to the shell. Escapes that Lua has work as usual,
so `\b` is still a backspace; in `[=[...]=]` every backslash stays.

`edit` replaces exact text. When that is not in the file, it looks for whole lines that differ
only in whitespace at their end, then also at their start, then in the kind of dashes, quotes
and spaces, as codex does. Either way there must be just one such place. Lines at the start and
end that the edit does not change stay as they are in the file; the others are put in as the
model wrote them, with its indentation. A failed edit repeats the lines that it looked for.

The result reminds the model when it could do more at once: after every third reply in
a row that made only one quick call, and when slow calls in a script ran one after another
with no change of a file between them, and running them together could save 10 seconds or more.

The interface shows such a call as `lua`. That was the name of the tool when it took one script,
as `code`. Old sessions have such calls, and they still work.

`workspace(dir)` gives the script `read`, `write`, `edit`, `glob` and `bash`
relative to that directory, without changing where other calls run:

```lua
local repo = workspace("../another checkout")
sources = repo.glob("crates/**/*.rs")
repo.bash("cargo check", {check = true})
return #sources
```

`glob(pattern, {cwd = dir})` returns sorted file names relative to `dir`.
`**` searches recursively. Name hidden directories explicitly; `.gitignore`
doesn't apply. `bash` also takes `cwd`. Nonzero exits return a `code` as usual
unless `check = true` asks to raise an error instead. So does a command stopped at its
`timeout`: `timed_out` is true, `code` is 124, and `output` has what it printed until then.

`print` works as usual, with tables as JSON. `inspect(...)` shows the model all of each value,
one a line: also tables that JSON cannot hold, such as with functions or with themselves in
them, and [images](#images). Only what a script prints, inspects or returns reaches the model,
within the limits below.

`parallel({read, "a"}, {bash, "make"}, ...)` runs calls at the same time within a script. Options go in a
table, as in a normal call, or in the job itself: `{bash, "make", cwd = "a"}`. Calls of `write`
and `edit` for the same file still run one after another, in that order, so none is lost.
A call that fails raises an error, and the results of the others are gone. With
`{errors = true}` as the last argument, it gives `{error = "..."}` in its place instead.

A command can return up to 16 MiB to Lua. If the output is longer, `result.truncated`
is true and `result.path` names a file in `~/.odla/output` with the whole output, up to
64 MiB; past that the file holds the first 64 MiB and the output says so. Files there
are pruned after thirty days, and oldest first when they pass 512 MiB in all. The script's
own output to the model is limited to 12 KiB for each script, or 50 KiB if it reads a file that is not an image,
and to 2,000 lines. A script's failure is cut to the same limit. Of longer output, either
kind, the start and the end are kept, a third and two thirds of the limit. A line between
them says how much was cut, from which line on, and
which file has all of it. Of a line that was printed over with `\r`, as progress bars do,
the model gets only the last state, while scripts and that file have all of them.

What a command starts with `&` goes on when the command ends, also when odla exits. At a
`timeout`, only what the command waits for is stopped, and the note in `output` has the
process ids of the rest. A program started directly with `&` that resets its signals,
as Node.js does, may not be recognized as a background job. Once a job is recognized,
its child processes in the same process group go on too. Stopping a call stops everything.

A command has no terminal, so none can take it from odla: `ssh` and `sudo` cannot ask for a
password, and an interactive shell such as `zsh -ic` runs without job control.

Lua globals, including functions and tables, last between scripts in the live
session. The next script can use `sources` above, but not the local `repo`.
Use `local` for temporary data and `sources = nil` to release a saved value.
Nothing is saved to disk. Reopening a session, reloading or changing the model starts fresh,
and the result of the next script says so if there were scripts before.
Odla resets Lua if more than 8 MiB of Lua memory remains after garbage collection, or
if a script hangs where it cannot be stopped. Stopping a script otherwise keeps them.

All scripts share these globals. A call pauses only the script that made it, so another
one can run meanwhile and change them. `local` variables are safe from that. A call
from a function given to `table.sort`, `string.gsub` or another C function holds up
the other scripts too, as Lua cannot pause there.

`tools: separate` gives a model each tool by itself instead, including `glob`
and `bash` with `cwd`, but not the Lua helpers.

If a reply has several tool calls, they run at the same time too, with either kind of tools,
also those that change something. Only changes of the same file wait for each other. The system
prompt tells the model to make a call that needs another only once it has the result.

## The session itself

The model also has tools about its own session:

```lua
for _, found in ipairs(history("cargo error")) do print(found.entry, found.who, found.text) end
print(history(12))                       -- all of an entry
local s = status()                       -- model, effort, trusted, cwd, context, limit, cost, session
local setup = status({about = "setup"}) -- config files, roles, MCP servers' state, skill problems
local notes = ask("List the errors, a line for each.", read("build.log"))
local each = ask("Sum this up in a line.", {read("a.md"), read("b.md")}, {each = true})
compact()
exit()                       -- only when asked to exit when done; see the exit extension (extensions.md)
```

- `history` searches what was said and done, also what was [summed up](sessions.md#summing-up), but
  not branches that were left. An entry with the result of a script also has a line for each
  call that it made, up to 200, and whether it failed. For `read`, `write`, `edit` and `glob`
  that is the file or pattern: `read src/main.rs`. For others it is the line of the script, as in
  `line 2: bash("curl -H " .. token) [exit code 22]`, after `script 2, ` if the call had several, so what is in a variable does not get into
  the session's file by that. The model gets those lines only by `history`, which reads that file
  each time and holds nothing.
- `status` also gives `trusted` — whether this project's instructions and skills are used at all — and the working directory. With `{about = "setup"}` it reports odla's own setup: the config files and whether they exist, each role's model and effort, each MCP server's state in this session, and problems with skill files. No secret is in it. Configuring odla itself is the built-in `odla-config` skill's subject (`/odla-config`, or `read("odla://skills/odla-config/SKILL.md")`).
- `ask` gets one reply from the model with the [role](models.md#roles) `flash`, or with
  `{model = "worker"}` from that one, which sees only the instruction and the text, and
  has no tools. With `each`, 16 run at the same time, and one that failed is
  `{error=}`. The text goes to that model's provider. If you set no such role, it can be
  your main model, at its price. There are at most 2,000 replies until your next prompt.
- `compact` has older messages summed up before the next request, as the model may know
  best when it is done with a part of the work. It is refused while the conversation is
  too small for that to help: under 60,000 tokens, or a quarter of the limit.

- `exit` closes this odla after the calls of that reply, as `/quit` does, for when the model
  was asked to exit when done; see the `exit` extension in [extensions](extensions.md).
  `extensions.exit = false` turns it off.

A [scout](mcp.md#scouts) has only `history`.

## Dialogs, panels and charts

A script can be a small interface. `dialog(title)` takes the place of the prompt and gives
the script all keys, so the model can build what a task needs: a queue of findings to
accept or skip, a form, or a picker that shows what each choice looks like. Ask for it
in plain words: "let me go through these one by one". While a dialog is open it also gets the mouse: `ui.next()` returns `"press"`, `"release"`, `"drag"` and `"move"` (and
scrolls), with the button where there is one as the second value and the column and row after it, counted
from 1 from the top-left of the script's view, below the title. That makes buttons drawn as text
clickable, and hover and dragging possible: hit-test the rectangle that was drawn there and show the next view. `ui.choose` and `ui.input` stay answered with keys. `ui.snapshot()` says what the front end last drew — the plain lines, with how many rows and right-edge lines were clipped — so a script can check a view fits and page or shrink it before it asks, and report what was seen. With `{image = true}` it
also has a picture, so that a model that sees images can judge the colors of what it drew.

```lua
local ui = dialog("Test times")
ui.show{
  {chart = "line", series = {{"unit", unit}, {"all", all}}, x = "commit", y = "seconds"},
  {text = "enter goes on", style = "dim"},
}
ui.next()
local chosen = ui.choose("Which should I look into?", names)
```

`panel(key, view)` shows something above the prompt while the script runs and you go on typing,
such as the progress of a long job. With `{keep = true}` it stays between scripts, until the turn ends. Views have styled text, Markdown, code, labelled
fields, banners, drawings, and charts: `line`, `scatter`, `bar` and `spark`. For what goes on after the script,
a [trigger](extensions.md) has a panel of its own, with the same Lua and tools as the script. The model reads all about
them in `odla://ui.md` ([here](../crates/odla-core/src/tools/ui.md)) when it needs that.

The model is told to reach for one also without being asked, when you would rather see, explore, compare
or change something directly than read and write about it. What it looks like is up to the model. A script can filter and sort first — with `decide` scoring, say — and show only the
borderline cases. A dialog that refreshes itself with `ui.next(0.5)` is a small dashboard: poll
with `bash` or an MCP server, redraw a chart, pause with space, `q` to leave. A script worth
keeping is a file: `dofile` it again for the next pull request or test run.

For a single question, or facts better searched than watched, chat is still the place. A script
that asks always leaves a way out (`q`, Esc, Ctrl+C) and returns what was answered so far. It
checks with `ui.snapshot()` that a view is not clipped before asking, and keeps the rows above
anything clickable still, so a mouse event lands where it was drawn. Whatever a panel showed, the reply
afterwards says, as a panel is gone when its script ends.

Ctrl+G puts a dialog aside, so you can write to the model about it. It stays in view above the
prompt, dimmed, until you send something. Then it is one line, to leave room for the reply, and
the script goes on as a [job](usage.md#long-calls). Where there is no room for both, the prompt
covers the end of the dialog: the script is not told of another size, and nothing in it moves.
Ctrl+G brings it back as it was. So do Esc and Ctrl+C at the prompt, as long as stopping the turn
would close the dialog. The model is not told what the dialog shows, so say what you mean.
Meanwhile another dialog can open, such as for an approval. Only dialogs of scripts can be put aside.

The keys you press cost no turns, and the model sees what the script returns, plus one
line about the dialog: its size, views, keys, how it ended and what was clipped. While a
dialog is in front, the script does not become a [job](usage.md#long-calls). Its first line says that
it is from the agent's script, unlike the questions of odla itself. Ctrl+C closes it, and that
script cannot open another. What a script opened goes when it ends or is stopped.

There are none in `odla "..."`, over [ACP](acp.md), for scouts, or with `tools: separate`. To
have none at all, exclude the tool `ui`.

## Images

`read` shows the model an image: PNG, JPEG, GIF or WebP. One with more than 2000
pixels on a side, or larger than 3.5 MB, is first made smaller, with `sips` on macOS
and ImageMagick elsewhere. Copies are kept in `~/.odla/images`, which sessions
refer to: without them, an old conversation goes on without its images. A model that
does not see images gets a note in their place. The interface does not draw them.

In a script, `read` returns an image as a value with its `path`. The model sees only those
that the script inspects, prints or returns, 20 at most for each script, so it can go through many and look at
one. `[Image path]` in the output stands for each; where the output is cut, they are listed
after it. `inspect` also finds them within tables:

```lua
local shots = {}
for _, name in ipairs(glob("shots/*.png")) do shots[name] = read(name) end
inspect("before and after", {shots["shots/1.png"], shots["shots/9.png"]})
```
