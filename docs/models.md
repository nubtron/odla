# Models

Most models need no settings: their limits come from rig's catalog, and one it
does not list is taken to have a 1M context. `~/.odla/init.lua` changes that
without a rebuild. It is read at each start and by `/model`. Unknown fields in
model, provider and agent settings are ignored, with a warning at startup, so
versions can share a file. Invalid values for known fields still fail.

To start with one, copy [`init.lua.example`](../init.lua.example) there, which
has the common settings commented out. It may look like this:

```lua
default_model = "codex/gpt-6.2-sol"
default_effort = "medium"

selectable_models = {        -- exact provider/model IDs, in picker order
  "codex/gpt-6.2-sol",
  "codex/gpt-6.3-astra",
  "codex/gpt-6.1-terra",
  "codex/gpt-6-luna",
}

defaults.compact_at = 272000 -- for all models: sum up older messages beyond this many tokens

providers.codex = {
  defaults = {cache_minutes = 30},     -- for all of its models; see sessions.md
  models = {
    ["gpt-6.2-sol"] = {
      short_name = "Sol-6.2",          -- for the status bar; else the end of the model's name
      default_effort = "high",         -- override the thinking default for this model
    },
  },
}

providers.openrouter = {
  models = {
    ["z-ai/glm-5.3-flash"] = {
      request = {provider = {only = {"baseten/fp8"}, allow_fallbacks = false}}, -- fields added to each request
    },
  },
}

local big = {
  context_window = 200000,
  max_output_tokens = 64000,           -- for a reply; Claude's API needs it if the catalog does not list the model
  request_timeout_seconds = 600,       -- default: 10 minutes per request, including streaming
}
providers["my-gateway"] = {
  vendor = "openrouter",               -- the API it speaks, by rig's name
  base_url = "https://gateway.example/v1",
  api_key_env = "GATEWAY_KEY",         -- MY_GATEWAY_API_KEY if not set
  bearer = true,                       -- send the key as a bearer token, whatever the vendor does; see "Keys"
  session_header = "x-session-id",     -- if it wants the session's id in a header, to keep a conversation in one place
  headers = {                          -- more headers for each request; see "Headers"
    ["X-Team"] = "platform",
    ["X-Gateway-Token"] = os.getenv("GATEWAY_TOKEN"),
  },
  models = {
    ["some-model"] = extend(big, {
      reasoning = false,               -- do not send an effort
      verbosity = "low",               -- shorter answers: low, medium or high; see "Verbosity"
    }),
    ["other-model"] = extend(big, {
      efforts = {"off", "low", "high", "max"}, -- if the catalog is wrong or does not list it
      images = false,                  -- the same, for whether it sees images
      tools = "separate",              -- not one tool that runs scripts; see scripts.md
    }),
  },
}
```

A model has the `defaults` of all models, then those of its provider, then what is
set under its own name; the last one wins. So to change what odla itself sets for a
model, set it for that model. Your file adds to what comes with odla, field by field.

The file is a Lua 5.4 script. What it assigns is a setting, and a name that odla does
not know is an error, so use `local` for your own. `extend(parent, more)` gives a
copy of a table with more fields. `defaults`, `roles`, `providers` and `extensions` are
there to add to. The script has tables, strings, maths and `os.getenv`, for what differs
between machines, but no files, commands, `print` or `pcall`, and has to end within 2 seconds.
This is against accidents and is not a sandbox: `api_key_command` runs in your shell.
Odla never reads such a file from a project.

The entries that come with odla are in `crates/odla-core/models.lua`.
Whatever the provider, the system prompt goes before the conversation, so that it is
read from the provider's cache.
The built-in picker offers one Codex model per OpenAI family: Sol, Astra, Terra,
and Luna. Your `selectable_models` list replaces these choices. It controls only
the picker: `/model provider/model` and `--model provider/model` still accept
models outside the list. Switching models keeps your conversation and does not
change `default_model` for new launches.

## Keys

The key of a provider is in the variable that `api_key_env` names, or else is what
`api_key_command` prints. The command runs when a model is first used, and again when
the provider answers 401, as it does to a token that expired. If that gives another
key, the request is sent once more with it, and you see nothing of this. A key from
the variable stays the same until Odla restarts.

Set `cache_in_keychain = true` on a provider to store the command's key in the
system keychain on the machine running Odla (macOS Keychain or Linux Secret
Service). Models from the same provider share it across sessions and restarts.
The environment variable still wins and is never cached. A missing entry, a
change to the command, or a cached key rejected with HTTP 401 makes Odla get a
key again. This is opt-in: after the first 1Password approval, Odla can reuse the
key without asking 1Password again. Set the option to `false` to stop using the
cache; delete the `odla-api-keys` entries from the system keychain to erase it.
Asking the keychain is bounded, so a locked one that nobody can prompt does not
block the start for ever: Odla waits 5 seconds for `secret-tool` (or `security`)
to answer, asks once more in case it was still starting, and then gives up. For a
provider key that is only a failed cache: Odla warns once, fetches the key with
the command, and uses it for that session.

Claude's API gets the key in `x-api-key` and Gemini's in `x-goog-api-key`. A gateway
may want `Authorization: Bearer` for these too, which `bearer = true` sends instead:

```lua
providers["my-gateway"] = {
  vendor = "anthropic",
  base_url = "https://gateway.example",
  api_key_command = "gateway-login --print-token",
  bearer = true,
}
```

## OpenCode Go

Set `OPENCODE_API_KEY` or `providers["opencode-go"].api_key_command`. Use
`/model opencode-go/muse-ember-1.1`, `opencode-go/deepseek-v4.1-flash`, or
`opencode-go/glm-5.3-flash`. Their list prices are set in Odla's `models.lua`,
as [below](#prices), because a cache miss line can only name its extra cost when
the price is known. Muse Ember uses Responses and offers `minimal`
through `max`; DeepSeek and GLM use Chat Completions and offer `low`, `high`,
and `max`. The models can be added to `selectable_models` to show in the picker.

For a gateway that serves different models on OpenAI's two endpoints, set
`openai_route = "chat"` or `openai_route = "responses"` in the model's settings
to override the catalog. For OpenCode Go, this also selects how Odla sends effort.

## Headers

`headers` of a provider go with every request to its models, also to its decision
models, in place of a header of the same name that Odla would send. They do not go
to the server of a login. A variable that is not set gives no header, without an
error; `assert(os.getenv("GATEWAY_TOKEN"), "set GATEWAY_TOKEN")` makes it one, but
then for every start of Odla, whichever model it uses.

## Prices

What a call cost is what the provider says, or else by the list prices of rig's catalog.
For a model that is not in it, such as one of a gateway, set the prices in dollars per
million tokens:

```lua
providers["my-gateway"] = {
  models = {
    ["some-model"] = {price = {input = 1.25, output = 10, cache_read = 0.125, cache_write = 1.25}},
  },
}
```

All four are needed, so that the cost is not too low without you knowing: `cache_read` is for
input from the provider's cache and `cache_write` for input written to it. Where one costs
nothing extra, repeat `input`. A price that is set goes before the catalog's, and is used for a
decision model, too.

## Roles

A role names a model by what it is for, and works wherever a model is named:
`/model flash`, `--model worker`, `compaction_model = "flash"`. Extensions ask for models by role.

```lua
roles = {
  worker = "codex/gpt-6.2-sol",              -- parts of the work
  flash = "codex/gpt-6-luna",                -- small things, fast
  scout = "codex/gpt-6-luna",                -- looks things up; `flash` if not set
  decision = "openrouter/typesafe/jev-1.16", -- the same as decision_model, below
  review = "codex/gpt-6.3-astra",            -- any other name you like
}
```

The same model can have another [effort](#effort) in each role:

```lua
roles.worker = {model = "codex/gpt-6.2-sol", effort = "high"}
roles.title = {model = "codex/gpt-6.2-sol", effort = "low"}
```

`main` is always `default_model`. The first two lines are what you get without
setting anything when that is a Codex model; a provider's `roles` say this for its
own. A `worker` or `flash` that is not set is `main`.

## Effort

The levels are `off`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`. Odla
offers those that the catalog, or `efforts` in `init.lua`, lists for the model;
for one that is in neither, `low`, `medium` and `high`. When a default or `--effort`
is not among them, the next one up is used, or else the highest.

Codex Sol models and OpenCode Go's Muse Ember default to `high`; other
models fall back to the top-level `default_effort` (`medium` unless changed). A
model that is named by its [role](#roles) has the `effort` of the role instead, if set. `--effort` overrides the default at
startup. `/model` uses the selected model's configured default, and `/effort`
or Shift+Tab can change it for subsequent requests.

## Verbosity

`verbosity` sets how long the answers of a model are, apart from its thinking. It is
a field of OpenAI's API, not a line in the prompt, and Odla sends none unless you
set it, here for all Codex models:

```lua
providers.codex = {defaults = {verbosity = "low"}}
```

It also applies to the summaries that the model writes. A request to a model or
provider without this setting, such as Claude, fails and says so.

## Service tiers

`service_tier` asks a provider for cheaper, slower processing (`"flex"`), or for
dearer, sooner (`"priority"`), besides `"auto"` and `"default"`. Odla sends none
unless you set it, per model or for all models of a provider, here through Datadog
AI Gateway, whose base URL follows its site:

```lua
providers.datadog = {
  vendor = "openai",
  base_url = "https://ai-gateway.datadoghq.com/ai/v1",
  api_key_env = "DD_AI_GATEWAY_TOKEN",
  defaults = {service_tier = "flex"},
  models = {
    ["openai/gpt-5.5"] = {max_output_tokens = 64000},
  },
}
```

How a tier is spelled, and which models have one, is the provider's: OpenAI has flex
only on some models, and a gateway may refuse a tier its upstream does not take,
as it would any unsupported setting. Prices here are list prices, so a cheaper tier
shows in the cost only when the provider reports what a call cost.

## A compaction model

By default, automatic compaction, `/compact` and summaries of branches use the active
model and effort.
To use a different model for summaries, add this to `~/.odla/init.lua`:

```lua
compaction_model = "codex/gpt-6.1-terra"
```

A separate model uses its own `default_effort`, or the `effort` of the role it is named
by, not the active session's effort.
If the configured model is already active, Odla uses the current session effort.
A smaller context window can make Odla compact earlier to give the summary room.
It receives the older text of your conversation, including tool calls and
results, so only configure a provider you're comfortable sending that history to.

## A decision model

Decision models, such as TypeSafe's Jev, answer questions with probabilities and
write no text. They are fast and cost next to nothing. With one set, the model
gets `decide`, to sort or filter many things without reading them itself:

```lua
decision_model = "openrouter/typesafe/jev-1.16"
providers.openrouter = {
  api_key_command = "op read op://vault/openrouter/key", -- if OPENROUTER_API_KEY is not set
}
```

```lua
local lines = {}
for line in io.popen("rg -n token src"):lines() do lines[#lines + 1] = line end
for i, answer in ipairs(decide(lines, {auth = "Is this code about signing in?"}, {each = true})) do
  if answer.auth > 0.5 then print(lines[i]) end
end
```

A decision model can also be shown images, where it takes them: an image part in
the state, with a path to an image file, a `data:` or `https://` URL, or the name
`read` gives for an image in Lua (`odla:<name>`, bare or as the part's URL). With
System One the image is sent once, as an asset the state names; with OpenAI's format,
as an `input_image` part of its own. Set `images = false` for a decision model that
is not to be shown any:

```lua
local shot = read("screenshot.png").image
local r = decide({screenshot = "odla:" .. shot}, {blank = "Is the page blank?"})
```

A question is a text, for yes or no, or `{ask=, options=}` or `{ask=, levels=}`.
Ask about the fact, not what the text mentions or says (`Is this broken?`, not
`Does it mention breaking?`): presence questions fail on negation, and `does it
say` questions suppress the inference you wanted. Point at a named field with a
backticked path such as `` `ticket.message` ``, and put the records a question
compares against in `state` under names, not spliced into the question. Ask
every independent question in one request -- they run in parallel -- and combine
their answers in code with thresholds or sums, rather than asking for the final
action as one choice whose criteria grow a rule per edge case. A `choice` gets a
`none` option when nothing may fit.

`ask=`, `yes=`, `no=`, a meaning and a level may each be text or a table. For
instructions, named parts such as `{question=, focus=, inspect=}` or
`{question=, compare=}` separate the question from the guidance around it, and
for criteria, `{what=, not_for=, examples=}` with the same field names for every
option lets similar options be told apart by what each one excludes:

```lua
local r = decide({ticket = {message = msg}}, {
  topic = {ask = {question = "Which team should handle `ticket.message`?",
                  focus = "The customer's primary request"},
           options = {billing = {what = "Charges, invoices or refunds",
                                 not_for = "Order tracking or account access",
                                 examples = {"I was charged twice"}},
                      none = "Nothing here fits"}},
})
```

An answer is a probability for yes/no; `{choice=, probabilities=}` for a choice;
and `{score=, probabilities=, confidence=}` for levels, where `probabilities`
has one entry per level in order and `confidence` says how spread the answer
is. A choice answer carries `confidence` too. `confidence` and a score's
`probabilities` are there only where the provider returns them. A low confidence
is a split answer -- between distant levels, `score` alone cannot show it -- so
route it to a check yourself or to the main model instead of acting on the
place. For yes/no, a probability near 0.5 already says unsure. Combining
answers, and screening with more questions than the path taken needs, is the
model's job in Lua, as in the first example above.

A question
is the same for every model, so another one takes only another name, such as
`openrouter/openai/gpt-6-luna-decisions`, or `openai/gpt-6-luna` with an OpenAI key.
A provider that is not built in needs its endpoint, in one of two formats:

```lua
providers["my-box"] = {
  decisions = {url = "http://box/v1/systemone", format = "system_one"}, -- or openai
}
```

None is set at first, because what it judges is sent to its provider. Odla also
asks it where to [sum up](sessions.md#summing-up) the conversation, and what a
[trigger](extensions.md) with `only_if` should leave out. The
[continuations extension](extensions.md) also uses it to suggest triggers for
pending work, unless turned off. The `agents` extension asks it whether two sessions
have claimed the same task.

Probabilities belong to the build that produced them: a threshold probed on
one decision model or build does not carry to another. Odla's own cutoffs
(for where to sum up, and the continuations nudge) were probed on the builds
named beside them in the code, and each judgment is logged in
`~/.odla/compactions.jsonl` with the configured model and the build it
reported (`built`) beside the answers. Pin a versioned model name rather
than an alias, which can move, and when you change the decision model,
re-probe it on representative cases -- clear, ambiguous, no-match and
adversarial -- before trusting those cutoffs on it. `scripts/decide-log.py`
summarises the log by model, build and question, which is the view to
recalibrate from: if the new build's answers pile up across a cutoff where
the old one's did not, the cutoff, not the build, is what to revisit.
