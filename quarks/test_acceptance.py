"""Local HTTP, App Server protocol and Git acceptance with no model calls."""

import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from urllib.error import URLError

from .__main__ import client
from .project import Project, git


def fake_server(control):
    threads = {}

    def send(message):
        print(json.dumps(message), flush=True)

    for line in sys.stdin:
        request = json.loads(line)
        method = request["method"]
        data = request.get("params", {})
        if "id" not in request:
            continue
        result = {}
        if method == "model/list":
            result = {"data": [{"model": "gpt-6-luna"}]}
        elif method == "thread/start":
            assert data["model"] == "gpt-6-luna"
            key = str(len(threads))
            threads[key] = data
            result = {"model": data["model"], "thread": {"id": key}}
        elif method == "turn/start":
            assert (data["model"], data["effort"]) == ("gpt-6-luna", "low")
            key, turn = data["threadId"], str(request["id"])
            send({"id": request["id"], "result": {"turn": {"id": turn}}})
            payload = json.loads(data["input"][0]["text"].split("\n", 1)[1])
            answer = "Implementation verified by fixture"
            if "outputSchema" in data:
                assert threads[key]["sandbox"] == "read-only"
                title = "Export" if "导出" in payload["message"] else "Theme"
                answer = json.dumps({"actions": [{
                    "kind": "create", "title": title, "text": payload["message"],
                    "task": None, "priority": False, "dependencies": [],
                }]})
            else:
                assert threads[key]["sandbox"] == "workspace-write"
                cwd = Path(threads[key]["cwd"])
                name = payload["title"]
                if name == "Theme":
                    assert not (cwd / "Export.txt").exists()
                    (control / "theme-started").touch()
                    while not (control / "release-theme").exists():
                        time.sleep(0.05)
                (cwd / f"{name}.txt").write_text(
                    "\n".join(item["text"] for item in payload["requirements"]), encoding="utf-8",
                )
            params = {"threadId": key, "turnId": turn}
            send({"method": "item/completed", "params": dict(params, item={
                "type": "agentMessage", "text": answer,
            })})
            send({"method": "turn/completed", "params": dict(params, turn={
                "id": turn, "status": "completed",
            })})
            continue
        send({"id": request["id"], "result": result})


class Acceptance(unittest.TestCase):
    def test_dispatch_recovery_without_new_model_turn(self):
        root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(dir=root) as folder:
            directory = Path(folder)
            repo = directory / "repo"
            repo.mkdir()
            git(repo, "init", "-q")
            git(repo, "commit", "--allow-empty", "-m", "Base")
            storage = directory / "state"
            project = Project(repo, storage, 4, None)
            entry = project.submit({"id": "a", "text": "Export", "task": None, "candidate": None})
            with project.change() as state:
                project.apply(state["messages"][entry["id"]], [{
                    "kind": "create", "title": "Export", "text": "Export", "task": None,
                    "priority": False, "dependencies": [],
                }], state)
            project.prepare("T1")
            base = project.snapshot()["tasks"]["T1"]["run"]["base"]
            worktree = storage / "T1-1"
            git(repo, "worktree", "add", "--detach", str(worktree), base)
            (worktree / "export.txt").write_text("done", encoding="utf-8")
            with project.change() as state:
                project.reserve(state)
                state["tasks"]["T1"]["run"].update(phase="dispatched", thread="thread", head=base)
            project.db.close()
            project.lease.close()

            class History:
                def call(self, method, params):
                    assert method == "thread/read" and params["threadId"] == "thread"
                    return {"thread": {"turns": [{"id": "completed", "status": "completed"}]}}

            recovered = Project(repo, storage, 4, None)
            try:
                recovered.step(History())
                state = recovered.snapshot()
                self.assertEqual(state["turns"], 1)
                self.assertEqual(state["tasks"]["T1"]["status"], "review")
                candidate = state["tasks"]["T1"]["deliveries"][0]["sha"]
                self.assertEqual(git(worktree, "show", f"{candidate}:export.txt"), "done")
            finally:
                recovered.db.close()
                recovered.lease.close()

    def test_review_feedback_survives_other_task_and_restart(self):
        from contextlib import redirect_stdout
        from io import StringIO
        from types import SimpleNamespace

        root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(dir=root) as folder:
            control = Path(folder)
            repo = control / "repo"
            repo.mkdir()
            git(repo, "init", "-q")
            git(repo, "commit", "--allow-empty", "-m", "Base")
            (repo / "personal.txt").write_text("local edit", encoding="utf-8")
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                port = sock.getsockname()[1]

            def call(action, **kwargs):
                output = StringIO()
                with redirect_stdout(output):
                    client(SimpleNamespace(port=port, action=action, json=True, **kwargs))
                return json.loads(output.getvalue())

            def wait(predicate):
                deadline = time.monotonic() + 20
                while time.monotonic() < deadline:
                    try:
                        state = call("status")
                        if predicate(state):
                            return state
                    except URLError:
                        pass
                    time.sleep(0.08)
                self.fail(f"Expected state not reached: {call('status')}")

            def start():
                return subprocess.Popen([
                    sys.executable, "-m", "quarks", "--port", str(port), "serve",
                    "--repo", str(repo), "--state", str(control / "state"), "--",
                    sys.executable, "-m", "quarks.test_acceptance", str(control),
                ], cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                    env=dict(os.environ, PYTHONPATH=str(root), PYTHONDONTWRITEBYTECODE="1"))

            def submit(text, id, task=None, candidate=None):
                return call("submit", text=text, id=id, task=task, candidate=candidate)

            service = start()
            try:
                wait(lambda state: True)
                submit("增加导出", "a")
                state = wait(lambda state: state["tasks"].get("T1", {}).get("status") == "review")
                a1 = state["tasks"]["T1"]["deliveries"][-1]
                submit("记住主题", "b")
                wait(lambda state: (control / "theme-started").exists())
                submit("中文名乱码", "a-feedback", "T1", a1["sha"])
                submit("中文名乱码", "a-feedback", "T1", a1["sha"])
                with self.assertRaisesRegex(ValueError, "stale"):
                    call("accept", task="T1", revision=1, candidate=a1["sha"])
                (control / "release-theme").touch()
                state = wait(lambda state: state["tasks"]["T1"]["status"] == "review")
                b1 = state["tasks"]["T2"]["deliveries"][-1]
                submit("刷新后仍需保留主题", "b-feedback", "T2", b1["sha"])
                wait(lambda state: state["tasks"]["T2"]["status"] == "review")
            finally:
                service.terminate()
                service.wait(timeout=10)

            service = start()
            try:
                state = wait(lambda state: len(state["tasks"]) == 2)
                for key, feedback, filename in (
                    ("T1", "中文名乱码", "Export.txt"),
                    ("T2", "刷新后仍需保留主题", "Theme.txt"),
                ):
                    task = state["tasks"][key]
                    self.assertEqual(task["revision"], 2)
                    self.assertEqual(len(task["deliveries"]), 2)
                    candidate = task["deliveries"][-1]
                    self.assertIn(feedback, git(candidate["worktree"], "show", f"HEAD:{filename}"))
                    self.assertEqual(call("accept", task=key, revision=2, candidate=candidate["sha"])["status"],
                                     "accepted")
                self.assertEqual(len(state["messages"]), 4)
                self.assertEqual(state["turns"], 6)
                self.assertEqual(git(repo, "status", "--short"), "?? personal.txt")
            finally:
                service.terminate()
                service.wait(timeout=10)


if __name__ == "__main__":
    if len(sys.argv) == 2 and Path(sys.argv[1]).is_dir():
        fake_server(Path(sys.argv[1]))
    else:
        unittest.main()
