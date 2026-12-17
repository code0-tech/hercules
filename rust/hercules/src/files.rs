//! File upload, download and the project's folder tree through Aquila's
//! `ActionFileService`.
//!
//! The action asks Aquila for a signed URL over gRPC and transfers the bytes
//! itself over plain HTTP: upload is a single `PUT` of the raw body, download
//! a `GET`. File content never passes through gRPC. Listing, moving, deleting
//! and folder management are plain gRPC calls on the metadata.
//!
//! Every project has one tree of folders and files. Files are addressed by id
//! (stable across renames and moves) or by absolute path (`/exports/a.pdf`);
//! folders by path. Failures a call was rejected for carry a machine-readable
//! [`HerculesError::category`], e.g. `storage_name_taken`.

use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt};
use serde::Deserialize;
use tonic::Request;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tucana::aquila::action_file_service_client::ActionFileServiceClient;
use tucana::aquila::{
    FileDeleteRequest, FileDeleteResponse, FileDownloadUrlRequest, FileDownloadUrlResponse,
    FileMoveRequest, FileMoveResponse, FileStatRequest, FileStatResponse, FileUploadUrlRequest,
    FileUploadUrlResponse, FolderCreateRequest, FolderCreateResponse, FolderDeleteRequest,
    FolderDeleteResponse, FolderListRequest, FolderListResponse, FolderMoveRequest,
    FolderMoveResponse, file_delete_request, file_delete_response, file_download_url_response,
    file_move_request, file_move_response, file_stat, file_stat_request, file_stat_response,
    file_upload_url_response, folder_create_response, folder_delete_response, folder_list_response,
    folder_move_response,
};
use tucana::shared::{
    Error as WireError, FileMetadata, FolderListing, FolderMetadata, Struct, file_conflict,
    value::Kind,
};

/// A file as Aquila reports it, including its absolute `path`.
pub type FileInfo = FileMetadata;
/// A folder of the project's tree: `id`, `name` and absolute `path`.
pub type FolderInfo = FolderMetadata;
/// What [`FileClient::delete_folder`] removed (`deleted_files`, `deleted_folders`).
pub use tucana::aquila::FolderDeleteResult;

use crate::auth::build_logon_token;
use crate::error::{HerculesError, Result};
use crate::value::construct_value;

/// Error code used when the HTTP transfer to or from the signed URL fails.
pub const FILE_TRANSFER_FAILED: &str = "FILE_TRANSFER_FAILED";

/// The project and execution a file call is made on behalf of.
///
/// Inside a function handler use [`crate::FunctionContext::files`], which fills
/// this in; elsewhere (e.g. an event handler) pass it to
/// [`FileClient::with_scope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileScope {
    pub project_id: i64,
    pub execution_identifier: String,
}

/// What happens when a file is written where an entry of the same name exists.
/// A folder of that name is never replaced; that is always an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictStrategy {
    /// Keep both; the new file becomes e.g. `report (1).pdf`.
    Rename,
    /// Delete the existing file when the write commits.
    Replace,
    /// Reject the call (`storage_name_taken`).
    Fail,
}

impl ConflictStrategy {
    fn wire(self) -> i32 {
        match self {
            Self::Rename => file_conflict::Strategy::Rename,
            Self::Replace => file_conflict::Strategy::Replace,
            Self::Fail => file_conflict::Strategy::Fail,
        }
        .into()
    }
}

fn wire_strategy(strategy: Option<ConflictStrategy>) -> i32 {
    strategy.map_or(
        file_conflict::Strategy::Unknown.into(),
        ConflictStrategy::wire,
    )
}

/// A file by database id or by absolute path. `i64`, `&str` and `String` convert into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTarget {
    Id(i64),
    Path(String),
}

impl From<i64> for FileTarget {
    fn from(id: i64) -> Self {
        Self::Id(id)
    }
}

impl From<&str> for FileTarget {
    fn from(path: &str) -> Self {
        Self::Path(path.to_string())
    }
}

impl From<String> for FileTarget {
    fn from(path: String) -> Self {
        Self::Path(path)
    }
}

impl From<&String> for FileTarget {
    fn from(path: &String) -> Self {
        Self::Path(path.clone())
    }
}

/// What [`FileClient::stat`] found at a target.
#[derive(Debug, Clone, PartialEq)]
pub enum StatEntry {
    File(FileInfo),
    Folder(FolderInfo),
}

/// Filters and paging of [`FileClient::list`] / [`FileClient::list_all`].
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    /// Also list everything in subfolders.
    pub recursive: bool,
    /// Glob on file names (`*`, `?`, `[abc]`); folders are not filtered.
    pub pattern: Option<String>,
    /// Files per page; `None` uses Aquila's default (100, at most 1000).
    pub limit: Option<i32>,
    /// `next_cursor` of the previous page. Only [`FileClient::list`] and the
    /// start of [`FileClient::list_all`] look at it.
    pub cursor: Option<String>,
}

impl ListOptions {
    pub fn recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    pub fn pattern(mut self, pattern: impl Into<String>) -> Self {
        self.pattern = Some(pattern.into());
        self
    }

    pub fn limit(mut self, limit: i32) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }
}

/// Parameters of an upload.
#[derive(Debug, Clone, Default)]
pub struct UploadOptions {
    /// May itself be a relative path (`scans/report.pdf`), resolved against `folder_path`.
    pub file_name: String,
    pub content_type: String,
    /// Expiry in epoch milliseconds; `None` keeps the file forever.
    pub expires_at: Option<i64>,
    /// Base folder, created when missing; `None` is the project root.
    pub folder_path: Option<String>,
    /// What to do when the name is taken; `None` lets Aquila default to [`ConflictStrategy::Rename`].
    pub on_conflict: Option<ConflictStrategy>,
}

impl UploadOptions {
    pub fn new(file_name: impl Into<String>, content_type: impl Into<String>) -> Self {
        Self {
            file_name: file_name.into(),
            content_type: content_type.into(),
            expires_at: None,
            folder_path: None,
            on_conflict: None,
        }
    }

    /// Sets the expiry in epoch milliseconds.
    pub fn expires_at(mut self, epoch_millis: i64) -> Self {
        self.expires_at = Some(epoch_millis);
        self
    }

    /// Uploads into this folder (created when missing).
    pub fn folder_path(mut self, folder_path: impl Into<String>) -> Self {
        self.folder_path = Some(folder_path.into());
        self
    }

    /// Decides what happens when the name is already taken.
    pub fn on_conflict(mut self, strategy: ConflictStrategy) -> Self {
        self.on_conflict = Some(strategy);
        self
    }
}

/// A signed download URL together with the file's metadata. Fetch it with a
/// plain HTTP `GET` — no authorization header.
#[derive(Debug, Clone)]
pub struct DownloadUrl {
    pub url: String,
    /// Epoch milliseconds after which the URL is rejected.
    pub expires_at: i64,
    pub metadata: FileMetadata,
}

/// What [`FileClient`] needs to reach Aquila; created once per connection.
#[derive(Clone)]
pub(crate) struct FileTransport {
    pub channel: Channel,
    pub auth_token: String,
    pub identifier: String,
}

/// Uploads and downloads files. Obtain one from [`crate::Connected::files`] or,
/// inside a handler, [`crate::FunctionContext::files`].
#[derive(Clone)]
pub struct FileClient {
    transport: Option<FileTransport>,
    scope: Option<FileScope>,
    http: reqwest::Client,
}

impl std::fmt::Debug for FileClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileClient")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct UploadResponseBody {
    id: i64,
    file_name: String,
    content_type: String,
    byte_size: i64,
    checksum: String,
    #[serde(default, deserialize_with = "upload_expiry")]
    expires_at: Option<i64>,
    #[serde(default)]
    path: String,
}

// Rails returns ISO 8601, older transfer endpoints returned epoch milliseconds.
fn upload_expiry<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<i64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Expiry {
        Millis(i64),
        Timestamp(String),
    }
    match Option::<Expiry>::deserialize(input)? {
        None => Ok(None),
        Some(Expiry::Millis(value)) => Ok(Some(value)),
        Some(Expiry::Timestamp(value)) => chrono::DateTime::parse_from_rfc3339(&value)
            .map(|date| Some(date.timestamp_millis()))
            .map_err(serde::de::Error::custom),
    }
}

fn failure(error: WireError) -> HerculesError {
    // `category` is the Sagittarius code of a rejected call (e.g. `storage_name_taken`).
    let category = Some(error.category).filter(|c| !c.is_empty());
    HerculesError::runtime(error.code, Some(error.message)).with_category(category)
}

fn no_result(what: &str) -> HerculesError {
    HerculesError::Other(format!("received {what} response with no result"))
}

/// Splits `/a/b/c.txt` into `("/a/b", "c.txt")`; `a.txt` into `("", "a.txt")`.
fn split_path(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn transfer_failed(message: String) -> HerculesError {
    HerculesError::runtime(FILE_TRANSFER_FAILED, Some(message))
}

async fn http_error(action: &str, response: reqwest::Response) -> HerculesError {
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let suffix = if text.is_empty() {
        String::new()
    } else {
        format!(": {text}")
    };
    transfer_failed(format!("{action} failed with HTTP {status}{suffix}"))
}

fn request_error(action: &str, err: reqwest::Error) -> HerculesError {
    transfer_failed(format!("{action} failed: {err}"))
}

impl FileClient {
    pub(crate) fn new(transport: Option<FileTransport>, scope: Option<FileScope>) -> Self {
        Self {
            transport,
            scope,
            http: reqwest::Client::new(),
        }
    }

    /// A client whose calls run on behalf of `scope`.
    pub fn with_scope(&self, scope: FileScope) -> Self {
        Self {
            transport: self.transport.clone(),
            scope: Some(scope),
            http: self.http.clone(),
        }
    }

    fn scope(&self) -> Result<&FileScope> {
        self.scope.as_ref().ok_or_else(|| {
            HerculesError::Other(
                "no execution context: use FunctionContext::files() inside a function handler or \
                 FileClient::with_scope"
                    .to_string(),
            )
        })
    }

    /// Opens the gRPC client with a fresh logon token (they expire after a few minutes).
    fn grpc(
        &self,
    ) -> Result<(
        ActionFileServiceClient<Channel>,
        MetadataValue<tonic::metadata::Ascii>,
    )> {
        let transport = self
            .transport
            .as_ref()
            .ok_or_else(|| HerculesError::Other("not connected".to_string()))?;
        let token = build_logon_token(&transport.auth_token, &transport.identifier)?
            .parse()
            .map_err(|_| {
                HerculesError::Other("logon JWT is not valid gRPC metadata".to_string())
            })?;
        Ok((
            ActionFileServiceClient::new(transport.channel.clone()),
            token,
        ))
    }

    fn authorized<T>(message: T, token: MetadataValue<tonic::metadata::Ascii>) -> Request<T> {
        let mut request = Request::new(message);
        request.metadata_mut().insert("authorization", token);
        request
    }

    async fn request_upload_url(&self, options: &UploadOptions) -> Result<String> {
        let scope = self.scope()?;
        let (mut client, token) = self.grpc()?;
        let response: FileUploadUrlResponse = client
            .request_upload(Self::authorized(
                FileUploadUrlRequest {
                    file_name: options.file_name.clone(),
                    content_type: options.content_type.clone(),
                    expires_at: options.expires_at,
                    project_id: scope.project_id,
                    execution_identifier: scope.execution_identifier.clone(),
                    folder_path: options.folder_path.clone().unwrap_or_default(),
                    on_conflict: wire_strategy(options.on_conflict),
                },
                token,
            ))
            .await?
            .into_inner();
        match response.data {
            Some(file_upload_url_response::Data::Upload(upload)) => Ok(upload.url),
            Some(file_upload_url_response::Data::Failure(error)) => Err(failure(error)),
            None => Err(HerculesError::Other(
                "received file upload response with no result".to_string(),
            )),
        }
    }

    async fn put(
        &self,
        url: &str,
        options: &UploadOptions,
        body: reqwest::Body,
        length: Option<u64>,
    ) -> Result<FileMetadata> {
        // No authorization header: the signed URL is the capability.
        let mut request = self
            .http
            .put(url)
            .header(reqwest::header::CONTENT_TYPE, &options.content_type)
            .body(body);
        if let Some(length) = length {
            request = request.header(reqwest::header::CONTENT_LENGTH, length);
        }
        let response = request
            .send()
            .await
            .map_err(|e| request_error("File upload", e))?;
        if !response.status().is_success() {
            return Err(http_error("File upload", response).await);
        }
        let raw = response
            .bytes()
            .await
            .map_err(|e| request_error("File upload", e))?;
        let body: UploadResponseBody = serde_json::from_slice(&raw).map_err(|e| {
            transfer_failed(format!("File upload returned an invalid response: {e}"))
        })?;
        Ok(FileMetadata {
            id: body.id,
            file_name: body.file_name,
            content_type: body.content_type,
            byte_size: body.byte_size,
            checksum: body.checksum,
            expires_at: body.expires_at,
            path: body.path,
        })
    }

    /// Uploads `content` and returns the committed file's metadata.
    pub async fn upload(
        &self,
        options: UploadOptions,
        content: impl Into<Bytes>,
    ) -> Result<FileMetadata> {
        let content: Bytes = content.into();
        let url = self.request_upload_url(&options).await?;
        let length = content.len() as u64;
        self.put(&url, &options, reqwest::Body::from(content), Some(length))
            .await
    }

    /// Uploads a stream of chunks without buffering it in memory.
    /// `content_length` is sent when known; otherwise the body is chunked.
    pub async fn upload_stream<S, B, E>(
        &self,
        options: UploadOptions,
        stream: S,
        content_length: Option<u64>,
    ) -> Result<FileMetadata>
    where
        S: Stream<Item = std::result::Result<B, E>> + Send + 'static,
        B: Into<Bytes> + 'static,
        E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
    {
        let url = self.request_upload_url(&options).await?;
        let body = reqwest::Body::wrap_stream(stream.map_ok(Into::<Bytes>::into));
        self.put(&url, &options, body, content_length).await
    }

    /// Uploads everything an [`tokio::io::AsyncRead`] yields without buffering it in memory.
    pub async fn upload_reader<R>(
        &self,
        options: UploadOptions,
        reader: R,
        content_length: Option<u64>,
    ) -> Result<FileMetadata>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
    {
        self.upload_stream(
            options,
            tokio_util::io::ReaderStream::new(reader),
            content_length,
        )
        .await
    }

    /// Uploads `content` and returns the flow value (a `FILE` struct) referencing it,
    /// ready to return from a handler.
    pub async fn upload_value(
        &self,
        options: UploadOptions,
        content: impl Into<Bytes>,
    ) -> Result<Struct> {
        Ok(build_file_struct(&self.upload(options, content).await?))
    }

    /// Asks Aquila for a signed download URL without fetching the bytes, e.g.
    /// to hand to a third-party service. `id` is the `id` of a file flow value.
    pub async fn download_url(&self, id: i64) -> Result<DownloadUrl> {
        let scope = self.scope()?;
        let (mut client, token) = self.grpc()?;
        let response: FileDownloadUrlResponse = client
            .request_download(Self::authorized(
                FileDownloadUrlRequest {
                    id,
                    project_id: scope.project_id,
                    execution_identifier: scope.execution_identifier.clone(),
                },
                token,
            ))
            .await?
            .into_inner();
        match response.data {
            Some(file_download_url_response::Data::Download(download)) => {
                let metadata = download.file.ok_or_else(|| {
                    HerculesError::Other("file download response has no metadata".to_string())
                })?;
                Ok(DownloadUrl {
                    url: download.url,
                    expires_at: download.url_expires_at,
                    metadata,
                })
            }
            Some(file_download_url_response::Data::Failure(error)) => Err(failure(error)),
            None => Err(HerculesError::Other(
                "received file download response with no result".to_string(),
            )),
        }
    }

    /// Starts a download and returns once the response headers arrived; the
    /// content is a stream, so large files need not fit in memory.
    pub async fn download_stream(
        &self,
        id: i64,
    ) -> Result<(
        FileMetadata,
        impl Stream<Item = Result<Bytes>> + Send + 'static,
    )> {
        let DownloadUrl { url, metadata, .. } = self.download_url(id).await?;
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| request_error("File download", e))?;
        if !response.status().is_success() {
            return Err(http_error("File download", response).await);
        }
        let stream = response
            .bytes_stream()
            .map_err(|e| transfer_failed(format!("File download failed: {e}")));
        Ok((metadata, stream))
    }

    /// Downloads a whole file into memory. Use [`FileClient::download_stream`] for large files.
    pub async fn download(&self, id: i64) -> Result<(FileMetadata, Bytes)> {
        let (metadata, stream) = self.download_stream(id).await?;
        let mut stream = std::pin::pin!(stream);
        let mut buffer = Vec::new();
        while let Some(chunk) = stream.next().await {
            buffer.extend_from_slice(&chunk?);
        }
        Ok((metadata, Bytes::from(buffer)))
    }

    // -- folders and the file tree ------------------------------------------------------

    /// Looks up a file (by id or path) or a folder (by path). `None` when nothing exists there.
    pub async fn stat(&self, target: impl Into<FileTarget>) -> Result<Option<StatEntry>> {
        let scope = self.scope()?;
        let (mut client, token) = self.grpc()?;
        let response: FileStatResponse = client
            .stat(Self::authorized(
                FileStatRequest {
                    project_id: scope.project_id,
                    execution_identifier: scope.execution_identifier.clone(),
                    target: Some(match target.into() {
                        FileTarget::Id(id) => file_stat_request::Target::FileId(id),
                        FileTarget::Path(path) => file_stat_request::Target::Path(path),
                    }),
                },
                token,
            ))
            .await?
            .into_inner();
        match response.data {
            Some(file_stat_response::Data::Stat(stat)) => Ok(match stat.entry {
                Some(file_stat::Entry::File(file)) => Some(StatEntry::File(file)),
                Some(file_stat::Entry::Folder(folder)) => Some(StatEntry::Folder(folder)),
                None => None,
            }),
            Some(file_stat_response::Data::Failure(error)) => Err(failure(error)),
            None => Err(no_result("file stat")),
        }
    }

    /// Metadata of a file by id or path; `None` when it does not exist or is a folder.
    pub async fn get_file(&self, target: impl Into<FileTarget>) -> Result<Option<FileInfo>> {
        Ok(match self.stat(target).await? {
            Some(StatEntry::File(file)) => Some(file),
            _ => None,
        })
    }

    async fn require_file(&self, target: FileTarget) -> Result<FileInfo> {
        self.get_file(target.clone()).await?.ok_or_else(|| {
            HerculesError::runtime(
                "storage_object_not_found",
                Some(format!("no file found at {target:?}")),
            )
        })
    }

    /// Lists one page of a folder: its files (ordered by id) and, on the first
    /// page only, its folders. Pass the result's `next_cursor` back through
    /// [`ListOptions::cursor`] for the next page. A missing folder is an error
    /// (`storage_folder_not_found`).
    pub async fn list(
        &self,
        path: impl Into<String>,
        options: ListOptions,
    ) -> Result<FolderListing> {
        let scope = self.scope()?;
        let (mut client, token) = self.grpc()?;
        let response: FolderListResponse = client
            .list_folder(Self::authorized(
                FolderListRequest {
                    project_id: scope.project_id,
                    execution_identifier: scope.execution_identifier.clone(),
                    path: path.into(),
                    recursive: options.recursive,
                    pattern: options.pattern.unwrap_or_default(),
                    limit: options.limit.unwrap_or(0),
                    cursor: options.cursor,
                },
                token,
            ))
            .await?
            .into_inner();
        match response.data {
            Some(folder_list_response::Data::Listing(listing)) => Ok(listing),
            Some(folder_list_response::Data::Failure(error)) => Err(failure(error)),
            None => Err(no_result("folder list")),
        }
    }

    /// Every file of a folder as a stream that fetches page after page lazily.
    /// `options.limit` is the page size; the folders of the listing are not
    /// part of the stream (use [`FileClient::list`] for them).
    pub fn list_all(
        &self,
        path: impl Into<String>,
        options: ListOptions,
    ) -> impl Stream<Item = Result<FileInfo>> + Send + 'static {
        enum State {
            Page(Option<String>),
            Done,
        }
        let client = self.clone();
        let path = path.into();
        let start = options.cursor.clone();
        futures_util::stream::try_unfold(State::Page(start), move |state| {
            let client = client.clone();
            let path = path.clone();
            let options = options.clone();
            async move {
                let State::Page(cursor) = state else {
                    return Result::<_, HerculesError>::Ok(None);
                };
                let page = client.list(path, ListOptions { cursor, ..options }).await?;
                let next = match page.next_cursor {
                    Some(cursor) => State::Page(Some(cursor)),
                    None => State::Done,
                };
                Ok(Some((
                    futures_util::stream::iter(
                        page.files.into_iter().map(Ok::<FileInfo, HerculesError>),
                    ),
                    next,
                )))
            }
        })
        .try_flatten()
    }

    /// Creates a folder with all missing parents (`mkdir -p`); idempotent.
    pub async fn create_folder(&self, path: impl Into<String>) -> Result<FolderInfo> {
        let scope = self.scope()?;
        let (mut client, token) = self.grpc()?;
        let response: FolderCreateResponse = client
            .create_folder(Self::authorized(
                FolderCreateRequest {
                    project_id: scope.project_id,
                    execution_identifier: scope.execution_identifier.clone(),
                    path: path.into(),
                },
                token,
            ))
            .await?
            .into_inner();
        match response.data {
            Some(folder_create_response::Data::Folder(folder)) => Ok(folder),
            Some(folder_create_response::Data::Failure(error)) => Err(failure(error)),
            None => Err(no_result("folder create")),
        }
    }

    /// Moves and/or renames a file; its id never changes. An existing folder or
    /// a trailing `/` in `destination_path` moves the file into that folder
    /// keeping its name, anything else is the new full path. Missing folders
    /// are created. `on_conflict` defaults to [`ConflictStrategy::Fail`].
    pub async fn move_file(
        &self,
        target: impl Into<FileTarget>,
        destination_path: impl Into<String>,
        on_conflict: Option<ConflictStrategy>,
    ) -> Result<FileInfo> {
        let scope = self.scope()?;
        let (mut client, token) = self.grpc()?;
        let response: FileMoveResponse = client
            .move_file(Self::authorized(
                FileMoveRequest {
                    project_id: scope.project_id,
                    execution_identifier: scope.execution_identifier.clone(),
                    source: Some(match target.into() {
                        FileTarget::Id(id) => file_move_request::Source::FileId(id),
                        FileTarget::Path(path) => file_move_request::Source::Path(path),
                    }),
                    destination_path: destination_path.into(),
                    on_conflict: wire_strategy(on_conflict),
                },
                token,
            ))
            .await?
            .into_inner();
        match response.data {
            Some(file_move_response::Data::File(file)) => Ok(file),
            Some(file_move_response::Data::Failure(error)) => Err(failure(error)),
            None => Err(no_result("file move")),
        }
    }

    /// Renames a file within its folder. `new_name` is a plain name without `/`.
    pub async fn rename(
        &self,
        target: impl Into<FileTarget>,
        new_name: impl AsRef<str>,
        on_conflict: Option<ConflictStrategy>,
    ) -> Result<FileInfo> {
        let new_name = new_name.as_ref();
        if new_name.is_empty() || new_name.contains('/') {
            return Err(HerculesError::Other(
                "new_name must be a plain file name without '/'".to_string(),
            ));
        }
        let file = self.require_file(target.into()).await?;
        let (folder, _) = split_path(&file.path);
        self.move_file(file.id, format!("{folder}/{new_name}"), on_conflict)
            .await
    }

    /// Copies a file and returns the NEW file's metadata. The content is
    /// streamed through the client (download, then upload) so it never has to
    /// fit in memory; the content type is kept. `destination_path` follows the
    /// rules of [`FileClient::move_file`]; `on_conflict` defaults to
    /// [`ConflictStrategy::Fail`].
    pub async fn copy(
        &self,
        target: impl Into<FileTarget>,
        destination_path: impl AsRef<str>,
        on_conflict: Option<ConflictStrategy>,
    ) -> Result<FileInfo> {
        let source = self.require_file(target.into()).await?;
        let destination = destination_path.as_ref();
        let (mut folder, mut name) = split_path(destination);
        let mut into_folder = matches!(destination, "" | "/") || destination.ends_with('/');
        if !into_folder {
            into_folder = matches!(self.stat(destination).await?, Some(StatEntry::Folder(_)));
        }
        if into_folder {
            (folder, name) = (destination, source.file_name.as_str());
        }
        let options = UploadOptions {
            file_name: name.to_string(),
            content_type: source.content_type.clone(),
            expires_at: None,
            folder_path: Some(if folder.is_empty() { "/" } else { folder }.to_string()),
            on_conflict: Some(on_conflict.unwrap_or(ConflictStrategy::Fail)),
        };
        let (_, stream) = self.download_stream(source.id).await?;
        self.upload_stream(options, stream, u64::try_from(source.byte_size).ok())
            .await
    }

    /// Deletes a file by id or path and returns its metadata.
    pub async fn delete(&self, target: impl Into<FileTarget>) -> Result<FileInfo> {
        let scope = self.scope()?;
        let (mut client, token) = self.grpc()?;
        let response: FileDeleteResponse = client
            .delete_file(Self::authorized(
                FileDeleteRequest {
                    project_id: scope.project_id,
                    execution_identifier: scope.execution_identifier.clone(),
                    target: Some(match target.into() {
                        FileTarget::Id(id) => file_delete_request::Target::FileId(id),
                        FileTarget::Path(path) => file_delete_request::Target::Path(path),
                    }),
                },
                token,
            ))
            .await?
            .into_inner();
        match response.data {
            Some(file_delete_response::Data::File(file)) => Ok(file),
            Some(file_delete_response::Data::Failure(error)) => Err(failure(error)),
            None => Err(no_result("file delete")),
        }
    }

    /// Moves and/or renames a folder with everything inside it. Same
    /// destination rules as [`FileClient::move_file`]; fails when the name is
    /// taken or the destination lies inside the folder. The root cannot be moved.
    pub async fn move_folder(
        &self,
        path: impl Into<String>,
        destination_path: impl Into<String>,
    ) -> Result<FolderInfo> {
        let scope = self.scope()?;
        let (mut client, token) = self.grpc()?;
        let response: FolderMoveResponse = client
            .move_folder(Self::authorized(
                FolderMoveRequest {
                    project_id: scope.project_id,
                    execution_identifier: scope.execution_identifier.clone(),
                    path: path.into(),
                    destination_path: destination_path.into(),
                },
                token,
            ))
            .await?
            .into_inner();
        match response.data {
            Some(folder_move_response::Data::Folder(folder)) => Ok(folder),
            Some(folder_move_response::Data::Failure(error)) => Err(failure(error)),
            None => Err(no_result("folder move")),
        }
    }

    /// Deletes a folder. Without `recursive` only an empty folder goes
    /// (`storage_folder_not_empty` otherwise); with it everything below is
    /// deleted too. The root cannot be deleted.
    pub async fn delete_folder(
        &self,
        path: impl Into<String>,
        recursive: bool,
    ) -> Result<FolderDeleteResult> {
        let scope = self.scope()?;
        let (mut client, token) = self.grpc()?;
        let response: FolderDeleteResponse = client
            .delete_folder(Self::authorized(
                FolderDeleteRequest {
                    project_id: scope.project_id,
                    execution_identifier: scope.execution_identifier.clone(),
                    path: path.into(),
                    recursive,
                },
                token,
            ))
            .await?
            .into_inner();
        match response.data {
            Some(folder_delete_response::Data::Result(result)) => Ok(result),
            Some(folder_delete_response::Data::Failure(error)) => Err(failure(error)),
            None => Err(no_result("folder delete")),
        }
    }
}

/// Flow value of a file in the shape of Taurus' `FILE` type — a reference to a
/// stored object, never its content. Every field comes from the metadata the
/// server returned.
pub fn build_file_value(file: &FileMetadata) -> serde_json::Value {
    let mut value = serde_json::json!({
        "id": file.id,
        "fileName": file.file_name,
        "contentType": file.content_type,
        "size": file.byte_size,
        "checksum": file.checksum,
    });
    if let Some(expires_at) = file.expires_at {
        value["expiresAt"] = expires_at.into();
    }
    value
}

/// Same as [`build_file_value`], as a Tucana [`Struct`].
pub fn build_file_struct(file: &FileMetadata) -> Struct {
    match construct_value(&build_file_value(file)).kind {
        Some(Kind::StructValue(s)) => s,
        _ => unreachable!("a JSON object always converts to a struct"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{HeaderMap, Method, StatusCode};
    use axum::response::IntoResponse;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::{Response, Status};
    use tucana::aquila::action_file_service_server::{ActionFileService, ActionFileServiceServer};
    use tucana::aquila::{FileDownloadUrl, FileStat, FileUploadUrl};
    use tucana::shared::file_conflict::Strategy;

    #[derive(Default)]
    struct MockState {
        upload: Option<FileUploadUrlResponse>,
        download: Option<FileDownloadUrlResponse>,
        upload_requests: Vec<(FileUploadUrlRequest, String)>,
        download_requests: Vec<(FileDownloadUrlRequest, String)>,
        // Tree operations: one queued response per call (the last one repeats), plus the requests.
        stat: Vec<FileStatResponse>,
        list: Vec<FolderListResponse>,
        create_folder: Option<FolderCreateResponse>,
        move_file: Option<FileMoveResponse>,
        delete_file: Option<FileDeleteResponse>,
        move_folder: Option<FolderMoveResponse>,
        delete_folder: Option<FolderDeleteResponse>,
        stat_requests: Vec<FileStatRequest>,
        list_requests: Vec<FolderListRequest>,
        create_folder_requests: Vec<FolderCreateRequest>,
        move_file_requests: Vec<FileMoveRequest>,
        delete_file_requests: Vec<FileDeleteRequest>,
        move_folder_requests: Vec<FolderMoveRequest>,
        delete_folder_requests: Vec<FolderDeleteRequest>,
    }

    /// Pops the next queued response; the last one stays and repeats.
    fn next<T: Clone>(queue: &mut Vec<T>) -> T {
        if queue.len() > 1 {
            queue.remove(0)
        } else {
            queue[0].clone()
        }
    }

    #[derive(Clone, Default)]
    struct MockGrpc(Arc<Mutex<MockState>>);

    fn auth(request: &Request<impl Sized>) -> String {
        request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    }

    #[tonic::async_trait]
    impl ActionFileService for MockGrpc {
        async fn request_upload(
            &self,
            request: Request<FileUploadUrlRequest>,
        ) -> std::result::Result<Response<FileUploadUrlResponse>, Status> {
            let token = auth(&request);
            let mut state = self.0.lock().unwrap();
            state.upload_requests.push((request.into_inner(), token));
            Ok(Response::new(state.upload.clone().unwrap()))
        }

        async fn request_download(
            &self,
            request: Request<FileDownloadUrlRequest>,
        ) -> std::result::Result<Response<FileDownloadUrlResponse>, Status> {
            let token = auth(&request);
            let mut state = self.0.lock().unwrap();
            state.download_requests.push((request.into_inner(), token));
            Ok(Response::new(state.download.clone().unwrap()))
        }

        async fn stat(
            &self,
            request: Request<FileStatRequest>,
        ) -> std::result::Result<Response<FileStatResponse>, Status> {
            let mut state = self.0.lock().unwrap();
            state.stat_requests.push(request.into_inner());
            Ok(Response::new(next(&mut state.stat)))
        }

        async fn list_folder(
            &self,
            request: Request<FolderListRequest>,
        ) -> std::result::Result<Response<FolderListResponse>, Status> {
            let mut state = self.0.lock().unwrap();
            state.list_requests.push(request.into_inner());
            Ok(Response::new(next(&mut state.list)))
        }

        async fn create_folder(
            &self,
            request: Request<FolderCreateRequest>,
        ) -> std::result::Result<Response<FolderCreateResponse>, Status> {
            let mut state = self.0.lock().unwrap();
            state.create_folder_requests.push(request.into_inner());
            Ok(Response::new(state.create_folder.clone().unwrap()))
        }

        async fn move_file(
            &self,
            request: Request<FileMoveRequest>,
        ) -> std::result::Result<Response<FileMoveResponse>, Status> {
            let mut state = self.0.lock().unwrap();
            state.move_file_requests.push(request.into_inner());
            Ok(Response::new(state.move_file.clone().unwrap()))
        }

        async fn delete_file(
            &self,
            request: Request<FileDeleteRequest>,
        ) -> std::result::Result<Response<FileDeleteResponse>, Status> {
            let mut state = self.0.lock().unwrap();
            state.delete_file_requests.push(request.into_inner());
            Ok(Response::new(state.delete_file.clone().unwrap()))
        }

        async fn move_folder(
            &self,
            request: Request<FolderMoveRequest>,
        ) -> std::result::Result<Response<FolderMoveResponse>, Status> {
            let mut state = self.0.lock().unwrap();
            state.move_folder_requests.push(request.into_inner());
            Ok(Response::new(state.move_folder.clone().unwrap()))
        }

        async fn delete_folder(
            &self,
            request: Request<FolderDeleteRequest>,
        ) -> std::result::Result<Response<FolderDeleteResponse>, Status> {
            let mut state = self.0.lock().unwrap();
            state.delete_folder_requests.push(request.into_inner());
            Ok(Response::new(state.delete_folder.clone().unwrap()))
        }
    }

    #[derive(Debug, Clone)]
    struct HttpReceived {
        method: Method,
        headers: HeaderMap,
        body: Vec<u8>,
    }

    #[derive(Clone)]
    struct HttpState {
        received: Arc<Mutex<Vec<HttpReceived>>>,
        status: Arc<Mutex<StatusCode>>,
        body: Arc<Mutex<Vec<u8>>>,
    }

    async fn http_handler(
        State(state): State<HttpState>,
        method: Method,
        headers: HeaderMap,
        body: Body,
    ) -> impl IntoResponse {
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        state.received.lock().unwrap().push(HttpReceived {
            method,
            headers,
            body: body.to_vec(),
        });
        (
            *state.status.lock().unwrap(),
            state.body.lock().unwrap().clone(),
        )
    }

    struct Harness {
        grpc: MockGrpc,
        http: HttpState,
        http_url: String,
        client: FileClient,
    }

    const UPLOAD_JSON: &str = r#"{"id":42,"file_name":"committed.txt","content_type":"text/plain","byte_size":11,"checksum":"sha256:deadbeef","expires_at":null,"path":"/committed.txt"}"#;

    #[test]
    fn upload_expiry_accepts_iso_and_epoch_milliseconds() {
        for value in ["1234", r#""1970-01-01T01:00:01.234+01:00""#] {
            let json = UPLOAD_JSON.replace("null", value);
            let body: UploadResponseBody = serde_json::from_str(&json).unwrap();
            assert_eq!(body.expires_at, Some(1234));
        }
    }

    fn committed() -> FileMetadata {
        FileMetadata {
            id: 42,
            file_name: "committed.txt".into(),
            content_type: "text/plain".into(),
            byte_size: 11,
            checksum: "sha256:deadbeef".into(),
            expires_at: None,
            path: "/committed.txt".into(),
        }
    }

    async fn harness() -> Harness {
        let http = HttpState {
            received: Default::default(),
            status: Arc::new(Mutex::new(StatusCode::OK)),
            body: Arc::new(Mutex::new(UPLOAD_JSON.as_bytes().to_vec())),
        };
        let app = Router::new()
            .fallback(http_handler)
            .with_state(http.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let grpc = MockGrpc::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = ActionFileServiceServer::new(grpc.clone());
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap()
        });
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect_lazy();
        let client = FileClient::new(
            Some(FileTransport {
                channel,
                auth_token: "secret".into(),
                identifier: "my-action".into(),
            }),
            Some(FileScope {
                project_id: 7,
                execution_identifier: "exec-1".into(),
            }),
        );
        Harness {
            grpc,
            http,
            http_url,
            client,
        }
    }

    fn upload_ok(url: String) -> FileUploadUrlResponse {
        FileUploadUrlResponse {
            data: Some(file_upload_url_response::Data::Upload(FileUploadUrl {
                id: 42,
                url,
                url_expires_at: 0,
            })),
        }
    }

    fn download_ok(url: String, file: Option<FileMetadata>) -> FileDownloadUrlResponse {
        FileDownloadUrlResponse {
            data: Some(file_download_url_response::Data::Download(
                FileDownloadUrl {
                    url,
                    url_expires_at: 123,
                    file,
                },
            )),
        }
    }

    fn opts() -> UploadOptions {
        UploadOptions::new("committed.txt", "text/plain")
    }

    #[tokio::test]
    async fn upload_puts_bytes_to_signed_url_and_returns_committed_metadata() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().upload = Some(upload_ok(format!("{}/upload?sig=x", h.http_url)));

        let file = h
            .client
            .upload(opts().expires_at(99), "hello world")
            .await
            .unwrap();
        assert_eq!(file, committed());

        let state = h.grpc.0.lock().unwrap();
        let (request, token) = &state.upload_requests[0];
        assert_eq!(request.project_id, 7);
        assert_eq!(request.execution_identifier, "exec-1");
        assert_eq!(request.file_name, "committed.txt");
        assert_eq!(request.expires_at, Some(99));
        assert!(!token.is_empty());

        let received = h.http.received.lock().unwrap();
        assert_eq!(received[0].method, Method::PUT);
        assert_eq!(received[0].body, b"hello world");
        assert_eq!(received[0].headers["content-type"], "text/plain");
        assert!(received[0].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn upload_reader_streams_the_body() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().upload = Some(upload_ok(format!("{}/u", h.http_url)));
        let file = h
            .client
            .upload_reader(opts(), std::io::Cursor::new(b"hello world".to_vec()), None)
            .await
            .unwrap();
        assert_eq!(file.id, 42);
        assert_eq!(h.http.received.lock().unwrap()[0].body, b"hello world");
    }

    #[tokio::test]
    async fn upload_failure_is_mapped_to_runtime_error() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().upload = Some(FileUploadUrlResponse {
            data: Some(file_upload_url_response::Data::Failure(WireError {
                code: "QUOTA_EXCEEDED".into(),
                message: "too big".into(),
                ..Default::default()
            })),
        });
        let err = h.client.upload(opts(), "x").await.unwrap_err();
        assert!(matches!(
            err,
            HerculesError::Runtime { ref code, description: Some(ref d), category: None } if code == "QUOTA_EXCEEDED" && d == "too big"
        ));
        assert!(h.http.received.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn http_error_is_mapped_to_file_transfer_failed() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().upload = Some(upload_ok(format!("{}/u", h.http_url)));
        *h.http.status.lock().unwrap() = StatusCode::FORBIDDEN;
        *h.http.body.lock().unwrap() = b"url expired".to_vec();
        let err = h.client.upload(opts(), "x").await.unwrap_err();
        match err {
            HerculesError::Runtime {
                code, description, ..
            } => {
                assert_eq!(code, FILE_TRANSFER_FAILED);
                let d = description.unwrap();
                assert!(d.contains("HTTP 403") && d.contains("url expired"), "{d}");
            }
            other => panic!("unexpected {other:?}"),
        }

        h.grpc.0.lock().unwrap().download =
            Some(download_ok(format!("{}/d", h.http_url), Some(committed())));
        let err = h.client.download(42).await.unwrap_err();
        assert!(
            matches!(err, HerculesError::Runtime { ref code, .. } if code == FILE_TRANSFER_FAILED)
        );
    }

    #[tokio::test]
    async fn upload_value_has_the_file_struct_shape() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().upload = Some(upload_ok(format!("{}/u", h.http_url)));
        let value = h.client.upload_value(opts(), "hello world").await.unwrap();
        assert_eq!(
            crate::value::to_allowed_value(tucana::shared::Value {
                kind: Some(Kind::StructValue(value))
            }),
            serde_json::json!({
                "id": 42, "fileName": "committed.txt", "contentType": "text/plain",
                "size": 11, "checksum": "sha256:deadbeef"
            })
        );
    }

    #[test]
    fn file_value_includes_expiry_only_when_set() {
        let mut file = committed();
        assert!(build_file_value(&file).get("expiresAt").is_none());
        file.expires_at = Some(1_700_000_000_000);
        assert_eq!(build_file_value(&file)["expiresAt"], 1_700_000_000_000_i64);
        assert_eq!(build_file_struct(&file).fields.len(), 6);
    }

    #[tokio::test]
    async fn download_returns_metadata_and_bytes() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().download = Some(download_ok(
            format!("{}/d?sig=x", h.http_url),
            Some(committed()),
        ));
        *h.http.body.lock().unwrap() = b"hello world".to_vec();

        let (metadata, content) = h.client.download(42).await.unwrap();
        assert_eq!(metadata, committed());
        assert_eq!(&content[..], b"hello world");

        let state = h.grpc.0.lock().unwrap();
        let (request, _) = &state.download_requests[0];
        assert_eq!((request.id, request.project_id), (42, 7));
        assert_eq!(request.execution_identifier, "exec-1");
        assert_eq!(h.http.received.lock().unwrap()[0].method, Method::GET);
    }

    #[tokio::test]
    async fn download_url_does_not_fetch() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().download = Some(download_ok(
            "https://example.test/f".into(),
            Some(committed()),
        ));
        let d = h.client.download_url(42).await.unwrap();
        assert_eq!(d.url, "https://example.test/f");
        assert_eq!(d.expires_at, 123);
        assert_eq!(d.metadata, committed());
        assert!(h.http.received.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn download_failure_is_mapped_to_runtime_error() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().download = Some(FileDownloadUrlResponse {
            data: Some(file_download_url_response::Data::Failure(WireError {
                code: "FILE_NOT_FOUND".into(),
                message: "nope".into(),
                ..Default::default()
            })),
        });
        let err = h.client.download(1).await.unwrap_err();
        assert!(matches!(err, HerculesError::Runtime { ref code, .. } if code == "FILE_NOT_FOUND"));
    }

    #[tokio::test]
    async fn download_without_metadata_is_rejected() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().download = Some(download_ok(format!("{}/d", h.http_url), None));
        let err = h.client.download(1).await.unwrap_err();
        assert!(err.to_string().contains("no metadata"), "{err}");
        assert!(h.http.received.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_scope_is_an_error() {
        let h = harness().await;
        let unscoped = FileClient::new(h.client.transport.clone(), None);
        let err = unscoped.upload(opts(), "x").await.unwrap_err();
        assert!(err.to_string().contains("no execution context"), "{err}");
    }

    // -- folders and the file tree ------------------------------------------------------

    fn folder(path: &str) -> FolderMetadata {
        FolderMetadata {
            id: 5,
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
        }
    }

    fn file_at(id: i64, path: &str) -> FileMetadata {
        FileMetadata {
            id,
            path: path.into(),
            file_name: path.rsplit('/').next().unwrap().into(),
            ..committed()
        }
    }

    fn rejected(category: &str) -> WireError {
        WireError {
            code: "AQ-FILE-0003".into(),
            category: category.into(),
            message: "rejected".into(),
            ..Default::default()
        }
    }

    fn stat_file(file: FileMetadata) -> FileStatResponse {
        FileStatResponse {
            data: Some(file_stat_response::Data::Stat(FileStat {
                entry: Some(file_stat::Entry::File(file)),
            })),
        }
    }

    fn stat_folder(folder: FolderMetadata) -> FileStatResponse {
        FileStatResponse {
            data: Some(file_stat_response::Data::Stat(FileStat {
                entry: Some(file_stat::Entry::Folder(folder)),
            })),
        }
    }

    fn stat_none() -> FileStatResponse {
        FileStatResponse {
            data: Some(file_stat_response::Data::Stat(FileStat { entry: None })),
        }
    }

    fn listing(
        files: Vec<FileMetadata>,
        folders: Vec<FolderMetadata>,
        next_cursor: Option<&str>,
    ) -> FolderListResponse {
        FolderListResponse {
            data: Some(folder_list_response::Data::Listing(FolderListing {
                files,
                folders,
                next_cursor: next_cursor.map(Into::into),
            })),
        }
    }

    #[tokio::test]
    async fn upload_sends_folder_path_and_on_conflict_and_reads_the_path() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().upload = Some(upload_ok(format!("{}/u", h.http_url)));
        let file = h
            .client
            .upload(
                opts()
                    .folder_path("/exports")
                    .on_conflict(ConflictStrategy::Replace),
                "x",
            )
            .await
            .unwrap();
        assert_eq!(file.path, "/committed.txt");
        h.client.upload(opts(), "x").await.unwrap();
        let state = h.grpc.0.lock().unwrap();
        assert_eq!(state.upload_requests[0].0.folder_path, "/exports");
        assert_eq!(state.upload_requests[0].0.on_conflict(), Strategy::Replace);
        assert_eq!(state.upload_requests[1].0.folder_path, "");
        assert_eq!(state.upload_requests[1].0.on_conflict(), Strategy::Unknown);
    }

    #[tokio::test]
    async fn rejection_exposes_code_and_category() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().upload = Some(FileUploadUrlResponse {
            data: Some(file_upload_url_response::Data::Failure(rejected(
                "storage_name_taken",
            ))),
        });
        let err = h
            .client
            .upload(opts().on_conflict(ConflictStrategy::Fail), "x")
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("AQ-FILE-0003"));
        assert_eq!(err.category(), Some("storage_name_taken"));
    }

    #[tokio::test]
    async fn stat_by_id_and_path() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().stat = vec![
            stat_file(committed()),
            stat_folder(folder("/a")),
            stat_none(),
        ];
        assert_eq!(
            h.client.stat(42).await.unwrap(),
            Some(StatEntry::File(committed()))
        );
        assert_eq!(
            h.client.stat("/a").await.unwrap(),
            Some(StatEntry::Folder(folder("/a")))
        );
        assert_eq!(h.client.stat(String::from("/none")).await.unwrap(), None);
        let state = h.grpc.0.lock().unwrap();
        assert_eq!(
            state.stat_requests[0].target,
            Some(file_stat_request::Target::FileId(42))
        );
        assert_eq!(
            state.stat_requests[1].target,
            Some(file_stat_request::Target::Path("/a".into()))
        );
        assert_eq!(state.stat_requests[0].project_id, 7);
        assert_eq!(state.stat_requests[0].execution_identifier, "exec-1");
    }

    #[tokio::test]
    async fn get_file_is_none_for_folders_and_missing() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().stat = vec![
            stat_file(committed()),
            stat_folder(folder("/a")),
            stat_none(),
        ];
        assert_eq!(h.client.get_file(42).await.unwrap(), Some(committed()));
        assert_eq!(h.client.get_file("/a").await.unwrap(), None);
        assert_eq!(h.client.get_file("/b").await.unwrap(), None);
    }

    #[tokio::test]
    async fn list_one_page() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().list =
            vec![listing(vec![committed()], vec![folder("/a/b")], Some("c1"))];
        let page = h
            .client
            .list(
                "/a",
                ListOptions::default()
                    .recursive(true)
                    .pattern("*.txt")
                    .limit(10)
                    .cursor("c0"),
            )
            .await
            .unwrap();
        assert_eq!(page.files, vec![committed()]);
        assert_eq!(page.folders, vec![folder("/a/b")]);
        assert_eq!(page.next_cursor.as_deref(), Some("c1"));
        let state = h.grpc.0.lock().unwrap();
        let request = &state.list_requests[0];
        assert_eq!(request.path, "/a");
        assert!(request.recursive);
        assert_eq!(request.pattern, "*.txt");
        assert_eq!(request.limit, 10);
        assert_eq!(request.cursor.as_deref(), Some("c0"));
    }

    #[tokio::test]
    async fn list_missing_folder_is_an_error() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().list = vec![FolderListResponse {
            data: Some(folder_list_response::Data::Failure(rejected(
                "storage_folder_not_found",
            ))),
        }];
        let err = h
            .client
            .list("/nope", ListOptions::default())
            .await
            .unwrap_err();
        assert_eq!(err.category(), Some("storage_folder_not_found"));
    }

    #[tokio::test]
    async fn list_all_follows_cursors() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().list = vec![
            listing(
                vec![file_at(1, "/x/1"), file_at(2, "/x/2")],
                vec![],
                Some("p2"),
            ),
            listing(vec![file_at(3, "/x/3")], vec![], None),
        ];
        let files: Vec<FileInfo> = h
            .client
            .list_all("/x", ListOptions::default().recursive(true).limit(2))
            .try_collect()
            .await
            .unwrap();
        assert_eq!(
            files.iter().map(|f| f.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let state = h.grpc.0.lock().unwrap();
        assert_eq!(state.list_requests.len(), 2);
        assert_eq!(state.list_requests[0].cursor, None);
        assert_eq!(state.list_requests[1].cursor.as_deref(), Some("p2"));
        assert!(state.list_requests[1].recursive);
        assert_eq!(state.list_requests[1].limit, 2);
    }

    #[tokio::test]
    async fn list_all_surfaces_an_error_mid_stream() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().list = vec![
            listing(vec![file_at(1, "/x/1")], vec![], Some("p2")),
            FolderListResponse {
                data: Some(folder_list_response::Data::Failure(rejected("boom"))),
            },
        ];
        let items: Vec<Result<FileInfo>> = h
            .client
            .list_all("/x", ListOptions::default())
            .collect()
            .await;
        assert_eq!(items.len(), 2);
        assert!(items[0].is_ok());
        assert_eq!(items[1].as_ref().unwrap_err().category(), Some("boom"));
    }

    #[tokio::test]
    async fn create_folder_sends_the_path() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().create_folder = Some(FolderCreateResponse {
            data: Some(folder_create_response::Data::Folder(folder("/a/b"))),
        });
        assert_eq!(
            h.client.create_folder("/a/b").await.unwrap(),
            folder("/a/b")
        );
        let state = h.grpc.0.lock().unwrap();
        assert_eq!(state.create_folder_requests[0].path, "/a/b");
        assert_eq!(state.create_folder_requests[0].project_id, 7);
    }

    #[tokio::test]
    async fn move_file_by_id_and_path_with_conflict_strategy() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().move_file = Some(FileMoveResponse {
            data: Some(file_move_response::Data::File(file_at(42, "/b/x.txt"))),
        });
        let moved = h
            .client
            .move_file(42, "/b/", Some(ConflictStrategy::Rename))
            .await
            .unwrap();
        assert_eq!(moved.path, "/b/x.txt");
        h.client
            .move_file("/a/x.txt", "/b/y.txt", None)
            .await
            .unwrap();
        let state = h.grpc.0.lock().unwrap();
        let first = &state.move_file_requests[0];
        assert_eq!(first.source, Some(file_move_request::Source::FileId(42)));
        assert_eq!(first.destination_path, "/b/");
        assert_eq!(first.on_conflict(), Strategy::Rename);
        let second = &state.move_file_requests[1];
        assert_eq!(
            second.source,
            Some(file_move_request::Source::Path("/a/x.txt".into()))
        );
        assert_eq!(second.on_conflict(), Strategy::Unknown);
    }

    #[tokio::test]
    async fn move_conflict_error_has_category() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().move_file = Some(FileMoveResponse {
            data: Some(file_move_response::Data::Failure(rejected(
                "storage_name_taken",
            ))),
        });
        let err = h.client.move_file(1, "/x", None).await.unwrap_err();
        assert_eq!(err.category(), Some("storage_name_taken"));
    }

    #[tokio::test]
    async fn rename_moves_within_the_same_folder() {
        let h = harness().await;
        {
            let mut state = h.grpc.0.lock().unwrap();
            state.stat = vec![stat_file(file_at(42, "/a/b/old.txt"))];
            state.move_file = Some(FileMoveResponse {
                data: Some(file_move_response::Data::File(file_at(42, "/a/b/new.txt"))),
            });
        }
        let renamed = h
            .client
            .rename("/a/b/old.txt", "new.txt", Some(ConflictStrategy::Fail))
            .await
            .unwrap();
        assert_eq!(renamed.path, "/a/b/new.txt");
        {
            let state = h.grpc.0.lock().unwrap();
            let request = &state.move_file_requests[0];
            assert_eq!(request.source, Some(file_move_request::Source::FileId(42)));
            assert_eq!(request.destination_path, "/a/b/new.txt");
            assert_eq!(request.on_conflict(), Strategy::Fail);
        }

        // A file in the root, then an invalid name, then a missing file.
        h.grpc.0.lock().unwrap().stat = vec![stat_file(file_at(42, "/old.txt"))];
        h.client.rename(42, "new.txt", None).await.unwrap();
        assert_eq!(
            h.grpc.0.lock().unwrap().move_file_requests[1].destination_path,
            "/new.txt"
        );
        assert!(h.client.rename(42, "a/b", None).await.is_err());
        h.grpc.0.lock().unwrap().stat = vec![stat_none()];
        let err = h.client.rename("/nope", "x", None).await.unwrap_err();
        assert_eq!(err.code(), Some("storage_object_not_found"));
    }

    #[tokio::test]
    async fn delete_by_path_and_id() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().delete_file = Some(FileDeleteResponse {
            data: Some(file_delete_response::Data::File(committed())),
        });
        assert_eq!(h.client.delete("/a/x.txt").await.unwrap(), committed());
        h.client.delete(42).await.unwrap();
        let state = h.grpc.0.lock().unwrap();
        assert_eq!(
            state.delete_file_requests[0].target,
            Some(file_delete_request::Target::Path("/a/x.txt".into()))
        );
        assert_eq!(
            state.delete_file_requests[1].target,
            Some(file_delete_request::Target::FileId(42))
        );
    }

    #[tokio::test]
    async fn move_folder_sends_both_paths() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().move_folder = Some(FolderMoveResponse {
            data: Some(folder_move_response::Data::Folder(folder("/b/a"))),
        });
        assert_eq!(
            h.client.move_folder("/a", "/b/").await.unwrap(),
            folder("/b/a")
        );
        let state = h.grpc.0.lock().unwrap();
        assert_eq!(state.move_folder_requests[0].path, "/a");
        assert_eq!(state.move_folder_requests[0].destination_path, "/b/");
    }

    #[tokio::test]
    async fn delete_folder_returns_counts_and_maps_errors() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().delete_folder = Some(FolderDeleteResponse {
            data: Some(folder_delete_response::Data::Result(FolderDeleteResult {
                deleted_files: 3,
                deleted_folders: 2,
            })),
        });
        let result = h.client.delete_folder("/a", true).await.unwrap();
        assert_eq!((result.deleted_files, result.deleted_folders), (3, 2));
        h.client.delete_folder("/a", false).await.unwrap();
        {
            let state = h.grpc.0.lock().unwrap();
            assert!(state.delete_folder_requests[0].recursive);
            assert!(!state.delete_folder_requests[1].recursive);
        }
        h.grpc.0.lock().unwrap().delete_folder = Some(FolderDeleteResponse {
            data: Some(folder_delete_response::Data::Failure(rejected(
                "storage_folder_not_empty",
            ))),
        });
        let err = h.client.delete_folder("/a", false).await.unwrap_err();
        assert_eq!(err.category(), Some("storage_folder_not_empty"));
    }

    #[tokio::test]
    async fn copy_streams_download_into_upload_keeping_the_content_type() {
        let h = harness().await;
        let mut source = file_at(42, "/a/pic.png");
        source.content_type = "image/png".into();
        source.byte_size = UPLOAD_JSON.len() as i64; // the mock serves the upload JSON for GET and PUT
        {
            let mut state = h.grpc.0.lock().unwrap();
            state.stat = vec![stat_file(source.clone()), stat_none()];
            state.download = Some(download_ok(
                format!("{}/d", h.http_url),
                Some(source.clone()),
            ));
            state.upload = Some(upload_ok(format!("{}/u", h.http_url)));
        }
        let copied = h
            .client
            .copy("/a/pic.png", "/b/copy.png", None)
            .await
            .unwrap();
        assert_eq!(copied.id, 42); // parsed from the mock's upload response
        let state = h.grpc.0.lock().unwrap();
        let (upload, _) = &state.upload_requests[0];
        assert_eq!(upload.file_name, "copy.png");
        assert_eq!(upload.folder_path, "/b");
        assert_eq!(upload.content_type, "image/png");
        assert_eq!(upload.on_conflict(), Strategy::Fail);
        assert_eq!(state.download_requests[0].0.id, 42);
        let received = h.http.received.lock().unwrap();
        assert_eq!(received[0].method, Method::GET);
        assert_eq!(received[1].method, Method::PUT);
        assert_eq!(received[1].body, UPLOAD_JSON.as_bytes());
        assert_eq!(received[1].headers["content-type"], "image/png");
    }

    #[tokio::test]
    async fn copy_into_a_folder_keeps_the_name() {
        let h = harness().await;
        let source = file_at(42, "/a/pic.png");
        {
            let mut state = h.grpc.0.lock().unwrap();
            // source, then the destination "/b" turns out to be a folder; a trailing slash needs no stat
            state.stat = vec![
                stat_file(source.clone()),
                stat_folder(folder("/b")),
                stat_file(source.clone()),
            ];
            state.download = Some(download_ok(format!("{}/d", h.http_url), Some(source)));
            state.upload = Some(upload_ok(format!("{}/u", h.http_url)));
        }
        h.client
            .copy(42, "/b", Some(ConflictStrategy::Rename))
            .await
            .unwrap();
        h.client.copy(42, "/c/", None).await.unwrap();
        let state = h.grpc.0.lock().unwrap();
        assert_eq!(state.stat_requests.len(), 3);
        let (first, _) = &state.upload_requests[0];
        assert_eq!(
            (first.file_name.as_str(), first.folder_path.as_str()),
            ("pic.png", "/b")
        );
        assert_eq!(first.on_conflict(), Strategy::Rename);
        let (second, _) = &state.upload_requests[1];
        assert_eq!(
            (second.file_name.as_str(), second.folder_path.as_str()),
            ("pic.png", "/c/")
        );
    }

    #[tokio::test]
    async fn copy_of_a_missing_file_fails_before_transferring() {
        let h = harness().await;
        h.grpc.0.lock().unwrap().stat = vec![stat_none()];
        let err = h.client.copy("/nope", "/x", None).await.unwrap_err();
        assert_eq!(err.code(), Some("storage_object_not_found"));
        assert!(h.grpc.0.lock().unwrap().upload_requests.is_empty());
        assert!(h.http.received.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tree_calls_need_a_scope() {
        let h = harness().await;
        let unscoped = FileClient::new(h.client.transport.clone(), None);
        for err in [
            unscoped.stat(1).await.unwrap_err(),
            unscoped.create_folder("/a").await.unwrap_err(),
            unscoped.delete("/a").await.unwrap_err(),
            unscoped.delete_folder("/a", true).await.unwrap_err(),
        ] {
            assert!(err.to_string().contains("no execution context"), "{err}");
        }
    }
}
