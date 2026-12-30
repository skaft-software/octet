"""Public exports for the octet Python extension SDK."""

import time as _time

_import_began_us = _time.time_ns() // 1000

from typing import TYPE_CHECKING as _TYPE_CHECKING  # noqa: E402

from .cache_warming import (  # noqa: E402
    CacheWarmingAction,
    CacheWarmingDecision,
    CacheWarmingDecisionHandler,
    CacheWarmingDecisionPayload,
    CacheWarmingDecisionResult,
    cache_warming_decision,
)
from .extension import (  # noqa: E402
    API_V02_FEATURES,
    LIFECYCLE_METHODS,
    MAX_INPUT_PROMPT_BYTES,
    MAX_INPUT_VALUE_BYTES,
    MAX_POST_MUTATION_RESOURCES,
    MAX_PROGRESS_DECORATION_DETAIL_BYTES,
    MAX_PROGRESS_DECORATION_LABEL_BYTES,
    MAX_SECRET_VALUE_BYTES,
    REQUEST_CANCELLED,
    CancellationToken,
    CancelledError,
    Extension,
    audio_content,
    current_cancellation,
    current_request_id,
    image_content,
    persistence_metadata,
    post_mutation_rescan,
    provider_retry_delay,
    text_content,
    tool_result,
)
from .protocol import (  # noqa: E402
    DEFAULT_API_VERSION,
    DEFAULT_MAX_MESSAGE_BYTES,
    JsonRpcTransport,
    Logger,
    ProtocolError,
    RpcError,
    startup_phase as _startup_phase,
)

if _TYPE_CHECKING:
    from .event_bus import (
        DEFAULT_LIMITS,
        BusEnvelope,
        BusError,
        BusLimits,
        BoundedQueue,
        EventBusKernel,
        FieldSpec,
        HostEventBus,
        TopicRegistry,
        TopicSpec,
    )
    from .diagnostics import (
        ArtifactSource,
        BlobSource,
        Diagnostic,
        DiagnosticAttachment,
        DiagnosticEdit,
        DiagnosticFix,
        DiagnosticLocation,
        DiagnosticRelated,
        DiagnosticSpan,
        WorkspaceSource,
        diagnostic_summary,
        validate_diagnostics,
        with_diagnostics,
    )
    from .bulk import BlobDigest, BlobRef, Bulk
    from .resources import Resource
    from .typed import TypedResult

# Every extension pays for what this package loads before it can start, so the
# parts below load the first time an extension uses one of their names.
_LAZY = {
    "event_bus": (
        "DEFAULT_LIMITS",
        "BusEnvelope",
        "BusError",
        "BusLimits",
        "BoundedQueue",
        "EventBusKernel",
        "FieldSpec",
        "HostEventBus",
        "TopicRegistry",
        "TopicSpec",
    ),
    "diagnostics": (
        "ArtifactSource",
        "BlobSource",
        "Diagnostic",
        "DiagnosticAttachment",
        "DiagnosticEdit",
        "DiagnosticFix",
        "DiagnosticLocation",
        "DiagnosticRelated",
        "DiagnosticSpan",
        "WorkspaceSource",
        "diagnostic_summary",
        "validate_diagnostics",
        "with_diagnostics",
    ),
    "bulk": (
        "BlobDigest",
        "BlobRef",
        "Bulk",
    ),
    "resources": (
        "Resource",
    ),
    "typed": (
        "TypedResult",
    ),
}
_LAZY_NAMES = {name: module for module, names in _LAZY.items() for name in names}


def __getattr__(name):
    module = name if name in _LAZY else _LAZY_NAMES.get(name)
    if module is None:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    from importlib import import_module

    loaded = import_module(f"{__name__}.{module}")
    value = loaded if module == name else getattr(loaded, name)
    globals()[name] = value
    return value


def __dir__():
    return sorted({*globals(), *_LAZY, *_LAZY_NAMES})


__all__ = [
    "API_V02_FEATURES",
    "CacheWarmingAction",
    "CacheWarmingDecision",
    "CacheWarmingDecisionHandler",
    "CacheWarmingDecisionPayload",
    "CacheWarmingDecisionResult",
    "cache_warming_decision",
    "BusEnvelope",
    "BusError",
    "BusLimits",
    "BoundedQueue",
    "DEFAULT_LIMITS",
    "EventBusKernel",
    "FieldSpec",
    "HostEventBus",
    "TopicRegistry",
    "TopicSpec",
    "LIFECYCLE_METHODS",
    "MAX_INPUT_PROMPT_BYTES",
    "MAX_INPUT_VALUE_BYTES",
    "MAX_POST_MUTATION_RESOURCES",
    "MAX_PROGRESS_DECORATION_DETAIL_BYTES",
    "MAX_PROGRESS_DECORATION_LABEL_BYTES",
    "MAX_SECRET_VALUE_BYTES",
    "REQUEST_CANCELLED",
    "CancellationToken",
    "CancelledError",
    "DEFAULT_API_VERSION",
    "DEFAULT_MAX_MESSAGE_BYTES",
    "Extension",
    "JsonRpcTransport",
    "Logger",
    "ProtocolError",
    "RpcError",
    "audio_content",
    "current_cancellation",
    "current_request_id",
    "image_content",
    "persistence_metadata",
    "post_mutation_rescan",
    "provider_retry_delay",
    "text_content",
    "tool_result",
    "BlobDigest",
    "BlobRef",
    "Bulk",
    "Resource",
    "TypedResult",
    "ArtifactSource",
    "BlobSource",
    "Diagnostic",
    "DiagnosticAttachment",
    "DiagnosticEdit",
    "DiagnosticFix",
    "DiagnosticLocation",
    "DiagnosticRelated",
    "DiagnosticSpan",
    "WorkspaceSource",
    "diagnostic_summary",
    "validate_diagnostics",
    "with_diagnostics",
]

_startup_phase("import.begin", _import_began_us)
_startup_phase("import.ready")
