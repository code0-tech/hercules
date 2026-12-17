"""Port of ``ts/test/files.test.ts``: mock gRPC service + local HTTP server."""
import asyncio
import contextlib
import functools
import http.server
import io
import threading

import grpc
import pytest

from hercules import Action, RuntimeError as HerculesError
from hercules._tucana.helpers import to_allowed_value
from hercules.actions.execution import handle
from hercules.files import (
    ConflictStrategy,
    FileClient,
    FileClientConnection,
    build_file_struct,
    build_file_value,
)
from hercules.internal.jwt import build_logon_token
from tucana.generated.aquila import action_pb2, file_pb2, file_pb2_grpc
from tucana.generated.shared import errors_pb2, file_pb2 as shared_file_pb2


def _committed(**kw):
    return shared_file_pb2.FileMetadata(
        **{"id": 42, "file_name": "committed.txt", "content_type": "text/plain",
           "byte_size": 11, "checksum": "sha256:deadbeef", **kw}
    )


UPLOAD_JSON = (
    b'{"id": 42, "file_name": "committed.txt", "content_type": "text/plain",'
    b' "byte_size": 11, "checksum": "sha256:deadbeef", "expires_at": null}'
)


class HttpState:
    def __init__(self):
        self.received = []
        self.status = 200
        self.body = UPLOAD_JSON


@pytest.fixture
def http_server():
    state = HttpState()

    class Handler(http.server.BaseHTTPRequestHandler):
        def _body(self):
            if self.headers.get("Transfer-Encoding") == "chunked":
                out = b""
                while True:
                    size = int(self.rfile.readline().strip(), 16)
                    if size == 0:
                        self.rfile.readline()
                        return out
                    out += self.rfile.read(size)
                    self.rfile.readline()
            return self.rfile.read(int(self.headers.get("Content-Length", 0)))

        def _handle(self):
            body = self._body()
            state.received.append((self.command, self.path, dict(self.headers), body))
            self.send_response(state.status)
            self.send_header("Content-Length", str(len(state.body)))
            self.end_headers()
            self.wfile.write(state.body)

        do_PUT = do_GET = _handle

        def log_message(self, *a):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    state.base = f"http://127.0.0.1:{server.server_address[1]}"
    yield state
    server.shutdown()
    server.server_close()


class FakeFileService(file_pb2_grpc.ActionFileServiceServicer):
    def __init__(self, base):
        self.base = base
        self.uploads = []
        self.downloads = []
        self.upload_response = None
        self.download_response = None
        self.calls = []  # (rpc name, request) of the tree operations
        self.responses = {}  # rpc name -> response (or a list of responses, one per call)

    async def RequestUpload(self, request, context):
        self.uploads.append((request, dict(context.invocation_metadata())))
        return self.upload_response or file_pb2.FileUploadUrlResponse(
            upload=file_pb2.FileUploadUrl(id=42, url=f"{self.base}/upload?sig=x")
        )

    async def RequestDownload(self, request, context):
        self.downloads.append((request, dict(context.invocation_metadata())))
        return self.download_response or file_pb2.FileDownloadUrlResponse(
            download=file_pb2.FileDownloadUrl(
                url=f"{self.base}/download?sig=x", url_expires_at=123, file=_committed()
            )
        )


def _tree_rpc(name):
    async def rpc(self, request, context):
        self.calls.append((name, request))
        response = self.responses[name]
        return response.pop(0) if isinstance(response, list) else response

    rpc.__name__ = name
    return rpc


for _name in ("Stat", "ListFolder", "CreateFolder", "MoveFile", "DeleteFile", "MoveFolder", "DeleteFolder"):
    setattr(FakeFileService, _name, _tree_rpc(_name))


@contextlib.asynccontextmanager
async def _rig(http_server):
    service = FakeFileService(http_server.base)
    server = grpc.aio.server()
    file_pb2_grpc.add_ActionFileServiceServicer_to_server(service, server)
    port = server.add_insecure_port("127.0.0.1:0")
    await server.start()
    channel = grpc.aio.insecure_channel(f"127.0.0.1:{port}")
    stub = file_pb2_grpc.ActionFileServiceStub(channel)
    files = FileClient(lambda: FileClientConnection(stub=stub, authorization="jwt-token"))
    yield files, service, http_server, channel
    await channel.close()
    await server.stop(0)


def _run(coro):
    try:
        asyncio.run(coro)
    finally:
        # asyncio.run leaves no current loop; other tests use get_event_loop().
        asyncio.set_event_loop(asyncio.new_event_loop())


def async_test(fn):
    """Run an async test on its own event loop, with the ``rig`` argument set up.

    (pytest-asyncio would leave no current event loop behind, which breaks the
    ``asyncio.get_event_loop()`` tests elsewhere in the suite.)
    """

    @functools.wraps(fn)
    def wrapper(http_server):
        async def main():
            async with _rig(http_server) as rig:
                await fn(rig)

        _run(main())

    del wrapper.__wrapped__  # pytest must see (http_server), not (rig)
    return wrapper


SCOPE = dict(project_id=7, execution_identifier="exec-9")


def test_file_value_shape():
    assert build_file_value(_committed()) == {
        "id": 42, "fileName": "committed.txt", "contentType": "text/plain",
        "size": 11, "checksum": "sha256:deadbeef",
    }
    assert build_file_value(_committed(expires_at=1_700_000_000_000))["expiresAt"] == 1_700_000_000_000
    assert build_file_value(_committed(expires_at=0))["expiresAt"] == 0


def test_file_struct():
    from tucana.generated.shared import struct_pb2

    struct = build_file_struct(_committed(expires_at=5))
    value = to_allowed_value(struct_pb2.Value(struct_value=struct))
    assert value["id"] == 42 and value["size"] == 11 and value["expiresAt"] == 5


@async_test
async def test_upload_bytes(rig):
    files, service, http_state, _ = rig
    result = await files.upload("a.txt", "text/plain", b"hello world", expires_at=1000, **SCOPE)
    assert result == _committed()
    request, meta = service.uploads[0]
    assert meta["authorization"] == "jwt-token"
    assert (request.file_name, request.content_type, request.expires_at) == ("a.txt", "text/plain", 1000)
    assert (request.project_id, request.execution_identifier) == (7, "exec-9")
    method, path, headers, body = http_state.received[0]
    assert (method, path, body) == ("PUT", "/upload?sig=x", b"hello world")
    assert headers["Content-Type"] == "text/plain"
    assert headers["Content-Length"] == "11"
    assert "Authorization" not in headers


@async_test
async def test_upload_without_expiry_leaves_it_unset(rig):
    files, service, _, _ = rig
    await files.upload("a", "x/y", "d", **SCOPE)
    assert not service.uploads[0][0].HasField("expires_at")


@async_test
async def test_upload_str_and_datetime(rig):
    from datetime import datetime, timezone

    files, service, http_state, _ = rig
    await files.upload("a", "x/y", "héllo", expires_at=datetime.fromtimestamp(1, timezone.utc), **SCOPE)
    assert http_state.received[0][3] == "héllo".encode()
    assert http_state.received[0][2]["Content-Length"] == "6"
    assert service.uploads[0][0].expires_at == 1000


@async_test
async def test_upload_file_like_streams_chunked(rig):
    files, _, http_state, _ = rig
    await files.upload("s", "application/octet-stream", io.BytesIO(b"abc" * 50_000), **SCOPE)
    _, _, headers, body = http_state.received[0]
    assert headers["Transfer-Encoding"] == "chunked"
    assert body == b"abc" * 50_000


@async_test
async def test_upload_iterables(rig):
    files, _, http_state, _ = rig

    def gen():
        yield "ab"
        yield b"cd"

    async def agen():
        yield b"ef"
        yield "gh"

    await files.upload("s", "x/y", gen(), **SCOPE)
    await files.upload("s", "x/y", agen(), **SCOPE)
    assert http_state.received[0][3] == b"abcd"
    assert http_state.received[1][3] == b"efgh"


@async_test
async def test_upload_parses_expires_at(rig):
    files, _, http_state, _ = rig
    http_state.body = UPLOAD_JSON.replace(b'"expires_at": null', b'"expires_at": 1234')
    assert (await files.upload("a", "x", "d", **SCOPE)).expires_at == 1234
    http_state.body = UPLOAD_JSON.replace(b'null', b'"1970-01-01T01:00:01.234+01:00"')
    assert (await files.upload("a", "x", "d", **SCOPE)).expires_at == 1234


@async_test
async def test_upload_http_error(rig):
    files, _, http_state, _ = rig
    http_state.status, http_state.body = 404, b"upload not found"
    with pytest.raises(HerculesError) as exc:
        await files.upload("a", "x", "d", **SCOPE)
    assert exc.value.code == "FILE_TRANSFER_FAILED"
    assert "404" in str(exc.value) and "upload not found" in str(exc.value)


@async_test
async def test_upload_invalid_metadata(rig):
    files, _, http_state, _ = rig
    http_state.body = b'{"id": 1}'
    with pytest.raises(HerculesError) as exc:
        await files.upload("a", "x", "d", **SCOPE)
    assert exc.value.code == "FILE_TRANSFER_FAILED"


@async_test
async def test_upload_connection_error(rig):
    files, service, _, _ = rig
    service.upload_response = file_pb2.FileUploadUrlResponse(
        upload=file_pb2.FileUploadUrl(id=1, url="http://127.0.0.1:1/x")
    )
    with pytest.raises(HerculesError) as exc:
        await files.upload("a", "x", "d", **SCOPE)
    assert exc.value.code == "FILE_TRANSFER_FAILED"


@async_test
async def test_upload_aquila_failure_makes_no_http_call(rig):
    files, service, http_state, _ = rig
    service.upload_response = file_pb2.FileUploadUrlResponse(
        failure=errors_pb2.Error(code="QUOTA", message="full")
    )
    with pytest.raises(HerculesError) as exc:
        await files.upload("a", "x", "d", **SCOPE)
    assert exc.value.code == "QUOTA" and exc.value.description == "full"
    assert http_state.received == []


@async_test
async def test_upload_empty_response(rig):
    files, service, _, _ = rig
    service.upload_response = file_pb2.FileUploadUrlResponse()
    with pytest.raises(Exception, match="no result"):
        await files.upload("a", "x", "d", **SCOPE)


@async_test
async def test_requires_context_outside_handler(rig):
    files, _, _, _ = rig
    with pytest.raises(Exception, match="No execution context"):
        await files.upload("a", "x", b"")
    with pytest.raises(Exception, match="No execution context"):
        await files.download_url(1)


@async_test
async def test_upload_value(rig):
    files, _, http_state, _ = rig
    value = await files.upload_value("lie.bin", "x/y", "d", **SCOPE)
    assert value == {
        "id": 42, "fileName": "committed.txt", "contentType": "text/plain",
        "size": 11, "checksum": "sha256:deadbeef",
    }
    http_state.body = UPLOAD_JSON.replace(b'"expires_at": null', b'"expires_at": 99')
    assert (await files.upload_value("a", "x", "d", **SCOPE))["expiresAt"] == 99


@async_test
async def test_download(rig):
    files, service, http_state, _ = rig
    http_state.body = b"hello world"
    result = await files.download(42, project_id=3, execution_identifier="ex")
    assert result.metadata == _committed()
    assert result.content == b"hello world"
    request, meta = service.downloads[0]
    assert (request.id, request.project_id, request.execution_identifier) == (42, 3, "ex")
    assert meta["authorization"] == "jwt-token"
    assert http_state.received[0][:2] == ("GET", "/download?sig=x")


@async_test
async def test_download_stream(rig):
    files, _, http_state, _ = rig
    http_state.body = b"x" * 200_000
    metadata, chunks = await files.download_stream(7, project_id=1, execution_identifier="e")
    assert metadata == _committed()
    got = [c async for c in chunks]
    assert len(got) > 1 and b"".join(got) == b"x" * 200_000


@async_test
async def test_download_url_does_not_fetch(rig):
    files, _, http_state, _ = rig
    info = await files.download_url(42, **SCOPE)
    assert info.url == f"{http_state.base}/download?sig=x"
    assert info.expires_at == 123 and info.metadata == _committed()
    assert http_state.received == []


@async_test
async def test_download_failure(rig):
    files, service, _, _ = rig
    service.download_response = file_pb2.FileDownloadUrlResponse(
        failure=errors_pb2.Error(code="NOT_FOUND", message="gone")
    )
    with pytest.raises(HerculesError) as exc:
        await files.download(7, project_id=1, execution_identifier="e")
    assert exc.value.code == "NOT_FOUND"


@async_test
async def test_download_missing_metadata(rig):
    files, service, http_state, _ = rig
    service.download_response = file_pb2.FileDownloadUrlResponse(
        download=file_pb2.FileDownloadUrl(url=f"{http_state.base}/d")
    )
    with pytest.raises(Exception, match="no metadata"):
        await files.download(7, **SCOPE)
    with pytest.raises(Exception, match="no metadata"):
        await files.download_url(7, **SCOPE)
    assert http_state.received == []


@async_test
async def test_download_http_error(rig):
    files, _, http_state, _ = rig
    http_state.status, http_state.body = 403, b"expired"
    with pytest.raises(HerculesError) as exc:
        await files.download(7, **SCOPE)
    assert exc.value.code == "FILE_TRANSFER_FAILED" and "403" in str(exc.value)


@async_test
async def test_action_files_use_execution_scope_and_fresh_token(rig):
    _, service, _, channel = rig
    action = Action("my_action", "1.0.0", None, "me", "icon", "docs", [])
    action._channel = channel
    action._auth_token = "secret"
    sent = []

    async def send(request):
        sent.append(request)

    action.send = send

    class Fn:
        runtime_name = "fn"
        signature = "(): STRING"
        parameters = []

        @staticmethod
        async def handler():
            await asyncio.sleep(0.001)
            await action.files.upload("f", "x", "data")
            return "ok"

    action.runtime_functions.set("fn", Fn)
    handle(action, action_pb2.ActionExecutionRequest(
        execution_identifier="exec-1", function_identifier="fn", project_id=42, parameters=[]
    ))
    for _ in range(100):
        if sent:
            break
        await asyncio.sleep(0.02)
    request, meta = service.uploads[0]
    assert (request.project_id, request.execution_identifier) == (42, "exec-1")
    assert meta["authorization"].count(".") == 2
    assert meta["authorization"].split(".")[0] == build_logon_token("secret", "my_action").split(".")[0]
    assert sent[0].result.node_result.success.raw_value.string_value == "ok"


def test_action_files_not_connected():
    action = Action("a", "1", None, "me", "i", "d", [])
    with pytest.raises(Exception, match="Not connected"):
        _run(action.files.upload("a", "x", b"", **SCOPE))


# -- folders and the file tree ---------------------------------------------------------


def _folder(path="/exports", **kw):
    return shared_file_pb2.FolderMetadata(**{"id": 5, "name": path.rsplit("/", 1)[-1], "path": path, **kw})


def _last(service):
    return service.calls[-1]


@async_test
async def test_upload_folder_path_and_on_conflict(rig):
    files, service, http_state, _ = rig
    http_state.body = UPLOAD_JSON.replace(b'"expires_at"', b'"path": "/exports/committed.txt", "expires_at"')
    result = await files.upload(
        "scans/a.txt", "text/plain", "d", folder_path="/exports", on_conflict="replace", **SCOPE
    )
    assert result.path == "/exports/committed.txt"
    request = service.uploads[0][0]
    assert (request.file_name, request.folder_path) == ("scans/a.txt", "/exports")
    assert request.on_conflict == shared_file_pb2.FileConflict.REPLACE
    await files.upload("a", "x", "d", on_conflict=ConflictStrategy.FAIL, **SCOPE)
    assert service.uploads[1][0].on_conflict == shared_file_pb2.FileConflict.FAIL
    assert service.uploads[1][0].folder_path == ""
    await files.upload("a", "x", "d", **SCOPE)
    assert service.uploads[2][0].on_conflict == shared_file_pb2.FileConflict.UNKNOWN


@async_test
async def test_upload_rejects_invalid_on_conflict(rig):
    files, _, _, _ = rig
    with pytest.raises(ValueError, match="on_conflict"):
        await files.upload("a", "x", "d", on_conflict="overwrite", **SCOPE)


@async_test
async def test_sagittarius_rejection_exposes_code_and_category(rig):
    files, service, _, _ = rig
    service.upload_response = file_pb2.FileUploadUrlResponse(
        failure=errors_pb2.Error(code="AQ-FILE-0003", category="storage_name_taken", message="taken")
    )
    with pytest.raises(HerculesError) as exc:
        await files.upload("a", "x", "d", on_conflict="fail", **SCOPE)
    assert exc.value.code == "AQ-FILE-0003"
    assert exc.value.category == "storage_name_taken"
    assert exc.value.description == "taken"


@async_test
async def test_stat_by_id_and_path(rig):
    files, service, _, _ = rig
    service.responses["Stat"] = [
        file_pb2.FileStatResponse(stat=file_pb2.FileStat(file=_committed(path="/a/committed.txt"))),
        file_pb2.FileStatResponse(stat=file_pb2.FileStat(folder=_folder("/a"))),
        file_pb2.FileStatResponse(stat=file_pb2.FileStat()),
    ]
    by_id = await files.stat(42, **SCOPE)
    assert by_id.kind == "file" and by_id.folder is None and by_id.file.path == "/a/committed.txt"
    request = _last(service)[1]
    assert (request.file_id, request.project_id, request.execution_identifier) == (42, 7, "exec-9")
    by_path = await files.stat("/a", **SCOPE)
    assert by_path.kind == "folder" and by_path.folder == _folder("/a") and by_path.file is None
    assert _last(service)[1].path == "/a" and _last(service)[1].WhichOneof("target") == "path"
    assert await files.stat("/missing", **SCOPE) is None


@async_test
async def test_get_file(rig):
    files, service, _, _ = rig
    service.responses["Stat"] = [
        file_pb2.FileStatResponse(stat=file_pb2.FileStat(file=_committed())),
        file_pb2.FileStatResponse(stat=file_pb2.FileStat(folder=_folder())),
        file_pb2.FileStatResponse(stat=file_pb2.FileStat()),
    ]
    assert await files.get_file(42, **SCOPE) == _committed()
    assert await files.get_file("/exports", **SCOPE) is None
    assert await files.get_file("/nope", **SCOPE) is None


@async_test
async def test_stat_failure_and_bad_target(rig):
    files, service, _, _ = rig
    service.responses["Stat"] = file_pb2.FileStatResponse(
        failure=errors_pb2.Error(code="AQ-FILE-0003", category="invalid_storage_path", message="bad")
    )
    with pytest.raises(HerculesError) as exc:
        await files.stat("a//b", **SCOPE)
    assert exc.value.category == "invalid_storage_path"
    with pytest.raises(TypeError):
        await files.stat(1.5, **SCOPE)


@async_test
async def test_list_one_page(rig):
    files, service, _, _ = rig
    service.responses["ListFolder"] = file_pb2.FolderListResponse(
        listing=shared_file_pb2.FolderListing(
            files=[_committed()], folders=[_folder()], next_cursor="c1"
        )
    )
    page = await files.list("/exports", recursive=True, pattern="*.txt", limit=10, cursor="c0", **SCOPE)
    assert page.files == [_committed()] and page.folders == [_folder()] and page.next_cursor == "c1"
    request = _last(service)[1]
    assert (request.path, request.recursive, request.pattern, request.limit, request.cursor) == (
        "/exports", True, "*.txt", 10, "c0"
    )
    assert (request.project_id, request.execution_identifier) == (7, "exec-9")

    service.responses["ListFolder"] = file_pb2.FolderListResponse(listing=shared_file_pb2.FolderListing())
    page = await files.list(**SCOPE)
    assert page.files == [] and page.next_cursor is None
    assert not _last(service)[1].HasField("cursor") and _last(service)[1].path == "/"


@async_test
async def test_list_missing_folder_error(rig):
    files, service, _, _ = rig
    service.responses["ListFolder"] = file_pb2.FolderListResponse(
        failure=errors_pb2.Error(code="AQ-FILE-0003", category="storage_folder_not_found", message="no")
    )
    with pytest.raises(HerculesError) as exc:
        await files.list("/nope", **SCOPE)
    assert exc.value.category == "storage_folder_not_found"


@async_test
async def test_list_all_follows_cursors(rig):
    files, service, _, _ = rig
    service.responses["ListFolder"] = [
        file_pb2.FolderListResponse(
            listing=shared_file_pb2.FolderListing(files=[_committed(id=1), _committed(id=2)], next_cursor="p2")
        ),
        file_pb2.FolderListResponse(listing=shared_file_pb2.FolderListing(files=[_committed(id=3)])),
    ]
    ids = [f.id async for f in files.list_all("/x", recursive=True, pattern="*", **SCOPE)]
    assert ids == [1, 2, 3]
    first, second = (c[1] for c in service.calls if c[0] == "ListFolder")
    assert not first.HasField("cursor") and second.cursor == "p2"
    assert second.recursive and second.pattern == "*"


@async_test
async def test_create_folder(rig):
    files, service, _, _ = rig
    service.responses["CreateFolder"] = file_pb2.FolderCreateResponse(folder=_folder("/a/b"))
    assert await files.create_folder("/a/b", **SCOPE) == _folder("/a/b")
    request = _last(service)[1]
    assert (request.path, request.project_id, request.execution_identifier) == ("/a/b", 7, "exec-9")


@async_test
async def test_move_and_rename(rig):
    files, service, _, _ = rig
    moved = _committed(path="/archive/committed.txt")
    service.responses["MoveFile"] = file_pb2.FileMoveResponse(file=moved)
    assert await files.move(42, "/archive/", on_conflict="rename", **SCOPE) == moved
    request = _last(service)[1]
    assert (request.file_id, request.destination_path) == (42, "/archive/")
    assert request.on_conflict == shared_file_pb2.FileConflict.RENAME
    await files.move("/a/x.txt", "/b/y.txt", **SCOPE)
    request = _last(service)[1]
    assert request.path == "/a/x.txt" and request.on_conflict == shared_file_pb2.FileConflict.UNKNOWN

    # rename resolves the folder through stat and moves within it
    service.responses["Stat"] = file_pb2.FileStatResponse(
        stat=file_pb2.FileStat(file=_committed(path="/a/b/old.txt"))
    )
    await files.rename("/a/b/old.txt", "new.txt", on_conflict="fail", **SCOPE)
    request = _last(service)[1]
    assert (request.file_id, request.destination_path) == (42, "/a/b/new.txt")
    assert request.on_conflict == shared_file_pb2.FileConflict.FAIL
    with pytest.raises(ValueError):
        await files.rename(42, "a/b.txt", **SCOPE)


@async_test
async def test_rename_file_in_root_and_missing(rig):
    files, service, _, _ = rig
    service.responses["Stat"] = file_pb2.FileStatResponse(
        stat=file_pb2.FileStat(file=_committed(path="/old.txt"))
    )
    service.responses["MoveFile"] = file_pb2.FileMoveResponse(file=_committed())
    await files.rename(42, "new.txt", **SCOPE)
    assert _last(service)[1].destination_path == "/new.txt"

    service.responses["Stat"] = file_pb2.FileStatResponse(stat=file_pb2.FileStat())
    with pytest.raises(HerculesError) as exc:
        await files.rename("/nope", "x", **SCOPE)
    assert exc.value.code == "storage_object_not_found"


@async_test
async def test_move_conflict_error(rig):
    files, service, _, _ = rig
    service.responses["MoveFile"] = file_pb2.FileMoveResponse(
        failure=errors_pb2.Error(code="AQ-FILE-0003", category="storage_name_taken", message="taken")
    )
    with pytest.raises(HerculesError) as exc:
        await files.move(1, "/x", **SCOPE)
    assert exc.value.category == "storage_name_taken"


@async_test
async def test_delete(rig):
    files, service, _, _ = rig
    service.responses["DeleteFile"] = file_pb2.FileDeleteResponse(file=_committed())
    assert await files.delete("/a/x.txt", **SCOPE) == _committed()
    assert _last(service)[1].path == "/a/x.txt"
    await files.delete(42, **SCOPE)
    assert _last(service)[1].file_id == 42


@async_test
async def test_move_folder(rig):
    files, service, _, _ = rig
    service.responses["MoveFolder"] = file_pb2.FolderMoveResponse(folder=_folder("/b/a"))
    assert await files.move_folder("/a", "/b/", **SCOPE) == _folder("/b/a")
    request = _last(service)[1]
    assert (request.path, request.destination_path) == ("/a", "/b/")


@async_test
async def test_delete_folder(rig):
    files, service, _, _ = rig
    service.responses["DeleteFolder"] = file_pb2.FolderDeleteResponse(
        result=file_pb2.FolderDeleteResult(deleted_files=3, deleted_folders=2)
    )
    result = await files.delete_folder("/a", recursive=True, **SCOPE)
    assert (result.deleted_files, result.deleted_folders) == (3, 2)
    assert _last(service)[1].recursive is True
    await files.delete_folder("/a", **SCOPE)
    assert _last(service)[1].recursive is False
    service.responses["DeleteFolder"] = file_pb2.FolderDeleteResponse(
        failure=errors_pb2.Error(code="AQ-FILE-0003", category="storage_folder_not_empty", message="x")
    )
    with pytest.raises(HerculesError) as exc:
        await files.delete_folder("/a", **SCOPE)
    assert exc.value.category == "storage_folder_not_empty"


@async_test
async def test_copy_streams_download_into_upload_keeping_content_type(rig):
    files, service, http_state, _ = rig
    src = _committed(path="/a/committed.txt", content_type="image/png")
    service.responses["Stat"] = [
        file_pb2.FileStatResponse(stat=file_pb2.FileStat(file=src)),  # source
        file_pb2.FileStatResponse(stat=file_pb2.FileStat()),  # destination: nothing there
    ]
    service.download_response = file_pb2.FileDownloadUrlResponse(
        download=file_pb2.FileDownloadUrl(url=f"{http_state.base}/download?sig=x", file=src)
    )
    # the mock serves the same body for GET and PUT: valid upload JSON doubles as the content
    await files.copy("/a/committed.txt", "/b/copy.png", **SCOPE)
    upload, _ = service.uploads[0]
    assert (upload.file_name, upload.folder_path, upload.content_type) == ("copy.png", "/b", "image/png")
    assert upload.on_conflict == shared_file_pb2.FileConflict.FAIL
    assert service.downloads[0][0].id == 42
    methods = [r[0] for r in http_state.received]
    assert methods == ["GET", "PUT"]
    assert http_state.received[1][3] == UPLOAD_JSON
    assert http_state.received[1][2]["Content-Type"] == "image/png"


@async_test
async def test_copy_into_existing_folder_keeps_name(rig):
    files, service, http_state, _ = rig
    src = _committed(path="/a/committed.txt")
    service.responses["Stat"] = [
        file_pb2.FileStatResponse(stat=file_pb2.FileStat(file=src)),
        file_pb2.FileStatResponse(stat=file_pb2.FileStat(folder=_folder("/b"))),
        file_pb2.FileStatResponse(stat=file_pb2.FileStat(file=src)),
    ]
    service.download_response = file_pb2.FileDownloadUrlResponse(
        download=file_pb2.FileDownloadUrl(url=f"{http_state.base}/download?sig=x", file=src)
    )
    await files.copy(42, "/b", on_conflict="rename", **SCOPE)
    upload = service.uploads[0][0]
    assert (upload.file_name, upload.folder_path) == ("committed.txt", "/b")
    assert upload.on_conflict == shared_file_pb2.FileConflict.RENAME
    await files.copy(42, "/c/", **SCOPE)  # trailing slash: no destination stat needed
    upload = service.uploads[1][0]
    assert (upload.file_name, upload.folder_path) == ("committed.txt", "/c/")


@async_test
async def test_copy_missing_source(rig):
    files, service, http_state, _ = rig
    service.responses["Stat"] = file_pb2.FileStatResponse(stat=file_pb2.FileStat())
    with pytest.raises(HerculesError) as exc:
        await files.copy("/nope", "/x", **SCOPE)
    assert exc.value.code == "storage_object_not_found"
    assert service.uploads == [] and http_state.received == []


@async_test
async def test_tree_calls_require_context(rig):
    files, _, _, _ = rig
    for call in (files.stat(1), files.list("/"), files.create_folder("/a"), files.delete(1)):
        with pytest.raises(Exception, match="No execution context"):
            await call
