"""Run with python -m quarks."""

import argparse
import json
import sys
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from .codex import Codex
from .project import Project, git


def serve(args):
    if args.max_turns < 1:
        raise ValueError("--max-turns must be positive")
    repo = Path(git(args.repo.resolve(), "rev-parse", "--show-toplevel")).resolve()
    git_dir = Path(git(repo, "rev-parse", "--absolute-git-dir"))
    directory = args.state.resolve() if args.state else git_dir / "quarks"
    check = json.loads(args.check) if args.check else None
    if check is not None and (not isinstance(check, list) or not check or
                              not all(isinstance(part, str) and part for part in check)):
        raise ValueError("--check must be a nonempty JSON array of command arguments")
    project = Project(repo, directory, args.max_turns, check)
    stopped = threading.Event()
    health = {"error": None}

    class Handler(BaseHTTPRequestHandler):
        def dispatch(self, operation):
            if (self.headers.get("Host") != f"127.0.0.1:{args.port}"
                    or self.headers.get("Origin") is not None):
                self.reply(403, {"error": "Use the local Quark CLI"})
                return
            try:
                self.reply(200, operation())
            except (ValueError, KeyError, TypeError) as error:
                self.reply(400, {"error": str(error)})

        def reply(self, status, result):
            payload = json.dumps(result, ensure_ascii=False).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def do_GET(self):
            if self.path != "/status":
                self.reply(404, {"error": "Unknown endpoint"})
                return
            self.dispatch(lambda: dict(project.snapshot(), budget=args.max_turns, worker=health.copy()))

        def do_POST(self):
            if self.headers.get("Content-Type") != "application/json":
                self.reply(415, {"error": "Expected JSON"})
                return
            self.dispatch(self.apply)

        def apply(self):
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= 65536:
                raise ValueError("Invalid request size")
            data = json.loads(self.rfile.read(size))
            if self.path == "/submit":
                if not isinstance(data, dict) or set(data) != {"id", "text", "task", "candidate"}:
                    raise ValueError("Invalid submit payload")
                if any(not isinstance(data[key], str) or not data[key].strip() for key in ("id", "text")):
                    raise ValueError("Message ID and text are required")
                if any(data[key] is not None and not isinstance(data[key], str)
                       for key in ("task", "candidate")):
                    raise ValueError("Task ID and candidate must be strings")
                if data.get("candidate") and not data.get("task"):
                    raise ValueError("Candidate feedback requires a task")
                return project.submit(data)
            if self.path == "/accept":
                return project.accept(data["task"], data["candidate"], data["revision"])
            if self.path == "/retry":
                return project.retry(data["target"])
            raise ValueError("Unknown endpoint")

    codex = None

    def work():
        nonlocal codex
        while not stopped.is_set():
            try:
                if codex is None:
                    codex = Codex(args.codex_command, repo)
                project.step(codex)
                health["error"] = None
                stopped.wait(0.2)
            except Exception as error:
                health["error"] = str(error)
                if codex is not None and codex.process.poll() is not None:
                    codex.close()
                    codex = None
                stopped.wait(2)

    with ThreadingHTTPServer(("127.0.0.1", args.port), Handler) as server:
        print(f"Quark for {repo} listening on 127.0.0.1:{args.port}", flush=True)
        threading.Thread(target=work, daemon=True).start()
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
        finally:
            stopped.set()
            if codex is not None:
                codex.close()


def client(args):
    path, data = args.action, None
    if path == "submit":
        data = {"text": args.text, "id": args.id or str(uuid.uuid4()),
                "task": args.task, "candidate": args.candidate}
    elif path == "accept":
        data = {"task": args.task, "candidate": args.candidate, "revision": args.revision}
    elif path == "retry":
        data = {"target": args.target}
    request = Request(f"http://127.0.0.1:{args.port}/{path}",
                      data=None if data is None else json.dumps(data).encode(),
                      headers={"Content-Type": "application/json"})
    try:
        with urlopen(request, timeout=10) as response:
            result = json.load(response)
    except HTTPError as error:
        raise ValueError(json.load(error)["error"]) from error
    if path != "status" or args.json:
        print(json.dumps(result, indent=2, ensure_ascii=False))
        return
    if result["worker"]["error"]:
        print("Worker:", result["worker"]["error"])
    print(f"Model turns reserved: {result['turns']}/{result['budget']}")
    for entry in result["messages"].values():
        if entry["status"] != "applied":
            print(f"Input {entry['id']} · {entry['status']} · {entry['text']}")
            if entry.get("error"):
                print(" ", entry["error"])
    for task in result["tasks"].values():
        print(f"{task['id']} · {task['status']} · {task['title']} ({task['revision']})")
        if task["status"] == "queued" and task["dependencies"]:
            print("  Dependencies:", ", ".join(task["dependencies"]))
        if task["deliveries"]:
            latest = task["deliveries"][-1]
            print(f"  Candidate: {latest['sha']}  revision {latest['revision']}")
            print(f"  Worktree: {latest['worktree']}  check: {latest['check']}")
            if latest["summary"]:
                print(" ", latest["summary"])
        if task["error"]:
            print(" ", task["error"])


def main():
    parser = argparse.ArgumentParser(description="Quark local project inbox")
    parser.add_argument("--port", type=int, default=4782)
    commands = parser.add_subparsers(dest="action", required=True)
    server = commands.add_parser("serve")
    server.add_argument("--repo", type=Path, required=True)
    server.add_argument("--state", type=Path)
    server.add_argument("--max-turns", type=int, default=24)
    server.add_argument("--check", help="Local verification command as a JSON array")
    server.add_argument("codex_command", nargs=argparse.REMAINDER)
    status = commands.add_parser("status")
    status.add_argument("--json", action="store_true")
    submit = commands.add_parser("submit")
    submit.add_argument("text")
    submit.add_argument("--id")
    submit.add_argument("--task")
    submit.add_argument("--candidate")
    accept = commands.add_parser("accept")
    accept.add_argument("task")
    accept.add_argument("revision", type=int)
    accept.add_argument("candidate")
    retry = commands.add_parser("retry")
    retry.add_argument("target")
    args = parser.parse_args()
    try:
        if args.action == "serve":
            if args.codex_command[:1] == ["--"]:
                args.codex_command.pop(0)
            args.codex_command = args.codex_command or ["codex", "app-server"]
            serve(args)
        else:
            client(args)
    except (OSError, RuntimeError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
