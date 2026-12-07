#!/usr/bin/env python3
"""Deterministic workflow fixture; no model or provider requests."""
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import time

if "--version" in sys.argv:
    print("Claude fixture")
    raise SystemExit
if any(arg.startswith("/rename ") for arg in sys.argv):
    print(json.dumps({"type": "result", "subtype": "success", "result": "Renamed"}))
    raise SystemExit

root = Path(os.environ["PROPORTIONAL_ROOT"])
if "--no-session-persistence" in sys.argv and "--system-prompt" in sys.argv:
    assert sys.argv[sys.argv.index("--tools") + 1] == ""
    assert "--safe-mode" in sys.argv and "--strict-mcp-config" in sys.argv
    assert json.loads(sys.argv[sys.argv.index("--mcp-config") + 1]) == {"mcpServers": {}}
    assert sys.argv[sys.argv.index("--max-turns") + 1] == "1"
    packet = json.loads(sys.argv[-1])
    with (root / "classifications.jsonl").open("a") as log:
        log.write(json.dumps(packet) + "\n")
    decision = {"action": "INSUFFICIENT", "evidence": [], "why": "No independent progress.", "next": "Inspect the original check"}
    if os.environ.get("PROPORTIONAL_MODE") == "progress-classifier":
        assert packet["stage"] == "Apply" and packet["observations"]
        decision.update(action="EXTEND", evidence=[0], why="The measurement returned a sample.", next="Collect the final measurement")
    print(json.dumps({"type": "result", "is_error": False, "total_cost_usd": 0.02, "result": json.dumps(decision)}))
    raise SystemExit
prompt = sys.stdin.readline() if "stream-json" in sys.argv else "\n".join(sys.argv)
if "CONTRACT PREFLIGHT — READ ONLY, REPORT ONLY" in prompt:
    with (root / "preflights.jsonl").open("a") as out:
        out.write(json.dumps({"prompt": prompt, "arguments": sys.argv,
                              "effort": os.environ.get("CLAUDE_CODE_EFFORT_LEVEL")}) + "\n")
    status = "BLOCKED" if "CONTRADICTORY" in Path("contract.md").read_text() else "READY"
    summary = ("contract.md#OWN-01 requires a successful UNAVAILABLE reply, but acceptance.sh:3 requires an unavailable error under the same reuse profile. The maintainer must reconcile the protected assertion before implementation."
               if status == "BLOCKED" else "Reviewed contract.md, inventory.json and acceptance.sh. Consistent repair inputs; a failing seed is expected.")
    mode = os.environ.get("PROPORTIONAL_MODE", "repair")
    if mode == "edit-preflight":
        Path("program.py").write_text("print('unauthorized correction')\n")
    if mode == "incomplete-preflight":
        status = "INCOMPLETE"
        summary = "Acceptance oracle review remains unfinished."
    print(json.dumps({"type": "result", "subtype": "success", "structured_output": {"opsx_status": status, "summary": summary}}))
    raise SystemExit
state = json.loads(Path(".git/opsx-build/last-run.json").read_text())
stage = state["stage"]
name = state["change"]
mode = os.environ.get("PROPORTIONAL_MODE", "repair")
calls = root / "calls.jsonl"
with calls.open("a") as out:
    out.write(json.dumps({"stage": stage, "change": name, "bootstrap": state["bootstrap"], "prompt": prompt}) + "\n")
result = {"opsx_status": "READY", "summary": f"Fixture completed {name} {stage}"}
change = Path("openspec/changes") / name

def git_commit():
    paths = [p for p in ("automation", "openspec", "program.py", "DELIVERY.md", "AGENTS.md", "CLAUDE.md") if Path(p).exists()]
    subprocess.run(["git", "add", *paths], check=True)
    dirty = subprocess.run(["git", "diff", "--cached", "--quiet"]).returncode
    if dirty:
        subprocess.run(["git", "commit", "-qm", f"Fixture {name} {stage}"], check=True)

def brief(path):
    path.write_text("# Example delivery\n\n## Objective\nRepair the running program while preserving its other behaviour.\n\n## Prerequisites\nPending render.\n\n## Supplied requirements\nPending render.\n\n## Acceptance Criteria\nThe assigned behaviour works.\n\n## Required Tests\nRun the assigned checks and deliver DELIVERY.md.\n")

def render():
    subprocess.run([os.environ["PROPORTIONAL_RUNNER"], "--no-config", "--no-campaign-config", "render-agenda"], check=True)

if stage == "explore":
    pass
elif state["bootstrap"] and stage in ("propose", "repair"):
    if "CONTRADICTORY" in Path("contract.md").read_text():
        result = {"opsx_status": "BLOCKED", "summary": "contract.md#OWN-01 contradicts the protected test. The maintainer must correct those inputs before implementation."}
    elif mode == "interrupt" and not (root / "interrupted").exists():
        (root / "interrupted").touch()
        result = {"opsx_status": "BLOCKED", "summary": "Fixture interruption before assignment completion"}
    else:
        record = json.loads((root / "record.json").read_text())
        if mode in ("rebuild", "cross-scope-finding", "omitted-rejected-blocker"):
            record["slices"].append({"path": "0002-program.md", "requires": ["0001-delivery.md"]})
            record["obligations"][1]["accountable"] = "0002-program.md"
            record["acceptance"][1]["slices"].append("0002-program.md")
        if mode in ("missing", "repair-assignment") and stage == "propose":
            record["obligations"].pop(0)
        if mode == "cycle":
            record["slices"][0]["requires"] = ["0002-program.md"]
            record["slices"].append({"path": "0002-program.md", "requires": ["0001-delivery.md"]})
        Path("automation/slices").mkdir(parents=True, exist_ok=True)
        Path("automation/slices/assignments.json").write_text(json.dumps(record))
        for entry in record["slices"]:
            brief(Path("automation/slices") / entry["path"])
        brief(Path("automation/slices/9999-project-acceptance.md"))
        if mode not in ("missing", "cycle", "repair-assignment") or stage == "repair":
            render()
        if mode == "stale":
            p = Path("automation/slices/9999-project-acceptance.md")
            p.write_text(p.read_text().replace("sh acceptance.sh", "true"))
elif stage == "propose" and name == "9999-project-acceptance":
    record = json.loads(Path("automation/slices/assignments.json").read_text())
    path = "0003-maintainer-correction.md"
    record["slices"].append({"path": path, "requires": [record["slices"][-1]["path"]]})
    for allocation in record["obligations"]:
        allocation["contributors"].append(path)
    for route in record["acceptance"]:
        if route["id"] == "BUILDER-01":
            route["slices"].append(path)
    Path("automation/slices/assignments.json").write_text(json.dumps(record))
    brief(Path("automation/slices") / path)
    render()
    result["opsx_status"] = "REPLANNED"
elif stage == "propose":
    change.mkdir(parents=True, exist_ok=True)
    (change / ".openspec.yaml").write_text("schema: opsx-supplied-contracts\n")
    (change / "proposal.md").write_text("## Purpose\nRepair the program and deliver its report.\n\n## Supplied requirements\n- [OWN-01](../../../contract.md#OWN-01)\n\n## Planning references\nSee the existing assignment.\n")
    (change / "tasks.md").write_text("- [ ] 1.1 Repair the program, test it and write DELIVERY.md.\n")
elif stage in ("apply", "repair"):
    message = os.environ.get("EXPECTED_MESSAGE", "repaired")
    if mode == "final-failure" and stage == "apply":
        message = "incorrect"
    Path("program.py").write_text(f"print({message!r})\n")
    Path("DELIVERY.md").write_text(f"Delivered message: {message}\n")
    if stage == "apply" and mode.startswith("progress-"):
        if mode == "progress-classifier":
            print(json.dumps({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "sample", "name": "Bash", "input": {"command": "measure --fixture-sensitive-argument"}}]}}), flush=True)
            print(json.dumps({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "sample", "content": "fixture-sensitive-output"}]}}), flush=True)
            time.sleep(4.2)
        elif mode == "progress-stalled":
            time.sleep(10)
        elif mode == "progress-coding":
            time.sleep(3)
        else:
            helper = shlex.split(re.search(r"For checks you need to run, prefer (.+?) with one JSON object", prompt)[1])
            command = {"progress-completed": "true", "progress-repeated": "true",
                       "progress-check-timeout": "sleep 10"}.get(mode, "sleep 3")
            check = {"key": "fixture-check", "command": command, "cwd": str(Path.cwd()),
                     "tools": [], "runtime": "unknown", "runtime_reason": "Fixture executes each check",
                     "timeout_seconds": 4 if mode == "progress-check-timeout" else 12}
            subprocess.run(helper, input=json.dumps(check), text=True, check=mode != "progress-check-timeout")
            if mode == "progress-completed":
                time.sleep(3)
            if mode in ("progress-dried-up", "progress-check-timeout"):
                time.sleep(10)
            if mode == "progress-rolling":
                check.update(key="next-check", command="sleep 3; true")
                subprocess.run(helper, input=json.dumps(check), text=True, check=True)
            if mode in ("progress-repeated", "progress-repeated-live"):
                if mode == "progress-repeated":
                    time.sleep(2.3)
                check["key"] = "renamed-fixture-check"
                (root / "repeated-check-started").touch()
                subprocess.run(helper, input=json.dumps(check), text=True, check=True)
                (root / "repeated-check-ran").touch()
                time.sleep(4)
    if mode == "rebuild" and name == "0001-delivery":
        observed = subprocess.check_output([sys.executable, "program.py"], text=True)
        assert observed.strip() == message
        Path(".git/early-startup").write_text(observed)
    if change.is_dir():
        (change / "tasks.md").write_text("- [x] 1.1 Repair the program, test it and write DELIVERY.md.\n")
    if mode in ("cleanup-repair-monitors", "cleanup-repair-closed-stdin") and stage == "apply" and not state["bootstrap"]:
        # Minimized from the 4 Dec cleanup-repair Apply session. The runner
        # assigns a new session ID here; the two tool call IDs are from the incident.
        session = sys.argv[sys.argv.index("--session-id") + 1]
        def submit(call, status, summary):
            block = {"type": "tool_use", "id": call, "name": "StructuredOutput",
                     "input": {"opsx_status": status, "summary": summary}}
            ack = {"type": "tool_result", "tool_use_id": call, "content": "Structured output provided successfully"}
            for role, content in [("assistant", block), ("user", ack)]:
                print(json.dumps({"type": role, "session_id": session, "parent_tool_use_id": None,
                                  "message": {"content": [content]}}), flush=True)
        monitors = [subprocess.Popen(["sleep", "30"]) for _ in range(2)]
        submit("toolu_013XSKaHsrWFuq4uhiFuhZcT", "INCOMPLETE", "Waiting for versioned-native.")
        # The real gap was four minutes. A premature recovery on INCOMPLETE
        # would end this turn before READY.
        time.sleep(2.5)
        submit("toolu_01NtU7XpeqMEnzbeRCVqs7He", "READY", "versioned-native 56/56 and models passed.")
        if mode == "cleanup-repair-closed-stdin":
            print(json.dumps({"type": "result", "subtype": "success", "session_id": session,
                              "structured_output": result}), flush=True)
            assert sys.stdin.read(1) == ""
        for monitor in monitors:
            monitor.wait()
        raise SystemExit
elif stage == "verify":
    if not state["bootstrap"]:
        assert Path("DELIVERY.md").is_file(), "The required delivery report was not implemented"
        if mode == "rebuild" and Path("benchmark.sh").exists():
            helper = shlex.split(re.search(r"For checks you need to run, prefer (.+?) with one JSON object", prompt)[1])
            check = dict(key="review-question", cwd=".", tools=["sh"], runtime="live",
                         runtime_reason="Inspect this candidate", timeout_seconds=5)
            for command in state["contracts"]["acceptance"]["commands"]:
                assert command in prompt
                assert f"Bash({command})" in sys.argv
                denied = subprocess.run(helper, input=json.dumps(dict(check, command=command)), text=True, capture_output=True)
                assert denied.returncode and "reserved for final acceptance" in denied.stderr, denied
            if name == "9999-project-acceptance":
                assert "ready for final acceptance" in prompt and "verify focused" in Path(".git/executions").read_text()
            else:
                subprocess.run(helper, input=json.dumps(dict(check, command="sh acceptance.sh focused")), text=True, check=True, capture_output=True)
    result["opsx_status"] = "VERIFIED"
    result["review"] = {"findings": [], "areas": [{"id": "complete-owned-scope", "sources": ["contract.md#OWN-01"], "paths": ["program.py", "DELIVERY.md"], "status": "reviewed", "limitations": "Deterministic orchestration fixture"}]}
    if mode in ("cross-scope-finding", "omitted-rejected-blocker") and name == "9999-project-acceptance":
        assert not Path(".git/gate-calls").exists(), "Acceptance cannot run before review closure"
        blocker = {"id": "", "kind": "implementation", "origin": "previously_missed", "evidence_kind": "code_review", "status": "open", "sources": ["contract.md#OWN-01"], "scope": ["DELIVERY.md"], "consequence": "Required delivery evidence is incomplete", "evidence": "Fixture integration defect", "repair": "Complete delivery evidence"}
        observation = dict(blocker, id="F0005", status="observation", consequence="Prior-slice observation")
        if not state["review"]["rounds"]:
            result["opsx_status"] = "RETRY"
            result["review"]["findings"] = [blocker, observation]
        elif mode == "omitted-rejected-blocker":
            assert state["verify_retries"] == 0, "Report correction cannot consume a repair"
            assert "Correct the report" in prompt and "F0005" in prompt
        elif len(state["review"]["rounds"]) == 1:
            assert state["verify_retries"] == 0, "Report correction cannot consume a repair"
            assert "Correct the report" in prompt and "F0005" in prompt
            blocker["id"] = "F0001"
            observation["id"] = ""
            result["opsx_status"] = "RETRY"
            result["review"]["findings"] = [blocker, observation]
        else:
            blocker.update(id="F0001", status="closed", evidence="Independently verified fixture repair")
            observation["id"] = "F0002"
            result["review"]["findings"] = [blocker, observation]
    if mode == "unrelated-finding":
        result["opsx_status"] = "RETRY"
        result["review"]["findings"] = [{"id": "", "kind": "implementation", "origin": "new", "evidence_kind": "code_review", "status": "open", "sources": ["contract.md#OWN-02"], "scope": ["program.py"], "consequence": "An independent implementation defect remains", "evidence": "Fixture finding", "repair": "Fix the implementation without changing the inputs"}]
elif stage == "archive":
    target = Path("openspec/changes/archive") / ("2026-10-27-" + name)
    target.parent.mkdir(parents=True, exist_ok=True)
    change.rename(target)
elif stage in ("proposal-commit", "final-commit"):
    git_commit()
else:
    raise AssertionError((stage, name, prompt))

print(json.dumps({"type": "result", "subtype": "success", "session_id": "proportional-fixture", "structured_output": result, "result": result["summary"]}))
