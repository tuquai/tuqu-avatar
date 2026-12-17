#!/usr/bin/env python3
"""service-hub as a command skill: one JSON request on stdin, one JSON answer on stdout.

service-hub (https://github.com/zhouyi531/services-hub, this box's port 1234) is a REST
registry, not an MCP server. #58's skill mechanism already knows how to run a local command
with a JSON request, so this small bridge is the adapter: the tracked command lives in
``integrations.json`` (gitignored), which keeps the hub's address and optional token out of
git:

    {"name": "service-hub", "type": "command",
     "command": ["python3", "tools/service_hub_skill.py"],
     "env": {"SERVICE_HUB_URL": "http://127.0.0.1:1234"},
     "token": "${SERVICE_HUB_TOKEN}", "enabled": true, "timeout": 15}

Input (from ``integrations.skills.invoke``) is the arguments object itself::

    {"action": "list_services"}

(Standalone and HTTP-style callers may wrap it as ``{"name": "service-hub", "arguments": {...}}``;
the bridge accepts both.)

Actions mirror the hub's REST API:

    list_services                 GET  /services
    get_service      name         GET  /services/<name>
    status_service   name         GET  /services/<name>/status
    start_service    name [wait]  POST /services/<name>/start[?wait=<seconds>]
    stop_service     name         POST /services/<name>/stop

The bridge only transports; who may call ``stop_service`` is decided in
``LiveTalking/service_hub.py`` (the viewer's explicit yes, handled in code). The token is read
from ``INTEGRATION_TOKEN`` (set by the registry from the entry's ``token``) or
``SERVICE_HUB_TOKEN`` and sent as ``Authorization: Bearer``; it is never printed, not even in an
error. Standalone test::

    echo '{"name":"service-hub","arguments":{"action":"list_services"}}' \
        | SERVICE_HUB_URL=http://127.0.0.1:1234 python3 tools/service_hub_skill.py
"""
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

DEFAULT_URL = "http://127.0.0.1:1234"
DEFAULT_TIMEOUT = 10.0
MAX_BODY = 4 * 1024 * 1024
NAME_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")
ACTIONS = ("list_services", "get_service", "status_service", "start_service", "stop_service")


class HubError(RuntimeError):
    """The hub could not be reached or answered with something unusable."""


def _base_url():
    url = (os.environ.get("SERVICE_HUB_URL") or DEFAULT_URL).strip().rstrip("/")
    if not url.startswith(("http://", "https://")):
        raise HubError("SERVICE_HUB_URL 要以 http:// 或 https:// 开头")
    return url


def _timeout():
    try:
        value = float(os.environ.get("SERVICE_HUB_TIMEOUT") or DEFAULT_TIMEOUT)
    except ValueError:
        return DEFAULT_TIMEOUT
    return min(max(value, 1.0), 60.0)


def _name(value):
    name = str(value or "").strip().lower()
    if not NAME_RE.match(name):
        raise HubError("服务名只能是小写字母、数字、下划线、短横线，最多 64 个字符")
    return name


def _request(method, path, base=None):
    url = (base or _base_url()) + path
    headers = {"Accept": "application/json", "User-Agent": "digital-talking/1.0"}
    token = (os.environ.get("INTEGRATION_TOKEN") or os.environ.get("SERVICE_HUB_TOKEN") or "").strip()
    if token and not any(c.isspace() for c in token):
        headers["Authorization"] = f"Bearer {token}"
    data = b"" if method == "POST" else None
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=_timeout()) as response:
            raw = response.read(MAX_BODY + 1)
    except urllib.error.HTTPError as e:
        detail = e.read(4000).decode("utf-8", "replace") if e.fp else ""
        raise HubError(f"service-hub HTTP {e.code}：{_short(detail) or e.reason}") from None
    except (urllib.error.URLError, TimeoutError, OSError) as e:
        reason = getattr(e, "reason", e)
        raise HubError(f"连不上 service-hub（{_display(url)}）：{_short(reason)}") from None
    text = raw[:MAX_BODY].decode("utf-8", "replace").strip()
    if len(raw) > MAX_BODY:
        raise HubError("service-hub 的回答太长")
    if not text:
        return {}
    try:
        value = json.loads(text)
    except ValueError:
        raise HubError(f"service-hub 的回答不是 JSON：{_short(text)}") from None
    if not isinstance(value, (dict, list)):
        raise HubError("service-hub 的回答不是 JSON 对象")
    return value


def _short(text, limit=400):
    return " ".join(str(text).split())[:limit]


def _display(url):
    parts = urllib.parse.urlsplit(url)
    return f"{parts.scheme}://{parts.netloc}{parts.path}"


def handle(arguments):
    """One request -> the hub's JSON answer; raises HubError for anything unusable."""
    if not isinstance(arguments, dict):
        raise HubError("参数要是一个 JSON 对象")
    action = str(arguments.get("action") or "").strip()
    if action not in ACTIONS:
        raise HubError(f"不认识的 action：{action or '（空）'}；可用：{', '.join(ACTIONS)}")
    if action == "list_services":
        return _request("GET", "/services")
    name = _name(arguments.get("name"))
    quoted = urllib.parse.quote(name, safe="")
    if action == "get_service":
        return _request("GET", f"/services/{quoted}")
    if action == "status_service":
        return _request("GET", f"/services/{quoted}/status")
    if action == "stop_service":
        return _request("POST", f"/services/{quoted}/stop")
    # start_service: wait a few seconds so the answer usually carries a health result, not just a pid
    try:
        wait = float(arguments.get("wait") if arguments.get("wait") is not None else 5)
    except (TypeError, ValueError):
        wait = 5.0
    wait = min(max(wait, 0.0), 60.0)
    query = f"?wait={wait:g}" if wait > 0 else ""
    return _request("POST", f"/services/{quoted}/start{query}")


def main():
    try:
        payload = json.load(sys.stdin)
    except ValueError as e:
        print(f"请求不是有效的 JSON：{e}", file=sys.stderr)
        return 2
    arguments = payload
    if isinstance(payload, dict) and "action" not in payload and isinstance(payload.get("arguments"), dict):
        arguments = payload["arguments"]  # the wrapped form a standalone/HTTP caller may send
    try:
        result = handle(arguments)
    except HubError as e:
        print(str(e), file=sys.stderr)
        return 1
    # stdout is the skill's JSON result and nothing else
    json.dump(result, sys.stdout, ensure_ascii=False)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
