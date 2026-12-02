-- nvim-ai-complete: inline completion client for the nvim-ai-complete daemon.
--
-- The daemon owns the HTTP client (warm connection pool) and speaks NDJSON
-- over stdio. This client debounces keystrokes, sends the context around the
-- cursor, renders streamed snapshots as inline ghost text, and inserts the
-- accepted candidate as a single undo step.
local M = {}

local uv = vim.uv or vim.loop
local ns = vim.api.nvim_create_namespace("nvim-ai-complete")

local opts = {
  bin = "nvim-ai-complete",
  debounce = 90,
  deadline_ms = 2500,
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
  timer = nil,
  ghost = nil,
  suggestion = nil,
  info = nil,
  done_id = 0,
  warned = false,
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

local function send(msg)
  if not S.job then
    return
  end
  pcall(vim.fn.chansend, S.job, vim.json.encode(msg) .. "\n")
end

local function clear_ghost()
  if S.ghost and S.buf and vim.api.nvim_buf_is_valid(S.buf) then
    pcall(vim.api.nvim_buf_del_extmark, S.buf, ns, S.ghost)
  end
  S.ghost = nil
end

local function render(text)
  clear_ghost()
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
  if not obj or obj.id ~= S.active then
    return
  end
  if obj.ev ~= "done" and obj.id == S.done_id then
    return
  end
  if not current_request() then
    return
  end
  if obj.op == "hello" then
    S.ready = obj.proto == 1
    if not S.ready and not S.warned then
      S.warned = true
      vim.notify("nvim-ai-complete: daemon protocol mismatch", vim.log.levels.WARN)
    end
    return
  end
  if obj.ev == "partial" then
    render(obj.text)
  elseif obj.ev == "done" then
    S.done_id = obj.id
    S.items = obj.items or {}
    S.idx = 1
    if S.items[1] then
      render(S.items[1])
    else
      clear_ghost()
    end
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
  S.job = vim.fn.jobstart({ opts.bin }, {
    stdin = "pipe",
    stdout_buffered = false,
    on_stdout = on_stdout,
    on_stderr = function() end,
    on_exit = function()
      S.job = nil
      S.ready = false
      S.recv = ""
      S.active = 0
      S.info = nil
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
  send({
    op = "complete",
    id = S.req,
    before = clip_chars(before, 6000, false),
    after = clip_chars(after, 1500, true),
    filetype = vim.bo.filetype,
    line_prefix = line:sub(1, col),
    node = node,
    deadline_ms = opts.deadline_ms,
  })
end

local function schedule()
  if S.timer then
    S.timer:stop()
  else
    S.timer = uv.new_timer()
  end
  S.timer:start(opts.debounce, 0, vim.schedule_wrap(request))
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

function M.setup(user)
  opts = vim.tbl_deep_extend("force", opts, user or {})
  local group = vim.api.nvim_create_augroup("nvim-ai-complete", { clear = true })

  vim.api.nvim_create_autocmd("InsertEnter", {
    group = group,
    callback = function()
      start()
    end,
  })
  vim.api.nvim_create_autocmd({ "TextChangedI", "TextChangedP" }, {
    group = group,
    callback = schedule,
  })
  vim.api.nvim_create_autocmd({ "InsertLeave", "BufLeave" }, {
    group = group,
    callback = function()
      clear_ghost()
      S.suggestion = nil
      S.info = nil
      send({ op = "cancel", id = S.active })
      S.active = 0
    end,
  })

  -- Only bind what the caller asked for; no defaults are invented here.
  local actions = { trigger = request, accept = accept, dismiss = M.dismiss, next = M.next }
  for action, lhs in pairs(opts.keymaps or {}) do
    if actions[action] and lhs ~= false then
      vim.keymap.set("i", lhs, actions[action], { desc = "AI completion: " .. action })
    end
  end

  M.opts = opts
  return M
end

function M.dismiss()
  clear_ghost()
  S.suggestion = nil
  send({ op = "cancel", id = S.active })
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
