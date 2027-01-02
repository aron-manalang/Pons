#!/usr/bin/env python3
"""macOS combined check for #300. Supply the directory containing pons and ponsd."""
import argparse
from collections import Counter
import hashlib
import http.client
import json
import os
from pathlib import Path
import secrets
import select
import socket
import subprocess
import sys
import tempfile
import time


def request(connection, token, operation):
    body = dict(id=1, repo="", method="chat_threads", params=dict(operation=operation))
    connection.request("POST", "/v1/rpc", json.dumps(body),
                       {"Authorization": "Bearer " + token, "Content-Type": "application/json"})
    response = connection.getresponse()
    assert response.status == 200, response.status
    return json.loads(response.read())


def paired(port, token, operation):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=8)
    try:
        return request(connection, token, operation)
    finally:
        connection.close()


def observe_preview(client, operation, phrase):
    """Run on the client so its clock spans only the owner RPCs and polling."""
    start = time.monotonic()
    sent = client(operation)
    ack = time.monotonic()
    assert "result" in sent, sent
    polls = 0
    while time.monotonic() - ack < 15:
        polls += 1
        view = client(dict(op="open", thread_id=operation["thread_id"]))["result"]["log"]
        if view["status"].get("prose_preview", {}).get("text") == phrase:
            return dict(ack_ms=round((ack - start) * 1000, 1),
                        preview_ms=round((time.monotonic() - start) * 1000, 1), polls=polls)
        time.sleep(.015)
    raise TimeoutError("missing streamed preview")


def observations(home):
    """Count only provider work, excluding owner polling and MCP setup."""
    rows = {}
    for line in (home / "calls").read_text().splitlines():
        scenario, event = line.split()
        rows.setdefault(scenario, Counter())[event] += 1
    return rows


def call_counts(home):
    """Check both useful work and deliberately rejected isolation probes."""
    rows = observations(home)
    expected = {
        "coordinator": (1, 2, 0),
        "control": (3, 3, 3),  # includes the warmup
        "parallel": (2, 2, 2),
        "standalone": (1, 1, 1),
        "first_use": (4, 0, 0),
        "decision": (3, 8, 14),
    }
    for provider in ("claude", "codex"):
        expected[provider + "_deployment"] = (3, 3, 0)
        for mode in ("ask", "auto"):
            expected[provider + "_" + mode] = (1, 6, 2)
    assert rows.keys() == expected.keys(), rows
    for key, (turns, accepted, rejected) in expected.items():
        actual = rows[key]
        assert (actual["turn"], actual["accepted"], actual["rejected"]) == (
            turns, accepted, rejected), (key, actual)
    return {key: dict(provider_turns=row["turn"], tool_calls=row["accepted"] + row["rejected"],
                      rejected=row["rejected"]) for key, row in sorted(rows.items())}


def exercise(home, mcp, client, replay, observe, restart, advance):
    def until(predicate):
        end = time.monotonic() + 15
        while time.monotonic() < end:
            if (home / "errors").exists():
                raise RuntimeError((home / "errors").read_text())
            value = predicate()
            if value:
                return value
            time.sleep(.015)
        raise TimeoutError(predicate)

    def call(method, **params):
        msg = dict(jsonrpc="2.0", id=1, method=method, params=params)
        print(json.dumps(msg), file=mcp.stdin, flush=True)
        assert select.select([mcp.stdout], [], [], 20)[0], method
        return json.loads(mcp.stdout.readline())["result"]

    def thread(op, **kwargs):
        result = call("tools/call", name="pons_chat_threads", arguments=dict(op=op, **kwargs))
        assert not result.get("isError"), result
        return json.loads(result["content"][0]["text"])

    call("initialize", protocolVersion="2025-06-18", capabilities={},
         clientInfo={"name": "owner", "version": "1"})
    print('{"jsonrpc":"2.0","method":"notifications/initialized"}', file=mcp.stdin, flush=True)
    root = str(home / "repo")
    def workers(t):
        return thread("snapshot", thread_id=t)["workers"]

    def log(t):
        return client(dict(op="open", thread_id=t))["result"]["log"]

    if replay:
        matrix = permission_matrix(home, root, thread, client, log, workers, until, replay)
        print(json.dumps(dict(permissions=matrix)), flush=True)
        return

    a, b = [thread("create", repo=root, request_id=k)["thread_id"] for k in ("a", "b")]
    c = thread("create", request_id="c")["thread_id"]
    direct = thread("create", repo=root, request_id="direct-control")["thread_id"]
    warmup = thread("create", repo=root, request_id="warmup")["thread_id"]
    deployments = {
        provider: thread("create", repo=str(home / "release-repo"), request_id=f"deploy-{provider}")["thread_id"]
        for provider in ("claude", "codex")
    }
    chats = (a, b, c, direct, warmup, *deployments.values())
    assert len(set(chats)) == len(chats)
    # The paired owner can inspect worker limits before a proposal. Reading
    # these details must not create an approval or start a turn.
    def details(t):
        return client(dict(op="checkpoint", thread_id=t))["result"]

    assert details(a)["worker_mode"] == "Auto"
    assert "worker_mode" not in details(c)
    dispatch = {}
    for file in (home / "data/chat").rglob("chat.json"):
        state = json.loads(file.read_text())
        for t in chats:
            if not state["repo"].endswith(t):
                continue
            dispatch[t] = file.with_name("dispatch-timing.json")
            backend = "codex" if t == deployments["codex"] else "claude"
            state.update(subscription=backend, backend=backend, approval_mode="ask")
            file.write_text(json.dumps(state))

    assert details(a)["worker_mode"] == "Ask"
    assert thread("checkpoint", thread_id=b)["worker_mode"] == "Ask"
    assert not thread("waiting", thread_id=a)["approvals"]
    assert not list(home.glob("*.started"))

    # A synthetic remote receipt is independent of the local checkout.
    # Save a reviewed baseline without granting the runner write access.
    holds = {t: client(dict(op="hold", thread_id=t))["result"] for t in deployments.values()}
    baseline, = {h["saved_revision"] for h in holds.values()}
    assert baseline
    for deploy, held in holds.items():
        other, = (t for t in holds if t != deploy)
        assert client(dict(op="release_reviewed", thread_id=other, cursor=held["release_cursor"])).get("error")
        assert details(other)["current"]["held"]
    for deploy, held in holds.items():
        released = client(dict(op="release_reviewed", thread_id=deploy, cursor=held["release_cursor"]))
        assert not released["result"]["current"]["held"]
    (home / "remote-receipt").write_text(json.dumps(dict(revision=baseline, host="remote", running=True)))

    def send_deploy(provider, index, question):
        deploy = deployments[provider]
        result = client(dict(op="send", thread_id=deploy, request_id=f"deploy-{provider}-{index}", message=question))
        assert "result" in result, result

    def finish_deploy(provider, index):
        deploy = deployments[provider]
        until(lambda: sum(e["kind"] == "turn_end" for e in log(deploy)["entries"]) == index)
        assert not workers(deploy) and not thread("waiting", thread_id=deploy)["approvals"]

    # Run the same cold question and warm follow-up with and without
    # competing workers. Each request must produce a fresh dispatch sample.
    def probe(t, phase, follow_up=False):
        sample = dispatch[t]
        sample.unlink(missing_ok=True)
        tool = home / "snapshot-us"
        tool.unlink(missing_ok=True)
        question = "CHECK_B Is it still there?" if follow_up else "CHECK_B Is my checkout present?"
        phrase = "The checkout is still present." if follow_up else "The checkout is present."
        start = time.monotonic()
        observed = observe(dict(op="send", thread_id=t, request_id=phase, message=question), phrase)
        elapsed = round((time.monotonic() - start) * 1000, 1)
        timing = json.loads(sample.read_text())
        assert timing["clock"] == "host" and timing["stage"] == "live_stdin"
        assert timing["event_queue_ms"] is None and timing["owner_queue_ms"] >= 0
        return dict(**observed, controller_preview_ms=elapsed,
                    host_owner_queue_ms=timing["owner_queue_ms"],
                    host_write_us=timing["write_us"], host_snapshot_us=int(tool.read_text())), start

    def finish(t, probe_result):
        row, start = probe_result
        until(lambda: not log(t)["status"]["running"])
        row["complete_ms"] = round((time.monotonic() - start) * 1000, 1)
        return row

    # Warm shared startup caches without warming either measured session.
    finish(warmup, probe(warmup, "warmup-status"))
    samples = {}
    samples["direct"] = finish(direct, probe(direct, "direct-status"))
    samples["direct_follow_up"] = finish(direct, probe(direct, "direct-follow", True))
    assert not workers(direct)
    thread("send", thread_id=a, request_id="a1", message="CHECK_A Run two independent checks.")
    for index, name in enumerate(("one", "two")):
        card = until(lambda: thread("waiting", thread_id=a)["approvals"])[0]
        assert name + ".rs" in card["summary"]
        answer = dict(op="answer", id=card["id"], receipt=card["receipt"], allow=True)
        # A genuine receipt must not work in a different conversation.
        wrong = client(dict(answer, thread_id=b))
        assert wrong.get("error"), wrong
        assert len(list(home.glob("*.started"))) == index
        assert client(dict(answer, thread_id=a)).get("result")
        until(lambda: len(list(home.glob("*.started"))) == index + 1)
    started = list(home.glob("*.started"))
    assert len(started) == 2 and all(w["running"] for w in workers(a))
    assert not workers(b)
    until(lambda: "CHECK_A_PROGRESS" in str(log(a)["status"]))
    (home / "go").touch()
    until(lambda: (home / "started-burst").exists())
    parallel = probe(b, "parallel-status")
    assert not (home / "ended-burst").exists(), "preview missed the event burst"
    # An unlinked chat must also dispatch while the project is busy.
    assert not log(c)["entries"] and not workers(c)
    # Submit the cold MCP check before polling the casual preview. Waiting
    # for each reply in turn consumes the fixed burst on slower links.
    send_deploy("claude", 1, "Can I close my laptop?")
    casual_start = time.monotonic()
    question = "CHECK_C Suggest a caffeine-free drink."
    drink = observe(dict(op="send", thread_id=c, request_id="c1", message=question), "Try mint tea.")
    casual_elapsed = round((time.monotonic() - casual_start) * 1000, 1)
    assert not (home / "ended-burst").exists(), "unlinked chat waited for project activity"
    samples["parallel"] = finish(b, parallel)
    finish_deploy("claude", 1)
    send_deploy("codex", 1, "Can I close my laptop?")
    finish_deploy("codex", 1)
    samples["parallel_follow_up"] = finish(b, probe(b, "parallel-follow", True))
    until(lambda: not log(c)["status"]["running"])
    running = workers(a)
    assert len(running) == 2 and all(w["running"] for w in running)
    head = advance()
    assert head != baseline
    if restart:
        identities = {(w["lane"], w["worker_id"]) for w in running}
        assert len(identities) == 2 and {lane for lane, _ in identities} == {m.stem for m in started}
        assert client(dict(op="archive", thread_id=a))["result"]["archived"]
        restart()
        recovered = thread("snapshot", thread_id=a)
        assert recovered["archived"] and not recovered["approval_ids"]
        assert {(w["lane"], w["worker_id"]) for w in recovered["workers"] if w["running"]} == identities
        assert not workers(b) and not workers(c)
        assert not thread("snapshot", thread_id=b)["archived"]
    for provider, deploy in deployments.items():
        stale = client(dict(op="release_reviewed", thread_id=deploy, cursor=holds[deploy]["release_cursor"]))
        assert stale.get("error"), "replayed a stale release"
        for index, prompt in enumerate(("Why?", "Give me a quick update."), 2):
            send_deploy(provider, index, prompt)
            finish_deploy(provider, index)
            evidence = details(deploy)
            assert evidence["saved_revision"] == baseline and evidence["current"]["source_revision"] == head
            assert {"evidence_changed", "unknown_deployment_base"} <= set(evidence["blockers"])
            assert evidence["deployment_base"] is None and not evidence["can_resume"]
        deployment = log(deploy)
        assert [e["text"] for e in deployment["entries"] if e["kind"] == "assistant"] == [
            f"The fixture reports a remote run. [{provider}-receipt]", "The fixture still reports the earlier revision.",
            "Remote run unchanged. Local checkout changed."]
        assert all(marker not in str(deployment) for marker in ("CHECK_A", "CHECK_B", "CHECK_C", "WORKER_RESULT_"))
    # Include rehydrated history sent to the app-server after restart.
    record = (home / "record").read_text()
    assert "[claude-receipt]" not in record
    if restart:
        restored = [json.loads(line) for line in record.splitlines() if "thread/inject_items" in line]
        assert any("[codex-receipt]" in str(req["params"]["items"]) for req in restored)
    assert len([w for w in workers(a) if w["running"]]) == 2
    released = time.monotonic()
    (home / "release").touch()
    until(lambda: str(log(a)["entries"]).count("WORKER_RESULT_") >= 2)
    release_to_results_ms = round((time.monotonic() - released) * 1000, 1)
    until(lambda: not log(a)["status"]["running"])
    if restart:
        assert thread("snapshot", thread_id=a)["archived"]
        assert not client(dict(op="restore", thread_id=a))["result"]["archived"]
        assert not thread("waiting", thread_id=a)["approvals"]
    assert set(home.glob("*.started")) == set(started)
    assert all(len(marker.read_text().splitlines()) == 1 for marker in started)
    replies = ["The checkout is present.", "The checkout is still present."]
    for t, expected in [(warmup, replies[:1]), (direct, replies), (b, replies), (a, ["Both workers started."])]:
        view = log(t)
        assert [e["text"] for e in view["entries"] if e["kind"] == "assistant"] == expected
        assert "PRIVATE_STDERR" not in str(view)
        assert "CHECK_A_PROGRESS" not in str(view["status"])
        if t == a:
            assert "CHECK_B" not in str(view)
            returns = [e for e in view["entries"] if e["kind"] == "notice" and "WORKER_RESULT_" in e["text"]]
            group, = {e["worker_group"] for e in returns}
            assert len(group) == 64 and all(c in "0123456789abcdef" for c in group)
            for marker in started:
                assert str(view["entries"]).count("WORKER_RESULT_" + marker.stem) == 1
        else:
            assert "CHECK_A" not in str(view) and "WORKER_RESULT_" not in str(view)
    casual = log(c)
    assert not workers(c) and not thread("waiting", thread_id=c)["approvals"]
    assert "remote run" not in str(casual) and "release-repo" not in str(casual)
    assert root not in str(casual) and "WORKER_RESULT_" not in str(casual)
    assert not any(e["kind"] == "event" for e in casual["entries"])
    assert sum(e["kind"] == "turn_start" for e in casual["entries"]) == 1
    assert [e["text"] for e in casual["entries"] if e["kind"] in ("user", "assistant")] == [
        question, "Try mint tea."]
    assert all("CHECK_C" not in str(log(t)) for t in (a, b, direct, warmup))
    assert (home / "ended-burst").exists()
    overlap = home / "overlap"
    assert overlap.exists(), "deployment missed the project burst"
    remaining = int(overlap.read_text())
    assert 0 < remaining < 256
    observed = observations(home)
    turns = sum(observed[key]["turn"] for key in ("coordinator", "control", "parallel", "standalone"))
    assert turns == 7, observed
    sessions = first_use(home, client, thread, until)
    # Exercise the enforced model route, then the paired owner route. A
    # clarification and a dismissal must never start another provider turn.
    d = client(dict(op="create", request_id="retention",
                    message="CHECK_D Investigate failing tests and ask about log retention."))["result"]["thread_id"]
    until(lambda: any(e["kind"] == "turn_end" for e in log(d)["entries"]))
    view = log(d)
    card, = view["status"]["decisions"]
    assert card["recommended"] == "30 days" and card["question"] == "How long should we keep logs?"
    assert not view["status"].get("approvals") and not workers(d)
    assert [e["text"] for e in view["entries"] if e["kind"] == "assistant"] == [
        "I left the retention choice on the card."]
    assert not log(c)["status"].get("decisions")
    resolve = dict(op="resolve_decision", thread_id=d, id=card["id"],
                   receipt=card["thread_decision"]["receipt"], reply=dict(kind="dismiss"))
    assert client(dict(resolve, thread_id=c)).get("error")
    clarify = dict(resolve, reply=dict(kind="clarify", question="What happens if I pick the second option?",
                                       request_id="second"))
    for _ in range(2):
        assert client(clarify)["result"]["decision"]["state"] == "open"
    assert log(d)["status"]["decisions"] == [card]
    linked = client(dict(op="create", request_id="linked-retention", repo=root,
                         message="CHECK_D Review retention in this project."))["result"]["thread_id"]
    until(lambda: any(e["kind"] == "turn_end" for e in log(linked)["entries"]))
    second, = log(linked)["status"]["decisions"]
    assert second["id"] == card["id"]
    assert second["thread_decision"]["receipt"] != resolve["receipt"]
    if restart:
        restart()
        assert log(d)["status"]["decisions"] == [card]
        assert log(linked)["status"]["decisions"] == [second]
    # A reconnect and a replay must retain the same discussion without
    # importing the choice into another thread with the same decision ID.
    undo = dict(resolve, reply=dict(kind="clarify", question="Can I undo that?", request_id="undo"))
    assert client(dict(undo, thread_id=linked)).get("error")
    for op in (clarify, undo, undo):
        assert client(op)["result"]["decision"]["state"] == "open"

    def notices(t, prefix):
        return [e["text"] for e in log(t)["entries"]
                if e["kind"] == "notice" and e["text"].startswith(f"Decision {card['id']} · {prefix}:")]

    assert len(notices(d, "You asked")) == 2
    initial, followup = notices(d, "Explanation")
    for explanation in (initial, followup):
        assert "Option 2" in explanation and "90 days" in explanation
        assert "Extends investigations." in explanation and "still open" in explanation
    assert "undo" in followup
    assert not notices(linked, "You asked") and not notices(linked, "Explanation")
    assert log(d)["status"]["decisions"] == [card]
    # Exercise both directions while both cards are still open.
    assert client(dict(resolve, thread_id=linked)).get("error")
    assert client(dict(resolve, receipt=second["thread_decision"]["receipt"])).get("error")
    assert log(d)["status"]["decisions"] == [card]
    assert log(linked)["status"]["decisions"] == [second]
    assert client(resolve)["result"]["decision"]["state"] == "dismissed"
    assert client(resolve).get("error")
    assert not log(d)["status"].get("decisions")
    assert observations(home)["decision"]["turn"] == 2
    assert client(dict(resolve, thread_id=linked)).get("error")
    answer = dict(resolve, thread_id=linked, receipt=second["thread_decision"]["receipt"],
                  reply=dict(kind="option", label="30 days"))
    assert client(answer)["result"]["decision"]["state"] == "answered"
    assert client(answer).get("error")
    until(lambda: sum(e["kind"] == "turn_end" for e in log(linked)["entries"]) == 2)
    answered = log(linked)
    assert not answered["status"].get("decisions") and not workers(linked)
    assert sum(e["kind"] == "user" for e in answered["entries"]) == 2
    assert [e["text"] for e in answered["entries"] if e["kind"] == "assistant"][-1] == "Noted."
    assert "My answer" not in str(log(d))
    decision_turns = observations(home)["decision"]["turn"]
    assert decision_turns == 3
    matrix = permission_matrix(home, root, thread, client, log, workers, until)
    calls = call_counts(home)
    deployment_turns = sum(calls[p + "_deployment"]["provider_turns"] for p in deployments)
    timings = samples["parallel"]
    print(json.dumps(dict(permissions=matrix, ack_ms=timings["ack_ms"], preview_ms=timings["preview_ms"],
                          complete_ms=timings["complete_ms"], status_samples=samples,
                          release_to_results_ms=release_to_results_ms,
                          snapshot_bytes=int((home / "snapshot-size").read_text()),
                          casual_preview_ms=drink["preview_ms"], casual_controller_ms=casual_elapsed,
                          restarts=2 if restart else 0, turns=turns, calls=calls,
                          deployment_turns=deployment_turns, stale_checks=4,
                          decision_turns=decision_turns, deployment_updates=32, burst_updates_remaining=remaining,
                          first_use_turns=sessions, workers=2, progress_updates=256)), flush=True)


def permission_matrix(home, root, thread, client, log, workers, until, replay=None):
    """Run identical scripted operations, including retries after denial."""
    # Only the expected result varies between historical and current runs.
    if replay:
        (home / "denial-replay").touch()
    requests = 2 if replay == "before" else 1
    brief = ("Inspect checkout status and delegate a tests.rs review." if replay else
             "Inspect test failures and review log retention.")
    matrix = {}

    def start(provider, mode):
        key = provider + "-" + mode
        t = thread("create", repo=root, request_id=key)["thread_id"]
        file, = (f for f in (home / "data/chat").glob("*/chat.json")
                 if json.loads(f.read_text())["repo"].endswith(t))
        state = json.loads(file.read_text())
        state.update(subscription=provider, backend=provider, approval_mode=mode)
        file.write_text(json.dumps(state))
        message = "CHECK_POLICY " + brief
        if replay:
            (home / "expected-policy").write_text(key)
        else:
            message += " PRIVATE_POLICY_" + key
        thread("send", thread_id=t, request_id=key + "-send", message=message)
        card, = until(lambda: thread("waiting", thread_id=t)["approvals"])
        assert "tests.rs" in card["summary"]
        return key, t, card

    def deny(key, t, card):
        for attempt in range(requests):
            if attempt:
                card, = until(lambda: thread("waiting", thread_id=t)["approvals"])
                assert "tests.rs" in card["summary"]
            answer = dict(op="answer", thread_id=t, id=card["id"],
                          receipt=card["receipt"], allow=False)
            assert client(answer)["result"]
        if not replay:
            assert client(dict(answer, allow=True)).get("error")
        until(lambda: any(e["kind"] == "turn_end" for e in log(t)["entries"]))
        view = log(t)
        assert not workers(t) and not view["status"].get("approvals")
        entries = view["entries"]
        messages = [e["text"] for e in entries if e["kind"] == "assistant"]
        counts = dict(approvals=sum(e["kind"] == "approval_request" for e in entries),
                      decisions=len(view["status"].get("decisions", [])),
                      questions=sum(m.count("?") for m in messages),
                      handoffs=sum("terminal" in m.lower() for m in messages),
                      duplicates=len(messages) - len(set(messages)))
        expected = dict(approvals=requests, decisions=0 if replay else 1, questions=0, handoffs=0, duplicates=0)
        assert counts == expected, (key, counts, [e["kind"] for e in entries])
        assert sum(e["kind"] == "turn_end" for e in entries) == 1
        subject = "checkout" if replay else "revision"
        assert messages == [f"Checked the {subject}. No worker started."], messages
        matrix[key] = counts
        if not replay:
            assert entries and str(entries).count("PRIVATE_POLICY_") == 1
            assert "PRIVATE_POLICY_" + key in str(entries)

    def still_waiting(target, shown):
        assert thread("waiting", thread_id=target)["approvals"] == [shown]
        assert not workers(target)

    for provider in ("claude", "codex"):
        if replay:
            # Preserve the original order and inputs for historical comparisons.
            for mode in ("ask", "auto"):
                deny(*start(provider, mode))
            continue
        ask = start(provider, "ask")
        auto = start(provider, "auto")
        # A real receipt with the right local ID but the wrong owner must fail.
        assert ask[2]["id"] == auto[2]["id"]
        assert ask[2]["receipt"] != auto[2]["receipt"]
        for (_, target, shown), (_, _, foreign) in ((ask, auto), (auto, ask)):
            assert client(dict(op="answer", thread_id=target, id=shown["id"],
                               receipt=foreign["receipt"], allow=True)).get("error")
        for _, target, shown in (ask, auto):
            still_waiting(target, shown)
        deny(*auto)
        still_waiting(ask[1], ask[2])
        deny(*ask)
    return matrix


def first_use(home, client, thread, until):
    """Replay the UI contract after timing the independent worker scenario."""
    def delivered(row, brief, repo):
        assert row.get("repo") == repo, row
        tid = row["thread_id"]
        def complete():
            entries = thread("open", thread_id=tid)["log"]["entries"]
            return entries if any(e["kind"] == "turn_end" for e in entries) else None
        entries = until(complete)
        assert [e["text"] for e in entries if e["kind"] == "user"] == [brief]
        assert [e["text"] for e in entries if e["kind"] == "assistant"] == ["Ready."]
        return tid

    source = "FIRST_USE Plan a garden"
    standalone = client(dict(op="create", request_id="garden", message=source))["result"]
    original = delivered(standalone, source, None)
    north = str(home / "north/Atlas")
    linked = client(dict(op="connect", thread_id=original, repo=north))["result"]
    assert linked["title"] == standalone["title"] and linked["thread_id"] == original

    unique = "Work on Maps. FIRST_USE Verify routing"
    maps = client(dict(op="create", request_id="maps", message=unique))["result"]
    mapped = delivered(maps, unique, str(home / "maps/Maps"))
    before = {r["thread_id"] for r in thread("list")}
    action = dict(op="create", request_id="atlas", message="Work on Atlas. FIRST_USE Test isolation")
    assert client(action)["error"].startswith("Multiple repositories match.")
    assert {r["thread_id"] for r in thread("list")} == before
    action["repo"] = str(home / "south/Atlas")
    marker = Path(action["repo"]) / ".git"
    marker.rename(marker.with_name("offline"))
    try:
        assert "unavailable" in client(action).get("error", ""), "accepted offline handoff"
        assert {r["thread_id"] for r in thread("list")} == before
    finally:
        marker.with_name("offline").rename(marker)
    child = client(action)["result"]
    assert client(action)["result"]["thread_id"] == child["thread_id"]
    chosen = delivered(child, action["message"], action["repo"])
    # Direct submission from a blank chat must bind and enqueue together.
    # Hide the fixture marker between the prompt and selection to simulate
    # an offline checkout while another match remains available.
    blank = client(dict(op="create", request_id="blank"))["result"]
    direct = blank["thread_id"]
    send = dict(op="send", thread_id=direct, request_id="direct",
                message="Work on Atlas. FIRST_USE Direct send")
    assert client(send)["error"].startswith("Multiple repositories match.")
    marker = home / "north/Atlas/.git"
    marker.rename(marker.with_name("offline"))
    try:
        probe = thread("checkout_probe", message=send["message"])
        assert probe["unavailable"] == 1 and probe["paths"] == [action["repo"]]
        assert client(dict(op="checkout_probe", selector=probe["selector"]))["result"] == probe
        assert client(dict(send, repo=north))["error"]
        waiting = thread("open", thread_id=direct)
        assert waiting["thread"].get("repo") is None
        assert waiting["thread"]["title"] == blank["title"]
        assert not waiting["log"]["entries"]
    finally:
        marker.with_name("offline").rename(marker)
    # Two authorized copies share an origin. Replacing the selected
    # origin between the picker and submit must not redirect the message.
    origin = '[remote "origin"]\nurl = https://github.com/team/Atlas.git\n'
    for path in (north, action["repo"]):
        (Path(path) / ".git/config").write_text(origin)
    send["message"] = "Work on team/Atlas. FIRST_USE Direct send"
    report = thread("checkout_probe", message=send["message"])
    query = dict(op="checkout_probe", selector=report["selector"])
    assert report["paths"] == sorted([north, action["repo"]]) and report["unavailable"] == 0
    assert "FIRST_USE" not in str(query) and "Atlas" not in str(query)
    assert client(query)["result"] == report
    lookup = dict(op="origin_choices", message=send["message"])
    assert client(send)["error"].startswith("Multiple repositories match.")
    assert thread(**lookup) == client(lookup)["result"] == sorted([north, action["repo"]])
    selected = dict(send, repo=north)
    config = marker / "config"
    config.write_text(origin.replace("/team/", "/another/"))
    assert thread(**lookup) == client(lookup)["result"] == [action["repo"]]
    assert client(query)["result"] == dict(report, paths=[action["repo"]])
    assert client(selected)["error"]
    assert not thread("open", thread_id=direct)["log"]["entries"]
    config.write_text(origin)
    receipt = client(selected)["result"]
    assert receipt["message_id"] > 0
    assert client(selected)["result"] == client(send)["result"] == receipt
    assert client(dict(send, repo=action["repo"]))["error"]
    assert client(dict(send, request_id="conflict", message=unique))["error"]
    assert len({original, mapped, chosen, direct}) == 4
    rows = {r["thread_id"]: r for r in thread("list")}
    assert set(rows) == before | {chosen, direct} and not before.intersection({chosen, direct})
    delivered(rows[direct], send["message"], north)
    delivered(rows[chosen], action["message"], action["repo"])
    delivered(rows[original], source, north)
    # A paired reply need not repeat the repository name. Even a fresh
    # name match must not override the conversation's pinned GitHub origin.
    follow = dict(op="send", thread_id=direct, request_id="checked-reply",
                  repo=north, selector=probe["selector"], message="Continue the review")
    config.write_text(origin.replace("/team/", "/another/"))
    try:
        assert client(follow)["error"]
        assert client(dict(follow, selector=report["selector"]))["error"]
    finally:
        config.write_text(origin)
    assert client(dict(follow, repo=action["repo"]))["error"]
    assert client(dict(follow, selector="invalid"))["error"]
    assert client(dict(follow, message="Work on Unrelated"))["error"]
    delivered(rows[direct], send["message"], north)
    sessions = (home / "first-turns").read_text().splitlines()
    assert len(sessions) == len(set(sessions)) == 4
    return len(sessions)


def run(home, binaries, transport=paired, *, replay=None, observer=None, restart=False, reconnect=None):
    root = home / "repo"
    root.mkdir()
    tools = home / "bin"
    tools.mkdir()
    (home / "conversation-fixture").touch()
    for name in ("claude", "codex"):
        path = tools / name
        path.write_bytes(Path(__file__).with_name("conversation_provider.py").read_bytes())
        path.chmod(0o700)
    (home / ".codex").mkdir()
    fake = Path(__file__).resolve().parents[1] / "crates/pons-api/src/chat/backend/codex/fake.py"
    (tools / "fake.py").write_bytes(fake.read_bytes())
    env = dict(CODEX_HOME=str(home / ".codex"), PONS_CODEX_RECORD=str(home / "record"),
               PONS_CODEX_CASE="permissions", PONS_TEST_FORBID_REAL_AGENTS="1",
               PONS_TEST_AGENT_ROOTS=str(tools), PONS_CODEX_EXPECT_SOCKET=str(home / "socket"),
               HOME=str(home), PATH=str(tools) + ":/usr/bin:/bin",
               PONS_HOME=str(home / "data"), PONS_SOCKET=str(home / "socket"),
               PONS_DAEMON="off", PONS_SECRET_BACKEND="file:" + str(home / "fake"),
               GIT_CONFIG_NOSYSTEM="1", PONS_APPROVAL_TIMEOUT_SECS="30",
               PONS_CHAT_IDLE_SECS="2", PONS_CHAT_LIVE="1", PONS_CHAT_TIMING="1",
               PONS_CODEX=str(tools / "codex"), PONS_CLAUDE=str(tools / "claude"))
    pons = binaries / "pons"

    def command(*args):
        return subprocess.check_output(args, env=env, cwd=root, timeout=20).strip()

    command("git", "init", "-q", "-b", "main")
    (root / "pons.toml").write_text('[protect]\npaths = ["safe/**"]\n')
    command("git", "add", "pons.toml")
    command("git", "-c", "user.name=Fixture", "-c", "user.email=test@example.com",
            "commit", "-q", "-m", "fixture")
    command(pons, "init", "--lanes-dir", "../lanes")
    before = command("git", "rev-parse", "main")
    release = home / "release-repo"
    def advance():
        command("git", "-C", release, "-c", "user.name=Fixture", "-c", "user.email=test@example.com",
                "commit", "--allow-empty", "-q", "-m", "synthetic revision")
        return command("git", "-C", release, "rev-parse", "HEAD").decode()
    if not replay:
        command("git", "init", "-q", "-b", "main", release)
        advance()
        subprocess.run([pons, "init", "--lanes-dir", "../release-lanes"], cwd=release,
                       env=env, stdout=subprocess.PIPE, check=True, timeout=20)
    with (home / "data/repos.toml").open("a") as registry:
        for index, suffix in enumerate(("north/Atlas", "south/Atlas", "maps/Maps"), 1):
            path = home / suffix
            (path / ".git").mkdir(parents=True)
            registry.write(f'\n[[repo]]\nname="{path.name}"\npath={json.dumps(str(path))}\nadded_at={index}\n')
    token = "pons_" + secrets.token_hex(32)
    file = home / "data/remote-tokens.toml"
    file.touch(mode=0o600)
    file.write_text('[[token]]\nid="fixture"\nname="fixture"\nscope="admin"\npurpose="phone"\n'
                    'created_at=1\nhash="' + hashlib.sha256(token.encode()).hexdigest() + '"\n')
    (home / "data/remote.toml").write_text("tailscale = false\n")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env["PONS_DAEMON"] = "require"
    def launch():
        return subprocess.Popen([binaries / "ponsd", "--http", f"127.0.0.1:{port}"],
                                env=env, cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def cycle():
        nonlocal daemon
        daemon.terminate()
        daemon.wait(timeout=12)
        daemon = launch()
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            assert daemon.poll() is None, "fixture daemon exited during restart"
            try:
                if "result" in paired(port, token, dict(op="list")):
                    break
            except OSError:
                pass
            time.sleep(.05)
        else:
            raise TimeoutError("fixture daemon did not restart")
        if reconnect:
            reconnect()
        assert "result" in transport(port, token, dict(op="list"))

    daemon = launch()
    try:
        for _ in range(100):
            if (home / "socket").exists():
                break
            time.sleep(.05)
        with subprocess.Popen([pons, "mcp"], env=env, cwd=root, text=True,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as mcp:
            try:
                def client(op):
                    return transport(port, token, op)

                def observe(op, phrase):
                    if observer is not None:
                        return observer(port, token, op, phrase)
                    return observe_preview(client, op, phrase)

                exercise(home, mcp, client, replay, observe, cycle if restart else None, advance)
            finally:
                (home / "release").touch()
                mcp.stdin.close()
                try:
                    mcp.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    mcp.kill()
        assert command("git", "rev-parse", "main") == before
    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=10)
        except subprocess.TimeoutExpired:
            daemon.kill()
            daemon.wait()
            raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--restart", action="store_true",
                      help="restart the fixture daemon with archived workers and again with open decisions")
    mode.add_argument("--denial-replay", choices=("before", "after"),
                        help="run only the matched denial scenario and assert the selected baseline")
    args = parser.parse_args()
    if not __debug__:
        sys.exit("Assertions required")
    with tempfile.TemporaryDirectory(prefix="pons-chat-", dir="/private/tmp") as directory:
        run(Path(directory), args.binaries.resolve(), replay=args.denial_replay, restart=args.restart)
