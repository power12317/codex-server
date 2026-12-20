use super::*;
use pretty_assertions::assert_eq;

fn ftyp(major: &[u8; 4], compatible: &[u8], extended: bool) -> Vec<u8> {
    let size = (if extended { 24 } else { 16 }) + compatible.len();
    let mut data = Vec::from(if extended { 1u32 } else { size as u32 }.to_be_bytes());
    data.extend_from_slice(b"ftyp");
    if extended {
        data.extend_from_slice(&(size as u64).to_be_bytes());
    }
    data.extend_from_slice(major);
    data.extend_from_slice(&[0; 4]);
    data.extend_from_slice(compatible);
    data
}

#[test]
fn cpa_video_mp4_brands_and_box_bounds() {
    for extended in [false, true] {
        for brand in [
            b"isom", b"iso2", b"iso3", b"iso4", b"iso5", b"iso6", b"iso7", b"iso8", b"iso9",
            b"mp41", b"mp42", b"avc1", b"M4V ", b"dash",
        ] {
            assert!(mp4_file_type(&ftyp(brand, b"", extended)));
            assert!(mp4_file_type(&ftyp(b"zzzz", brand, extended)));
        }
        let mut minor = ftyp(b"zzzz", b"", extended);
        let end = minor.len();
        minor[end - 4..].copy_from_slice(b"iso7");
        assert!(!mp4_file_type(&minor));
        assert!(!mp4_file_type(&ftyp(b"iso8", b"z", extended)));
    }
    let mut data = ftyp(b"iso9", b"", true);
    for n in 0..data.len() {
        assert!(!mp4_file_type(&data[..n]));
    }
    for length in [8u64, 16, 23, 25, u64::MAX] {
        data[8..16].copy_from_slice(&length.to_be_bytes());
        assert!(!mp4_file_type(&data));
    }
}

fn params() -> CpaInferenceStartParams {
    serde_json::from_value(json!({
        "requestId":"r","credentialId":"test.json","sessionId":"s","operation":"responses","sourceFormat":"openai-response",
        "video":{"fileId":"file-A","dataBase64":STANDARD.encode(ftyp(b"iso9",b"mp42",true))},
        "request":{"model":"model","stream":true,
            "tools":[{"type":"video_read","execution":"server"},{"type":"function","name":"Read","parameters":{"type":"object","$schema":"urn:example","properties":{"line":{"type":"integer","minimum":1}}}}],
            "input":[{"role":"assistant","content":"earlier turn"},{"role":"user","content":[{"type":"input_text","text":"describe"},{"type":"input_video_reference","execution":"server","file_id":"file-A"}]}]}
    })).unwrap()
}

#[test]
fn cpa_video_private_envelope_and_client_boundary() {
    let mut p = params();
    validate(&p).unwrap();
    let (_, prepared) = prepare(&p).unwrap();
    let payload = &p.video.as_ref().unwrap().data_base64;
    assert!(!format!("{p:?}").contains(payload));
    assert!(!serde_json::to_string(&prepared).unwrap().contains(payload));
    assert_eq!(p.request["input"][0], prepared.request["input"][0]);
    assert_eq!(p.request["tools"][1], prepared.request["tools"][1]);
    assert_eq!(
        prepared.request["tool_choice"],
        json!({"type":"function","name":"video_read"})
    );
    p.request
        .insert("previous_response_id".into(), json!("old"));
    assert_eq!(validate(&p).unwrap_err().data.unwrap()["httpStatus"], 409);
    p.request.remove("previous_response_id");
    p.video.as_mut().unwrap().file_id = "wrong".to_string();
    assert!(validate(&p).is_err());
    p.video = None;
    assert!(validate(&p).is_err());
    p.request.insert("input".into(), json!("hello"));
    p.request.insert(
        "tools".into(),
        json!([{"type":"function","name":"video_read"}]),
    );
    validate(&p).unwrap();
}

impl EventSink for Vec<Value> {
    async fn emit(&mut self, event: Value) -> BridgeResult<()> {
        self.push(event);
        Ok(())
    }
}

#[derive(Default)]
struct Script {
    turns: usize,
    views: usize,
    empty: bool,
    switched: bool,
    fail_after_read: bool,
}
impl VideoBackend for Script {
    type Sink = Vec<Value>;
    fn current(&self) -> bool {
        !self.switched || self.views == 0
    }
    async fn infer(
        &mut self,
        request: &CpaInferenceStartParams,
        stream: &mut Projection<Self::Sink>,
    ) -> BridgeResult<()> {
        self.turns += 1;
        assert!(request.video.is_none());
        let id = format!("resp_{}", self.turns);
        stream
            .event(json!({"type":"response.created","response":{"id":id}}))
            .await?;
        let item = if self.turns == 1 {
            json!({"type":"function_call","name":"video_read","id":"internal","call_id":"read1","arguments":"{\"start\":0,\"end\":2,\"fps\":2}"})
        } else {
            assert_eq!(self.turns, 2);
            let input = request.request["input"].as_array().unwrap();
            assert_eq!(
                input.last().unwrap()["content"][0]["image_url"],
                "data:image/png;base64,FRAME"
            );
            assert_eq!(input[input.len() - 2]["call_id"], "read1");
            assert!(input[input.len() - 3].get("id").is_none());
            assert_eq!(request.request["tool_choice"], "auto");
            if self.fail_after_read {
                return stream.event(json!({"type":"response.failed"})).await;
            }
            json!({"type":"function_call","name":"Read","id":"client","call_id":"client1","arguments":"{}"})
        };
        stream
            .event(json!({"type":"response.output_item.added","item":item,"output_index":0}))
            .await?;
        stream
            .event(json!({"type":"response.output_item.done","item":item,"output_index":0}))
            .await?;
        stream.event(json!({"type":"response.completed","response":{"id":id,"status":"completed","output":[],"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5,"input_tokens_details":{"cached_tokens":1}}}})).await
    }
    async fn view(
        &mut self,
        round: usize,
        window: Window,
        _budget: &mut usize,
    ) -> BridgeResult<Vec<String>> {
        self.views += 1;
        assert_eq!(
            (round, window.start, window.end, window.fps),
            (0, 0., 2., 2.)
        );
        if self.empty {
            Ok(Vec::new())
        } else {
            Ok(vec!["data:image/png;base64,FRAME".into()])
        }
    }
}

#[tokio::test]
async fn cpa_video_one_stream_usage_and_client_tool_handoff() {
    let p = params();
    let mut output = Projection::new(Vec::new(), &p);
    let mut backend = Script::default();
    run_rounds(&mut output, &mut prepare(&p).unwrap().1, &mut backend)
        .await
        .unwrap();
    assert_eq!((backend.turns, backend.views), (2, 1));
    let events = output.delivery;
    assert_eq!(events.len(), 6);
    for (sequence, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], sequence);
    }
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[1]["item"]["type"], "video_read_call");
    assert_eq!(events[3]["output_index"], 1);
    assert_eq!(events[5]["type"], "response.completed");
    let response = &events[5]["response"];
    assert_eq!(response["id"], "resp_1");
    assert_eq!(response["output"][1]["name"], "Read");
    assert_eq!(response["usage"]["total_tokens"], 10);
    assert_eq!(
        response["usage"]["input_tokens_details"]["cached_tokens"],
        2
    );
    assert_eq!(response["tools"], p.request["tools"]);
    let serialized = serde_json::to_string(&events).unwrap();
    assert!(!serialized.contains("FRAME") && !serialized.contains("internal"));
}

#[tokio::test]
async fn cpa_video_missing_frames_owner_change_and_model_failure_stop_without_replay() {
    for mut backend in [
        Script {
            empty: true,
            ..Default::default()
        },
        Script {
            switched: true,
            ..Default::default()
        },
        Script {
            fail_after_read: true,
            ..Default::default()
        },
    ] {
        let p = params();
        let mut stream = Projection::new(Vec::new(), &p);
        assert!(
            run_rounds(&mut stream, &mut prepare(&p).unwrap().1, &mut backend)
                .await
                .is_err()
        );
        assert_eq!(backend.turns, if backend.fail_after_read { 2 } else { 1 });
        assert_eq!(backend.views, 1);
        assert!(
            !stream
                .delivery
                .iter()
                .any(|e| e["type"] == "response.completed")
        );
    }
}
