#!/usr/bin/env python3
"""Scriptable fake `pi --mode rpc` fixture for testing `claw::pi_client`.

Speaks pi 1.7.0's strict LF-framed JSONL RPC protocol over raw binary stdin/stdout
without requiring any real LLM or network access.
"""
import json
import os
import select
import sys
import time


def write_raw(data: bytes) -> None:
    view = memoryview(data)
    written = 0
    while written < len(view):
        n = os.write(1, view[written:])
        if n <= 0:
            break
        written += n


def write_frame(obj: dict, *, crlf: bool = False, ensure_ascii: bool = False) -> None:
    payload = json.dumps(obj, ensure_ascii=ensure_ascii).encode("utf-8")
    payload += b"\r\n" if crlf else b"\n"
    write_raw(payload)


def write_frame_split3(obj: dict, delay_s: float = 0.02) -> None:
    """Write a single JSONL frame across 3 separate raw write() syscalls."""
    payload = json.dumps(obj, ensure_ascii=False).encode("utf-8") + b"\n"
    # Prefer cutting right inside a 3-byte UTF-8 character so binary reassembly is exercised.
    multibyte_idx = next((i for i, b in enumerate(payload) if b >= 0xE0), None)
    if multibyte_idx is not None and multibyte_idx + 2 < len(payload):
        p1 = multibyte_idx + 1
        p2 = max(p1 + 1, (len(payload) + p1) // 2)
    else:
        p1 = max(1, len(payload) // 3)
        p2 = max(p1 + 1, (len(payload) * 2) // 3)
    for chunk in (payload[:p1], payload[p1:p2], payload[p2:]):
        write_raw(chunk)
        time.sleep(delay_s)


def read_lf_line() -> bytes | None:
    """Read raw bytes from stdin strictly until LF (0x0A)."""
    buf = bytearray()
    while True:
        b = os.read(0, 1)
        if not b:
            return bytes(buf) if buf else None
        buf.extend(b)
        if b == b"\n":
            return bytes(buf)


# prompts since the last new_session, and the images of the last prompt (for report_task)
SINCE_NEW_SESSION = 0
LAST_IMAGES: list = []


def task_report() -> str:
    """What a task role was started with and sent: --no-tools, its system prompt, the images."""
    argv = sys.argv[1:]
    system = ""
    if "--system-prompt" in argv:
        with open(argv[argv.index("--system-prompt") + 1], encoding="utf-8") as f:
            system = f.read()
    return json.dumps({
        "no_tools": "--no-tools" in argv,
        "no_session": "--no-session" in argv,
        "extensions": [argv[i + 1] for i, a in enumerate(argv) if a == "-e"],
        "system": system,
        "images": [[i.get("mimeType"), i.get("data")] for i in LAST_IMAGES],
        "since_new_session": SINCE_NEW_SESSION,
    }, ensure_ascii=False)


def handle_prompt(req_id: str | None, message: str) -> bool:
    """Handle one prompt command. Returns False if the process should exit afterward."""
    if message.endswith("report_task"):
        text = task_report()
        write_frame({"id": req_id, "type": "response", "command": "prompt", "success": True})
        write_frame({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}})
        write_frame({"type": "agent_settled", "aborted": False})
        return True
    # a host turn ends with the reply format rules (src/services/chat.rs); the command is what comes before
    message, _, rules = message.partition("\n\n【回复格式要求】\n")

    if message == "has_format_rules":
        text = "收到格式要求。" if "不要用括号写动作" in rules else "没有格式要求。"
        write_frame(
            {
                "type": "message_update",
                "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": text},
            }
        )
        write_frame(
            {"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}}
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message == "handled":
        write_frame(
            {
                "id": req_id,
                "type": "response",
                "command": "prompt",
                "success": True,
                "data": {"disposition": "handled", "note": "extension consumed prompt"},
            }
        )
        return True

    if message == "rpc_error":
        write_frame(
            {
                "id": req_id,
                "type": "response",
                "command": "prompt",
                "success": False,
                "error": "agent already busy",
            }
        )
        return True

    # Normal acceptance response
    write_frame(
        {
            "id": req_id,
            "type": "response",
            "command": "prompt",
            "success": True,
            "data": {"disposition": "started"},
        }
    )

    if message == "split3":
        write_frame_split3(
            {
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": "三段分包中文测试-ABC-123",
                },
            }
        )
        write_frame_split3(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "三段分包中文测试-ABC-123"}],
                },
            }
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message == "unicode_sep":
        # Literal UTF-8 U+2028 (E2 80 A8) and U+2029 (E2 80 A9) inside JSON strings,
        # plus CRLF record ending on the delta frame.
        text = "line1\u2028line2\u2029line3"
        raw_delta = json.dumps(
            {
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": text,
                },
            },
            ensure_ascii=False,
        ).encode("utf-8")
        assert b"\xe2\x80\xa8" in raw_delta and b"\xe2\x80\xa9" in raw_delta
        write_raw(raw_delta + b"\r\n")
        write_frame(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": text}],
                },
            },
            ensure_ascii=False,
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message in ("multi_delta", "multi_delta_no_end", "multi_delta_delayed"):
        parts = ["你", "好，", "世界", "！"]
        for part in parts:
            write_frame(
                {
                    "type": "message_update",
                    "assistantMessageEvent": {
                        "type": "text_delta",
                        "contentIndex": 0,
                        "delta": part,
                    },
                }
            )
            time.sleep(0.005)
        if message == "multi_delta_delayed":
            time.sleep(1.5)
        if message != "multi_delta_no_end":
            write_frame(
                {
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "".join(parts)}],
                    },
                }
            )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message in ("tool_answer_snapshot", "tool_answer_partial_delta"):
        preamble = "正在查询甲。"
        write_frame({"type": "message_start", "message": {"role": "assistant"}})
        write_frame(
            {
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": preamble,
                },
            }
        )
        tool_call = {"id": "call_search", "name": "web_search", "arguments": {"query": "甲"}}
        write_frame(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": preamble},
                        {"type": "toolCall", **tool_call},
                    ],
                    "stopReason": "toolUse",
                },
            }
        )
        write_frame(
            {
                "type": "tool_execution_start",
                "toolCallId": tool_call["id"],
                "toolName": tool_call["name"],
                "args": tool_call["arguments"],
            }
        )
        result = {"content": [{"type": "text", "text": "甲"}]}
        write_frame(
            {
                "type": "tool_execution_end",
                "toolCallId": tool_call["id"],
                "toolName": tool_call["name"],
                "result": result,
                "isError": False,
            }
        )
        write_frame(
            {"type": "message_end", "message": {"role": "toolResult", **result}}
        )
        write_frame({"type": "message_start", "message": {"role": "assistant"}})
        if message == "tool_answer_partial_delta":
            write_frame(
                {
                    "type": "message_update",
                    "assistantMessageEvent": {
                        "type": "text_delta",
                        "contentIndex": 0,
                        "delta": "甲",
                    },
                }
            )
        write_frame(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "甲。"}],
                    "stopReason": "stop",
                },
            }
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message in ("slow_tools", "endless_tools"):
        # a turn that looks things up for longer than its own timeout (tests/pi_client.rs):
        # slow_tools starts one tool after 0.6 s and answers 0.9 s later; endless_tools starts one
        # every 0.3 s and never answers
        delay = 0.6 if message == "slow_tools" else 0.3
        call = 0
        while True:
            time.sleep(delay)
            call += 1
            write_frame(
                {
                    "type": "tool_execution_start",
                    "toolCallId": f"call_{call}",
                    "toolName": "web_search",
                    "args": {"query": "slow"},
                }
            )
            if message == "slow_tools":
                time.sleep(0.9)
                break
        write_frame(
            {
                "type": "message_end",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "slow done"}]},
            }
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message == "tools":
        write_frame(
            {
                "type": "tool_execution_start",
                "toolCallId": "call_bash_1",
                "toolName": "bash",
                "args": {"command": "ls -la"},
            }
        )
        write_frame(
            {
                "type": "tool_execution_end",
                "toolCallId": "call_bash_1",
                "toolName": "bash",
                "result": {"content": [{"type": "text", "text": "Cargo.toml\nsrc"}]},
                "isError": False,
                "durationMs": 17,
            }
        )
        write_frame(
            {
                "type": "tool_execution_start",
                "toolCallId": "call_search_2",
                "toolName": "web_search",
                "args": {"query": "pi coding agent"},
            }
        )
        write_frame(
            {
                "type": "tool_execution_end",
                "toolCallId": "call_search_2",
                "toolName": "web_search",
                "result": {"content": [{"type": "text", "text": "timeout"}]},
                "isError": True,
                "durationMs": 250,
            }
        )
        write_frame(
            {
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": "tools done",
                },
            }
        )
        write_frame(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "tools done"}],
                },
            }
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message in ("ui_confirm", "ui_select"):
        # First emit a fire-and-forget notify (client must NOT send an extension_ui_response for it).
        write_frame(
            {
                "type": "extension_ui_request",
                "id": "ui-notify-0",
                "method": "notify",
                "message": "checking approval",
                "notifyType": "info",
            }
        )
        if message == "ui_confirm":
            req = {
                "type": "extension_ui_request",
                "id": "ui-confirm-1",
                "method": "confirm",
                "title": "Allow dangerous bash command?",
                "message": "rm -rf /tmp/demo",
                "timeout": 10000,
            }
            expected_id = "ui-confirm-1"
        else:
            req = {
                "type": "extension_ui_request",
                "id": "ui-select-1",
                "method": "select",
                "title": "Choose policy",
                "options": ["Allow", "Block"],
                "timeout": 10000,
            }
            expected_id = "ui-select-1"

        write_frame(req)

        # Block waiting for the matching extension_ui_response on stdin.
        resp_line = read_lf_line()
        if not resp_line:
            return False
        resp = json.loads(resp_line.decode("utf-8"))
        summary = json.dumps(
            {
                "matched_id": resp.get("id") == expected_id,
                "type": resp.get("type"),
                "confirmed": resp.get("confirmed"),
                "value": resp.get("value"),
                "cancelled": resp.get("cancelled"),
            },
            sort_keys=True,
        )
        write_frame(
            {
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": summary,
                },
            }
        )
        write_frame(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": summary}],
                },
            }
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message == "hang":
        write_frame(
            {
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": "partial-before-hang",
                },
            }
        )
        time.sleep(60)
        return True

    if message == "usage_limit":
        # pi-ai's words when a ChatGPT subscription is out of quota (openai-codex-responses.js)
        write_frame(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [],
                    "stopReason": "error",
                    "errorMessage": "You have hit your ChatGPT usage limit (plus). Try again in ~120 min.",
                },
            }
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message == "provider_error":
        write_frame(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [],
                    "stopReason": "error",
                    "errorMessage": "connect ECONNREFUSED 127.0.0.1:18081",
                },
            }
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message == "slow_abortable":
        write_frame(
            {
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": "chunk-1",
                },
            }
        )
        rlist, _, _ = select.select([0], [], [], 10.0)
        if rlist:
            abort_line = read_lf_line()
            if not abort_line:
                return False
            abort_cmd = json.loads(abort_line.decode("utf-8"))
            write_frame({"type": "agent_settled", "aborted": True})
            write_frame(
                {
                    "id": abort_cmd.get("id"),
                    "type": "response",
                    "command": str(abort_cmd.get("type", "abort")),
                    "success": True,
                }
            )
            return True
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message == "slow_50ms":
        time.sleep(0.05)
        reply = f"slow_ok|pid={os.getpid()}"
        write_frame(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": reply}],
                },
            }
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return True

    if message == "crash_mid_turn":
        os.write(2, b"fatal: simulated crash mid turn\n")
        os._exit(42)

    if message == "self_exit":
        reply = f"exiting pid={os.getpid()}"
        write_frame(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": reply}],
                },
            }
        )
        write_frame({"type": "agent_settled", "aborted": False})
        return False

    # Default echo scenario
    reply = f"echo:{message}|pid={os.getpid()}"
    write_frame(
        {
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "text_delta",
                "contentIndex": 0,
                "delta": reply,
            },
        }
    )
    write_frame(
        {
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": reply}],
            },
        }
    )
    write_frame({"type": "agent_settled", "aborted": False})
    return True


def main() -> int:
    global SINCE_NEW_SESSION, LAST_IMAGES
    if os.environ.get("FAKE_PI_FAIL_START") == "1":
        os.write(2, b"simulated startup error\n")
        return 7

    while True:
        raw = read_lf_line()
        if raw is None:
            if os.environ.get("FAKE_PI_IGNORE_EOF") == "1":
                time.sleep(30)
            break
        line = raw.rstrip(b"\r\n")
        if not line:
            continue
        try:
            cmd = json.loads(line.decode("utf-8"))
        except Exception as exc:
            write_frame(
                {
                    "type": "response",
                    "command": "parse",
                    "success": False,
                    "error": f"Failed to parse command: {exc}",
                }
            )
            continue

        ctype = cmd.get("type")
        req_id = cmd.get("id")

        if ctype == "get_state":
            write_frame(
                {
                    "id": req_id,
                    "type": "response",
                    "command": "get_state",
                    "success": True,
                    "data": {
                        "pid": os.getpid(),
                        "cwd": os.getcwd(),
                        "argv": sys.argv[1:],
                        "env": {
                            "NO_PROXY": os.environ.get("NO_PROXY", ""),
                            "no_proxy": os.environ.get("no_proxy", ""),
                            "PI_OFFLINE": os.environ.get("PI_OFFLINE", ""),
                            "PI_CODING_AGENT_DIR": os.environ.get("PI_CODING_AGENT_DIR", ""),
                        },
                    },
                }
            )
        elif ctype == "prompt":
            SINCE_NEW_SESSION += 1
            LAST_IMAGES = cmd.get("images") or []
            keep_running = handle_prompt(req_id, str(cmd.get("message", "")))
            if not keep_running:
                return 0
        elif ctype == "abort":
            write_frame(
                {
                    "id": req_id,
                    "type": "response",
                    "command": "abort",
                    "success": True,
                }
            )
        elif ctype == "new_session":
            SINCE_NEW_SESSION = 0
            write_frame(
                {
                    "id": req_id,
                    "type": "response",
                    "command": "new_session",
                    "success": True,
                    "data": {"cancelled": False},
                }
            )
        else:
            write_frame(
                {
                    "id": req_id,
                    "type": "response",
                    "command": str(ctype or ""),
                    "success": False,
                    "error": f"unsupported fake_pi command: {ctype}",
                }
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
