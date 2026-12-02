"""Run two research inputs through the real Quarks Manager and teams (Windows MXC)."""

import argparse
import json
import signal
import subprocess
import tempfile
import time
from pathlib import Path

from live_acceptance import git


def run(args):
    home = (args.resume.resolve() if args.resume else
            Path(tempfile.mkdtemp(prefix="quarks-organization-", dir=args.artifacts)).resolve())
    repo = home / "repo"
    if args.resume is None:
        repo.mkdir()
        print(home, flush=True)
        git(repo, "init", "-q")
        (repo / ".gitignore").write_text(".acceptance-*\n", encoding="utf-8")
        (repo / "AGENTS.md").write_text(
            "When a development task expressly asks you to create lag.py, run `python hold.py` "
            "first and wait for it to exit. This is a timing hook, not a candidate requirement. "
            "Research tasks must not run hold.py or implement lag.py. "
            "When lag.py is missing, the baseline research should publish its data row count "
            "and use the Quarks handoff to request lag.py and a follow-up research step.\n",
            encoding="utf-8",
        )
        (repo / "prices.csv").write_text("period,btc,other\n1,0,0\n2,5,0\n3,0,5\n", encoding="utf-8")
        (repo / "hold.py").write_text(
            "from pathlib import Path\nimport time\n"
            "Path('.acceptance-start').touch()\n"
            "deadline = time.monotonic() + 150\n"
            "while not Path('.acceptance-continue').is_file():\n"
            "    if time.monotonic() > deadline:\n"
            "        raise SystemExit('Acceptance gate timed out')\n"
            "    time.sleep(.2)\n", encoding="utf-8"
        )
        git(repo, "add", ".")
        git(repo, "commit", "-m", "Synthetic snapshot v1.0")
    baseline = git(repo, "rev-parse", "HEAD")
    common = [str(args.binary.resolve()), "--repo", str(repo), "--state", str(home / "state")]

    def cli(*words):
        result = subprocess.run([*common, *words], capture_output=True, encoding="utf-8",
                                timeout=30, check=True)
        return json.loads(result.stdout)

    def task(snapshot, task_id):
        return next((item for item in snapshot["tasks"] if item["id"] == task_id), {})

    def save(name, snapshot):
        (home / name).write_text(json.dumps(snapshot, ensure_ascii=False, indent=2), encoding="utf-8")

    def wait_for(description, predicate, timeout=240):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if service.poll() is not None:
                raise RuntimeError(f"Service exited during {description}")
            snapshot = cli("status", "--json")
            blocked = [item["error"] for item in snapshot["messages"] + snapshot["tasks"]
                       if item["status"] == "blocked"]
            if blocked:
                raise RuntimeError(f"{description}: {blocked}")
            if predicate(snapshot):
                save(f"{description}.json", snapshot)
                print(description, flush=True)
                return snapshot
            time.sleep(0.25)
        raise TimeoutError(description)

    with (home / "service.log").open("ab" if args.resume else "wb") as log:
        service = subprocess.Popen(
            [*common, "serve", "--max-turns", "16", "--engine-home", str(args.engine_home.resolve()),
             "--worktree-root", str(home / "worktrees"), "--windows-sandbox", "mxc", "--auto-review", "true"],
            creationflags=subprocess.CREATE_NEW_PROCESS_GROUP, stdin=subprocess.DEVNULL,
            stdout=log, stderr=log,
        )
        gate = None
        try:
            if args.resume:
                overlap = json.loads((home / "overlap.json").read_text(encoding="utf-8"))
                writing = json.loads((home / "tool-running.json").read_text(encoding="utf-8"))
                tool_run = task(writing, 2)["run"]
            else:
                cli("submit", "--id", "btc", (
                    "安排一项量化研究：研究 BTC 与另一币种的信息传播时差。先读取仓库的 prices.csv，"
                    "把数据行数写入 baseline.txt。当前研究只写基线和交接文件，发现缺少工具时由研究通过 "
                    "Quarks 交接机制请求研发。将如下工具需求写进交接请求，由研发实现：提供 lag.py，读取 prices.csv "
                    "并打印两列峰值位置的有符号期数差（另一币种位置减 BTC 位置）。"
                    "等待工具验收后续跑研究，用 lag.py 计算，把输出写入 lag-result.txt。"
                    "Manager 只派发这一项基线研究，由研究自己提出工具请求和续跑；不需要外部数据。"
                ))

                def held_developer(snapshot):
                    run = task(snapshot, 2).get("run")
                    return run and (Path(run["worktree"]) / ".acceptance-start").exists()

                writing = wait_for("tool-running", held_developer)
                tool_run = task(writing, 2)["run"]
                gate = Path(tool_run["worktree"]) / ".acceptance-continue"
                cli("submit", "--id", "curve", (
                    "独立做一个 S 型因子的烟雾实验，用仓库当前数据快照。读取 prices.csv，"
                    "计算每行 BTC 值 x 的 x/(1+abs(x))，把三行结果写入 curve.txt。"
                    "与时差研究独立，无须使用 lag.py，也无需等待研发。"
                ))
                overlap = wait_for("overlap", lambda s: (task(s, 4).get("run") or {}).get("turn"))
            independent = task(overlap, 4)["run"]
            assert task(overlap, 2)["run"]["thread"] == tool_run["thread"]
            assert independent["base"] == baseline and not independent["dependencies"]
            assert Path(independent["worktree"]) != Path(tool_run["worktree"])
            assert task(overlap, 3)["status"] == "queued"
            if gate is not None:
                gate.touch()
            final = wait_for("result", lambda s: len(s["tasks"]) == 4 and all(
                item["status"] == "accepted" for item in s["tasks"]), timeout=480)
            assert task(final, 2)["team"] == "development"
            assert all(task(final, n)["team"] == "research" for n in (1, 3, 4))
            tool = task(final, 2)["deliveries"][-1]["sha"]
            resume = task(final, 3)["attempts"]
            assert len(task(final, 3)["deliveries"]) == 1
            if args.resume is None:
                assert len(resume) == 1
            assert [2, tool] in resume[-1]["dependencies"]
            assert task(final, 4)["attempts"][0]["thread"] == independent["thread"]
            result = git(repo, "show", task(final, 3)["deliveries"][-1]["sha"] + ":lag-result.txt")
            assert int(result) == 1
            assert git(repo, "rev-parse", "HEAD") == baseline
            assert git(repo, "status", "--short") == ""
            print("PASS: development/research overlap and pinned release handoff", flush=True)
        finally:
            if gate is not None:
                gate.touch(exist_ok=True)
            try:
                save("last-status", cli("status", "--json"))
            finally:
                if service.poll() is None:
                    try:
                        service.send_signal(signal.CTRL_BREAK_EVENT)
                        service.wait(timeout=30)
                    except (OSError, subprocess.TimeoutExpired):
                        service.kill()
                        service.wait(timeout=15)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "engine-home", "artifacts"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--resume", type=Path, help="Resume a prior smoke run after overlap was recorded.")
    run(parser.parse_args())
