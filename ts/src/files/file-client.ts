import {Readable} from "node:stream";
import type {IActionFileServiceClient} from "@code0-tech/tucana/aquila";
import {
    FileDeleteRequest,
    FileDownloadUrlRequest,
    FileMoveRequest,
    FileStatRequest,
    FileUploadUrlRequest,
    FolderCreateRequest,
    FolderDeleteRequest,
    FolderListRequest,
    FolderMoveRequest,
} from "@code0-tech/tucana/aquila";
import {FileConflict_Strategy, type FileMetadata, type FolderMetadata, type Struct} from "@code0-tech/tucana/shared";
import {constructValue, type PlainValue} from "@code0-tech/tucana/helpers";
import {FileRuntimeError} from "./file-error";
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
    /** Base folder, created when missing. `fileName` may itself contain a relative path. Defaults to the project root. */
    folderPath?: string;
    /** What happens when the name is taken. Defaults to `"rename"`. */
    onConflict?: FileConflictStrategy;
}

/** Conflict handling when a file is written to an occupied path. */
export type FileConflictStrategy = "rename" | "replace" | "fail";

/** A file or a folder, addressed by file id (`bigint`/`number`) or by absolute path (`string`). */
export type FileTarget = bigint | number | string;

export interface FileCallOptions extends Partial<FileScope> {
}

export interface FileConflictOptions extends FileCallOptions {
    /** Defaults to `"fail"` for move, rename and copy. */
    onConflict?: FileConflictStrategy;
}

export interface FileListOptions extends FileCallOptions {
    recursive?: boolean;
    /** Glob on file names: `*`, `?`, `[abc]`. */
    pattern?: string;
    /** Files per page (default 100, max 1000). */
    limit?: number;
    cursor?: string;
}

export interface FileListAllOptions extends FileCallOptions {
    recursive?: boolean;
    pattern?: string;
}

export interface FileListPage {
    files: FileInfo[];
    /** Only filled on the first page. */
    folders: FolderInfo[];
    nextCursor?: string;
}

export type FileStatResult =
    | {kind: "file"; file: FileInfo}
    | {kind: "folder"; folder: FolderInfo};

export interface FolderDeleteOptions extends FileCallOptions {
    /** Delete everything below as well. Without it only empty folders are deleted. */
    recursive?: boolean;
}

export interface FolderDeleteResult {
    deletedFiles: number;
    deletedFolders: number;
}

/** A folder of a project's file tree. */
export type FolderInfo = FolderMetadata;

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

/** Rails returns ISO 8601. Older transfer endpoints used epoch milliseconds. */
function uploadExpiry(value: UploadResponseBody["expires_at"]): bigint | undefined {
    if (value == null) return undefined;
    if (typeof value === "number" || /^\d+$/.test(value)) return BigInt(value);
    const millis = Date.parse(value);
    if (!Number.isFinite(millis)) throw new FileRuntimeError("FILE_TRANSFER_FAILED", "Invalid upload expiry");
    return BigInt(millis);
}

function failure(error: {code: string; message: string; category?: string}): FileRuntimeError {
    return new FileRuntimeError(error.code, error.message, error.category);
}

const STRATEGIES: Record<FileConflictStrategy, FileConflict_Strategy> = {
    rename: FileConflict_Strategy.RENAME,
    replace: FileConflict_Strategy.REPLACE,
    fail: FileConflict_Strategy.FAIL,
};

function toStrategy(onConflict: FileConflictStrategy | undefined): FileConflict_Strategy {
    if (onConflict === undefined) return FileConflict_Strategy.UNKNOWN;
    const strategy = STRATEGIES[onConflict];
    if (strategy === undefined) throw new Error(`Unknown onConflict "${onConflict}", expected rename, replace or fail`);
    return strategy;
}

function isId(target: FileTarget): target is bigint | number {
    return typeof target !== "string";
}

function lastSegment(path: string): string {
    return path.split("/").filter(Boolean).pop() ?? "";
}

/** Wire format of the committed file the upload URL answers with. */
interface UploadResponseBody {
    id: number | string;
    file_name: string;
    content_type: string;
    byte_size: number | string;
    checksum: string;
    path?: string;
    expires_at?: number | string | null;
}

async function httpError(action: string, response: Response): Promise<FileRuntimeError> {
    const text = await response.text().catch(() => "");
    return new FileRuntimeError("FILE_TRANSFER_FAILED", `${action} failed with HTTP ${response.status}${text ? `: ${text}` : ""}`);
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

    /** Upload a file and resolve with the committed metadata. Rejects with a {@link FileRuntimeError} if Aquila or the upload refuses it. */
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
                folderPath: options.folderPath ?? "",
                onConflict: toStrategy(options.onConflict),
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
            path: json.path ?? "",
            expiresAt: uploadExpiry(json.expires_at),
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

    /** Metadata of the file (by id or path) or folder (by path) at `target`, or `null` when nothing exists. */
    async stat(target: FileTarget, options: FileCallOptions = {}): Promise<FileStatResult | null> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const {response} = await client.stat(
            FileStatRequest.create({
                projectId: scope.projectId,
                executionIdentifier: scope.executionIdentifier,
                target: isId(target)
                    ? {oneofKind: "fileId", fileId: BigInt(target)}
                    : {oneofKind: "path", path: target},
            }),
            {meta: {authorization}},
        );
        if (response.data.oneofKind === "failure") throw failure(response.data.failure);
        if (response.data.oneofKind !== "stat") throw new Error("Received file stat response with no result");
        const entry = response.data.stat.entry;
        if (entry.oneofKind === "file") return {kind: "file", file: entry.file};
        if (entry.oneofKind === "folder") return {kind: "folder", folder: entry.folder};
        return null;
    }

    /** The file at `target`, or `null` when it is missing or a folder. */
    async getFile(target: FileTarget, options: FileCallOptions = {}): Promise<FileInfo | null> {
        const result = await this.stat(target, options);
        return result?.kind === "file" ? result.file : null;
    }

    /** One page of a folder listing. Listing a missing folder rejects with category `storage_folder_not_found`. */
    async list(path: string, options: FileListOptions = {}): Promise<FileListPage> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const {response} = await client.listFolder(
            FolderListRequest.create({
                projectId: scope.projectId,
                executionIdentifier: scope.executionIdentifier,
                path,
                recursive: options.recursive ?? false,
                pattern: options.pattern ?? "",
                limit: options.limit ?? 0,
                cursor: options.cursor,
            }),
            {meta: {authorization}},
        );
        if (response.data.oneofKind === "failure") throw failure(response.data.failure);
        if (response.data.oneofKind !== "listing") throw new Error("Received folder list response with no result");
        const {listing} = response.data;
        return {files: listing.files, folders: listing.folders, nextCursor: listing.nextCursor || undefined};
    }

    /** Iterate over every file of a folder across all pages. */
    async* listAll(path: string, options: FileListAllOptions = {}): AsyncGenerator<FileInfo, void, undefined> {
        let cursor: string | undefined;
        do {
            const page = await this.list(path, {...options, cursor});
            yield* page.files;
            cursor = page.nextCursor;
        } while (cursor !== undefined);
    }

    /** Create a folder with all missing parents (`mkdir -p`). Idempotent. */
    async createFolder(path: string, options: FileCallOptions = {}): Promise<FolderInfo> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const {response} = await client.createFolder(
            FolderCreateRequest.create({projectId: scope.projectId, executionIdentifier: scope.executionIdentifier, path}),
            {meta: {authorization}},
        );
        if (response.data.oneofKind === "failure") throw failure(response.data.failure);
        if (response.data.oneofKind !== "folder") throw new Error("Received folder create response with no result");
        return response.data.folder;
    }

    /**
     * Move and/or rename a file. `destinationPath` is an existing folder or ends in `/` (move into it keeping the name),
     * else the new full path. Missing folders are created. The file id does not change.
     */
    async move(target: FileTarget, destinationPath: string, options: FileConflictOptions = {}): Promise<FileInfo> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const {response} = await client.moveFile(
            FileMoveRequest.create({
                projectId: scope.projectId,
                executionIdentifier: scope.executionIdentifier,
                source: isId(target)
                    ? {oneofKind: "fileId", fileId: BigInt(target)}
                    : {oneofKind: "path", path: target},
                destinationPath,
                onConflict: toStrategy(options.onConflict),
            }),
            {meta: {authorization}},
        );
        if (response.data.oneofKind === "failure") throw failure(response.data.failure);
        if (response.data.oneofKind !== "file") throw new Error("Received file move response with no result");
        return response.data.file;
    }

    /** Rename a file within its folder. `newName` is a plain name without `/`. */
    async rename(target: FileTarget, newName: string, options: FileConflictOptions = {}): Promise<FileInfo> {
        if (newName === "" || newName.includes("/")) {
            throw new FileRuntimeError("AQ-FILE-0002", "newName must be a plain file name without '/'", "InvalidArgument");
        }
        const file = await this.getFile(target, options);
        if (!file) throw new FileRuntimeError("AQ-FILE-0003", `File ${String(target)} not found`, "storage_object_not_found");
        const slash = file.path.lastIndexOf("/");
        const folder = slash <= 0 ? "" : file.path.slice(0, slash);
        return this.move(file.id, `${folder}/${newName}`, options);
    }

    /**
     * Copy a file by streaming its content through the client (download then upload). The copy gets a new id and keeps
     * the content type. `destinationPath` follows the rules of {@link FileClient.move}; `onConflict` defaults to `"fail"`
     * like `move`, as the destination is given explicitly.
     */
    async copy(target: FileTarget, destinationPath: string, options: FileConflictOptions = {}): Promise<FileInfo> {
        const source = await this.getFile(target, options);
        if (!source) throw new FileRuntimeError("AQ-FILE-0003", `File ${String(target)} not found`, "storage_object_not_found");
        let folderPath = "";
        let fileName = source.fileName;
        if (destinationPath === "" || destinationPath.endsWith("/")) {
            folderPath = destinationPath;
        } else {
            const destination = await this.stat(destinationPath, options);
            if (destination?.kind === "folder") {
                folderPath = destination.folder.path;
            } else {
                const slash = destinationPath.lastIndexOf("/");
                folderPath = slash <= 0 ? "" : destinationPath.slice(0, slash);
                fileName = lastSegment(destinationPath);
            }
        }
        const {content} = await this.downloadStream(source.id, options);
        return this.upload({
            ...options,
            fileName,
            contentType: source.contentType,
            content,
            folderPath,
            onConflict: options.onConflict ?? "fail",
        });
    }

    /** Delete a file by id or path. Resolves with the deleted file's metadata. */
    async delete(target: FileTarget, options: FileCallOptions = {}): Promise<FileInfo> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const {response} = await client.deleteFile(
            FileDeleteRequest.create({
                projectId: scope.projectId,
                executionIdentifier: scope.executionIdentifier,
                target: isId(target)
                    ? {oneofKind: "fileId", fileId: BigInt(target)}
                    : {oneofKind: "path", path: target},
            }),
            {meta: {authorization}},
        );
        if (response.data.oneofKind === "failure") throw failure(response.data.failure);
        if (response.data.oneofKind !== "file") throw new Error("Received file delete response with no result");
        return response.data.file;
    }

    /** Move and/or rename a folder with everything inside it. Same destination rules as {@link FileClient.move}. */
    async moveFolder(path: string, destinationPath: string, options: FileCallOptions = {}): Promise<FolderInfo> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const {response} = await client.moveFolder(
            FolderMoveRequest.create({projectId: scope.projectId, executionIdentifier: scope.executionIdentifier, path, destinationPath}),
            {meta: {authorization}},
        );
        if (response.data.oneofKind === "failure") throw failure(response.data.failure);
        if (response.data.oneofKind !== "folder") throw new Error("Received folder move response with no result");
        return response.data.folder;
    }

    /** Delete a folder. Without `recursive` only an empty folder is deleted (`storage_folder_not_empty` otherwise). */
    async deleteFolder(path: string, options: FolderDeleteOptions = {}): Promise<FolderDeleteResult> {
        const scope = this._resolveScope(options);
        const {client, authorization} = this._connect();
        const {response} = await client.deleteFolder(
            FolderDeleteRequest.create({
                projectId: scope.projectId,
                executionIdentifier: scope.executionIdentifier,
                path,
                recursive: options.recursive ?? false,
            }),
            {meta: {authorization}},
        );
        if (response.data.oneofKind === "failure") throw failure(response.data.failure);
        if (response.data.oneofKind !== "result") throw new Error("Received folder delete response with no result");
        const {result} = response.data;
        return {deletedFiles: Number(result.deletedFiles), deletedFolders: Number(result.deletedFolders)};
    }
}
