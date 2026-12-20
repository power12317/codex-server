use super::*;
use crate::cpa_bridge::upstream::NativeObservation;
use axum::http::HeaderMap;
use codex_api::observation::ResponsesObserver;
use codex_core::InferenceObserver;
use codex_http_client::observation::TransportObserver;
use std::sync::Arc;
use tokio::sync::mpsc;

pub(in crate::cpa_bridge) struct Delivery<'a> {
    pub(in crate::cpa_bridge) observation: &'a NativeObservation,
}
impl Delivery<'_> {
    pub(super) async fn send(&self, event: Value) -> BridgeResult<()> {
        self.observation.accepted_event(&event.to_string());
        Ok(())
    }
}

// Only parser-accepted events enter the projection. Native completion remains
// authoritative. There is no body, transport or analytics tee for private rounds.
struct PrivateRound(mpsc::UnboundedSender<String>);
impl InferenceObserver for PrivateRound {}
impl ResponsesObserver for PrivateRound {
    fn accepted_event(&self, payload: &str) {
        let _ = self.0.send(payload.to_owned());
    }
}
impl TransportObserver for PrivateRound {
    fn suppress_request_body(&self) -> bool {
        true
    }
    fn observes_request(&self, _method: &str, _url: &str) -> bool {
        false
    }
    fn request(
        &self,
        _transport: &str,
        _method: &str,
        _url: &str,
        _headers: &HeaderMap,
        _body: &[u8],
    ) {
    }
    fn response(&self, _transport: &str, _status: u16, _headers: &HeaderMap) {}
    fn body(&self, _transport: &str, _bytes: &[u8]) {}
    fn error(&self, _transport: &str, _message: &str) {}
}

pub(super) async fn infer(
    bridge: &CpaBridge,
    session: &InferenceSession,
    owner: &AuthOwner,
    params: &CpaInferenceStartParams,
    stream: &mut Projection<Delivery<'_>>,
) -> BridgeResult<()> {
    let model = params.request["model"].as_str().ok_or_else(invalid)?;
    let info = bridge
        .models
        .get_model_info(model, &bridge.config.to_models_manager_config())
        .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let execution = session.execute_video_round(
        &bridge.config,
        &info,
        &params.request,
        Arc::new(PrivateRound(tx)),
        owner.clone(),
    );
    tokio::pin!(execution);
    loop {
        tokio::select! {
            biased;
            Some(payload)=rx.recv()=>stream.event(serde_json::from_str(&payload).map_err(|_|failed())?).await?,
            result=&mut execution=>{
                result.map_err(|_|failed())?;
                while let Ok(payload)=rx.try_recv(){
                    stream.event(serde_json::from_str(&payload).map_err(|_|failed())?).await?;
                }
                break;
            }
        }
    }
    Ok(())
}
