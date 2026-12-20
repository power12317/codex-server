use super::*;
use crate::AuthProvider;
use codex_http_client::OutboundProxyPolicy;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

struct FixtureAuth;
impl AuthProvider for FixtureAuth {
    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), crate::AuthError> {
        headers.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer local-test"),
        );
        headers.insert("chatgpt-account-id", HeaderValue::from_static("worker-a"));
        Ok(())
    }
}
fn viewer(server: &MockServer) -> Viewer {
    Viewer {
        mcp_endpoint: format!("{}/ps/mcp", server.uri()),
        pool: RouteAwareClientPool::with_builder(
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
            ClientRouteClass::Api,
            HttpClientBuilder::new()
                .without_redirects()
                .without_retries()
                .without_request_logging(),
        ),
        auth: Arc::new(FixtureAuth),
        defaults: HeaderMap::new(),
        source: "sediment://file_bound".to_owned(),
        session: None,
        protocol: None,
    }
}

#[test]
fn cpa_video_signed_upload_reservation_scope() {
    let url = "https://example.blob.core.windows.net/upload/file_1?sig=fixture";
    assert!(allowed_upload("file_1", url, None));
    for invalid in [
        "http://example.blob.core.windows.net/f",
        "https://chatgpt.com.invalid/f",
        "https://example.oaiusercontent.com:8443/f",
        "https://user@chatgpt.com/f",
        "https://chatgpt.com/f#fragment",
    ] {
        assert!(!allowed_upload("file_1", invalid, None));
    }
    assert!(!allowed_upload("../file_2", url, None));
    for name in [
        "Authorization",
        "COOKIE",
        "ChatGPT-Account-ID",
        "host",
        "proxy-authorization",
        "transfer-encoding",
    ] {
        assert!(!allowed_upload(
            "file_1",
            url,
            Some(&HashMap::from([(name.to_owned(), "x".into())]))
        ));
    }
}

#[tokio::test]
async fn cpa_video_apps_session_is_bound_to_worker_and_uploaded_reference() {
    let server = MockServer::start().await;
    let post = || {
        Mock::given(method("POST"))
            .and(path("/ps/mcp"))
            .and(header("authorization", "Bearer local-test"))
            .and(header("chatgpt-account-id", "worker-a"))
            .and(header("x-openai-product-sku", "codex"))
    };
    post()
        .and(body_partial_json(json!({"method":"initialize","id":0})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("mcp-session-id", "session-a")
                .set_body_json(
                    json!({"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18"}}),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    post()
        .and(header("mcp-session-id", "session-a"))
        .and(body_partial_json(
            json!({"method":"notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&server)
        .await;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/aYQAAAAASUVORK5CYII=";
    let payload = json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"image","mimeType":"image/png","data":png}]}});
    post().and(header("mcp-session-id","session-a")).and(header("mcp-protocol-version","2025-06-18"))
        .and(body_partial_json(json!({"method":"tools/call","params":{"name":"video_understanding.video_view","arguments":{
            "source_ref":"sediment://file_bound","start":0.0,"end":2.0,"fps":2.0,"resolution":360,"modalities":["frames"]
        }}}))).respond_with(ResponseTemplate::new(200).set_body_raw(format!(": ping\n\ndata: {payload}\n\n"),"text/event-stream"))
        .expect(1).mount(&server).await;
    Mock::given(method("DELETE"))
        .and(header("mcp-session-id", "session-a"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let mut remote = viewer(&server);
    remote.initialize().await.unwrap();
    let mut budget = FRAME_BUDGET;
    let frames = remote.view(0, 0.0, 2.0, 2.0, &mut budget).await.unwrap();
    assert_eq!(frames, vec![format!("data:image/png;base64,{png}")]);
    assert_eq!(budget + frames[0].len(), FRAME_BUDGET);
    remote.close().await;
}

#[tokio::test]
async fn cpa_video_limits_and_errors_do_not_trigger_request_replay() {
    let server = MockServer::start().await;
    let mut remote = viewer(&server);
    let mut budget = FRAME_BUDGET;
    for (round, start, end, fps) in [
        (4, 0., 1., 1.),
        (0, -1., 1., 1.),
        (0, 0., 13., 1.),
        (0, 0., 1., 61.),
    ] {
        assert!(
            remote
                .view(round, start, end, fps, &mut budget)
                .await
                .is_err()
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    assert!(remote.view(0, 0., 1., 1., &mut budget).await.is_err());
}

#[tokio::test]
async fn cpa_video_requires_valid_mcp_id_and_frame_bytes() {
    for payload in [
        json!({"jsonrpc":"2.0","id":2,"result":{"content":[]}}),
        json!({"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[]}}),
        json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"not frames"}]}}),
        json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"image","mimeType":"image/png","data":"ZmFrZQ=="}]}}),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(payload))
            .expect(1)
            .mount(&server)
            .await;
        let mut budget = FRAME_BUDGET;
        assert!(
            viewer(&server)
                .view(0, 0., 1., 1., &mut budget)
                .await
                .is_err()
        );
    }
}
