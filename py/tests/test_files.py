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
from hercules.files import FileClient, FileClientConnection, build_file_struct, build_file_value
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
