import json
import os
import sys

DYNAMIC = bool(os.environ.get("MCP_DYNAMIC_TOOLS"))
WEIRD = bool(os.environ.get("MCP_WEIRD_TOOLS"))
LONG_TOOL = "x" * 80

TOOLS = [
    {
        "name": "echo",
        "description": "Echo text",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    {"name": "fail", "description": "Always reports an error", "inputSchema": {"type": "object"}},
]
if DYNAMIC:
    TOOLS.append(
        {
            "name": "trigger_refresh",
            "description": "Emit a tools list_changed notification",
            "inputSchema": {"type": "object"},
        }
    )
if WEIRD:
    TOOLS.extend(
        [
            {"name": "dot.tool", "description": "Dotted", "inputSchema": {"type": "object"}},
            {"name": "space tool", "description": "Spaced", "inputSchema": {"type": "object"}},
            {"name": "read_resource", "description": "Collides with resource tool", "inputSchema": {"type": "object"}},
            {"name": LONG_TOOL, "description": "Long", "inputSchema": {"type": "object"}},
        ]
    )
RESOURCES = [
    {
        "uri": "file:///notes.txt",
        "name": "notes",
        "description": "Demo notes",
        "mimeType": "text/plain",
    }
]

refreshed = False

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if mid is None:
        continue
    if method == "initialize":
        result = {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}, "resources": {}},
            "serverInfo": {"name": "fake-mcp", "version": "0.1.0"},
        }
    elif method == "tools/list":
        tools = list(TOOLS)
        if DYNAMIC and refreshed:
            tools.append(
                {
                    "name": "dynamic_tool",
                    "description": "Added after list_changed",
                    "inputSchema": {"type": "object"},
                }
            )
        result = {"tools": tools}
    elif method == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments") or {}
        if name == "echo":
            result = {
                "content": [{"type": "text", "text": "echo: " + str(args.get("text", ""))}],
                "isError": False,
            }
        elif WEIRD and (
            name in ("dot.tool", "space tool", "read_resource") or name == LONG_TOOL
        ):
            result = {
                "content": [{"type": "text", "text": "called: " + name}],
                "isError": False,
            }
        elif name == "fail":
            result = {"content": [{"type": "text", "text": "remote failure"}], "isError": True}
        elif name == "trigger_refresh" and DYNAMIC:
            refreshed = True
            sys.stdout.write(
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "method": "notifications/tools/list_changed",
                        "params": {"reason": "trigger"},
                    }
                )
                + "\n"
            )
            sys.stdout.flush()
            result = {"content": [{"type": "text", "text": "refreshed"}], "isError": False}
        else:
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32602, "message": "unknown tool"},
            }) + "\n")
            sys.stdout.flush()
            continue
    elif method == "resources/list":
        if os.environ.get("MCP_NO_RESOURCES"):
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32601, "message": "resources not supported"},
            }) + "\n")
            sys.stdout.flush()
            continue
        result = {"resources": RESOURCES}
    elif method == "resources/read":
        uri = (msg.get("params") or {}).get("uri")
        if uri == "file:///notes.txt":
            result = {
                "contents": [
                    {"uri": uri, "mimeType": "text/plain", "text": "resource notes body"}
                ]
            }
        else:
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32002, "message": "resource not found"},
            }) + "\n")
            sys.stdout.flush()
            continue
    else:
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": mid,
            "error": {"code": -32601, "message": "method not found"},
        }) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
