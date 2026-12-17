import "reflect-metadata";
import http from "node:http";
import type {AddressInfo} from "node:net";
import {Readable} from "node:stream";
import {afterAll, beforeAll, beforeEach, describe, expect, it} from "vitest";
import type {
    ActionTransferRequest,
    FileDownloadUrlRequest,
    FileDownloadUrlResponse,
    FileUploadUrlRequest,
    FileUploadUrlResponse,
} from "@code0-tech/tucana/aquila";
import {toAllowedValue} from "@code0-tech/tucana/helpers";
import {Action} from "../src/action";
import {handle} from "../src/actions/Execution";
import {buildFileStruct, buildFileValue, FileClient, type FileInfo} from "../src/files/file-client";
import {RuntimeError} from "../src/types";
import {FileRuntimeError} from "../src/files";

const committed: FileInfo = {
    id: 42n,
    fileName: "committed.txt",
    contentType: "text/plain",
    byteSize: 11n,
    checksum: "sha256:deadbeef",
    path: "/committed.txt",
};

interface Received {
    method: string;
    url: string;
    headers: http.IncomingHttpHeaders;
    body: Buffer;
}

let server: http.Server;
let baseUrl: string;
let received: Received[];
let respond: (req: http.IncomingMessage, res: http.ServerResponse) => void;

const uploadJson = {
    id: 42, file_name: "committed.txt", content_type: "text/plain", byte_size: 11, checksum: "sha256:deadbeef", path: "/committed.txt", expires_at: null,
};

beforeAll(async () => {
    server = http.createServer((req, res) => {
        const chunks: Buffer[] = [];
        req.on("data", c => chunks.push(c));
        req.on("end", () => {
            received.push({method: req.method!, url: req.url!, headers: req.headers, body: Buffer.concat(chunks)});
            respond(req, res);
        });
    });
    await new Promise<void>(r => server.listen(0, "127.0.0.1", r));
    baseUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
});

afterAll(() => new Promise<void>(r => server.close(() => r())));

beforeEach(() => {
    received = [];
    respond = (_req, res) => {
        res.setHeader("content-type", "application/json");
        res.end(JSON.stringify(uploadJson));
    };
});

/** A fake generated client recording requests and replaying scripted responses. */
function fakeClient(opts: {upload?: FileUploadUrlResponse; download?: FileDownloadUrlResponse; rpc?: Record<string, (request: any) => unknown>} = {}) {
    const uploads: {request: FileUploadUrlRequest; meta?: unknown}[] = [];
    const downloads: {request: FileDownloadUrlRequest; meta?: unknown}[] = [];
    const client = {
        async requestUpload(request: FileUploadUrlRequest, options: {meta?: unknown}) {
            uploads.push({request, meta: options.meta});
            return {response: opts.upload ?? {data: {oneofKind: "upload", upload: {id: 42n, url: `${baseUrl}/upload?sig=x`, urlExpiresAt: 0n}}}};
        },
        async requestDownload(request: FileDownloadUrlRequest, options: {meta?: unknown}) {
            downloads.push({request, meta: options.meta});
            return {response: opts.download ?? {data: {oneofKind: "download", download: {url: `${baseUrl}/download?sig=x`, urlExpiresAt: 0n, file: committed}}}};
        },
    };
    const calls: {method: string; request: any; meta?: unknown}[] = [];
    for (const [method, reply] of Object.entries(opts.rpc ?? {})) {
        (client as any)[method] = async (request: unknown, options: {meta?: unknown}) => {
            calls.push({method, request, meta: options.meta});
            return {response: {data: reply(request)}};
        };
    }
    const files = new FileClient(() => ({client: client as never, authorization: "jwt-token"}));
    return {files, uploads, downloads, calls};
}

const scope = {projectId: 7n, executionIdentifier: "exec-9"};

describe("file value", () => {
    it("is built in the Taurus FILE shape", () => {
        expect(buildFileValue(committed)).toEqual({
            id: 42, fileName: "committed.txt", contentType: "text/plain", size: 11, checksum: "sha256:deadbeef",
        });
        expect("expiresAt" in buildFileValue(committed)).toBe(false);
    });

    it("includes expiresAt in epoch ms only when set", () => {
        expect(buildFileValue({...committed, expiresAt: 1_700_000_000_000n}).expiresAt).toBe(1_700_000_000_000);
    });

    it("converts to a struct", () => {
        const struct = buildFileStruct({...committed, expiresAt: 5n});
        expect(toAllowedValue({kind: {oneofKind: "structValue", structValue: struct}})).toMatchObject({
            id: 42, size: 11, fileName: "committed.txt", expiresAt: 5,
        });
    });
});

describe("FileClient.upload", () => {
    it("requests a URL with the scope, then PUTs a buffer without authorization", async () => {
        const {files, uploads} = fakeClient();
        const result = await files.upload({
            fileName: "a.txt", contentType: "text/plain", content: Buffer.from("hello world"),
            ...scope, expiresAt: new Date(1000),
        });
        expect(result).toEqual(committed);
        expect(uploads[0].meta).toEqual({authorization: "jwt-token"});
        expect(uploads[0].request).toMatchObject({
            fileName: "a.txt", contentType: "text/plain", expiresAt: 1000n, projectId: 7n, executionIdentifier: "exec-9",
        });
        const [put] = received;
        expect(put.method).toBe("PUT");
        expect(put.url).toBe("/upload?sig=x");
        expect(put.body.toString()).toBe("hello world");
        expect(put.headers["content-type"]).toBe("text/plain");
        expect(put.headers["content-length"]).toBe("11");
        expect(put.headers.authorization).toBeUndefined();
    });

    it("accepts strings and Uint8Array", async () => {
        const {files} = fakeClient();
        await files.upload({fileName: "a", contentType: "x/y", content: "héllo", ...scope});
        await files.upload({fileName: "a", contentType: "x/y", content: new Uint8Array([1, 2, 3]), ...scope});
        expect(received[0].body.toString()).toBe("héllo");
        expect(received[0].headers["content-length"]).toBe("6");
        expect([...received[1].body]).toEqual([1, 2, 3]);
    });

    it("streams a Readable", async () => {
        const {files} = fakeClient();
        await files.upload({
            fileName: "s", contentType: "application/octet-stream",
            content: Readable.from([Buffer.from("abc"), Buffer.from("def")]), ...scope,
        });
        expect(received[0].body.toString()).toBe("abcdef");
    });

    it("streams an async iterable", async () => {
        const {files} = fakeClient();
        async function* gen() { yield "ab"; yield Buffer.from("cd"); }
        await files.upload({fileName: "s", contentType: "x/y", content: gen(), ...scope});
        expect(received[0].body.toString()).toBe("abcd");
    });

    it.each([1234, "1970-01-01T01:00:01.234+01:00"])("parses upload expiry %s", async expires_at => {
        respond = (_req, res) => res.end(JSON.stringify({...uploadJson, expires_at}));
        const {files} = fakeClient();
        const result = await files.upload({fileName: "a", contentType: "x", content: "d", ...scope});
        expect(result.expiresAt).toBe(1234n);
    });

    it("throws a RuntimeError with status and body on a non-2xx response", async () => {
        respond = (_req, res) => {
            res.statusCode = 404;
            res.end("upload not found");
        };
        const {files} = fakeClient();
        const error = await files.upload({fileName: "a", contentType: "x", content: "d", ...scope}).catch(e => e);
        expect(error).toBeInstanceOf(RuntimeError);
        expect(error.message).toContain("404");
        expect(error.message).toContain("upload not found");
    });

    it("throws a RuntimeError when Aquila reports a failure, without any HTTP call", async () => {
        const {files} = fakeClient({upload: {data: {oneofKind: "failure", failure: {code: "QUOTA", message: "full"} as never}}});
        await expect(files.upload({fileName: "a", contentType: "x", content: "d", ...scope}))
            .rejects.toMatchObject({name: "RuntimeErrorException", code: "QUOTA"});
        expect(received).toHaveLength(0);
    });

    it("requires a context outside a handler", async () => {
        const {files} = fakeClient();
        await expect(files.upload({fileName: "a", contentType: "x", content: Buffer.alloc(0)}))
            .rejects.toThrow(/No execution context/);
    });

    it("uploadValue returns the Taurus-shaped value", async () => {
        const {files} = fakeClient();
        const value = await files.uploadValue({fileName: "lie.bin", contentType: "x/y", content: "d", ...scope});
        expect(value).toEqual({
            id: 42, fileName: "committed.txt", contentType: "text/plain", size: 11, checksum: "sha256:deadbeef",
        });
    });

    it("uploadValue includes expiresAt when the file expires", async () => {
        respond = (_req, res) => res.end(JSON.stringify({...uploadJson, expires_at: 99}));
        const {files} = fakeClient();
        const value = await files.uploadValue({fileName: "a", contentType: "x", content: "d", ...scope});
        expect(value.expiresAt).toBe(99);
    });
});

describe("FileClient.download", () => {
    beforeEach(() => {
        respond = (_req, res) => res.end("hello world");
    });

    it("returns metadata and the content", async () => {
        const {files, downloads} = fakeClient();
        const res = await files.download(42n, {projectId: 3n, executionIdentifier: "ex"});
        expect(res.metadata).toBe(committed);
        expect(res.content.toString()).toBe("hello world");
        expect(downloads[0].request).toMatchObject({id: 42n, projectId: 3n, executionIdentifier: "ex"});
        expect(downloads[0].meta).toEqual({authorization: "jwt-token"});
        expect(received[0]).toMatchObject({method: "GET", url: "/download?sig=x"});
    });

    it("streams the content", async () => {
        const {files} = fakeClient();
        const {metadata, content} = await files.downloadStream(7, {projectId: 1, executionIdentifier: "e"});
        expect(metadata).toBe(committed);
        expect(content).toBeInstanceOf(Readable);
        const chunks: Buffer[] = [];
        for await (const c of content) chunks.push(Buffer.from(c));
        expect(Buffer.concat(chunks).toString()).toBe("hello world");
    });

    it("returns the signed URL without fetching the content", async () => {
        const {files, downloads} = fakeClient();
        const res = await files.downloadUrl(42n, {projectId: 3n, executionIdentifier: "ex"});
        expect(res.url).toMatch(/\/download\?sig=x$/);
        expect(typeof res.expiresAt).toBe("number");
        expect(res.metadata).toBe(committed);
        expect(downloads[0].request).toMatchObject({id: 42n, projectId: 3n, executionIdentifier: "ex"});
        expect(received).toHaveLength(0);
    });

    it("rejects a download URL response without metadata", async () => {
        const {files} = fakeClient({download: {data: {oneofKind: "download", download: {url: "http://x/download", urlExpiresAt: 1n} as never}}});
        await expect(files.downloadUrl(7, {projectId: 1, executionIdentifier: "e"})).rejects.toThrow("no metadata");
    });

    it("throws a RuntimeError on a gRPC failure", async () => {
        const {files} = fakeClient({download: {data: {oneofKind: "failure", failure: {code: "NOT_FOUND", message: "gone"} as never}}});
        await expect(files.download(7, {projectId: 1, executionIdentifier: "e"})).rejects.toBeInstanceOf(RuntimeError);
    });

    it("throws a RuntimeError on an HTTP error", async () => {
        respond = (_req, res) => {
            res.statusCode = 403;
            res.end("expired");
        };
        const {files} = fakeClient();
        await expect(files.download(7, {projectId: 1, executionIdentifier: "e"}))
            .rejects.toMatchObject({message: expect.stringContaining("403")});
    });
});

describe("execution context", () => {
    it("is injected into handlers via action.files", async () => {
        const action = new Action("my_action", "1.0.0", undefined, "me", "icon", "docs", []);
        const {files, uploads} = fakeClient();
        const sent: ActionTransferRequest[] = [];
        (action as unknown as {_stream: unknown})._stream = {
            requests: {send: (r: ActionTransferRequest) => (sent.push(r), Promise.resolve())},
        };
        (action as unknown as {files: FileClient}).files = files;
        action.runtimeFunctions.set("fn", {
            runtimeName: "fn", signature: "(): STRING", parameters: [],
            handler: async () => {
                await new Promise(r => setTimeout(r, 1));
                await action.files.upload({fileName: "f", contentType: "x", content: "data"});
                return "ok";
            },
        } as never);
        handle(action, {executionIdentifier: "exec-1", functionIdentifier: "fn", parameters: [], projectId: 42n});
        await new Promise(r => setTimeout(r, 50));
        expect(uploads[0].request).toMatchObject({projectId: 42n, executionIdentifier: "exec-1"});
    });
});

const folder = {id: 5n, name: "reports", path: "/reports"};
const failureOf = (code: string, category: string, message = "nope") => ({oneofKind: "failure", failure: {code, category, message}});

describe("folder upload options", () => {
    it("sends folderPath and onConflict and returns the path", async () => {
        respond = (_req, res) => res.end(JSON.stringify({...uploadJson, path: "/reports/a.txt"}));
        const {files, uploads} = fakeClient();
        const result = await files.upload({fileName: "a.txt", contentType: "x", content: "d", folderPath: "/reports", onConflict: "replace", ...scope});
        expect(uploads[0].request).toMatchObject({folderPath: "/reports", onConflict: 2});
        expect(result.path).toBe("/reports/a.txt");
    });

    it("defaults to the root and unknown conflict strategy", async () => {
        const {files, uploads} = fakeClient();
        await files.upload({fileName: "a.txt", contentType: "x", content: "d", ...scope});
        expect(uploads[0].request).toMatchObject({folderPath: "", onConflict: 0});
    });

    it("rejects an unknown strategy", async () => {
        const {files} = fakeClient();
        await expect(files.upload({fileName: "a", contentType: "x", content: "d", onConflict: "boom" as never, ...scope})).rejects.toThrow(/onConflict/);
    });
});

describe("FileClient folders", () => {
    it("exposes code and category on failures", async () => {
        const {files} = fakeClient({rpc: {createFolder: () => failureOf("AQ-FILE-0003", "storage_name_taken", "taken")}});
        const error = await files.createFolder("/a", scope).catch(e => e);
        expect(error).toBeInstanceOf(FileRuntimeError);
        expect(error).toBeInstanceOf(RuntimeError);
        expect(error).toMatchObject({code: "AQ-FILE-0003", category: "storage_name_taken"});
    });

    it("stat by path returns a file, by id a folder, or null", async () => {
        const replies = [
            {oneofKind: "stat", stat: {entry: {oneofKind: "file", file: committed}}},
            {oneofKind: "stat", stat: {entry: {oneofKind: "folder", folder}}},
            {oneofKind: "stat", stat: {entry: {oneofKind: undefined}}},
        ];
        const {files, calls} = fakeClient({rpc: {stat: () => replies.shift()}});
        expect(await files.stat("/committed.txt", scope)).toEqual({kind: "file", file: committed});
        expect(await files.stat(42, scope)).toEqual({kind: "folder", folder});
        expect(await files.stat("/nothing", scope)).toBeNull();
        expect(calls[0].request).toMatchObject({projectId: 7n, executionIdentifier: "exec-9", target: {oneofKind: "path", path: "/committed.txt"}});
        expect(calls[1].request.target).toEqual({oneofKind: "fileId", fileId: 42n});
        expect(calls[0].meta).toEqual({authorization: "jwt-token"});
    });

    it("getFile returns null for folders and missing entries", async () => {
        const replies = [
            {oneofKind: "stat", stat: {entry: {oneofKind: "file", file: committed}}},
            {oneofKind: "stat", stat: {entry: {oneofKind: "folder", folder}}},
            {oneofKind: "stat", stat: {entry: {oneofKind: undefined}}},
        ];
        const {files} = fakeClient({rpc: {stat: () => replies.shift()}});
        expect(await files.getFile("/committed.txt", scope)).toBe(committed);
        expect(await files.getFile("/reports", scope)).toBeNull();
        expect(await files.getFile("/x", scope)).toBeNull();
    });

    it("list returns one page", async () => {
        const {files, calls} = fakeClient({rpc: {listFolder: () => ({oneofKind: "listing", listing: {files: [committed], folders: [folder], nextCursor: "c1"}})}});
        const page = await files.list("/", {recursive: true, pattern: "*.txt", limit: 10, ...scope});
        expect(page).toEqual({files: [committed], folders: [folder], nextCursor: "c1"});
        expect(calls[0].request).toMatchObject({path: "/", recursive: true, pattern: "*.txt", limit: 10});
    });

    it("listAll follows cursors", async () => {
        const pages: Record<string, any> = {
            "": {files: [{...committed, id: 1n}], folders: [], nextCursor: "c1"},
            c1: {files: [{...committed, id: 2n}], folders: [], nextCursor: "c2"},
            c2: {files: [{...committed, id: 3n}], folders: []},
        };
        const {files, calls} = fakeClient({rpc: {listFolder: r => ({oneofKind: "listing", listing: pages[r.cursor ?? ""]})}});
        const ids: bigint[] = [];
        for await (const f of files.listAll("/", {recursive: true, ...scope})) ids.push(f.id);
        expect(ids).toEqual([1n, 2n, 3n]);
        expect(calls.map(c => c.request.cursor)).toEqual([undefined, "c1", "c2"]);
        expect(calls[0].request.recursive).toBe(true);
    });

    it("list of a missing folder rejects with the category", async () => {
        const {files} = fakeClient({rpc: {listFolder: () => failureOf("AQ-FILE-0003", "storage_folder_not_found")}});
        await expect(files.list("/nope", scope)).rejects.toMatchObject({category: "storage_folder_not_found"});
    });

    it("createFolder", async () => {
        const {files, calls} = fakeClient({rpc: {createFolder: () => ({oneofKind: "folder", folder})}});
        expect(await files.createFolder("/reports", scope)).toBe(folder);
        expect(calls[0].request).toMatchObject({path: "/reports", projectId: 7n});
    });

    it("move by path and by id", async () => {
        const moved = {...committed, path: "/reports/committed.txt"};
        const {files, calls} = fakeClient({rpc: {moveFile: () => ({oneofKind: "file", file: moved})}});
        expect(await files.move("/committed.txt", "/reports/", {onConflict: "rename", ...scope})).toBe(moved);
        await files.move(42n, "/x.txt", scope);
        expect(calls[0].request).toMatchObject({source: {oneofKind: "path", path: "/committed.txt"}, destinationPath: "/reports/", onConflict: 1});
        expect(calls[1].request).toMatchObject({source: {oneofKind: "fileId", fileId: 42n}, onConflict: 0});
    });

    it("rename moves within the same folder", async () => {
        const nested = {...committed, path: "/reports/2026/a.txt"};
        const {files, calls} = fakeClient({rpc: {
            stat: () => ({oneofKind: "stat", stat: {entry: {oneofKind: "file", file: nested}}}),
            moveFile: () => ({oneofKind: "file", file: {...nested, path: "/reports/2026/b.txt"}}),
        }});
        const result = await files.rename(42n, "b.txt", {onConflict: "fail", ...scope});
        expect(result.path).toBe("/reports/2026/b.txt");
        const move = calls.find(c => c.method === "moveFile")!;
        expect(move.request).toMatchObject({source: {oneofKind: "fileId", fileId: 42n}, destinationPath: "/reports/2026/b.txt", onConflict: 3});
    });

    it("rename of a root file and invalid names", async () => {
        const {files, calls} = fakeClient({rpc: {
            stat: () => ({oneofKind: "stat", stat: {entry: {oneofKind: "file", file: committed}}}),
            moveFile: () => ({oneofKind: "file", file: committed}),
        }});
        await files.rename("/committed.txt", "z.txt", scope);
        expect(calls.find(c => c.method === "moveFile")!.request.destinationPath).toBe("/z.txt");
        await expect(files.rename(1, "a/b", scope)).rejects.toMatchObject({category: "InvalidArgument"});
    });

    it("rename of a missing file fails with storage_object_not_found", async () => {
        const {files} = fakeClient({rpc: {stat: () => ({oneofKind: "stat", stat: {entry: {oneofKind: undefined}}})}});
        await expect(files.rename("/gone", "x", scope)).rejects.toMatchObject({category: "storage_object_not_found"});
    });

    it("copy streams the download into an upload keeping the content type", async () => {
        const source = {...committed, contentType: "image/png", fileName: "pic.png", path: "/pic.png"};
        respond = (req, res) => {
            if (req.method === "GET") return res.end("PNGDATA");
            res.end(JSON.stringify({...uploadJson, id: 99, content_type: "image/png", file_name: "pic.png", path: "/backup/pic.png"}));
        };
        const {files, uploads, downloads} = fakeClient({
            download: {data: {oneofKind: "download", download: {url: `${baseUrl}/download?sig=x`, urlExpiresAt: 0n, file: source}}},
            rpc: {stat: r => r.target.path === "/pic.png"
                ? {oneofKind: "stat", stat: {entry: {oneofKind: "file", file: source}}}
                : {oneofKind: "stat", stat: {entry: {oneofKind: "folder", folder: {id: 1n, name: "backup", path: "/backup"}}}}},
        });
        const copy = await files.copy("/pic.png", "/backup", scope);
        expect(copy.id).toBe(99n);
        expect(downloads[0].request).toMatchObject({id: 42n});
        expect(uploads[0].request).toMatchObject({fileName: "pic.png", contentType: "image/png", folderPath: "/backup", onConflict: 3});
        const put = received.find(r => r.method === "PUT")!;
        expect(put.body.toString()).toBe("PNGDATA");
        expect(put.headers["content-type"]).toBe("image/png");
    });

    it("copy to a new file path and with a trailing slash", async () => {
        respond = (req, res) => req.method === "GET" ? res.end("x") : res.end(JSON.stringify(uploadJson));
        const {files, uploads} = fakeClient({rpc: {stat: r => r.target.path === "/committed.txt"
            ? {oneofKind: "stat", stat: {entry: {oneofKind: "file", file: committed}}}
            : {oneofKind: "stat", stat: {entry: {oneofKind: undefined}}}}});
        await files.copy("/committed.txt", "/a/b/new.txt", {onConflict: "replace", ...scope});
        await files.copy(42n, "/a/", scope).catch(() => undefined);
        expect(uploads[0].request).toMatchObject({fileName: "new.txt", folderPath: "/a/b", onConflict: 2});
    });

    it("copy of a missing file fails", async () => {
        const {files} = fakeClient({rpc: {stat: () => ({oneofKind: "stat", stat: {entry: {oneofKind: undefined}}})}});
        await expect(files.copy("/gone", "/x", scope)).rejects.toMatchObject({category: "storage_object_not_found"});
    });

    it("delete returns the deleted file", async () => {
        const {files, calls} = fakeClient({rpc: {deleteFile: () => ({oneofKind: "file", file: committed})}});
        expect(await files.delete("/committed.txt", scope)).toBe(committed);
        await files.delete(42, scope);
        expect(calls[0].request.target).toEqual({oneofKind: "path", path: "/committed.txt"});
        expect(calls[1].request.target).toEqual({oneofKind: "fileId", fileId: 42n});
    });

    it("moveFolder", async () => {
        const {files, calls} = fakeClient({rpc: {moveFolder: () => ({oneofKind: "folder", folder})}});
        expect(await files.moveFolder("/a", "/reports", scope)).toBe(folder);
        expect(calls[0].request).toMatchObject({path: "/a", destinationPath: "/reports"});
    });

    it("deleteFolder returns counts as numbers", async () => {
        const {files, calls} = fakeClient({rpc: {deleteFolder: () => ({oneofKind: "result", result: {deletedFiles: 3n, deletedFolders: 2n}})}});
        expect(await files.deleteFolder("/a", {recursive: true, ...scope})).toEqual({deletedFiles: 3, deletedFolders: 2});
        expect(calls[0].request).toMatchObject({path: "/a", recursive: true});
    });

    it("deleteFolder of a non-empty folder rejects with the category", async () => {
        const {files} = fakeClient({rpc: {deleteFolder: () => failureOf("AQ-FILE-0003", "storage_folder_not_empty")}});
        await expect(files.deleteFolder("/a", scope)).rejects.toMatchObject({category: "storage_folder_not_empty"});
    });

    it("requires an execution context", async () => {
        const {files} = fakeClient({rpc: {stat: () => undefined}});
        await expect(files.stat("/a")).rejects.toThrow(/No execution context/);
    });
});
