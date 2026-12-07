//! Updating the installed app by itself: download the new installer from the
//! GitHub release, check its signature, then run it silently and quit; the
//! installer starts the new version when it is done.
//!
//! The signature is made by `scripts/update-signing.mjs` with a private key
//! only the maintainer has; `PUBLIC_KEY` is its public half. An installer
//! that does not match it (a tampered download, a wrong file) is never run.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ring::digest;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// Ed25519 public key that release installers are signed with (hex).
const PUBLIC_KEY: &str = "4a2378d4aa696068015f5eef6a87dd3e241ab0cf6993868e6542835b51f690b0";
/// Updates come only from this repository's releases.
const DOWNLOAD_PREFIX: &str = "https://github.com/Babailan/film-cast/releases/download/";
/// Installers are about 60 MB; anything far bigger is not one.
const MAX_SIZE: u64 = 512 * 1024 * 1024;

/// The installer that passed the signature check, ready to run.
#[derive(Default)]
pub struct Updater {
    ready: Mutex<Option<(String, PathBuf)>>,
    busy: Mutex<bool>,
}

#[derive(Clone, Serialize)]
struct Progress {
    version: String,
    done: u64,
    total: u64,
}

/// This copy was set up by the installer (not the zip, not a dev build), so
/// running a newer installer updates it.
pub fn supported() -> bool {
    if cfg!(debug_assertions) || !cfg!(windows) {
        return false;
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("uninstall.exe")))
        .is_some_and(|u| u.exists())
}

/// "0.3.0" with nothing that could leave a file name.
fn valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

fn agent() -> ureq::Agent {
    // The Cast connection already brings rustls with ring; use it here too
    // (aws-lc would need CMake and NASM to build on Windows).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_body(Some(Duration::from_secs(60)))
        .user_agent(concat!("film-cast/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the signature covers (see `scripts/update-signing.mjs`).
fn message(version: &str, sha256: &[u8]) -> Vec<u8> {
    format!("film-cast-update\n{version}\n{}\n", hex(sha256)).into_bytes()
}

fn verify(version: &str, sha256: &[u8], signature_hex: &str) -> bool {
    let (Some(key), Some(sig)) = (hex_decode(PUBLIC_KEY), hex_decode(signature_hex)) else {
        return false;
    };
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&message(version, sha256), &sig)
        .is_ok()
}

fn update_dir() -> PathBuf {
    std::env::temp_dir().join("film-cast-update")
}

/// Download the installer for `version` and its signature, and keep it if
/// the signature matches. Blocking.
fn download(app: &AppHandle, version: &str) -> Result<PathBuf, String> {
    let name = format!("film-cast-setup-{version}.exe");
    // FILM_CAST_UPDATE_URL points elsewhere for testing an update; the
    // signature is checked all the same.
    let prefix = std::env::var("FILM_CAST_UPDATE_URL").unwrap_or_else(|_| DOWNLOAD_PREFIX.into());
    let url = format!("{}/v{version}/{name}", prefix.trim_end_matches('/'));
    let agent = agent();

    let signature = agent
        .get(&format!("{url}.sig"))
        .call()
        .map_err(|e| format!("this release has no update signature ({e})"))?
        .body_mut()
        .with_config()
        .limit(1024)
        .read_to_string()
        .map_err(|e| format!("reading the update signature: {e}"))?;

    let mut resp = agent
        .get(&url)
        .call()
        .map_err(|e| format!("downloading {name}: {e}"))?;
    let total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if total > MAX_SIZE {
        return Err(format!("{name} is unexpectedly large ({total} bytes)"));
    }

    let dir = update_dir();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(&name);
    let mut file = std::fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut sha = digest::Context::new(&digest::SHA256);
    let mut body = resp.body_mut().with_config().limit(MAX_SIZE).reader();
    let mut buf = vec![0u8; 256 * 1024];
    let (mut done, mut shown) = (0u64, Instant::now());
    loop {
        let n = body.read(&mut buf).map_err(|e| format!("downloading {name}: {e}"))?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", path.display()))?;
        done += n as u64;
        if shown.elapsed() > Duration::from_millis(250) {
            shown = Instant::now();
            let _ = app.emit("update-progress", Progress { version: version.into(), done, total });
        }
    }
    file.flush().map_err(|e| e.to_string())?;
    drop(file);
    let _ = app.emit("update-progress", Progress { version: version.into(), done, total: done });

    let sha = sha.finish();
    if !verify(version, sha.as_ref(), &signature) {
        let _ = std::fs::remove_file(&path);
        tracing::error!("update {version}: signature does not match {name} (sha256 {})", hex(sha.as_ref()));
        return Err("the downloaded update failed its signature check, so it was not kept".into());
    }
    tracing::info!("update {version} downloaded and verified: {}", path.display());
    Ok(path)
}

/// Is updating by itself possible here (installed copy)?
#[tauri::command]
pub fn update_supported() -> bool {
    supported()
}

/// Download and check the installer of `version` in the background. Returns
/// once it is ready to install.
#[tauri::command]
pub async fn download_update(
    app: AppHandle,
    updater: tauri::State<'_, Updater>,
    version: String,
) -> Result<(), String> {
    let version = version.trim_start_matches('v').to_string();
    if !supported() {
        return Err("this copy of Film Cast was not installed with the installer".into());
    }
    if !valid_version(&version) {
        return Err("not a version number".into());
    }
    if updater.ready.lock().unwrap().as_ref().is_some_and(|(v, p)| *v == version && p.exists()) {
        return Ok(());
    }
    {
        let mut busy = updater.busy.lock().unwrap();
        if *busy {
            return Err("an update is already downloading".into());
        }
        *busy = true;
    }
    let (a, v) = (app.clone(), version.clone());
    let result = tauri::async_runtime::spawn_blocking(move || download(&a, &v))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
    *updater.busy.lock().unwrap() = false;
    let path = result.inspect_err(|e| tracing::warn!("update {version}: {e}"))?;
    *updater.ready.lock().unwrap() = Some((version, path));
    Ok(())
}

/// Run the verified installer (Windows asks for permission once) and quit;
/// the installer replaces this version and starts the new one.
#[tauri::command]
pub fn install_update(app: AppHandle, updater: tauri::State<'_, Updater>) -> Result<(), String> {
    let (version, path) = updater
        .ready
        .lock()
        .unwrap()
        .clone()
        .ok_or("no update has been downloaded")?;
    tracing::info!("installing update {version} from {}", path.display());
    run_elevated(&path, &["/S", "/UPDATE"])?;
    app.exit(0);
    Ok(())
}

/// Start `exe` as administrator (the UAC prompt). Errors when the user says no.
fn run_elevated(exe: &Path, args: &[&str]) -> Result<(), String> {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let arg_list = args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(",");
    let script = format!(
        "try {{ Start-Process -FilePath {} -ArgumentList {arg_list} -Verb RunAs -ErrorAction Stop }} catch {{ exit 1 }}",
        quote(&exe.display().to_string())
    );
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let status = cmd.status().map_err(|e| format!("could not start the installer: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("the update was not installed (Windows permission was not given)".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(valid_version("0.3.0"));
        assert!(valid_version("1.0.0-beta1"));
        assert!(!valid_version("../x"));
        assert!(!valid_version(""));
    }

    #[test]
    fn rejects_bad_signatures() {
        let sha = [7u8; 32];
        assert!(!verify("0.3.0", &sha, "00"));
        assert!(!verify("0.3.0", &sha, &"ab".repeat(64)));
    }
}
