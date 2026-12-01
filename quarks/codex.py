"""The small subset of Codex App Server JSON-RPC used by Quark."""

import json
import queue
import subprocess
import threading

MODEL = "gpt-6-luna"
EFFORT = "low"


class RequestError(RuntimeError):
    """The server explicitly rejected a request."""


class Codex:
    def __init__(self, command, cwd):
        self.process = subprocess.Popen(
            command, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            encoding="utf-8", errors="replace", bufsize=1,
        )
        self.messages = queue.Queue()
        self.events = []
        self.sequence = 0
        threading.Thread(target=self._read, daemon=True).start()
        try:
            self.initialize()
        except Exception:
            self.close()
            raise

    def initialize(self):
        self.call("initialize", {"clientInfo": {"name": "quarks", "version": "0.1.0"}})
        self.send({"method": "initialized"})
        cursor = None
        while True:
            page = self.call("model/list", {"cursor": cursor})
            if any(model["model"] == MODEL for model in page["data"]):
                break
            cursor = page.get("nextCursor")
            if cursor is None:
                raise RuntimeError(f"{MODEL} is unavailable for this account")

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            self.process.wait(timeout=10)
        self.process.stdin.close()
        self.process.stdout.close()

    def _read(self):
        for line in self.process.stdout:
            try:
                self.messages.put(json.loads(line))
            except ValueError:
                continue
        self.messages.put(None)

    def send(self, message):
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def receive(self):
        try:
            message = self.messages.get(timeout=180)
        except queue.Empty as error:
            raise RuntimeError("Codex App Server timed out") from error
        if message is None:
            raise RuntimeError("Codex App Server disconnected")
        if "method" in message and "id" in message:
            self.send({"id": message["id"], "error": {
                "code": -32601, "message": "Interactive requests require operator intervention",
            }})
        return message

    def call(self, method, params):
        self.sequence += 1
        self.send({"id": self.sequence, "method": method, "params": params})
        while True:
            message = self.receive()
            if "method" in message:
                self.events.append(message)
            elif message.get("id") == self.sequence:
                if "error" in message:
                    raise RequestError(f"{method}: {message['error']['message']}")
                return message["result"]

    def start_thread(self, cwd, *, routing=False):
        self.events.clear()
        result = self.call("thread/start", {
            "cwd": str(cwd), "model": MODEL, "approvalPolicy": "never",
            "sandbox": "read-only" if routing else "workspace-write",
            "ephemeral": routing,
        })
        if result["model"] != MODEL:
            raise RuntimeError(f"Unexpected model: {result['model']}")
        return result["thread"]["id"]

    def start_turn(self, thread, prompt, schema=None):
        params = {
            "threadId": thread, "model": MODEL, "effort": EFFORT,
            "input": [{"type": "text", "text": prompt}],
        }
        if schema is not None:
            params["outputSchema"] = schema
        return self.call("turn/start", params)["turn"]["id"]

    def wait_turn(self, thread, turn):
        pending, self.events = self.events, []
        answer = ""
        while True:
            message = pending.pop(0) if pending else self.receive()
            params = message.get("params", {})
            if params.get("threadId") != thread:
                continue
            if message["method"] == "item/completed" and params.get("turnId") == turn:
                item = params["item"]
                if item["type"] == "agentMessage":
                    answer = item["text"]
            if message["method"] == "turn/completed" and params["turn"]["id"] == turn:
                return params["turn"], answer
