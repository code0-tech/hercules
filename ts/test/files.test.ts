import "reflect-metadata";
import {Readable} from "node:stream";
import {describe, expect, it} from "vitest";
import type {ActionTransferRequest, FileDownloadRequest, FileDownloadResponse, FileUploadRequest, FileUploadResponse} from "@code0-tech/tucana/aquila";
import {toAllowedValue} from "@code0-tech/tucana/helpers";
import {Action} from "../src/action";
import {handle} from "../src/actions/Execution";
import {
    buildFileStruct,
    buildFileValue,
    chunkContent,
    FILE_CHUNK_SIZE,
    FileClient,
    type FileInfo,
} from "../src/files/file-client";
import {RuntimeError} from "../src/types";

const committed: FileInfo = {
    token: "s_so_abc",
    fileName: "committed.txt",
    contentType: "text/plain",
    byteSize: 11n,
    checksum: "sha256:deadbeef",
};

async function collect(gen: AsyncIterable<Uint8Array>): Promise<Buffer[]> {
    const out: Buffer[] = [];
    for await (const c of gen) out.push(Buffer.from(c));
    return out;
}

/** A fake generated client recording uploads and replaying a scripted download. */
function fakeClient(opts: {uploadResponse?: FileUploadResponse; download?: FileDownloadResponse[]} = {}) {
    const uploads: {sent: FileUploadRequest[]; meta?: unknown; completed: boolean}[] = [];
    const downloads: {request: FileDownloadRequest; meta?: unknown}[] = [];
    const client = {
        upload(options: {meta?: unknown}) {
            const rec = {sent: [] as FileUploadRequest[], meta: options.meta, completed: false};
            uploads.push(rec);
            return {
                requests: {
                    send: async (m: FileUploadRequest) => void rec.sent.push(m),
                    complete: async () => void (rec.completed = true),
                },
                response: Promise.resolve(opts.uploadResponse ?? {data: {oneofKind: "file", file: committed}}),
            };
        },
        download(request: FileDownloadRequest, options: {meta?: unknown}) {
            downloads.push({request, meta: options.meta});
            return {
                responses: (async function* () { yield* opts.download ?? []; })(),
            };
        },
    };
    const files = new FileClient(() => ({client: client as never, authorization: "jwt-token"}));
    return {files, uploads, downloads};
}

describe("chunkContent", () => {
    it("splits a buffer into chunks of at most the chunk size", async () => {
        const chunks = await collect(chunkContent(Buffer.alloc(FILE_CHUNK_SIZE * 2 + 5, 1)));
        expect(chunks.map(c => c.length)).toEqual([FILE_CHUNK_SIZE, FILE_CHUNK_SIZE, 5]);
    });

    it("re-chunks stream parts of arbitrary size and preserves bytes", async () => {
        const source = Readable.from([Buffer.from("abc"), Buffer.from("defgh"), Buffer.from("i")]);
        const chunks = await collect(chunkContent(source, 4));
        expect(chunks.map(c => c.toString())).toEqual(["abcd", "efgh", "i"]);
    });

    it("yields nothing for empty content and accepts strings", async () => {
        expect(await collect(chunkContent(Buffer.alloc(0)))).toEqual([]);
        expect((await collect(chunkContent("hey", 2))).map(c => c.toString())).toEqual(["he", "y"]);
    });
});

describe("file value", () => {
    it("is built from the committed metadata as a reference", () => {
        expect(buildFileValue(committed)).toEqual({
            contentType: "text/plain",
            fileName: "committed.txt",
            size: 11n,
            checksum: "sha256:deadbeef",
            valueType: "reference",
            value: "s_so_abc",
        });
    });

    it("converts to a struct", () => {
        const struct = buildFileStruct(committed);
        expect(toAllowedValue({kind: {oneofKind: "structValue", structValue: struct}})).toMatchObject({
            valueType: "reference", value: "s_so_abc", size: 11, fileName: "committed.txt",
        });
    });
});

describe("FileClient.upload", () => {
    it("sends metadata first, then chunks, then completes, with authorization", async () => {
        const {files, uploads} = fakeClient();
        const result = await files.upload({
            fileName: "a.txt", contentType: "text/plain", content: Buffer.alloc(FILE_CHUNK_SIZE + 1),
            projectId: 7n, executionIdentifier: "exec-9", expiresAt: new Date(1000),
        });
        expect(result).toBe(committed);
        const [up] = uploads;
        expect(up.meta).toEqual({authorization: "jwt-token"});
        expect(up.completed).toBe(true);
        expect(up.sent[0].data).toEqual({oneofKind: "metadata", metadata: {
            fileName: "a.txt", contentType: "text/plain", expiresAt: 1000n, projectId: 7n, executionIdentifier: "exec-9",
        }});
        expect(up.sent.slice(1).map(m => m.data.oneofKind === "chunk" ? m.data.chunk.length : -1))
            .toEqual([FILE_CHUNK_SIZE, 1]);
    });

    it("requires a context outside a handler", async () => {
        const {files} = fakeClient();
        await expect(files.upload({fileName: "a", contentType: "x", content: Buffer.alloc(0)}))
            .rejects.toThrow(/No execution context/);
    });

    it("throws a RuntimeError when Aquila reports a failure", async () => {
        const {files} = fakeClient({uploadResponse: {data: {oneofKind: "failure", failure: {code: "QUOTA", message: "full"} as never}}});
        await expect(files.upload({fileName: "a", contentType: "x", content: "d", projectId: 1, executionIdentifier: "e"}))
            .rejects.toMatchObject({name: "RuntimeErrorException", code: "QUOTA"});
    });

    it("uploadValue returns the value built from the committed metadata", async () => {
        const {files} = fakeClient();
        const value = await files.uploadValue({fileName: "lie.bin", contentType: "x/y", content: "d", projectId: 1, executionIdentifier: "e"});
        expect(value.fileName).toBe("committed.txt");
        expect(value.value).toBe("s_so_abc");
    });
});

describe("FileClient.download", () => {
    const meta: FileDownloadResponse = {data: {oneofKind: "metadata", metadata: committed}};
    const chunk = (s: string): FileDownloadResponse => ({data: {oneofKind: "chunk", chunk: Buffer.from(s)}});

    it("returns metadata and the concatenated content", async () => {
        const {files, downloads} = fakeClient({download: [meta, chunk("hello "), chunk("world")]});
        const res = await files.download("s_so_abc", {projectId: 3n, executionIdentifier: "ex"});
        expect(res.metadata).toBe(committed);
        expect(res.content.toString()).toBe("hello world");
        expect(downloads[0].request).toMatchObject({token: "s_so_abc", projectId: 3n, executionIdentifier: "ex"});
        expect(downloads[0].meta).toEqual({authorization: "jwt-token"});
    });

    it("streams chunks", async () => {
        const {files} = fakeClient({download: [meta, chunk("a"), chunk("b")]});
        const {content} = await files.downloadStream("t", {projectId: 1, executionIdentifier: "e"});
        expect((await collect(content)).map(String)).toEqual(["a", "b"]);
    });

    it("throws a RuntimeError on a failure message", async () => {
        const failure: FileDownloadResponse = {data: {oneofKind: "failure", failure: {code: "NOT_FOUND", message: "gone"} as never}};
        const {files} = fakeClient({download: [failure]});
        await expect(files.download("t", {projectId: 1, executionIdentifier: "e"})).rejects.toBeInstanceOf(RuntimeError);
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
        await new Promise(r => setTimeout(r, 20));
        expect(uploads[0].sent[0].data).toMatchObject({metadata: {projectId: 42n, executionIdentifier: "exec-1"}});
    });
});
