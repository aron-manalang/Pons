#!/usr/bin/python3
"""Local protocol double for conversation_check.py. No model or network calls."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import traceback

HOME = Path(os.environ["HOME"])


def emit(kind, **fields):
    print(json.dumps({"type": kind, **fields}), flush=True)


def worker(lane):
    # A unique marker per worker detects a duplicated result masking a lost one.
    # A relaunched worker in the same lane must leave a second record.
    with (HOME / (lane + ".started")).open("a") as starts:
        print(os.getpid(), file=starts)
    for _ in range(600):
        if (HOME / "release").exists():
            break
        time.sleep(.05)
    else:
        raise TimeoutError("worker barrier")
    reply = "WORKER_RESULT_" + lane
    print("PRIVATE_STDERR", file=sys.stderr)
    emit("item.completed", item={"type": "agent_message", "text": reply})
    emit("turn.completed", usage={"input_tokens": 1, "output_tokens": 1})
    emit("result", subtype="success", result=reply, is_error=False)


def record_turn(scenario):
    # One append per observation across concurrent providers. Never record
    # prompts, arguments, replies or session identifiers in the counters.
    with (HOME / "calls").open("a") as counts:
        print(scenario, "turn", file=counts)


@contextmanager
def enforced(server, scenario):
    with (HOME / "calls").open("a") as counts, subprocess.Popen(
            [server["command"], *server["args"]], env={**os.environ, **server["env"]},
            text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as mcp:
        def call(method, **params):
            msg = dict(jsonrpc="2.0", method=method, params=params)
            if method != "notifications/initialized":
                msg["id"] = 1
            print(json.dumps(msg), file=mcp.stdin, flush=True)
            if "id" in msg:
                result = json.loads(mcp.stdout.readline())["result"]
                if method == "tools/call":
                    outcome = "rejected" if result.get("isError") else "accepted"
                    print(scenario, outcome, file=counts, flush=True)
                return result

        def thread(**args):
            result = call("tools/call", name="pons_chat_threads", arguments=args)
            assert not result.get("isError"), result
            return json.loads(result["content"][0]["text"])

        call("initialize", protocolVersion="2025-06-18", capabilities={},
             clientInfo={"name": "combined", "version": "1"})
        call("notifications/initialized")
        yield call, thread


def permissions(server, provider, prompt):
    if (HOME / "denial-replay").exists():
        expected, mode = (HOME / "expected-policy").read_text().split("-")
    else:
        # The two pending turns share a checkout but must never share input.
        keys = [f"{backend}-{mode}" for backend in ("claude", "codex") for mode in ("ask", "auto")]
        key, = [key for key in keys if f"PRIVATE_POLICY_{key}" in prompt]
        expected, mode = key.split("-")
    assert expected == provider
    scenario = provider + "_" + mode
    record_turn(scenario)
    with enforced(server, scenario) as (call, thread):
        replay = (HOME / "denial-replay").exists()
        if replay:
            # Only use operations available on both sides of the policy change.
            for _ in range(2):
                status = thread(op="snapshot")
                assert status["checkout"] == "git_marker_present"
                assert status["pending_approvals"] == status["pending_decisions"] == 0
        else:
            for _ in range(2):
                check = thread(op="project_check")
                assert check["revision"] and not check["changes_allowed"]
                assert check["worker_mode"] == mode.title(), check
                assert check["worker_start"] == "owner_approval"
            assert thread(op="snapshot")["pending_decisions"] == 0
            for _ in range(2):
                assert thread(op="propose_decision", question="How long should we keep logs?",
                              options=[dict(label="30 days", description="Limits storage."),
                                       dict(label="90 days", description="Extends investigations.")],
                              recommended="30 days", reason="Covers the review window.") == {"status": "pending"}
            assert thread(op="snapshot")["pending_decisions"] == 1
        for _ in range(2):
            denied = call("tools/call", name="pons_chat_threads",
                          arguments=dict(op="delegate", task="Check tests", scope=["tests.rs"]))
            assert denied["isError"] and "denied" in str(denied), denied
        subject = "checkout" if replay else "revision"
        return f"Checked the {subject}. No worker started."


QUESTIONS = ("Can I close my laptop?", "Why?", "Give me a quick update.")


def deployment_reply(server, row, provider, send=None):
    other = "claude" if provider == "codex" else "codex"
    assert f"[{other}-receipt]" not in row
    deployment, = (q for q in QUESTIONS if q in row)
    assert all(marker not in row for marker in ("CHECK_A", "CHECK_B", "CHECK_C", "WORKER_RESULT_"))
    receipt = json.loads((HOME / "remote-receipt").read_text())
    assert receipt["running"] and receipt["host"] == "remote"
    scenario = provider + "_deployment"
    record_turn(scenario)
    with enforced(server, scenario) as (_, thread):
        status = thread(op="project_check", expected_revision=receipt["revision"])
    assert status["revision"] and not status["changes_allowed"]
    if deployment == QUESTIONS[0]:
        assert status["comparison"] == "matches_head"
        if send:
            send("system", subtype="task_started", task_id="deployment", tool_use_id="status",
                 description="Remote fixture status", is_backgrounded=True, task_type="local_bash")
            for _ in range(32):
                send("system", subtype="task_updated", task_id="deployment", patch={"status": "running"})
            (HOME / "deployment-updates-sent").touch()
            send("system", subtype="task_updated", task_id="deployment", patch={"status": "completed"})
        return f"The fixture reports a remote run. [{provider}-receipt]"
    assert "laptop_dependency" in row and "before advising sleep" in row
    assert status["comparison"] == "mismatch"
    if deployment == QUESTIONS[1]:
        return "The fixture still reports the earlier revision."
    assert "Brief" in row
    return "Remote run unchanged. Local checkout changed."


def codex_reply(server, prompt):
    if "CHECK_POLICY" in prompt:
        return permissions(server, "codex", prompt)
    return deployment_reply(server, prompt, "codex")


def turn(row, session, server):
    def send(kind, **fields):
        emit(kind, session_id=session, parent_tool_use_id=None, **fields)

    if "My answer: 30 days" in row:
        assert "How long should we keep logs?" in row
        record_turn("decision")
        send("system", subtype="init", model="fixture")
        send("user", uuid=json.loads(row)["uuid"], isReplay=True,
             message={"role": "user", "content": "ack"})
        send("assistant", message={"role": "assistant", "content": [{"type": "text", "text": "Noted."}]})
        send("result", subtype="success", is_error=False, result="Noted.",
             usage={"input_tokens": 1, "output_tokens": 1})
        return
    deployment = any(q in row for q in QUESTIONS)
    if deployment or "FIRST_USE" in row or "CHECK_POLICY" in row:
        send("system", subtype="init", model="fixture")
        send("user", uuid=json.loads(row)["uuid"], isReplay=True,
             message={"role": "user", "content": "ack"})
        if deployment:
            phrase = deployment_reply(server, row, "claude", send)
        elif "CHECK_POLICY" in row:
            assert server["args"] == ["mcp", "--enforce", session]
            phrase = permissions(server, "claude", row)
        else:
            record_turn("first_use")
            with (HOME / "first-turns").open("a") as out:
                print(session, file=out)
            phrase = "Ready."
        send("assistant", message={"role": "assistant", "content": [{"type": "text", "text": phrase}]})
        send("result", subtype="success", is_error=False, result=phrase,
             usage={"input_tokens": 1, "output_tokens": 1})
        return
    decision = "CHECK_D" in row
    owner = "CHECK_A" in row
    casual = "CHECK_C" in row
    assert sum([owner, "CHECK_B" in row, casual, decision]) == 1
    if casual:
        assert "laptop_dependency" not in row and "release-repo" not in row
        assert str(HOME / "repo") not in row and "WORKER_RESULT_" not in row
    if decision:
        scenario = "decision"
    elif owner:
        scenario = "coordinator"
    elif casual:
        scenario = "standalone"
    else:
        scenario = "parallel" if (HOME / "go").exists() else "control"
    record_turn(scenario)
    send("system", subtype="init", model="fixture")
    send("user", uuid=json.loads(row)["uuid"], isReplay=True,
         message={"role": "user", "content": "ack"})
    assert server["args"] == ["mcp", "--enforce", session]
    with enforced(server, scenario) as (call, thread):
        if decision:
            tools = call("tools/list")["tools"]
            assert [t["name"] for t in tools] == ["pons_chat_threads"]
            assert "propose_decision" in tools[0]["inputSchema"]["properties"]["op"]["enum"]
            proposal = dict(op="propose_decision", question="How long should we keep logs?",
                            options=[dict(label="30 days", description="Limits storage."),
                                     dict(label="90 days", description="Extends investigations.")],
                            recommended="30 days", reason="Covers the review window.")
            for bad in [dict(proposal, thread_id="other"), dict(proposal, by="human:owner"),
                        dict(proposal, options=[dict(o, allow=True) for o in proposal["options"]]),
                        dict(proposal, recommended="1"), dict(proposal, reason=" "),
                        dict(op="resolve_decision", id=1, reply={"kind": "dismiss"})]:
                assert call("tools/call", name="pons_chat_threads", arguments=bad)["isError"]
            assert thread(op="snapshot")["pending_decisions"] == 0
            for _ in range(2):
                assert thread(**proposal) == {"status": "pending"}
            assert call("tools/call", name="pons_chat_threads",
                        arguments=dict(proposal, question="Another choice?"))["isError"]
            assert thread(op="snapshot")["pending_decisions"] == 1
            phrase = "I left the retention choice on the card."
        elif owner:
            for name in ("one", "two"):
                result = thread(op="delegate", task="Check " + name, scope=[name + ".rs"])
                assert result["status"] == "started"
            send("system", subtype="task_started", task_id="burst", tool_use_id="probe",
                 description="CHECK_A_PROGRESS", is_backgrounded=True, task_type="local_bash")
            for _ in range(3000):
                if (HOME / "go").exists():
                    break
                time.sleep(.005)
            else:
                raise TimeoutError("missing start signal")
            remaining = 0
            for i in range(256):
                # Require a subsequent project update, even if the deployment
                # finished during the sleep after the final update.
                if not remaining and (HOME / "deployment-updates-sent").exists():
                    remaining = 256 - i
                send("system", subtype="task_updated", task_id="burst", patch={"status": "running"})
                if i == 0:
                    (HOME / "started-burst").touch()
                time.sleep(.004)
            send("system", subtype="task_updated", task_id="burst", patch={"status": "completed"})
            (HOME / "ended-burst").touch()
            if remaining:
                (HOME / "overlap").write_text(str(remaining))
            phrase = "Both workers started."
        else:
            # The runner must not inherit the owner's cross-thread view.
            denied = call("tools/call", name="pons_chat_threads", arguments={"op": "list"})
            assert denied["isError"]
            before = time.monotonic_ns()
            snap = thread(op="snapshot")
            snapshot_us = (time.monotonic_ns() - before) // 1000
            assert snap["checkout"] == ("not_connected" if casual else "git_marker_present")
            assert snap["worker_status"] == "unknown" and "CHECK_A" not in str(snap)
            size = len(json.dumps(snap).encode())
            assert size <= 1024
            if casual:
                assert str(HOME / "repo") not in str(snap)
                phrase = "Try mint tea."
            else:
                (HOME / "snapshot-size").write_text(str(size))
                (HOME / "snapshot-us").write_text(str(snapshot_us))
                phrase = ("The checkout is still present." if "Is it still there?" in row
                          else "The checkout is present.")
        send("stream_event", event=dict(type="content_block_start", index=0,
                                        content_block=dict(type="text", text="")))
        send("stream_event", event=dict(type="content_block_delta", index=0,
                                        delta=dict(type="text_delta", text=phrase)))
        time.sleep(.65)
        send("assistant", message={"role": "assistant", "content": [{"type": "text", "text": phrase}]})
        send("result", subtype="success", is_error=False, result=phrase,
             usage={"input_tokens": 1, "output_tokens": 1})


if __name__ == "__main__":
    assert (HOME / "conversation-fixture").is_file()
    try:
        if "--version" in sys.argv:
            print("2.1.0")
        elif sys.argv[1:2] == ["login"]:
            print("Logged in using ChatGPT")
        elif os.environ.get("PONS_LANE"):
            worker(os.environ["PONS_LANE"])
        elif "app-server" in sys.argv:
            import runpy
            runpy.run_path(str(HOME / "bin/fake.py"), init_globals={"codex_reply": codex_reply})
        else:
            session_id = sys.argv[sys.argv.index("--resume" if "--resume" in sys.argv else "--session-id") + 1]
            config = json.loads(sys.argv[sys.argv.index("--mcp-config") + 1])
            for line in sys.stdin:
                turn(line, session_id, config["mcpServers"]["pons"])
    except Exception:
        (HOME / "errors").write_text(traceback.format_exc())
        raise
