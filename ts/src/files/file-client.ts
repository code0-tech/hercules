import {Readable} from "node:stream";
import type {IActionFileServiceClient} from "@code0-tech/tucana/aquila";
import {FileDownloadUrlRequest, FileUploadUrlRequest} from "@code0-tech/tucana/aquila";
import type {FileMetadata, Struct} from "@code0-tech/tucana/shared";
import {constructValue, type PlainValue} from "@code0-tech/tucana/helpers";
import {RuntimeError} from "../types";
import {executionScope} from "../internal/execution-context";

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

/** Flow value of a file, in the shape of Taurus' FILE type: a reference to a stored object, never its content. */
export interface FileValue {
    id: number;
    fileName: string;
    contentType: string;
    size: number;
    checksum: string;
    /** Expiry in epoch milliseconds, omitted when the file never expires. */
    expiresAt?: number;
    [key: string]: PlainValue | undefined;
}

/** What a {@link FileClient} needs for a call: the generated client and a fresh `authorization` value. */
export interface FileClientConnection {
    client: IActionFileServiceClient;
    authorization: string;
}

/**
 * Build the flow value for a committed file. Every field comes from the metadata
 * Aquila returned for the upload, never from what the caller declared.
 */
export function buildFileValue(file: FileInfo): FileValue {
    const value: FileValue = {
        id: Number(file.id),
        fileName: file.fileName,
        contentType: file.contentType,
        size: Number(file.byteSize),
        checksum: file.checksum,
    };
    if (file.expiresAt !== undefined) value.expiresAt = Number(file.expiresAt);
    return value;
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

/** Wire format of the committed file the upload URL answers with. */
interface UploadResponseBody {
    id: number | string;
    file_name: string;
    content_type: string;
    byte_size: number | string;
    checksum: string;
    expires_at?: number | string | null;
}

async function httpError(action: string, response: Response): Promise<RuntimeError> {
    const text = await response.text().catch(() => "");
    return new RuntimeError("FILE_TRANSFER_FAILED", `${action} failed with HTTP ${response.status}${text ? `: ${text}` : ""}`);
}

/** Body and, when cheaply known, byte length for a `fetch` upload. */
function toRequestBody(content: FileContent): {body: BodyInit; length?: number; stream: boolean} {
    if (typeof content === "string") {
        const buffer = Buffer.from(content);
        return {body: buffer as unknown as BodyInit, length: buffer.length, stream: false};
    }
    if (content instanceof Uint8Array) return {body: content as unknown as BodyInit, length: content.byteLength, stream: false};
    const readable = content instanceof Readable ? content : Readable.from(content);
    return {body: Readable.toWeb(readable) as unknown as ReadableStream, stream: true};
}

/**
 * Uploads and downloads files. Actions ask Aquila's `ActionFileService` for a signed
 * URL and transfer the bytes themselves over HTTP; file content never passes through gRPC.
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

    /** Upload a file and resolve with the committed metadata. Rejects with a {@link RuntimeError} if Aquila or the upload refuses it. */
    async upload(options: FileUploadOptions): Promise<FileInfo> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const {response} = await client.requestUpload(
            FileUploadUrlRequest.create({
                fileName: options.fileName,
                contentType: options.contentType,
                expiresAt: options.expiresAt === undefined ? undefined : toExpiresAt(options.expiresAt),
                projectId: scope.projectId,
                executionIdentifier: scope.executionIdentifier,
            }),
            {meta: {authorization}},
        );
        if (response.data.oneofKind === "failure") throw failure(response.data.failure);
        if (response.data.oneofKind !== "upload") throw new Error("Received file upload response with no result");

        const {body, length, stream} = toRequestBody(options.content);
        const headers: Record<string, string> = {"content-type": options.contentType};
        if (length !== undefined) headers["content-length"] = String(length);
        // No authorization header: the signed URL is the capability.
        const init: RequestInit & {duplex?: "half"} = {method: "PUT", body, headers};
        if (stream) init.duplex = "half";
        const result = await fetch(response.data.upload.url, init);
        if (!result.ok) throw await httpError("File upload", result);

        const json = await result.json() as UploadResponseBody;
        return {
            id: BigInt(json.id),
            fileName: json.file_name,
            contentType: json.content_type,
            byteSize: BigInt(json.byte_size),
            checksum: json.checksum,
            expiresAt: json.expires_at === null || json.expires_at === undefined ? undefined : BigInt(json.expires_at),
        };
    }

    /** Upload a file and resolve with the flow value referencing it, ready to return from a handler. */
    async uploadValue(options: FileUploadOptions): Promise<FileValue> {
        return buildFileValue(await this.upload(options));
    }

    /**
     * Get a short-lived signed URL serving the file content via HTTP GET, without fetching it.
     * The URL needs no authorization, so it can be handed to a service that wants a URL instead
     * of the bytes (e.g. an image URL). It is rejected after `expiresAt` (epoch milliseconds).
     */
    async downloadUrl(
        id: bigint | number,
        options: FileDownloadOptions = {},
    ): Promise<{url: string; expiresAt: number; metadata: FileInfo}> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const {response} = await client.requestDownload(
            FileDownloadUrlRequest.create({id: BigInt(id), projectId: scope.projectId, executionIdentifier: scope.executionIdentifier}),
            {meta: {authorization}},
        );
        if (response.data.oneofKind === "failure") throw failure(response.data.failure);
        if (response.data.oneofKind !== "download") throw new Error("Received file download response with no result");
        const {download} = response.data;
        if (!download.file) throw new Error("File download response has no metadata");
        return {url: download.url, expiresAt: Number(download.urlExpiresAt), metadata: download.file};
    }

    /**
     * Start a download and resolve once the response headers arrived. `content` is a
     * stream, so large files never have to fit in memory. `id` is the `id` of a file flow value.
     */
    async downloadStream(
        id: bigint | number,
        options: FileDownloadOptions = {},
    ): Promise<{metadata: FileInfo; content: Readable}> {
        const download = await this.downloadUrl(id, options);
        const result = await fetch(download.url);
        if (!result.ok) throw await httpError("File download", result);
        if (!result.body) throw new Error("File download response has no body");
        return {metadata: download.metadata, content: Readable.fromWeb(result.body as never)};
    }

    /** Download a whole file into memory. Use {@link FileClient.downloadStream} for large files. */
    async download(id: bigint | number, options: FileDownloadOptions = {}): Promise<{metadata: FileInfo; content: Buffer}> {
        const {metadata, content} = await this.downloadStream(id, options);
        const chunks: Buffer[] = [];
        for await (const chunk of content) chunks.push(Buffer.from(chunk));
        return {metadata, content: Buffer.concat(chunks)};
    }
}
