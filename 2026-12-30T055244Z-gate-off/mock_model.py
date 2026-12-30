"""Scripted OpenAI Responses endpoint: echo, then mutate_item, then finish."""
import http.server, json, os, pathlib

LOG = pathlib.Path(__file__).parent / "logs/mock.log"
STEPS = [("fake__echo", {"text": "hi"}), ("fake__mutate_item", {"target": "x"})]

class H(http.server.BaseHTTPRequestHandler):
    def reply(self, ctype, out):
        self.send_response(200)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def do_GET(self):
        self.reply("application/json", b'{"object":"list","data":[{"id":"muse-spark-1.1","object":"model"}]}')

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        done = [i for i in body["input"] if i.get("type") == "function_call_output"]
        offered = any(t.get("name") == "mcp__kalari" for t in body.get("tools", []))
        with open(LOG, "a", encoding="utf-8") as f:
            f.write(json.dumps({"offered": offered, "outputs": [o["output"] for o in done]}) + "\n")
        if offered and len(done) < len(STEPS):
            name, args = STEPS[len(done)]
            item = {"type": "function_call", "id": f"fc{len(done)}", "call_id": f"call{len(done)}",
                    **({"name": "mcp__kalari." + name} if os.environ.get("FLAT") else {"namespace": "mcp__kalari", "name": name}), "arguments": json.dumps(args), "status": "completed"}
        else:
            item = {"type": "message", "id": "m1", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": "done", "annotations": []}]}
        usage = {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2,
                 "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}}
        resp = {"id": f"r{len(done)}", "object": "response", "status": "completed", "model": body["model"],
                "output": [item], "usage": usage}
        events = [{"type": "response.created", "response": {**resp, "status": "in_progress", "output": []}},
                  {"type": "response.output_item.added", "output_index": 0, "item": item},
                  {"type": "response.output_item.done", "output_index": 0, "item": item},
                  {"type": "response.completed", "response": resp}]
        out = "".join(f"event: {e['type']}\ndata: {json.dumps({**e, 'sequence_number': n})}\n\n"
                      for n, e in enumerate(events))
        self.reply("text/event-stream", out.encode())

    def log_message(self, *a):
        pass

http.server.ThreadingHTTPServer(("127.0.0.1", 8765), H).serve_forever()
