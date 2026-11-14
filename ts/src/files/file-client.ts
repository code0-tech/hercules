import {Readable} from "node:stream";
import type {IActionFileServiceClient} from "@code0-tech/tucana/aquila";
import {FileDownloadRequest, FileUploadRequest} from "@code0-tech/tucana/aquila";
import type {FileMetadata, Struct} from "@code0-tech/tucana/shared";
import {constructValue, type PlainValue} from "@code0-tech/tucana/helpers";
import type {RpcOptions} from "@protobuf-ts/runtime-rpc";
import {RuntimeError} from "../types";
import {executionScope} from "../internal/execution-context";

/** Size of the chunks an upload is split into. */
export const FILE_CHUNK_SIZE = 64 * 1024;

export type FileContent = Buffer | Uint8Array | string | Readable | AsyncIterable<Uint8Array | string>;

/** Project and execution a file call is made on behalf of. */
export interface FileScope {
    projectId: number | bigint;
    executionIdentifier: string;
}

export interface FileUploadOptions extends Partial<FileScope> {
    fileName: string;
    contentType: string;
    content: FileContent;
    /** Expiry as a Date or epoch milliseconds. */
    expiresAt?: Date | number | bigint;
}

export interface FileDownloadOptions extends Partial<FileScope> {
}

/** A committed file, as reported by Aquila. */
export type FileInfo = FileMetadata;

/** Flow value of a file: a reference to a stored object, never its content. */
export interface FileValue {
    contentType: string;
    fileName: string;
    size: bigint;
    checksum: string;
    valueType: "reference";
    value: string;
    [key: string]: PlainValue;
}

/** What a {@link FileClient} needs for a call: the generated client and a fresh `authorization` value. */
export interface FileClientConnection {
    client: IActionFileServiceClient;
    authorization: string;
}

/**
 * Re-slice arbitrary content into chunks of at most `chunkSize` bytes. Memory use is
 * bounded by the chunk size when `content` is a stream.
 */
export async function* chunkContent(content: FileContent, chunkSize: number = FILE_CHUNK_SIZE): AsyncGenerator<Uint8Array> {
    if (chunkSize <= 0) throw new RangeError("chunkSize must be positive");
    const source: AsyncIterable<Uint8Array | string> | Iterable<Uint8Array | string> =
        typeof content === "string" || content instanceof Uint8Array ? [content] : content;

    let pending: Buffer[] = [];
    let pendingLength = 0;
    for await (const part of source) {
        let buffer = typeof part === "string" ? Buffer.from(part) : Buffer.from(part.buffer, part.byteOffset, part.byteLength);
        while (buffer.length > 0) {
            // Fast path: nothing buffered and a full chunk available, so slice without copying.
            if (pendingLength === 0 && buffer.length >= chunkSize) {
                yield buffer.subarray(0, chunkSize);
                buffer = buffer.subarray(chunkSize);
                continue;
            }
            const take = Math.min(chunkSize - pendingLength, buffer.length);
            pending.push(buffer.subarray(0, take));
            pendingLength += take;
            buffer = buffer.subarray(take);
            if (pendingLength === chunkSize) {
                yield Buffer.concat(pending, pendingLength);
                pending = [];
                pendingLength = 0;
            }
        }
    }
    if (pendingLength > 0) yield Buffer.concat(pending, pendingLength);
}

/**
 * Build the flow value for a committed file. Every field comes from the metadata
 * Aquila returned for the upload, never from what the caller declared.
 */
export function buildFileValue(file: FileInfo): FileValue {
    return {
        contentType: file.contentType,
        fileName: file.fileName,
        size: file.byteSize,
        checksum: file.checksum,
        valueType: "reference",
        value: file.token,
    };
}

/** Same as {@link buildFileValue}, as a Tucana `Struct`. */
export function buildFileStruct(file: FileInfo): Struct {
    const value = constructValue(buildFileValue(file));
    if (value.kind.oneofKind !== "structValue") throw new Error("File value did not convert to a struct");
    return value.kind.structValue;
}

function toExpiresAt(expiresAt: Date | number | bigint): bigint {
    return BigInt(expiresAt instanceof Date ? expiresAt.getTime() : expiresAt);
}

function failure(error: {code: string; message: string}): RuntimeError {
    return new RuntimeError(error.code, error.message);
}

/**
 * Uploads and downloads files through Aquila's `ActionFileService`. Bytes are
 * streamed through Aquila; actions never see storage URLs.
 *
 * Inside a function handler the project and execution are taken from the running
 * execution. Outside one (e.g. an event handler) pass `projectId` and
 * `executionIdentifier` explicitly.
 */
export class FileClient {
    constructor(private readonly _connect: () => FileClientConnection) {}

    private _resolveScope(options: Partial<FileScope>): {projectId: bigint; executionIdentifier: string} {
        const current = executionScope.getStore();
        const projectId = options.projectId ?? current?.projectId;
        const executionIdentifier = options.executionIdentifier ?? current?.executionIdentifier;
        if (projectId === undefined || executionIdentifier === undefined) {
            throw new Error(
                "No execution context: call this inside a function handler or pass projectId and executionIdentifier",
            );
        }
        return {projectId: BigInt(projectId), executionIdentifier};
    }

    /** Upload a file and resolve with the committed metadata. Rejects with a {@link RuntimeError} if Aquila refuses it. */
    async upload(options: FileUploadOptions): Promise<FileInfo> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const abort = new AbortController();
        const rpcOptions: RpcOptions = {meta: {authorization}, abort: abort.signal};
        const call = client.upload(rpcOptions);
        // Avoid an unhandled rejection if the call fails while we are still sending.
        call.response.catch(() => undefined);

        try {
            await call.requests.send(FileUploadRequest.create({
                data: {
                    oneofKind: "metadata",
                    metadata: {
                        fileName: options.fileName,
                        contentType: options.contentType,
                        expiresAt: options.expiresAt === undefined ? undefined : toExpiresAt(options.expiresAt),
                        projectId: scope.projectId,
                        executionIdentifier: scope.executionIdentifier,
                    },
                },
            }));
            for await (const chunk of chunkContent(options.content)) {
                await call.requests.send(FileUploadRequest.create({data: {oneofKind: "chunk", chunk}}));
            }
            await call.requests.complete();
        } catch (error) {
            // Content source or transport failed: cancel the call so Aquila discards the partial upload.
            abort.abort();
            throw error;
        }

        const {data} = await call.response;
        if (data.oneofKind === "file") return data.file;
        if (data.oneofKind === "failure") throw failure(data.failure);
        throw new Error("Received file upload response with no result");
    }

    /** Upload a file and resolve with the flow value referencing it, ready to return from a handler. */
    async uploadValue(options: FileUploadOptions): Promise<FileValue> {
        return buildFileValue(await this.upload(options));
    }

    /**
     * Start a download and resolve once its metadata arrived. `content` yields the
     * bytes chunk by chunk, so large files never have to fit in memory.
     * `token` is the `value` of a file flow value.
     */
    async downloadStream(
        token: string,
        options: FileDownloadOptions = {},
    ): Promise<{metadata: FileInfo; content: AsyncIterable<Buffer>}> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const abort = new AbortController();
        const call = client.download(
            FileDownloadRequest.create({token, projectId: scope.projectId, executionIdentifier: scope.executionIdentifier}),
            {meta: {authorization}, abort: abort.signal},
        );
        const iterator = call.responses[Symbol.asyncIterator]();

        const next = async () => {
            const {done, value} = await iterator.next();
            if (done) return undefined;
            if (value.data.oneofKind === "failure") throw failure(value.data.failure);
            return value.data;
        };

        const first = await next();
        if (first?.oneofKind !== "metadata") {
            abort.abort();
            throw new Error("File download did not start with metadata");
        }

        async function* content(): AsyncGenerator<Buffer> {
            let finished = false;
            try {
                for (let item = await next(); item; item = await next()) {
                    if (item.oneofKind !== "chunk") throw new Error("Unexpected message in file download");
                    yield Buffer.from(item.chunk.buffer, item.chunk.byteOffset, item.chunk.byteLength);
                }
                finished = true;
            } finally {
                // Stopped early (break/throw): release the underlying call.
                if (!finished) abort.abort();
            }
        }

        return {metadata: first.metadata, content: content()};
    }

    /** Download a whole file into memory. Use {@link FileClient.downloadStream} for large files. */
    async download(token: string, options: FileDownloadOptions = {}): Promise<{metadata: FileInfo; content: Buffer}> {
        const {metadata, content} = await this.downloadStream(token, options);
        const chunks: Buffer[] = [];
        for await (const chunk of content) chunks.push(chunk);
        return {metadata, content: Buffer.concat(chunks)};
    }
}
