import {AsyncLocalStorage} from "node:async_hooks";

/** The execution a function handler is currently running for. */
export interface ExecutionScope {
    projectId: bigint;
    executionIdentifier: string;
}

/**
 * Carries the current {@link ExecutionScope} through a handler's async call tree, so
 * SDK APIs such as `action.files` can fill in project and execution automatically.
 */
export const executionScope = new AsyncLocalStorage<ExecutionScope>();
