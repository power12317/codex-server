use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn cpa_business_precedes_queued_diagnostics_without_losing_the_tail() {
    let (client, mut messages) = Client::channel();
    for sequence in 0..100 {
        client
            .send(json!({"method":"cpa/inference/upstream","params":{"sequence":sequence}}))
            .await
            .unwrap();
    }
    client.diagnostics_completed("r").await;
    client
        .send(json!({"method":"cpa/inference/event"}))
        .await
        .unwrap();
    client
        .send(json!({"method":"cpa/inference/completed"}))
        .await
        .unwrap();
    assert_eq!(
        messages.recv().await.unwrap()["method"],
        "cpa/inference/event"
    );
    assert_eq!(
        messages.recv().await.unwrap()["method"],
        "cpa/inference/completed"
    );
    for sequence in 0..100 {
        assert_eq!(
            messages.recv().await.unwrap()["params"]["sequence"],
            sequence
        );
    }
    assert_eq!(
        messages.recv().await.unwrap()["method"],
        "cpa/inference/diagnostics/completed"
    );
    drop(client);
    assert!(messages.recv().await.is_none());
}

#[test]
fn scan_uses_relative_credential_ids_and_effective_flags() -> anyhow::Result<()> {
    let directory = tempfile::TempDir::new()?;
    let root = directory.path();
    std::fs::create_dir(root.join("nested"))?;
    for (name, value) in [
        (
            "Original Account.JSON",
            json!({"type":" Codex ","codex_cli":{"enabled":true}}),
        ),
        (
            "nested/account.json",
            json!({"type":"codex","codex_cli":{"enabled":true},"access_token":"updated"}),
        ),
        (
            "off.json",
            json!({"type":"codex","codex_cli":{"enabled":false}}),
        ),
        (
            "disabled.json",
            json!({"type":"codex","disabled":true,"codex_cli":{"enabled":true}}),
        ),
        (
            "other.json",
            json!({"type":"other","codex_cli":{"enabled":true}}),
        ),
    ] {
        std::fs::write(root.join(name), serde_json::to_vec(&value)?)?;
    }
    assert_eq!(
        scan(root)?,
        HashMap::from([
            (
                "Original Account.JSON".into(),
                root.join("Original Account.JSON")
            ),
            (
                "nested/account.json".into(),
                root.join("nested/account.json")
            ),
        ])
    );
    Ok(())
}

#[tokio::test]
async fn local_bridge_accepts_messages_larger_than_default_limits() -> anyhow::Result<()> {
    use tokio_tungstenite::tungstenite::Message as ClientMessage;

    let directory = tempfile::TempDir::new()?;
    let master = Arc::new(Master {
        shutdown: CancellationToken::new(),
        root: directory.path().to_owned(),
        state: directory.path().to_owned(),
        workers: Arc::default(),
        logins: Mutex::default(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = router(master);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
    });
    let result: anyhow::Result<()> = async {
        let rejected = tokio_tungstenite::connect_async(format!("ws://{address}/cpa/v1/ws"))
            .await.expect_err("removed versioned path must reject upgrades");
        assert!(matches!(rejected, tokio_tungstenite::tungstenite::Error::Http(response)
            if response.status().as_u16() == 404));
        let (mut socket, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/")).await?;
        let padding = "x".repeat((64 << 20) + 1);
        socket
            .send(ClientMessage::Text(
                json!({"id":1,"method":"initialize","params":{
                    "clientInfo":{"name":"codex_app_server_daemon","version":env!("CARGO_PKG_VERSION")},
                    "padding":padding
                }})
                    .to_string()
                    .into(),
            ))
            .await?;
        let response = socket
            .next()
            .await
            .context("large RPC response missing")??;
        let response: Value = serde_json::from_str(response.to_text()?)?;
        assert_eq!(response["id"], json!(1));
        assert!(response.get("result").is_some());
        assert_eq!(
            response["result"]["userAgent"],
            json!(get_codex_user_agent())
        );
        assert!(response["result"].get("serverInfo").is_none());
        socket
            .send(ClientMessage::Text(
                json!({"id":2,"method":"cpa/capabilities/read","params":{}})
                    .to_string()
                    .into(),
            ))
            .await?;
        let response = socket
            .next()
            .await
            .context("follow-up RPC response missing")??;
        let response: Value = serde_json::from_str(response.to_text()?)?;
        assert_eq!(response["id"], json!(2));
        assert_eq!(response["result"]["businessNotification"],
        json!("cpa/inference/event"));
        socket.close(None).await?;
        Ok(())
    }
    .await;
    let _ = shutdown_tx.send(());
    server.await??;
    result
}

/// Exercise deletion guards with valid proof even for paths that must be rejected.
#[tokio::test]
async fn cpa_cleanup_rejects_noncanonical_paths_and_conflicting_logins() -> anyhow::Result<()> {
    let temp = tempfile::TempDir::new()?;
    let root = std::fs::canonicalize(temp.path())?;
    let master = Master {
        shutdown: CancellationToken::new(),
        root: root.join("auth"),
        state: root.join("state"),
        workers: Arc::default(),
        logins: Mutex::default(),
    };
    std::fs::create_dir(&master.root)?;
    std::fs::create_dir(&master.state)?;
    let marked = json!({"type":"codex","auth_kind":"oauth","disabled":true,
        "codex_cli":{"enabled":false},"cpa_oauth_cleanup_login_id":"requested"});
    for id in [
        "formal.json",
        "a37a49cd-f7a1-751c-b83b-34f628e839e0.json",
        "a37a49cd-f7a1-451c-083b-34f628e839e0.json",
        "A37A49CD-F7A1-451C-B83B-34F628E839E0.json",
        "a37a49cdf7a1451cb83b34f628e839e0.json",
        "nested/b37a49cd-f7a1-451c-b83b-34f628e839e0.json",
    ] {
        std::fs::create_dir_all(master.root.join(id).parent().unwrap())?;
        std::fs::write(master.root.join(id), serde_json::to_vec(&marked)?)?;
        std::fs::write(master.root.join(format!("{id}.lock")), "")?;
        std::fs::create_dir_all(master.state.join(id))?;
        assert!(
            master.cleanup_oauth_home(id, "requested").await.is_err(),
            "{id}"
        );
        assert!(master.state.join(id).is_dir());
    }
    let id = "d37a49cd-f7a1-451c-b83b-34f628e839e0.json";
    std::fs::write(master.root.join(id), serde_json::to_vec(&marked)?)?;
    std::fs::write(master.root.join(format!("{id}.lock")), "")?;
    std::fs::create_dir(master.state.join(id))?;
    for (login, owner) in [("another", id), ("requested", "formal.json")] {
        *master.logins.lock().await = HashMap::from([(login.into(), owner.into())]);
        assert!(master.cleanup_oauth_home(id, "requested").await.is_err());
        assert!(master.state.join(id).is_dir());
    }
    master.logins.lock().await.clear();
    let (watcher, first, duplicate) = tokio::join!(
        master.reload(None),
        master.cleanup_oauth_home(id, "requested"),
        master.cleanup_oauth_home(id, "requested"),
    );
    watcher?;
    first?;
    duplicate?;
    assert!(!master.state.join(id).try_exists()?);
    assert!(master.state.join("formal.json").is_dir());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cpa_cleanup_never_follows_linked_credentials_locks_or_homes() -> anyhow::Result<()> {
    use std::fs;
    use std::os::unix::fs::symlink;

    let temp = tempfile::TempDir::new()?;
    let root = fs::canonicalize(temp.path())?;
    let master = Master {
        shutdown: CancellationToken::new(),
        root: root.join("auth"),
        state: root.join("state"),
        workers: Arc::default(),
        logins: Mutex::default(),
    };
    fs::create_dir(&master.root)?;
    fs::create_dir(&master.state)?;
    let id = "f37a49cd-f7a1-451c-b83b-34f628e839e0.json";
    let home = master.state.join(id);
    let permanent = master.state.join("formal.json");
    fs::create_dir(&home)?;
    fs::create_dir(&permanent)?;
    fs::write(permanent.join("keep"), "identity")?;
    let file = master.root.join(id);
    let lock = master.root.join(format!("{id}.lock"));
    fs::write(
        &file,
        serde_json::to_vec(&json!({"type":"codex","auth_kind":"oauth",
        "disabled":true,"codex_cli":{"enabled":false},"cpa_oauth_cleanup_login_id":"login"}))?,
    )?;
    fs::write(&lock, "")?;
    for path in [&file, &lock] {
        let original = root.join("original");
        fs::rename(path, &original)?;
        symlink(&original, path)?;
        assert!(master.cleanup_oauth_home(id, "login").await.is_err());
        assert!(home.is_dir());
        fs::remove_file(path)?;
        fs::rename(&original, path)?;
    }
    fs::remove_dir(&home)?;
    symlink(&permanent, &home)?;
    assert!(master.cleanup_oauth_home(id, "login").await.is_err());
    assert!(home.is_symlink());
    assert_eq!(fs::read_to_string(permanent.join("keep"))?, "identity");
    Ok(())
}
