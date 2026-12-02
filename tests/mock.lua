-- Lua mock daemon for client tests. Runs as: nvim --headless --clean -l mock.lua
-- MOCK_SCRIPT: JSON array of scenarios, one per `complete` (popped in order).
--   {"wait_ms": n, "events": [{"delay_ms": n, "ev": "partial"|"done", ...}]}
-- MOCK_LOG: every received message, JSON lines, appended.
-- Requests are concurrent: events are scheduled on timers and `cancel` stops
-- the pending timers for that id, like the real daemon aborts its worker.
local uv = vim.uv or vim.loop
local script_path = vim.env.MOCK_SCRIPT
local log_path = vim.env.MOCK_LOG
local logf = log_path and io.open(log_path, "a") or nil
local pending = {}

local function emit(obj)
  io.write(vim.json.encode(obj) .. "\n")
  io.stdout:flush()
end

local function scenario()
  local default = { events = { { delay_ms = 20, ev = "done", reason = "ok", items = { "x" } } } }
  if not script_path or vim.fn.filereadable(script_path) ~= 1 then
    return default
  end
  local data = vim.json.decode(vim.fn.readfile(script_path)[1] or "[]")
  if type(data) ~= "table" or #data == 0 then
    return default
  end
  local first = data[1]
  table.remove(data, 1)
  vim.fn.writefile({ vim.json.encode(data) }, script_path)
  return first
end

local function handle(msg)
  if logf then
    logf:write(vim.json.encode(msg) .. "\n")
    logf:flush()
  end
  if msg.op == "hello" then
    emit({ op = "hello", proto = 1, version = "mock", error = vim.env.MOCK_HELLO_ERROR })
  elseif msg.op == "cancel" then
    for _, id in ipairs(pending[msg.id] or {}) do
      vim.fn.timer_stop(id)
    end
    pending[msg.id] = nil
    emit({ id = msg.id or 0, ev = "done", reason = "cancelled", items = {}, error = vim.NIL })
  elseif msg.op == "complete" or msg.op == "calibrate" then
    local sc = scenario()
    local t = sc.wait_ms or 0
    local ids = {}
    for _, e in ipairs(sc.events or {}) do
      t = t + (e.delay_ms or 0)
      local out = vim.deepcopy(e)
      out.delay_ms = nil
      out.id = msg.id
      ids[#ids + 1] = vim.defer_fn(function()
        emit(out)
      end, t)
    end
    pending[msg.id] = ids
  end
end

local stdin = uv.new_pipe(false)
uv.pipe_open(stdin, 0)
local buf = ""
local eof = false
uv.read_start(stdin, function(err, chunk)
  if chunk then
    buf = buf .. chunk
    while true do
      local nl = buf:find("\n", 1, true)
      if not nl then
        break
      end
      local line = buf:sub(1, nl - 1)
      buf = buf:sub(nl + 1)
      if line ~= "" then
        local ok, msg = pcall(vim.json.decode, line)
        if ok then
          -- uv callbacks are fast-event context; vim.fn/vim.env need a
          -- scheduled (safe) context.
          vim.schedule(function()
            handle(msg)
          end)
        end
      end
    end
  end
  if err or not chunk then
    eof = true
    uv.read_stop(stdin)
    uv.close(stdin)
  end
end)

while not eof do
  vim.wait(20)
end
