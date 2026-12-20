use super::*;
use crate::cpa_bridge::identity_response::IdentityResponse;
use crate::outgoing_message::ConnectionRequestId;
use codex_app_server_protocol::CpaInferenceStartResponse;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

pub(in crate::cpa_bridge) struct Delivery<'a> {
    pub(in crate::cpa_bridge) bridge: &'a CpaBridge,
    pub(in crate::cpa_bridge) id: &'a ConnectionRequestId,
    pub(in crate::cpa_bridge) started: &'a AtomicBool,
    pub(in crate::cpa_bridge) request_id: &'a str,
    pub(in crate::cpa_bridge) identities: IdentityResponse,
}
impl Delivery<'_> {
    pub(super) async fn send(&self, mut event: Value) -> BridgeResult<()> {
        if !self.started.load(Ordering::Acquire) {
            self.bridge
                .outgoing
                .send_response(
                    self.id.clone(),
                    CpaInferenceStartResponse {
                        request_id: self.request_id.to_owned(),
                        status_code: 200,
                        headers: std::collections::BTreeMap::from([(
                            "content-type".into(),
                            vec!["text/event-stream".into()],
                        )]),
                    },
                )
                .await;
            self.started.store(true, Ordering::Release);
        }
        self.identities.restore(&mut event);
        self.bridge
            .send_body(
                self.id,
                self.request_id,
                format!("data: {event}\n\n").as_bytes(),
            )
            .await
    }
}

pub(super) async fn infer(
    bridge: &CpaBridge,
    session: &InferenceSession,
    owner: &AuthOwner,
    params: &CpaInferenceStartParams,
    stream: &mut Projection<Delivery<'_>>,
) -> BridgeResult<()> {
    let response = bridge
        .open(stream.delivery.id, params, session, Some(owner))
        .await?;
    if !response.status.is_success() {
        return Err(failed());
    }
    let mut events = codex_api::raw_response_stream(response).events;
    while let Some(event) = tokio::time::timeout(Duration::from_secs(300), events.recv())
        .await
        .map_err(|_| failed())?
    {
        stream.event(event.map_err(|_| failed())?).await?;
        if stream.terminal.is_some() {
            break;
        }
    }
    Ok(())
}
