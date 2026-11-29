"""The execution a function handler is currently running for.

Port of ``src/internal/execution-context.ts``. A :class:`~contextvars.ContextVar`
follows the handler through ``await`` points and ``asyncio.to_thread``, so SDK APIs
such as ``action.files`` can fill in project and execution automatically.
"""
from __future__ import annotations

from contextvars import ContextVar
from dataclasses import dataclass
from typing import Optional


@dataclass(frozen=True)
class ExecutionScope:
    project_id: int
    execution_identifier: str


execution_scope: ContextVar[Optional[ExecutionScope]] = ContextVar(
    "hercules_execution_scope", default=None
)
