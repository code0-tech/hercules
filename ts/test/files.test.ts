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

const committed: FileInfo = {
    id: 42n,
    fileName: "committed.txt",
    contentType: "text/plain",
    byteSize: 11n,
    checksum: "sha256:deadbeef",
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
    id: 42, file_name: "committed.txt", content_type: "text/plain", byte_size: 11, checksum: "sha256:deadbeef", expires_at: null,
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
function fakeClient(opts: {upload?: FileUploadUrlResponse; download?: FileDownloadUrlResponse} = {}) {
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
    const files = new FileClient(() => ({client: client as never, authorization: "jwt-token"}));
    return {files, uploads, downloads};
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

    it("parses expires_at from the response", async () => {
        respond = (_req, res) => res.end(JSON.stringify({...uploadJson, expires_at: 1234}));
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
