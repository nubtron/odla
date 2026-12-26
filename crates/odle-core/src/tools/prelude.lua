-- Turns the tools into functions, and fits the standard library to a script
-- that shares its process with the agent. `host` is what lua.rs provides:
--   call(jobs)  runs a list of { name, args } at the same time
--   check()     raises an error once the script has to stop
--   exit(code)  makes `check` do that
--   show(value) is a value as `print` shows it
--   names, cwd (nil if the process's own)
local host = ...
local error, ipairs, type, select, tostring = error, ipairs, type, select, tostring
local setmetatable, getmetatable = setmetatable, getmetatable
local pack, unpack, concat = table.pack, table.unpack, table.concat
local open, tmpfile, tmpname, remove = io.open, io.tmpfile, os.tmpname, os.remove

-- Tools

local command = {
  __tostring = function(result)
    -- The output says so itself after a timeout.
    if result.code == 0 or result.timed_out then return result.output end
    return result.output .. "\n[exit code " .. result.code .. "]"
  end,
}

local answer = { __tostring = function(result) return result.text end }

-- Always one value: a second one would end up as an argument in calls such as
-- table.insert(list, bash("ls")).
local function value(name, result)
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
    local result = host.call({ { name = name, args = pack(...) } })[1]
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

function parallel(...)
  local jobs = { ... }
  -- Also takes one list of jobs.
  if #jobs == 1 and type(jobs[1]) == "table" and type(jobs[1][1]) == "table" then jobs = jobs[1] end
  local calls = {}
  for i, job in ipairs(jobs) do
    local name = type(job) == "table" and (name_of[job[1]] or tool_of[job[1]] and "mcp" or job[1])
    if type(name) ~= "string" then error("parallel: job " .. i .. " is not like { read, \"path\" }", 2) end
    calls[i] = { name = name, args = pack(unpack(job, 2)) }
    local tool = tool_of[job[1]]
    if tool then calls[i] = { name = "mcp", args = pack({ server = tool.server, tool = tool.tool, arguments = job[2] }) } end
  end
  local values = {}
  for i, result in ipairs(host.call(calls)) do
    if not result.ok then error(calls[i].name .. ": " .. result.text, 2) end
    values[i] = value(calls[i].name, result)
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
local try, xtry, resume = pcall, xpcall, coroutine.resume
function pcall(...) return checked(try(...)) end
function xpcall(...) return checked(xtry(...)) end
function coroutine.resume(...) return checked(resume(...)) end

function os.exit(code)
  host.exit((code == nil or code == true) and 0 or code or 1)
  host.check()
end

-- Input and output: the terminal belongs to the agent.

local stdout
local function redirect(path)
  host.output = path
  stdout = assert(open(path, "a"))
  stdout:setvbuf("no")
  io.stdout, io.stderr = stdout, stdout
  io.output(stdout)
  io.stdin = open("/dev/null")
  io.input(io.stdin)
  return stdout
end

function print(...)
  local texts = pack(...)
  for i = 1, texts.n do texts[i] = host.show(texts[i]) end
  stdout:write(concat(texts, "\t"), "\n")
end

-- Commands go through `bash`, so they are shown and can be stopped.

local function shell(cmd, options)
  options.command, options.timeout = cmd, 3600
  local result = host.call({ { name = "bash", args = pack(options) } })[1]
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
    local file = open(path, "w")
    closing[file] = function()
      local ok, text, code = try(shell, cmd, { stdin_from = path })
      remove(path)
      if not ok then error(text, 0) end
      stdout:write(text)
      return status(code)
    end
    return file
  end
  local text, code = shell(cmd, { stderr_to = host.output })
  local file = tmpfile()
  file:write(text)
  file:seek("set")
  closing[file] = function() return status(code) end
  return file
end

-- Relative paths start at the agent's directory.

if host.cwd then
  local function at(path)
    if type(path) ~= "string" or path:sub(1, 1) == "/" then return path end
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

return redirect
