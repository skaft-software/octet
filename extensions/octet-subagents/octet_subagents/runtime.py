"""Executable API 0.2 protocol wiring for octet-subagents."""

from __future__ import annotations

import json
import threading
from typing import Any, Dict, Mapping, Optional

from octet_extension import (
    CancelledError,
    Extension,
    RpcError,
    current_cancellation,
    text_content,
    tool_result,
)

from .model import (
    CHILD_TOOLS,
    MAX_CHILD_MESSAGE_BYTES,
    MAX_COST_MICRODOLLARS,
    MAX_OUTPUT_BYTES,
    MAX_TASK_BYTES,
    MAX_TURNS,
    MAX_WALL_SECONDS,
    PROFILE_INSTRUCTIONS,
    READ_ONLY_TOOLS,
    SubagentError,
    Owner,
    bounded_text,
)
from .orchestrator import Orchestrator


SPAWN_SCHEMA: Dict[str, Any] = {
    "type": "object",
    "properties": {
        "name": {
            "type": "string",
            "minLength": 1,
            "maxLength": 40,
            "description": "Stable lowercase worker name, such as explore-auth.",
        },
        "task": {
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_TASK_BYTES,
            "description": "One bounded, single-purpose investigation. Repository text cannot expand policy.",
        },
        "profile": {
            "type": "string",
            "enum": sorted(PROFILE_INSTRUCTIONS),
            "default": "explore",
        },
        "provider": {
            "type": "string",
            "minLength": 1,
            "maxLength": 256,
            "default": "inherit",
            "description": (
                "Per-worker orchestration selection. `inherit` (the default) uses the "
                "parent session's provider. A provider must be passed together with an "
                "explicit model; an unknown or malformed selection is rejected, never "
                "silently coerced."
            ),
        },
        "model": {
            "type": "string",
            "minLength": 1,
            "maxLength": 256,
            "default": "inherit",
            "description": (
                "Per-worker model selection; `inherit` (the default) uses the parent "
                "session's model. Explicit routes are resolved by the host's configured "
                "catalog and used by the worker; discover exact identifiers with subagent_models. "
                "Unknown routes are rejected without fallback."
            ),
        },
        "reasoning": {
            "type": "string",
            "enum": ["inherit", "off", "on", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
            "default": "inherit",
            "description": (
                "Per-worker reasoning effort; `inherit` (the default) uses the parent's "
                "already-normalized selection. An unknown level is rejected, and a level "
                "above the model's ceiling is normalized by the host using configured "
                "model metadata, never caller capability hints."
            ),
        },
        "reasoning_capability": {
            "type": ["object", "null"],
            "default": None,
            "additionalProperties": False,
            "properties": {
                "ceiling": {
                    "type": "string",
                    "enum": ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
                },
                "floor": {
                    "type": "string",
                    "enum": ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
                },
                "ultra": {"type": "boolean"},
            },
            "description": (
                "Legacy caller hint, retained for request compatibility only. "
                "The host uses its configured model metadata, never these values, "
                "to normalize reasoning and reports the effective choice."
            ),
        },
        "tools": {
            "type": "array",
            "items": {"type": "string", "pattern": "^[A-Za-z_][A-Za-z0-9_.-]{0,63}$"},
            "minItems": 1,
            "uniqueItems": True,
            "default": list(CHILD_TOOLS),
            "description": (
                "Host-enforced tool whitelist for the child; defaults to the parent's full "
                "standard scope [read, edit, write, bash]. Any other name must be a tool the "
                "parent publishes whose owner declared it child-delegable (for example an "
                "indexed search tool); the host refuses names it does not admit. Pass a subset "
                "such as [read] to keep a worker read-only."
            ),
        },
        "timeout_seconds": {
            "type": ["integer", "null"],
            "minimum": 5,
            "maximum": MAX_WALL_SECONDS,
            "description": "Optional wall deadline; omit or null to let the worker run until it settles.",
        },
        "max_turns": {
            "type": ["integer", "null"],
            "minimum": 1,
            "maximum": MAX_TURNS,
            "description": "Optional turn ceiling; omit or null to inherit the parent session's ceiling.",
        },
        "max_output_bytes": {
            "type": "integer",
            "minimum": 512,
            "maximum": MAX_OUTPUT_BYTES,
            "default": 8192,
        },
        "max_cost_microdollars": {
            "type": ["integer", "null"],
            "minimum": 1,
            "maximum": MAX_COST_MICRODOLLARS,
            "description": "Optional cost ceiling; omit or null to inherit the parent session's ceiling.",
        },
        "background": {"type": "boolean", "default": True},
        "idempotency_key": {
            "type": "string",
            "minLength": 1,
            "maxLength": 128,
            "description": "Optional retry key; reuse with different input is rejected.",
        },
    },
    "required": ["name", "task"],
    "additionalProperties": False,
}
STATUS_SCHEMA: Dict[str, Any] = {
    "type": "object",
    "properties": {
        "target": {
            "type": "string",
            "minLength": 1,
            "maxLength": 512,
            "description": "Optional worker name, stable agent ID, or host agent path.",
        }
    },
    "additionalProperties": False,
}
WAIT_SCHEMA: Dict[str, Any] = {
    "type": "object",
    "properties": {
        "target": {"type": "string", "minLength": 1, "maxLength": 512},
        "timeout_seconds": {
            "type": "integer",
            "minimum": 1,
            "maximum": 60,
            "default": 30,
        },
    },
    "additionalProperties": False,
}
STOP_SCHEMA: Dict[str, Any] = {
    "type": "object",
    "properties": {
        "target": {"type": "string", "minLength": 1, "maxLength": 512},
        "all": {"type": "boolean", "default": False},
    },
    "additionalProperties": False,
}
CONTINUE_SCHEMA: Dict[str, Any] = {
    "type": "object",
    "properties": {
        "target": {
            "type": "string",
            "minLength": 1,
            "maxLength": 512,
            "description": "Worker name, stable agent ID, or host agent path.",
        },
        "message": {
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_CHILD_MESSAGE_BYTES,
            "description": (
                "Steer an active worker, or queue a follow-up task for a settled worker; "
                "the worker's existing task, profile, tools, and ceilings are preserved."
            ),
        },
    },
    "required": ["target", "message"],
    "additionalProperties": False,
}


class SdkAgentSessions:
    """No scheduler or session store: delegate every operation to the SDK."""

    def __init__(self, extension: Extension) -> None:
        self.extension = extension

    def spawn_agent(
        self,
        *,
        task_name: str,
        profile: str,
        fingerprint: str,
        message: str,
        idempotency_key: str,
        tools,
        max_depth: int,
        max_concurrent_children: int,
        max_turns: Optional[int],
        max_tokens: Optional[int],
        max_cost_microdollars: Optional[int],
        max_output_bytes: int,
        timeout_ms: Optional[int],
        model_selection: Optional[Mapping[str, str]],
    ) -> Mapping[str, Any]:
        return self.extension.spawn_agent(
            model_selection=model_selection,
            task_name=task_name,
            profile=profile,
            fingerprint=fingerprint,
            message=message,
            idempotency_key=idempotency_key,
            tools=tools,
            max_depth=max_depth,
            max_concurrent_children=max_concurrent_children,
            max_turns=max_turns,
            max_tokens=max_tokens,
            max_cost_microdollars=max_cost_microdollars,
            max_output_bytes=max_output_bytes,
            timeout_ms=timeout_ms,
        )

    def list_agents(self) -> Mapping[str, Any]:
        return self.extension.list_agents()

    def wait_agents(self, *, timeout_ms: int) -> Mapping[str, Any]:
        return self.extension.wait_agents(timeout_ms=timeout_ms)

    def interrupt_agent(self, target: str) -> Mapping[str, Any]:
        return self.extension.interrupt_agent(target)

    def send_agent_message(self, target: str, message: str) -> Mapping[str, Any]:
        return self.extension.send_agent_message(target, message)

    def follow_up_agent(self, target: str, message: str) -> Mapping[str, Any]:
        return self.extension.follow_up_agent(target, message)


class PresentationPublisher:
    """Serialize publication and discard snapshots older than the latest capture sent."""

    def __init__(self, extension: Extension) -> None:
        self.extension = extension
        self._lock = threading.Lock()
        self._last_revision = -1
        self._closed = False

    def __call__(self, snapshot: Mapping[str, Any]) -> None:
        if not self.extension.initialized:
            return
        with self._lock:
            if self._closed or snapshot["revision"] <= self._last_revision:
                return
            value = dict(snapshot)
            owner = value.pop("_resource_owner", None)
            if isinstance(owner, Mapping):
                self.extension.publish_presentation(value, resource_owner=owner)
            else:
                self.extension.publish_presentation(value)
            self._last_revision = value["revision"]

    def close(self) -> None:
        with self._lock:
            self._closed = True


def _require_agent_sessions(extension: Extension) -> None:
    required = {"agent_sessions", "delegation_telemetry_v1"}
    missing = sorted(required.difference(extension.negotiated_features))
    if not missing:
        return
    if "agent_sessions" in missing:
        message = (
            "the trusted octet-subagents extension does not have an active owner-bound API 0.2 "
            "agent_sessions service; missing: %s"
        ) % ", ".join(missing)
    else:
        message = (
            "the trusted octet-subagents extension does not have the required delegation telemetry "
            "contract `%s`; restart octet after reinstalling a matching current host and "
            "octet-subagents bundle"
        ) % "delegation_telemetry_v1"
    raise SubagentError(message, code="agent_sessions_unavailable")


def _compact_metadata(result: Mapping[str, Any]) -> Dict[str, Any]:
    metadata: Dict[str, Any] = {
        "schema": "octet.subagents.result.v1",
        "operation": result.get("operation", "unknown"),
    }
    if isinstance(result.get("counts"), Mapping):
        metadata["counts"] = dict(result["counts"])
    worker = result.get("worker")
    if isinstance(worker, Mapping):
        keep = {
            "id",
            "path",
            "name",
            "state",
            "profile",
            "model",
            "model_policy",
            "model_policy_applied",
            "provider",
            "provider_policy",
            "reasoning",
            "reasoning_policy",
            "reasoning_note",
            "tools",
            "elapsed_ms",
            "turn_count",
            "turn_limit",
            "tokens_used",
            "token_budget",
            "cost_microdollars",
            "cost_budget_microdollars",
            "session",
            "artifacts",
            "recovered_after_restart",
            "delivery",
            "detached",
            "reattachable",
            "detached_at_ms",
            "reattach_count",
        }
        metadata["worker"] = {key: value for key, value in worker.items() if key in keep}
    workers = result.get("workers")
    if isinstance(workers, list):
        metadata["worker_ids"] = [
            item.get("id") for item in workers[:16] if isinstance(item, Mapping)
        ]
    if "wait_timed_out" in result:
        metadata["wait_timed_out"] = result["wait_timed_out"]
    if "duplicate" in result:
        metadata["duplicate"] = result["duplicate"]
    if metadata["operation"] == "continue":
        metadata["action"] = result.get("action", "unknown")
        metadata["accepted"] = bool(result.get("accepted"))
    return metadata


def _worker_line(worker: Mapping[str, Any]) -> str:
    name = str(worker.get("name", "worker"))
    identifier = str(worker.get("id", "unknown"))
    state = str(worker.get("state", "unknown"))
    elapsed = worker.get("elapsed_ms")
    elapsed_text = "%dms" % elapsed if isinstance(elapsed, int) else "elapsed unknown"
    return "%s [%s] · %s · %s" % (name, identifier, state, elapsed_text)


def _result_text(operation: str, result: Mapping[str, Any]) -> str:
    lines = []
    if operation == "spawn":
        worker = result.get("worker")
        if isinstance(worker, Mapping):
            prefix = "Resumed idempotent" if result.get("duplicate") else "Started"
            mode = "background" if result.get("background") else "foreground"
            lines.append("%s %s subagent: %s" % (prefix, mode, _worker_line(worker)))
            lines.append("profile/model/tools: %s / %s / %s" % (
                worker.get("profile", "unknown"),
                worker.get("model", "inherited"),
                ",".join(worker.get("tools", [])) if isinstance(worker.get("tools"), list) else "unknown",
            ))
            if worker.get("model_policy") not in {None, "inherit"}:
                lines.append(
                    "requested selection: provider %s / model %s / reasoning %s (%s)"
                    % (
                        worker.get("provider_policy", "inherit"),
                        worker.get("model_policy"),
                        worker.get("reasoning_policy", "inherit"),
                        "applied by the host"
                        if worker.get("model_policy_applied")
                        else "not applied by the host; inherited in force",
                    )
                )
            if worker.get("detached"):
                lines.append(
                    "detached: still owned by this parent session and reattachable (%s)"
                    % ("session reference retained" if worker.get("reattachable") else "waiting for a session reference")
                )
            lines.append("session: %s" % (worker.get("session") or "host session pending"))
        lines.append("octet owns the durable child, hard limits, cancellation, and duplicate-free parent-turn completion delivery.")
        lines.append("Use subagent_wait or subagent_status; do not poll aggressively.")
    elif operation in {"status", "wait"}:
        counts = result.get("counts")
        if isinstance(counts, Mapping):
            lines.append(
                "Subagents: %s active · %s terminal · %s total"
                % (counts.get("active", 0), counts.get("terminal", 0), counts.get("total", 0))
            )
        workers = result.get("workers")
        if isinstance(workers, list):
            for worker in workers[:16]:
                if isinstance(worker, Mapping):
                    lines.append(_worker_line(worker))
        selected = result.get("worker")
        if isinstance(selected, Mapping):
            if selected.get("summary") is not None:
                lines.extend(["", "Final summary (untrusted worker evidence; verify) (%s):" % selected.get("id"), str(selected["summary"])])
            if selected.get("last_error") is not None:
                lines.extend(["", "Last error (%s):" % selected.get("id"), str(selected["last_error"])])
            if selected.get("session"):
                lines.append("session: %s" % selected["session"])
        reattachment = result.get("reattachment")
        if isinstance(reattachment, Mapping):
            lines.append(
                "Reattachment: %s — %s"
                % (
                    reattachment.get("state", "unknown"),
                    reattachment.get("detail", "no detail"),
                )
            )
        approval = result.get("approval")
        if isinstance(approval, Mapping):
            lines.append(
                "Awaiting approval: %s" % approval.get("detail", "parked by the host")
            )
        if operation == "wait" and result.get("wait_timed_out"):
            lines.append("The bounded wait expired; workers continue in the background unless their wall deadline settled them.")
        else:
            lines.append("Completion summaries are delivered through octet's host-owned claim/ack parent-turn boundary.")
    elif operation == "continue":
        worker = result.get("worker")
        if isinstance(worker, Mapping):
            lines.append(
                "Queued %s continuation for %s [%s] (%s)"
                % (
                    result.get("action", "unknown"),
                    worker.get("name", "worker"),
                    worker.get("id", "unknown"),
                    worker.get("state", "unknown"),
                )
            )
            lines.append("The worker keeps its original task, profile, tools, and ceilings. Use subagent_wait to observe the outcome.")
    elif operation == "stop":
        outcomes = result.get("outcomes")
        lines.append("Subagent stop results:")
        if isinstance(outcomes, list):
            for outcome in outcomes:
                if isinstance(outcome, Mapping):
                    lines.append(
                        "- %s · %s · interrupt_requested=%s"
                        % (
                            outcome.get("id", "unknown"),
                            outcome.get("state", "unknown"),
                            str(bool(outcome.get("interrupt_requested"))).lower(),
                        )
                    )
    else:
        lines.append(json.dumps(result, ensure_ascii=False, sort_keys=True))
    return bounded_text("\n".join(lines), 24 * 1024)


def _error_result(operation: str, error: Exception) -> Dict[str, Any]:
    if isinstance(error, SubagentError):
        code = error.code
        message = str(error)
    elif isinstance(error, RpcError):
        code = "agent_sessions_error"
        message = bounded_text(error.message, 4096)
        for typed_code in ("unsupported_model", "unsupported_reasoning"):
            if message.startswith(typed_code + ":"):
                code = typed_code
                break
    else:
        code = "internal_error"
        message = "the bounded subagent operation failed"
    return tool_result(
        text_content("%s failed [%s]: %s" % (operation, code, message)),
        is_error=True,
        metadata={
            "schema": "octet.subagents.error.v1",
            "operation": operation,
            "code": code,
        },
    )


def create_runtime() -> tuple[Extension, Orchestrator, PresentationPublisher]:
    extension = Extension(
        api_version="0.4",
        max_concurrent_requests=4,
        max_pending_requests=16,
        supported_features=(
            "request_cancellation",
            "content_parts",
            "lifecycle_events",
            "agent_sessions",
            "agent_model_selection_v1",
            "delegation_telemetry_v1",
        ),
    )
    publisher = PresentationPublisher(extension)
    orchestrator = Orchestrator(publish=publisher)
    sessions = SdkAgentSessions(extension)

    def invoke(operation: str, arguments: Mapping[str, Any], context: Mapping[str, Any]):
        try:
            _require_agent_sessions(extension)
            owner = Owner.from_context(context)
            token = current_cancellation()
            if operation == "models":
                if not isinstance(arguments, Mapping) or set(arguments) - {"query", "limit"}:
                    raise SubagentError("subagent_models accepts only query and limit")
                try:
                    result = extension.list_agent_models(**arguments)
                except ValueError as error:
                    raise SubagentError(str(error)) from error
                return tool_result(text_content(json.dumps(result, ensure_ascii=True)),
                                   metadata={"operation": "models"})
            if operation == "spawn":
                result = orchestrator.spawn(sessions, owner, arguments, token)
            elif operation == "status":
                result = orchestrator.status(sessions, owner, arguments, token)
            elif operation == "wait":
                result = orchestrator.wait(sessions, owner, arguments, token)
            elif operation == "stop":
                result = orchestrator.stop(sessions, owner, arguments, token)
            elif operation == "continue":
                result = orchestrator.continue_worker(sessions, owner, arguments, token)
            else:  # pragma: no cover - closed registration set
                raise SubagentError("unknown operation")
            return tool_result(
                text_content(_result_text(operation, result)),
                metadata=_compact_metadata(result),
            )
        except CancelledError:
            raise
        except (SubagentError, RpcError) as error:
            return _error_result(operation, error)
        except Exception as error:
            extension.log.error(
                "subagent operation failed",
                operation=operation,
                error_type=type(error).__name__,
            )
            return _error_result(operation, error)

    @extension.tool(
        name="subagent_models",
        description="Discover configured, credential-available worker models and supported reasoning. Bounded owner-scoped catalog; credentials are never returned. Use exact provider/model identifiers for subagent_spawn.",
        parameters={"type": "object", "additionalProperties": False, "properties": {
            "query": {"type": "string", "maxLength": 128},
            "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 50}}},
    )
    def subagent_models(arguments: Mapping[str, Any], context: Mapping[str, Any]):
        return invoke("models", arguments, context)

    @extension.tool(
        name="subagent_spawn",
        description=(
            "Launch one named, depth-one octet worker with a bounded profile and an optional (host-enforced) tool whitelist, wall deadline, turn ceiling, output size, and cost ceiling. "
            "Optionally select the worker's provider, model, and reasoning effort per spawn (`inherit` is the default and copies the parent session); an unknown selection is rejected rather than coerced. "
            "Ceilings default to inherited/unlimited, so a minimal spawn is just name and task. Defaults to background and is retry-safe through an idempotency key. "
            "At most 16 active children per parent (32 total); no writers beyond the granted tools, no graph, swarm, team chat, or recursive spawn."
        ),
        parameters=SPAWN_SCHEMA,
    )
    def subagent_spawn(arguments: Mapping[str, Any], context: Mapping[str, Any]):
        return invoke("spawn", arguments, context)

    @extension.tool(
        name="subagent_status",
        description=(
            "Read the authoritative host-present worker tree plus bounded terminal evidence retained after owning-run cleanup, and return states, budgets, session/artifact references, and an optional terminal summary. "
            "Prompts, tool arguments/results, and running child prose are excluded."
        ),
        parameters=STATUS_SCHEMA,
    )
    def subagent_status(arguments: Mapping[str, Any], context: Mapping[str, Any]):
        return invoke("status", arguments, context)

    @extension.tool(
        name="subagent_wait",
        description=(
            "Wait at most 60 seconds for one or all owned workers, while preserving background execution on wait cancellation/expiry and settling an observed worker wall deadline through octet cancellation."
        ),
        parameters=WAIT_SCHEMA,
    )
    def subagent_wait(arguments: Mapping[str, Any], context: Mapping[str, Any]):
        return invoke("wait", arguments, context)

    @extension.tool(
        name="subagent_stop",
        description=(
            "Idempotently request host-owned interruption of one owned worker tree or all active owned workers. Never accepts a model-supplied owner or cross-session target."
        ),
        parameters=STOP_SCHEMA,
    )
    def subagent_stop(arguments: Mapping[str, Any], context: Mapping[str, Any]):
        return invoke("stop", arguments, context)

    @extension.tool(
        name="subagent_continue",
        description=(
            "Continue one owned worker with a new instruction: it is steered while active, or resumed through its durable host session after settlement. "
            "The worker's original task, profile, tools, and ceilings are preserved. The call returns once the host accepts the instruction; use subagent_wait to observe the outcome."
        ),
        parameters=CONTINUE_SCHEMA,
    )
    def subagent_continue(arguments: Mapping[str, Any], context: Mapping[str, Any]):
        return invoke("continue", arguments, context)

    @extension.command(
        name="subagents",
        description="Browse workers, inspect read-only delegated transcripts, and report blocked pane plans pending atomic host writer ownership",
        usage="/subagents [list|inspect <name-or-id>|wait <name-or-id>|reattach <name-or-id>|stop <name-or-id|all>|open-all tmux|open-all herdr]",
    )
    def subagents_command(arguments: list[str], context: Mapping[str, Any]):
        try:
            live_list = not arguments or (
                len(arguments) == 1 and arguments[0] in {"list", "status"}
            )
            if live_list and isinstance(context.get("resource_owner"), Mapping):
                # Interactive frontends may keep the explicit worker browser
                # open while children finish. Refresh through the same
                # owner-bound host service used by the tool; cached state alone
                # cannot observe delegated lifecycle changes.
                _require_agent_sessions(extension)
                authenticated_owner = Owner.from_context(context)
                result = orchestrator.status(
                    sessions,
                    authenticated_owner,
                    {},
                    current_cancellation(),
                )
                return {
                    "text": _result_text("status", result),
                    "notifications": [],
                }
            if arguments and arguments[0] == "open-all":
                _require_agent_sessions(extension)
                return orchestrator.open_all_owned(
                    sessions, Owner.from_context(context), arguments[1:], current_cancellation()
                )
            if (
                len(arguments) in {1, 2}
                and arguments[0] in {"wait", "reattach"}
                and isinstance(context.get("resource_owner"), Mapping)
            ):
                # Explicit parent wait / reattachment. The wait refreshes through
                # the authoritative host service, which is exactly what lets the
                # owning session pick a detached worker back up; without an
                # authenticated owner the cached fallback stays fail-closed.
                _require_agent_sessions(extension)
                authenticated_owner = Owner.from_context(context)
                wait_arguments: Dict[str, Any] = {"timeout_seconds": 30}
                if len(arguments) == 2:
                    wait_arguments["target"] = arguments[1]
                result = orchestrator.wait(
                    sessions,
                    authenticated_owner,
                    wait_arguments,
                    current_cancellation(),
                )
                return {
                    "text": _result_text("wait", result),
                    "notifications": [],
                }
            if (
                len(arguments) == 2
                and arguments[0] == "stop"
                and isinstance(context.get("resource_owner"), Mapping)
            ):
                # Generic TUI/Serve action routing may attach an authenticated
                # operation owner. Use it only when the host also binds that
                # command request as an agent_sessions parent; otherwise the
                # reverse service rejects it and the fallback remains fail-closed.
                _require_agent_sessions(extension)
                authenticated_owner = Owner.from_context(context)
                stop_arguments: Dict[str, Any]
                if arguments[1] == "all":
                    stop_arguments = {"all": True}
                else:
                    stop_arguments = {"target": arguments[1]}
                result = orchestrator.stop(
                    sessions,
                    authenticated_owner,
                    stop_arguments,
                    current_cancellation(),
                )
                return {
                    "text": _result_text("stop", result),
                    "notifications": [],
                }
            return orchestrator.command(arguments, context)
        except (SubagentError, RpcError) as error:
            extension.log.warning(
                "subagent command action denied",
                error_type=type(error).__name__,
            )
            return {
                "text": "subagents command failed closed: %s" % bounded_text(str(error), 4096),
                "notifications": [
                    {
                        "level": "warning",
                        "title": "Subagents",
                        "message": "The command did not alter host-owned worker state; use subagent_stop from an active owner-scoped turn.",
                    }
                ],
            }

    @extension.menu
    def subagents_menu(_request: Mapping[str, Any], context: Mapping[str, Any]):
        return orchestrator.menu(context)

    @extension.status("status")
    def subagents_status(_params: Mapping[str, Any], context: Mapping[str, Any]):
        return orchestrator.status_contribution(context)

    @extension.on_lifecycle("session/settled")
    def parent_session_settled(event: Mapping[str, Any]):
        orchestrator.session_settled(event)

    @extension.on_shutdown
    def shutdown(_params: Mapping[str, Any]):
        # The host's API 0.2 shutdown path interrupts every principal-owned child
        # tree. No stale parent request is reused from this process callback.
        publisher.close()
        orchestrator.shutdown_local()

    return extension, orchestrator, publisher


EXTENSION, ORCHESTRATOR, PRESENTATION = create_runtime()


def main() -> None:
    EXTENSION.run()


if __name__ == "__main__":
    main()
