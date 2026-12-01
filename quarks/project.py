"""Durable project inbox, scheduling and Git candidates."""

import copy
import json
import sqlite3
import subprocess
import threading
from contextlib import contextmanager

from .codex import RequestError

SCHEMA = {
    "type": "object", "additionalProperties": False, "required": ["actions"],
    "properties": {"actions": {"type": "array", "items": {
        "type": "object", "additionalProperties": False,
        "required": ["kind", "title", "text", "task", "priority", "dependencies"],
        "properties": {
            "kind": {"enum": ["create", "revise", "prioritize"]},
            "title": {"type": "string"}, "text": {"type": "string"},
            "task": {"type": ["string", "null"]}, "priority": {"type": "boolean"},
            "dependencies": {"type": "array", "items": {"type": "string"}},
        },
    }}},
}


def git(cwd, *args):
    result = subprocess.run([
        "git", "-c", "user.name=Quark", "-c", "user.email=quark@localhost",
        "-c", "commit.gpgsign=false", *args,
    ], cwd=cwd, capture_output=True, encoding="utf-8", errors="replace")
    if result.returncode:
        raise RuntimeError(f"git {args[0]}: {result.stderr.strip() or result.stdout.strip()}")
    return result.stdout.strip()


class Project:
    def __init__(self, repo, directory, budget, check):
        self.repo = repo
        self.directory = directory
        self.budget = budget
        self.check = check
        self.condition = threading.Condition()
        directory.mkdir(parents=True, exist_ok=True)
        self.lease = sqlite3.connect(directory / "service-lock.sqlite", timeout=0)
        self.lease.execute("BEGIN EXCLUSIVE")
        self.db = sqlite3.connect(directory / "project.sqlite", check_same_thread=False)
        with self.db:
            self.db.execute("CREATE TABLE IF NOT EXISTS project (id INTEGER PRIMARY KEY, state TEXT)")
            self.db.execute("INSERT OR IGNORE INTO project VALUES (1, ?)", (json.dumps({
                "repo": str(repo), "messages": {}, "tasks": {}, "turns": 0,
            }),))
        if self.snapshot()["repo"] != str(repo):
            raise ValueError("This state directory belongs to another repository")

    def snapshot(self):
        with self.condition:
            return json.loads(self.db.execute("SELECT state FROM project WHERE id=1").fetchone()[0])

    @contextmanager
    def change(self):
        with self.condition, self.db:
            state = self.snapshot()
            yield state
            self.db.execute("UPDATE project SET state=? WHERE id=1", (json.dumps(state),))
        with self.condition:
            self.condition.notify_all()

    def submit(self, message):
        with self.change() as state:
            messages = state["messages"]
            if message["id"] in messages:
                previous = messages[message["id"]]
                if any(previous[key] != value for key, value in message.items()):
                    raise ValueError("Message ID was already used for different input")
                return previous
            entry = dict(message, status="recorded")
            if message.get("task"):
                task = state["tasks"][message["task"]]
                candidate = message.get("candidate")
                if candidate and candidate not in {item["sha"] for item in task["deliveries"]}:
                    raise ValueError("Unknown candidate for this task")
                self.revise(task, message["text"], message["id"], candidate)
                entry.update(status="applied", tasks=[task["id"]])
            messages[message["id"]] = entry
            return entry

    def revise(self, task, text, message_id, candidate):
        task["revision"] += 1
        task["requirements"].append({"text": text, "message": message_id, "candidate": candidate})
        task["accepted"] = None
        if task["run"] is None:
            task.update(status="queued", error=None)

    def accept(self, task_id, sha, revision):
        with self.change() as state:
            task = state["tasks"][task_id]
            latest = task["deliveries"][-1] if task["deliveries"] else {}
            if (latest.get("sha"), latest.get("revision")) != (sha, revision) or not self.current(task, state):
                raise ValueError("Candidate is stale")
            if task["status"] not in {"review", "accepted"}:
                raise ValueError("Task has no reviewable candidate")
            task.update(status="accepted", accepted=sha)
            return task

    def retry(self, target):
        with self.change() as state:
            if target in state["tasks"]:
                item = state["tasks"][target]
                if item["status"] != "blocked" or item["run"] is not None:
                    raise ValueError("Only a blocked task with a settled execution can be retried")
                item.update(status="queued", error=None)
            else:
                item = state["messages"][target]
                if item["status"] != "blocked":
                    raise ValueError("Only blocked input can be retried")
                item.update(status="recorded", error=None)
            return item

    def current(self, task, state):
        if not task["deliveries"]:
            return False
        latest = task["deliveries"][-1]
        return latest["revision"] == task["revision"] and all(
            state["tasks"][key]["accepted"] == sha and self.current(state["tasks"][key], state)
            for key, sha in latest["dependencies"].items()
        )

    def reserve(self, state):
        if state["turns"] >= self.budget:
            raise RuntimeError("Model turn budget exhausted")
        state["turns"] += 1

    def apply(self, entry, actions, state):
        if not isinstance(actions, list) or not 1 <= len(actions) <= 12:
            raise ValueError("Provide a list of one to twelve concrete actions")
        tasks = state["tasks"]
        existing = set(tasks)
        affected = []
        for action in actions:
            kind, target = action["kind"], action["task"]
            text, title = action["text"].strip(), action["title"].strip()
            deps, priority = action["dependencies"], action["priority"]
            if type(priority) is not bool or not isinstance(deps, list) or any(dep not in existing for dep in deps):
                raise ValueError("Invalid priority or dependency")
            if kind == "create" and title and text and target is None:
                target = f"T{len(tasks) + 1}"
                tasks[target] = {
                    "id": target, "title": title, "status": "queued", "priority": priority,
                    "revision": 1, "dependencies": sorted(set(deps)), "run": None,
                    "requirements": [{"text": text, "message": entry["id"], "candidate": None}],
                    "accepted": None, "deliveries": [], "attempts": [],
                }
            elif kind == "revise" and target in existing and text and not deps:
                self.revise(tasks[target], text, entry["id"], None)
            elif kind == "prioritize" and target in existing and not deps:
                tasks[target]["priority"] = priority
            else:
                raise ValueError("Routing returned an unresolved task or action")
            affected.append(target)
        entry.update(status="applied", tasks=list(dict.fromkeys(affected)))

    def route(self, codex, entry, state):
        with self.change() as current:
            self.reserve(current)
            current["messages"][entry["id"]]["status"] = "routing"
        known = [{"id": task["id"], "title": task["title"], "status": task["status"]}
                 for task in state["tasks"].values()]
        thread = codex.start_thread(self.repo, routing=True)
        turn = codex.start_turn(thread, (
            "Classify this developer inbox message. Do not use tools. Split distinct requests. "
            "Use create for new work, revise for an unambiguous existing task, and prioritize for "
            "an explicit scheduling change. For create, list existing task IDs only for explicit "
            "acceptance dependencies. For revise and prioritize, use the existing ID and empty dependencies. "
            "Preserve exact requirements and literals without inventing details. Return empty actions "
            "when the referent cannot be resolved. Data follows:\n"
            + json.dumps({"tasks": known, "message": entry["text"]}, ensure_ascii=False)
        ), SCHEMA)
        result, answer = codex.wait_turn(thread, turn)
        if result["status"] != "completed":
            raise RuntimeError(f"Routing turn {result['status']}")
        with self.change() as current:
            self.apply(current["messages"][entry["id"]], json.loads(answer)["actions"], current)

    def prepare(self, task_id):
        with self.change() as state:
            task = state["tasks"][task_id]
            if task["run"] is not None or task["status"] != "queued":
                return
            dependencies = {}
            for key in task["dependencies"]:
                dep = state["tasks"][key]
                if not dep["accepted"] or not self.current(dep, state):
                    return
                dependencies[key] = dep["accepted"]
            base = git(self.repo, "rev-parse", "HEAD")
            if task["deliveries"]:
                last = task["deliveries"][-1]
                if last["dependencies"] == dependencies:
                    base = last["sha"]
            elif task["attempts"]:
                base = task["attempts"][-1]["base"]
            attempt = len(task["attempts"]) + 1
            task.update(status="running", run={
                "phase": "prepare", "revision": task["revision"], "base": base,
                "attempt": attempt, "dependencies": dependencies,
                "requirements": copy.deepcopy(task["requirements"]),
            })

    def execute(self, codex, task):
        task_id, run = task["id"], task["run"]
        worktree = self.directory / f"{task_id}-{run['attempt']}"
        if run["phase"] == "prepare":
            if not worktree.exists():
                git(self.repo, "worktree", "add", "--detach", str(worktree), run["base"])
            if not worktree.samefile(git(worktree, "rev-parse", "--show-toplevel")):
                raise RuntimeError(f"Unexpected worktree root: {worktree}")
            for sha in run["dependencies"].values():
                git(worktree, "merge", "--no-edit", sha)
            thread = codex.start_thread(worktree)
            head = git(worktree, "rev-parse", "HEAD")
            with self.change() as state:
                self.reserve(state)
                state["tasks"][task_id]["run"].update(phase="dispatched", thread=thread, head=head)
            try:
                turn = codex.start_turn(thread, (
                    "Implement this Quark task in this worktree. Follow repository instructions. "
                    "Make the smallest change that satisfies the requirements. Run relevant local checks "
                    "and summarize results. Do not commit, push, merge, or edit other worktrees.\n"
                    + json.dumps({"title": task["title"], "requirements": run["requirements"],
                                  "dependencyCommits": run["dependencies"]}, ensure_ascii=False)
                ))
            except RequestError as error:
                self.finish(task_id, worktree, error=str(error))
                return
            with self.change() as state:
                state["tasks"][task_id]["run"]["turn"] = turn
            result, answer = codex.wait_turn(thread, turn)
        else:
            head = run["head"]
            history = codex.call("thread/read", {"threadId": run["thread"], "includeTurns": True})
            turns = history["thread"]["turns"]
            if len(turns) != 1 or (run.get("turn") and turns[0]["id"] != run["turn"]):
                with self.change() as state:
                    state["tasks"][task_id].update(
                        status="blocked", error="Cannot prove which turn wrote this worktree",
                        run=dict(run, phase="uncertain"),
                    )
                return
            result = turns[0]
            if result["status"] == "inProgress":
                return
            answer = next((item["text"] for item in reversed(result.get("items", []))
                           if item["type"] == "agentMessage"), "")
        if result["status"] != "completed":
            self.finish(task_id, worktree, error=f"Execution {result['status']}")
            return
        if self.check:
            try:
                result = subprocess.run(self.check, cwd=worktree, capture_output=True, text=True,
                                        encoding="utf-8", errors="replace", timeout=120)
            except (OSError, subprocess.TimeoutExpired) as error:
                self.finish(task_id, worktree, error=f"Could not run verification: {error}")
                return
            if result.returncode:
                self.finish(task_id, worktree, error=f"Verification failed:\n{(result.stdout + result.stderr)[-4000:]}")
                return
        git(worktree, "add", "--all")
        changed = git(worktree, "diff", "--cached", "--name-only")
        if changed:
            git(worktree, "commit", "-m", f"Quark {task_id} revision {run['revision']}")
        sha = git(worktree, "rev-parse", "HEAD")
        if sha == head and not self.check:
            self.finish(task_id, worktree, error=f"No code changes or configured verification.\n{answer}".strip())
            return
        self.finish(task_id, worktree, sha=sha, summary=answer)

    def finish(self, task_id, worktree, *, sha=None, summary="", error=None):
        with self.change() as state:
            task = state["tasks"][task_id]
            run = task["run"]
            task["attempts"].append(dict(run, worktree=str(worktree), error=error))
            if sha:
                task["deliveries"].append({
                    "sha": sha, "revision": run["revision"], "dependencies": run["dependencies"],
                    "worktree": str(worktree), "summary": summary,
                    "check": "passed" if self.check else "not configured",
                })
            status = "blocked" if error else "review"
            if task["revision"] != run["revision"] or any(
                state["tasks"][key]["accepted"] != value for key, value in run["dependencies"].items()
            ):
                status = "queued"
            task.update(run=None, status=status, error=error)

    def step(self, codex):
        state = self.snapshot()
        for task in state["tasks"].values():
            if task["run"] and task["run"]["phase"] != "uncertain":
                try:
                    self.execute(codex, task)
                except Exception as error:
                    run = self.snapshot()["tasks"][task["id"]]["run"]
                    if run["phase"] == "dispatched":
                        raise
                    self.finish(task["id"], self.directory / f"{task['id']}-{run['attempt']}", error=str(error))
                return
        for entry in state["messages"].values():
            if entry["status"] in {"recorded", "routing"}:
                try:
                    if entry["status"] == "routing":
                        raise RuntimeError("Routing was interrupted. Retry this recorded input.")
                    self.route(codex, entry, state)
                except Exception as error:
                    with self.change() as current:
                        current["messages"][entry["id"]].update(status="blocked", error=str(error))
                return
        for task in state["tasks"].values():
            if task["status"] in {"review", "accepted"} and not self.current(task, state):
                with self.change() as current:
                    current["tasks"][task["id"]].update(status="queued", accepted=None)
                return
        for task in sorted(state["tasks"].values(), key=lambda item: not item["priority"]):
            if task["status"] == "queued":
                self.prepare(task["id"])
                if self.snapshot()["tasks"][task["id"]]["run"]:
                    return
