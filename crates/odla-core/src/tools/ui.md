# Dialogs, panels and charts from a script

## A dialog

```lua
local ui = dialog("Review findings")
local verdict, i = {}, 1
while findings[i] do
  local f = findings[i]
  ui.show{
    {fields = {{"File", f.file}, {"Risk", {text = f.risk, style = "warn"}}}, title = f.title},
    {code = f.patch, language = "diff"},
    {text = "a accept · s skip · n note · q quit", style = "dim"},
  }
  local key = ui.next()
  if not key or key == "q" then break end
  if key == "a" or key == "s" then verdict[i], i = key, i + 1 end
  if key == "n" then verdict[i] = ui.input(f.title, {label = "Note: "}) i = i + 1 end
end
ui.close()
return verdict
```

It takes the place of the prompt and gets all keys and clicks. The script is the loop: show a view, wait for a
key, show the next one. That takes no turns of yours, so do all the user may want in one script,
and return only what you need to know.

- `ui.show(view)` replaces what is shown.
- `ui.next()` waits for a key and returns its name: `"a"`, `"A"`, `"space"`, `"enter"`, `"esc"`, `"tab"`,
  `"shift+tab"`, `"backspace"`, `"delete"`, `"up"`, `"down"`, `"left"`, `"right"`, `"home"`, `"end"`, `"pageup"`,
  `"pagedown"`, `"f1"`, `"ctrl+x"`, `"alt+x"`. Also `"paste"`, with the text as a second value, and `"resize"`:
  show the view again if it depends on the size. Also `"click"`, with its column and row as third and fourth
  values (`local key, _, x, y = ui.next()`): counted from 1, from the top-left of the dialog as drawn, the
  title line included, so what is drawn on the first row of a view is clicked at `y = 2`. While a dialog is
  open the mouse is captured for it, so the terminal's own selection and links wait until it closes; a click
  outside what is drawn does not reach it. In `choose` and `input` a click does nothing. `ui.next(0.5)`
  returns `"timeout"` after so many seconds.
- `ui.snapshot()` waits a moment for the front end to draw what `ui.show` last showed, then returns `{lines, clipped_rows, clipped_cols}`: the plain lines as drawn (a script's title line first), how many rows were left out, and how many lines were cut at the right edge. Check those before asking the user, and page or shrink a view that clips. A front end that draws no dialog never reports one, and the lines are then empty. `ui.next()` also returns those counts, without the lines, as a fifth value.
- `ui.choose(view, options, {at=, keys=, row=})` has the user pick one of a list of texts, with the arrows
  and Enter. Returns its number, or nil after Esc. `at` is the one selected first, `keys = "yn"`
  gives each a letter, and `row = true` puts them next to each other.
- `ui.input(view, {label=, text=})` asks for a line of text. Returns it, or nil after Esc.
- `ui.width` and `ui.height` are the columns and rows for a view. Of one that is too long, the start
  and the last part are shown, so put the keys to press in a last part of their own. Page through
  long text yourself.
- `ui.close()` gives the prompt back. The end of the script does so too.

Ctrl+C always closes it: `ui.next()` then returns nil once, and anything after that raises an error,
which ends a script that goes on. Always say which keys there are, and have one to quit.
Keep what was answered so far, and return it also when the user quits halfway.

One dialog can be open at a time. There is none in `odla "..."` or for a scout.

## A panel

```lua
for i, crate in ipairs(crates) do
  panel("build", {chart = "bar", series = {{"done", i - 1}, {"left", #crates - i + 1}}})
  bash("cargo build -p " .. crate)
end
```

`panel(key, view, {place = "below"})` shows a view above the prompt, or below it, while the user can go
on typing. The same key replaces it, and `panel(key)` closes it. It has at most 10 rows and a third of
the screen, and is gone when the script ends: say the outcome in your reply.

## Views

A text, a part, or a list of parts below each other:

- `"text"` or `{text=, style=, back=, link=, wrap=}`: `style` is `dim`, `good`, `warn`, `bad`, `accent`, `strong`,
  `selected` or a color like `"#a277d6"`; `back` is a color. `wrap = false` cuts long lines, for drawings and tables.
- `{line = {"a ", {text = "b", style = "good"}}}`: one line of texts in several styles.
- `{markdown = "..."}`
- `{code = "...", language = "rust"}`: also `diff`.
- `{fields = {{"Label", "value"}, ...}, title=, back=}`: values beside their labels.
- `{chart=, series=, x=, y=, height=}`

## Charts

`series` is a list of `{name, values}`, in the order to show them. Values are a number, a list of numbers,
or a list of `{x, y}`.

```lua
{chart = "line", series = {{"release", {8.1, 8.4, 7.9}}, {"quick", {{1, 11}, {3, 12}}}}, x = "commit", y = "MB"}
{chart = "scatter", series = {{"runs", points}}}
{chart = "bar", series = {{"odla-core", 12.5}, {"odla-cli", 5}}}
{chart = "spark", series = {{"tests", times}, {"build", builds}}}
```

`line` and `scatter` have axes, 12 rows (`height`) and up to 8 series. `bar` and `spark` take a row for each of up
to 50 series: a bar for its last value, or a small line of all of them with the last value.
Of a series with over 400 points, the lows and highs are kept.
