use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::path::Path;
use std::time::Duration;
use crate::state::{extract_version_from_json, is_newer_version, AppState, EMBEDDED_VERSION_JSON};

const GITHUB_REPO: &str = "Lauju1909/BarrierefreiesWebUntis";

const STRAY_APP_FILES: &[&str] = &[
    "index.html",
    "style.css",
    "app.js",
    "canteen_seed.json",
    "version.json",
    "webuntis_debug.log",
    "custom_homework.json",
    "Feedback_Archiv.txt",
    "Feedback_Inbox.html",
    "Barrierefreies_Untis.exe.old",
    "Barrierefreies_Untis_Update.exe",
    "Barrierefreies_WebUntis.exe.old",
    "Barrierefreies_WebUntis_Update.exe",
];

/// Removes stray app files and old/duplicate app EXEs from a standalone user folder
/// (never touches a dev repo containing Cargo.toml, and never touches unrelated user documents).
pub fn cleanup_standalone_folder(base_dir: &Path, current_exe: &Path) {
    if base_dir.join("Cargo.toml").is_file() {
        return;
    }

    for name in STRAY_APP_FILES {
        let p = base_dir.join(name);
        if p.is_file() && p != current_exe {
            let _ = fs::remove_file(p);
        }
    }

    // If running Barrierefreies_Untis.exe, also remove an older duplicate Barrierefreies_WebUntis.exe in the same folder
    if let Some(cur_name) = current_exe.file_name().and_then(|n| n.to_str()) {
        if cur_name.eq_ignore_ascii_case("Barrierefreies_Untis.exe") {
            let legacy = base_dir.join("Barrierefreies_WebUntis.exe");
            if legacy.is_file() {
                let _ = fs::remove_file(legacy);
            }
        }
    }
}

pub async fn ping_handler() -> Response {
    Json(json!({"status": "ok"})).into_response()
}

pub async fn client_log_handler(
    State(state): State<AppState>,
    body: String,
) -> Response {
    state.log_untis(&format!("[CLIENT-JS] {}", body));
    Json(json!({"logged": true})).into_response()
}

#[derive(Deserialize, Default)]
pub struct NotifyParams {
    pub title: Option<String>,
    pub msg: Option<String>,
    pub message: Option<String>,
}

pub async fn notify_handler(
    State(state): State<AppState>,
    Query(params): Query<NotifyParams>,
    body: Bytes,
) -> Response {
    let mut title = params.title.unwrap_or_else(|| "Barrierefreies Untis".into());
    let mut msg = params.msg.or(params.message).unwrap_or_default();

    if !body.is_empty() {
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&body) {
            if let Some(t) = val.get("title").and_then(|v| v.as_str()) {
                title = t.to_string();
            }
            if let Some(m) = val.get("message").or_else(|| val.get("msg")).and_then(|v| v.as_str()) {
                msg = m.to_string();
            }
        }
    }

    state.log_untis(&format!("API /api/notify: title='{}', msg='{}'", title, msg));

    Json(json!({"success": true})).into_response()
}

pub async fn window_closing_handler(
    State(state): State<AppState>,
) -> Response {
    state.log_untis("API /api/window_closing received (standby mode, server keeps running)");
    Json(json!({"status": "ok"})).into_response()
}

#[derive(Deserialize, Default)]
pub struct ShutdownParams {
    pub confirmed: Option<String>,
}

pub async fn shutdown_handler(
    State(state): State<AppState>,
    Query(params): Query<ShutdownParams>,
) -> Response {
    if params.confirmed.as_deref() == Some("true") {
        state.log_untis("API /api/shutdown?confirmed=true received, exiting gracefully");
        let tx = state.shutdown_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = tx.send(());
        });
        Json(json!({"status": "shutting_down"})).into_response()
    } else {
        Json(json!({"status": "ignored"})).into_response()
    }
}

pub async fn version_handler(
    State(state): State<AppState>,
) -> Response {
    if state.is_dev_workspace() {
        let emb_v = extract_version_from_json(EMBEDDED_VERSION_JSON).unwrap_or_default();
        let v_path = state.base_dir.join("version.json");
        if let Ok(content) = fs::read_to_string(&v_path) {
            if let Some(disk_v) = extract_version_from_json(&content) {
                if !is_newer_version(&emb_v, &disk_v) {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                        return Json(val).into_response();
                    }
                }
            }
        }
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(EMBEDDED_VERSION_JSON) {
        return Json(val).into_response();
    }
    let ver = state.get_local_version();
    Json(json!({
        "version": ver,
        "name": "Barrierefreies Untis"
    })).into_response()
}

pub fn is_valid_pe_executable(bytes: &[u8]) -> bool {
    bytes.len() > 250_000 && bytes.starts_with(b"MZ")
}

pub struct UpdateOutcome {
    pub updated: bool,
    pub old_version: String,
    pub current_version: String,
    pub exe_updated: bool,
}

pub async fn perform_auto_update(state: &AppState) -> Result<UpdateOutcome, String> {
    let cur_ver = state.get_local_version();
    let ts = chrono::Utc::now().timestamp_millis();
    let remote_base = format!("https://raw.githubusercontent.com/{}/main", GITHUB_REPO);
    let ver_url = format!("{}/version.json?t={}", remote_base, ts);

    let resp = state
        .http_client
        .get(&ver_url)
        .send()
        .await
        .map_err(|e| format!("GitHub nicht erreichbar: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("GitHub antwortete mit HTTP {}", resp.status().as_u16()));
    }

    let remote_json = resp
        .text()
        .await
        .map_err(|e| format!("Fehler beim Lesen von version.json: {}", e))?;

    let remote_ver = extract_version_from_json(&remote_json)
        .ok_or_else(|| "Konnte Remote-Version aus version.json nicht lesen".to_string())?;

    if !is_newer_version(&remote_ver, &cur_ver) {
        return Ok(UpdateOutcome {
            updated: false,
            old_version: cur_ver.clone(),
            current_version: cur_ver,
            exe_updated: false,
        });
    }

    state.log_untis(&format!(
        "Auto-Update: Neue Version erkannt ({} > {}). Lade neue EXE herunter...",
        remote_ver, cur_ver
    ));

    // Clean Single-EXE Self-Update: downloads ONLY the new EXE into data_dir, swaps it atomically,
    // removes all stray app files, and restarts cleanly so only the newest EXE remains in the folder!
    let mut exe_updated = false;
    #[cfg(target_os = "windows")]
    {
        if let Ok(current_exe) = std::env::current_exe() {
            let exe_name = current_exe
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let is_app_binary = exe_name.eq_ignore_ascii_case("Barrierefreies_Untis.exe")
                || exe_name.eq_ignore_ascii_case("Barrierefreies_WebUntis.exe");

            if is_app_binary {
                // NUR offizielle GitHub-Release-Assets für exakt remote_ver laden
                // (niemals eine veraltete EXE aus raw.githubusercontent.com/main!)
                let candidate_urls = [
                    format!(
                        "https://github.com/{}/releases/download/v{}/Barrierefreies_Untis.exe",
                        GITHUB_REPO, remote_ver
                    ),
                    format!(
                        "https://github.com/{}/releases/download/v{}/Barrierefreies_WebUntis.exe",
                        GITHUB_REPO, remote_ver
                    ),
                ];

                let temp_exe = state.data_dir.join("Barrierefreies_Untis_Update.exe");
                let old_exe = current_exe.with_extension("exe.old");

                for dl_url in candidate_urls {
                    if let Ok(dl_resp) = state.http_client.get(&dl_url).send().await {
                        if dl_resp.status().is_success() {
                            if let Ok(bytes) = dl_resp.bytes().await {
                                if is_valid_pe_executable(&bytes) {
                                    if fs::write(&temp_exe, &bytes).is_ok() {
                                        let _ = fs::remove_file(&old_exe);
                                        if fs::rename(&current_exe, &old_exe).is_ok() {
                                            let installed = fs::rename(&temp_exe, &current_exe).is_ok()
                                                || (fs::copy(&temp_exe, &current_exe).is_ok() && fs::remove_file(&temp_exe).is_ok());
                                            if installed {
                                                exe_updated = true;
                                                cleanup_standalone_folder(&state.base_dir, &current_exe);
                                                state.log_untis(&format!(
                                                    "Auto-Update: Neue EXE v{} erfolgreich installiert von {}",
                                                    remote_ver, dl_url
                                                ));
                                                let tx = state.shutdown_tx.clone();
                                                let restart_exe = current_exe.clone();
                                                tokio::spawn(async move {
                                                    tokio::time::sleep(Duration::from_millis(600)).await;
                                                    // Detached Neustart VOR tx.send(()), damit Windows nach dem Beenden
                                                    // zuverlässig 2 Sekunden wartet (Port 48250 frei) und die neue EXE startet.
                                                    use std::os::windows::process::CommandExt;
                                                    const CREATE_NO_WINDOW: u32 = 0x08000000;
                                                    let exe_str = restart_exe.to_string_lossy().to_string();
                                                    let cmd_line = format!(
                                                        "ping -n 3 127.0.0.1 >nul & start \"\" \"{}\" --updated",
                                                        exe_str
                                                    );
                                                    let _ = std::process::Command::new("cmd")
                                                        .args(["/C", &cmd_line])
                                                        .creation_flags(CREATE_NO_WINDOW)
                                                        .spawn();
                                                    let _ = tx.send(());
                                                });
                                                break;
                                            } else {
                                                let _ = fs::rename(&old_exe, &current_exe);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if !exe_updated {
        return Err("Neue Programm-EXE konnte noch nicht von GitHub geladen werden.".to_string());
    }

    Ok(UpdateOutcome {
        updated: true,
        old_version: cur_ver,
        current_version: remote_ver,
        exe_updated,
    })
}

pub async fn update_check_handler(
    State(state): State<AppState>,
) -> Response {
    match perform_auto_update(&state).await {
        Ok(outcome) => Json(json!({
            "updated": outcome.updated,
            "currentVersion": outcome.current_version,
            "newVersion": outcome.current_version,
            "oldVersion": outcome.old_version,
            "exeUpdated": outcome.exe_updated
        }))
        .into_response(),
        Err(err_msg) => {
            state.log_untis(&format!("Auto-Update Check fehlgeschlagen: {}", err_msg));
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "updated": false,
                    "error": err_msg,
                    "currentVersion": state.get_local_version()
                })),
            )
                .into_response()
        }
    }
}

pub fn spawn_auto_updater(state: AppState) {
    tokio::spawn(async move {
        // First check 15 seconds after startup, then every 6 hours
        tokio::time::sleep(Duration::from_secs(15)).await;
        let mut interval = tokio::time::interval(Duration::from_secs(6 * 3600));
        loop {
            interval.tick().await;
            state.log_untis("Automatische Hintergrund-Updateprüfung wird ausgeführt...");
            match perform_auto_update(&state).await {
                Ok(res) if res.updated => {
                    state.log_untis(&format!(
                        "Hintergrund-Update auf v{} erfolgreich abgeschlossen (exe_updated={}).",
                        res.current_version, res.exe_updated
                    ));
                    if res.exe_updated {
                        break;
                    }
                }
                Ok(res) => {
                    state.log_untis(&format!(
                        "Hintergrund-Updateprüfung: Version v{} ist aktuell.",
                        res.current_version
                    ));
                }
                Err(e) => {
                    state.log_untis(&format!("Hintergrund-Updateprüfung übersprungen: {}", e));
                }
            }
        }
    });
}

#[derive(Deserialize)]
pub struct OpenUrlParams {
    pub url: String,
}

pub async fn open_url_handler(
    State(state): State<AppState>,
    Query(params): Query<OpenUrlParams>,
) -> Response {
    let url = params.url;
    if url.starts_with("http://") || url.starts_with("https://") {
        state.log_untis(&format!("Opening external URL: {}", url));
        let _ = open::that(&url);
    }
    Json(json!({"status": "opened"})).into_response()
}

pub async fn debug_log_handler(
    State(state): State<AppState>,
) -> Response {
    let p1 = state.data_dir.join("webuntis_debug.log");
    let content = fs::read_to_string(p1).unwrap_or_else(|_| "Kein Log vorhanden.".into());
    (
        StatusCode::OK,
        [("content-type", "text/plain; charset=utf-8")],
        content,
    ).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_pe_executable() {
        let mut valid = vec![0u8; 300_000];
        valid[0] = b'M';
        valid[1] = b'Z';
        assert!(is_valid_pe_executable(&valid));

        let too_small = b"MZsmall";
        assert!(!is_valid_pe_executable(too_small));

        let html = vec![b'<'; 300_000];
        assert!(!is_valid_pe_executable(&html));
    }

    #[test]
    fn test_cleanup_standalone_folder_keeps_exe_and_user_files() {
        let tmp = std::env::temp_dir().join(format!("untis_cleanup_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let cur_exe = tmp.join("Barrierefreies_Untis.exe");
        let user_doc = tmp.join("meine_hausarbeit.docx");
        fs::write(&cur_exe, b"MZexe").unwrap();
        fs::write(&user_doc, b"important").unwrap();
        fs::write(tmp.join("index.html"), b"old").unwrap();
        fs::write(tmp.join("app.js"), b"old").unwrap();
        fs::write(tmp.join("Barrierefreies_Untis.exe.old"), b"old").unwrap();
        fs::write(tmp.join("Barrierefreies_WebUntis.exe"), b"old").unwrap();

        cleanup_standalone_folder(&tmp, &cur_exe);

        assert!(cur_exe.is_file());
        assert!(user_doc.is_file());
        assert!(!tmp.join("index.html").exists());
        assert!(!tmp.join("app.js").exists());
        assert!(!tmp.join("Barrierefreies_Untis.exe.old").exists());
        assert!(!tmp.join("Barrierefreies_WebUntis.exe").exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}
