-- nvim-ai-complete: inline completion client for the nvim-ai-complete daemon.
--
-- The daemon owns the HTTP client (warm connection pool) and speaks NDJSON
-- over stdio. This client sends the context around the cursor, renders
-- streamed snapshots as inline ghost text, and inserts the accepted candidate
-- as a single undo step. Completion is manual: the caller binds a key to
-- `trigger`; nothing runs while typing.
local M = {}

local uv = vim.uv or vim.loop
local ns = vim.api.nvim_create_namespace("nvim-ai-complete")

local opts = {
  bin = "nvim-ai-complete",
  deadline_ms = 4000,
  -- Expected time-to-first-token. nil = use the daemon's calibration, then its
  -- NVIM_AI_COMPLETE_TTFT_MS default. It sets when the fallback model starts.
  ttft_ms = nil,
  calibrate_samples = 5,
  -- Optional override; nil = samples * 12s + 3s (per-probe read timeout + slack).
  calibrate_timeout_ms = nil,
  -- No keymaps of its own: the plugin exposes trigger/accept/dismiss/next and
  -- the Neovim config decides which keys call them (see :h map).
  keymaps = {},
}

local S = {
  items = {},
  idx = 1,
  job = nil,
  recv = "",
  ready = false,
  req = 0,
  active = 0,
  tick = 0,
  ghost = nil,
  suggestion = nil,
  info = nil,
  done_id = 0,
  warned = false,
  busy = false,
  spin = nil,
  spin_buf = nil,
  config_warned = false,
  last_error = nil,
  last_report = nil,
  calibrating = false,
  cal_timer = nil,
}

local deny = {
  "%.env", "secrets?/", "/dev/shm/", "%.age$", "%.pem$", "%.key$",
  "id_[rd]sa", "id_ed25519", "sops", "password", "keepass",
}

local function denied(buf)
  if vim.b[buf].nvim_ai_complete_disable then
    return true
  end
  local bt = vim.bo[buf].buftype
  if bt ~= "" or not vim.bo[buf].modifiable then
    return true
  end
  local name = vim.api.nvim_buf_get_name(buf)
  for _, pat in ipairs(deny) do
    if name:find(pat) then
      return true
    end
  end
  return false
end

local function clip_chars(str, max, from_start)
  local n = vim.fn.strchars(str)
  if n <= max then
    return str
  end
  if from_start then
    return vim.fn.strcharpart(str, 0, max)
  end
  return vim.fn.strcharpart(str, n - max, max)
end

-- Total request budget. Calibration pushes it past the p90 first-token time so
-- a slow-but-alive upstream still gets to answer; the user can raise the floor
-- with deadline_ms. Capped so a dead upstream cannot hold the spinner forever.
local function budget_ms()
  local ms = opts.deadline_ms
  if S.calibration and S.calibration.ttft_p90 then
    ms = math.max(ms, S.calibration.ttft_p90 + 1200)
  end
  return math.min(ms, 10000)
end

local function echo_status(msg)
  vim.api.nvim_echo({ { "nvim-ai-complete: " .. msg } }, true, {})
end

local function send(msg)
  if not S.job then
    return
  end
  pcall(vim.fn.chansend, S.job, vim.json.encode(msg) .. "\n")
end

local spin_frames = { "⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏" }
local spin_timer

-- The statusline alone is easy to miss while looking at the cursor, so show a
-- spinner right where the completion will appear, until the first partial.
local function clear_spin()
  if S.spin and S.spin_buf and vim.api.nvim_buf_is_valid(S.spin_buf) then
    pcall(vim.api.nvim_buf_del_extmark, S.spin_buf, ns, S.spin)
  end
  S.spin = nil
  S.spin_buf = nil
end

local function draw_spin()
  clear_spin()
  local info = S.info
  if not S.busy or not info or S.suggestion then
    return
  end
  if info.buf ~= vim.api.nvim_get_current_buf() or not vim.api.nvim_buf_is_valid(info.buf) then
    return
  end
  local frame = spin_frames[math.floor(uv.now() / 100) % #spin_frames + 1]
  S.spin, S.spin_buf = vim.api.nvim_buf_set_extmark(info.buf, ns, info.row, info.col, {
    virt_text = { { frame, "Comment" } },
    virt_text_pos = "inline",
  }), info.buf
end

-- Busy state is what a statusline component renders: one request is in
-- flight from the moment it is sent until its `done` (or a leave/dismiss).
-- User NvimAiCompleteBusy/Idle lets the UI refresh immediately.
local function set_busy(value)
  value = value and true or false
  if S.busy == value then
    return
  end
  S.busy = value
  if value then
    if not spin_timer then
      spin_timer = uv.new_timer()
      spin_timer:start(80, 80, vim.schedule_wrap(draw_spin))
    end
  else
    if spin_timer then
      spin_timer:stop()
    end
    clear_spin()
  end
  vim.schedule(function()
    vim.api.nvim_exec_autocmds("User", {
      pattern = value and "NvimAiCompleteBusy" or "NvimAiCompleteIdle",
    })
  end)
end

-- Every outcome must reach the user: a silent timeout looks like a hang.
local function report(msg, level)
  if msg == S.last_report then
    return
  end
  S.last_report = msg
  vim.notify("nvim-ai-complete: " .. msg, level)
end

local function clear_ghost()
  if S.ghost and S.buf and vim.api.nvim_buf_is_valid(S.buf) then
    pcall(vim.api.nvim_buf_del_extmark, S.buf, ns, S.ghost)
  end
  S.ghost = nil
end

local function render(text)
  clear_ghost()
  clear_spin()
  S.suggestion = nil
  if not text or text == "" then
    return
  end
  S.suggestion = text
  S.buf = vim.api.nvim_get_current_buf()
  local row, col = unpack(vim.api.nvim_win_get_cursor(0))
  local lines = vim.split(text, "\n", { plain = true })
  local virt_lines = {}
  for i = 2, #lines do
    virt_lines[#virt_lines + 1] = { { lines[i], "Comment" } }
  end
  S.ghost = vim.api.nvim_buf_set_extmark(S.buf, ns, row - 1, col, {
    virt_text = { { lines[1], "Comment" } },
    virt_text_pos = "inline",
    virt_lines = virt_lines,
  })
end

local function current_request()
  local info = S.info
  if not info then
    return false
  end
  local buf = vim.api.nvim_get_current_buf()
  if buf ~= info.buf or vim.api.nvim_get_mode().mode:sub(1, 1) ~= "i" then
    return false
  end
  local cursor = vim.api.nvim_win_get_cursor(0)
  return cursor[1] - 1 == info.row
    and cursor[2] == info.col
    and vim.b.changedtick == info.tick
end

local function handle(obj)
  if not obj then
    return
  end
  if obj.op == "hello" then
    S.ready = obj.proto == 1
    if not S.ready and not S.warned then
      S.warned = true
      vim.notify("nvim-ai-complete: daemon protocol mismatch", vim.log.levels.WARN)
    end
    -- e.g. OPENAI_BASE_URL is missing: without this every request just waits.
    if type(obj.error) == "string" and not S.config_warned then
      S.config_warned = true
      vim.notify("nvim-ai-complete: " .. obj.error, vim.log.levels.ERROR)
    end
    if obj.calibration then
      S.calibration = obj.calibration
    end
    return
  end
  if obj.id ~= S.active then
    return
  end
  if obj.ev == "calibration" then
    if type(obj.ttft_ms) == "number" then
      echo_status(string.format(
        "calibrating %d/%d: ttft %dms",
        obj.sample,
        obj.samples,
        obj.ttft_ms
      ))
    else
      echo_status(string.format(
        "calibrating %d/%d: %s",
        obj.sample,
        obj.samples,
        obj.error or "failed"
      ))
    end
    return
  end
  if obj.ev == "done" then
    -- Clear busy before the position guard: a `done` that arrives after a
    -- cursor move must not leave the spinner running.
    set_busy(false)
    S.calibrating = false
    if S.cal_timer then
      S.cal_timer:stop()
    end
    S.done_id = obj.id
    S.items = obj.items or {}
    S.idx = 1
    if obj.calibration then
      local cal = obj.calibration
      S.calibration = cal
      report(string.format(
        "calibrated: ttft p50=%dms p90=%dms (%d samples), budget %dms",
        cal.ttft_p50,
        cal.ttft_p90,
        cal.samples,
        budget_ms()
      ), vim.log.levels.INFO)
    elseif obj.reason == "error" and type(obj.error) == "string" then
      report(obj.error, vim.log.levels.WARN)
    elseif obj.reason == "timeout" then
      report(string.format(
        "timed out after %dms — run :NvimAiCompleteCalibrate to retune",
        budget_ms()
      ), vim.log.levels.WARN)
    elseif obj.reason == "none" then
      report("no suggestion", vim.log.levels.INFO)
    elseif obj.reason == "ok" then
      S.last_report = nil
    end
    if not current_request() then
      return
    end
    if S.items[1] then
      render(S.items[1])
    else
      clear_ghost()
    end
    return
  end
  if obj.ev == "partial" and obj.id ~= S.done_id and current_request() then
    render(obj.text)
  end
end

local function on_stdout(_, data)
  if not data then
    return
  end
  data[1] = S.recv .. data[1]
  S.recv = table.remove(data)
  for _, line in ipairs(data) do
    if line ~= "" then
      local ok, obj = pcall(vim.json.decode, line)
      if ok then
        handle(obj)
      end
    end
  end
end

local function start()
  if S.job then
    return
  end
  local cmd = type(opts.bin) == "table" and opts.bin or { opts.bin }
  S.job = vim.fn.jobstart(cmd, {
    stdin = "pipe",
    stdout_buffered = false,
    on_stdout = on_stdout,
    on_stderr = function() end,
    on_exit = function()
      S.job = nil
      S.ready = false
      S.recv = ""
      S.calibrating = false
      if S.cal_timer then
        S.cal_timer:stop()
      end
      S.active = 0
      S.info = nil
      set_busy(false)
      clear_ghost()
    end,
  })
  if S.job <= 0 then
    S.job = nil
    if not S.warned then
      S.warned = true
      vim.notify("nvim-ai-complete: cannot start " .. opts.bin, vim.log.levels.ERROR)
    end
    return
  end
  send({ op = "hello", proto = 1 })
end

local function request(force)
  if not force and vim.fn.mode() ~= "i" then
    return
  end
  start()
  if not S.job then
    return
  end

  local buf = vim.api.nvim_get_current_buf()
  if denied(buf) then
    return
  end
  local row, col = unpack(vim.api.nvim_win_get_cursor(0))
  local line = vim.api.nvim_buf_get_lines(buf, row - 1, row, false)[1] or ""
  local before_lines = vim.api.nvim_buf_get_lines(buf, math.max(0, row - 61), row - 1, false)
  local after_lines = vim.api.nvim_buf_get_lines(buf, row, row + 20, false)
  local before = table.concat(before_lines, "\n") .. "\n" .. line:sub(1, col)
  local after = line:sub(col + 1) .. "\n" .. table.concat(after_lines, "\n")

  local node = ""
  local ok, tsn = pcall(vim.treesitter.get_node, { bufnr = buf, row = row - 1, col = col })
  if ok and tsn then
    node = tsn:type()
  end

  S.req = S.req + 1
  S.active = S.req
  S.tick = vim.b.changedtick
  S.info = { buf = buf, row = row - 1, col = col, tick = S.tick }
  S.done_id = 0
  clear_ghost()

  send({ op = "cancel", id = S.req - 1 })
  local msg = {
    op = "complete",
    id = S.req,
    before = clip_chars(before, 6000, false),
    after = clip_chars(after, 1500, true),
    filetype = vim.bo.filetype,
    line_prefix = line:sub(1, col),
    node = node,
    deadline_ms = budget_ms(),
  }
  if opts.ttft_ms then
    msg.ttft_ms = opts.ttft_ms
  end
  send(msg)
  set_busy(true)
end

local function accept()
  local text = S.suggestion
  if not text or not current_request() then
    return
  end
  clear_ghost()
  S.suggestion = nil
  -- keep the insertion in its own undo block
  vim.o.undolevels = vim.o.undolevels
  local row, col = unpack(vim.api.nvim_win_get_cursor(0))
  local lines = vim.split(text, "\n", { plain = true })
  vim.api.nvim_buf_set_text(0, row - 1, col, row - 1, col, lines)
  S.info = nil
  local new_row = row - 1 + #lines
  local new_col = #lines == 1 and (col + #text) or #lines[#lines]
  pcall(vim.api.nvim_win_set_cursor, 0, { new_row, new_col })
end

function M.busy()
  return S.busy
end

-- Whether a suggestion is currently rendered as ghost text, so a key shared
-- with another plugin (e.g. <CR>) can accept it or fall through.
function M.visible()
  return S.suggestion ~= nil
end

function M.calibrate()
  if S.calibrating then
    echo_status("calibration already running")
    return
  end
  start()
  if not S.job then
    return
  end
  S.req = S.req + 1
  S.active = S.req
  S.info = nil
  S.done_id = 0
  S.items = {}
  clear_ghost()
  S.calibrating = true
  set_busy(true)
  local samples = opts.calibrate_samples
  echo_status(string.format(
    "calibrating 0/%d samples (about %ds)…",
    samples,
    math.max(1, math.floor(samples * 2))
  ))
  local timeout = opts.calibrate_timeout_ms or (samples * 12000 + 3000)
  if not S.cal_timer then
    S.cal_timer = uv.new_timer()
  end
  S.cal_timer:start(timeout, 0, vim.schedule_wrap(function()
    if not S.calibrating then
      return
    end
    S.calibrating = false
    set_busy(false)
    send({ op = "cancel", id = S.active })
    S.active = 0
    report("calibration timed out — check the endpoint and retry", vim.log.levels.ERROR)
  end))
  send({ op = "cancel", id = S.req - 1 })
  send({ op = "calibrate", id = S.req, samples = samples })
end

function M.setup(user)
  opts = vim.tbl_deep_extend("force", opts, user or {})
  local group = vim.api.nvim_create_augroup("nvim-ai-complete", { clear = true })

  vim.api.nvim_create_autocmd("CursorMovedI", {
    group = group,
    callback = function()
      local info = S.info
      if not info then
        return
      end
      local cursor = vim.api.nvim_win_get_cursor(0)
      if cursor[1] - 1 == info.row and cursor[2] == info.col then
        return
      end
      clear_ghost()
      clear_spin()
      S.suggestion = nil
      if vim.b.changedtick == info.tick then
        -- No edit will supersede the request, so cancel it now.
        send({ op = "cancel", id = S.active })
        S.active = 0
        S.info = nil
        set_busy(false)
      end
    end,
  })
  vim.api.nvim_create_autocmd("InsertEnter", {
    group = group,
    callback = function()
      start()
    end,
  })
  vim.api.nvim_create_autocmd({ "InsertLeave", "BufLeave" }, {
    group = group,
    callback = function()
      clear_ghost()
      S.suggestion = nil
      S.info = nil
      if S.calibrating then
        return
      end
      send({ op = "cancel", id = S.active })
      S.active = 0
      set_busy(false)
    end,
  })

  -- Only bind what the caller asked for; no defaults are invented here.
  local actions = { trigger = request, accept = accept, dismiss = M.dismiss, next = M.next }
  for action, lhs in pairs(opts.keymaps or {}) do
    if actions[action] and lhs ~= false then
      vim.keymap.set("i", lhs, actions[action], { desc = "AI completion: " .. action })
    end
  end

  vim.api.nvim_create_user_command("NvimAiCompleteCalibrate", function()
    M.calibrate()
  end, { desc = "Measure completion latency (TTFT) and retune timing" })

  M.opts = opts
  return M
end

function M.dismiss()
  if S.calibrating then
    return
  end
  clear_ghost()
  S.suggestion = nil
  S.info = nil
  send({ op = "cancel", id = S.active })
  S.active = 0
  set_busy(false)
end

function M.next()
  if #S.items < 2 then
    return
  end
  S.idx = (S.idx % #S.items) + 1
  render(S.items[S.idx])
end

M.trigger = function()
  request(true)
end
M.accept = accept

return M
