#![cfg_attr(windows, windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Listener, Manager, State};

/// Build a command that never opens a visible console window on Windows.
fn hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Lock a mutex, recovering from poisoning instead of panicking the whole app.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Write a file atomically (tmp + rename) so a crash mid-write cannot corrupt it.
fn atomic_write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DownloadItem {
    id: u64,
    url: String,
    title: String,
    status: String, // queued | downloading | done | error | canceled
    percent: f64,
    speed: String,
    eta: String,
    path: String,
    message: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LinkPreview {
    title: String,
    thumbnail: String,
    duration: String,
    uploader: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct FormatInfo {
    id: String,
    ext: String,
    resolution: String,
    codec: String,
    size: String,
    tbr: String,
    fps: String,
    kind: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    theme: String,
    download_dir: String,
    quality: String,
    format: String,
    bitrate: String,
    codec: String,
    filename_style: String,
    subtitle_lang: String,
    metadata: bool,
    playlist: bool,
    extra_args: String,
    max_concurrent: usize,
    audio_format: String,
    allow_h265: bool,
    saving_method: String,
    reduce_motion: bool,
    write_thumbnail: bool,
    cookies_file: String,
    auto_update: bool,
    language: String,
    engine_auto_update: bool,
    palette: String,
    speed_limit: String,
    multi_audio: bool,
    mode: String,
    low_power: bool,
    concurrent_fragments: usize,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            download_dir: String::new(),
            quality: "best".into(),
            format: "auto".into(),
            bitrate: "best".into(),
            codec: "auto".into(),
            filename_style: "basic".into(),
            subtitle_lang: String::new(),
            metadata: true,
            playlist: false,
            extra_args: String::new(),
            max_concurrent: 3,
            audio_format: "mp3".into(),
            allow_h265: false,
            saving_method: "download".into(),
            reduce_motion: false,
            write_thumbnail: false,
            cookies_file: String::new(),
            auto_update: true,
            language: "system".into(),
            engine_auto_update: true,
            palette: "violet".into(),
            speed_limit: String::new(),
            multi_audio: false,
            mode: "auto".into(),
            low_power: false,
            concurrent_fragments: 8,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PlaylistEntry {
    index: usize,
    title: String,
    duration: String,
    thumbnail: String,
    url: String,
}

#[derive(Default)]
struct Gate {
    active: usize,
    limit: usize,
}

pub struct DownloadState {
    items: Arc<Mutex<Vec<DownloadItem>>>,
    next_id: Arc<Mutex<u64>>,
    processes: Arc<Mutex<HashMap<u64, u32>>>,
    gate: Arc<(Mutex<Gate>, Condvar)>,
}

fn history_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        PathBuf::from(appdata).join("Infallora").join("downloads.json")
    } else {
        PathBuf::from("downloads.json")
    }
}

fn load_history() -> Vec<DownloadItem> {
    let text = match std::fs::read_to_string(history_path()) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let mut items: Vec<DownloadItem> = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    for item in &mut items {
        if item.status == "downloading" || item.status == "queued" {
            item.status = "error".into();
            item.message = "Interrupted by restart".into();
            item.speed.clear();
            item.eta.clear();
        }
    }
    // Keep history bounded: newest 100 only (was: grows forever, slowed every poll).
    if items.len() > 100 {
        items.drain(..items.len() - 100);
    }
    items
}

fn save_history(items: &[DownloadItem]) {
    if let Ok(text) = serde_json::to_string(items) {
        let _ = atomic_write(&history_path(), &text);
    }
}

impl Default for DownloadState {
    fn default() -> Self {
        let items = load_history();
        let next = items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
        Self {
            items: Arc::new(Mutex::new(items)),
            next_id: Arc::new(Mutex::new(next)),
            processes: Arc::new(Mutex::new(HashMap::new())),
            gate: Arc::new((Mutex::new(Gate::default()), Condvar::new())),
        }
    }
}

fn app_handle_slot() -> &'static Mutex<Option<AppHandle>> {
    static SLOT: OnceLock<Mutex<Option<AppHandle>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn last_emit_slot() -> &'static Mutex<Option<Instant>> {
    static SLOT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Push progress to the UI instead of the frontend polling every 900ms.
/// Throttled to 200ms unless the change is a status change (done/error/...).
fn emit_downloads_changed(items: &Arc<Mutex<Vec<DownloadItem>>>, force: bool) {
    {
        let mut last = lock(last_emit_slot());
        let now = Instant::now();
        if !force {
            if let Some(t) = *last {
                if now.duration_since(t) < Duration::from_millis(200) {
                    return;
                }
            }
        }
        *last = Some(now);
    }
    let handle = lock(app_handle_slot()).clone();
    if let Some(h) = handle {
        let list = lock(items).clone();
        let _ = h.emit("downloads-changed", list);
    }
}

fn update_item<F: FnOnce(&mut DownloadItem)>(items: &Arc<Mutex<Vec<DownloadItem>>>, id: u64, f: F) {
    let mut changed = false;
    let mut pct_changed = false;
    {
        let mut list = lock(items);
        if let Some(item) = list.iter_mut().find(|i| i.id == id) {
            let before = item.status.clone();
            let before_pct = item.percent as i32;
            f(item);
            changed = item.status != before;
            pct_changed = (item.percent as i32) != before_pct;
        }
    }
    if changed {
        let list = lock(items);
        save_history(&list);
    }
    if changed || pct_changed {
        emit_downloads_changed(items, changed);
    }
}

fn find_ytdlp() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("YTDLP_PATH") {
        let p = PathBuf::from(p);
        if p.exists() {
            return Some(p);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let mut candidates = Vec::new();
    if let Some(dir) = exe.parent() {
        // NSIS installs bundled resources under the _up_ folder
        candidates.push(dir.join("_up_").join("yt-dlp.exe"));
        candidates.push(dir.join("_up_").join("yt-dlp"));
        candidates.push(dir.join("resources").join("yt-dlp.exe"));
        candidates.push(dir.join("bin").join("yt-dlp.exe"));
        candidates.push(dir.join("yt-dlp.exe"));
        candidates.push(dir.join("yt-dlp"));
        if let Some(parent) = dir.parent() {
            candidates.push(parent.join("yt-dlp.exe"));
            if let Some(root) = parent.parent() {
                candidates.push(root.join("yt-dlp.exe"));
                if let Some(project) = root.parent() {
                    candidates.push(project.join("yt-dlp.exe"));
                }
            }
        }
    }
    candidates.push(PathBuf::from("yt-dlp.exe"));
    candidates.into_iter().find(|p| p.exists())
}

fn find_ffmpeg_dir(ytdlp: &Path) -> Option<String> {
    if let Ok(p) = std::env::var("FFMPEG_LOCATION") {
        let p = PathBuf::from(p);
        let dir = if p.is_dir() { p } else { p.parent()?.to_path_buf() };
        if dir.join("ffmpeg.exe").exists() || dir.join("ffmpeg").exists() {
            return Some(dir.to_string_lossy().into_owned());
        }
    }
    if let Some(dir) = ytdlp.parent() {
        if dir.join("ffmpeg.exe").exists() || dir.join("ffmpeg").exists() {
            return Some(dir.to_string_lossy().into_owned());
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(base) = exe.parent() {
            for sub in ["_up_", "resources", "bin", ""] {
                let dir = if sub.is_empty() { base.to_path_buf() } else { base.join(sub) };
                if dir.join("ffmpeg.exe").exists() || dir.join("ffmpeg").exists() {
                    return Some(dir.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

fn engine_dir() -> Option<PathBuf> {
    if let Some(p) = find_ytdlp() {
        if let Some(d) = p.parent() {
            return Some(d.to_path_buf());
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let up = dir.join("_up_");
    Some(if up.exists() { up } else { dir.to_path_buf() })
}

/// aria2c for multi-connection direct downloads. On Windows the binary is
/// embedded in the app and extracted once to %APPDATA%\Infallora\bin
/// (install dirs under Program Files may not be writable).
#[cfg(windows)]
fn aria2_path() -> Option<String> {
    let dir = settings_path().parent()?.join("bin");
    let target = dir.join("aria2c.exe");
    if target.exists() {
        return Some(target.to_string_lossy().into_owned());
    }
    std::fs::create_dir_all(&dir).ok()?;
    let tmp = dir.join("aria2c.exe.tmp");
    std::fs::write(&tmp, include_bytes!("../../aria2c.exe")).ok()?;
    std::fs::rename(&tmp, &target).ok()?;
    Some(target.to_string_lossy().into_owned())
}

#[cfg(not(windows))]
fn aria2_path() -> Option<String> {
    let candidate = engine_dir()?.join("aria2c");
    if candidate.exists() {
        Some(candidate.to_string_lossy().into_owned())
    } else {
        None
    }
}

fn command_first_line(program: &Path, arg: &str) -> Option<String> {
    let out = hidden_command(&program.to_string_lossy()).arg(arg).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.lines().next().unwrap_or("").trim().to_string())
}

fn local_ytdlp_version() -> String {
    find_ytdlp()
        .and_then(|p| command_first_line(&p, "--version"))
        .unwrap_or_default()
}

/// HTTP via the OS-provided curl (ships with Windows 10+/macOS/most Linux).
/// Replaces reqwest+tokio: far smaller binary, less memory, no TLS stack in-process.
fn http_get_text(url: &str) -> Result<String, String> {
    let out = hidden_command("curl")
        .args(["-fsSL", "--max-time", "30", "-A", "Infallora", url])
        .output()
        .map_err(|e| format!("curl unavailable: {e}"))?;
    if !out.status.success() {
        return Err("request failed".to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn latest_ytdlp_version() -> Result<String, String> {
    let text = http_get_text("https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest")?;
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    json.get("tag_name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim_start_matches('v').trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "no version in release".to_string())
}

fn download_ytdlp() -> Result<String, String> {
    let dir = engine_dir().ok_or_else(|| "engine folder not found".to_string())?;
    #[cfg(windows)]
    let (file, url) = (
        "yt-dlp.exe",
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
    );
    #[cfg(target_os = "linux")]
    let (file, url) = (
        "yt-dlp.exe",
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux",
    );
    #[cfg(target_os = "macos")]
    let (file, url) = (
        "yt-dlp.exe",
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos",
    );
    let target = dir.join(file);
    let tmp = dir.join(format!("{}.new", file));

    let st = hidden_command("curl")
        .args(["-fL", "--retry", "3", "--max-time", "600", "-A", "Infallora", "-o"])
        .arg(&tmp)
        .arg(url)
        .status()
        .map_err(|e| format!("curl unavailable: {e}"))?;
    if !st.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err("download failed".to_string());
    }
    if std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0) < 1_000_000 {
        let _ = std::fs::remove_file(&tmp);
        return Err("download too small".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }

    let version = command_first_line(&tmp, "--version")
        .ok_or_else(|| "downloaded file is not usable".to_string())?;

    if target.exists() {
        std::fs::remove_file(&target).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
    Ok(version)
}

fn is_media_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "mp3" | "m4a" | "aac" | "opus" | "flac" | "ogg" | "wav"
    )
}

/// "Title.f137" (DASH stream file) -> "Title" (final merged file stem).
fn base_stem(stem: &str) -> String {
    if let Some(pos) = stem.rfind(".f") {
        let suffix = &stem[pos + 2..];
        if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            return stem[..pos].to_string();
        }
    }
    stem.to_string()
}

/// item.path is captured from yt-dlp's first "Destination:" line — the
/// *intermediate* file (pre-merge `.f137.webm`, pre-extract `.webm` for an
/// mp3, or a `.part`). After post-processing that file is deleted, so
/// Open File/Folder pointed at nothing. Resolve to the real final file:
/// exact hit -> `.part`-stripped hit -> same-stem media file -> recent
/// file matching the title hint nearby.
fn resolve_final_path(item_path: &str, title: &str, out_dir: &str) -> Option<String> {
    if !item_path.is_empty() {
        let p = PathBuf::from(item_path);
        if p.is_file() {
            return Some(item_path.to_string());
        }
        if p.extension().map(|e| e == "part").unwrap_or(false) {
            let stripped = p.with_extension("");
            if stripped.is_file() {
                return Some(stripped.to_string_lossy().into_owned());
            }
        }
    }
    let dir: PathBuf = if !item_path.is_empty()
        && Path::new(item_path)
            .parent()
            .map(|d| !d.as_os_str().is_empty())
            .unwrap_or(false)
    {
        Path::new(item_path).parent().unwrap().to_path_buf()
    } else {
        PathBuf::from(out_dir)
    };
    if dir.as_os_str().is_empty() || !dir.is_dir() {
        return None;
    }
    let mut stems: Vec<String> = Vec::new();
    let mut push_stem = |s: &str| {
        for cand in [base_stem(s), s.to_string()] {
            if !cand.is_empty() && !stems.contains(&cand) {
                stems.push(cand);
            }
        }
    };
    if !item_path.is_empty() {
        let p = Path::new(item_path);
        if let Some(s) = p.file_stem() {
            push_stem(&s.to_string_lossy());
        }
        if p.extension().map(|e| e == "part").unwrap_or(false) {
            if let Some(s) = p.with_extension("").file_stem() {
                push_stem(&s.to_string_lossy());
            }
        }
    }
    if !title.is_empty() && !title.starts_with("http") {
        push_stem(title);
    }
    let hint: String = title.chars().take(20).collect();
    let now = std::time::SystemTime::now();
    let mut best_stem: Option<(std::time::SystemTime, String)> = None;
    let mut best_hint: Option<(std::time::SystemTime, String)> = None;
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
        if !is_media_ext(&ext) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else { continue };
        let Some(stem_os) = path.file_stem() else { continue };
        let stem = stem_os.to_string_lossy().into_owned();
        let full = path.to_string_lossy().into_owned();
        if stems.iter().any(|s| *s == stem || *s == base_stem(&stem)) {
            if best_stem.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                best_stem = Some((modified, full));
            }
        } else if !hint.is_empty() && full.contains(&hint) {
            let age = now.duration_since(modified).unwrap_or_default().as_secs();
            if age <= 600 && best_hint.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                best_hint = Some((modified, full));
            }
        }
    }
    best_stem.or(best_hint).map(|(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(files: &[&str]) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("infallora-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in files {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        dir
    }

    #[test]
    fn exact_path_wins() {
        let dir = setup(&["My Video.mp4"]);
        let exact = dir.join("My Video.mp4").to_string_lossy().into_owned();
        assert_eq!(resolve_final_path(&exact, "", "").as_deref(), Some(exact.as_str()));
    }

    #[test]
    fn resolves_extracted_audio() {
        let dir = setup(&["My Video.mp3"]);
        let stale = dir.join("My Video.webm").to_string_lossy().into_owned();
        let got = resolve_final_path(&stale, "", "").unwrap();
        assert!(got.ends_with("My Video.mp3"), "got {got}");
    }

    #[test]
    fn resolves_merged_dash() {
        let dir = setup(&["My Video.mp4"]);
        let stale = dir.join("My Video.f137.webm").to_string_lossy().into_owned();
        let got = resolve_final_path(&stale, "", "").unwrap();
        assert!(got.ends_with("My Video.mp4"), "got {got}");
    }

    #[test]
    fn resolves_part_suffix() {
        let dir = setup(&["My Video.mp4"]);
        let stale = dir.join("My Video.mp4.part").to_string_lossy().into_owned();
        let got = resolve_final_path(&stale, "", "").unwrap();
        assert!(got.ends_with("My Video.mp4"), "got {got}");
    }
}

fn downloads_active(state: &State<'_, DownloadState>) -> bool {
    state
        .items
        .lock()
        .map(|list| list.iter().any(|i| i.status == "downloading" || i.status == "queued"))
        .unwrap_or(false)
}

#[tauri::command]
async fn engine_versions() -> serde_json::Value {
    // Was a sync command: spawned yt-dlp + did a 30s HTTP call on the command
    // thread, freezing the UI. Run blocking work off-thread.
    tauri::async_runtime::spawn_blocking(|| {
        serde_json::json!({
            "current": local_ytdlp_version(),
            "latest": latest_ytdlp_version().unwrap_or_default(),
        })
    })
    .await
    .unwrap_or_else(|_| serde_json::json!({"current": "", "latest": ""}))
}

#[tauri::command]
async fn update_engine(state: State<'_, DownloadState>) -> Result<String, String> {
    if downloads_active(&state) {
        return Err("busy".to_string());
    }
    tauri::async_runtime::spawn_blocking(download_ytdlp)
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
}

fn build_args(
    mode: &str,
    quality: &str,
    format: &str,
    bitrate: &str,
    codec: &str,
    filename_style: &str,
    subtitle_lang: &str,
    metadata: bool,
    write_thumbnail: bool,
    playlist: bool,
    extra_args: &str,
    out_dir: &str,
    speed_limit: &str,
    multi_audio: bool,
    concurrent_fragments: usize,
    aria2: Option<String>,
) -> Vec<String> {
    let fragments = concurrent_fragments.clamp(1, 16).to_string();
    let mut args = vec![
        "--newline".to_string(),
        "--no-colors".to_string(),
        "--socket-timeout".to_string(),
        "20".to_string(),
        "--js-runtimes".to_string(),
        "node".to_string(),
        // Fetch fragments in parallel: the main "full speed" lever for
        // fragmented (HLS/DASH/YouTube) sources. Default 8, user-changeable.
        "--concurrent-fragments".to_string(),
        fragments,
        "--buffer-size".to_string(),
        "1M".to_string(),
        "--fragment-retries".to_string(),
        "10".to_string(),
        "--retries".to_string(),
        "10".to_string(),
    ];
    if !playlist {
        args.push("--no-playlist".into());
    }

    let height_sel = match quality {
        "4320" => "[height<=4320]",
        "2160" => "[height<=2160]",
        "1440" => "[height<=1440]",
        "1080" => "[height<=1080]",
        "720" => "[height<=720]",
        "480" => "[height<=480]",
        "360" => "[height<=360]",
        "240" => "[height<=240]",
        _ => "",
    };
    let codec_sel = match codec {
        "h264" => "[vcodec*=avc1]",
        "vp9" => "[vcodec*=vp9]",
        "av1" => "[vcodec*=av1]",
        _ => "",
    };
    let sel = format!("{codec_sel}{height_sel}");

    if mode == "audio" {
        args.push("-f".into());
        args.push("bestaudio/best".into());
        if quality != "source" {
            args.push("--extract-audio".into());
            args.push("--audio-format".into());
            args.push(quality.to_string());
        }
        if bitrate != "best" {
            args.push("--audio-quality".into());
            args.push(format!("{}K", bitrate));
        }
    } else if mode == "mute" {
        args.push("-f".into());
        args.push(format!("bv*{sel}/bestvideo{sel}/best"));
    } else if mode == "auto" {
        args.push("-f".into());
        args.push("bv*+ba/best".into());
    } else {
        let expr = if quality == "worst" {
            match format {
                "mp4" => "worst[ext=mp4]/worst".to_string(),
                "webm" => "worst[ext=webm]/worst".to_string(),
                _ => "worst".to_string(),
            }
        } else {
            match format {
                "mp4" => format!("bv*[ext=mp4{sel}]+ba[ext=m4a]/bv*{sel}+ba/b[ext=mp4{sel}]/b{sel}/best"),
                "webm" => format!("bv*[ext=webm{sel}]+ba[ext=webm]/bv*{sel}+ba/b[ext=webm{sel}]/b{sel}/best"),
                _ => format!("bv*{sel}+ba/b{sel}/best"),
            }
        };
        args.push("-f".into());
        args.push(expr);
    }

    if (mode == "video" || mode == "mute")
        && (format == "mp4" || format == "webm" || format == "mkv")
    {
        // Remux only, never re-encode: seconds instead of minutes, no quality loss.
        args.push("--merge-output-format".into());
        args.push(format.to_string());
    }

    let cookies = find_cookies_file();
    if !cookies.is_empty() {
        args.push("--cookies".into());
        args.push(cookies);
    } else if let Some(aria) = aria2 {
        // aria2: 8 parallel connections for direct (non-fragmented) files.
        // Skipped when cookies are in play (aria2 would not send them).
        args.push("--external-downloader".into());
        args.push(aria);
        args.push("--external-downloader-args".into());
        args.push("-x8 -s8 -k1M --file-allocation=none --console-log-level=warn".into());
    }
    if !subtitle_lang.is_empty() {
        args.push("--write-subs".into());
        args.push("--sub-langs".into());
        args.push(subtitle_lang.to_string());
        args.push("--embed-subs".into());
    }
    if metadata {
        args.push("--add-metadata".into());
    }
    if write_thumbnail {
        args.push("--write-thumbnail".into());
        args.push("--convert-thumbnails".into());
        args.push("jpg".into());
    }

    let name_template = if let Some(n) = filename_style.strip_prefix("copy:") {
        format!("%(title)s ({}).%(ext)s", n)
    } else {
        match filename_style {
            "pretty" => "%(title)s [%(resolution)s].%(ext)s".into(),
            "classic" => "%(uploader)s - %(title)s.%(ext)s".into(),
            "nerdy" => "%(id)s - %(title)s [%(format_id)s].%(ext)s".into(),
            _ => "%(title)s.%(ext)s".into(),
        }
    };
    let template = PathBuf::from(out_dir).join(name_template);
    args.push("-o".into());
    args.push(template.to_string_lossy().into_owned());
    if multi_audio {
        args.push("--audio-multistreams".into());
    }
    let limit = speed_limit.trim();
    if !limit.is_empty() {
        args.push("--limit-rate".into());
        args.push(limit.to_string());
    }
    for arg in extra_args.split_whitespace() {
        args.push(arg.to_string());
    }
    args
}

fn parse_progress(line: &str, item: &mut DownloadItem) {
    if line.starts_with("ERROR:") {
        if item.status != "error" {
            item.status = "error".into();
            item.message = friendly_error(line.trim_start_matches("ERROR:").trim());
        }
        return;
    }

    if let Some(rest) = line.split("Destination:").nth(1) {
        let path = rest.trim().to_string();
        if !path.is_empty() {
            item.path = path.clone();
            if let Some(name) = PathBuf::from(&path).file_stem() {
                let name = name.to_string_lossy().into_owned();
                if !name.is_empty() && item.title.starts_with("http") {
                    item.title = name;
                }
            }
        }
    }

    if line.starts_with("[download]") {
        for token in line.split_whitespace() {
            if token.ends_with('%') {
                if let Ok(value) = token.trim_end_matches('%').parse::<f64>() {
                    item.percent = value;
                    if item.status != "done" {
                        item.status = "downloading".into();
                    }
                }
                break;
            }
        }

        let tokens: Vec<&str> = line.split_whitespace().collect();
        if let Some(i) = tokens.iter().position(|t| *t == "at") {
            if let Some(speed) = tokens.get(i + 1) {
                item.speed = (*speed).to_string();
            }
        }
        if let Some(i) = tokens.iter().position(|t| t.eq_ignore_ascii_case("ETA")) {
            if let Some(eta) = tokens.get(i + 1) {
                item.eta = (*eta).to_string();
            }
        }
        if line.contains("has already been downloaded") || line.contains("100%") {
            item.percent = 100.0;
        }
    }
}

fn run_download(
    id: u64,
    url: &str,
    mode: &str,
    quality: &str,
    format: &str,
    bitrate: &str,
    codec: &str,
    filename_style: &str,
    subtitle_lang: &str,
    metadata: bool,
    write_thumbnail: bool,
    playlist: bool,
    extra_args: &str,
    out_dir: &str,
    items: Arc<Mutex<Vec<DownloadItem>>>,
    processes: Arc<Mutex<HashMap<u64, u32>>>,
    gate: Arc<(Mutex<Gate>, Condvar)>,
) {
    let ytdlp = match find_ytdlp() {
        Some(p) => p,
        None => {
            update_item(&items, id, |i| {
                i.status = "error".into();
                i.message = "yt-dlp.exe not found. Reinstall Infallora or place it next to the app.".into();
            });
            return;
        }
    };

    let current_settings = get_settings();
    let mut args = build_args(
        mode,
        quality,
        format,
        bitrate,
        codec,
        filename_style,
        subtitle_lang,
        metadata,
        write_thumbnail,
        playlist,
        extra_args,
        out_dir,
        &current_settings.speed_limit,
        current_settings.multi_audio,
        current_settings.concurrent_fragments,
        aria2_path(),
    );
    if let Some(dir) = find_ffmpeg_dir(&ytdlp) {
        args.push("--ffmpeg-location".into());
        args.push(dir);
    }
    args.push(url.to_string());

    let mut final_status = None;
    for attempt in 0..3 {
    {
        let (mutex, cvar) = &*gate;
        let mut g = lock(mutex);
        while g.active >= g.limit.max(1) {
            g = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        g.active += 1;
    }

    let mut child = match hidden_command(&ytdlp.to_string_lossy())
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            {
                let (mutex, cvar) = &*gate;
                let mut g = lock(mutex);
                g.active = g.active.saturating_sub(1);
                cvar.notify_one();
            }
            update_item(&items, id, |i| {
                i.status = "error".into();
                i.message = e.to_string();
            });
            return;
        }
    };

    if let Some(pid) = child.id().try_into().ok() {
        if let Ok(mut map) = processes.lock() {
            map.insert(id, pid);
        }
    }

    // Read stderr on a side thread so error text is not lost.
    let stderr_items = items.clone();
    let stderr_thread = child.stderr.take().map(|stderr| {
        std::thread::spawn(move || {
            // Stream-process stderr: keep only the first error + counters.
            // (Was: accumulate every line in a Vec — unbounded memory on long downloads.)
            let reader = BufReader::new(stderr);
            let mut first_error: Option<String> = None;
            let mut error_count = 0usize;
            let mut forbidden = false;
            for line in reader.lines().map_while(Result::ok) {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if line.contains("403") || line.contains("Forbidden") {
                    forbidden = true;
                }
                if line.starts_with("ERROR:") {
                    error_count += 1;
                    if first_error.is_none() {
                        first_error = Some(friendly_error(line.trim_start_matches("ERROR:").trim()));
                    }
                }
            }
            if let Some(first) = first_error {
                update_item(&stderr_items, id, |i| {
                    i.status = "error".into();
                    i.message = if error_count > 1 {
                        format!("{} (+{} more)", first, error_count - 1)
                    } else {
                        first
                    };
                });
            }
            (error_count, forbidden)
        })
    });

    if let Some(stdout) = child.stdout.take() {
        // Throttle UI writes: yt-dlp emits many lines/sec; only touch shared
        // state when the integer percent actually changes (or key lines arrive).
        let mut last_pct: i32 = -1;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let pct_int = line
                .split_whitespace()
                .find(|t| t.ends_with('%'))
                .and_then(|t| t.trim_end_matches('%').parse::<f64>().ok())
                .map(|v| v as i32);
            let important = line.starts_with("ERROR:")
                || line.contains("Destination:")
                || line.contains("has already been downloaded");
            if !important {
                match pct_int {
                    Some(p) if p == last_pct => continue,
                    Some(p) => last_pct = p,
                    None => continue,
                }
            }
            if let Some(p) = pct_int {
                last_pct = p;
            }
            let line = line.to_string();
            update_item(&items, id, |i| parse_progress(&line, i));
        }
    }

    let status = child.wait().ok();
    final_status = status;
    let mut forbidden = false;
    if let Some(t) = stderr_thread {
        if let Ok((_, f)) = t.join() {
            forbidden = f;
        }
    }
    if let Ok(mut map) = processes.lock() {
        map.remove(&id);
    }
    {
        let (mutex, cvar) = &*gate;
        let mut g = lock(mutex);
        g.active = g.active.saturating_sub(1);
        cvar.notify_one();
    }

    if forbidden && attempt < 2 {
        update_item(&items, id, |i| {
            i.status = "downloading".into();
            i.message = format!("Retrying after 403 (attempt {})", attempt + 2);
            i.speed.clear();
            i.eta.clear();
        });
        std::thread::sleep(std::time::Duration::from_secs(1 + attempt));
        continue;
    }
    }

    update_item(&items, id, |i| {
        if i.status == "canceled" || i.status == "error" {
            return;
        }
        let ok = final_status.map(|s| s.success()).unwrap_or(false);
        if ok {
            // i.path may point at the deleted intermediate (pre-merge /
            // pre-extract file): resolve to the real final file.
            if let Some(found) = resolve_final_path(&i.path, &i.title, &out_dir) {
                i.path = found;
            }
        }
        if ok && (!i.path.is_empty() || i.percent >= 100.0) {
            i.status = "done".into();
            i.percent = 100.0;
            i.speed.clear();
            i.eta.clear();
        } else {
            i.status = "error".into();
            if i.message.is_empty() {
                i.message = "Download failed. Check the link and try again.".into();
            }
        }
    });
}

#[tauri::command]
fn default_dir() -> String {
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into());
    PathBuf::from(home)
        .join("Downloads")
        .to_string_lossy()
        .into_owned()
}

#[tauri::command]
fn get_downloads(state: State<'_, DownloadState>) -> Vec<DownloadItem> {
    state
        .items
        .lock()
        .map(|list| list.clone())
        .unwrap_or_default()
}

#[tauri::command]
fn reorder_downloads(state: State<'_, DownloadState>, ids: Vec<u64>) {
    if let Ok(mut list) = state.items.lock() {
        let mut positions: HashMap<u64, usize> = HashMap::new();
        for (i, id) in ids.iter().enumerate() {
            positions.insert(*id, i);
        }
        list.sort_by_key(|item| positions.get(&item.id).copied().unwrap_or(usize::MAX));
        save_history(&list);
    }
}

#[tauri::command]
fn start_download(
    url: String,
    mode: String,
    quality: String,
    format: String,
    bitrate: String,
    codec: String,
    filename_style: String,
    subtitle_lang: String,
    metadata: bool,
    write_thumbnail: bool,
    playlist: bool,
    extra_args: String,
    out_dir: String,
    label: String,
    state: State<'_, DownloadState>,
) -> u64 {
    let id = {
        let mut next = lock(&state.next_id);
        *next += 1;
        *next
    };

    let item = DownloadItem {
        id,
        url: url.clone(),
        title: if label.is_empty() { url.clone() } else { label },
        status: "queued".into(),
        percent: 0.0,
        speed: String::new(),
        eta: String::new(),
        path: String::new(),
        message: String::new(),
    };
    {
        let mut list = lock(&state.items);
        list.push(item);
        while list.len() > 100 {
            match list.iter().position(|i| matches!(i.status.as_str(), "done" | "error" | "canceled")) {
                Some(pos) => { list.remove(pos); }
                None => break,
            }
        }
        save_history(&list);
    }
    emit_downloads_changed(&state.items, true);

    {
        let limit = get_settings().max_concurrent.max(1);
        let (mutex, _) = &*state.gate;
        lock(mutex).limit = limit;
    }

    let items = state.items.clone();
    let processes = state.processes.clone();
    let gate = state.gate.clone();
    std::thread::spawn(move || {
        run_download(
            id,
            &url,
            &mode,
            &quality,
            &format,
            &bitrate,
            &codec,
            &filename_style,
            &subtitle_lang,
            metadata,
            write_thumbnail,
            playlist,
            &extra_args,
            &out_dir,
            items,
            processes,
            gate,
        );
    });

    id
}

#[tauri::command]
fn cancel_download(id: u64, state: State<'_, DownloadState>) {
    let pid = state
        .processes
        .lock()
        .ok()
        .and_then(|map| map.get(&id).copied());
    if let Some(pid) = pid {
        #[cfg(windows)]
        let _ = hidden_command("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).spawn();
        #[cfg(not(windows))]
        let _ = hidden_command("kill").arg(pid.to_string()).spawn();
    }
    update_item(&state.items, id, |i| {
        if i.status == "queued" || i.status == "downloading" {
            i.status = "canceled".into();
            i.speed.clear();
            i.eta.clear();
        }
    });
}

#[tauri::command]
fn cancel_all(state: State<'_, DownloadState>) {
    let pids: Vec<u32> = state
        .processes
        .lock()
        .map(|map| map.values().copied().collect())
        .unwrap_or_default();
    for pid in pids {
        #[cfg(windows)]
        let _ = hidden_command("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).spawn();
        #[cfg(not(windows))]
        let _ = hidden_command("kill").arg(pid.to_string()).spawn();
    }
    if let Ok(mut list) = state.items.lock() {
        for item in list.iter_mut() {
            if item.status == "queued" || item.status == "downloading" {
                item.status = "canceled".into();
                item.speed.clear();
                item.eta.clear();
            }
        }
    }
}

#[tauri::command]
fn clear_finished(state: State<'_, DownloadState>) {
    if let Ok(mut list) = state.items.lock() {
        list.retain(|i| i.status == "queued" || i.status == "downloading");
        save_history(&list);
    }
}

#[tauri::command]
fn open_path(path: String) {
    open_file_inner(&path);
}

#[cfg(windows)]
fn shell_open(target: &str) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            5,
        )
    };
    if result as i32 <= 32 {
        let _ = hidden_command("explorer").arg(target).spawn();
    }
}

#[cfg(not(windows))]
fn shell_open(target: &str) {
    let _ = hidden_command("xdg-open").arg(target).spawn();
}

fn open_file_inner(path: &str) {
    // Resolve first: stored paths can be stale intermediates (see
    // resolve_final_path). Falls back to the raw path if nothing matches.
    let resolved = resolve_final_path(path, "", "").unwrap_or_else(|| path.to_string());
    shell_open(&resolved);
}

#[tauri::command]
fn open_file(path: String) {
    open_file_inner(&path);
}

#[tauri::command]
fn open_folder(path: String) {
    // Open the containing folder itself via ShellExecute (wide string, so
    // spaces/unicode paths are safe). The old `explorer /select,<path>`
    // broke on paths with spaces and on stale intermediate paths.
    let resolved = resolve_final_path(&path, "", "").unwrap_or_else(|| path.clone());
    let dir = if Path::new(&resolved).is_dir() {
        resolved.clone()
    } else {
        Path::new(&resolved)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| resolved.clone())
    };
    shell_open(&dir);
}

fn settings_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        PathBuf::from(appdata).join("Infallora").join("settings.json")
    } else {
        PathBuf::from("settings.json")
    }
}

fn settings_cache() -> &'static Mutex<AppSettings> {
    static CACHE: OnceLock<Mutex<AppSettings>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let loaded = std::fs::read_to_string(settings_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Mutex::new(loaded)
    })
}

#[tauri::command]
fn get_settings() -> AppSettings {
    // Cached in memory: was re-reading + re-parsing settings.json from disk on
    // every call (theme poll every 2s, tray labels, every download start...).
    lock(settings_cache()).clone()
}

fn write_settings(settings: &AppSettings) -> Result<(), String> {
    let json = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    atomic_write(&settings_path(), &json)
}

#[tauri::command]
fn set_settings(mut settings: AppSettings) -> Result<(), String> {
    // Guard: some callers (Settings screen) don't carry a download_dir and
    // used to wipe the saved folder on every save.
    if settings.download_dir.trim().is_empty() {
        let existing = get_settings();
        if !existing.download_dir.trim().is_empty() {
            settings.download_dir = existing.download_dir;
        }
    }
    if settings.mode.trim().is_empty() {
        let existing = get_settings();
        if !existing.mode.trim().is_empty() {
            settings.mode = existing.mode;
        }
    }
    if settings.concurrent_fragments == 0 {
        let existing = get_settings();
        settings.concurrent_fragments = if existing.concurrent_fragments > 0 {
            existing.concurrent_fragments
        } else {
            8
        };
    }
    write_settings(&settings)?;
    *lock(settings_cache()) = settings;
    Ok(())
}

/// Persist ONLY the save folder, preserving every other setting.
/// This is the fix for "my save folder is not saved": picking/typing a folder
/// in the main window now calls this immediately.
#[tauri::command]
fn set_download_dir(dir: String) -> Result<(), String> {
    let mut settings = get_settings();
    settings.download_dir = dir;
    write_settings(&settings)?;
    *lock(settings_cache()) = settings;
    Ok(())
}

/// Merge a partial settings patch (only the keys sent are changed).
/// Used by the main window to persist mode/quality/etc. instantly.
#[tauri::command]
fn patch_settings(patch: serde_json::Value) -> Result<AppSettings, String> {
    let mut merged = serde_json::to_value(get_settings()).map_err(|e| e.to_string())?;
    if let (serde_json::Value::Object(patch_map), serde_json::Value::Object(cur_map)) =
        (&patch, &mut merged)
    {
        for (k, v) in patch_map {
            cur_map.insert(k.clone(), v.clone());
        }
    }
    let settings: AppSettings = serde_json::from_value(merged).map_err(|e| e.to_string())?;
    write_settings(&settings)?;
    *lock(settings_cache()) = settings.clone();
    Ok(settings)
}

// --- Custom (macOS-style) window controls: native decorations are disabled ---

#[tauri::command]
fn win_minimize(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.minimize();
    }
}

#[tauri::command]
fn win_toggle_maximize(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        if w.is_maximized().unwrap_or(false) {
            let _ = w.unmaximize();
        } else {
            let _ = w.maximize();
        }
    }
}

#[tauri::command]
fn win_close(app: AppHandle) {
    // Same behaviour as the old Windows X: CloseRequested handler hides to tray.
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.close();
    }
}

#[tauri::command]
fn win_start_drag(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.start_dragging();
    }
}

#[tauri::command]
fn open_settings(app: AppHandle) {
    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[tauri::command]
fn close_settings(app: AppHandle) {
    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.close();
    }
}

fn find_cookies_file() -> String {
    let configured = get_settings().cookies_file;
    if !configured.trim().is_empty() && PathBuf::from(configured.trim()).exists() {
        return configured.trim().to_string();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("cookies.txt");
            if candidate.exists() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        let candidate = PathBuf::from(home).join("Downloads").join("cookies.txt");
        if candidate.exists() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    String::new()
}

fn extra_cookie_args() -> Vec<String> {
    let cookies = find_cookies_file();
    if cookies.is_empty() {
        Vec::new()
    } else {
        vec!["--cookies".to_string(), cookies]
    }
}

fn friendly_error(raw: &str) -> String {
    if raw.contains("This video is not available") {
        let id = raw
            .split_whitespace()
            .find(|part| part.ends_with(':') && part.len() > 2)
            .map(|part| part.trim_end_matches(':'))
            .unwrap_or("");
        if id.is_empty() {
            "Video unavailable".to_string()
        } else {
            format!("Video unavailable ({})", id)
        }
    } else {
        raw.to_string()
    }
}

fn clean_error(text: &str) -> String {
    let mut errors: Vec<String> = text
        .lines()
        .map(|line| line.trim())
        .filter(|line| line.starts_with("ERROR:"))
        .map(|line| friendly_error(line.trim_start_matches("ERROR:").trim()))
        .collect();
    errors.dedup();
    if errors.is_empty() {
        return text.trim().to_string();
    }
    if errors.len() > 1 {
        format!("{} (+{} more)", errors[0], errors.len() - 1)
    } else {
        errors[0].clone()
    }
}

fn preview_link_blocking(url: &str) -> Result<LinkPreview, String> {
    let ytdlp = find_ytdlp().ok_or_else(|| "yt-dlp.exe not found".to_string())?;
    let output = hidden_command(&ytdlp.to_string_lossy())
        .args(["--js-runtimes", "node", "--dump-single-json", "--skip-download", "--no-playlist", "--no-warnings", url])
        .args(extra_cookie_args())
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(clean_error(&String::from_utf8_lossy(&output.stderr)));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
    let seconds = value.get("duration").and_then(|d| d.as_f64()).unwrap_or(0.0) as u64;
    let duration = format!("{:02}:{:02}", seconds / 60, seconds % 60);
    let str_field = |key: &str| -> String {
        value.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
    };
    Ok(LinkPreview {
        title: str_field("title"),
        thumbnail: str_field("thumbnail"),
        duration,
        uploader: {
            let u = str_field("uploader");
            if u.is_empty() { str_field("channel") } else { u }
        },
    })
}

#[tauri::command]
async fn preview_link(url: String) -> Result<LinkPreview, String> {
    tauri::async_runtime::spawn_blocking(move || preview_link_blocking(&url))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
}

fn list_formats_blocking(url: &str) -> Result<Vec<FormatInfo>, String> {
    let ytdlp = find_ytdlp().ok_or_else(|| "yt-dlp.exe not found".to_string())?;
    let output = hidden_command(&ytdlp.to_string_lossy())
        .args(["--js-runtimes", "node", "-F", "--no-playlist", "--no-warnings", url])
        .args(extra_cookie_args())
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(clean_error(&String::from_utf8_lossy(&output.stderr)));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut formats = Vec::new();
    let mut seen = HashSet::new();
    let mut started = false;
    for line in text.lines() {
        if line.starts_with("ID") && line.contains("RESOLUTION") {
            started = true;
            continue;
        }
        if !started || line.trim().is_empty() || line.starts_with("ERROR") || line.starts_with('-') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let ext = parts[1];
        if matches!(ext, "mhtml" | "jpg" | "png" | "webp") {
            continue;
        }
        let kind = if line.contains("audio only") { "audio" } else { "video" };
        let resolution = parts[2].to_string();
        if kind == "video" {
            let height = resolution
                .split('x')
                .nth(1)
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            if height < 144 {
                continue;
            }
        }
        let codec = if line.contains("avc1") || line.contains("h264") {
            "H.264"
        } else if line.contains("vp9") {
            "VP9"
        } else if line.contains("av01") {
            "AV1"
        } else if line.contains("mp4a") {
            "AAC"
        } else if line.contains("opus") {
            "Opus"
        } else {
            ""
        }
        .to_string();
        let size_idx = parts
            .iter()
            .rposition(|p| p.contains("MiB") || p.contains("KiB") || p.contains("GiB"));
        let size = size_idx
            .and_then(|i| parts.get(i))
            .copied()
            .unwrap_or("")
            .trim_start_matches('~')
            .to_string();
        let tbr = size_idx
            .and_then(|i| parts.get(i + 1))
            .filter(|p| p.contains('K') || p.contains('M'))
            .copied()
            .unwrap_or("")
            .trim_start_matches('~')
            .to_string();
        let fps = parts
            .get(3)
            .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
            .copied()
            .unwrap_or("")
            .to_string();
        let key = (resolution.clone(), codec.clone(), size.clone());
        if !seen.insert(key) {
            continue;
        }
        formats.push(FormatInfo {
            id: parts[0].to_string(),
            ext: ext.to_string(),
            resolution,
            codec,
            size,
            tbr,
            fps,
            kind: kind.to_string(),
        });
    }
    Ok(formats)
}

#[tauri::command]
async fn list_formats(url: String) -> Result<Vec<FormatInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || list_formats_blocking(&url))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
}

#[tauri::command]
async fn pick_cookies_file() -> Option<String> {
    tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .add_filter("Cookies", &["txt"])
            .pick_file()
            .map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
async fn pick_folder() -> Option<String> {
    tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .pick_folder()
            .map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .ok()
    .flatten()
}

fn playlist_duration(value: Option<&serde_json::Value>) -> String {
    let seconds = value.and_then(|v| v.as_f64()).unwrap_or(0.0) as u64;
    if seconds == 0 {
        return String::new();
    }
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn list_playlist_blocking(url: &str) -> Result<Vec<PlaylistEntry>, String> {
    let ytdlp = find_ytdlp().ok_or_else(|| "yt-dlp.exe not found".to_string())?;
    let output = hidden_command(&ytdlp.to_string_lossy())
        .args(["--js-runtimes", "node", "--flat-playlist", "--dump-single-json", "--skip-download", "--no-warnings", url])
        .args(extra_cookie_args())
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(clean_error(&String::from_utf8_lossy(&output.stderr)));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    if let Some(list) = value.get("entries").and_then(|e| e.as_array()) {
        for (i, item) in list.iter().enumerate() {
            let text = |key: &str| -> String {
                item.get(key)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            let title = {
                let t = text("title");
                if t.is_empty() { format!("Video {}", i + 1) } else { t }
            };
            let thumbnail = {
                let t = text("thumbnail");
                if !t.is_empty() {
                    t
                } else {
                    item.get("thumbnails")
                        .and_then(|v| v.as_array())
                        .and_then(|list| list.first())
                        .and_then(|th| th.get("url").and_then(|u| u.as_str()))
                        .unwrap_or("")
                        .to_string()
                }
            };
            entries.push(PlaylistEntry {
                index: i + 1,
                title,
                duration: playlist_duration(item.get("duration")),
                thumbnail,
                url: {
                    let u = text("url");
                    if u.is_empty() { text("webpage_url") } else { u }
                },
            });
        }
    }
    Ok(entries)
}

fn resolve_output_blocking(out_dir: String, url: String, filename_style: String) -> Result<serde_json::Value, String> {
    let ytdlp = find_ytdlp().ok_or_else(|| "yt-dlp.exe not found".to_string())?;
    let style = if filename_style.starts_with("copy:") {
        "basic".to_string()
    } else {
        filename_style
    };
    let name_template = match style.as_str() {
        "pretty" => "%(title)s [%(resolution)s].%(ext)s",
        "classic" => "%(uploader)s - %(title)s.%(ext)s",
        "nerdy" => "%(id)s - %(title)s [%(format_id)s].%(ext)s",
        _ => "%(title)s.%(ext)s",
    };
    let template = PathBuf::from(&out_dir).join(name_template);
    let output = hidden_command(&ytdlp.to_string_lossy())
        .args(["--js-runtimes", "node", "--print", "filename", "--skip-download", "--no-warnings"])
        .arg("-o").arg(template.to_string_lossy().into_owned())
        .arg(&url)
        .args(extra_cookie_args())
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(clean_error(&String::from_utf8_lossy(&output.stderr)));
    }
    let filename = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .last()
        .unwrap_or("")
        .to_string();
    let full = PathBuf::from(&out_dir).join(&filename);
    Ok(serde_json::json!({
        "filename": filename,
        "path": full.to_string_lossy().into_owned(),
        "exists": full.exists(),
    }))
}

#[tauri::command]
async fn resolve_output(out_dir: String, url: String, filename_style: String) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || resolve_output_blocking(out_dir, url, filename_style))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
}

#[tauri::command]
async fn search_videos(query: String) -> Result<Vec<PlaylistEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let query = query.trim().to_string();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let target = format!("ytsearch20:{query}");
        list_playlist_blocking(&target)
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
}

#[tauri::command]
async fn list_playlist(url: String) -> Result<Vec<PlaylistEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || list_playlist_blocking(&url))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
}

#[tauri::command]
async fn notify(app: AppHandle, title: String, body: String, path: String) -> Result<(), String> {
    use tauri_plugin_notification::NotificationExt;
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .extra("path", &path)
        .show()
        .map_err(|e| e.to_string())
}

fn tray_label(key: &str) -> &'static str {
    match get_settings().language.as_str() {
        "ar" => match key { "show" => "إظهار", "quit" => "خروج", _ => "إنفالورا" },
        "fr" => match key { "show" => "Afficher", "quit" => "Quitter", _ => "Infallora" },
        "es" => match key { "show" => "Mostrar", "quit" => "Salir", _ => "Infallora" },
        "de" => match key { "show" => "Anzeigen", "quit" => "Beenden", _ => "Infallora" },
        "tr" => match key { "show" => "Göster", "quit" => "Çık", _ => "Infallora" },
        _ => match key { "show" => "Show", "quit" => "Quit", _ => "Infallora" },
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_deep_link::init())
        .manage(DownloadState::default())
        .setup(|app| {
            *lock(app_handle_slot()) = Some(app.handle().clone());
            {
                use tauri_plugin_notification::NotificationExt;
                let _ = app.notification().on_action(|action| {
                    if action.action_id() != "tap" { return; }
                    let path = action
                        .notification()
                        .and_then(|n| n.extra().get("path"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !path.is_empty() { open_file_inner(path); }
                });
            }
            let updater_handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(8));
                if !get_settings().engine_auto_update {
                    return;
                }
                if let Some(state) = updater_handle.try_state::<DownloadState>() {
                    if downloads_active(&state) {
                        return;
                    }
                }
                let current = local_ytdlp_version();
                let latest = match latest_ytdlp_version() {
                    Ok(v) => v,
                    Err(_) => return,
                };
                if latest.is_empty() || current == latest {
                    return;
                }
                let _ = download_ytdlp();
            });

            // Deep links: infallora://<url>
            let handle = app.handle().clone();
            app.listen("deep-link://new-url", move |event| {
                let raw = event.payload();
                let url = serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_string());
                let _ = handle.emit("infallora:open-url", url);
            });

            // System tray
            use tauri::menu::{Menu, MenuItem};
            let show = MenuItem::with_id(app, "show", tray_label("show"), true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", tray_label("quit"), true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.ico"))?;
            tauri::tray::TrayIconBuilder::new()
                .icon(icon)
                .tooltip(tray_label("app"))
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::Click {
                        button: tauri::tray::MouseButton::Left,
                        ..
                    } = event
                    {
                        if let Some(w) = tray.app_handle().get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                })
                .build(app)?;

            // Close hides to tray
            if let Some(window) = app.get_webview_window("main") {
                let w = window.clone();
                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = w.hide();
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            default_dir,
            get_downloads,
            start_download,
            cancel_download,
            cancel_all,
            clear_finished,
            open_path,
            open_file,
            open_folder,
            preview_link,
            list_formats,
            get_settings,
            set_settings,
            set_download_dir,
            patch_settings,
            win_minimize,
            win_toggle_maximize,
            win_close,
            win_start_drag,
            open_settings,
            close_settings,
            pick_folder,
            pick_cookies_file,
            list_playlist,
            engine_versions,
            update_engine,
            notify,
            reorder_downloads,
            search_videos,
            resolve_output,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Infallora");
}
