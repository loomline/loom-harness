-- Reference Lua extension package showing the common extension surfaces:
-- a tool with declarative metadata, commands, durable extension state, a UI
-- status descriptor, and best-effort event bus publish/subscribe.

local last_echo = nil

-- Load-time subscription: topic segments must be non-empty and slash-separated.
loom.bus.subscribe("hello/echo", function(event, ctx)
  local payload = event.payload or {}
  last_echo = tostring(payload.name or "")
end)

loom.register_tool{
  name = "hello_echo",
  description = "Greet a name (loom-hello example tool with metadata).",
  schema = {
    type = "object",
    properties = {
      name = { type = "string", description = "Name to greet" },
    },
    required = {},
  },
  execution_mode = "parallel",
  exposure = "direct",
  namespace = "hello",
  default_active = true,
  read_only = true,
  annotations = {
    read_only_hint = true,
    destructive_hint = false,
    idempotent_hint = true,
    open_world_hint = false,
  },
  execute = function(args, ctx)
    local name = "world"
    if type(args) == "table" and type(args.name) == "string" and args.name ~= "" then
      name = args.name
    end
    return "hello, " .. name
  end,
}

loom.register_command{
  name = "hello",
  description = "Greet someone, record state, set a status descriptor, and announce it",
  execute = function(args, ctx)
    local name = "world"
    if type(args) == "string" then
      local trimmed = args:match("^%s*(.-)%s*$")
      if trimmed ~= "" then
        name = trimmed
      end
    end
    local entry_id = loom.set_state{
      key = "hello.greeting",
      value = { name = name, greeting = "hello, " .. name },
      status = { text = "hello: " .. name, level = "success" },
    }
    loom.ui.descriptor{
      id = "hello-status",
      slot = "status",
      text = "hello, " .. name,
      title = "Hello",
      detail = "loom-hello example",
      level = "info",
    }
    loom.bus.publish("hello/announce", { name = name, entry_id = entry_id })
    return "hello, " .. name
  end,
}

loom.register_command{
  name = "hello-bus",
  description = "Report the last name delivered on the hello/echo bus topic",
  execute = function()
    if last_echo == nil then
      return "no hello/echo messages"
    end
    return "last echo: " .. last_echo
  end,
}
