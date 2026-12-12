use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::time::Duration;
use crate::state::{extract_version_from_json, is_newer_version, AppState, EMBEDDED_VERSION_JSON};

const GITHUB_REPO: &str = "Lauju1909/BarrierefreiesWebUntis";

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
    let mut title = params.title.unwrap_or_else(|| "Barrierefreies WebUntis".into());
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
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(EMBEDDED_VERSION_JSON) {
        return Json(val).into_response();
    }
    let ver = state.get_local_version();
    Json(json!({
        "version": ver,
        "name": "Barrierefreies WebUntis"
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
        "Auto-Update: Neue Version erkannt ({} > {}). Lade Dateien herunter...",
        remote_ver, cur_ver
    ));

    // 1. Update web assets on disk
    let files = ["index.html", "style.css", "app.js", "canteen_seed.json", "version.json"];
    let mut assets_ok = true;
    for file in files {
        let f_url = format!("{}/{}?t={}", remote_base, file, ts);
        match state.http_client.get(&f_url).send().await {
            Ok(f_resp) if f_resp.status().is_success() => {
                if let Ok(bytes) = f_resp.bytes().await {
                    if bytes.len() > 10 {
                        let _ = fs::write(state.base_dir.join(file), &bytes);
                    }
                }
            }
            _ => {
                assets_ok = false;
            }
        }
    }

    // 2. Try Windows executable self-update (Release asset first, raw main fallback)
    let mut exe_updated = false;
    #[cfg(target_os = "windows")]
    {
        if let Ok(current_exe) = std::env::current_exe() {
            let exe_name = current_exe
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Barrierefreies_WebUntis.exe")
                .to_string();
            // Only self-replace when running the actual app binary (never cargo test binaries)
            if exe_name.eq_ignore_ascii_case("Barrierefreies_WebUntis.exe") {
                let candidate_urls = [
                    format!(
                        "https://github.com/{}/releases/download/v{}/Barrierefreies_WebUntis.exe",
                        GITHUB_REPO, remote_ver
                    ),
                    format!("{}/Barrierefreies_WebUntis.exe?t={}", remote_base, ts),
                ];

                let temp_exe = state.base_dir.join("Barrierefreies_WebUntis_Update.exe");
                let old_exe = state.base_dir.join("Barrierefreies_WebUntis.exe.old");

                for dl_url in candidate_urls {
                    if let Ok(dl_resp) = state.http_client.get(&dl_url).send().await {
                        if dl_resp.status().is_success() {
                            if let Ok(bytes) = dl_resp.bytes().await {
                                if is_valid_pe_executable(&bytes) {
                                    if fs::write(&temp_exe, &bytes).is_ok() {
                                        let _ = fs::remove_file(&old_exe);
                                        if fs::rename(&current_exe, &old_exe).is_ok() {
                                            if fs::rename(&temp_exe, &current_exe).is_ok() {
                                                exe_updated = true;
                                                state.log_untis(&format!(
                                                    "Auto-Update: Neue EXE v{} erfolgreich installiert von {}",
                                                    remote_ver, dl_url
                                                ));
                                                let tx = state.shutdown_tx.clone();
                                                let restart_exe = current_exe.clone();
                                                tokio::spawn(async move {
                                                    tokio::time::sleep(Duration::from_millis(600)).await;
                                                    let _ = tx.send(());
                                                    tokio::time::sleep(Duration::from_millis(500)).await;
                                                    let _ = std::process::Command::new(&restart_exe)
                                                        .arg("--updated")
                                                        .spawn();
                                                });
                                                break;
                                            } else {
                                                // Rollback rename if moving new exe failed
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

    if !assets_ok && !exe_updated {
        return Err("Update-Dateien konnten nicht vollständig heruntergeladen werden.".to_string());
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
    let p1 = state.base_dir.join("webuntis_debug.log");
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
}
