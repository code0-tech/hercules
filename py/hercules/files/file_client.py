"""Upload and download files through Aquila (port of ``src/files/file-client.ts``).

Actions ask Aquila's ``ActionFileService`` for a signed URL and transfer the bytes
themselves over plain HTTP; file content never passes through gRPC. HTTP uses the
standard library (``http.client``) on worker threads so the event loop never blocks.
"""
from __future__ import annotations

import asyncio
import http.client
import json
import urllib.parse
from dataclasses import dataclass
from datetime import datetime
from typing import (
    Any,
    AsyncIterable,
    AsyncIterator,
    Callable,
    Dict,
    Iterable,
    Iterator,
    Optional,
    Tuple,
    Union,
)

from hercules._tucana.helpers import construct_value
from hercules.internal.execution_context import execution_scope
from hercules.types import RuntimeError
from tucana.generated.aquila import file_pb2
from tucana.generated.shared import file_pb2 as shared_file_pb2
from tucana.generated.shared import struct_pb2

#: A committed file, as reported by Aquila.
FileInfo = shared_file_pb2.FileMetadata

#: Flow value of a file, in the shape of Taurus' FILE type: a reference to a stored
#: object, never its content. ``expiresAt`` (epoch ms) is omitted when it never expires.
FileValue = Dict[str, Any]

_CHUNK_SIZE = 64 * 1024

SyncChunks = Iterable[Union[bytes, str]]
FileContent = Union[bytes, bytearray, memoryview, str, SyncChunks, AsyncIterable[Union[bytes, str]], Any]
"""bytes-like, ``str``, a binary file-like object (has ``read``), or a (sync or async)
iterable of ``bytes``/``str`` chunks."""


@dataclass
class FileClientConnection:
    """What a :class:`FileClient` needs for a call: a stub and a fresh ``authorization`` value."""

    stub: Any  # ActionFileServiceStub (grpc.aio)
    authorization: str


@dataclass
class FileDownload:
    metadata: FileInfo
    content: bytes


@dataclass
class FileDownloadUrl:
    """A signed download URL, without the bytes behind it."""

    url: str
    #: Epoch milliseconds after which the URL is rejected.
    expires_at: int
    metadata: FileInfo


def build_file_value(file: FileInfo) -> FileValue:
    """Build the flow value for a committed file.

    Every field comes from the metadata Aquila returned, never from what the caller declared.
    """
    value: FileValue = {
        "id": int(file.id),
        "fileName": file.file_name,
        "contentType": file.content_type,
        "size": int(file.byte_size),
        "checksum": file.checksum,
    }
    if file.HasField("expires_at"):
        value["expiresAt"] = int(file.expires_at)
    return value


def build_file_struct(file: FileInfo) -> struct_pb2.Struct:
    """Same as :func:`build_file_value`, as a Tucana ``Struct``."""
    value = construct_value(build_file_value(file))
    if value.WhichOneof("kind") != "struct_value":
        raise Exception("File value did not convert to a struct")
    return value.struct_value


def _to_expires_at(expires_at: Union[datetime, int]) -> int:
    if isinstance(expires_at, datetime):
        return int(expires_at.timestamp() * 1000)
    return int(expires_at)


def _failure(error) -> RuntimeError:
    return RuntimeError(error.code, error.message)


def _http_error(action: str, status: int, body: bytes) -> RuntimeError:
    text = body.decode("utf-8", errors="replace")
    return RuntimeError(
        "FILE_TRANSFER_FAILED",
        f"{action} failed with HTTP {status}" + (f": {text}" if text else ""),
    )


def _transfer_error(action: str, err: BaseException) -> RuntimeError:
    return RuntimeError("FILE_TRANSFER_FAILED", f"{action} failed: {err}")


def _connect(url: str) -> Tuple[http.client.HTTPConnection, str]:
    parts = urllib.parse.urlsplit(url)
    if parts.scheme not in ("http", "https") or not parts.hostname:
        raise ValueError(f"Unsupported file URL: {url!r}")
    cls = http.client.HTTPSConnection if parts.scheme == "https" else http.client.HTTPConnection
    conn = cls(parts.hostname, parts.port, timeout=300)
    target = parts.path or "/"
    if parts.query:
        target += "?" + parts.query
    return conn, target


def _encode(chunk: Union[bytes, str, bytearray, memoryview]) -> bytes:
    return chunk.encode() if isinstance(chunk, str) else bytes(chunk)


def _sync_chunks(content: Any, loop: asyncio.AbstractEventLoop) -> Iterator[bytes]:
    """Chunks of ``content`` as a sync iterator, safe to drive from a worker thread."""
    if hasattr(content, "read"):
        while True:
            chunk = content.read(_CHUNK_SIZE)
            if not chunk:
                return
            yield _encode(chunk)
    elif hasattr(content, "__aiter__"):
        iterator = content.__aiter__()
        while True:
            try:
                chunk = asyncio.run_coroutine_threadsafe(iterator.__anext__(), loop).result()
            except StopAsyncIteration:
                return
            yield _encode(chunk)
    else:
        for chunk in content:
            yield _encode(chunk)


def _put(url: str, content_type: str, body: Union[bytes, Iterator[bytes]]) -> Dict[str, Any]:
    """Blocking HTTP PUT. No authorization header: the signed URL is the capability."""
    conn, target = _connect(url)
    try:
        headers = {"Content-Type": content_type}
        if isinstance(body, bytes):
            headers["Content-Length"] = str(len(body))
            conn.request("PUT", target, body=body, headers=headers)
        else:
            headers["Transfer-Encoding"] = "chunked"
            conn.request("PUT", target, body=body, headers=headers, encode_chunked=True)
        response = conn.getresponse()
        data = response.read()
        if not 200 <= response.status < 300:
            raise _http_error("File upload", response.status, data)
        return json.loads(data)
    finally:
        conn.close()


def _get(url: str) -> Tuple[http.client.HTTPConnection, http.client.HTTPResponse]:
    """Blocking HTTP GET; returns once the response headers arrived. Caller closes."""
    conn, target = _connect(url)
    try:
        conn.request("GET", target)
        response = conn.getresponse()
        if not 200 <= response.status < 300:
            body = response.read()
            raise _http_error("File download", response.status, body)
        return conn, response
    except BaseException:
        conn.close()
        raise


def _optional_int(value: Any) -> Optional[int]:
    return None if value is None else int(value)


class FileClient:
    """Uploads and downloads files.

    Inside a function handler the project and execution are taken from the running
    execution. Outside one (e.g. an event handler) pass ``project_id`` and
    ``execution_identifier`` explicitly.
    """

    def __init__(self, connect: Callable[[], FileClientConnection]) -> None:
        self._connect = connect

    @staticmethod
    def _resolve_scope(
        project_id: Optional[int], execution_identifier: Optional[str]
    ) -> Tuple[int, str]:
        current = execution_scope.get()
        pid = project_id if project_id is not None else (current.project_id if current else None)
        eid = (
            execution_identifier
            if execution_identifier is not None
            else (current.execution_identifier if current else None)
        )
        if pid is None or eid is None:
            raise Exception(
                "No execution context: call this inside a function handler or pass "
                "project_id and execution_identifier"
            )
        return int(pid), eid

    async def upload(
        self,
        file_name: str,
        content_type: str,
        content: FileContent,
        *,
        expires_at: Optional[Union[datetime, int]] = None,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FileInfo:
        """Upload a file and return the committed metadata.

        ``content`` may be bytes, ``str``, a binary file-like object or a (sync or
        async) iterable of chunks; everything except bytes/``str`` is streamed with
        chunked transfer encoding, so large files never have to fit in memory.
        ``expires_at`` is a ``datetime`` or epoch milliseconds.

        Raises :class:`~hercules.types.RuntimeError` if Aquila or the upload refuses it.
        """
        pid, eid = self._resolve_scope(project_id, execution_identifier)
        connection = self._connect()
        request = file_pb2.FileUploadUrlRequest(
            file_name=file_name,
            content_type=content_type,
            project_id=pid,
            execution_identifier=eid,
        )
        if expires_at is not None:
            request.expires_at = _to_expires_at(expires_at)
        response = await connection.stub.RequestUpload(
            request, metadata=(("authorization", connection.authorization),)
        )
        which = response.WhichOneof("data")
        if which == "failure":
            raise _failure(response.failure)
        if which != "upload":
            raise Exception("Received file upload response with no result")

        loop = asyncio.get_running_loop()
        if isinstance(content, (str, bytes, bytearray, memoryview)):
            body: Union[bytes, Iterator[bytes]] = _encode(content)
        else:
            body = _sync_chunks(content, loop)
        try:
            data = await asyncio.to_thread(_put, response.upload.url, content_type, body)
        except RuntimeError:
            raise
        except (OSError, http.client.HTTPException, ValueError) as err:
            raise _transfer_error("File upload", err) from err

        try:
            file = shared_file_pb2.FileMetadata(
                id=int(data["id"]),
                file_name=data["file_name"],
                content_type=data["content_type"],
                byte_size=int(data["byte_size"]),
                checksum=data["checksum"],
            )
            expires = _optional_int(data.get("expires_at"))
        except (KeyError, TypeError, ValueError) as err:
            raise RuntimeError(
                "FILE_TRANSFER_FAILED", f"File upload returned invalid metadata: {err!r}"
            ) from err
        if expires is not None:
            file.expires_at = expires
        return file

    async def upload_value(self, *args: Any, **kwargs: Any) -> FileValue:
        """Upload a file and return the flow value referencing it, ready to return from a handler.

        Takes the same arguments as :meth:`upload`.
        """
        return build_file_value(await self.upload(*args, **kwargs))

    async def download_url(
        self,
        id: int,
        *,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FileDownloadUrl:
        """Ask Aquila for a signed download URL, expiry and metadata, without fetching the bytes."""
        pid, eid = self._resolve_scope(project_id, execution_identifier)
        connection = self._connect()
        response = await connection.stub.RequestDownload(
            file_pb2.FileDownloadUrlRequest(
                id=int(id), project_id=pid, execution_identifier=eid
            ),
            metadata=(("authorization", connection.authorization),),
        )
        which = response.WhichOneof("data")
        if which == "failure":
            raise _failure(response.failure)
        if which != "download":
            raise Exception("Received file download response with no result")
        download = response.download
        if not download.HasField("file"):
            raise Exception("File download response has no metadata")
        return FileDownloadUrl(
            url=download.url, expires_at=int(download.url_expires_at), metadata=download.file
        )

    async def download_stream(
        self,
        id: int,
        *,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> Tuple[FileInfo, AsyncIterator[bytes]]:
        """Start a download and return ``(metadata, chunks)`` once the response headers arrived.

        ``chunks`` is an async iterator of ``bytes``; iterate it to completion (or
        ``aclose()`` it) to release the connection. ``id`` is the ``id`` of a file flow value.
        """
        info = await self.download_url(
            id, project_id=project_id, execution_identifier=execution_identifier
        )
        try:
            conn, response = await asyncio.to_thread(_get, info.url)
        except RuntimeError:
            raise
        except (OSError, http.client.HTTPException, ValueError) as err:
            raise _transfer_error("File download", err) from err

        async def chunks() -> AsyncIterator[bytes]:
            try:
                while True:
                    chunk = await asyncio.to_thread(response.read, _CHUNK_SIZE)
                    if not chunk:
                        return
                    yield chunk
            except (OSError, http.client.HTTPException) as err:
                raise _transfer_error("File download", err) from err
            finally:
                conn.close()

        return info.metadata, chunks()

    async def download(
        self,
        id: int,
        *,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FileDownload:
        """Download a whole file into memory. Use :meth:`download_stream` for large files."""
        metadata, chunks = await self.download_stream(
            id, project_id=project_id, execution_identifier=execution_identifier
        )
        parts = [chunk async for chunk in chunks]
        return FileDownload(metadata=metadata, content=b"".join(parts))
