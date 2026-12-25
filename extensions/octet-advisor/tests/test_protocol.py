"""Drive the real octet-advisor process over the API 0.4 JSON-RPC wire.

The test plays the host: it answers `initialize`, forwards a `model_turn_end`
hook, and services the extension's own `agent/*` / `session/*` requests from a
script, so it proves the wire contract without a model or a running octet.
"""

import json
import os
import select
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def advisor_binary():
    override = os.environ.get("OCTET_ADVISOR_BINARY")
    if override:
        return Path(override)
    for candidate in (
        ROOT / "target" / "release" / "octet-advisor",
        ROOT / "target" / "debug" / "octet-advisor",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    if shutil.which("cargo") is None:
        return None
    subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "--release",
            "--manifest-path",
            str(ROOT / "Cargo.toml"),
        ],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    built = ROOT / "target" / "release" / "octet-advisor"
    return built if built.is_file() else None


class Session:
    """One extension process plus the host side of the conversation."""

    def __init__(self, binary, workspace, home, script):
        env = dict(os.environ)
        env.update(
            {
                "OCTET_EXTENSION_NAME": "octet-advisor",
                "OCTET_EXTENSION_API_VERSION": "0.4",
                "OCTET_EXTENSION_DIR": str(ROOT),
                "OCTET_WORKSPACE": str(workspace),
                "HOME": str(home),
            }
        )
        self.stderr = tempfile.TemporaryFile(mode="w+")
        self.process = subprocess.Popen(
            [str(binary)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.stderr,
            text=True,
            bufsize=1,
            env=env,
        )
        self.script = script
        self.responses = {}
        self.requests = []
        self.notifications = []
        self.next_id = 1

    # -- host -> extension ------------------------------------------------
    def request(self, method, params):
        request_id = self.next_id
        self.next_id += 1
        self.write({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        return request_id

    def notify(self, method, params):
        self.write({"jsonrpc": "2.0", "method": method, "params": params})

    def write(self, message):
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    # -- extension -> host ------------------------------------------------
    def pump(self, until, timeout=15.0):
        """Read frames until `until()` is true, answering reverse requests."""
        deadline = timeout
        while not until():
            ready, _, _ = select.select([self.process.stdout], [], [], 0.2)
            if not ready:
                deadline -= 0.2
                if deadline <= 0:
                    raise AssertionError(
                        f"timed out waiting; requests={self.requests!r} "
                        f"responses={sorted(self.responses)!r}"
                    )
                continue
            line = self.process.stdout.readline()
            if not line:
                raise AssertionError(
                    f"extension exited; stderr={self.stderr_text()!r}"
                )
            message = json.loads(line)
            if "method" in message and "id" in message:
                self.requests.append(message)
                reply = self.script(message)
                self.write(
                    {
                        "jsonrpc": "2.0",
                        "id": message["id"],
                        "result": reply if reply is not None else {},
                    }
                )
            elif "id" in message:
                self.responses[message["id"]] = message
            else:
                self.notifications.append(message)

    def answer(self, request_id, timeout=15.0):
        self.pump(lambda: request_id in self.responses, timeout)
        return self.responses[request_id]

    def stderr_text(self):
        self.stderr.seek(0)
        return self.stderr.read()

    def close(self):
        if self.process.poll() is None:
            self.process.stdin.close()
            self.process.wait(timeout=10)
        for stream in (self.process.stdin, self.process.stdout, self.stderr):
            try:
                stream.close()
            except Exception:
                pass


def initialize_params(features=None):
    optional = [
        "session_entries",
        "message_injection",
        "agent_sessions",
        "agent_model_selection_v1",
        "agent_session_lifetime_v1",
        "lifecycle_events",
    ]
    if features is not None:
        optional = features
    return {
        "api_version": "0.4",
        "octet_version": "0.10.11",
        "extension": {
            "name": "octet-advisor",
            "version": "0.10.11",
            "manifest_path": str(ROOT / "extension.toml"),
            "source": "explicit",
        },
        "workspace": str(ROOT),
        "capabilities": {"filesystem": "unrestricted", "process": False, "network": False},
        "contributes": {"commands": ["advisor"], "hooks": ["model_turn_end"]},
        "host": {"session_id": "s1", "model": "test/model", "reasoning": None, "active_skills": []},
        "protocol": {
            "version": "0.4",
            "required_features": ["request_cancellation", "content_parts"],
            "optional_features": optional,
            "limits": {"max_concurrent_requests": 8},
        },
    }


OWNER = {
    "session_id": "owner-1",
    "extension_instance_id": "instance-1",
    "process_generation": 1,
}


def model_turn_payload(text):
    return {
        "kind": "model_turn_end",
        "run_id": "run:1",
        "turn_index": 0,
        "timestamp_ms": 1,
        "assistant_entry": {
            "id": "a",
            "parent": None,
            "timestamp_unix_ms": 1,
            "value": {
                "type": "message",
                "Assistant": {"content": [{"Text": text}], "model": "test/model"},
            },
        },
        "tool_result_entries": [],
    }


def context():
    return {
        "workspace": str(ROOT),
        "execution_scope": None,
        "resource_owner": dict(OWNER),
        "host": {},
    }


class AdvisorProtocolTest(unittest.TestCase):
    binary = None

    @classmethod
    def setUpClass(cls):
        cls.binary = advisor_binary()
        if cls.binary is None:
            raise unittest.SkipTest("no advisor binary and no cargo toolchain to build one")

    def make_session(self, reviewer_output):
        workspace = Path(tempfile.mkdtemp(prefix="advisor-ws-"))
        home = Path(tempfile.mkdtemp(prefix="advisor-home-"))
        recorded = {"spawn": None, "wait": 0, "users": [], "customs": [], "stops": 0}

        def script(message):
            method = message["method"]
            params = message["params"]
            if method == "agent/spawn":
                recorded["spawn"] = params
                return {
                    "agent_id": "agent-1",
                    "agent_path": "agent-1",
                    "task_name": params["task_name"],
                    "status": {"state": "running"},
                    "resolved_model": {"provider": "p", "model": "m", "reasoning": "off"},
                }
            if method == "agent/follow_up":
                return {"agent_id": "agent-1", "delivery": "new_run"}
            if method == "agent/wait":
                recorded["wait"] += 1
                return {
                    "timed_out": False,
                    "snapshot": {
                        "persistence_error": None,
                        "agents": [
                            {
                                "agent_id": "agent-1",
                                "status": {"state": "completed", "output": reviewer_output},
                                "usage": {"input_tokens": 10, "output_tokens": 5},
                                "cost_microdollars": 1234,
                            }
                        ],
                    },
                }
            if method == "session/send_user_message":
                recorded["users"].append(params)
                return {}
            if method == "session/send_message":
                recorded["customs"].append(params)
                return {}
            if method in ("agent/stop", "agent/interrupt"):
                recorded["stops"] += 1
                return {"agent_id": "agent-1"}
            return {}

        session = Session(self.binary, workspace, home, script)
        self.addCleanup(session.close)
        self.addCleanup(shutil.rmtree, workspace, True)
        self.addCleanup(shutil.rmtree, home, True)
        return session, recorded

    def enable(self, session):
        init = session.request("initialize", initialize_params())
        result = session.answer(init)["result"]
        self.assertEqual(result["api_version"], "0.4")
        self.assertEqual([command["name"] for command in result["commands"]], ["advisor"])
        features = result["protocol"]["features"]
        for feature in ("session_entries", "message_injection", "agent_sessions"):
            self.assertIn(feature, features)
        self.assertLessEqual(result["protocol"]["limits"]["max_concurrent_requests"], 8)

        command = session.request(
            "command/execute",
            {"name": "advisor", "arguments": ["on"], "context": context()},
        )
        reply = session.answer(command)["result"]
        self.assertIn("Advisor is enabled", reply["text"])
        return reply

    def test_concern_during_a_run_steers_the_primary(self):
        session, recorded = self.make_session("concern: the queue is not durable")
        self.enable(session)

        hook = session.request(
            "hook/run",
            {
                "hook": "model_turn_end",
                "payload": model_turn_payload("I added a durable queue."),
                "context": context(),
            },
        )
        # The awaited hook is acknowledged before any review happens.
        self.assertIn("result", session.answer(hook))

        session.pump(lambda: recorded["users"])
        spawn = recorded["spawn"]
        self.assertEqual(spawn["task_name"], "advisor")
        self.assertEqual(spawn["policy"]["tools"], ["read"])
        self.assertEqual(spawn["policy"]["max_depth"], 1)
        self.assertEqual(spawn["policy"]["max_concurrent_children"], 1)
        self.assertEqual(
            spawn["policy"]["model_selection"],
            {"provider": "inherit", "model": "inherit", "reasoning": "inherit"},
        )
        self.assertIn("You are an advisor", spawn["message"])
        self.assertEqual(spawn["resource_owner"]["session_id"], "owner-1")
        self.assertEqual(spawn["parent_request_id"], hook)

        delivered = recorded["users"][0]
        self.assertEqual(delivered["deliver_as"], "steer")
        self.assertIn('<advisory severity="concern">', delivered["text"])
        self.assertIn("the queue is not durable", delivered["text"])
        self.assertEqual(delivered["resource_owner"]["session_id"], "owner-1")

        status = session.request(
            "command/execute",
            {"name": "advisor", "arguments": ["status"], "context": context()},
        )
        text = session.answer(status)["result"]["text"]
        self.assertIn("Reviews: 1", text)
        self.assertIn("Notes delivered: 1", text)

    def test_quiet_review_and_finished_run_wake_policy(self):
        session, recorded = self.make_session("no issues")
        self.enable(session)
        hook = session.request(
            "hook/run",
            {
                "hook": "model_turn_end",
                "payload": model_turn_payload("I finished the change."),
                "context": context(),
            },
        )
        session.answer(hook)
        session.pump(lambda: recorded["wait"] >= 1)
        self.assertEqual(recorded["users"], [])
        self.assertEqual(recorded["customs"], [])
        # The review happened and produced nothing to deliver.
        text = self.status_text(session)
        self.assertIn("Reviews: 1", text)
        self.assertIn("Notes delivered: 0", text)

    def status_text(self, session):
        status = session.request(
            "command/execute",
            {"name": "advisor", "arguments": ["status"], "context": context()},
        )
        return session.answer(status)["result"]["text"]

    def test_finished_run_delivers_follow_up_not_a_steer(self):
        session, recorded = self.make_session("blocker: the migration drops the index")
        self.enable(session)
        hook = session.request(
            "hook/run",
            {
                "hook": "model_turn_end",
                "payload": model_turn_payload("The migration is ready."),
                "context": context(),
            },
        )
        session.answer(hook)
        # The run finishes before the review lands.
        session.notify(
            "turn/settled",
            {"session_id": "s1", "run_id": "run:1", "turn_id": "t1", "outcome": "completed"},
        )
        session.pump(lambda: recorded["users"])
        delivered = recorded["users"][0]
        self.assertEqual(delivered["deliver_as"], "follow_up")
        self.assertIn('<advisory severity="blocker">', delivered["text"])


if __name__ == "__main__":
    unittest.main()
