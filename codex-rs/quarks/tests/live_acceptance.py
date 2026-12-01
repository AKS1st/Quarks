"""Run the paid, six-turn Quarks A/B acceptance against a built binary."""

import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time


def git(repo, *args):
    return subprocess.check_output(
        ["git", "-C", str(repo), "-c", "user.name=Quarks Acceptance",
         "-c", "user.email=acceptance@localhost", "-c", "commit.gpgsign=false", *args],
        encoding="utf-8",
    ).strip()


def descendants(parent):
    if os.name == "nt":
        command = (
            "Get-CimInstance Win32_Process | Select-Object "
            "ProcessId,ParentProcessId,Name | ConvertTo-Json -Compress"
        )
        processes = json.loads(subprocess.check_output(
            ["powershell.exe", "-NoProfile", "-Command", command],
            encoding="utf-8", errors="replace",
        ))
        rows = [(row["ProcessId"], row["ParentProcessId"], row["Name"]) for row in processes]
    else:
        lines = subprocess.check_output(
            ["ps", "-eo", "pid=,ppid=,comm="], encoding="utf-8",
        ).splitlines()
        rows = [(int(pid), int(ppid), name) for pid, ppid, name in
                (line.strip().split(maxsplit=2) for line in lines)]
    seen = {parent}
    while True:
        following = {pid for pid, ppid, _ in rows if ppid in seen} | seen
        if following == seen:
            return [(pid, name) for pid, _, name in rows if pid in seen]
        seen = following


def run(args):
    directory = Path(tempfile.mkdtemp(prefix="quarks-live-", dir=args.artifacts)).resolve()
    repo = directory / "repo"
    repo.mkdir()
    print(f"Acceptance artifacts: {directory}", flush=True)
    git(repo, "init", "-q")
    (repo / "README.md").write_text("# Expense fixture\n", encoding="utf-8")
    git(repo, "add", "README.md")
    git(repo, "commit", "-m", "Fixture")
    base = git(repo, "rev-parse", "HEAD")
    (repo / "personal.txt").write_text("Uncommitted user work\n", encoding="utf-8")

    common = [str(args.binary.resolve()), "--repo", str(repo), "--state", str(directory / "state")]
    serve = common + ["serve", "--max-turns", "6", "--model", args.model,
                      "--worktree-root", str(directory / "worktrees")]
    if args.engine_home is not None:
        serve += ["--engine-home", str(args.engine_home.resolve())]
    if args.windows_sandbox is not None:
        serve += ["--windows-sandbox", args.windows_sandbox]

    def cli(*words, ok=True):
        result = subprocess.run(common + list(map(str, words)), capture_output=True,
                                encoding="utf-8", timeout=15)
        if ok and result.returncode:
            raise RuntimeError(f"Quarks {words[0]}: {result.stderr.strip()}")
        return result

    def status():
        return json.loads(cli("status", "--json").stdout)

    def get_task(snapshot, task_id):
        return next((task for task in snapshot["tasks"] if task["id"] == task_id), {})

    def wait(predicate, description):
        deadline = time.monotonic() + args.timeout
        while time.monotonic() < deadline:
            if service.poll() is not None:
                raise RuntimeError(f"Service exited while waiting for {description}: see service.log")
            snapshot = status()
            if predicate(snapshot):
                return snapshot
            blocked = [item for key in ("messages", "tasks") for item in snapshot[key]
                       if item["status"] == "blocked"]
            if blocked:
                raise RuntimeError(f"{description}: {blocked}")
            time.sleep(0.15)
        raise TimeoutError(f"Timed out waiting for {description}: {status()}")

    def candidate(task_id, revision):
        snapshot = wait(lambda data: get_task(data, task_id).get("status") == "review"
                        and get_task(data, task_id)["deliveries"][-1]["revision"] == revision,
                        f"T{task_id} revision {revision}")
        return get_task(snapshot, task_id)["deliveries"][-1]

    def process_check():
        rows = descendants(service.pid)
        assert any(pid == service.pid for pid, _ in rows), rows
        assert not any(Path(name).stem.lower() == "codex" for _, name in rows), rows
        with (directory / "process-tree.jsonl").open("a", encoding="utf-8") as log:
            log.write(json.dumps(rows) + "\n")

    def spawn(log):
        kwargs = {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if os.name == "nt" else {}
        return subprocess.Popen(serve, stdin=subprocess.DEVNULL, stdout=log, stderr=log, **kwargs)

    def ready(prior_starts):
        deadline = time.monotonic() + args.timeout
        while time.monotonic() < deadline:
            logs = (directory / "service.log").read_text(encoding="utf-8", errors="replace")
            if service.poll() is not None:
                raise RuntimeError(f"Quarks could not start: {logs}")
            if logs.count("Quarks running for ") > prior_starts:
                return
            time.sleep(0.15)
        raise TimeoutError("Quarks did not start: see service.log")

    def stop(service):
        if service.poll() is not None:
            return
        try:
            service.send_signal(signal.CTRL_BREAK_EVENT if os.name == "nt" else signal.SIGINT)
        except OSError:
            service.terminate()
        try:
            service.wait(timeout=60)
        except subprocess.TimeoutExpired:
            service.kill()
            service.wait(timeout=15)

    with (directory / "service.log").open("wb") as log:
        service = spawn(log)
        try:
            ready(0)
            process_check()
            cli("submit", "--id", "a", "Add export.csv at the repo root. Write exactly the header amount and one data row 12.5.")
            a1 = candidate(1, 1)
            assert git(repo, "show", f"{a1['sha']}:export.csv") == "amount\n12.5"
            cli("submit", "--id", "b", 'Add settings.toml at the repo root containing exactly theme = "dark".')
            wait(lambda data: get_task(data, 2).get("status") == "running", "B execution")
            cli("submit", "--id", "a-fix", "--task", 1, "--candidate", a1["sha"],
                "Write the amount in export.csv to two decimal places: 12.50. Keep the header.")
            cli("submit", "--id", "a-fix", "--task", 1, "--candidate", a1["sha"],
                "Write the amount in export.csv to two decimal places: 12.50. Keep the header.")
            stale = cli("accept", 1, 1, a1["sha"], ok=False)
            assert stale.returncode != 0 and (
                "Candidate is stale" in stale.stderr or "Task has no reviewable candidate" in stale.stderr
            ), stale.stderr
            process_check()
            b1 = candidate(2, 1)
            cli("submit", "--id", "b-fix", "--task", 2, "--candidate", b1["sha"],
                'Change the theme in settings.toml to "light".')
            a2, b2 = candidate(1, 2), candidate(2, 2)
            assert git(repo, "show", f"{a2['sha']}:export.csv") == "amount\n12.50"
            assert git(repo, "show", f"{b1['sha']}:settings.toml") == 'theme = "dark"'
            assert git(repo, "show", f"{b2['sha']}:settings.toml") == 'theme = "light"'
            assert git(repo, "ls-tree", "--name-only", a2["sha"], "settings.toml") == ""
            assert git(repo, "ls-tree", "--name-only", b2["sha"], "export.csv") == ""
            assert git(repo, "status", "--short") == "?? personal.txt"
            assert git(repo, "rev-parse", "HEAD") == base
        finally:
            stop(service)

    with (directory / "service.log").open("ab") as log:
        service = spawn(log)
        try:
            ready(1)
            persisted = status()
            assert len(persisted["messages"]) == 4
            assert persisted["turns"] == 6
            assert [len(task["attempts"]) for task in persisted["tasks"]] == [2, 2]
            cli("accept", 1, 2, a2["sha"])
            cli("accept", 2, 2, b2["sha"])
            final = status()
            assert [task["status"] for task in final["tasks"]] == ["accepted", "accepted"]
            (directory / "result.json").write_text(
                json.dumps(dict(final, model=args.model, windows_sandbox=args.windows_sandbox),
                           ensure_ascii=False, indent=2),
                encoding="utf-8",
            )
        finally:
            stop(service)
    print("PASS: A/B feedback, stale acceptance, isolated Git candidates and persisted review")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--engine-home", type=Path)
    parser.add_argument("--model", choices=("gpt-5.6-luna", "gpt-6-luna"), default="gpt-5.6-luna")
    parser.add_argument("--windows-sandbox", choices=("elevated", "unelevated", "mxc"))
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--timeout", type=int, default=240)
    run(parser.parse_args())
