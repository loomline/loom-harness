-- Bundled loom-boost extension: configurable implement -> challenge/fix ->
-- independent verify multi-round workflow command and metadata.

local DEFAULT_CONFIG = {
  max_rounds = 2,
  implementer = "boost-implementer",
  challenger = "boost-challenger",
  verifier = "boost-verifier",
  challenge_perspectives = {},
  fail_fast = false,
}

local function trim(text)
  if type(text) ~= "string" then
    return ""
  end
  return (text:match("^%s*(.-)%s*$")) or ""
end

local function effective_config(ctx)
  local raw = (type(ctx) == "table" and type(ctx.config) == "table") and ctx.config or {}
  local max_rounds = DEFAULT_CONFIG.max_rounds
  if type(raw.max_rounds) == "number" and raw.max_rounds >= 1 and math.floor(raw.max_rounds) == raw.max_rounds then
    max_rounds = raw.max_rounds
  end
  local perspectives = {}
  if type(raw.challenge_perspectives) == "table" then
    for i = 1, #raw.challenge_perspectives do
      local item = raw.challenge_perspectives[i]
      if type(item) == "string" and trim(item) ~= "" then
        perspectives[#perspectives + 1] = trim(item)
      end
    end
  end
  return {
    max_rounds = max_rounds,
    implementer = (type(raw.implementer) == "string" and trim(raw.implementer) ~= "")
      and trim(raw.implementer)
      or DEFAULT_CONFIG.implementer,
    challenger = (type(raw.challenger) == "string" and trim(raw.challenger) ~= "")
      and trim(raw.challenger)
      or DEFAULT_CONFIG.challenger,
    verifier = (type(raw.verifier) == "string" and trim(raw.verifier) ~= "")
      and trim(raw.verifier)
      or DEFAULT_CONFIG.verifier,
    challenge_perspectives = perspectives,
    fail_fast = raw.fail_fast == true,
  }
end

local function format_summary(cfg, task)
  local perspectives_text = (#cfg.challenge_perspectives > 0)
    and table.concat(cfg.challenge_perspectives, ", ")
    or "(single default challenge)"
  local lines = {
    "Boost workflow: boost (workflows/boost.lua)",
    "Roles:",
    "  implementer: " .. cfg.implementer,
    "  challenger:  " .. cfg.challenger,
    "  verifier:    " .. cfg.verifier,
    "Config:",
    "  max_rounds:             " .. tostring(cfg.max_rounds),
    "  challenge_perspectives: " .. perspectives_text,
    "  fail_fast:              " .. tostring(cfg.fail_fast),
  }
  if task ~= "" then
    lines[#lines + 1] = "Invocation input:"
    lines[#lines + 1] = loom.json.encode({
      task = task,
      max_rounds = cfg.max_rounds,
      implementer = cfg.implementer,
      challenger = cfg.challenger,
      verifier = cfg.verifier,
      challenge_perspectives = (#cfg.challenge_perspectives > 0) and cfg.challenge_perspectives or nil,
      fail_fast = cfg.fail_fast,
    })
  else
    lines[#lines + 1] = "Usage: /boost [status|<task description>]"
  end
  return table.concat(lines, "\n")
end

loom.register_command({
  name = "boost",
  description = "Show active Boost workflow config, roles, and invocation summary",
  argument_hint = "[status|<task>]",
  execute = function(args, ctx)
    local cfg = effective_config(ctx)
    local trimmed = trim(args or "")
    if trimmed == "" or trimmed == "status" then
      return format_summary(cfg, "")
    end
    return format_summary(cfg, trimmed)
  end,
})
