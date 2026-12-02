-- Test driver: runs tests/suite.lua in nvim inside a tmux pane (real terminal
-- required for insert mode), waits for results, exits nonzero on failure.
--
--   TEST_DIR=<repo>/tests nvim --headless -u NONE -c 'luafile <repo>/tests/run.lua'
local here = vim.env.TEST_DIR
if not here then
  error("set TEST_DIR to the tests directory", 0)
end

local result = here .. "/results.txt"
local session = "aic-test-" .. vim.fn.getpid()
vim.fn.delete(result)
vim.fn.delete(here .. "/mock.log")
vim.fn.delete(here .. "/scenario.json")

local nvimdir = vim.fn.fnamemodify(here .. "/../nvim", ":p")
local job = vim.fn.jobstart({
  "tmux", "new-session", "-d", "-s", session, "-x", "110", "-y", "30",
  "-e", "TEST_DIR=" .. here,
  vim.v.progpath, "--clean", "--cmd", "set rtp^=" .. nvimdir,
  "-c", "luafile " .. here .. "/suite.lua",
}, { stdout_buffered = true })
if job <= 0 then
  print("FAIL could not start tmux session")
  vim.cmd("cquit 1")
end

local finished = vim.wait(120000, function()
  return vim.fn.filereadable(result) == 1
end, 200)
vim.fn.system({ "tmux", "kill-session", "-t", session })

if not finished then
  print("FAIL suite did not finish within 120s")
  vim.cmd("cquit 1")
end

local lines = vim.fn.readfile(result)
for _, l in ipairs(lines) do
  print(l)
end
local failed = lines[1] and lines[1]:match("(%d+) failed") or "1"
if failed ~= "0" then
  vim.cmd("cquit 1")
end
vim.cmd("qa!")
