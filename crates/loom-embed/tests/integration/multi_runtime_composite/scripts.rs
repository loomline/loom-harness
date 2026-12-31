pub(crate) const RPC_V2_SCRIPT: &str = r#"
import json
import os
import queue
import sys
import threading

out_lock = threading.Lock()
pending_lock = threading.Lock()
pending = {}
next_id = 200
bus_log = os.environ.get("LOOM_TEST_BUS_LOG", "")

def append_log(path, obj):
    if not path:
        return
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(obj) + "\n")
        fh.flush()

def send(msg):
    line = json.dumps(msg) + "\n"
    with out_lock:
        sys.stdout.write(line)
        sys.stdout.flush()

def invoke_host(method, params):
    global next_id
    q = queue.Queue(maxsize=1)
    with pending_lock:
        next_id += 1
        req_id = next_id
        pending[req_id] = q
    send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
    return q.get(timeout=5.0)

def handle_tool(req_id, params):
    call_id = params.get("call_id", "")
    call_lease = params.get("call_lease")
    name = params.get("name", "")
    args = params.get("args") or {}
    if name == "rpc_speak":
        resp = invoke_host("service/invoke", {
            "service": "voice.tts",
            "method": "speak",
            "params": {"text": args.get("text", "")},
            "call_id": call_id,
            "call_lease": call_lease,
        })
    elif name == "rpc_call_service":
        resp = invoke_host("service/invoke", {
            "service": args.get("service", ""),
            "method": args.get("method", ""),
            "params": args.get("params") or {},
            "call_id": call_id,
            "call_lease": call_lease,
        })
    else:
        send({"jsonrpc": "2.0", "id": req_id, "error": {
            "code": -32601,
            "message": f"unknown tool {name}",
        }})
        return
    if "error" in resp:
        err = resp["error"]
        send({"jsonrpc": "2.0", "id": req_id, "result": {
            "content": err.get("message", "service error"),
            "is_error": True,
            "structured_output": {"service_error": err},
        }})
    else:
        res = resp.get("result")
        send({"jsonrpc": "2.0", "id": req_id, "result": {
            "content": json.dumps(res),
            "structured_output": res,
        }})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "method" not in msg:
        resp_id = msg.get("id")
        with pending_lock:
            q = pending.pop(resp_id, None)
        if q is not None:
            q.put(msg)
        continue
    method = msg["method"]
    params = msg.get("params") or {}
    if "id" not in msg:
        if method == "bus/deliver":
            append_log(bus_log, params)
        elif method == "shutdown":
            sys.exit(0)
        continue
    req_id = msg["id"]
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {
            "protocol_version": 1,
            "api_version": 1,
            "tools": [
                {
                    "name": "rpc_speak",
                    "description": "Speak via host voice.tts from RPC",
                    "parameters": {
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"]
                    },
                    "read_only": False
                },
                {
                    "name": "rpc_call_service",
                    "description": "Invoke host service from RPC",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "service": {"type": "string"},
                            "method": {"type": "string"},
                            "params": {"type": "object"}
                        },
                        "required": ["service", "method"]
                    },
                    "read_only": False
                }
            ],
            "commands": [],
            "events": [],
            "hooks": [],
            "middlewares": [],
            "bus_topics": ["voice/state"],
            "custom_slots": {
                "voice_triggers": [{"phrase": "hey loom rpc", "source": "rpc"}]
            },
            "rpc_methods": []
        }})
    elif method == "tool/call":
        threading.Thread(target=handle_tool, args=(req_id, params), daemon=True).start()
    else:
        send({"jsonrpc": "2.0", "id": req_id, "error": {
            "code": -32601,
            "message": f"method not found: {method}",
        }})
"#;

pub(crate) const LUA_VOICE_SCRIPT: &str = r#"
local last_bus = nil

loom.bus.subscribe("voice/state", function(event, ctx)
  local payload = event.payload or {}
  last_bus = {
    topic = event.topic,
    generation = event.generation,
    phase = payload.phase,
  }
end)

loom.register_slot("voice_triggers", { phrase = "hey loom lua", source = "lua" })

loom.register_tool{
  name = "lua_speak",
  description = "Speak via host voice.tts service from isolated Lua",
  schema = {
    type = "object",
    properties = {
      text = { type = "string" },
    },
    required = { "text" },
  },
  read_only = false,
  execute = function(args, ctx)
    local out = ctx.invoke("voice.tts", "speak", { text = args.text })
    return loom.json.encode(out)
  end,
}

loom.register_tool{
  name = "lua_call_service",
  description = "Invoke an arbitrary host service from isolated Lua",
  schema = {
    type = "object",
    properties = {
      service = { type = "string" },
      method = { type = "string" },
      params = { type = "object" },
    },
    required = { "service", "method" },
  },
  read_only = false,
  execute = function(args, ctx)
    local out = ctx.invoke(args.service, args.method, args.params or {})
    return loom.json.encode(out)
  end,
}

loom.register_command{
  name = "lua_bus_state",
  description = "Return the last bus envelope delivered to lua-voice",
  execute = function()
    if last_bus == nil then
      return "none"
    end
    return loom.json.encode(last_bus)
  end,
}
"#;

pub(crate) const LUA_HOOK_SCRIPT: &str = r#"
loom.on("on_system_prompt", function(event, ctx)
  local sections = event.sections or {}
  sections[#sections + 1] = {
    id = "lua-isolated-hook",
    title = "Lua Hook",
    body = "lua-isolated-hook-marker",
  }
  return { sections = sections }
end)

loom.register_tool{
  name = "lua_note",
  description = "Return a note from isolated Lua",
  schema = {
    type = "object",
    properties = {
      text = { type = "string" },
    },
    required = { "text" },
  },
  read_only = true,
  annotations = {
    read_only_hint = true,
    destructive_hint = false,
    idempotent_hint = true,
    open_world_hint = false,
  },
  execute = function(args)
    return "note:" .. args.text
  end,
}
"#;
