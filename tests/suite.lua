-- nvim-ai-complete client tests. Runs nvim inside a tmux pane (real terminal,
-- real insert mode, real key input). Driven by tests/run.lua.
--
-- Requirements under test:
-- R1 Typing never requests; only the trigger key starts a request.
-- R2 While waiting, progress is visible at the cursor until content arrives.
-- R3 Streamed partials render as ghost text; the final item wins.
-- R4 Accept inserts the suggestion and clears the ghost.
-- R5 Next cycles items; dismiss cancels, clears ghost and progress.
-- R6 Pure cursor moves cancel; stale responses never render.
-- R7 Outcomes are reported: timeout/none/error/hello-error are never silent.
-- R8 Denied buffers never request; the keybindings exist.
-- R9 visible() reports whether a suggestion is showing, so a key shared with
--    another plugin (e.g. <CR>) can accept it or fall through.

local client = require("nvim-ai-complete")
local here = vim.env.TEST_DIR
local uv = vim.uv or vim.loop

vim.env.MOCK_SCRIPT = here .. "/scenario.json"
vim.env.MOCK_LOG = here .. "/mock.log"
vim.fn.delete(vim.env.MOCK_LOG)
vim.env.MOCK_HELLO_ERROR = "OPENAI_BASE_URL is not set"

vim.o.swapfile = false
local pid = vim.fn.getpid()
local spin_frames = { "⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏" }
local ns = vim.api.nvim_create_namespace("nvim-ai-complete")
local notifications = {}
vim.notify = function(msg)
  notifications[#notifications + 1] = tostring(msg)
end
local echos = {}
vim.api.nvim_echo = function(chunks)
  if chunks and chunks[1] and chunks[1][1] then
    echos[#echos + 1] = chunks[1][1]
  end
end

local results = {}
local bufcount = 0
local log_base = 0

local function record(ok, name, detail)
  results[#results + 1] = { ok = ok, name = name, detail = detail }
  -- results go to the file only; echoing long lines prompts for ENTER
end

local function check(cond, msg)
  if not cond then
    error(msg, 2)
  end
end

local function eq(got, want, what)
  if got ~= want then
    error(what .. ": got " .. vim.inspect(got) .. ", want " .. vim.inspect(want), 2)
  end
end

local function scenario(tbl)
  vim.fn.writefile({ vim.json.encode(tbl) }, vim.env.MOCK_SCRIPT)
end

local function messages()
  local out = {}
  for _, l in ipairs(vim.fn.readfile(vim.env.MOCK_LOG)) do
    local ok, m = pcall(vim.json.decode, l)
    if ok then
      out[#out + 1] = m
    end
  end
  return out
end

local function completes()
  local n = 0
  for _, m in ipairs(messages()) do
    if m.op == "complete" then
      n = n + 1
    end
  end
  return n
end

local function cancels()
  local n = 0
  for _, m in ipairs(messages()) do
    if m.op == "cancel" then
      n = n + 1
    end
  end
  return n
end

local function ghost()
  local marks = vim.api.nvim_buf_get_extmarks(0, ns, 0, -1, { details = true })
  return marks[1] and marks[1][4].virt_text[1][1] or nil
end

local function feed(k)
  vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes(k, true, false, true), "m", false)
end

local function new_buffer(lines, fname)
  bufcount = bufcount + 1
  local buf = vim.api.nvim_create_buf(false, false)
  vim.api.nvim_buf_set_name(buf, fname or ("/tmp/opencode/aic-test-" .. pid .. "-" .. bufcount .. ".lua"))
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.api.nvim_win_set_buf(0, buf)
  vim.bo.filetype = "lua"
  vim.api.nvim_win_set_cursor(0, { 2, 2 })
  vim.cmd("startinsert")
end

local function dismiss()
  vim.fn.maparg("<A-e>", "i", false, true).callback()
end

local function reset(test)
  log_base = completes()
  echos = {}
  dismiss()
end

local tests = {}
local function add_test(name, steps)
  tests[#tests + 1] = { name = name, steps = steps, failed = false }
end
local function at(ms, fn)
  return { at = ms, fn = fn }
end

client.setup({
  bin = { vim.v.progpath, "--headless", "--clean", "-l", here .. "/mock.lua" },
  ttft_ms = 1234,
  deadline_ms = 4000,
  calibrate_samples = 3,
  calibrate_timeout_ms = 600,
  keymaps = { trigger = "<S-Tab>", accept = "<A-A>", next = "<A-]>", dismiss = "<A-e>" },
})

-- InsertEnter starts the daemon, which answers hello with the config error.
add_test("hello config error is reported", {
  at(0, function()
    check(#notifications > 0, "hello error was silent")
    check(notifications[1]:find("OPENAI_BASE_URL", 1, true), "wrong message: " .. notifications[1])
  end),
})

add_test("keymaps are bound", {
  at(0, function()
    for _, k in ipairs({ "<S-Tab>", "<A-A>", "<A-]>", "<A-e>" }) do
      check(vim.fn.maparg(k, "i", false, true).callback ~= nil, "missing map " .. k)
    end
    eq(vim.api.nvim_get_mode().mode, "i", "insert mode")
  end),
})

add_test("typing does not request", {
  at(0, function()
    scenario({ { events = { { delay_ms = 10, ev = "done", reason = "ok", items = { "unexpected" } } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("xyz")
  end),
  at(400, function()
    eq(completes() - log_base, 0, "complete requests after typing")
    eq(client.busy(), false, "busy after typing")
    eq(ghost(), nil, "ghost after typing")
    eq(vim.api.nvim_get_current_line(), "  xyz", "typed text")
  end),
})

add_test("progress spinner until first partial, then ghost", {
  at(0, function()
    scenario({ { events = {
      { delay_ms = 250, ev = "partial", idx = 0, text = "return a + b" },
      { delay_ms = 100, ev = "done", reason = "ok", items = { "return a + b" } },
    } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(250, function()
    eq(client.busy(), true, "busy during wait")
    local v = ghost()
    check(v ~= nil and vim.tbl_contains(spin_frames, v), "spinner extmark during wait, got " .. tostring(v))
  end),
  at(800, function()
    eq(client.busy(), false, "busy after done")
    eq(ghost(), "return a + b", "final ghost")
    eq(completes() - log_base, 1, "request count")
  end),
})

add_test("partials stream", {
  at(0, function()
    scenario({ { events = {
      { delay_ms = 60, ev = "partial", idx = 0, text = "return a" },
      { delay_ms = 60, ev = "partial", idx = 0, text = "return a + b" },
      { delay_ms = 60, ev = "done", reason = "ok", items = { "return a + b" } },
    } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(320, function()
    eq(ghost(), "return a + b", "second partial")
  end),
  at(700, function()
    eq(client.busy(), false, "idle after stream")
  end),
})

add_test("accept inserts and clears ghost", {
  at(0, function()
    scenario({ { events = { { delay_ms = 30, ev = "done", reason = "ok", items = { "return a + b" } } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(400, function()
    feed("<A-A>")
  end),
  at(550, function()
    eq(vim.api.nvim_get_current_line(), "  return a + b", "accepted line")
    eq(ghost(), nil, "ghost after accept")
    eq(client.busy(), false, "busy after accept")
  end),
})

add_test("visible tracks the pending suggestion", {
  at(0, function()
    scenario({ { events = { { delay_ms = 150, ev = "done", reason = "ok", items = { "return a + b" } } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    eq(client.visible(), false, "visible before the trigger")
    feed("<S-Tab>")
  end),
  at(180, function()
    eq(client.busy(), true, "busy while waiting")
    eq(client.visible(), false, "visible while only the spinner shows")
  end),
  at(400, function()
    eq(client.visible(), true, "visible with a rendered ghost")
    feed("<A-A>")
  end),
  at(550, function()
    eq(client.visible(), false, "visible after accept")
  end),
})

add_test("next cycles items", {
  at(0, function()
    scenario({ { events = { { delay_ms = 30, ev = "done", reason = "ok", items = { "return a + b", "return a+b" } } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(400, function()
    eq(ghost(), "return a + b", "first item")
    feed("<A-]>")
  end),
  at(550, function()
    eq(ghost(), "return a+b", "second item")
    feed("<A-A>")
  end),
  at(700, function()
    eq(vim.api.nvim_get_current_line(), "  return a+b", "accepted second item")
  end),
})

local dismiss_before = 0
add_test("dismiss cancels and clears", {
  at(0, function()
    scenario({ { events = {
      { delay_ms = 40, ev = "partial", idx = 0, text = "return a + b" },
      { delay_ms = 900, ev = "done", reason = "ok", items = { "return a + b" } },
    } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(350, function()
    eq(ghost(), "return a + b", "partial rendered")
    dismiss_before = cancels()
    feed("<A-e>")
  end),
  at(550, function()
    eq(client.busy(), false, "busy after dismiss")
    eq(ghost(), nil, "ghost after dismiss")
    check(cancels() > dismiss_before, "no cancel sent")
  end),
  at(1400, function()
    eq(ghost(), nil, "late done after dismiss rendered a ghost")
  end),
})

add_test("cursor move cancels and stale responses do not render", {
  at(0, function()
    scenario({ { events = {
      { delay_ms = 40, ev = "partial", idx = 0, text = "return a + b" },
      { delay_ms = 900, ev = "done", reason = "ok", items = { "return a + b" } },
    } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(350, function()
    eq(ghost(), "return a + b", "partial rendered")
  end),
  at(450, function()
    vim.api.nvim_win_set_cursor(0, { 1, 0 })
  end),
  at(600, function()
    eq(client.busy(), false, "busy after cursor move")
    eq(ghost(), nil, "ghost after cursor move")
    check(cancels() > 0, "no cancel sent on cursor move")
  end),
  at(1500, function()
    eq(ghost(), nil, "stale done rendered a ghost")
  end),
})

add_test("retrigger supersedes the previous request", {
  at(0, function()
    scenario({
      { events = {
        { delay_ms = 400, ev = "partial", idx = 0, text = "STALETEXT" },
        { delay_ms = 600, ev = "done", reason = "ok", items = { "STALETEXT" } },
      } },
      { events = { { delay_ms = 30, ev = "done", reason = "ok", items = { "return a + b" } } } },
    })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(200, function()
    feed("<S-Tab>")
  end),
  at(700, function()
    eq(ghost(), "return a + b", "latest result")
  end),
  at(1600, function()
    eq(ghost(), "return a + b", "stale result overwrote the latest one")
  end),
})

add_test("timeout is reported", {
  at(0, function()
    notifications = {}
    scenario({ { events = { { delay_ms = 30, ev = "done", reason = "timeout", items = {}, error = vim.NIL } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(500, function()
    eq(client.busy(), false, "busy after timeout")
    check(#notifications > 0, "timeout was silent")
    check(notifications[1]:find("NvimAiCompleteCalibrate", 1, true), "no recalibrate advice: " .. notifications[1])
  end),
})

add_test("empty result is reported", {
  at(0, function()
    notifications = {}
    scenario({ { events = { { delay_ms = 30, ev = "done", reason = "none", items = {}, error = vim.NIL } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(500, function()
    check(#notifications > 0, "empty result was silent")
  end),
})

add_test("request carries the ttft parameter", {
  at(0, function()
    scenario({ { events = { { delay_ms = 20, ev = "done", reason = "ok", items = { "x" } } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(500, function()
    local last
    for _, m in ipairs(messages()) do
      if m.op == "complete" then
        last = m
      end
    end
    check(last ~= nil, "no request logged")
    eq(last.ttft_ms, 1234, "ttft_ms in request")
  end),
})

add_test("calibrate command reports latency", {
  at(0, function()
    notifications = {}
    scenario({ { events = {
      { delay_ms = 20, ev = "calibration", sample = 1, samples = 3, ttft_ms = 900 },
      { delay_ms = 20, ev = "calibration", sample = 2, samples = 3, ttft_ms = 950 },
      { delay_ms = 20, ev = "done", reason = "ok", items = {},
        ttft_ms = 900, calibration = { samples = 3, ttft_p50 = 900, ttft_p90 = 5000 } },
    } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    vim.cmd("NvimAiCompleteCalibrate")
    local ack = table.concat(echos, "\n")
    check(ack:find("calibrating 0/3", 1, true), "no immediate status: " .. ack)
  end),
  at(600, function()
    eq(client.busy(), false, "busy after calibration")
    local progress = table.concat(echos, "\n")
    check(progress:find("1/3", 1, true), "no sample progress: " .. progress)
    local found = false
    for _, m in ipairs(notifications) do
      if m:find("calibrated", 1, true) and m:find("5000", 1, true) and m:find("budget 6200", 1, true) then
        found = true
      end
    end
    check(found, "no calibration summary: " .. vim.inspect(notifications))
    local saw = false
    for _, m in ipairs(messages()) do
      if m.op == "calibrate" then
        saw = true
      end
    end
    check(saw, "no calibrate op sent")
  end),
})

add_test("calibrated p90 extends the budget", {
  at(0, function()
    scenario({ { events = { { delay_ms = 20, ev = "done", reason = "ok", items = { "x" } } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(500, function()
    local last
    for _, m in ipairs(messages()) do
      if m.op == "complete" then
        last = m
      end
    end
    eq(last.deadline_ms, 6200, "calibrated budget")
  end),
})

add_test("calibration watchdog reports silence", {
  at(0, function()
    notifications = {}
    scenario({ { events = {} } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    vim.cmd("NvimAiCompleteCalibrate")
  end),
  at(900, function()
    eq(client.busy(), false, "busy after watchdog")
    local found = false
    for _, m in ipairs(notifications) do
      if m:find("calibration timed out", 1, true) then
        found = true
      end
    end
    check(found, "watchdog was silent: " .. vim.inspect(notifications))
  end),
})

add_test("errors are reported", {
  at(0, function()
    notifications = {}
    scenario({ { events = { { delay_ms = 30, ev = "done", reason = "error", items = {}, error = "HTTP 500: upstream" } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(500, function()
    check(#notifications > 0, "error was silent")
    check(notifications[1]:find("HTTP 500", 1, true), "error text not shown")
  end),
})

add_test("denied buffer does not request", {
  at(0, function()
    scenario({ { events = { { delay_ms = 10, ev = "done", reason = "ok", items = { "x" } } } } })
    new_buffer({ "KEY=secret", "KEY2=" }, "/tmp/opencode/aic-denied.env")
    vim.api.nvim_win_set_cursor(0, { 2, 5 })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(500, function()
    eq(completes() - log_base, 0, "complete requests on .env")
    eq(client.busy(), false, "busy on .env")
  end),
})

add_test("multiline suggestion inserts all lines", {
  at(0, function()
    scenario({ { events = { { delay_ms = 30, ev = "done", reason = "ok", items = { "return a + b\n  -- done" } } } } })
    new_buffer({ "function M.add(a, b)", "  " })
  end),
  at(100, function()
    feed("<S-Tab>")
  end),
  at(400, function()
    feed("<A-A>")
  end),
  at(550, function()
    local lines = vim.api.nvim_buf_get_lines(0, 1, 3, false)
    eq(lines[1], "  return a + b", "first line")
    eq(lines[2], "  -- done", "second line")
  end),
})

-- Schedule every test's steps at absolute offsets; the terminal's main loop is
-- live here, so insert mode and key input are real.
local base = 400
for _, test in ipairs(tests) do
  local last = 0
  for _, step in ipairs(test.steps) do
    last = math.max(last, step.at)
    vim.defer_fn(function()
      if test.failed then
        return
      end
      local ok, err = pcall(function()
        if not test.started then
          test.started = true
          reset(test)
        end
        step.fn()
      end)
      if not ok then
        test.failed = true
        record(false, test.name, err)
      end
    end, base + step.at)
  end
  vim.defer_fn(function()
    if not test.failed then
      record(true, test.name)
    end
  end, base + last + 120)
  base = base + last + 400
end

vim.defer_fn(function()
  local failed = 0
  for _, r in ipairs(results) do
    if not r.ok then
      failed = failed + 1
    end
  end
  local lines = { string.format("%d passed, %d failed", #results - failed, failed) }
  vim.api.nvim_echo({ { lines[1] } }, false, {})
  for _, r in ipairs(results) do
    lines[#lines + 1] = (r.ok and "ok   " or "FAIL ") .. r.name .. (r.detail and (": " .. r.detail) or "")
  end
  vim.fn.writefile(lines, here .. "/results.txt")
  vim.cmd("qa!")
end, base + 300)

vim.cmd("startinsert")
