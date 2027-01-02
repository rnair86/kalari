"""Minimal scripted Responses endpoint for the #47 trusted-fixture proof.

First request without a function_call_output -> emit one function_call to
`muse exec`'s flat MCP tool name for the read-only fake echo tool. Once the
tool result comes back in the input, emit a final text message. Logs every
request body to the file named by MOCK_LOG so the proof can show which
tools Muse offered.
"""
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = os.environ.get("MOCK_LOG", "mock-requests.log")
CALL_ID = "call_47_echo"


def log(line):
    with open(LOG, "a", encoding="utf-8") as fh:
        fh.write(line + "\n")


def has_tool_output(payload):
    text = json.dumps(payload)
    return "function_call_output" in text


def function_call_response(model):
    return {
        "id": "resp_47_1",
        "object": "response",
        "created_at": 1767225600,
        "model": model,
        "status": "completed",
        "output": [
            {
                "type": "function_call",
                "id": "fc_47_1",
                "call_id": CALL_ID,
                "name": "mcp__kalari.fake__echo",
                "arguments": json.dumps({"text": "hello-47"}),
                "status": "completed",
            }
        ],
        "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15},
    }


def text_response(model, text):
    return {
        "id": "resp_47_2",
        "object": "response",
        "created_at": 1767225600,
        "model": model,
        "status": "completed",
        "output": [
            {
                "type": "message",
                "id": "msg_47_1",
                "role": "assistant",
                "status": "completed",
                "content": [
                    {"type": "output_text", "text": text, "annotations": []}
                ],
            }
        ],
        "usage": {"input_tokens": 20, "output_tokens": 5, "total_tokens": 25},
    }


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        try:
            payload = json.loads(raw or b"{}")
        except Exception:
            payload = {}
        log("POST %s stream=%s" % (self.path, payload.get("stream")))
        tools = payload.get("tools") or []
        names = [t.get("name") for t in tools if isinstance(t, dict)]
        log("tools offered: %s" % json.dumps(names))
        model = payload.get("model") or "muse-spark-1.1"
        if has_tool_output(payload):
            body = text_response(model, "echo round trip complete")
        else:
            body = function_call_response(model)
        if payload.get("stream"):
            self.send_sse(body)
            return
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def send_sse(self, final):
        """Replay a completed Responses object as SSE frames."""
        item = final["output"][0]
        events = []
        seq = [0]

        def full(resp):
            out = {
                "error": None,
                "incomplete_details": None,
                "instructions": None,
                "max_output_tokens": None,
                "parallel_tool_calls": True,
                "previous_response_id": None,
                "reasoning": {"effort": None, "summary": None},
                "store": True,
                "usage": {
                    "input_tokens": 10,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens": 5,
                    "output_tokens_details": {"reasoning_tokens": 0},
                    "total_tokens": 15,
                },
                "temperature": 1.0,
                "text": {"format": {"type": "text"}},
                "tool_choice": "auto",
                "tools": [],
                "top_p": 1.0,
                "truncation": "disabled",
                "metadata": {},
            }
            out.update(resp)
            return out

        final = full(final)

        def ev(name, data):
            data = dict(data, sequence_number=seq[0])
            seq[0] += 1
            events.append("event: %s\ndata: %s\n\n" % (name, json.dumps(data)))

        in_progress = full(dict(final, status="in_progress", output=[]))
        ev("response.created", {"type": "response.created", "response": in_progress})
        ev("response.in_progress", {"type": "response.in_progress", "response": in_progress})
        ev(
            "response.output_item.added",
            {"type": "response.output_item.added", "output_index": 0, "item": dict(item, status="in_progress")},
        )
        if item["type"] == "function_call":
            ev(
                "response.function_call_arguments.delta",
                {
                    "type": "response.function_call_arguments.delta",
                    "output_index": 0,
                    "item_id": item["id"],
                    "delta": item["arguments"],
                },
            )
            ev(
                "response.function_call_arguments.done",
                {
                    "type": "response.function_call_arguments.done",
                    "output_index": 0,
                    "item_id": item["id"],
                    "arguments": item["arguments"],
                },
            )
        elif item["type"] == "message":
            text = item["content"][0]["text"]
            ev(
                "response.content_part.added",
                {
                    "type": "response.content_part.added",
                    "output_index": 0,
                    "item_id": item["id"],
                    "content_index": 0,
                    "part": {"type": "output_text", "text": "", "annotations": []},
                },
            )
            ev(
                "response.output_text.delta",
                {
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "item_id": item["id"],
                    "content_index": 0,
                    "delta": text,
                },
            )
            ev(
                "response.output_text.done",
                {
                    "type": "response.output_text.done",
                    "output_index": 0,
                    "item_id": item["id"],
                    "content_index": 0,
                    "text": text,
                },
            )
            ev(
                "response.content_part.done",
                {
                    "type": "response.content_part.done",
                    "output_index": 0,
                    "item_id": item["id"],
                    "content_index": 0,
                    "part": item["content"][0],
                },
            )
        ev(
            "response.output_item.done",
            {"type": "response.output_item.done", "output_index": 0, "item": item},
        )
        ev("response.completed", {"type": "response.completed", "response": final})
        data = "".join(events).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        log("GET %s" % self.path)
        if self.path.rstrip("/").endswith("/models"):
            body = {
                "object": "list",
                "data": [
                    {
                        "id": "muse-spark-1.1",
                        "object": "model",
                        "created": 1767225600,
                        "owned_by": "proof-mock",
                    }
                ],
            }
            data = json.dumps(body).encode()
        else:
            data = b"{}"
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


if __name__ == "__main__":
    port = int(os.environ.get("MOCK_PORT", "18765"))
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
