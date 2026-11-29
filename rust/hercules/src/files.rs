//! File upload and download through Aquila's `ActionFileService`.
//!
//! The action asks Aquila for a signed URL over gRPC and transfers the bytes
//! itself over plain HTTP: upload is a single `PUT` of the raw body, download
//! a `GET`. File content never passes through gRPC.

use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt};
use serde::Deserialize;
use tonic::Request;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tucana::aquila::action_file_service_client::ActionFileServiceClient;
use tucana::aquila::{
    FileDownloadUrlRequest, FileDownloadUrlResponse, FileUploadUrlRequest, FileUploadUrlResponse,
    file_download_url_response, file_upload_url_response,
};
use tucana::shared::{Error as WireError, FileMetadata, Struct, value::Kind};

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

/// Parameters of an upload.
#[derive(Debug, Clone, Default)]
pub struct UploadOptions {
    pub file_name: String,
    pub content_type: String,
    /// Expiry in epoch milliseconds; `None` keeps the file forever.
    pub expires_at: Option<i64>,
}

impl UploadOptions {
    pub fn new(file_name: impl Into<String>, content_type: impl Into<String>) -> Self {
        Self {
            file_name: file_name.into(),
            content_type: content_type.into(),
            expires_at: None,
        }
    }

    /// Sets the expiry in epoch milliseconds.
    pub fn expires_at(mut self, epoch_millis: i64) -> Self {
        self.expires_at = Some(epoch_millis);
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
    #[serde(default)]
    expires_at: Option<i64>,
}

fn failure(error: WireError) -> HerculesError {
    HerculesError::runtime(error.code, Some(error.message))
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
    use tucana::aquila::{FileDownloadUrl, FileUploadUrl};

    #[derive(Default)]
    struct MockState {
        upload: Option<FileUploadUrlResponse>,
        download: Option<FileDownloadUrlResponse>,
        upload_requests: Vec<(FileUploadUrlRequest, String)>,
        download_requests: Vec<(FileDownloadUrlRequest, String)>,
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

    const UPLOAD_JSON: &str = r#"{"id":42,"file_name":"committed.txt","content_type":"text/plain","byte_size":11,"checksum":"sha256:deadbeef","expires_at":null}"#;

    fn committed() -> FileMetadata {
        FileMetadata {
            id: 42,
            file_name: "committed.txt".into(),
            content_type: "text/plain".into(),
            byte_size: 11,
            checksum: "sha256:deadbeef".into(),
            expires_at: None,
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
            HerculesError::Runtime { ref code, description: Some(ref d) } if code == "QUOTA_EXCEEDED" && d == "too big"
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
            HerculesError::Runtime { code, description } => {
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
}
