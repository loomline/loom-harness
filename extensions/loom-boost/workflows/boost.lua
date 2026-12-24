-- @name boost
-- @description Configurable implement -> challenge/fix -> independent verify multi-round pipeline

local DEFAULT_MAX_ROUNDS = 2
local DEFAULT_IMPLEMENTER = "boost-implementer"
local DEFAULT_CHALLENGER = "boost-challenger"
local DEFAULT_VERIFIER = "boost-verifier"

local function trim(text)
  if type(text) ~= "string" then
    return ""
  end
  return (text:match("^%s*(.-)%s*$")) or ""
end

local function positive_int(value, fallback)
  if type(value) == "number" and value >= 1 and math.floor(value) == value then
    return value
  end
  return fallback
end

local function non_empty_string(value, fallback)
  if type(value) == "string" then
    local trimmed = trim(value)
    if trimmed ~= "" then
      return trimmed
    end
  end
  return fallback
end

local function parse_perspectives(raw)
  local list = {}
  if type(raw) == "table" then
    for i = 1, #raw do
      local item = raw[i]
      if type(item) == "string" then
        local trimmed = trim(item)
        if trimmed ~= "" then
          list[#list + 1] = trimmed
        end
      end
    end
  end
  return list
end

local function slugify(text)
  local slug = trim(text):lower():gsub("[^a-z0-9]+", "-"):gsub("^-+", ""):gsub("-+$", "")
  if slug == "" then
    return "perspective"
  end
  return slug
end

local function first_output(stage_result)
  if type(stage_result) ~= "table" or type(stage_result.items) ~= "table" then
    return ""
  end
  local item = stage_result.items[1]
  if type(item) ~= "table" or type(item.output) ~= "string" then
    return ""
  end
  return item.output
end

local function format_criteria(criteria)
  if type(criteria) == "string" then
    local trimmed = trim(criteria)
    if trimmed ~= "" then
      return trimmed
    end
    return ""
  end
  if type(criteria) == "table" then
    local lines = {}
    for i = 1, #criteria do
      local item = trim(tostring(criteria[i] or ""))
      if item ~= "" then
        lines[#lines + 1] = "- " .. item
      end
    end
    return table.concat(lines, "\n")
  end
  return ""
end

local function item_reports_issues(item)
  if type(item) ~= "table" or not item.ok then
    return true
  end
  local upper = trim(item.output or ""):upper()
  if upper == "" then
    return true
  end
  if upper:find("NEEDS_FIX", 1, true)
    or upper:find("NEEDS_WORK", 1, true)
    or upper:find("NOT_CLEAN", 1, true)
    or upper:find("NOT CLEAN", 1, true)
  then
    return true
  end
  if upper:find("^CLEAN%f[%W]") or upper:find("^PASS%f[%W]") then
    return false
  end
  if upper:find("ISSUES", 1, true) and not upper:find("NO ISSUES", 1, true) then
    return true
  end
  if upper:find("%f[%a]CLEAN%f[%A]") or upper:find("%f[%a]PASS%f[%A]") then
    return false
  end
  return true
end

local function collect_challenge_feedback(stage_result)
  local issues = {}
  local has_issue = false
  local items = (type(stage_result) == "table" and type(stage_result.items) == "table")
    and stage_result.items
    or {}

  if #items == 0 then
    return true, "Challenger produced no results."
  end

  for i = 1, #items do
    local item = items[i]
    local label = non_empty_string(item and item.id, "challenge-" .. tostring(i))
    if item_reports_issues(item) then
      has_issue = true
      local detail = ""
      if type(item) == "table" and type(item.output) == "string" and trim(item.output) ~= "" then
        detail = trim(item.output)
      elseif type(item) == "table" and item.error ~= nil then
        detail = "error: " .. loom.json.encode(item.error)
      else
        detail = "unspecified challenge issue"
      end
      issues[#issues + 1] = "[" .. label .. "]\n" .. detail
    end
  end

  return has_issue, table.concat(issues, "\n\n")
end

local function parse_verify_verdict(stage_result)
  if type(stage_result) ~= "table" or type(stage_result.items) ~= "table" then
    return false, "ERROR", ""
  end
  local item = stage_result.items[1]
  if type(item) ~= "table" or not item.ok then
    local detail = (type(item) == "table" and item.error ~= nil)
      and loom.json.encode(item.error)
      or "verifier failed"
    return false, "ERROR", detail
  end
  local raw_output = trim(item.output or "")
  local upper = raw_output:upper()
  if upper:find("NEEDS_WORK", 1, true)
    or upper:find("NEEDS_FIX", 1, true)
    or upper:find("NOT_VERIFIED", 1, true)
    or upper:find("NOT VERIFIED", 1, true)
    or upper:find("UNVERIFIED", 1, true)
    or upper:find("FAIL", 1, true)
  then
    return false, "NEEDS_WORK", raw_output
  end
  if upper:find("^VERIFIED%f[%W]") or upper:find("%f[%a]VERIFIED%f[%A]") then
    return true, "VERIFIED", raw_output
  end
  return false, "NEEDS_WORK", raw_output
end

local input = type(workflow.input) == "table" and workflow.input or {}
local task = trim(input.task or "")
if task == "" then
  error("boost workflow requires non-empty input.task")
end

local max_rounds = positive_int(input.max_rounds, DEFAULT_MAX_ROUNDS)
local implementer = non_empty_string(input.implementer, DEFAULT_IMPLEMENTER)
local challenger = non_empty_string(input.challenger, DEFAULT_CHALLENGER)
local verifier = non_empty_string(input.verifier, DEFAULT_VERIFIER)
local perspectives = parse_perspectives(input.challenge_perspectives)
local fail_fast = input.fail_fast == true
local criteria_text = format_criteria(input.acceptance_criteria)

local function build_implement_prompt(round, prior_feedback)
  local parts = {
    "Boost round " .. tostring(round) .. " of " .. tostring(max_rounds) .. " — implement the task below.",
    "",
    "Task:",
    task,
  }
  if criteria_text ~= "" then
    parts[#parts + 1] = ""
    parts[#parts + 1] = "Acceptance criteria:"
    parts[#parts + 1] = criteria_text
  end
  if prior_feedback ~= "" then
    parts[#parts + 1] = ""
    parts[#parts + 1] = "Feedback from the previous round to resolve:"
    parts[#parts + 1] = prior_feedback
  end
  return table.concat(parts, "\n")
end

local function build_challenge_prompt(round, perspective, impl_output)
  local parts = {
    "Boost round " .. tostring(round) .. " challenge review.",
  }
  if perspective ~= "" then
    parts[#parts + 1] = "Perspective: " .. perspective
  end
  parts[#parts + 1] = ""
  parts[#parts + 1] = "Task:"
  parts[#parts + 1] = task
  if criteria_text ~= "" then
    parts[#parts + 1] = ""
    parts[#parts + 1] = "Acceptance criteria:"
    parts[#parts + 1] = criteria_text
  end
  parts[#parts + 1] = ""
  parts[#parts + 1] = "Implementation summary:"
  parts[#parts + 1] = impl_output
  parts[#parts + 1] = ""
  parts[#parts + 1] = "Reply starting with CLEAN if no actionable issues remain, or NEEDS_FIX with concrete findings."
  return table.concat(parts, "\n")
end

local function build_fix_prompt(round, impl_output, feedback)
  local parts = {
    "Boost round " .. tostring(round) .. " fix — address every finding from the challenger review.",
    "",
    "Task:",
    task,
  }
  if criteria_text ~= "" then
    parts[#parts + 1] = ""
    parts[#parts + 1] = "Acceptance criteria:"
    parts[#parts + 1] = criteria_text
  end
  parts[#parts + 1] = ""
  parts[#parts + 1] = "Current implementation summary:"
  parts[#parts + 1] = impl_output
  parts[#parts + 1] = ""
  parts[#parts + 1] = "Challenger findings:"
  parts[#parts + 1] = feedback
  return table.concat(parts, "\n")
end

local function build_verify_prompt(round, latest_output)
  local parts = {
    "Boost round " .. tostring(round) .. " independent verification.",
    "",
    "Task:",
    task,
  }
  if criteria_text ~= "" then
    parts[#parts + 1] = ""
    parts[#parts + 1] = "Acceptance criteria:"
    parts[#parts + 1] = criteria_text
  end
  parts[#parts + 1] = ""
  parts[#parts + 1] = "Latest implementation/fix output:"
  parts[#parts + 1] = latest_output
  parts[#parts + 1] = ""
  parts[#parts + 1] = "Reply starting with VERIFIED when every criterion is satisfied, or NEEDS_WORK with specific gaps."
  return table.concat(parts, "\n")
end

local history = {}
local verified = false
local rounds_run = 0
local skipped_fix_rounds = 0
local last_verdict = "NEEDS_WORK"
local last_impl_output = ""
local prior_feedback = ""
local cancelled = false

for round = 1, max_rounds do
  rounds_run = round
  local round_impl_output = ""
  local round_fix_ran = false
  local round_fix_skipped = false
  local round_challenge_issues = false
  local round_feedback = ""
  local round_verdict = "NEEDS_WORK"
  local round_verifier_output = ""
  local round_verified = false

  local result = loom.pipeline({
    {
      id = "implement-r" .. tostring(round),
      subagent = implementer,
      prompt = build_implement_prompt(round, prior_feedback),
    },
    function(prev, _ctx)
      round_impl_output = first_output(prev)
      if #perspectives > 1 then
        local specs = {}
        for i = 1, #perspectives do
          local p = perspectives[i]
          specs[#specs + 1] = {
            id = "challenge-r" .. tostring(round) .. "-" .. slugify(p),
            subagent = challenger,
            prompt = build_challenge_prompt(round, p, round_impl_output),
          }
        end
        return {
          parallel = specs,
          fail_fast = fail_fast,
        }
      end
      local single = perspectives[1] or ""
      return {
        id = "challenge-r" .. tostring(round),
        subagent = challenger,
        prompt = build_challenge_prompt(round, single, round_impl_output),
      }
    end,
    function(prev, _ctx)
      local has_issue, feedback = collect_challenge_feedback(prev)
      round_challenge_issues = has_issue
      round_feedback = feedback
      if not has_issue then
        round_fix_skipped = true
        skipped_fix_rounds = skipped_fix_rounds + 1
        return nil
      end
      round_fix_ran = true
      return {
        id = "fix-r" .. tostring(round),
        subagent = implementer,
        prompt = build_fix_prompt(round, round_impl_output, feedback),
      }
    end,
    function(prev, _ctx)
      if round_fix_ran then
        round_impl_output = first_output(prev)
      end
      return {
        id = "verify-r" .. tostring(round),
        subagent = verifier,
        prompt = build_verify_prompt(round, round_impl_output),
      }
    end,
    function(prev, _ctx)
      round_verified, round_verdict, round_verifier_output = parse_verify_verdict(prev)
      return prev
    end,
  }, { fail_fast = fail_fast })

  last_impl_output = round_impl_output
  last_verdict = round_verdict

  history[#history + 1] = {
    round = round,
    challenge_found_issues = round_challenge_issues,
    fix_ran = round_fix_ran,
    fix_skipped = round_fix_skipped,
    verdict = round_verdict,
    verified = round_verified,
    verifier_output = round_verifier_output,
  }

  if result.cancelled then
    cancelled = true
    verified = false
    last_verdict = "CANCELLED"
    break
  end

  if round_verified then
    verified = true
    break
  end

  prior_feedback = round_verifier_output ~= "" and round_verifier_output or round_feedback
end

return {
  verified = verified,
  cancelled = cancelled,
  rounds = rounds_run,
  max_rounds = max_rounds,
  skipped_fix_rounds = skipped_fix_rounds,
  last_verdict = last_verdict,
  last_output = last_impl_output,
  history = history,
}
