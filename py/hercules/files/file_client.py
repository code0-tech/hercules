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
from dataclasses import dataclass, field
from datetime import datetime
from enum import Enum
from typing import (
    Any,
    AsyncIterable,
    AsyncIterator,
    Callable,
    Dict,
    Iterable,
    Iterator,
    List,
    Literal,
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

#: A folder of a project's file tree (``id``, ``name``, absolute ``path``).
FolderInfo = shared_file_pb2.FolderMetadata

#: A file by database id (``int``) or by absolute path within the project (``str``).
FileTarget = Union[int, str]


class ConflictStrategy(str, Enum):
    """What happens when a file is written where an entry of the same name exists."""

    RENAME = "rename"  # keep both, the new file becomes "report (1).pdf"
    REPLACE = "replace"  # delete the existing file when the write commits
    FAIL = "fail"  # reject


#: A :class:`ConflictStrategy` or its string value (``"rename"``, ``"replace"``, ``"fail"``).
OnConflict = Union[ConflictStrategy, Literal["rename", "replace", "fail"]]

_STRATEGIES = {
    ConflictStrategy.RENAME: shared_file_pb2.FileConflict.RENAME,
    ConflictStrategy.REPLACE: shared_file_pb2.FileConflict.REPLACE,
    ConflictStrategy.FAIL: shared_file_pb2.FileConflict.FAIL,
}


def _strategy(on_conflict: Optional[OnConflict]) -> int:
    """Wire value of ``on_conflict``; ``UNKNOWN`` (the request's documented default) when unset."""
    if on_conflict is None:
        return shared_file_pb2.FileConflict.UNKNOWN
    try:
        return _STRATEGIES[ConflictStrategy(on_conflict)]
    except ValueError:
        raise ValueError(
            f"Invalid on_conflict {on_conflict!r}: expected 'rename', 'replace' or 'fail'"
        ) from None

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
class FileStat:
    """What :meth:`FileClient.stat` found: a file or a folder."""

    kind: Literal["file", "folder"]
    file: Optional[FileInfo] = None
    folder: Optional[FolderInfo] = None


@dataclass
class FileListing:
    """One page of :meth:`FileClient.list`."""

    files: List[FileInfo] = field(default_factory=list)
    #: Only filled on the first page.
    folders: List[FolderInfo] = field(default_factory=list)
    #: Pass as ``cursor`` to fetch the next page; ``None`` on the last one.
    next_cursor: Optional[str] = None


@dataclass
class FolderDeleteResult:
    deleted_files: int
    deleted_folders: int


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
    # ``category`` carries the Sagittarius code (e.g. "storage_name_taken") of a rejected call.
    return RuntimeError(error.code, error.message, error.category or None)


def _target(request: Any, target: FileTarget) -> None:
    """Set the id-or-path oneof of ``request`` (``file_id`` / ``path``)."""
    if isinstance(target, bool):
        raise TypeError("target must be a file id (int) or a path (str)")
    if isinstance(target, int):
        request.file_id = target
    elif isinstance(target, str):
        request.path = target
    else:
        raise TypeError("target must be a file id (int) or a path (str)")


def _split_path(path: str) -> Tuple[str, str]:
    """``"/a/b/c.txt"`` -> ``("/a/b", "c.txt")``; a trailing ``/`` gives an empty name."""
    head, _, name = path.rpartition("/")
    return head, name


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


def _upload_expiry(value: Any) -> Optional[int]:
    """Rails uses ISO 8601, older transfer endpoints sent epoch milliseconds."""
    if isinstance(value, str) and not value.isdigit():
        return _to_expires_at(datetime.fromisoformat(value.replace("Z", "+00:00")))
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
        folder_path: Optional[str] = None,
        on_conflict: Optional[OnConflict] = None,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FileInfo:
        """Upload a file and return the committed metadata.

        ``file_name`` may itself be a relative path (``"scans/report.pdf"``); ``folder_path``
        is the base folder (created when missing, project root by default). ``on_conflict``
        (``"rename"`` (default), ``"replace"`` or ``"fail"``) decides what happens when the
        name is taken.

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
            folder_path=folder_path or "",
            on_conflict=_strategy(on_conflict),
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
                path=data.get("path") or "",
            )
            expires = _upload_expiry(data.get("expires_at"))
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

    # -- folders and the file tree ------------------------------------------------------

    async def _rpc(self, method: str, request: Any, expected: str) -> Any:
        """Call ``method`` and return the ``expected`` member of the response's ``data`` oneof."""
        connection = self._connect()
        response = await getattr(connection.stub, method)(
            request, metadata=(("authorization", connection.authorization),)
        )
        which = response.WhichOneof("data")
        if which == "failure":
            raise _failure(response.failure)
        if which != expected:
            raise Exception(f"Received {method} response with no result")
        return getattr(response, which)

    async def stat(
        self,
        target: FileTarget,
        *,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> Optional[FileStat]:
        """Look up a file (by id or path) or a folder (by path).

        Returns ``None`` when nothing exists at the target.
        """
        pid, eid = self._resolve_scope(project_id, execution_identifier)
        request = file_pb2.FileStatRequest(project_id=pid, execution_identifier=eid)
        _target(request, target)
        result = await self._rpc("Stat", request, "stat")
        entry = result.WhichOneof("entry")
        if entry == "file":
            return FileStat(kind="file", file=result.file)
        if entry == "folder":
            return FileStat(kind="folder", folder=result.folder)
        return None

    async def get_file(
        self,
        target: FileTarget,
        *,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> Optional[FileInfo]:
        """Metadata of a file by id or path; ``None`` when it does not exist or is a folder."""
        found = await self.stat(
            target, project_id=project_id, execution_identifier=execution_identifier
        )
        return found.file if found is not None and found.kind == "file" else None

    async def list(
        self,
        path: str = "/",
        *,
        recursive: bool = False,
        pattern: Optional[str] = None,
        limit: Optional[int] = None,
        cursor: Optional[str] = None,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FileListing:
        """List one page of a folder.

        ``pattern`` is a glob on file names (``*``, ``?``, ``[abc]``); ``limit`` defaults to 100
        (max 1000). Pass ``next_cursor`` of the result as ``cursor`` for the next page. Listing a
        missing folder raises (category ``storage_folder_not_found``).
        """
        pid, eid = self._resolve_scope(project_id, execution_identifier)
        request = file_pb2.FolderListRequest(
            project_id=pid,
            execution_identifier=eid,
            path=path,
            recursive=recursive,
            pattern=pattern or "",
            limit=limit or 0,
        )
        if cursor is not None:
            request.cursor = cursor
        listing = await self._rpc("ListFolder", request, "listing")
        return FileListing(
            files=list(listing.files),
            folders=list(listing.folders),
            next_cursor=listing.next_cursor if listing.HasField("next_cursor") else None,
        )

    async def list_all(
        self,
        path: str = "/",
        *,
        recursive: bool = False,
        pattern: Optional[str] = None,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> AsyncIterator[FileInfo]:
        """Async generator over all files of a folder, fetching page after page."""
        cursor: Optional[str] = None
        while True:
            page = await self.list(
                path,
                recursive=recursive,
                pattern=pattern,
                cursor=cursor,
                project_id=project_id,
                execution_identifier=execution_identifier,
            )
            for file in page.files:
                yield file
            if page.next_cursor is None:
                return
            cursor = page.next_cursor

    async def create_folder(
        self,
        path: str,
        *,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FolderInfo:
        """Create a folder with all missing parents (like ``mkdir -p``; idempotent)."""
        pid, eid = self._resolve_scope(project_id, execution_identifier)
        return await self._rpc(
            "CreateFolder",
            file_pb2.FolderCreateRequest(project_id=pid, execution_identifier=eid, path=path),
            "folder",
        )

    async def move(
        self,
        target: FileTarget,
        destination_path: str,
        *,
        on_conflict: Optional[OnConflict] = None,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FileInfo:
        """Move and/or rename a file; its id never changes.

        An existing folder or a trailing ``/`` moves the file into that folder keeping its name,
        anything else is the new full path. Missing folders are created. ``on_conflict``
        defaults to ``"fail"``.
        """
        pid, eid = self._resolve_scope(project_id, execution_identifier)
        request = file_pb2.FileMoveRequest(
            project_id=pid,
            execution_identifier=eid,
            destination_path=destination_path,
            on_conflict=_strategy(on_conflict),
        )
        _target(request, target)
        return await self._rpc("MoveFile", request, "file")

    async def rename(
        self,
        target: FileTarget,
        new_name: str,
        *,
        on_conflict: Optional[OnConflict] = None,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FileInfo:
        """Rename a file within its folder."""
        if not new_name or "/" in new_name:
            raise ValueError("new_name must be a plain file name without '/'")
        scope = dict(project_id=project_id, execution_identifier=execution_identifier)
        file = await self._require_file(target, **scope)
        folder, _ = _split_path(file.path)
        return await self.move(
            file.id, f"{folder}/{new_name}", on_conflict=on_conflict, **scope
        )

    async def _require_file(self, target: FileTarget, **scope: Any) -> FileInfo:
        file = await self.get_file(target, **scope)
        if file is None:
            raise RuntimeError("storage_object_not_found", f"No file found at {target!r}")
        return file

    async def copy(
        self,
        target: FileTarget,
        destination_path: str,
        *,
        on_conflict: Optional[OnConflict] = None,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FileInfo:
        """Copy a file and return the NEW file's metadata.

        The content is streamed through the client (download, then upload), so large files need
        not fit in memory; the content type is kept. ``destination_path`` follows the rules of
        :meth:`move`. ``on_conflict`` defaults to ``"fail"``.
        """
        scope = dict(project_id=project_id, execution_identifier=execution_identifier)
        source = await self._require_file(target, **scope)
        folder_path, file_name = _split_path(destination_path)
        into_folder = destination_path in ("", "/") or destination_path.endswith("/")
        if not into_folder:
            existing = await self.stat(destination_path, **scope)
            into_folder = existing is not None and existing.kind == "folder"
        if into_folder:
            folder_path, file_name = destination_path, source.file_name
        _, chunks = await self.download_stream(source.id, **scope)
        return await self.upload(
            file_name,
            source.content_type,
            chunks,
            folder_path=folder_path or "/",
            on_conflict=on_conflict or ConflictStrategy.FAIL,
            **scope,
        )

    async def delete(
        self,
        target: FileTarget,
        *,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FileInfo:
        """Delete a file by id or path and return its metadata."""
        pid, eid = self._resolve_scope(project_id, execution_identifier)
        request = file_pb2.FileDeleteRequest(project_id=pid, execution_identifier=eid)
        _target(request, target)
        return await self._rpc("DeleteFile", request, "file")

    async def move_folder(
        self,
        path: str,
        destination_path: str,
        *,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FolderInfo:
        """Move and/or rename a folder with everything inside it (same rules as :meth:`move`)."""
        pid, eid = self._resolve_scope(project_id, execution_identifier)
        return await self._rpc(
            "MoveFolder",
            file_pb2.FolderMoveRequest(
                project_id=pid,
                execution_identifier=eid,
                path=path,
                destination_path=destination_path,
            ),
            "folder",
        )

    async def delete_folder(
        self,
        path: str,
        *,
        recursive: bool = False,
        project_id: Optional[int] = None,
        execution_identifier: Optional[str] = None,
    ) -> FolderDeleteResult:
        """Delete a folder. Without ``recursive`` only an empty folder is deleted."""
        pid, eid = self._resolve_scope(project_id, execution_identifier)
        result = await self._rpc(
            "DeleteFolder",
            file_pb2.FolderDeleteRequest(
                project_id=pid, execution_identifier=eid, path=path, recursive=recursive
            ),
            "result",
        )
        return FolderDeleteResult(
            deleted_files=int(result.deleted_files), deleted_folders=int(result.deleted_folders)
        )
