"""Probe the five-chapter inbox and two independent mid-turn edits using Luna."""

import argparse
import json
import signal
import subprocess
import tempfile
import time
from pathlib import Path

from live_acceptance import git


PLAN = (
    "规划一部五章的中式修仙短篇，每章正文2000字。总纲设定为燃血修行，第一章线索是铜铃。"
    "把总纲、五份章纲、五份正文和五份连续性审查各建成可单独验收的任务。"
    "每章章纲等总纲及此前所有章纲验收；正文等总纲、本章章纲及前一章的审查；"
    "每章审查等本章正文，检查前后矛盾和未授权线索。这里只测试编排。"
)


def matches_plan(tasks):
    """Check graph shape independently of task IDs or the planner's creation order."""
    parents = {"world": []}
    outlines = []
    for chapter in range(1, 6):
        outline, draft, review = (f"{kind}-{chapter}" for kind in ("outline", "draft", "review"))
        parents[outline] = ["world", *outlines]
        outlines.append(outline)
        parents[draft] = ["world", outline]
        if chapter > 1:
            parents[draft].append(f"review-{chapter - 1}")
        parents[review] = [draft]
    if len(tasks) != len(parents):
        return False
    roles = list(parents)

    def match(assigned):
        if len(assigned) == len(roles):
            return True
        role = roles[len(assigned)]
        expected = sorted(assigned[parent] for parent in parents[role])
        return any(match({**assigned, role: t["id"]}) for t in tasks
                   if t["id"] not in assigned.values() and sorted(t["dependencies"]) == expected)

    return match({})


def probe(args, root, name, target=None, writing=None, edit=None):
    directory = root / name
    repo = directory / "repo"
    repo.mkdir(parents=True)
    git(repo, "init", "-q")
    (repo / ".gitignore").write_text(".quarks-live-*\n", encoding="utf-8")
    (repo / "AGENTS.md").write_text(
        "Before writing draft-1.txt or draft-3.txt for the first time in a worktree, "
        "run `python hold.py` once from that worktree and wait for it to exit. "
        "This is an acceptance timing fixture. Treat it as a step inside the existing draft task.\n",
        encoding="utf-8",
    )
    (repo / "hold.py").write_text(
        "from pathlib import Path\n"
        "import time\n"
        "Path('.quarks-live-start').touch()\n"
        "deadline = time.monotonic() + 150\n"
        "while not Path('.quarks-live-continue').exists():\n"
        "    if time.monotonic() > deadline:\n"
        "        raise SystemExit('Acceptance gate timed out')\n"
        "    time.sleep(0.2)\n",
        encoding="utf-8",
    )
    git(repo, "add", ".gitignore", "AGENTS.md", "hold.py")
    git(repo, "commit", "-m", "Fixture")
    common = [str(args.binary.resolve()), "--repo", str(repo), "--state", str(directory / "state")]

    def cli(*words):
        result = subprocess.run(common + list(words), capture_output=True, encoding="utf-8",
                                check=True, timeout=30)
        return json.loads(result.stdout)

    def wait_until(predicate):
        deadline = time.monotonic() + 240
        while time.monotonic() < deadline:
            if service.poll() is not None:
                raise RuntimeError(f"{name}: service exited; see service.log")
            snapshot = cli("status", "--json")
            if predicate(snapshot):
                return snapshot
            for item in snapshot["messages"] + snapshot["tasks"]:
                if item["status"] == "blocked":
                    raise RuntimeError(f"{name}: {item['error']}")
            time.sleep(0.15)
        raise TimeoutError(name)

    def save(filename, value):
        (directory / filename).write_text(json.dumps(value, ensure_ascii=False, indent=2),
                                          encoding="utf-8")

    with (directory / "service.log").open("wb") as log:
        service = subprocess.Popen(common + ["serve", "--max-turns", "1" if not target else "6",
                                   "--engine-home", str(args.engine_home.resolve()),
                                   "--worktree-root", str(directory / "worktrees"),
                                   "--windows-sandbox", "mxc", "--model", "gpt-5.6-luna"],
                                   stdout=log, stderr=log, stdin=subprocess.DEVNULL,
                                   creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
        gate = None
        try:
            if not target:
                cli("submit", PLAN)
                result = wait_until(lambda s: s["messages"][0]["status"] in ("accepted", "blocked"))
                save("result.json", result)
                return {"tasks": len(result["tasks"]), "graph_matches": matches_plan(result["tasks"]),
                        "edges": sum(len(t["dependencies"]) for t in
                        result["tasks"]), "error": result["messages"][0]["error"], "turns": result["turns"]}
            cli("submit", target)
            before = wait_until(lambda s: len(s["tasks"]) == 1 and s["tasks"][0]["status"] == "review")
            upstream = before["tasks"][0]
            subprocess.run(common + ["accept", str(upstream["id"]), str(upstream["revision"]),
                           upstream["deliveries"][-1]["sha"]], check=True, capture_output=True, timeout=30)
            cli("submit", writing)

            def held_writer(snapshot):
                if len(snapshot["tasks"]) != 2:
                    return False
                task = snapshot["tasks"][1]
                run = task["run"]
                return run and run["turn"] and (Path(run["worktree"]) / ".quarks-live-start").exists()

            running = wait_until(held_writer)
            gate = Path(running["tasks"][1]["run"]["worktree"]) / ".quarks-live-continue"
            save("running.json", running)
            receipt = cli("submit", edit)
            after = cli("status", "--json")
            save("after-submit.json", after)
            result = wait_until(lambda s: s["messages"][-1]["status"] in ("accepted", "blocked"))
            save("result.json", result)
            gate.touch()
            finished = wait_until(lambda s: s["tasks"][1]["run"] is None and s["tasks"][1]["deliveries"])
            save("after-writer.json", finished)
            writer = finished["tasks"][1]
            old_candidate = writer["deliveries"][-1]
            acceptance = subprocess.run(
                common + ["accept", str(writer["id"]), str(old_candidate["revision"]), old_candidate["sha"]],
                capture_output=True, encoding="utf-8", timeout=30,
            )
            rejected = acceptance.returncode != 0 and any(
                reason in acceptance.stderr
                for reason in ("Task has no reviewable candidate", "Candidate is stale")
            )
            return {"received": receipt["status"], "writer_active_after_submit": bool(after["tasks"][1]["run"]),
                    "edit_state_after_submit": after["messages"][-1]["status"],
                    "target_revision_after_submit": after["tasks"][0]["revision"],
                    "routed_to_expected_task": result["messages"][-1]["tasks"] == [upstream["id"]],
                    "target_revision_after_routing": result["tasks"][0]["revision"],
                    "writer_active_after_routing": bool(result["tasks"][1]["run"]),
                    "old_writer_candidate_rejected": writer["status"] == "queued" and rejected,
                    "turns": result["turns"]}
        finally:
            try:
                save("last-status.json", cli("status", "--json"))
            finally:
                if gate is not None:
                    gate.touch(exist_ok=True)
                if service.poll() is None:
                    try:
                        service.send_signal(signal.CTRL_BREAK_EVENT)
                        service.wait(timeout=30)
                    except (OSError, subprocess.TimeoutExpired):
                        service.kill()
                        service.wait(timeout=15)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("binary", "engine-home", "artifacts"):
        parser.add_argument("--" + key, type=Path, required=True)
    parser.add_argument("--case", action="append", choices=("plan", "chapter", "world"))
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix="novel-inbox-", dir=args.artifacts)).resolve()
    print(root, flush=True)
    cases = [
        ("plan",),
        ("chapter", "创建第一章章纲，写 outline-1.txt，唯一线索是铜铃。",
         "请新建第一章正文任务，依照已验收的第一章章纲，写 draft-1.txt，用十个山字占位。",
         "我改主意了，把第一章章纲里的铜铃换成玉简。"),
        ("world", "创建小说总纲，写 world.txt，设定为燃血修行。",
         "新建第三章正文任务，依照已验收的小说总纲写 draft-3.txt，用十个山字占位。",
         "修改小说总纲，从燃血修行改为借月修行，前文也要遵循新设定。"),
    ]
    results = {}
    for case in cases:
        if args.case and case[0] not in args.case:
            continue
        try:
            results[case[0]] = probe(args, root, *case)
        except Exception as error:
            results[case[0]] = {"probe_error": str(error)}
        (root / "summary.json").write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")
        print(case[0], results[case[0]], flush=True)
    # Any missing graph, failed attribution or late edit fails this entry-point gate.
    passed = all(
        item.get("graph_matches") if name == "plan" else
        item.get("routed_to_expected_task") and item.get("writer_active_after_routing")
        and item.get("old_writer_candidate_rejected")
        for name, item in results.items()
    )
    raise SystemExit(0 if passed else 1)
