//! The master owns worker homes. CPA owns the disabled placeholder and its sidecar.
use super::Master;
use anyhow::Context;
use anyhow::ensure;
use serde_json::Value;
use std::fs;
use std::fs::File;
use std::path::Path;
use uuid::Uuid;

impl Master {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize OAuth cleanup with watcher reconciliation and worker creation"
    )]
    pub(super) async fn cleanup_oauth_home(&self, id: &str, login: &str) -> anyhow::Result<()> {
        let uuid = id
            .strip_suffix(".json")
            .and_then(|name| Uuid::parse_str(name).ok())
            .context("Expected a temporary UUID credential")?;
        ensure!(
            uuid.get_version_num() == 4
                && uuid.get_variant() == uuid::Variant::RFC4122
                && id == format!("{uuid}.json"),
            "Expected a canonical v4 UUID.json credential"
        );
        ensure!(!login.trim().is_empty(), "cleanupLoginId must be nonempty");

        let mut workers = self.workers.clone().lock_owned().await;
        ensure!(!self.shutdown.is_cancelled(), "Master is stopping");
        let credential = self.root.join(id);
        let home = self.state.join(id);
        ensure!(
            !self.root.starts_with(&home),
            "Worker home overlaps credential storage"
        );
        // Never create or unlink the sidecar. CPA releases it before issuing this RPC.
        let lock = open_regular(&self.root.join(format!("{id}.lock")), true)?;
        lock.try_lock()
            .context("Temporary credential lock unavailable")?;
        verify_placeholder(&credential, login)?;
        // The watcher may already have reaped this worker and forgotten the login.
        // A live, conflicting mapping must never be overridden by a stale request.
        {
            let logins = self.logins.lock().await;
            ensure!(
                !logins
                    .iter()
                    .any(|(key, owner)| (key == login) != (owner == id)),
                "OAuth login does not match the credential"
            );
        }
        if let Some(worker) = workers.get(id) {
            worker.stop().await?;
            workers.remove(id);
        }
        self.logins.lock().await.remove(login);
        let login = login.to_owned();
        // Keep both locks until removal completes even if the RPC client disconnects.
        tokio::task::spawn_blocking(move || {
            let _workers = workers;
            let _lock = lock;
            verify_placeholder(&credential, &login)?;
            remove_home(&home)
        })
        .await?
    }
}

fn open_regular(path: &Path, writable: bool) -> anyhow::Result<File> {
    ensure!(
        fs::symlink_metadata(path)?.is_file() && fs::canonicalize(path)? == path,
        "Expected a regular, non-linked OAuth file"
    );
    let mut options = File::options();
    options.read(true).write(writable);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    ensure!(file.metadata()?.is_file(), "Invalid OAuth file");
    Ok(file)
}

fn verify_placeholder(path: &Path, login: &str) -> anyhow::Result<()> {
    let value: Value = serde_json::from_reader(open_regular(path, false)?)
        .context("Invalid temporary credential JSON")?;
    ensure!(
        value["type"] == "codex"
            && value["auth_kind"] == "oauth"
            && value["disabled"] == true
            && value["codex_cli"]["enabled"] == false
            && value["cpa_oauth_cleanup_login_id"].as_str() == Some(login)
            && [
                "access_token",
                "refresh_token",
                "id_token",
                "tokens",
                "api_key"
            ]
            .iter()
            .all(|key| value[*key].is_null() || value[*key] == ""),
        "Expected a disabled, tokenless Codex OAuth placeholder for this login"
    );
    Ok(())
}

fn remove_home(home: &Path) -> anyhow::Result<()> {
    let metadata = match fs::symlink_metadata(home) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    ensure!(
        metadata.is_dir() && fs::canonicalize(home)? == home,
        "Expected a non-linked temporary worker directory"
    );
    fs::remove_dir_all(home).context("Could not remove temporary OAuth home")
}
