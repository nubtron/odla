# Dialogs, panels and charts from a script

## A dialog

```lua
local ui = dialog("Title")
local state = {}
while true do
  ui.show(view(state, ui.width, ui.height))  -- a function of yours that returns a view, see Views
  local key, button, x, y = ui.next()
  if not key or key == "q" then break end
  update(state, key, button, x, y)           -- and one that changes what it shows
end
ui.close()
return state
```

That is only the loop. What is shown, where, and what the keys and the mouse do is yours to design.

It takes the place of the prompt and gets all keys and mouse input. The script is the loop: show a view, wait for a
key, show the next one. That takes no turns of yours, so do all the user may want in one script,
and return only what you need to know.

- `ui.show(view)` replaces what is shown.
- `ui.next()` waits for a key and returns its name: `"a"`, `"A"`, `"space"`, `"enter"`, `"esc"`, `"tab"`,
  `"shift+tab"`, `"backspace"`, `"delete"`, `"up"`, `"down"`, `"left"`, `"right"`, `"home"`, `"end"`, `"pageup"`,
  `"pagedown"`, `"f1"`, `"ctrl+x"`, `"alt+x"`. Also `"paste"`, with the text as a second value, and `"resize"`:
  show the view again if it depends on the size. For the mouse it also returns `"press"`, `"release"` and `"drag"`,
  with the button (`"left"`, `"middle"` or `"right"`) as the second value, `"move"` for motion with no button
  pressed, and `"scrollup"`, `"scrolldown"`, `"scrollleft"` and `"scrollright"`:
  `local key, button, x, y = ui.next()`. The column and row count from 1, from the top-left of your
  view, as in a drawing; `y = 0` is the title above it. `"move"` and `"drag"` arrive cell by cell, so that is the pointer's position: for hover, and for a
  drag while `"drag"` follows a `"press"` until the `"release"`. While a dialog is open the mouse is captured for
  it, so the terminal's own selection and links wait until it closes; mouse input outside what is drawn does
  not reach it. In `choose` and `input` the mouse does nothing. `ui.next(0.5)`
  returns `"timeout"` after so many seconds.
- `ui.snapshot()` waits a moment for the front end to draw what `ui.show` last showed, then returns `{lines, clipped_rows, clipped_cols}`: the plain lines of your view as drawn, without the title, how many rows were left out, and how many lines were cut at the right edge. Check those before asking the user, and scroll a view with rows left out, and let lines that were cut wrap. A front end that draws no dialog never reports one, and the lines are then empty. `ui.next()` also returns those counts, without the lines, as a fifth value.
- `ui.snapshot({image = true}).image` is a picture of the dialog, for what the lines do not tell: whether colors go together,
  text stands out from what is behind it, and the whole is balanced. `inspect` it to see it once the script ends. So when
  looks matter, have a first script show a frame, take the picture and end without waiting for a key. Then mend what you
  see, and open it for the user. The terminal's own colors are shown as in a dark one, and a character that is no
  letter, line, block or braille as a small square.
- `ui.choose(view, options, {at=, keys=, row=})` has the user pick one of a list of texts, with the arrows
  and Enter. Returns its number, or nil after Esc. `at` is the one selected first, `keys = "yn"`
  gives each a letter, and `row = true` puts them next to each other.
- `ui.input(view, {label=, text=})` asks for a line of text. Returns it, or nil after Esc.
- `ui.width` and `ui.height` are the columns and rows for a view. Of one that is too long, the start
  and the last part are shown, so put the keys to press in a last part of their own.
- To scroll, show the parts from the one at the top on, then the keys, and move which part is at the top. What does
  not fit is left out above the keys, with a line that says how many more there are. So you need not know how
  many rows a part takes, nor make each fit in one.
- `ui.close()` gives the prompt back. The end of the script does so too.

Ctrl+C always closes it: `ui.next()` then returns nil once, and anything after that raises an error,
which ends a script that goes on. Always say which keys there are, and have one to quit.
Keep what was answered so far, and return it also when the user quits halfway.

The user can put a dialog aside with a key (Ctrl+G) and write to you. The script then goes on in the background,
its dialog still open, and they come back to it when they like: answer them, and do not run the script again.

One dialog can be in front at a time. There is none in `odla "..."` or for a scout.

What a script using a dialog prints ends with one line about it, so you can tell what happened without opening another dialog: its size, how many views it showed, the keys and answers the user gave, how it ended, and whether the last view it drew was clipped. For example: `[dialog "Pick" 40x44, 2 views, keys: down, enter, ended: the script closed it, last view 12 lines, clipped 0 rows, 1 cols]`.

## A panel

```lua
for i, item in ipairs(items) do
  panel("progress", {chart = "bar", series = {{"done", i - 1}, {"left", #items - i + 1}}})
  work(item)
end
```

`panel(key, view, {place = "below"})` shows a view above the prompt, or below it, while the user can go
on typing. The same key replaces it, and `panel(key)` closes it. It has at most 10 rows and a third of
the screen, and is gone when the script ends: say the outcome in your reply.

For work that takes several scripts, `panel(key, view, {keep = true})` leaves it there between them. Any
later script changes it with `panel(key, view)` or closes it with `panel(key)`. It closes by itself when your turn ends.

## The panel of a trigger

A trigger has a `panel` of its own, that goes on without a script and without turns of yours. It is
Lua that returns a view, run after each look:

```lua
trigger("ci", {
  wait_for = [[c=$(gh pr checks 42 --json name,bucket -q '.[] | .bucket + " " + .name') && [ -n "$c" ] || exit 1
    echo "$c"; ! grep -qE '^(pending|fail|cancel)' <<< "$c"]],
  fail_for = [[gh pr checks 42 --json name,bucket -q '.[] | .bucket + " " + .name' | grep -E '^(fail|cancel)']],
  prompt = "Say how CI went",
  panel = [[
    if phase == "there" then return {banner = "good", title = "CI passed", text = "PR 42"} end
    if phase == "failed" then return {banner = "bad", title = "CI failed", text = output} end
    local styles, parts = {pass = "good", fail = "bad", pending = "warn"}, {}
    for bucket, check in output:gmatch("(%S+) ([^\n]+)") do
      parts[#parts + 1] = {line = {{text = "● ", style = styles[bucket] or "dim"}, check}}
    end
    return parts
  ]],
})
```

It runs like a script of the session does: the same Lua, standard library, tools and
permissions, including `dialog` and `panel` (`panel(key, view)` also sets the view, used when the
script returns nothing). Its tool calls go through the extensions' hooks as a script's do, and
the user does not see them in the conversation. Besides the globals of a script it gets
`output`, all that the script printed (at most the last 32 KB), or `fail_for` once that
succeeded; `phase`, which is `waiting`, `there` (for a `watch`, once its script ended it) or
`failed`; `why` it failed or ended; `name`; `now` in seconds; and `state`, a table of at most
16 KB for what it needs at the next look, such as the values of a chart. That starts empty when
the session is opened again. Setting the trigger checks that the panel compiles, not that it
runs: it must take any output. How it ended stays until the user's next message.

## Views

A text, a part, or a list of parts below each other:

- `"text"` or `{text=, style=, back=, link=, wrap=}`: `style` is `dim`, `good`, `warn`, `bad`, `accent`, `strong`,
  `selected` or a color like `"#a277d6"`; `back` is a color. `wrap = false` cuts long lines, for drawings and tables.
  Everything else wraps to the width by itself, as do Markdown, code and the values of fields. So give sentences
  whole: do not shorten them or end them in `..`, as the user cannot get at the rest. In a narrow pane say fewer things.
- `{line = {"a ", {text = "b", style = "good"}}}`: one line of texts in several styles.
- `{markdown = "..."}`
- `{code = "...", language = "rust"}`: also `diff`.
- `{fields = {{"Label", "value"}, ...}, title=, back=}`: values beside their labels.
- `{chart=, series=, x=, y=, height=}`
- `{banner = "good", title = "Title", text = "details"}`: how something ended, on a colored background with a
  big sign (in a wide pane, where the text fits beside it), and a small one before the title where there is no room for it: `good` is green with a tick, `bad` red with an exclamation mark, `warn` yellow, `accent` blue. A fixed template: for anything composed of your own, `draw` it instead.
- `{draw = {...}}`: a free-form grid of text, boxes, rects and buttons at x, y, in any colour. See Drawings.

## Drawings

A drawing is `{draw = {...}}`: parts at a column and row (from 1, at the top-left), each later part
over earlier ones. Its size is what the parts ask for, and it is drawn as given, cut at the width
there is. `style` and `back` are as for text, any `"#rrggbb"` included.

- `{text = {x=, y=, text=, style=, back=}}`
- `{box = {x=, y=, w=, h=, style=, back=}}`: a border of `─│┌┐└┘`.
- `{rect = {x=, y=, w=, h=, char=, style=, back=}}`: filled, `char` (one column) default `█`.
- `{button = {x=, y=, label=, style=, back=}}`: ` label `, reversed unless a style is given. In a dialog, a
  mouse event comes back from `ui.next()` with x and y counted the same way, from the top of the view: a drawing
  that is its first part has the same rows. Test the button's columns and row yourself, and give it a key as well, for those who type.

```lua
local function view(depth)
  return {{draw = {
    {box = {x = 10, y = 1, w = 14, h = 8 - depth, style = "accent"}},
    {box = {x = 11, y = 2 + depth, w = 12, h = 3, style = "good"}},
    {text = {x = 14, y = 3 + depth, text = "inner"}},
    {text = {x = 1, y = 3, text = "in ──►", style = "good"}},
    {rect = {x = 1, y = 6, w = 8, h = 1, char = "▓", style = "#ff8800"}},
    {button = {x = 2, y = 9, label = "quit"}},
  }}}
end

local depth = 0
while true do
  ui.show(view(depth))
  local key, button, x, y = ui.next(0.3)
  if key == "q" or (key == "press" and button == "left" and y == 9 and x >= 2 and x <= 7) then break end
  if key == "timeout" then depth = (depth + 1) % 4 end
end
```

- Use characters of one column: letters, `─│┌┐└┘├┤┬┴┼`, `▁▂▃▄▅▆▇█░▒▓`, `▲▼◄►●○`. Emoji take two and move the rest of the row.
- Fit it to `ui.width` and `ui.height`, with room for what is below it. Color tells parts apart better than more lines.
- The same drawing in a panel is for showing: buttons there answer nothing, as the mouse is captured only
  in a dialog, and at the prompt the user is typing. There, say what happened in words.
- For something that moves, `ui.next(seconds)` is the clock. Keep each frame the same size, move things in
  several small steps, and let the user pause and step through it. Calls a script makes alike in a
  row — polling a helper for fresh numbers, say — are shown once, with `(and n more)`, not once per
  poll; reading a file kept up to date, in Lua, needs no call at all.
- Label the parts in the drawing, and don't say the same again below it.

## Charts

`series` is a list of `{name, values}`, in the order to show them. Values are a number, a list of numbers,
or a list of `{x, y}`.

```lua
{chart = "line", series = {{"a", {3, 5, 4}}, {"b", {{1, 2}, {3, 6}}}}, x = "time", y = "value"}  -- how values change
{chart = "scatter", series = {{"a", {{1, 4}, {2, 3}}}, {"b", {{2, 8}, {5, 7}}}}, x = "one", y = "other"}  -- how two relate
{chart = "bar", series = {{"a", 12.5}, {"b", 5}}}                       -- amounts next to each other
{chart = "spark", series = {{"a", {3, 5, 4}}, {"b", {2, 2, 6}}}}        -- many trends, a row for each
```

A chart is a part like any other: put it above, below or between other parts, also in a dialog, where a key can
change what it shows and `ui.next(seconds)` can add new values.

`line` and `scatter` have axes, 12 rows (`height`) and up to 8 series. `bar` and `spark` take a row for each of up
to 50 series: a bar for its last value, or a small line of all of them with the last value.
Of a series with over 400 points, the lows and highs are kept.
