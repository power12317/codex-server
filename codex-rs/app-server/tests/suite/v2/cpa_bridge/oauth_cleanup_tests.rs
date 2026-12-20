use super::*;
use pretty_assertions::assert_eq;
use std::fs;

const TEMP_ID: &str = "ea408365-02db-4f39-856a-d283b2c60212.json";

async fn reload(ws: &mut Socket, params: Value) -> Result<Value> {
    send(
        ws,
        json!({"id":42, "method":"cpa/credential/reload", "params":params}),
    )
    .await?;
    receive(ws, "id", json!(42)).await
}

fn placeholder(login: &str) -> Value {
    json!({"type":"codex","auth_kind":"oauth","disabled":true,"codex_cli":{"enabled":false},
        "cpa_oauth_cleanup_login_id":login})
}

#[test_case::test_case(false; "live worker")]
#[test_case::test_case(true; "watcher already reaped worker")]
#[tokio::test]
async fn cpa_oauth_cleanup_only_removes_the_marked_worker_home(already_reaped: bool) -> Result<()> {
    let upstream = MockServer::start().await;
    let home = TempDir::new()?;
    prepare_account(&upstream, &home)?;
    let root = home.path();
    let temp = root.join(TEMP_ID);
    let sidecar = root.join(format!("{TEMP_ID}.lock"));
    let state = root.join("state");
    let directory = state.join(TEMP_ID);
    let permanent = state.join("shared.json/keep");
    fs::write(&permanent, "existing identity")?;
    fs::create_dir(&directory)?;
    fs::copy(root.join("config.toml"), directory.join("config.toml"))?;
    fs::write(
        &temp,
        br#"{"type":"codex","auth_kind":"oauth","codex_cli":{"enabled":true}}"#,
    )?;
    let _runtime = launch(&upstream, &home).await?;
    let mut ws = connect(&home).await?;
    send(
        &mut ws,
        json!({"id":41,"method":"cpa/auth/login/start","params":{"credentialId":TEMP_ID}}),
    )
    .await?;
    let started = receive(&mut ws, "id", json!(41)).await?;
    let login = started["result"]["loginId"]
        .as_str()
        .expect("login started");
    let cleanup = json!({"credentialId":TEMP_ID,"cleanupLoginId":login});
    let ordinary = reload(&mut ws, json!({"credentialId":TEMP_ID})).await?;
    assert!(ordinary["result"].get("oauthHomeCleaned").is_none());
    assert!(ordinary["result"]["manualOAuth"] == true);

    let disabled = serde_json::to_vec(&placeholder(login))?;
    fs::write(&sidecar, "preserve sidecar")?;
    fs::write(&temp, &disabled)?;
    if already_reaped {
        // An ordinary reconciliation takes the exact same path as the watcher.
        let reply = reload(&mut ws, json!({})).await?;
        assert_eq!(reply["result"], ordinary["result"]);
        assert!(directory.exists());
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(permanent.parent().unwrap(), directory.join("external"))?;
    let mut expected = ordinary["result"].clone();
    expected["oauthHomeCleaned"] = json!(true);
    for _ in 0..2 {
        let reply = reload(&mut ws, cleanup.clone()).await?;
        assert_eq!(reply["result"], expected, "{reply}");
        assert!(!directory.try_exists()?);
        assert_eq!(fs::read(&temp)?, disabled);
        assert_eq!(fs::read_to_string(&sidecar)?, "preserve sidecar");
        assert_eq!(fs::read_to_string(&permanent)?, "existing identity");
    }
    send(
        &mut ws,
        json!({"id":43,"method":"cpa/auth/login/status","params":{"loginId":login}}),
    )
    .await?;
    let status = receive(&mut ws, "id", json!(43)).await?;
    assert!(status["error"].is_object());
    Ok(())
}

#[tokio::test]
async fn cpa_oauth_cleanup_rejects_invalid_or_unproven_requests() -> Result<()> {
    let upstream = MockServer::start().await;
    let home = TempDir::new()?;
    let _runtime = server(&upstream, &home).await?;
    let mut ws = connect(&home).await?;
    let root = home.path();
    let file = root.join(TEMP_ID);
    let sidecar = root.join(format!("{TEMP_ID}.lock"));
    let directory = root.join("state").join(TEMP_ID);
    fs::create_dir(&directory)?;
    fs::write(directory.join("keep"), "original")?;
    fs::write(&sidecar, "")?;
    let marked = placeholder("login");
    fs::write(&file, serde_json::to_vec(&marked)?)?;
    let cleanup = json!({"credentialId":TEMP_ID,"cleanupLoginId":"login"});
    for params in [
        json!({"cleanupLoginId":"login"}),
        json!({"credentialId":TEMP_ID,"cleanupLoginId":null}),
        json!({"credentialId":TEMP_ID,"cleanupLoginId":true}),
        json!({"credentialId":TEMP_ID,"cleanupLoginId":"  "}),
        json!({"credentialId":TEMP_ID,"cleanupLoginId":"login "}),
        json!({"credentialId":format!("./{TEMP_ID}"),"cleanupLoginId":"login"}),
        json!({"credentialId":format!("../{TEMP_ID}"),"cleanupLoginId":"login"}),
        json!({"credentialId":"shared.json","cleanupLoginId":"login"}),
    ] {
        let reply = reload(&mut ws, params).await?;
        assert!(reply["error"].is_object(), "{reply}");
    }
    for (pointer, invalid) in [
        ("/type", json!("other")),
        ("/auth_kind", json!("key")),
        ("/disabled", json!(false)),
        ("/codex_cli/enabled", Value::Null),
        ("/cpa_oauth_cleanup_login_id", Value::Null),
    ] {
        let mut credential = marked.clone();
        *credential.pointer_mut(pointer).unwrap() = invalid;
        fs::write(&file, serde_json::to_vec(&credential)?)?;
        assert!(reload(&mut ws, cleanup.clone()).await?["error"].is_object());
    }
    for key in ["id_token", "access_token", "refresh_token", "tokens"] {
        let mut credential = marked.clone();
        credential[key] = json!("retained");
        fs::write(&file, serde_json::to_vec(&credential)?)?;
        assert!(reload(&mut ws, cleanup.clone()).await?["error"].is_object());
    }
    fs::write(&file, serde_json::to_vec(&marked)?)?;
    let lock = fs::File::options().read(true).write(true).open(&sidecar)?;
    lock.lock()?;
    assert!(reload(&mut ws, cleanup.clone()).await?["error"].is_object());
    drop(lock);
    assert_eq!(fs::read_to_string(directory.join("keep"))?, "original");
    fs::remove_file(&file)?;
    assert!(reload(&mut ws, cleanup).await?["error"].is_object());
    assert!(directory.is_dir());
    Ok(())
}

#[tokio::test]
async fn cpa_oauth_reauthorization_updates_only_explicit_plan_claims() -> Result<()> {
    let upstream = MockServer::start().await;
    let home = TempDir::new()?;
    prepare_account(&upstream, &home)?;
    let path = home.path().join("shared.json");
    let mut original: Value = serde_json::from_slice(&fs::read(&path)?)?;
    original["plan_type"] = json!("plus");
    fs::write(&path, serde_json::to_vec(&original)?)?;
    let _runtime = launch(&upstream, &home).await?;
    let mut ws = connect(&home).await?;
    for (plan, access_plan, expected) in [
        (Some("pro"), Some("plus"), "pro"),
        (None, None, "pro"),
        (None, Some("business"), "business"),
    ] {
        let token = |plan: Option<&str>| {
            let claims = ChatGptIdTokenClaims::new()
                .chatgpt_account_id("account")
                .chatgpt_user_id("fixture-user")
                .email("fixture@example.com");
            encode_id_token(&match plan {
                Some(plan) => claims.plan_type(plan),
                None => claims,
            })
        };
        let _exchange = Mock::given(method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id_token":token(plan)?, "access_token":token(access_plan)?,
                "refresh_token":"new-refresh"
            })))
            .expect(1)
            .mount_as_scoped(&upstream)
            .await;
        send(&mut ws,json!({"id":51,"method":"cpa/auth/login/start","params":{"credentialId":"shared.json"}})).await?;
        let started = receive(&mut ws, "id", json!(51)).await?;
        let login = &started["result"];
        let url = url::Url::parse(login["authUrl"].as_str().unwrap())?;
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        send(&mut ws,json!({"id":52,"method":"cpa/auth/login/callback","params":{
            "loginId":login["loginId"],"redirectUrl":format!("{}?code=test-code&state={}",query["redirect_uri"],query["state"])}})).await?;
        let completed = receive(&mut ws, "id", json!(52)).await?;
        assert_eq!(completed["result"]["status"], "completed", "{completed}");
        let saved: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(saved["plan_type"], expected);
        assert_eq!(saved["account_id"], original["account_id"]);
        assert_eq!(saved["unknown_field"], original["unknown_field"]);
    }
    Ok(())
}
