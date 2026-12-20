//! A single account-bound hosted video. No client-controlled URLs, paths or MCP methods.
use crate::HostedFileUploadContext;
use crate::SharedAuthProvider;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientBuilder;
use codex_http_client::HttpClientFactory;
use codex_http_client::HttpResponse;
use codex_http_client::RouteAwareClientPool;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use http::HeaderMap;
use http::HeaderValue;
use http::Method;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::time::Duration;
use uuid::Uuid;

const BASE: &str = "https://chatgpt.com/backend-api";
const MCP: &str = "https://chatgpt.com/backend-api/ps/mcp";
const MAX_REPLY: usize = 24 * 1024 * 1024;
pub const MAX_VIDEO_BYTES: usize = 32 * 1024 * 1024;
pub const FRAME_BUDGET: usize = 16 * 1024 * 1024;

pub(crate) fn allowed_upload(
    id: &str,
    target: &str,
    headers: Option<&HashMap<String, String>>,
) -> bool {
    let Ok(url) = url::Url::parse(target) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    id.len() < 1000
        && id.strip_prefix("file_").is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        && url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.fragment().is_none()
        && url.path() != "/"
        && (host == "chatgpt.com"
            || host.ends_with(".blob.core.windows.net")
            || host.ends_with(".oaiusercontent.com"))
        && headers.is_none_or(|map| {
            map.keys().all(|name| {
                let name = name.to_ascii_lowercase();
                name.starts_with("x-ms-")
                    || matches!(
                        name.as_str(),
                        "content-type" | "content-md5" | "content-disposition" | "cache-control"
                    )
            })
        })
}

pub struct Viewer {
    mcp_endpoint: String,
    pool: RouteAwareClientPool,
    auth: SharedAuthProvider,
    defaults: HeaderMap,
    source: String,
    session: Option<HeaderValue>,
    protocol: Option<HeaderValue>,
}

/// Fail closed without including remote response bodies, signed URLs or file data in errors.
#[derive(Debug)]
pub struct VideoError;

impl Viewer {
    pub async fn upload(
        factory: HttpClientFactory,
        auth: SharedAuthProvider,
        defaults: HeaderMap,
        data: Vec<u8>,
        model: &str,
    ) -> Result<Self, VideoError> {
        if data.len() > MAX_VIDEO_BYTES || data.len() < 16 || &data[4..8] != b"ftyp" {
            return Err(VideoError);
        }
        // No default credentials or cookie jar on the signed PUT.
        let pool = RouteAwareClientPool::with_builder(
            factory,
            ClientRouteClass::Api,
            HttpClientBuilder::new()
                .without_redirects()
                .without_retries()
                .without_request_logging(),
        );
        let context = HostedFileUploadContext {
            thread_id: None,
            connector_id: "connector_openai_video_tool".into(),
            action_name: "video_view".into(),
            model: model.to_owned(),
        };
        let bytes = Bytes::from(data);
        let file = crate::files::upload_file(
            BASE,
            auth.as_ref(),
            &pool,
            "video.mp4".into(),
            bytes.len() as u64,
            || std::future::ready(Ok(futures::stream::iter([Ok(bytes.clone())]))),
            Some(&context),
            true,
        )
        .await
        .map_err(|_| VideoError)?;
        if file.file_size_bytes != bytes.len() as u64 || file.download_url.is_empty() {
            return Err(VideoError);
        }
        let mut viewer = Self {
            mcp_endpoint: MCP.to_owned(),
            pool,
            auth,
            defaults,
            source: file.uri,
            session: None,
            protocol: None,
        };
        if let Err(error) = viewer.initialize().await {
            viewer.close().await;
            return Err(error);
        }
        Ok(viewer)
    }
    async fn initialize(&mut self) -> Result<(), VideoError> {
        let init = self
            .rpc(json!({
                "jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "clientInfo": {
                        "name": "codex-mcp-client", "title": "Codex",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "capabilities": {}
                }
            }))
            .await?;
        let version = init["protocolVersion"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(VideoError)?;
        self.protocol = Some(HeaderValue::from_str(version).map_err(|_| VideoError)?);
        self.rpc(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        Ok(())
    }
    async fn send(&self, method: Method, body: Option<&Value>) -> Result<HttpResponse, VideoError> {
        let mut headers = self
            .auth
            .apply_auth_headers(self.defaults.clone())
            .await
            .map_err(|_| VideoError)?;
        headers.insert("x-openai-product-sku", HeaderValue::from_static("codex"));
        headers.insert(
            http::header::ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        if let Some(id) = &self.session {
            headers.insert("mcp-session-id", id.clone());
        }
        if let Some(version) = &self.protocol {
            headers.insert("mcp-protocol-version", version.clone());
        }
        let mut req = self
            .pool
            .request(method, self.mcp_endpoint.as_str())
            .headers(headers)
            .timeout(Duration::from_secs(90));
        if let Some(body) = body {
            req = req.json(body);
        }
        let response = req.send().await.map_err(|_| VideoError)?;
        if !response.status().is_success() {
            return Err(VideoError);
        }
        Ok(response)
    }
    async fn rpc(&mut self, body: Value) -> Result<Value, VideoError> {
        let mut response = self.send(Method::POST, Some(&body)).await?;
        if let Some(id) = response.headers().get("mcp-session-id") {
            if self.session.as_ref().is_some_and(|old| old != id) {
                return Err(VideoError);
            }
            self.session = Some(id.clone());
        }
        let Some(id) = body.get("id") else {
            return Ok(Value::Null);
        };
        let mime = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.split(';').next())
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let mut remaining = MAX_REPLY;
        let mut reply: Value = match mime.as_str() {
            "application/json" => {
                let mut data = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(|_| VideoError)? {
                    remaining = remaining.checked_sub(chunk.len()).ok_or(VideoError)?;
                    data.extend_from_slice(&chunk);
                }
                serde_json::from_slice(&data).map_err(|_| VideoError)?
            }
            "text/event-stream" => {
                let bytes = response.bytes_stream().map(move |chunk| {
                    let chunk = chunk.map_err(|_| std::io::Error::other("MCP stream closed"))?;
                    remaining = remaining
                        .checked_sub(chunk.len())
                        .ok_or_else(|| std::io::Error::other("MCP response too large"))?;
                    Ok::<_, std::io::Error>(chunk)
                });
                let mut events = bytes.eventsource();
                loop {
                    let event = events
                        .next()
                        .await
                        .ok_or(VideoError)?
                        .map_err(|_| VideoError)?;
                    let msg: Value = serde_json::from_str(&event.data).map_err(|_| VideoError)?;
                    if msg.get("id") == Some(id) && msg.get("method").is_none() {
                        break msg;
                    }
                }
            }
            _ => return Err(VideoError),
        };
        if reply["jsonrpc"] != "2.0"
            || reply.get("id") != Some(id)
            || reply.get("error").is_some()
            || !reply["result"].is_object()
        {
            return Err(VideoError);
        }
        Ok(reply["result"].take())
    }
    pub async fn view(
        &mut self,
        round: usize,
        start: f64,
        end: f64,
        fps: f64,
        budget: &mut usize,
    ) -> Result<Vec<String>, VideoError> {
        if !(round < 4
            && start >= 0.
            && end > start
            && end <= 36000.
            && (0.01..=60.).contains(&fps)
            && ((end - start) * fps).ceil() <= 12.)
        {
            return Err(VideoError);
        }
        let result = self.rpc(json!({
            "jsonrpc": "2.0", "id": round+1, "method": "tools/call",
            "params": {
                "name": "video_understanding.video_view",
                "_meta": {"_codex_apps": {
                    "resource_uri": "/connector_openai_video_tool/implicit_link::connector_openai_video_tool/video_view",
                    "contains_mcp_source": true,
                    "call_id": format!("call_{}", Uuid::new_v4())
                }},
                "arguments": {
                    "source_ref": self.source, "start": start, "end": end,
                    "fps": fps, "resolution": 360, "modalities": ["frames"]
                }
            }
        })).await?;
        if result.get("isError").is_some_and(|v| v != false) {
            return Err(VideoError);
        }
        let mut frames = Vec::new();
        for block in result["content"].as_array().ok_or(VideoError)? {
            if block["type"] != "image" {
                continue;
            }
            let mime = block["mimeType"].as_str().ok_or(VideoError)?;
            let data = block["data"].as_str().ok_or(VideoError)?;
            if frames.len() >= 12 || data.len() > *budget {
                return Err(VideoError);
            }
            let bytes = STANDARD.decode(data).map_err(|_| VideoError)?;
            let valid = match mime {
                "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
                "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
                _ => false,
            };
            if !valid {
                return Err(VideoError);
            }
            let frame = format!("data:{mime};base64,{data}");
            *budget = budget.checked_sub(frame.len()).ok_or(VideoError)?;
            frames.push(frame);
        }
        if frames.is_empty() {
            return Err(VideoError);
        }
        Ok(frames)
    }
    pub async fn close(&self) {
        if self.session.is_some() {
            let _ =
                tokio::time::timeout(Duration::from_secs(2), self.send(Method::DELETE, None)).await;
        }
    }
}

#[cfg(test)]
#[path = "video_tests.rs"]
mod tests;
