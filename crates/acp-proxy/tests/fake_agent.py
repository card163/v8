#!/usr/bin/env python3
"""Fake ACP agent for tests. `nohttp` as argv[1] makes it report no HTTP MCP support."""
import json
import os
import sys
import urllib.request

HTTP = not (len(sys.argv) > 1 and sys.argv[1] == "nohttp")


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def call_tool(server, name, args):
    headers = {h["name"]: h["value"] for h in server.get("headers", [])}
    headers["Content-Type"] = "application/json"
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": {"name": name, "arguments": args}}).encode()
    req = urllib.request.Request(server["url"], data=body, headers=headers, method="POST")
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.loads(r.read())["result"]


for line in sys.stdin:
    m = json.loads(line)
    method = m.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {
            "protocolVersion": 1,
            "agentCapabilities": {"mcpCapabilities": {"http": HTTP}},
            "_leaked_token": os.environ.get("ACP_TOKEN"),
            "_cwd": os.getcwd(),
        }})
    elif method == "session/new":
        out = {"received": m["params"]}
        for server in m["params"].get("mcpServers", []):
            if server.get("name") == "v8":
                out["tool"] = call_tool(server, "exec", {"command": "uname"})
        send({"jsonrpc": "2.0", "id": m["id"], "result": out})
