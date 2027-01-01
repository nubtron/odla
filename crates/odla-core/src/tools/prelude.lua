-- Turns the tools into functions, and fits the standard library to a script
-- that shares its process with the agent. `host` is what lua.rs provides:
--   call(jobs)  starts a list of { name, args } at the same time; false if it is empty
--   wait()      holds up all scripts until the results are there, and returns them
--   pause       yielded to lua.rs, it goes on with other scripts until then
--   check()     raises an error once the script has to stop
--   exit(code)  makes `check` do that
--   show(value) is a value as `print` shows it
--   image(name, text) shows the model an image, for which `text` stands; false if there are too many
--   names, cwd (nil if the process's own)
local host = ...
local error, ipairs, next, type, select, tostring = error, ipairs, next, type, select, tostring
local setmetatable, getmetatable = setmetatable, getmetatable
local pack, unpack, concat, rawget, rawlen = table.pack, table.unpack, table.concat, rawget, rawlen
local open, tmpfile, tmpname, remove = io.open, io.tmpfile, os.tmpname, os.remove

local output, input = io.output, io.input
local create, resume, yield, yieldable = coroutine.create, coroutine.resume, coroutine.yield, coroutine.isyieldable

-- Waiting: a call pauses its script, and others run meanwhile.

local function results()
  -- Not everywhere: C functions such as table.sort cannot be paused.
  if yieldable() then return yield(host.pause) end
  return host.wait()
end

local function call(jobs)
  if not host.call(jobs) then return {} end
  return results()
end

-- A pause within a script's own coroutine is for lua.rs, not for the script.
local paused = setmetatable({}, { __mode = "k" })
function coroutine.resume(co, ...)
  -- By another script, as it looks suspended to Lua.
  if paused[co] then return false, "cannot resume non-suspended coroutine" end
  local got = pack(resume(co, ...))
  while got[1] and rawequal(got[2], host.pause) do
    paused[co] = true
    local found = results()
    paused[co] = nil
    got = pack(resume(co, found))
  end
  host.check()
  return unpack(got, 1, got.n)
end

function coroutine.wrap(run)
  local co = create(run)
  return function(...)
    local got = pack(coroutine.resume(co, ...))
    if not got[1] then error(got[2], 2) end
    return unpack(got, 2, got.n)
  end
end

-- Tools

local command = {
  __tostring = function(result)
    -- The output says so itself after a timeout.
    if result.code == 0 or result.timed_out then return result.output end
    return result.output .. "\n[exit code " .. result.code .. "]"
  end,
}

-- What `read` gives for an image: { path =, image = }, its kept name. The rest is for showing it.
local image_of = setmetatable({}, { __mode = "k" })
local image = { __tostring = function(value) return image_of[value].text end }

-- The text for an image, which the model is shown.
local function look(value)
  local found = image_of[value]
  if host.image(found.name, found.text) then return found.text end
  return found.text .. " [Not shown: there are too many]"
end

local answer = { __tostring = function(result) return result.text end }

-- Always one value: a second one would end up as an argument in calls such as
-- table.insert(list, bash("ls")).
local function value(name, result)
  if name == "read" and result.image then
    local found = setmetatable(result.data, image)
    found.image = result.image
    image_of[found] = { name = result.image, text = result.text }
    return found
  end
  if name == "ui" and result.image then
    local found = setmetatable(result.data.shown.image, image)
    found.image = result.image
    image_of[found] = { name = result.image, text = result.text }
    return result.data
  end
  if name == "mcp" then return setmetatable({ text = result.text, data = result.data }, answer) end
  if result.data ~= nil then return result.data end
  if result.code == nil then return result.text end
  return setmetatable({
    output = result.text, code = result.code, path = result.path, truncated = result.path ~= nil,
    timed_out = result.timed_out or nil,
  }, command)
end

local name_of = {}
for _, name in ipairs(host.names) do
  local run = function(...)
    local result = call({ { name = name, args = pack(...) } })[1]
    if not result.ok then error(name .. ": " .. result.text, 2) end
    return value(name, result)
  end
  name_of[run] = name
  _G[name] = run
end

-- Scope calls without changing the process directory or the caller's options.
function workspace(dir)
  local function at(path)
    if path:sub(1, 1) == "/" or path:sub(1, 2) == "~/" then return path end
    return dir .. "/" .. path
  end
  local function options(given)
    local opts = {}
    for k, v in pairs(given or {}) do opts[k] = v end
    opts.cwd = opts.cwd and at(opts.cwd) or dir
    return opts
  end
  return {
    read = function(path, opts) return read(at(path), opts) end,
    write = function(path, ...) return write(at(path), ...) end,
    edit = function(path, edits) return edit(at(path), edits) end,
    bash = function(cmd, opts) return bash(cmd, options(opts)) end,
    glob = function(pattern, opts) return glob(pattern, options(opts)) end,
  }
end

-- mcp.server.tool { ... }. Which tools there are is known only once a server
-- runs, so any name gives a function.
local tool_of = {}
if name_of[mcp] then
  local run = mcp
  mcp = setmetatable({
    help = function(server, about) return run({ server = server, help = about or "" }).text end,
  }, {
    __index = function(servers, server)
      local tools = setmetatable({}, {
        __index = function(tools, tool)
          local function use(arguments) return run({ server = server, tool = tool, arguments = arguments }) end
          tool_of[use] = { server = server, tool = tool }
          tools[tool] = use
          return use
        end,
      })
      servers[server] = tools
      return tools
    end,
  })
end

-- dialog(title) and panel(key, view). See ui.md.
if name_of[ui] then
  local run = ui
  ui = nil
  local function with(fields, options)
    for key, given in pairs(options or {}) do fields[key] = given end
    return run(fields)
  end
  function panel(key, view, options) with({ step = "panel", key = tostring(key), view = view }, options) end
  function dialog(title)
    local self = {}
    local function step(fields, options)
      local got = with(fields, options)
      self.width, self.height = got.width or self.width, got.height or self.height
      return got
    end
    local steps = {
      show = function(view) step({ step = "show", view = view }) end,
      next = function(timeout)
        local got = step({ step = "next", timeout = timeout })
        return got.key, got.text, got.x, got.y, got.shown
      end,
      snapshot = function(options) return step({ step = "snapshot" }, options).shown end,
      choose = function(view, options, more) return step({ step = "choose", view = view, options = options }, more).chosen end,
      input = function(view, more) return step({ step = "input", view = view }, more).text end,
      close = function() step({ step = "close" }) end,
    }
    -- With a dot or a colon, as one easily takes the other.
    for name, does in pairs(steps) do
      self[name] = function(first, ...)
        if rawequal(first, self) then return does(...) end
        return does(first, ...)
      end
    end
    step({ step = "open", title = title })
    return self
  end
end

function parallel(...)
  local jobs, options = { ... }, {}
  -- The last can be options, which have no [1], unlike a job.
  local last = jobs[#jobs]
  if #jobs > 1 and type(last) == "table" and last[1] == nil and last.errors ~= nil then options = table.remove(jobs) end
  -- Also takes one list of jobs.
  local list = #jobs == 1 and jobs[1]
  if type(list) == "table" and (type(list[1]) == "table" or next(list) == nil) then jobs = list end
  local calls = {}
  for i, job in ipairs(jobs) do
    local name = type(job) == "table" and (name_of[job[1]] or tool_of[job[1]] and "mcp" or job[1])
    if type(name) ~= "string" then error("parallel: job " .. i .. " is not like { read, \"path\" }", 2) end
    local args = pack(unpack(job, 2))
    -- Options may also be named in the job itself: { bash, "make", timeout = 60 }.
    local named = {}
    for key, given in next, job do
      -- `n` is what table.pack adds.
      if type(key) == "string" and key ~= "n" then named[key] = given end
    end
    if next(named) ~= nil then args.n = args.n + 1 args[args.n] = named end
    calls[i] = { name = name, args = args }
    local tool = tool_of[job[1]]
    if tool then calls[i] = { name = "mcp", args = pack({ server = tool.server, tool = tool.tool, arguments = args[1] }) } end
  end
  local values = {}
  for i, result in ipairs(call(calls)) do
    if result.ok then
      values[i] = value(calls[i].name, result)
    elseif options.errors then
      values[i] = { error = result.text }
    else
      error(calls[i].name .. ": " .. result.text, 2)
    end
  end
  return values
end

for _, name in ipairs({ "json", "cjson", "dkjson" }) do
  package.preload[name] = function() return json end
end

-- Stopping: a script must not go on by catching the error that stops it.

local function checked(...)
  host.check()
  return ...
end
local try, xtry = pcall, xpcall
function pcall(...) return checked(try(...)) end
function xpcall(...) return checked(xtry(...)) end

function os.exit(code)
  host.exit((code == nil or code == true) and 0 or code or 1)
  host.check()
end

-- Input and output: the terminal belongs to the agent.

-- What a script prints goes to a file of its own. Its place has that, and what
-- it made of the standard files, for when it goes on after a pause.
local stdout, now
local function enter(place)
  if now == place then return end
  if now then
    now.output, now.input = output(), input()
    now.files = { stdout = io.stdout, stderr = io.stderr, stdin = io.stdin }
  end
  now = place
  if not place.stdout then
    local none = open("/dev/null")
    -- Binary: text mode would turn every newline into CRLF on Windows.
    place.stdout = assert(open(place.path, "ab"))
    place.stdout:setvbuf("no")
    place.output, place.input = place.stdout, none
    place.files = { stdout = place.stdout, stderr = place.stdout, stdin = none }
  end
  stdout = place.stdout
  for name, file in pairs(place.files) do io[name] = file end
  -- Lua takes no file that was closed.
  if not try(output, place.output) then output(stdout) end
  if not try(input, place.input) then input(open("/dev/null")) end
end

function print(...)
  local texts = pack(...)
  for i = 1, texts.n do texts[i] = image_of[texts[i]] and look(texts[i]) or host.show(texts[i]) end
  stdout:write(concat(texts, "\t"), "\n")
end

-- All of a value as Lua would write it, and what it cannot write, too. Images in it are
-- shown. Nothing of the value is called, as `__index` and the like may do anything.
local function written(value, within)
  if type(value) == "string" then return (("%q"):format(value):gsub("\\\n", "\\n")) end
  if type(value) ~= "table" then return tostring(value) end
  if image_of[value] then return look(value) end
  if within[value] then return "<itself>" end
  within[value] = true
  local parts, keys, length = {}, {}, rawlen(value)
  for i = 1, length do parts[i] = written(rawget(value, i), within) end
  for key in next, value do
    local listed = math.type(key) == "integer" and key >= 1 and key <= length
    if not listed then
      local plain = type(key) == "string" and key:find("^[%a_][%w_]*$")
      keys[#keys + 1] = { plain and key or "[" .. written(key, within) .. "]", key }
    end
  end
  -- Numbers in their order, then the others by name.
  table.sort(keys, function(a, b)
    local x, y = type(a[2]) == "number", type(b[2]) == "number"
    if x and y then return a[2] < b[2] end
    if x ~= y then return x end
    return a[1] < b[1]
  end)
  for _, key in ipairs(keys) do parts[#parts + 1] = key[1] .. " = " .. written(rawget(value, key[2]), within) end
  within[value] = nil
  return "{" .. concat(parts, ", ") .. "}"
end

function inspect(...)
  local values = pack(...)
  for i = 1, values.n do
    local value = values[i]
    local meta = type(value) == "table" and getmetatable(value)
    -- A text as it is, and what a tool returned as `print` shows it.
    local plain = type(value) == "string" or (meta == command or meta == answer)
    stdout:write(plain and tostring(value) or written(value, {}), "\n")
  end
end

-- Commands go through `bash`, so they are shown and can be stopped.

local function shell(cmd, options)
  -- A year, as standard Lua has no timeout here.
  options.command, options.timeout = cmd, 31536000
  local result = call({ { name = "bash", args = pack(options) } })[1]
  -- Standard Lua has no way to tell of a timeout.
  if not result.ok or result.timed_out then error("bash: " .. result.text, 3) end
  return result.text, result.code
end

local function status(code)
  if code == 0 then return true, "exit", 0 end
  return nil, "exit", code
end

function os.execute(cmd)
  if cmd == nil then return true end
  local text, code = shell(cmd, {})
  stdout:write(text)
  return status(code)
end

-- What closing a file from io.popen does.
local closing = setmetatable({}, { __mode = "k" })
local methods = getmetatable(io.stdout).__index
local close = methods.close
function methods.close(file)
  local finish = closing[file]
  if not finish then return close(file) end
  closing[file] = nil
  close(file)
  return finish()
end
function io.close(file) return (file or io.output()):close() end

function io.popen(cmd, mode)
  if mode and mode:sub(1, 1) == "w" then
    local path = tmpname()
    local file = open(path, "wb")
    closing[file] = function()
      local ok, text, code = try(shell, cmd, { stdin_from = path })
      remove(path)
      if not ok then error(text, 0) end
      stdout:write(text)
      return status(code)
    end
    return file
  end
  local text, code = shell(cmd, { stderr_to = now.path })
  local file = tmpfile()
  file:write(text)
  file:seek("set")
  closing[file] = function() return status(code) end
  return file
end

-- Relative paths start at the agent's directory.

if host.cwd then
  local function at(path)
    -- Absolute on Unix, or a Windows drive or UNC path.
    if type(path) ~= "string" or path:sub(1, 1) == "/" or path:sub(2, 2) == ":" or path:sub(1, 2) == "\\\\" then return path end
    return host.cwd .. "/" .. path
  end
  for library, names in pairs({
    [io] = { "open", "lines", "input", "output" },
    [os] = { "remove", "rename" },
    [_G] = { "dofile", "loadfile" },
  }) do
    for _, name in ipairs(names) do
      local plain = library[name]
      library[name] = function(path, second, ...)
        if select("#", ...) == 0 and second == nil then
          if path == nil then return plain() end
          return plain(at(path))
        end
        return plain(at(path), name == "rename" and at(second) or second, ...)
      end
    end
  end
  package.path = at("?.lua") .. ";" .. at("?/init.lua") .. ";" .. package.path
  package.cpath = at("?.so") .. ";" .. package.cpath
end

return enter
