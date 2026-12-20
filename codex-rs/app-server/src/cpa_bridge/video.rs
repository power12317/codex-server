//! One private upload and one public Responses stream. Only the explicitly
//! declared server reader is executable. Client calls stay in the final output.
mod transport;
use super::BridgeResult;
use super::CpaBridge;
use super::failure;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_api::video::FRAME_BUDGET;
use codex_api::video::MAX_VIDEO_BYTES;
use codex_api::video::Viewer;
use codex_app_server_protocol::CpaInferenceStartParams;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_core::InferenceSession;
use codex_login::AuthOwner;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::HashSet;
pub(super) use transport::Delivery;

fn invalid() -> JSONRPCErrorError {
    failure(
        400,
        "Expected one matching MP4 file (up to 32 MiB), server video reference and server video_read tool",
    )
}
fn failed() -> JSONRPCErrorError {
    failure(
        502,
        "Video processing failed or returned no usable frame evidence",
    )
}

fn server(item: &Value, kind: &str) -> bool {
    item["type"] == kind && item["execution"] == "server"
}

pub(super) fn validate(params: &CpaInferenceStartParams) -> BridgeResult<()> {
    let tools = params
        .request
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let mut readers = tools.filter(|t| server(t, "video_read"));
    let parts = params
        .request
        .get("input")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|m| {
            m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |part| (m, part))
        });
    let mut refs = parts.filter(|(_, part)| server(part, "input_video_reference"));
    let Some(video) = &params.video else {
        if refs.next().is_some() || readers.next().is_some() {
            return Err(invalid());
        }
        return Ok(());
    };
    let (msg, part) = refs.next().ok_or_else(invalid)?;
    if params.operation != "responses"
        || params.image_api.is_some()
        || msg["role"] != "user"
        || !matches!(
            msg.get("type").and_then(Value::as_str),
            None | Some("message")
        )
        || video.file_id.trim().is_empty()
        || part["file_id"].as_str() != Some(video.file_id.as_str())
        || video.data_base64.len() > MAX_VIDEO_BYTES.div_ceil(3) * 4
        || refs.next().is_some()
        || readers.next().is_none()
        || readers.next().is_some()
        || params.request.get("generate") == Some(&Value::Bool(false))
        || params
            .request
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(|m| m.trim().is_empty())
        || params
            .request
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| {
                tools.iter().any(|t| {
                    !server(t, "video_read")
                        && (t["name"] == "video_read" || t["function"]["name"] == "video_read")
                })
            })
    {
        return Err(invalid());
    }
    if params
        .request
        .get("previous_response_id")
        .is_some_and(|v| !v.is_null())
        || params.request.get("type").and_then(Value::as_str) == Some("response.append")
    {
        return Err(super::session_instructions::continuation_error(
            409,
            "previous_response_not_found",
            "Video requires full HTTP input",
        ));
    }
    Ok(())
}

// Match the upload service's ISO BMFF file-type box. The four bytes
// after the major brand are a minor version, never a compatible brand.
fn mp4_file_type(data: &[u8]) -> bool {
    if data.len() < 16 || &data[4..8] != b"ftyp" {
        return false;
    }
    let (header, size) = match u32::from_be_bytes(data[..4].try_into().unwrap()) {
        1 => (16, u64::from_be_bytes(data[8..16].try_into().unwrap())),
        0 => (8, data.len() as u64),
        size => (8, u64::from(size)),
    };
    let Some(body) = usize::try_from(size).ok().and_then(|n| data.get(header..n)) else {
        return false;
    };
    body.len() >= 8
        && body.len().is_multiple_of(4)
        && body.chunks_exact(4).enumerate().any(|(index, brand)| {
            index != 1
                && matches!(
                    brand,
                    b"isom"
                        | b"iso2"
                        | b"iso3"
                        | b"iso4"
                        | b"iso5"
                        | b"iso6"
                        | b"iso7"
                        | b"iso8"
                        | b"iso9"
                        | b"mp41"
                        | b"mp42"
                        | b"avc1"
                        | b"M4V "
                        | b"dash"
                )
        })
}

fn prepare(params: &CpaInferenceStartParams) -> BridgeResult<(Vec<u8>, CpaInferenceStartParams)> {
    let video = params.video.as_ref().ok_or_else(invalid)?;
    let data = STANDARD.decode(&video.data_base64).map_err(|_| invalid())?;
    if data.len() > MAX_VIDEO_BYTES || !mp4_file_type(&data) {
        return Err(invalid());
    }
    // Never copy the base64 envelope into a model request, diagnostic or conversation.
    let mut round = CpaInferenceStartParams {
        request_id: params.request_id.clone(),
        credential_id: params.credential_id.clone(),
        operation: params.operation.clone(),
        source_format: params.source_format.clone(),
        session_id: params.session_id.clone(),
        image_api: None,
        capture_ticket_snapshot: None,
        session_instructions: params.session_instructions.clone(),
        video: None,
        request: params.request.clone(),
    };
    let req = &mut round.request;
    let tools = req
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .ok_or_else(invalid)?;
    let reader = tools
        .iter_mut()
        .find(|v| server(v, "video_read"))
        .ok_or_else(invalid)?;
    *reader = json!({"type":"function","name":"video_read","strict":true,
        "description":"Inspect the attached video in seconds [start,end), frames only. Start at 0. Choose fps for at most 12 frames per read, at most 4 reads. Short results may indicate the end.",
        "parameters":{"type":"object","additionalProperties":false,"required":["start","end","fps"],
        "properties":{"start":{"type":"number"},"end":{"type":"number"},"fps":{"type":"number"}}}});
    for item in req
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .ok_or_else(invalid)?
    {
        for part in item
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if server(part, "input_video_reference") {
                *part = json!({"type":"input_text","text":"[Attached video: inspect it with video_read before answering.]"});
            }
        }
    }
    req.remove("type");
    req.insert("stream".into(), json!(true));
    req.insert("store".into(), json!(false));
    req.insert("parallel_tool_calls".into(), json!(false));
    req.insert(
        "tool_choice".into(),
        json!({"type":"function","name":"video_read"}),
    );
    Ok((data, round))
}

pub(super) async fn run(
    bridge: &CpaBridge,
    params: &CpaInferenceStartParams,
    session: &InferenceSession,
    delivery: Delivery<'_>,
) -> BridgeResult<()> {
    let (data, mut round) = prepare(params)?;
    codex_core::validate_video_request(&bridge.config, &round.request).map_err(|_| invalid())?;
    bridge.auth.reload().await;
    bridge
        .config_manager
        .check_thread_model_provider(&bridge.config)
        .await
        .map_err(|_| failed())?;
    let provider = bridge.provider.as_ref().ok_or_else(failed)?;
    let info = provider.info();
    if !info.is_openai()
        || !info.requires_openai_auth
        || info.auth.is_some()
        || info.env_key.is_some()
        || info.experimental_bearer_token.is_some()
        || info.aws.is_some()
        || info
            .base_url
            .as_deref()
            .is_some_and(|url| url.trim_end_matches('/') != "https://chatgpt.com/backend-api/codex")
        || bridge.config.chatgpt_base_url.trim_end_matches('/') != "https://chatgpt.com/backend-api"
    {
        return Err(failure(422, "Server video requires direct ChatGPT OAuth"));
    }
    let owner = bridge
        .auth
        .auth_owner_for(&bridge.bound_auth()?)
        .ok_or_else(failed)?;
    let (_, factory) = bridge
        .auth
        .auth_with_http_client_factory()
        .await
        .ok_or_else(failed)?;
    let routing = bridge.config.workspace_routing_context();
    let setup =
        codex_model_provider::resolve_request(provider.as_ref(), None, Some(&routing), factory)
            .await
            .map_err(|_| failed())?;
    if setup.auth_owner.as_ref() != Some(&owner)
        || !owner.is_current()
        || setup.api_provider.base_url.trim_end_matches('/')
            != "https://chatgpt.com/backend-api/codex"
    {
        return Err(failed());
    }
    let model = round.request["model"].as_str().ok_or_else(invalid)?;
    let mut viewer = Viewer::upload(
        setup.http_client_factory,
        setup.api_auth,
        codex_login::default_client::default_headers(),
        data,
        model,
    )
    .await
    .map_err(|_| failed())?;
    let mut stream = Projection::new(delivery, params);
    let mut backend = Worker {
        bridge,
        session,
        owner,
        viewer: &mut viewer,
    };
    let result = run_rounds(&mut stream, &mut round, &mut backend).await;
    viewer.close().await;
    result
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    start: f64,
    end: f64,
    fps: f64,
}

// Only the worker can provide the call target and uploaded file reference.
trait VideoBackend {
    type Sink: EventSink;

    fn current(&self) -> bool;
    fn infer(
        &mut self,
        params: &CpaInferenceStartParams,
        stream: &mut Projection<Self::Sink>,
    ) -> impl Future<Output = BridgeResult<()>> + Send;
    fn view(
        &mut self,
        round: usize,
        window: Window,
        budget: &mut usize,
    ) -> impl Future<Output = BridgeResult<Vec<String>>> + Send;
}

struct Worker<'a> {
    bridge: &'a CpaBridge,
    session: &'a InferenceSession,
    owner: AuthOwner,
    viewer: &'a mut Viewer,
}
impl<'a> VideoBackend for Worker<'a> {
    type Sink = Delivery<'a>;
    fn current(&self) -> bool {
        self.owner.is_current() && self.bridge.bound_auth().is_ok()
    }
    async fn infer(
        &mut self,
        params: &CpaInferenceStartParams,
        stream: &mut Projection<Self::Sink>,
    ) -> BridgeResult<()> {
        transport::infer(self.bridge, self.session, &self.owner, params, stream).await
    }
    async fn view(
        &mut self,
        round: usize,
        window: Window,
        budget: &mut usize,
    ) -> BridgeResult<Vec<String>> {
        self.viewer
            .view(round, window.start, window.end, window.fps, budget)
            .await
            .map_err(|_| failed())
    }
}

async fn run_rounds<B: VideoBackend>(
    stream: &mut Projection<B::Sink>,
    params: &mut CpaInferenceStartParams,
    backend: &mut B,
) -> BridgeResult<()> {
    let mut budget = FRAME_BUDGET;
    let mut seen = HashSet::new();
    for round in 0..=4 {
        if !backend.current() {
            return Err(failed());
        }
        stream.begin_round();
        backend.infer(params, stream).await?;
        let mut response = stream.terminal.take().ok_or_else(failed)?;
        let mut output = match response["output"].take() {
            Value::Array(items) => items,
            Value::Null if !stream.done.is_empty() => stream.done.clone(),
            _ => return Err(failed()),
        };
        // The service can omit the terminal inventory after streaming item.done.
        if output.is_empty() {
            output = stream.done.clone();
        }
        if output.is_empty()
            || !backend.current()
            || !response["usage"]
                .as_object()
                .is_some_and(|usage| usage.values().any(Value::is_number))
            || output.iter().any(|item| {
                !item.is_object()
                    || matches!(
                        item["status"].as_str(),
                        Some("failed" | "incomplete" | "cancelled" | "in_progress")
                    )
            })
            || stream
                .seen_indexes
                .iter()
                .any(|index| *index >= output.len() as u64)
        {
            return Err(failed());
        }
        accumulate(&mut stream.usage, &response["usage"])?;
        let mut reads = output.iter().filter(|item| is_reader(item));
        let Some(call) = reads.next() else {
            if round == 0
                || stream.hidden.is_some()
                || stream.done.iter().any(is_reader)
                || output.iter().all(|item| item["type"] == "reasoning")
            {
                return Err(failed());
            }
            return stream.complete(response, output).await;
        };
        if round == 4
            || reads.next().is_some()
            || stream.hidden.is_some_and(|index| {
                output
                    .get(index as usize)
                    .is_none_or(|item| !is_reader(item))
            })
            || stream
                .done
                .iter()
                .filter(|item| is_reader(item))
                .any(|item| {
                    item["call_id"] != call["call_id"] || item["arguments"] != call["arguments"]
                })
            || output.iter().any(|item| {
                !is_reader(item) && !matches!(item["type"].as_str(), Some("reasoning" | "message"))
            })
        {
            return Err(failed());
        }
        let call_id = call["call_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(failed)?
            .to_owned();
        if !seen.insert(call_id.clone()) || !backend.current() {
            return Err(failed());
        }
        let Window { start, end, fps } =
            serde_json::from_str(call["arguments"].as_str().ok_or_else(failed)?)
                .map_err(|_| failed())?;
        let frames = backend
            .view(round, Window { start, end, fps }, &mut budget)
            .await?;
        if !backend.current() || frames.is_empty() || frames.len() > 12 {
            return Err(failed());
        }
        let count = frames.len();
        let input = params
            .request
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .ok_or_else(failed)?;
        if round > 0 {
            for (index, item) in output.iter().enumerate() {
                if is_reader(item) {
                    continue;
                }
                stream.finish_item(index, item.clone()).await?;
            }
        }
        for mut item in output {
            if item["type"] == "reasoning"
                && item["encrypted_content"].as_str().is_none_or(str::is_empty)
            {
                continue;
            }
            item.as_object_mut().ok_or_else(failed)?.remove("id");
            input.push(item);
        }
        input.push(json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": format!("{count} frames follow in order for [{start}, {end}) seconds at {fps} fps. {} further reads available.", 3-round),
        }));
        let content = frames
            .into_iter()
            .map(|url| json!({"type":"input_image", "image_url":url}))
            .collect::<Vec<_>>();
        input.push(json!({"type":"message", "role":"user", "content":content}));
        let choice = stream
            .choice
            .clone()
            .filter(|v| !v.is_null() && v["type"] != "video_read" && v["name"] != "video_read")
            .unwrap_or(json!("auto"));
        if round == 3 {
            params
                .request
                .get_mut("tools")
                .and_then(Value::as_array_mut)
                .ok_or_else(failed)?
                .retain(|t| t["name"] != "video_read");
        }
        params.request.insert(
            "tool_choice".into(),
            if params.request["tools"]
                .as_array()
                .is_some_and(Vec::is_empty)
            {
                json!("none")
            } else {
                choice
            },
        );
        stream
            .item(json!({
                "type": "video_read_call",
                "execution": "server",
                "status": "completed",
                "id": format!("vrc_{call_id}"),
                "call_id": call_id,
                "start_seconds": start,
                "end_seconds": end,
                "modalities": ["frames"],
                "frames": {"fps": fps, "count": count}
            }))
            .await?;
    }
    Err(failed())
}

fn is_reader(item: &Value) -> bool {
    item["type"] == "function_call" && item["name"] == "video_read" && item["namespace"].is_null()
}

fn accumulate(total: &mut Value, usage: &Value) -> BridgeResult<()> {
    if let Some(count) = usage.as_u64() {
        *total = json!(
            total
                .as_u64()
                .unwrap_or_default()
                .checked_add(count)
                .ok_or_else(failed)?
        );
    } else if let Some(fields) = usage.as_object() {
        if total.is_null() {
            *total = json!({});
        }
        let object = total.as_object_mut().ok_or_else(failed)?;
        for (key, value) in fields {
            if value.is_object() || value.is_number() {
                accumulate(object.entry(key.clone()).or_insert(Value::Null), value)?;
            }
        }
    } else if usage.is_number() {
        return Err(failed());
    }
    Ok(())
}

trait EventSink: Send {
    fn emit(&mut self, event: Value) -> impl Future<Output = BridgeResult<()>> + Send;
}

impl EventSink for Delivery<'_> {
    async fn emit(&mut self, event: Value) -> BridgeResult<()> {
        self.send(event).await
    }
}

// Hide internal function arguments and per-round terminal events. The public
// response has one ID and contiguous output indexes and sequence numbers.
struct Projection<D> {
    delivery: D,
    tools: Value,
    choice: Option<Value>,
    id: Option<String>,
    round_id: Option<String>,
    sequence: u64,
    usage: Value,
    prefix: Vec<Value>,
    done: Vec<Value>,
    terminal: Option<Value>,
    hidden: Option<u64>,
    seen_indexes: HashSet<u64>,
}
impl<D: EventSink> Projection<D> {
    fn new(delivery: D, params: &CpaInferenceStartParams) -> Self {
        Self {
            delivery,
            tools: params.request["tools"].clone(),
            choice: params.request.get("tool_choice").cloned(),
            id: None,
            round_id: None,
            sequence: 0,
            usage: json!({}),
            prefix: Vec::new(),
            done: Vec::new(),
            terminal: None,
            hidden: None,
            seen_indexes: HashSet::new(),
        }
    }
    fn begin_round(&mut self) {
        self.done.clear();
        self.hidden = None;
        self.round_id = None;
        self.seen_indexes.clear();
    }
    async fn send(&mut self, mut event: Value) -> BridgeResult<()> {
        event["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
        if event.get("response_id").is_some() {
            event["response_id"] = json!(self.id);
        }
        if let Some(response) = event.get_mut("response").and_then(Value::as_object_mut) {
            response.insert("id".into(), json!(self.id));
            response.insert("tools".into(), self.tools.clone());
            response.insert(
                "tool_choice".into(),
                self.choice.clone().unwrap_or(json!("auto")),
            );
            response.remove("input");
        }
        self.delivery.emit(event).await
    }
    async fn event(&mut self, mut event: Value) -> BridgeResult<()> {
        if !event.is_object() || self.terminal.is_some() {
            return Err(failed());
        }
        let kind = event["type"].as_str().ok_or_else(failed)?.to_owned();
        if let Some(id) = event["response_id"].as_str()
            && self
                .round_id
                .as_deref()
                .is_some_and(|current| current != id)
        {
            return Err(failed());
        }
        match kind.as_str() {
            "response.created" => {
                let id = event["response"]["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(failed)?
                    .to_owned();
                if self.round_id.replace(id.clone()).is_some() {
                    return Err(failed());
                }
                if self.id.is_none() {
                    self.id = Some(id);
                    event["response"]["output"] = json!([]);
                    self.send(event).await?;
                }
                return Ok(());
            }
            "response.completed" => {
                let response = event["response"].take();
                if self.round_id.is_none()
                    || response["id"].as_str() != self.round_id.as_deref()
                    || response["status"]
                        .as_str()
                        .is_some_and(|s| s != "completed")
                    || !response["error"].is_null()
                {
                    return Err(failed());
                }
                self.terminal = Some(response);
                return Ok(());
            }
            "error" | "response.failed" | "response.incomplete" | "response.cancelled" => {
                return Err(failed());
            }
            "response.in_progress" if self.prefix.is_empty() && self.id.is_some() => {
                if !event["response"].is_object() {
                    return Err(failed());
                }
                event["response"]["output"] = json!([]);
                return self.send(event).await;
            }
            _ => {}
        }
        if kind == "response.output_item.done" {
            if !event["item"].is_object() {
                return Err(failed());
            }
            self.done.push(event["item"].clone());
        }
        // Never forward any answer or other call from a round with no frame evidence.
        if self.prefix.is_empty() {
            return Ok(());
        }
        let Some(index) = event["output_index"].as_u64() else {
            return Ok(());
        };
        if is_reader(&event["item"]) {
            if self.seen_indexes.contains(&index) {
                return Err(failed());
            }
            if self.hidden.is_some_and(|old| old != index) {
                return Err(failed());
            }
            self.hidden = Some(index);
        }
        if self.hidden == Some(index) {
            return Ok(());
        }
        if self.hidden.is_some() {
            return Err(failed());
        }
        if kind == "response.output_item.added" {
            if !self.seen_indexes.insert(index) {
                return Err(failed());
            }
        } else if !self.seen_indexes.contains(&index) {
            // Do not expose anonymous argument fragments before identifying the call.
            return Ok(());
        }
        event["output_index"] = json!(
            index
                .checked_add(self.prefix.len() as u64)
                .ok_or_else(failed)?
        );
        self.send(event).await
    }
    async fn item(&mut self, item: Value) -> BridgeResult<()> {
        let index = self.prefix.len();
        let mut opened = item.clone();
        opened["status"] = json!("in_progress");
        if opened["type"] == "message" {
            opened["content"] = json!([]);
        }
        self.send(json!({"type":"response.output_item.added","output_index":index,"item":opened}))
            .await?;
        self.send(json!({"type":"response.output_item.done","output_index":index,"item":item}))
            .await?;
        self.prefix.push(item);
        Ok(())
    }
    async fn finish_item(&mut self, index: usize, item: Value) -> BridgeResult<()> {
        if !self.seen_indexes.contains(&(index as u64)) {
            return self.item(item).await;
        }
        if !self
            .done
            .iter()
            .any(|done| done["id"].is_string() && done["id"] == item["id"])
        {
            self.send(json!({"type":"response.output_item.done","output_index":self.prefix.len(),"item":item})).await?;
        }
        self.prefix.push(item);
        Ok(())
    }
    async fn complete(&mut self, mut response: Value, output: Vec<Value>) -> BridgeResult<()> {
        for (i, item) in output.into_iter().enumerate() {
            self.finish_item(i, item).await?;
        }
        response["output"] = Value::Array(std::mem::take(&mut self.prefix));
        response["usage"] = self.usage.take();
        self.send(json!({"type":"response.completed","response":response}))
            .await
    }
}

#[cfg(test)]
#[path = "video/tests.rs"]
mod tests;
