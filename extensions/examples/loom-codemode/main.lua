-- Codemode example package: a Lua extension that builds composite workflows
-- from host tools through ctx.execute_tool. Every nested call still passes
-- through the host's tool policy, permission checks, ordering, and depth and
-- cancellation limits. Core embeds no second scripting engine; "codemode" here
-- is ordinary Lua orchestrating host tool calls.

local function text_of(result)
  if type(result) ~= "table" then
    return ""
  end
  local content = result.content
  if type(content) == "table" and content[1] and content[1].text ~= nil then
    return tostring(content[1].text)
  end
  return ""
end

loom.register_tool{
  name = "codemode_run",
  description = "Run ordered host tool steps through ctx.execute_tool and return their results.",
  schema = {
    type = "object",
    properties = {
      steps = {
        type = "array",
        items = {
          type = "object",
          properties = {
            tool = { type = "string", description = "Host tool name" },
            arguments = { type = "object", description = "Tool arguments" },
          },
          required = { "tool" },
        },
      },
      stop_on_error = { type = "boolean", description = "Stop after the first error result" },
    },
    required = { "steps" },
  },
  execution_mode = "sequential",
  exposure = "direct",
  namespace = "codemode",
  default_active = true,
  annotations = {
    read_only_hint = false,
    destructive_hint = false,
    idempotent_hint = false,
    open_world_hint = false,
  },
  execute = function(args, ctx)
    local steps = args.steps
    if type(steps) ~= "table" then
      return { error = "codemode_run requires a steps array" }
    end
    local results = {}
    local stopped_early = false
    for _, step in ipairs(steps) do
      local name = nil
      if type(step) == "table" then
        name = step.tool
      end
      if type(name) ~= "string" or name == "" then
        return { error = "each step requires a non-empty tool name" }
      end
      local step_args = step.arguments
      if type(step_args) ~= "table" then
        step_args = {}
      end
      local result = ctx.execute_tool(name, step_args)
      local entry = {
        tool = name,
        is_error = result.is_error == true,
        text = text_of(result),
      }
      if result.error ~= nil then
        entry.error = tostring(result.error)
      end
      if result.structured_output ~= nil then
        entry.structured_output = result.structured_output
      end
      results[#results + 1] = entry
      if entry.is_error and args.stop_on_error == true then
        stopped_early = true
        break
      end
    end
    return {
      completed = #results,
      requested = #steps,
      stopped_early = stopped_early,
      results = results,
    }
  end,
}

loom.register_command{
  name = "codemode",
  description = "Run one host tool by name through ctx.execute_tool with empty arguments",
  execute = function(args, ctx)
    local name = ""
    if type(args) == "string" then
      name = args:match("^%s*(.-)%s*$")
    end
    if name == "" then
      return "usage: /codemode <host-tool-name>"
    end
    local result = ctx.execute_tool(name, {})
    if result.is_error then
      return "error: " .. tostring(result.error or text_of(result))
    end
    return text_of(result)
  end,
}
