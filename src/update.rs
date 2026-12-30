use std::{
    cmp::Ordering,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering as AtomicOrdering},
        Arc, LazyLock, RwLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Context, Result};
use ed25519_dalek::{Signature, VerifyingKey};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const REPO: &str = "top-modem/sms-gateway";
const BIN_NAME: &str = "sms-gateway";
#[cfg(target_os = "windows")]
const PLATFORM_ASSET: &str = "sms-gateway-x86_64-pc-windows-msvc.exe";
#[cfg(target_os = "windows")]
const MANIFEST_ASSET: &str = "sms-gateway-windows-update.json";
#[cfg(target_os = "windows")]
const SIGNATURE_ASSET: &str = "sms-gateway-windows-update.sig";

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const PLATFORM_ASSET: &str = "sms-gateway-aarch64-unknown-linux-gnu";
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const MANIFEST_ASSET: &str = "sms-gateway-linux-aarch64-update.json";
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const SIGNATURE_ASSET: &str = "sms-gateway-linux-aarch64-update.sig";

#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
const PLATFORM_ASSET: &str = "sms-gateway-x86_64-unknown-linux-gnu";
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
const MANIFEST_ASSET: &str = "sms-gateway-linux-x86_64-update.json";
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
const SIGNATURE_ASSET: &str = "sms-gateway-linux-x86_64-update.sig";

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
const PLATFORM_ASSET: &str = "sms-gateway";
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
const MANIFEST_ASSET: &str = "sms-gateway-update.json";
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
const SIGNATURE_ASSET: &str = "sms-gateway-update.sig";

const FAILED_VERSIONS_FILE: &str = "failed-versions.txt";
const PENDING_SYSTEMD_UPDATE_FILE: &str = "pending-systemd-update.json";
const UPDATE_OK_ENV: &str = "SMS_GATEWAY_UPDATE_OK_FILE";
const MAX_MANIFEST_BYTES: usize = 16 * 1024;
const MAX_UPDATE_ASSET_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct UpdateStatus {
    pub current_version: String,
    pub state: String,
    pub latest_version: Option<String>,
    pub message: Option<String>,
    pub checked_at: Option<String>,
}

static UPDATE_STATUS: LazyLock<RwLock<UpdateStatus>> = LazyLock::new(|| {
    RwLock::new(UpdateStatus {
        current_version: installed_update_version().to_string(),
        state: "idle".to_string(),
        latest_version: None,
        message: None,
        checked_at: None,
    })
});

static UPDATE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// The panel port, bound before the startup update check; the API server takes it over.
static PREBOUND_LISTENER: std::sync::Mutex<Option<tokio::net::TcpListener>> = std::sync::Mutex::new(None);

pub(crate) fn take_prebound_listener() -> Option<tokio::net::TcpListener> {
    PREBOUND_LISTENER.lock().ok()?.take()
}

/// The update helper starts the new version; the browser tab from the first start is still open.
pub(crate) fn launched_by_update_helper() -> bool {
    std::env::var_os(UPDATE_OK_ENV).is_some()
}

/// Shown while the startup update check runs; reloads into the panel once the real server answers.
const CHECKING_PAGE: &str = r#"<!doctype html><html lang="zh"><head><meta charset="utf-8"><title>小牛智卡</title>
<style>body{font-family:sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;margin:0;color:#334155}
.s{width:36px;height:36px;border:4px solid #cbd5e1;border-top-color:#2563eb;border-radius:50%;animation:r 1s linear infinite;margin:0 auto 16px}
@keyframes r{to{transform:rotate(360deg)}}</style></head>
<body><div style="text-align:center"><div class="s"></div><div style="font-size:20px">正在检查更新…</div>
<div style="font-size:13px;color:#94a3b8;margin-top:8px">完成后自动进入管理页面</div></div>
<script>async function poll(){try{const r=await fetch('/',{cache:'no-store'});if(!r.headers.get('x-startup')){location.reload();return}}catch(e){}setTimeout(poll,1000)}setTimeout(poll,1000)</script>
</body></html>"#;

/// Answers every connection with the checking page until stopped, then hands the listener back.
/// One listener throughout: a second handle to the socket never saw new connections on Windows
/// (local test 12-20: the tab hung on "Loading...").
async fn serve_checking_page(listener: tokio::net::TcpListener, mut stop: tokio::sync::oneshot::Receiver<()>) -> tokio::net::TcpListener {
    loop {
        tokio::select! {
            _ = &mut stop => return listener,
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    tokio::spawn(answer_checking_page(stream));
                }
            }
        }
    }
}

async fn answer_checking_page(mut stream: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut request = [0u8; 4096];
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut request)).await;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nX-Startup: checking\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        CHECKING_PAGE.len(),
        CHECKING_PAGE
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

pub fn current_status() -> UpdateStatus {
    UPDATE_STATUS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn set_status(state: &str, latest_version: Option<String>, message: Option<String>) {
    let mut guard = UPDATE_STATUS.write().unwrap_or_else(|e| e.into_inner());
    guard.state = state.to_string();
    if latest_version.is_some() {
        guard.latest_version = latest_version;
    }
    guard.message = message;
    guard.checked_at = Some(chrono::Utc::now().to_rfc3339());
}

pub fn set_disabled() {
    set_status("disabled", None, Some("Automatic updates are disabled in config.toml".to_string()));
}

/// Called once config, database migrations, and HTTP listener bind have succeeded.
/// Signals a waiting update helper (or systemd pending marker) that the new executable started cleanly.
pub fn signal_startup_ready() {
    if let Some(path) = std::env::var_os(UPDATE_OK_ENV) {
        let path = PathBuf::from(path);
        match fs::write(&path, b"ok\n") {
            Ok(()) => log::info!("Signaled update startup verification at {}", path.display()),
            Err(err) => log::warn!("Failed to write update verification sentinel {}: {}", path.display(), err),
        }
    }
    #[cfg(target_os = "linux")]
    clear_pending_systemd_update_marker();
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        cleanup_completed_update_artifacts();
    });
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn cleanup_completed_update_artifacts() {
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(root) = exe.parent() else { return };
    let backup = backup_executable_path(&exe);
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }
    let current_stage = root.join("update-staging").join(installed_update_version());
    if current_stage.exists() {
        let _ = fs::remove_dir_all(&current_stage);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingSystemdUpdate {
    version: String,
    target_exe: PathBuf,
    backup_exe: PathBuf,
    db_path: PathBuf,
    db_backup: PathBuf,
    staging_dir: PathBuf,
    work_dir: PathBuf,
    launch_args: Vec<String>,
    boot_started: bool,
}

fn pending_systemd_update_path(root: &Path) -> PathBuf {
    root.join("update-staging").join(PENDING_SYSTEMD_UPDATE_FILE)
}

#[cfg(target_os = "linux")]
fn is_systemd_managed() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
}

#[cfg(target_os = "linux")]
fn has_pending_systemd_update() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let Some(root) = exe.parent() else { return false };
    pending_systemd_update_path(root).is_file()
}

#[cfg(target_os = "linux")]
fn clear_pending_systemd_update_marker() {
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(root) = exe.parent() else { return };
    let marker = pending_systemd_update_path(root);
    if marker.exists() {
        let _ = fs::remove_file(&marker);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PendingRollbackAction {
    None,
    ArmedForCurrentBoot,
    RolledBack(String),
}

fn process_pending_systemd_update(root: &Path) -> Result<PendingRollbackAction> {
    let marker = pending_systemd_update_path(root);
    if !marker.is_file() {
        return Ok(PendingRollbackAction::None);
    }
    let raw = fs::read_to_string(&marker).context("failed to read pending systemd update marker")?;
    let mut pending: PendingSystemdUpdate =
        serde_json::from_str(&raw).context("invalid pending systemd update marker")?;

    if !pending.boot_started {
        pending.boot_started = true;
        fs::write(&marker, serde_json::to_vec_pretty(&pending)?)?;
        return Ok(PendingRollbackAction::ArmedForCurrentBoot);
    }

    // The updated binary already attempted startup and crashed before signal_startup_ready().
    let _ = record_failed_version(root, &pending.version);
    if pending.backup_exe.is_file() {
        if pending.target_exe.exists() {
            let _ = fs::remove_file(&pending.target_exe);
        }
        fs::rename(&pending.backup_exe, &pending.target_exe)
            .context("failed to restore previous executable during systemd rollback")?;
        ensure_executable(&pending.target_exe)?;
    }
    if pending.db_backup.is_file() {
        restore_database_snapshot(&pending.db_path, &pending.db_backup)?;
        let _ = fs::remove_file(&pending.db_backup);
    }
    let _ = fs::remove_file(&marker);
    Ok(PendingRollbackAction::RolledBack(pending.version))
}

/// Called early at process startup (before `db_init`) on Linux to arm or roll back a pending
/// `systemd` in-place update. If a rollback occurs, this function re-execs the restored binary.
pub fn check_pending_systemd_rollback() {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;

        let Ok(exe) = std::env::current_exe() else { return };
        let Some(root) = exe.parent() else { return };
        let marker = pending_systemd_update_path(root);
        let pending_snapshot = fs::read_to_string(&marker)
            .ok()
            .and_then(|s| serde_json::from_str::<PendingSystemdUpdate>(&s).ok());

        match process_pending_systemd_update(root) {
            Ok(PendingRollbackAction::None) => {}
            Ok(PendingRollbackAction::ArmedForCurrentBoot) => {
                log::info!("Pending systemd update armed; waiting for startup verification");
            }
            Ok(PendingRollbackAction::RolledBack(version)) => {
                log::error!(
                    "Systemd update {} failed startup verification; rolled back binary and DB, re-execing previous version",
                    version
                );
                if let Some(pending) = pending_snapshot {
                    let mut cmd = Command::new(&pending.target_exe);
                    cmd.args(&pending.launch_args).current_dir(&pending.work_dir);
                    let err = cmd.exec();
                    log::error!("Failed to re-exec rolled-back binary: {}", err);
                    std::process::exit(1);
                }
            }
            Err(err) => {
                log::warn!("Could not process pending systemd update marker: {:#}", err);
                let _ = fs::remove_file(&marker);
            }
        }
    }
}

fn backup_executable_path(current_exe: &Path) -> PathBuf {
    let mut name = current_exe
        .file_name()
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from("sms-gateway.exe"));
    name.push(".previous");
    current_exe.with_file_name(name)
}

fn failed_versions_path(root: &Path) -> PathBuf {
    root.join("update-staging").join(FAILED_VERSIONS_FILE)
}

fn is_failed_version(root: &Path, version: &str) -> bool {
    fs::read_to_string(failed_versions_path(root))
        .map(|content| content.lines().any(|line| line.trim() == version))
        .unwrap_or(false)
}

fn record_failed_version(root: &Path, version: &str) -> Result<()> {
    let path = failed_versions_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if is_failed_version(root, version) {
        return Ok(());
    }
    use std::io::Write;
    let mut file = fs::OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(file, "{}", version)?;
    Ok(())
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn restore_database_snapshot(db_path: &Path, db_backup: &Path) -> Result<()> {
    if !db_backup.is_file() {
        return Err(anyhow!("database backup {} is missing", db_backup.display()));
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = sqlite_sidecar_path(db_path, suffix);
        if sidecar.exists() {
            let _ = fs::remove_file(&sidecar);
        }
    }
    fs::copy(db_backup, db_path).context("failed to restore database snapshot")?;
    Ok(())
}

#[derive(Debug, Clone, structopt::StructOpt)]
pub struct ApplyUpdateArgs {
    #[structopt(long = "version")]
    pub version: String,
    #[structopt(long = "target-exe", parse(from_os_str))]
    pub target_exe: PathBuf,
    #[structopt(long = "staged-exe", parse(from_os_str))]
    pub staged_exe: PathBuf,
    #[structopt(long = "backup-exe", parse(from_os_str))]
    pub backup_exe: PathBuf,
    #[structopt(long = "db-path", parse(from_os_str))]
    pub db_path: PathBuf,
    #[structopt(long = "db-backup", parse(from_os_str))]
    pub db_backup: PathBuf,
    #[structopt(long = "staging-dir", parse(from_os_str))]
    pub staging_dir: PathBuf,
    #[structopt(long = "work-dir", parse(from_os_str))]
    pub work_dir: PathBuf,
    #[structopt(last = true)]
    pub launch_args: Vec<String>,
}

pub fn apply_windows_update(args: &ApplyUpdateArgs) -> Result<()> {
    // The first start of a build that encrypts the database rewrites it before it can answer.
    apply_windows_update_with_timeouts(args, Duration::from_secs(30), Duration::from_secs(120))
}

fn retry_until<T, F>(timeout: Duration, interval: Duration, mut op: F) -> Result<T>
where
    F: FnMut() -> Result<T>,
{
    let deadline = Instant::now() + timeout;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err);
                }
                std::thread::sleep(interval);
            }
        }
    }
}

fn apply_windows_update_with_timeouts(
    args: &ApplyUpdateArgs,
    swap_timeout: Duration,
    verify_timeout: Duration,
) -> Result<()> {
    let root = args
        .target_exe
        .parent()
        .context("target executable has no parent directory")?;
    if args.backup_exe.exists() {
        let _ = fs::remove_file(&args.backup_exe);
    }
    retry_until(swap_timeout, Duration::from_millis(250), || {
        swap_staged_executable(&args.target_exe, &args.staged_exe, &args.backup_exe)
    })
    .context("failed to replace running executable after waiting for parent exit")?;

    // Brief pause so SQLite file handles from the exiting parent are fully released.
    std::thread::sleep(Duration::from_millis(300));

    let verify_file = args.staging_dir.join("startup-ok");
    if verify_file.exists() {
        let _ = fs::remove_file(&verify_file);
    }

    let mut child = Command::new(&args.target_exe)
        .args(&args.launch_args)
        .current_dir(&args.work_dir)
        .env(UPDATE_OK_ENV, &verify_file)
        .spawn()
        .context("failed to launch updated executable")?;

    let deadline = Instant::now() + verify_timeout;
    let mut verified = false;
    while Instant::now() < deadline {
        if verify_file.exists() {
            verified = true;
            break;
        }
        if child.try_wait()?.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    if verified {
        let _ = fs::remove_file(&verify_file);
        let _ = fs::remove_file(&args.backup_exe);
        let _ = fs::remove_file(&args.db_backup);
        let _ = fs::remove_dir_all(&args.staging_dir);
        return Ok(());
    }

    // Candidate failed startup verification or exited early: roll back exe + database.
    let _ = child.kill();
    let _ = child.wait();
    let _ = record_failed_version(root, &args.version);

    retry_until(Duration::from_secs(10), Duration::from_millis(200), || {
        if args.target_exe.exists() {
            fs::remove_file(&args.target_exe)?;
        }
        fs::rename(&args.backup_exe, &args.target_exe)?;
        Ok(())
    })
    .context("failed to restore previous executable during rollback")?;

    if args.db_backup.is_file() {
        retry_until(Duration::from_secs(10), Duration::from_millis(200), || {
            restore_database_snapshot(&args.db_path, &args.db_backup)
        })
        .context("failed to restore database snapshot during rollback")?;
        let _ = fs::remove_file(&args.db_backup);
    }

    let _ = Command::new(&args.target_exe)
        .args(&args.launch_args)
        .current_dir(&args.work_dir)
        .spawn();

    Err(anyhow!(
        "updated version {} failed startup verification and was rolled back",
        args.version
    ))
}

fn installed_update_version() -> &'static str {
    option_env!("SMS_GATEWAY_UPDATE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn release_version(tag: &str) -> Result<semver::Version> {
    let version = tag.strip_prefix("portable-v").or_else(|| tag.strip_prefix('v')).unwrap_or(tag);
    semver::Version::parse(version).context("invalid release version")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedManifest {
    version: String,
    asset: String,
    size: u64,
    sha256: String,
}

fn verify_platform_manifest(
    bytes: &[u8], signature: &[u8], public_key: &[u8; 32], tag: &str, current: &str,
) -> Result<SignedManifest> {
    let key = VerifyingKey::from_bytes(public_key).context("invalid update verification key")?;
    let signature = Signature::from_slice(signature).context("invalid manifest signature")?;
    key.verify_strict(bytes, &signature).context("manifest signature verification failed")?;
    let manifest: SignedManifest = serde_json::from_slice(bytes).context("invalid update manifest")?;
    let release = release_version(tag)?;
    let version = semver::Version::parse(&manifest.version).context("invalid manifest version")?;
    let installed = semver::Version::parse(current).context("invalid installed version")?;
    if !release.pre.is_empty() || !version.pre.is_empty() || version != release || version <= installed {
        return Err(anyhow!("release is not a newer matching stable version"));
    }
    if manifest.asset != PLATFORM_ASSET || manifest.size == 0 || manifest.size > MAX_UPDATE_ASSET_BYTES as u64 {
        return Err(anyhow!("invalid platform update asset or size (expected {})", PLATFORM_ASSET));
    }
    let hash = hex::decode(&manifest.sha256).context("invalid asset checksum")?;
    if hash.len() != 32 {
        return Err(anyhow!("invalid asset checksum length"));
    }
    Ok(manifest)
}

fn verify_platform_asset(manifest: &SignedManifest, bytes: &[u8]) -> Result<()> {
    if bytes.len() as u64 != manifest.size || hex::encode(Sha256::digest(bytes)) != manifest.sha256.to_ascii_lowercase() {
        return Err(anyhow!("update asset size or checksum mismatch"));
    }
    Ok(())
}

async fn snapshot_database(pool: &sqlx::SqlitePool, destination: &Path) -> Result<()> {
    snapshot_database_with_key(pool, destination, crate::db::database_key()).await
}

/// The copy of an encrypted database is encrypted with the same key.
async fn snapshot_database_with_key(pool: &sqlx::SqlitePool, destination: &Path, key: Option<&str>) -> Result<()> {
    if destination.exists() {
        return Err(anyhow!("database backup already exists"));
    }
    let path = destination.to_str().context("database backup path is not valid Unicode")?;
    match key {
        Some(key) => {
            let mut conn = pool.acquire().await?;
            sqlx::query("ATTACH DATABASE ?1 AS snapshot KEY ?2").bind(path).bind(key).execute(&mut *conn).await?;
            let exported = sqlx::query("SELECT sqlcipher_export('snapshot')").execute(&mut *conn).await;
            sqlx::query("DETACH DATABASE snapshot").execute(&mut *conn).await?;
            exported.context("failed to snapshot database")?;
        }
        None => {
            sqlx::query("VACUUM INTO ?").bind(path).execute(pool).await.context("failed to snapshot database")?;
        }
    }
    Ok(())
}

fn swap_staged_executable(current: &Path, staged: &Path, backup: &Path) -> Result<()> {
    let parent = current.parent().context("executable has no parent directory")?;
    if backup.parent() != Some(parent) || backup.exists() || !current.is_file() || !staged.is_file() {
        return Err(anyhow!("invalid executable or backup path"));
    }
    let candidate = parent.join(format!(".sms-gateway-update-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut source = fs::File::open(staged)?;
        let mut target = fs::OpenOptions::new().write(true).create_new(true).open(&candidate)?;
        std::io::copy(&mut source, &mut target)?;
        target.sync_all()?;
        drop(target);
        ensure_executable(&candidate)?;
        fs::rename(current, backup).context("failed to save previous executable")?;
        if let Err(error) = fs::rename(&candidate, current) {
            match fs::rename(backup, current) {
                Ok(()) => return Err(error).context("failed to install staged executable; previous executable restored"),
                Err(restore_error) => return Err(anyhow!("failed to install staged executable: {}; failed to restore previous executable: {}", error, restore_error)),
            }
        }
        Ok(())
    })();
    if candidate.exists() {
        let _ = fs::remove_file(candidate);
    }
    result
}

fn stage_platform_release(root: &Path, version: &str, manifest: &[u8], signature: &[u8], payload: &[u8]) -> Result<PathBuf> {
    let version = semver::Version::parse(version).context("invalid staged version")?;
    if !version.pre.is_empty() || !version.build.is_empty() {
        return Err(anyhow!("staged version must be stable"));
    }
    let staging = root.join("update-staging");
    fs::create_dir_all(&staging).context("failed to create update staging directory")?;
    let destination = staging.join(version.to_string());
    if destination.exists() {
        for (name, expected) in [(MANIFEST_ASSET, manifest), (SIGNATURE_ASSET, signature), (PLATFORM_ASSET, payload)] {
            let path = destination.join(name);
            if fs::metadata(&path)?.len() != expected.len() as u64 || fs::read(&path)? != expected {
                return Err(anyhow!("existing staged update does not match verified release"));
            }
        }
        ensure_executable(&destination.join(PLATFORM_ASSET))?;
        return Ok(destination);
    }
    let dir = staging.join(format!("partial-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).context("failed to create unique update directory")?;
    let result = (|| -> Result<()> {
        fs::write(dir.join(MANIFEST_ASSET), manifest)?;
        fs::write(dir.join(SIGNATURE_ASSET), signature)?;
        let exe_path = dir.join(PLATFORM_ASSET);
        fs::write(&exe_path, payload)?;
        ensure_executable(&exe_path)?;
        fs::rename(&dir, &destination)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&dir);
        return Err(error.context("failed to stage verified update"));
    }
    Ok(destination)
}

#[cfg(test)]
mod signed_release_tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn release_repository_is_the_project_origin() {
        assert_eq!(REPO, "top-modem/sms-gateway");
    }

    #[test]
    fn local_build_version_is_valid_semver() {
        assert!(semver::Version::parse(installed_update_version()).is_ok());
    }

    #[test]
    fn signed_manifest_and_asset_reject_tampering_and_bad_versions() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let payload = b"test executable";
        let manifest = format!(r#"{{"version":"0.3.6","asset":"{}","size":{},"sha256":"{}"}}"#,
            PLATFORM_ASSET, payload.len(), hex::encode(Sha256::digest(payload)));
        let signature = key.sign(manifest.as_bytes()).to_bytes();
        let public_key = key.verifying_key().to_bytes();
        let checked = verify_platform_manifest(manifest.as_bytes(), &signature, &public_key, "v0.3.6", "0.3.5").unwrap();
        assert!(verify_platform_asset(&checked, payload).is_ok());
        assert!(verify_platform_asset(&checked, b"wrong").is_err());
        assert!(verify_platform_manifest(b"{}", &signature, &public_key, "v0.3.6", "0.3.5").is_err());
        assert!(verify_platform_manifest(manifest.as_bytes(), &signature, &public_key, "v0.3.7", "0.3.5").is_err());
        assert!(verify_platform_manifest(manifest.as_bytes(), &signature, &public_key, "v0.3.6", "0.3.6").is_err());
        assert!(verify_platform_manifest(manifest.as_bytes(), &signature, &public_key, "v0.3.6-beta", "0.3.5").is_err());
        assert!(verify_platform_manifest(manifest.as_bytes(), &signature, &public_key, "portable-v0.3.6", "0.3.5").is_ok());
    }

    #[test]
    fn release_assets_must_be_unique_and_hosted_on_github() {
        let asset = || Asset { name: PLATFORM_ASSET.into(), browser_download_url: "https://github.com/example/releases/download/v1/file.exe".into() };
        let mut release = Release { tag_name: "v0.3.6".into(), assets: vec![asset()], draft: false, prerelease: false };
        assert!(release_asset(&release, PLATFORM_ASSET).is_ok());
        release.assets.push(asset());
        assert!(release_asset(&release, PLATFORM_ASSET).is_err());
        release.assets.pop();
        release.assets[0].browser_download_url = "http://github.com/file.exe".into();
        assert!(release_asset(&release, PLATFORM_ASSET).is_err());
        release.assets[0].browser_download_url = "https://evil.example/file.exe".into();
        assert!(release_asset(&release, PLATFORM_ASSET).is_err());
    }

    #[test]
    fn selects_only_the_newest_published_portable_release() {
        let mk_assets = || vec![
            Asset { name: MANIFEST_ASSET.into(), browser_download_url: "https://github.com/x/m".into() },
            Asset { name: SIGNATURE_ASSET.into(), browser_download_url: "https://github.com/x/s".into() },
        ];
        let release = |tag: &str, draft: bool, prerelease: bool, with_platform: bool| Release {
            tag_name: tag.into(),
            assets: if with_platform { mk_assets() } else { vec![] },
            draft,
            prerelease,
        };
        let releases = vec![
            release("v99.0.0", false, false, true),
            release("portable-v0.3.20", true, false, true),
            release("portable-v0.3.19", false, true, true),
            release("portable-v0.3.15", false, false, false), // missing this platform's manifest/sig
            release("portable-v0.3.10", false, false, true),
            release("portable-v0.3.12", false, false, true),
        ];
        assert_eq!(select_portable_release(releases).unwrap().tag_name, "portable-v0.3.12");
    }

    #[tokio::test]
    async fn bounded_download_rejects_oversized_response() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_bytes(vec![1; 65]))
            .mount(&server).await;
        let client = Client::new();
        assert!(download_bounded(&client, &server.uri(), 64).await.is_err());
        assert_eq!(download_bounded(&client, &server.uri(), 65).await.unwrap().len(), 65);
    }

    #[tokio::test]
    async fn database_snapshot_includes_wal_and_does_not_overwrite() {
        use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
        let root = std::env::temp_dir().join(format!("sms-gateway-db-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let source = root.join("database.db");
        let backup = root.join("backup.db");
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(
            SqliteConnectOptions::new().filename(&source).create_if_missing(true).journal_mode(SqliteJournalMode::Wal),
        ).await.unwrap();
        sqlx::query("CREATE TABLE sample (value TEXT)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO sample VALUES ('before')").execute(&pool).await.unwrap();
        snapshot_database(&pool, &backup).await.unwrap();
        assert!(snapshot_database(&pool, &backup).await.is_err());
        sqlx::query("INSERT INTO sample VALUES ('after')").execute(&pool).await.unwrap();
        let saved = SqlitePoolOptions::new().max_connections(1).connect_with(
            SqliteConnectOptions::new().filename(&backup).read_only(true),
        ).await.unwrap();
        let values: Vec<String> = sqlx::query_scalar("SELECT value FROM sample ORDER BY value").fetch_all(&saved).await.unwrap();
        assert_eq!(values, vec!["before"]);
        saved.close().await;
        pool.close().await;
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn checking_page_hands_its_listener_to_the_real_server() {
        async fn get(address: std::net::SocketAddr) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut response = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await.unwrap().unwrap();
            String::from_utf8_lossy(&response).into_owned()
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let page = tokio::spawn(serve_checking_page(listener, stopped));
        let first = get(address).await;
        assert!(first.contains("X-Startup: checking") && first.contains("正在检查更新"), "{first}");
        stop.send(()).unwrap();
        let listener = page.await.unwrap();
        let app = axum::Router::new().fallback(|| async { "panel" });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let second = get(address).await;
        assert!(second.ends_with("panel") && !second.contains("X-Startup"), "{second}");
    }

    #[tokio::test]
    async fn encrypted_database_snapshot_needs_the_key() {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        let root = std::env::temp_dir().join(format!("sms-gateway-db-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let source = root.join("database.db");
        let backup = root.join("backup.db");
        let keyed = |path: &Path| SqliteConnectOptions::new().filename(path).create_if_missing(true).pragma("key", "'k1'");
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(keyed(&source)).await.unwrap();
        sqlx::query("CREATE TABLE sample (value TEXT)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO sample VALUES ('secret')").execute(&pool).await.unwrap();
        snapshot_database_with_key(&pool, &backup, Some("k1")).await.unwrap();
        pool.close().await;
        assert_ne!(&fs::read(&backup).unwrap()[..16], b"SQLite format 3\0");
        let saved = SqlitePoolOptions::new().max_connections(1).connect_with(keyed(&backup)).await.unwrap();
        let values: Vec<String> = sqlx::query_scalar("SELECT value FROM sample").fetch_all(&saved).await.unwrap();
        assert_eq!(values, vec!["secret"]);
        saved.close().await;
        let plain = SqlitePoolOptions::new().max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&backup)).await;
        let readable = match plain {
            Ok(plain) => {
                let readable = sqlx::query("SELECT count(*) FROM sqlite_master").fetch_one(&plain).await.is_ok();
                plain.close().await;
                readable
            }
            Err(_) => false,
        };
        assert!(!readable);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn executable_swap_preserves_backup_and_never_overwrites_it() {
        let root = std::env::temp_dir().join(format!("sms-gateway-swap-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let current = root.join("gateway.exe");
        let staged = root.join("candidate.exe");
        let backup = root.join("gateway.previous.exe");
        fs::write(&current, b"old").unwrap();
        fs::write(&staged, b"new").unwrap();
        swap_staged_executable(&current, &staged, &backup).unwrap();
        assert_eq!(fs::read(&current).unwrap(), b"new");
        assert_eq!(fs::read(&backup).unwrap(), b"old");
        assert!(swap_staged_executable(&current, &staged, &backup).is_err());
        assert_eq!(fs::read(&current).unwrap(), b"new");
        assert_eq!(fs::read(&backup).unwrap(), b"old");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staging_preserves_existing_data_and_writes_all_signed_files() {
        let root = std::env::temp_dir().join(format!("sms-gateway-update-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("config.toml"), b"original").unwrap();
        let staged = stage_platform_release(&root, "0.3.6", b"manifest", b"signature", b"executable").unwrap();
        assert_eq!(fs::read(root.join("config.toml")).unwrap(), b"original");
        assert_eq!(fs::read(staged.join(MANIFEST_ASSET)).unwrap(), b"manifest");
        assert_eq!(fs::read(staged.join(SIGNATURE_ASSET)).unwrap(), b"signature");
        assert_eq!(fs::read(staged.join(PLATFORM_ASSET)).unwrap(), b"executable");
        assert_eq!(stage_platform_release(&root, "0.3.6", b"manifest", b"signature", b"executable").unwrap(), staged);
        assert!(stage_platform_release(&root, "0.3.6", b"manifest", b"signature", b"changed").is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn systemd_pending_update_arms_then_rolls_back_on_second_boot() {
        let root = std::env::temp_dir().join(format!("sms-gateway-systemd-rb-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("update-staging")).unwrap();
        let target = root.join("sms-gateway");
        let backup = root.join("sms-gateway.previous");
        let db = root.join("data.db");
        let db_backup = root.join("db-backup.db");
        fs::write(&target, b"broken-new").unwrap();
        fs::write(&backup, b"good-old").unwrap();
        fs::write(&db, b"broken-db").unwrap();
        fs::write(&db_backup, b"good-db").unwrap();

        let pending = PendingSystemdUpdate {
            version: "0.4.9".into(),
            target_exe: target.clone(),
            backup_exe: backup.clone(),
            db_path: db.clone(),
            db_backup: db_backup.clone(),
            staging_dir: root.join("update-staging").join("0.4.9"),
            work_dir: root.clone(),
            launch_args: vec![],
            boot_started: false,
        };
        fs::write(
            pending_systemd_update_path(&root),
            serde_json::to_vec(&pending).unwrap(),
        )
        .unwrap();

        // First boot arms the pending marker.
        assert_eq!(
            process_pending_systemd_update(&root).unwrap(),
            PendingRollbackAction::ArmedForCurrentBoot
        );
        // Second boot without signal_startup_ready triggers rollback + failed-version record.
        assert_eq!(
            process_pending_systemd_update(&root).unwrap(),
            PendingRollbackAction::RolledBack("0.4.9".into())
        );
        assert_eq!(fs::read(&target).unwrap(), b"good-old");
        assert_eq!(fs::read(&db).unwrap(), b"good-db");
        assert!(is_failed_version(&root, "0.4.9"));
        assert!(!pending_systemd_update_path(&root).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn staged_executable_smoke_check_rejects_corrupt_and_accepts_valid_binary() {
        let root = std::env::temp_dir().join(format!("sms-gateway-smoke-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();

        let bad_bin = root.join("bad-bin");
        fs::write(&bad_bin, b"not-a-valid-elf-binary").unwrap();
        assert!(verify_staged_executable_runnable(&bad_bin).await.is_err());

        let good_bin = root.join("good-bin");
        fs::write(&good_bin, "#!/bin/sh\necho sms-gateway 0.3.5\n").unwrap();
        verify_staged_executable_runnable(&good_bin).await.unwrap();

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_versions_are_recorded_and_skipped() {
        let root = std::env::temp_dir().join(format!("sms-gateway-fail-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        assert!(!is_failed_version(&root, "0.3.9"));
        record_failed_version(&root, "0.3.9").unwrap();
        record_failed_version(&root, "0.3.9").unwrap();
        assert!(is_failed_version(&root, "0.3.9"));
        assert!(!is_failed_version(&root, "0.3.10"));
        let content = fs::read_to_string(failed_versions_path(&root)).unwrap();
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines, vec!["0.3.9"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn database_restore_replaces_file_and_clears_wal_sidecars() {
        let root = std::env::temp_dir().join(format!("sms-gateway-restore-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let db = root.join("data.db");
        let wal = sqlite_sidecar_path(&db, "-wal");
        let shm = sqlite_sidecar_path(&db, "-shm");
        let backup = root.join("backup.db");
        fs::write(&db, b"corrupted").unwrap();
        fs::write(&wal, b"stale-wal").unwrap();
        fs::write(&shm, b"stale-shm").unwrap();
        fs::write(&backup, b"good-snapshot").unwrap();
        restore_database_snapshot(&db, &backup).unwrap();
        assert_eq!(fs::read(&db).unwrap(), b"good-snapshot");
        assert!(!wal.exists());
        assert!(!shm.exists());
        fs::remove_dir_all(root).unwrap();
    }
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

fn select_portable_release(releases: Vec<Release>) -> Option<Release> {
    releases
        .into_iter()
        .filter(|release| {
            !release.draft
                && !release.prerelease
                && release.tag_name.starts_with("portable-v")
                && release.assets.iter().any(|a| a.name == MANIFEST_ASSET)
                && release.assets.iter().any(|a| a.name == SIGNATURE_ASSET)
        })
        .filter_map(|release| {
            let version = release_version(&release.tag_name).ok()?;
            if !version.pre.is_empty() || !version.build.is_empty() {
                return None;
            }
            Some((version, release))
        })
        .max_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, release)| release)
}

fn release_asset<'a>(release: &'a Release, name: &str) -> Result<&'a Asset> {
    let mut matches = release.assets.iter().filter(|asset| asset.name == name);
    let asset = matches.next().ok_or_else(|| anyhow!("release is missing {}", name))?;
    if matches.next().is_some() {
        return Err(anyhow!("release contains duplicate {} assets", name));
    }
    let url = reqwest::Url::parse(&asset.browser_download_url).context("invalid release asset URL")?;
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return Err(anyhow!("invalid release asset host"));
    }
    Ok(asset)
}

async fn download_bounded(client: &Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    if response.content_length().is_some_and(|size| size > limit as u64) {
        return Err(anyhow!("release asset exceeds size limit"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(anyhow!("release asset exceeds size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
struct StagedUpdate {
    version: String,
    staging_dir: PathBuf,
    staged_exe: PathBuf,
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
async fn check_and_stage_platform_release() -> Result<Option<StagedUpdate>> {
    set_status("checking", None, None);
    let encoded_key = option_env!("SMS_GATEWAY_UPDATE_PUBLIC_KEY")
        .ok_or_else(|| anyhow!("update verification key is not configured in this build"))?;
    let key: [u8; 32] = hex::decode(encoded_key.trim())
        .context("invalid update verification key")?
        .try_into()
        .map_err(|_| anyhow!("update verification key must be 32 bytes"))?;
    let client = Client::builder()
        .user_agent(format!("{}/{}", BIN_NAME, env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() >= 5
                || url.scheme() != "https"
                || !matches!(
                    url.host_str(),
                    Some(
                        "github.com"
                            | "api.github.com"
                            | "objects.githubusercontent.com"
                            | "release-assets.githubusercontent.com"
                    )
                )
            {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .build()?;
    let url = format!("https://api.github.com/repos/{}/releases?per_page=100", REPO);
    let releases = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json::<Vec<Release>>()
        .await?;
    let Some(release) = select_portable_release(releases) else {
        set_status(
            "up_to_date",
            None,
            Some(format!("No published {} portable release found", std::env::consts::OS)),
        );
        return Ok(None);
    };
    let latest = release_version(&release.tag_name)?;
    let current = semver::Version::parse(installed_update_version())?;
    if !latest.pre.is_empty() || latest <= current {
        set_status("up_to_date", Some(latest.to_string()), None);
        return Ok(None);
    }

    let executable = std::env::current_exe().context("failed to locate current executable")?;
    let root = executable
        .parent()
        .ok_or_else(|| anyhow!("executable has no parent directory"))?;
    let latest_str = latest.to_string();
    if is_failed_version(root, &latest_str) {
        log::warn!("Skipping update {}: previous installation attempt rolled back", latest_str);
        set_status(
            "skipped_failed",
            Some(latest_str),
            Some("Skipped because a previous startup attempt for this version rolled back".into()),
        );
        return Ok(None);
    }

    set_status("downloading", Some(latest_str.clone()), None);
    let manifest_bytes = download_bounded(
        &client,
        &release_asset(&release, MANIFEST_ASSET)?.browser_download_url,
        MAX_MANIFEST_BYTES,
    )
    .await?;
    let signature = download_bounded(
        &client,
        &release_asset(&release, SIGNATURE_ASSET)?.browser_download_url,
        64,
    )
    .await?;
    let manifest = verify_platform_manifest(
        &manifest_bytes,
        &signature,
        &key,
        &release.tag_name,
        installed_update_version(),
    )?;
    let asset = release_asset(&release, &manifest.asset)?;
    let payload = download_bounded(
        &client,
        &asset.browser_download_url,
        MAX_UPDATE_ASSET_BYTES,
    )
    .await?;
    verify_platform_asset(&manifest, &payload)?;
    let staging_dir = stage_platform_release(root, &manifest.version, &manifest_bytes, &signature, &payload)?;
    let staged_exe = staging_dir.join(PLATFORM_ASSET);
    log::info!(
        "Verified {} update {} staged at {}",
        std::env::consts::OS,
        manifest.version,
        staging_dir.display()
    );
    set_status(
        "staged",
        Some(manifest.version.clone()),
        Some("Verified update downloaded; waiting for gateway idle".into()),
    );
    Ok(Some(StagedUpdate {
        version: manifest.version,
        staging_dir,
        staged_exe,
    }))
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
async fn gateway_busy_reason(modem_manager: &crate::modem::ModemManager, strict: bool) -> Option<&'static str> {
    for modem in modem_manager.all_modems().await {
        if modem.is_esim_mode().await {
            return Some("eSIM operation in progress");
        }
        if modem.in_call_or_ussd().await {
            return Some("call or USSD in progress");
        }
        if strict && !modem.is_idle().await {
            return Some("modem command in progress");
        }
    }
    if strict
        && crate::db::FirefoxPlatformItem::has_any_waiting_items()
            .await
            .unwrap_or(false)
    {
        return Some("platform order waiting for SMS or voice call");
    }
    None
}

/// With 128 ports some command or order is nearly always pending (UK 12-18: a staged update waited
/// until the gateway was closed, twice); after this long only calls, USSD and eSIM hold it back.
#[cfg(any(target_os = "windows", target_os = "linux"))]
const STRICT_IDLE_WAIT: Duration = Duration::from_secs(600);

/// Checks for a release before the modems start; a newer one is installed right away, so closing
/// and reopening the gateway is enough to update it.
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub(crate) async fn update_at_startup(server_address: &str, launch_args: Vec<String>) {
    // Started by the update helper or pending systemd exec: reach signal_startup_ready() promptly.
    if launched_by_update_helper() {
        return;
    }
    #[cfg(target_os = "linux")]
    if has_pending_systemd_update() {
        return;
    }
    if UPDATE_IN_PROGRESS.swap(true, AtomicOrdering::SeqCst) {
        return;
    }
    // UK 12-20: the browser opened before the panel listened and showed ERR_CONNECTION_REFUSED.
    let page = match tokio::net::TcpListener::bind(server_address).await {
        Ok(listener) => {
            let (stop, stopped) = tokio::sync::oneshot::channel();
            Some((stop, tokio::spawn(serve_checking_page(listener, stopped))))
        }
        // Another instance holds the port: the API bind reports it; do not update under it.
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            UPDATE_IN_PROGRESS.store(false, AtomicOrdering::SeqCst);
            return;
        }
        Err(_) => None,
    };
    log::info!("Checking for a {} update before starting the modems", std::env::consts::OS);
    match tokio::time::timeout(Duration::from_secs(90), check_and_stage_platform_release()).await {
        Ok(Ok(Some(staged))) => {
            // Release the prebound listener before exec/swap so the updated binary can bind the port cleanly.
            let page_stopped = if let Some((stop, task)) = page {
                let _ = stop.send(());
                let _ = task.await;
                true
            } else {
                false
            };
            if let Err(error) = apply_staged_update(&staged, &launch_args).await {
                log::warn!("Automatic update {} could not be applied: {:#}", staged.version, error);
                set_status("error", Some(staged.version.clone()), Some(format!("{:#}", error)));
            }
            let _ = page_stopped;
            UPDATE_IN_PROGRESS.store(false, AtomicOrdering::SeqCst);
            return;
        }
        Ok(Ok(None)) => {}
        Ok(Err(error)) => {
            log::warn!("Automatic update check failed: {:#}", error);
            set_status("error", None, Some(format!("{:#}", error)));
        }
        Err(_) => {
            log::warn!("Automatic update check timed out; starting without it");
            set_status("error", None, Some("update check timed out".into()));
        }
    }
    if let Some((stop, task)) = page {
        let _ = stop.send(());
        if let Ok(listener) = task.await {
            if let Ok(mut slot) = PREBOUND_LISTENER.lock() {
                *slot = Some(listener);
            }
        }
    }
    UPDATE_IN_PROGRESS.store(false, AtomicOrdering::SeqCst);
}

/// Smoke-test a staged executable (`--version`) before swapping it over the running binary.
/// Catches wrong architecture, missing shared libraries / glibc mismatches, or corrupt binaries
/// before touching the live executable or closing the database pool.
#[cfg(target_os = "linux")]
async fn verify_staged_executable_runnable(path: &Path) -> Result<()> {
    ensure_executable(path)?;
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(path)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| anyhow!("staged executable --version smoke check timed out"))?
    .with_context(|| format!("failed to execute staged binary {}", path.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "staged executable --version exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

/// Applies the staged release and restarts the gateway; returns only on failure.
#[cfg(any(target_os = "windows", target_os = "linux"))]
async fn apply_staged_update(staged: &StagedUpdate, launch_args: &[String]) -> Result<()> {
    set_status(
        "applying",
        Some(staged.version.clone()),
        Some(format!("Applying verified update {} and restarting", staged.version)),
    );
    crate::platform_auto::remove_numbers_on_exit().await;

    let target_exe = std::env::current_exe().context("failed to locate current executable")?;
    let backup_exe = backup_executable_path(&target_exe);
    let work_dir = std::env::current_dir().context("failed to resolve working directory")?;
    let db_path = {
        let p = crate::db::database_file_path();
        if p.is_absolute() { p } else { work_dir.join(p) }
    };
    let db_backup = staged.staging_dir.join("db-backup.db");
    if db_backup.exists() {
        let _ = fs::remove_file(&db_backup);
    }
    let pool = crate::db::get_pool()?;
    snapshot_database(pool, &db_backup).await?;

    // Under systemd on Linux, swap in-place and exec() the new binary directly to preserve MainPID.
    #[cfg(target_os = "linux")]
    if is_systemd_managed() {
        use std::os::unix::process::CommandExt;

        let root = target_exe
            .parent()
            .context("target executable has no parent directory")?;
        if let Err(err) = verify_staged_executable_runnable(&staged.staged_exe).await {
            let _ = record_failed_version(root, &staged.version);
            return Err(err).context("staged binary failed pre-swap smoke check");
        }
        if backup_exe.exists() {
            let _ = fs::remove_file(&backup_exe);
        }
        let pending = PendingSystemdUpdate {
            version: staged.version.clone(),
            target_exe: target_exe.clone(),
            backup_exe: backup_exe.clone(),
            db_path: db_path.clone(),
            db_backup: db_backup.clone(),
            staging_dir: staged.staging_dir.clone(),
            work_dir: work_dir.clone(),
            launch_args: launch_args.to_vec(),
            boot_started: false,
        };
        let marker = pending_systemd_update_path(root);
        if let Some(parent) = marker.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&marker, serde_json::to_vec_pretty(&pending)?)
            .context("failed to write pending systemd update marker")?;

        if let Err(err) = swap_staged_executable(&target_exe, &staged.staged_exe, &backup_exe) {
            let _ = fs::remove_file(&marker);
            return Err(err).context("failed to swap executable for systemd update");
        }

        crate::db::close_pool().await;
        log::info!(
            "Exec-ing updated binary {} in-place under systemd",
            staged.version
        );
        let err = Command::new(&target_exe)
            .args(launch_args)
            .current_dir(&work_dir)
            .exec();

        // exec() only returns on failure: roll back immediately and restart cleanly
        // (do not return into a process whose global SQLite pool has already been closed).
        log::error!("exec of updated binary {} failed: {}; rolling back", staged.version, err);
        let _ = fs::remove_file(&marker);
        let _ = record_failed_version(root, &staged.version);
        if backup_exe.is_file() {
            let _ = fs::remove_file(&target_exe);
            let _ = fs::rename(&backup_exe, &target_exe);
            let _ = ensure_executable(&target_exe);
        }
        let rollback_err = Command::new(&target_exe)
            .args(launch_args)
            .current_dir(&work_dir)
            .exec();
        log::error!("Re-exec of restored binary also failed: {}; exiting for systemd restart", rollback_err);
        std::process::exit(1);
    }

    ensure_executable(&staged.staged_exe)?;
    let mut helper = hidden_command(
        staged
            .staged_exe
            .to_str()
            .context("staged executable path is not valid Unicode")?,
    );
    helper
        .arg("apply-update")
        .arg("--version")
        .arg(&staged.version)
        .arg("--target-exe")
        .arg(&target_exe)
        .arg("--staged-exe")
        .arg(&staged.staged_exe)
        .arg("--backup-exe")
        .arg(&backup_exe)
        .arg("--db-path")
        .arg(&db_path)
        .arg("--db-backup")
        .arg(&db_backup)
        .arg("--staging-dir")
        .arg(&staged.staging_dir)
        .arg("--work-dir")
        .arg(&work_dir);
    if !launch_args.is_empty() {
        helper.arg("--").args(launch_args);
    }
    helper
        .spawn()
        .context("failed to spawn update helper process")?;

    crate::db::close_pool().await;
    log::info!(
        "Exiting gateway so helper can install update {} and restart",
        staged.version
    );
    std::process::exit(0);
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub(crate) fn spawn_auto_update(
    modem_manager: Arc<crate::modem::ModemManager>,
    launch_args: Vec<String>,
) -> bool {
    if UPDATE_IN_PROGRESS.swap(true, AtomicOrdering::SeqCst) {
        return false;
    }
    tokio::spawn(async move {
        let outcome = run_auto_update(modem_manager, launch_args).await;
        if let Err(error) = outcome {
            log::warn!("Automatic update stopped: {:#}", error);
            set_status("error", None, Some(format!("{:#}", error)));
        }
        UPDATE_IN_PROGRESS.store(false, AtomicOrdering::SeqCst);
    });
    true
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
async fn run_auto_update(
    modem_manager: Arc<crate::modem::ModemManager>,
    launch_args: Vec<String>,
) -> Result<()> {
    let Some(staged) = check_and_stage_platform_release().await? else {
        return Ok(());
    };

    let waiting_since = std::time::Instant::now();
    let mut last_reason = None;
    loop {
        let strict = waiting_since.elapsed() < STRICT_IDLE_WAIT;
        if let Some(reason) = gateway_busy_reason(&modem_manager, strict).await {
            if last_reason != Some(reason) {
                log::info!("Update {} ready; waiting: {}", staged.version, reason);
                last_reason = Some(reason);
            }
            set_status(
                "waiting_idle",
                Some(staged.version.clone()),
                Some(format!("Update {} ready; waiting: {}", staged.version, reason)),
            );
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }

        // Pause background workers and re-check to close the race with newly arriving work.
        let was_running = crate::service_control::stop();
        tokio::time::sleep(Duration::from_secs(2)).await;
        if let Some(reason) = gateway_busy_reason(&modem_manager, strict).await {
            if was_running {
                crate::service_control::start();
            }
            set_status(
                "waiting_idle",
                Some(staged.version.clone()),
                Some(format!("Update {} deferred: {}", staged.version, reason)),
            );
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }

        let result = apply_staged_update(&staged, &launch_args).await;
        if was_running {
            crate::service_control::start();
        }
        return result;
    }
}

pub async fn run_update() -> Result<()> {
    let current_version = env!("CARGO_PKG_VERSION");
    let client = Client::builder()
        .user_agent(format!("{}/{}", BIN_NAME, current_version))
        .build()?;

    println!("Checking for updates...");
    let release = fetch_latest_release(&client, REPO).await?;
    let latest_version = normalize_version(&release.tag_name);
    if compare_versions(&latest_version, current_version) != Ordering::Greater {
        println!("Already up to date ({}).", current_version);
        return Ok(());
    }

    println!(
        "Update available: {} -> {}",
        current_version, latest_version
    );
    let asset = select_asset(&release.assets)?;
    println!("Downloading {}...", asset.name);

    let temp_dir = create_temp_dir()?;
    let download_path = temp_dir.join(&asset.name);
    download_asset(&client, &asset.browser_download_url, &download_path).await?;

    let new_binary = prepare_binary(&download_path, &temp_dir)?;
    ensure_executable(&new_binary)?;
    replace_current_binary(&new_binary)?;

    let _ = fs::remove_dir_all(&temp_dir);
    println!("Updated to {}.", latest_version);
    Ok(())
}

async fn fetch_latest_release(client: &Client, repo: &str) -> Result<Release> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
    let response = client.get(url).send().await?;
    if !response.status().is_success() {
        return Err(anyhow!(
            "failed to fetch latest release: {}",
            response.status()
        ));
    }
    response
        .json::<Release>()
        .await
        .context("failed to parse release response")
}

fn normalize_version(tag: &str) -> String {
    let trimmed = tag.trim();
    let trimmed = trimmed.strip_prefix('v').unwrap_or(trimmed);
    trimmed
        .split(|ch| ch == '-' || ch == '+')
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

fn compare_versions(left: &str, right: &str) -> Ordering {
    let left_parts = parse_version(left);
    let right_parts = parse_version(right);
    let max_len = left_parts.len().max(right_parts.len());
    for index in 0..max_len {
        let left_value = *left_parts.get(index).unwrap_or(&0);
        let right_value = *right_parts.get(index).unwrap_or(&0);
        match left_value.cmp(&right_value) {
            Ordering::Equal => continue,
            ordering => return ordering,
        }
    }
    Ordering::Equal
}

fn parse_version(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

fn select_asset(assets: &[Asset]) -> Result<&Asset> {
    if assets.is_empty() {
        return Err(anyhow!("latest release has no assets"));
    }

    let mut candidates: Vec<&Asset> = assets
        .iter()
        .filter(|asset| is_download_asset(&asset.name))
        .collect();
    if candidates.is_empty() {
        return Err(anyhow!("latest release has no downloadable assets"));
    }

    let bin_lower = BIN_NAME.to_lowercase();
    let by_bin: Vec<&Asset> = candidates
        .iter()
        .copied()
        .filter(|asset| asset.name.to_lowercase().contains(&bin_lower))
        .collect();
    if !by_bin.is_empty() {
        candidates = by_bin;
    }

    let target = target_triple();
    let target_lower = target.to_lowercase();
    if let Some(asset) = candidates
        .iter()
        .find(|asset| asset.name.to_lowercase().contains(&target_lower))
    {
        return Ok(*asset);
    }

    let os_tokens = os_tokens();
    let arch_tokens = arch_tokens();
    let os_arch_matches: Vec<&Asset> = candidates
        .iter()
        .copied()
        .filter(|asset| {
            let name = asset.name.to_lowercase();
            os_tokens.iter().any(|token| name.contains(token))
                && arch_tokens.iter().any(|token| name.contains(token))
        })
        .collect();
    if os_arch_matches.len() == 1 {
        return Ok(os_arch_matches[0]);
    }

    if candidates.len() == 1 {
        return Ok(candidates[0]);
    }

    Err(anyhow!(
        "could not determine which release asset matches this platform (target {})",
        target
    ))
}

fn is_download_asset(name: &str) -> bool {
    let lower = name.to_lowercase();
    let blocked_suffixes = [".sha256", ".sha256sum", ".sig", ".asc", ".md5"];
    if blocked_suffixes
        .iter()
        .any(|suffix| lower.ends_with(suffix))
    {
        return false;
    }
    !lower.contains("checksum")
}

fn target_triple() -> String {
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;
    match os {
        "linux" => {
            let env = if cfg!(target_env = "musl") {
                "musl"
            } else if cfg!(target_env = "gnu") {
                "gnu"
            } else {
                "unknown"
            };
            format!("{}-unknown-linux-{}", arch, env)
        }
        "macos" => format!("{}-apple-darwin", arch),
        "windows" => {
            let env = if cfg!(target_env = "msvc") {
                "msvc"
            } else if cfg!(target_env = "gnu") {
                "gnu"
            } else {
                "unknown"
            };
            format!("{}-pc-windows-{}", arch, env)
        }
        _ => format!("{}-{}", arch, os),
    }
}

fn os_tokens() -> Vec<String> {
    match std::env::consts::OS {
        "linux" => vec!["linux".to_string()],
        "macos" => vec!["darwin".to_string(), "macos".to_string(), "osx".to_string()],
        "windows" => vec![
            "windows".to_string(),
            "win32".to_string(),
            "win64".to_string(),
        ],
        other => vec![other.to_string()],
    }
}

fn arch_tokens() -> Vec<String> {
    match std::env::consts::ARCH {
        "x86_64" => vec!["x86_64".to_string(), "amd64".to_string()],
        "aarch64" => vec!["aarch64".to_string(), "arm64".to_string()],
        "arm" => vec!["arm".to_string(), "armv7".to_string(), "armv7l".to_string()],
        other => vec![other.to_string()],
    }
}

fn create_temp_dir() -> Result<PathBuf> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("failed to read system time")?
        .as_millis();
    let dir = std::env::temp_dir().join(format!("sms-gateway-update-{}", timestamp));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

async fn download_asset(client: &Client, url: &str, dest: &Path) -> Result<()> {
    let response = client.get(url).send().await?.error_for_status()?;
    let bytes = response.bytes().await?;
    fs::write(dest, &bytes).context("failed to write downloaded asset")
}

fn hidden_command(program: &str) -> Command {
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn prepare_binary(download_path: &Path, work_dir: &Path) -> Result<PathBuf> {
    let name = download_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let lower = name.to_lowercase();

    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let extract_dir = work_dir.join("extract");
        fs::create_dir_all(&extract_dir)?;
        let status = hidden_command("tar")
            .arg("-xzf")
            .arg(download_path)
            .arg("-C")
            .arg(&extract_dir)
            .status()
            .context("failed to run tar")?;
        if !status.success() {
            return Err(anyhow!("tar extraction failed"));
        }
        return find_binary(&extract_dir);
    }

    if lower.ends_with(".zip") {
        let extract_dir = work_dir.join("extract");
        fs::create_dir_all(&extract_dir)?;
        let status = hidden_command("unzip")
            .arg("-q")
            .arg(download_path)
            .arg("-d")
            .arg(&extract_dir)
            .status()
            .context("failed to run unzip")?;
        if !status.success() {
            return Err(anyhow!("unzip extraction failed"));
        }
        return find_binary(&extract_dir);
    }

    Ok(download_path.to_path_buf())
}

fn find_binary(root: &Path) -> Result<PathBuf> {
    let mut matches = Vec::new();
    let mut names = vec![BIN_NAME.to_string()];
    if cfg!(windows) {
        names.push(format!("{}.exe", BIN_NAME));
    }
    collect_binaries(root, &names, &mut matches)?;
    match matches.len() {
        0 => Err(anyhow!("could not find {} in extracted archive", BIN_NAME)),
        1 => Ok(matches.remove(0)),
        _ => Err(anyhow!(
            "multiple {} binaries found in extracted archive",
            BIN_NAME
        )),
    }
}

fn collect_binaries(dir: &Path, names: &[String], matches: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_binaries(&path, names, matches)?;
        } else if file_type.is_file() {
            if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
                if names.iter().any(|name| name == file_name) {
                    matches.push(path);
                }
            }
        }
    }
    Ok(())
}

fn ensure_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn replace_current_binary(new_binary: &Path) -> Result<()> {
    let current_exe = std::env::current_exe().context("failed to locate current binary")?;
    if cfg!(windows) {
        return Err(anyhow!(
            "self-update is not supported on Windows; downloaded binary at {}",
            new_binary.display()
        ));
    }

    let backup = current_exe.with_extension("old");
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }

    fs::rename(&current_exe, &backup).context("failed to backup current binary")?;
    if let Err(err) = fs::rename(new_binary, &current_exe) {
        if let Err(copy_err) = fs::copy(new_binary, &current_exe) {
            let _ = fs::rename(&backup, &current_exe);
            return Err(anyhow!(
                "failed to replace binary: {}; copy failed: {}",
                err,
                copy_err
            ));
        }
    }
    ensure_executable(&current_exe)?;
    Ok(())
}
