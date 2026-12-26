// pymss warm GPU daemon runner, Karaoke preparation pipeline & FIFO background playlist queue.

#![allow(dead_code)]

use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::karaoke_models::{
    KaraokeLocalStore, KaraokePlaylistItem, KaraokePymssModel, KaraokeQueueItemStatus,
    KaraokeQueueProgress, KaraokeServerConfig, PitchTrack,
    karaoke_song_key, karaoke_stem_key, separate_mid_side_pcm,
};
use super::karaoke_server::KaraokeServerClient;
use super::models::Track;
use crate::native::karaoke::NativeKaraokeApi;

const SAMPLE_RATE: i32 = 44_100;
const CHANNELS: i32 = 2;
const WARM_DAEMON_IDLE_SECONDS: u64 = 60;
const BRIDGE_SCRIPT_NAME: &str = "lx_rust_pymss_bridge.py";
const READY_MARKER: &str = "pymss-cu128.ready";
const PYMSS_BRIDGE_SCRIPT: &str = include_str!("../../assets/pymss_bridge.py");
const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(180);
const DAEMON_TAIL_LINES: usize = 20;
const MAX_STEM_CACHE_BYTES: u64 = 1024 * 1024 * 1024;
const CLOUD_POLL_LIMIT: u32 = 240;
const CLOUD_POLL_DELAY: Duration = Duration::from_millis(1500);
const SOURCE_LOCAL_AI: &str = "local_ai";
const SOURCE_CLOUD_AI: &str = "cloud_ai";

// ---------------------------------------------------------------------------
// pymss add-on probe
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PymssAddonStatus {
    pub onnx_ready: bool,
    pub installed: bool,
    pub addon_dir: PathBuf,
    pub python_path: PathBuf,
    pub gpu_name: Option<String>,
    pub cuda_ready: bool,
    pub disk_bytes: u64,
}

fn python_executable(addon_dir: &Path) -> PathBuf {
    let venv = addon_dir.join(".venv");
    let windows = venv.join("Scripts").join("python.exe");
    if windows.is_file() {
        return windows;
    }
    let unix = venv.join("bin").join("python");
    if unix.is_file() {
        return unix;
    }
    windows
}

fn has_pymss_site_packages(addon_dir: &Path) -> bool {
    let venv = addon_dir.join(".venv");
    venv.join("Lib").join("site-packages").join("pymss").is_dir()
        || venv
            .join("lib")
            .join("python3.12")
            .join("site-packages")
            .join("pymss")
            .is_dir()
}

fn pymss_installed(addon_dir: &Path) -> bool {
    python_executable(addon_dir).is_file()
        && (addon_dir.join(READY_MARKER).is_file() || has_pymss_site_packages(addon_dir))
}

fn hidden_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn directory_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            match fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => directory_bytes(&path),
                Ok(meta) => meta.len(),
                Err(_) => 0,
            }
        })
        .sum()
}

/// Runs `command` with a timeout, returning `(exit_success, combined_stdout_stderr)`.
fn run_capture_with_timeout(mut command: Command, timeout: Duration) -> Option<(bool, String)> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        if let Some(stderr) = stderr.as_mut() {
            let mut err_text = String::new();
            let _ = stderr.read_to_string(&mut err_text);
            text.push_str(&err_text);
        }
        let _ = tx.send(text);
    });
    let deadline = Instant::now() + timeout;
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                return None;
            }
        }
    };
    let text = rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
    Some((success, text))
}

fn detect_nvidia_gpu_name() -> Option<String> {
    let mut command = hidden_command(Path::new("nvidia-smi"));
    command.args(["--query-gpu=name,memory.total", "--format=csv,noheader"]);
    let (success, output) = run_capture_with_timeout(command, Duration::from_secs(4))?;
    if !success {
        return None;
    }
    let line = output.lines().next().unwrap_or("").trim().to_string();
    (!line.is_empty()).then_some(line)
}

fn check_cuda_ready(python: &Path) -> bool {
    let mut command = hidden_command(python);
    command.arg("-c").arg(
        "import torch, pymss; print('CUDA_OK' if torch.cuda.is_available() else 'CPU_ONLY')",
    );
    run_capture_with_timeout(command, Duration::from_secs(15))
        .is_some_and(|(_, output)| output.contains("CUDA_OK"))
}

pub fn probe_pymss_status(store: &KaraokeLocalStore) -> PymssAddonStatus {
    let addon_dir = store.pymss_addon_dir();
    let python_path = python_executable(&addon_dir);
    let installed = pymss_installed(&addon_dir);
    let cuda_ready = installed && check_cuda_ready(&python_path);
    let gpu_name = detect_nvidia_gpu_name();
    let disk_bytes = directory_bytes(&addon_dir);
    PymssAddonStatus { onnx_ready: onnx("probe", store.root_dir()).is_ok(), installed, addon_dir, python_path, gpu_name, cuda_ready, disk_bytes }
}

// ---------------------------------------------------------------------------
// Warm GPU daemon
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum DaemonJobOutcome {
    Success,
    BrokenPipe(String),
    JobError(String),
}

fn push_bounded_line(tail: &mut VecDeque<String>, line: &str) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    tail.push_back(trimmed.chars().take(200).collect());
    while tail.len() > DAEMON_TAIL_LINES {
        tail.pop_front();
    }
}

fn push_tail(tail: &Arc<Mutex<VecDeque<String>>>, line: &str) {
    let mut guard = tail.lock().unwrap_or_else(|e| e.into_inner());
    push_bounded_line(&mut guard, line);
}

fn tail_summary(tail: &Arc<Mutex<VecDeque<String>>>) -> String {
    tail.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join(" | ")
}

fn format_tail(detail: &str) -> String {
    if detail.trim().is_empty() { String::new() } else { format!("：{detail}") }
}

/// Parses `PROGRESS <percent> <message>` payload into `(0..=1 fraction, message)`.
fn parse_progress(rest: &str) -> Option<(f32, &str)> {
    let rest = rest.trim_start();
    let (percent_text, message) = match rest.split_once(char::is_whitespace) {
        Some((percent, message)) => (percent, message.trim_start()),
        None => (rest, ""),
    };
    let percent: f32 = percent_text.parse().ok()?;
    Some(((percent / 100.0).clamp(0.0, 1.0), message))
}

fn ensure_bridge_script(addon_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(addon_dir)
        .with_context(|| format!("无法创建 pymss 选装包目录：{}", addon_dir.display()))?;
    let target = addon_dir.join(BRIDGE_SCRIPT_NAME);
    let up_to_date = fs::read_to_string(&target)
        .map(|text| text == PYMSS_BRIDGE_SCRIPT)
        .unwrap_or(false);
    if !up_to_date {
        fs::write(&target, PYMSS_BRIDGE_SCRIPT)
            .with_context(|| format!("无法写入 pymss_bridge.py：{}", target.display()))?;
    }
    Ok(target)
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

struct DaemonProcess {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    tail: Arc<Mutex<VecDeque<String>>>,
}

impl DaemonProcess {
    /// Spawns the process, pipes stdout/stderr, and waits for the `READY` line.
    fn launch(mut command: Command) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().context("无法启动 pymss 热进程")?;
        let stdin = child.stdin.take().context("无法打开 pymss 热进程标准输入")?;
        let stdout = child.stdout.take().context("无法打开 pymss 热进程标准输出")?;
        let stderr = child.stderr.take();
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let (line_tx, line_rx) = mpsc::channel::<String>();
        let stdout_tail = tail.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = line.trim_end_matches(['\r', '\n']).to_string();
                        push_tail(&stdout_tail, &text);
                        if line_tx.send(text).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        if let Some(stderr) = stderr {
            let stderr_tail = tail.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => push_tail(&stderr_tail, line.trim()),
                    }
                }
            });
        }
        let mut process = Self { child, stdin, lines: line_rx, tail };
        let deadline = Instant::now() + DAEMON_READY_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let detail = tail_summary(&process.tail);
                process.kill();
                bail!("pymss 热进程启动超时{}", format_tail(&detail));
            }
            match process.lines.recv_timeout(remaining) {
                Ok(line) if line.trim() == "READY" => return Ok(process),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let detail = tail_summary(&process.tail);
                    process.kill();
                    bail!("pymss 热进程启动超时{}", format_tail(&detail));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let code =
                        process.child.wait().ok().and_then(|status| status.code()).unwrap_or(-1);
                    let detail = tail_summary(&process.tail);
                    process.kill();
                    bail!("pymss 热进程启动失败（退出码 {code}）{}", format_tail(&detail));
                }
            }
        }
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()
    }

    fn run_job(
        &mut self,
        request_json: &str,
        on_progress: &mut dyn FnMut(f32, &str),
    ) -> DaemonJobOutcome {
        if self.write_line(request_json).is_err() {
            return DaemonJobOutcome::BrokenPipe("pymss 热进程已断开：无法写入请求".to_string());
        }
        let mut tail: VecDeque<String> = VecDeque::new();
        loop {
            match self.lines.recv() {
                Ok(line) => {
                    let trimmed = line.trim();
                    if let Some(rest) = line.strip_prefix("PROGRESS ") {
                        if let Some((fraction, message)) = parse_progress(rest) {
                            on_progress(fraction, message);
                        }
                    } else if trimmed == "JOB_OK" {
                        return DaemonJobOutcome::Success;
                    } else if let Some(message) = line.strip_prefix("JOB_ERR ") {
                        return DaemonJobOutcome::JobError(message.trim().to_string());
                    } else if trimmed == "JOB_ERR" {
                        return DaemonJobOutcome::JobError("pymss 分离失败".to_string());
                    } else if trimmed == "IDLE_EXIT" {
                        return DaemonJobOutcome::BrokenPipe("pymss 热进程空闲自动退出".to_string());
                    } else if !trimmed.is_empty() {
                        push_bounded_line(&mut tail, trimmed);
                    }
                }
                Err(_) => {
                    let detail = if tail.is_empty() {
                        "pymss 热进程意外退出".to_string()
                    } else {
                        tail.iter().cloned().collect::<Vec<_>>().join(" | ")
                    };
                    return DaemonJobOutcome::BrokenPipe(detail);
                }
            }
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn shutdown(&mut self) {
        let _ = self.write_line("{\"cmd\":\"shutdown\"}");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    self.kill();
                    break;
                }
            }
        }
    }
}

fn spawn_daemon(addon_dir: &Path) -> Result<DaemonProcess> {
    let python = python_executable(addon_dir);
    ensure!(python.is_file(), "pymss GPU 选装包未安装，请先在「设置 → K 歌服务」安装。");
    let bridge = ensure_bridge_script(addon_dir)?;
    let mut command = hidden_command(&python);
    command
        .arg("-u")
        .arg(&bridge)
        .arg("--daemon")
        .arg(WARM_DAEMON_IDLE_SECONDS.to_string())
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8");
    DaemonProcess::launch(command)
}

/// Persistent warm `pymss_bridge.py --daemon` process shared by foreground preparation and the
/// background playlist queue. Serializes jobs through a mutex and respawns once on idle exit.
pub struct PymssWarmDaemon {
    state: Mutex<Option<DaemonProcess>>,
}

impl Default for PymssWarmDaemon {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PymssWarmDaemon {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl PymssWarmDaemon {
    pub fn new() -> Self {
        Self { state: Mutex::new(None) }
    }

    pub fn separate(
        &self,
        store: &KaraokeLocalStore,
        orig_pcm: &Path,
        acc_pcm: &Path,
        voc_pcm: &Path,
        model: KaraokePymssModel,
        on_progress: &mut dyn FnMut(f32, &str),
    ) -> Result<()> {
        ensure!(orig_pcm.is_file(), "原始 PCM 文件不存在：{}", orig_pcm.display());
        for out in [acc_pcm, voc_pcm] {
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent)?;
            }
        }
        let addon_dir = store.pymss_addon_dir();
        let models_dir = store.pymss_models_dir();
        let request = serde_json::json!({
            "orig_pcm": absolute_path(orig_pcm).to_string_lossy(),
            "acc_pcm": absolute_path(acc_pcm).to_string_lossy(),
            "voc_pcm": absolute_path(voc_pcm).to_string_lossy(),
            "models_dir": absolute_path(&models_dir).to_string_lossy(),
            "catalog_model": model.catalog_name(),
            "mode": model.mode(),
        })
        .to_string();

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut last_error: Option<String> = None;
        for attempt in 0..2 {
            let alive = state.as_mut().is_some_and(|process| process.is_alive());
            if !alive {
                if let Some(mut dead) = state.take() {
                    dead.kill();
                }
                *state = Some(spawn_daemon(&addon_dir)?);
            }
            let outcome = state
                .as_mut()
                .expect("daemon process is running")
                .run_job(&request, on_progress);
            match outcome {
                DaemonJobOutcome::Success => {
                    for out in [acc_pcm, voc_pcm] {
                        let valid = fs::metadata(out)
                            .map(|meta| meta.is_file() && meta.len() > 0)
                            .unwrap_or(false);
                        ensure!(valid, "pymss GPU 分离未生成输出：{}", out.display());
                    }
                    return Ok(());
                }
                DaemonJobOutcome::JobError(message) => bail!("pymss GPU 分离失败：{message}"),
                DaemonJobOutcome::BrokenPipe(detail) => {
                    if let Some(mut dead) = state.take() {
                        dead.kill();
                    }
                    last_error = Some(detail);
                    if attempt == 1 {
                        break;
                    }
                }
            }
        }
        Err(last_error
            .map(anyhow::Error::msg)
            .unwrap_or_else(|| anyhow!("pymss GPU 分离失败")))
    }

    pub fn shutdown(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut process) = state.take() {
            process.shutdown();
        }
    }
}

// ---------------------------------------------------------------------------
// Foreground stems preparation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PreparedKaraokeStems {
    pub stem_key: String,
    pub acc_pcm: PathBuf,
    pub voc_pcm: PathBuf,
    pub pitch_track: PitchTrack,
    /// `"local_fast"`, `"cache"`, `"local_ai"` or `"cloud_ai"`.
    pub origin: String,
    pub temp_dir: Option<PathBuf>,
    lease: Option<Arc<Scratch>>,
    pin: Option<Arc<Mutex<()>>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn load_pitch_track(path: &Path) -> Result<PitchTrack> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("无法读取音高轨：{}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("音高轨格式无效：{}", path.display()))
}

fn write_pitch_track(path: &Path, track: &PitchTrack) -> Result<()> {
    let text = serde_json::to_string(track)?;
    fs::write(path, text).with_context(|| format!("无法写入音高轨：{}", path.display()))
}

fn remove_cache_files(cache_dir: &Path, files: &[&Path]) {
    for file in files {
        let _ = fs::remove_file(file);
    }
    let _ = fs::remove_file(cache_dir.join("source.txt"));
    let _ = fs::remove_file(cache_dir.join("model.txt"));
}

fn touch_cache_dir(cache_dir: &Path) {
    // Creating and removing a child entry bumps the directory mtime for LRU pruning.
    let stamp = cache_dir.join(".touch");
    if fs::write(&stamp, b"").is_ok() {
        let _ = fs::remove_file(&stamp);
    }
}

fn normalize_cloud_progress(progress: f32) -> f32 {
    let value = if progress > 1.0 { progress / 100.0 } else { progress };
    value.clamp(0.0, 1.0)
}

fn is_cloud_done_status(status: &str) -> bool {
    matches!(
        status,
        "done" | "ready" | "completed" | "complete" | "succeeded" | "success" | "finished"
    )
}

fn is_cloud_failed_status(status: &str) -> bool {
    matches!(status, "failed" | "error" | "cancelled" | "canceled")
}

/// Retries mid-side separation on transient Windows sharing violations (a freshly written
/// `decoded.pcm` can briefly be locked by antivirus/indexers right after decoding).
fn separate_pcm_with_retry(decoded: &Path, acc_pcm: &Path, voc_pcm: &Path) -> Result<()> {
    let mut attempts = 0;
    loop {
        match separate_mid_side_pcm(decoded, acc_pcm, voc_pcm) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let sharing_violation = error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.raw_os_error() == Some(32))
                });
                attempts += 1;
                if !sharing_violation || attempts >= 4 {
                    return Err(error);
                }
                thread::sleep(Duration::from_millis(40 * attempts));
            }
        }
    }
}

/// Offline fallback: decodes the audio into a temp dir, runs mid-side separation and returns
/// an empty v2 pitch track. `temp_dir` owns `acc.pcm` / `voc.pcm` and must be cleaned up by caller.
pub fn prepare_local_fast<F>(
    audio_path: &Path,
    stem_key: &str,
    mut on_progress: F,
) -> Result<PreparedKaraokeStems>
where
    F: FnMut(f32, &str),
{
    ensure!(audio_path.is_file(), "输入音频不存在：{}", audio_path.display());
    let temp_dir = std::env::temp_dir()
        .join(format!("lx-karaoke-fast-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir)
        .with_context(|| format!("无法创建临时目录：{}", temp_dir.display()))?;
    let decoded = temp_dir.join("decoded.pcm");
    let acc_pcm = temp_dir.join("acc.pcm");
    let voc_pcm = temp_dir.join("voc.pcm");
    let result = (|| -> Result<()> {
        on_progress(0.1, "解码音频…");
        NativeKaraokeApi::global()?.decode_to_pcm(audio_path, &decoded, SAMPLE_RATE, CHANNELS)?;
        on_progress(0.55, "分离伴奏与人声…");
        separate_pcm_with_retry(&decoded, &acc_pcm, &voc_pcm)?;
        let _ = fs::remove_file(&decoded);
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&temp_dir);
        return Err(error.context("本地快速伴奏准备失败"));
    }
    on_progress(1.0, "本地快速伴奏已就绪");
    Ok(PreparedKaraokeStems {
        stem_key: stem_key.to_string(),
        acc_pcm,
        voc_pcm,
        pitch_track: PitchTrack { version: 2, ..PitchTrack::default() },
        origin: "local_fast".to_string(),
        pin: None,
        lease: Some(Arc::new(Scratch(temp_dir.clone()))),
        temp_dir: Some(temp_dir),
    })
}

const ONNX_SCRIPT: &str = include_str!("../../assets/local_onnx.py");
const CPU_MODEL: &str = "Inst_Main";

fn onnx(mode: &str, work: &Path) -> Result<()> {
    let base = std::env::current_exe()?.parent().context("无法定位程序目录")?.to_owned();
    let models = std::env::var_os("LX_ONNX_MODELS").map(PathBuf::from).unwrap_or_else(|| base.join("models"));
    let python = std::env::var_os("LX_ONNX_PYTHON").map(PathBuf::from).unwrap_or_else(|| {
        let bundled = base.join("python/python.exe");
        if bundled.is_file() { bundled } else { PathBuf::from("python") }
    });
    ensure!(models.join("crepe_small.onnx").is_file() && (mode == "pitch" || models.join("Inst_Main.onnx").is_file()), "缺少本地 ONNX 模型：{}", models.display());
    let mut cmd = hidden_command(&python);
    cmd.args(["-I", "-B", "-X", "utf8", "-c", ONNX_SCRIPT, mode]).arg(models).arg(work);
    let timeout = Duration::from_secs(if mode == "probe" { 20 } else { 3600 });
    let (ok, detail) = run_capture_with_timeout(cmd, timeout).context("无法运行本机 ONNX，请检查 LX_ONNX_PYTHON 和依赖或推理超时")?;
    ensure!(ok, "ONNX 推理失败：{}", detail.trim());
    Ok(())
}

fn validate_stems(dir: &Path, key: &str, cfg: &KaraokeServerConfig) -> Result<PreparedKaraokeStems> {
    let source = fs::read_to_string(dir.join("source.txt"))?;
    let model = fs::read_to_string(dir.join("model.txt"))?;
    let matches = if cfg.use_local_ai_compute {
        source.trim() == SOURCE_LOCAL_AI && (model.trim() == CPU_MODEL ||
            (cfg.use_pymss_gpu && model.trim() == cfg.resolved_pymss_model().catalog_name()))
    } else {
        cfg.cloud_allowed() && source.trim() == SOURCE_CLOUD_AI && model.trim() == "cloud-v5"
    };
    ensure!(matches, "缓存模型不匹配");
    let acc_pcm = dir.join("acc.pcm");
    let voc_pcm = dir.join("voc.pcm");
    let len = fs::metadata(&acc_pcm)?.len();
    ensure!(acc_pcm.is_file() && voc_pcm.is_file() && len > 0 && len % 8 == 0 && len == fs::metadata(&voc_pcm)?.len(), "PCM 轨道长度无效");
    let pitch_track = load_pitch_track(&dir.join("pitch.json"))?;
    ensure!(pitch_track.version == 5 && pitch_track.sample_rate == 44100 && pitch_track.hop_ms == 20 && pitch_track.bars.iter().all(|b| b.start_ms < b.end_ms && (0.0..=127.0).contains(&b.midi)), "需要有效的 v5 音高轨");
    Ok(PreparedKaraokeStems { stem_key: key.into(), acc_pcm, voc_pcm, pitch_track, origin: "cache".into(), temp_dir: None, lease: None, pin: None })
}

pub(super) fn cached_stems(store: &KaraokeLocalStore, key: &str, cfg: &KaraokeServerConfig) -> Result<PreparedKaraokeStems> {
    let root = store.stem_cache_path(key);
    let dir = match fs::read_to_string(root.join("current")) {
        Ok(id) => root.join(uuid::Uuid::parse_str(&id)?.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => root,
        Err(e) => return Err(e.into()),
    };
    validate_stems(&dir, key, cfg)
}

#[derive(Debug)]
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) { if !self.0.as_os_str().is_empty() { let _ = fs::remove_dir_all(&self.0); } }
}

// Both the UI and FIFO take the same per-song lock before resolving any audio.
pub(super) fn cache_busy(dir: &Path) -> bool {
    JOBS.lock().unwrap_or_else(|e| e.into_inner()).get(dir).is_some_and(|v| v.strong_count() > 0)
}

static JOBS: std::sync::LazyLock<Mutex<HashMap<PathBuf, std::sync::Weak<Mutex<()>>>>> = std::sync::LazyLock::new(Default::default);

#[allow(clippy::too_many_arguments)]
pub fn prepare_ai_stems(
    store: &KaraokeLocalStore, daemon: &PymssWarmDaemon,
    resolve: &dyn Fn(&Track) -> Result<PathBuf>, track: &Track, force: bool,
    local: Option<bool>, model: Option<KaraokePymssModel>, upload: Option<bool>,
    mut progress: impl FnMut(f32, &str),
) -> Result<PreparedKaraokeStems> {
    let song = karaoke_song_key(&track.title, &track.artist);
    let key = karaoke_stem_key(&song, track.duration_ms);
    let root = store.stem_cache_path(&key);
    let job = {
        let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
        jobs.retain(|_, v| v.strong_count() > 0);
        let lock = jobs.get(&root).and_then(|w| w.upgrade()).unwrap_or_default();
        jobs.insert(root.clone(), Arc::downgrade(&lock));
        lock
    };
    let _guard = job.lock().unwrap_or_else(|e| e.into_inner());
    let mut cfg = store.load_config();
    if let Some(local) = local { cfg.use_local_ai_compute = local; }
    let model = model.unwrap_or_else(|| cfg.resolved_pymss_model());
    cfg.pymss_model = match model { KaraokePymssModel::BsRoformerHyperAceV2 => "BS_ROFORMER_HYPERACE_V2", KaraokePymssModel::DualityKara2 => "DUALITY_KARA2" }.into();
    if !force && let Ok(mut found) = cached_stems(store, &key, &cfg) {
        touch_cache_dir(&root);
        progress(1.0, "已加载本地伴奏缓存");
        found.pin = Some(job.clone());
        return Ok(found);
    }
    ensure!(cfg.use_local_ai_compute || cfg.cloud_allowed(), "请先在设置中明确启用并配置云端 AI");
    let id = uuid::Uuid::new_v4().to_string();
    let work = root.join(&id);
    fs::create_dir_all(&work)?;
    let mut scratch = Scratch(work.clone());
    let duration = track.duration_ms / 1000;
    let (source, tag) = if cfg.use_local_ai_compute {
        let audio = resolve(track)?;
        ensure!(audio.is_file(), "输入音频不存在：{}", audio.display());
        let orig = work.join("orig.pcm");
        progress(0.06, "解码本曲音频…");
        NativeKaraokeApi::global()?.decode_to_pcm(&audio, &orig, SAMPLE_RATE, CHANNELS)?;
        let addon = store.pymss_addon_dir();
        let gpu = cfg.use_pymss_gpu && pymss_installed(&addon) && check_cuda_ready(&python_executable(&addon)) &&
            daemon.separate(store, &orig, &work.join("acc.pcm"), &work.join("voc.pcm"), model,
                &mut |f, msg| progress(0.1 + f * 0.7, msg)).is_ok();
        if gpu {
            progress(0.82, "CREPE Small v5 参考音高…");
            onnx("pitch", &work)?;
        } else {
            progress(0.12, "本机 CPU：Inst_Main 分离与 CREPE Small v5 音高…");
            onnx("cpu", &work)?;
        }
        ensure!(fs::metadata(&orig)?.len() == fs::metadata(work.join("voc.pcm"))?.len(), "分离结果长度与原曲不符");
        fs::remove_file(orig)?;
        (SOURCE_LOCAL_AI, if gpu { model.catalog_name() } else { CPU_MODEL })
    } else {
        prepare_cloud_stems(&work, &cfg, &|| resolve(track), &song, &key, duration, force, &mut progress)?;
        (SOURCE_CLOUD_AI, "cloud-v5")
    };
    fs::write(work.join("source.txt"), source)?;
    fs::write(work.join("model.txt"), tag)?;
    let mut prepared = validate_stems(&work, &key, &cfg)?;
    // Publish one pointer, never replace open PCM files or discard the previous generation on failure.
    let next = work.join("next");
    fs::write(&next, id)?;

    super::karaoke_models::retry_sharing(|| fs::rename(&next, root.join("current")))?;
    scratch.0.clear();
    let _ = fs::write(root.join("source.txt"), source);
    let _ = store.prune_stems_cache(MAX_STEM_CACHE_BYTES, [&key]);
    prepared.pin = Some(job.clone());
    prepared.origin = if tag == CPU_MODEL { "cpu_ai" } else { source }.into();
    if cfg.use_local_ai_compute && cfg.auto_upload_local_stems && upload.unwrap_or(true) && cfg.is_configured() {
        if let Err(e) = KaraokeServerClient::upload_stems_to_server(&cfg, &key, &song, duration,
            &prepared.acc_pcm, &prepared.voc_pcm, &work.join("pitch.json"), &format!("pc_{tag}"), &mut progress) {
            progress(1.0, &format!("本机已就绪，上传失败：{e}"));
            return Ok(prepared);
        }
    }
    progress(1.0, "AI 伴奏已就绪");
    Ok(prepared)
}

fn prepare_cloud_stems(
    cache_dir: &Path,
    config: &KaraokeServerConfig,
    resolve: &dyn Fn() -> Result<PathBuf>,
    song_key: &str,
    stem_key: &str,
    duration_sec: u64,
    force_regenerate: bool,
    on_progress: &mut dyn FnMut(f32, &str),
) -> Result<PreparedKaraokeStems> {
    on_progress(0.12, "查询云端伴奏缓存…");
    let existing_ready = if force_regenerate {
        false
    } else {
        KaraokeServerClient::check_stem(config, stem_key)
            .map(|check| check.ready)
            .unwrap_or(false)
    };
    if !existing_ready {
        on_progress(0.18, "读取本曲音频并上传…");
        let job = KaraokeServerClient::prepare_stem(
            config,
            stem_key,
            song_key,
            duration_sec,
            &resolve()?,
            force_regenerate,
        )
        .context("上传音频到云端失败")?;
        let mut status = job;
        let mut polls = 0u32;
        let mut poll_errors = 0u32;
        loop {
            let normalized = status.status.trim().to_ascii_lowercase();
            if is_cloud_done_status(&normalized) {
                break;
            }
            if is_cloud_failed_status(&normalized) {
                let detail = status
                    .error
                    .clone()
                    .filter(|error| !error.trim().is_empty())
                    .unwrap_or_else(|| "服务端人声分离失败".to_string());
                bail!("{detail}");
            }
            let job_id = status.job_id.trim().to_string();
            ensure!(!job_id.is_empty(), "服务端未返回分离任务编号");
            polls += 1;
            ensure!(polls <= CLOUD_POLL_LIMIT, "等待服务端人声分离超时");
            thread::sleep(CLOUD_POLL_DELAY);
            let fraction = 0.22 + normalize_cloud_progress(status.progress) * 0.48;
            on_progress(fraction, "云端 AI 人声分离中…");
            match KaraokeServerClient::poll_job(config, &job_id) {
                Ok(next) => {
                    poll_errors = 0;
                    status = next;
                }
                Err(error) => {
                    poll_errors += 1;
                    if poll_errors >= 3 {
                        return Err(error.context("查询云端分离进度失败"));
                    }
                }
            }
        }
    }
    let downloaded = {
        let mut mapped = |fraction: f32, message: &str| {
            on_progress(0.72 + fraction.clamp(0.0, 1.0) * 0.27, message);
        };
        download_cloud_stems(config, stem_key, cache_dir, &mut mapped)
    };
    let (acc_pcm, voc_pcm, pitch_track) = downloaded.context("云端 AI 伴奏准备失败")?;
    on_progress(1.0, "云端 AI 伴奏就绪");
    Ok(PreparedKaraokeStems {
        stem_key: stem_key.to_string(),
        acc_pcm,
        voc_pcm,
        pitch_track,
        origin: SOURCE_CLOUD_AI.to_string(),
        temp_dir: None,
        lease: None,
        pin: None,
    })
}

fn download_cloud_stems(
    config: &KaraokeServerConfig,
    stem_key: &str,
    cache_dir: &Path,
    on_progress: &mut dyn FnMut(f32, &str),
) -> Result<(PathBuf, PathBuf, PitchTrack)> {
    let acc_pcm = cache_dir.join("acc.pcm");
    let voc_pcm = cache_dir.join("voc.pcm");
    let pitch_json = cache_dir.join("pitch.json");
    let acc_m4a = cache_dir.join("accompaniment.m4a");
    let voc_m4a = cache_dir.join("vocals.m4a");

    let downloaded = (|| -> Result<PitchTrack> {
        on_progress(0.05, "下载伴奏轨…");
        KaraokeServerClient::download_asset(config, stem_key, "accompaniment.m4a", &acc_m4a)?;
        on_progress(0.20, "下载人声轨与音高轨…");
        KaraokeServerClient::download_asset(config, stem_key, "vocals.m4a", &voc_m4a)?;
        KaraokeServerClient::download_asset(config, stem_key, "pitch.json", &pitch_json)?;
        on_progress(0.35, "解码为演唱 PCM…");
        let api = NativeKaraokeApi::global()?;
        api.decode_to_pcm(&acc_m4a, &acc_pcm, SAMPLE_RATE, CHANNELS)?;
        api.decode_to_pcm(&voc_m4a, &voc_pcm, SAMPLE_RATE, CHANNELS)?;
        load_pitch_track(&pitch_json)
    })();
    let _ = fs::remove_file(&acc_m4a);
    let _ = fs::remove_file(&voc_m4a);
    let pitch_track = match downloaded {
        Ok(pitch) => pitch,
        Err(error) => {
            remove_cache_files(&cache_dir, &[&acc_pcm, &voc_pcm, &pitch_json]);
            return Err(error);
        }
    };
    fs::write(cache_dir.join("source.txt"), SOURCE_CLOUD_AI)?;
    touch_cache_dir(&cache_dir);

    on_progress(1.0, "云端 AI 伴奏已就绪");
    Ok((acc_pcm, voc_pcm, pitch_track))
}

// ---------------------------------------------------------------------------
// Serial FIFO background playlist queue
// ---------------------------------------------------------------------------

type AudioResolver = Arc<dyn Fn(&Track) -> Result<PathBuf> + Send + Sync>;

struct QueueTask {
    item: KaraokePlaylistItem,
    resolve_audio: AudioResolver,
}

/// Serial FIFO background worker that prepares karaoke stems for playlist items one by one.
pub struct KaraokeQueueManager {
    store: KaraokeLocalStore,
    daemon: Arc<PymssWarmDaemon>,
    statuses: Arc<Mutex<HashMap<String, KaraokeQueueProgress>>>,
    sender: Mutex<Option<Sender<QueueTask>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    shutting_down: Arc<AtomicBool>,
}

impl Drop for KaraokeQueueManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl KaraokeQueueManager {
    pub fn new(store: KaraokeLocalStore) -> Self {
        let daemon = Arc::new(PymssWarmDaemon::new());
        let statuses = Arc::new(Mutex::new(HashMap::new()));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel::<QueueTask>();
        let worker_store = store.clone();
        let worker_daemon = daemon.clone();
        let worker_statuses = statuses.clone();
        let worker_shutdown = shutting_down.clone();
        let worker = thread::Builder::new()
            .name("karaoke-queue".to_string())
            .spawn(move || {
                for task in receiver {
                    if worker_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    process_queue_task(&worker_store, &worker_daemon, &worker_statuses, task);
                }
            })
            .expect("failed to spawn karaoke queue worker");
        Self {
            store,
            daemon,
            statuses,
            sender: Mutex::new(Some(sender)),
            worker: Mutex::new(Some(worker)),
            shutting_down,
        }
    }

    pub fn daemon(&self) -> Arc<PymssWarmDaemon> {
        self.daemon.clone()
    }

    pub fn statuses_snapshot(&self) -> HashMap<String, KaraokeQueueProgress> {
        self.statuses.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn refresh_statuses(&self, items: &[KaraokePlaylistItem]) {
        let mut statuses = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        for item in items {
            let stem_key = queue_stem_key(item);
            if is_active_status(statuses.get(&stem_key).map(|progress| progress.status)) {
                continue;
            }
            if self.store.is_valid_ai_stem_cache(&stem_key) {
                statuses.insert(
                    stem_key,
                    KaraokeQueueProgress {
                        status: KaraokeQueueItemStatus::ReadyLocal,
                        progress: 1.0,
                        detail: "本机已就绪".to_string(),
                    },
                );
            } else if item.stem_ready && self.store.load_config().cloud_allowed() {
                statuses.insert(
                    stem_key,
                    KaraokeQueueProgress {
                        status: KaraokeQueueItemStatus::ReadyCloud,
                        progress: 1.0,
                        detail: "云端已就绪".to_string(),
                    },
                );
            } else if statuses.get(&stem_key).is_some_and(|s| matches!(s.status, KaraokeQueueItemStatus::ReadyCloud | KaraokeQueueItemStatus::ReadyLocal)) {
                statuses.remove(&stem_key);
            }
        }
    }

    pub fn enqueue_item(
        &self,
        item: KaraokePlaylistItem,
        resolve_audio: Arc<dyn Fn(&Track) -> Result<PathBuf> + Send + Sync>,
    ) {
        let stem_key = queue_stem_key(&item);
        {
            let mut statuses = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
            if is_active_status(statuses.get(&stem_key).map(|progress| progress.status)) {
                return;
            }
            statuses.insert(
                stem_key.clone(),
                KaraokeQueueProgress {
                    status: KaraokeQueueItemStatus::Queued,
                    progress: 0.0,
                    detail: "排队等待解析".to_string(),
                },
            );
        }
        let sent = {
            let sender = self.sender.lock().unwrap_or_else(|e| e.into_inner());
            sender
                .as_ref()
                .is_some_and(|sender| sender.send(QueueTask { item, resolve_audio }).is_ok())
        };
        if !sent {
            let mut statuses = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
            statuses.insert(
                stem_key,
                KaraokeQueueProgress {
                    status: KaraokeQueueItemStatus::Failed,
                    progress: 0.0,
                    detail: "队列已停止".to_string(),
                },
            );
        }
    }

    pub fn remove_item_status(&self, stem_key: &str) {
        self.statuses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(stem_key);
    }

    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let sender = self.sender.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(sender);
        let worker = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = worker {
            let _ = handle.join();
        }
        self.daemon.shutdown();
    }
}

/// Offline integration check, before any UI, network or user store initialization.
pub fn smoke_local_onnx() -> Result<()> {
    let scratch = Scratch(std::env::temp_dir().join(format!("lx-smoke-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&scratch.0)?;
    let store = KaraokeLocalStore::new(&scratch.0);
    store.save_config(&KaraokeServerConfig { use_pymss_gpu: false, ..Default::default() });
    let track = Track { title: "offline test".into(), duration_ms: 2000, ..Default::default() };
    let wav = scratch.0.join("tone.wav");
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(176436u32.to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    for field in [16u32, 65537, 44100, 88200, 1048578] { bytes.extend(field.to_le_bytes()); }
    bytes.extend(b"data");
    bytes.extend(176400u32.to_le_bytes());
    for i in 0..88200 {
        let phase = std::f32::consts::TAU * 220.0 * i as f32 / 44100.0;
        bytes.extend(((phase.sin() * 8000.0) as i16).to_le_bytes());
    }
    fs::write(&wav, bytes)?;
    let daemon = PymssWarmDaemon::new();
    let run = |force, resolver: &dyn Fn(&Track) -> Result<PathBuf>| {
        prepare_ai_stems(&store, &daemon, resolver, &track, force, None, None, None, |_, _| {})
    };
    let first = run(false, &|_| Ok(wav.clone()))?;
    ensure!(first.origin == "cpu_ai" && first.pitch_track.version == 5 && fs::metadata(&first.acc_pcm)?.len() == 88200 * 8, "invalid CPU inference");
    let second = run(true, &|_| Ok(wav.clone()))?;
    ensure!(first.acc_pcm != second.acc_pcm && first.acc_pcm.is_file(), "active generation lost");
    ensure!(run(true, &|_| bail!("fixture error")).is_err(), "forced error expected");
    let hit = run(false, &|_| bail!("cache miss"))?;
    ensure!(hit.acc_pcm == second.acc_pcm && hit.origin == "cache", "cache switch failed");
    Ok(())
}

fn queue_stem_key(item: &KaraokePlaylistItem) -> String {
    karaoke_stem_key(&item.song_key, item.duration_ms)
}

fn is_active_status(status: Option<KaraokeQueueItemStatus>) -> bool {
    matches!(
        status,
        Some(KaraokeQueueItemStatus::Queued | KaraokeQueueItemStatus::Preparing)
    )
}

fn update_status_if_present(
    statuses: &Mutex<HashMap<String, KaraokeQueueProgress>>,
    stem_key: &str,
    status: KaraokeQueueItemStatus,
    progress: f32,
    detail: &str,
) {
    let mut guard = statuses.lock().unwrap_or_else(|e| e.into_inner());
    if guard.contains_key(stem_key) {
        guard.insert(
            stem_key.to_string(),
            KaraokeQueueProgress {
                status,
                progress: progress.clamp(0.0, 1.0),
                detail: detail.to_string(),
            },
        );
    }
}

fn decode_playlist_track(item: &KaraokePlaylistItem) -> Track {
    if let Ok(track) = serde_json::from_str::<Track>(&item.track_json) {
        if !track.title.is_empty() || !track.artist.is_empty() || track.duration_ms > 0 {
            return track;
        }
    }
    Track {
        id: format!("karaoke-{}", item.song_key),
        title: item.title.clone(),
        artist: item.artist.clone(),
        album: item.album.clone(),
        duration_ms: item.duration_ms,
        cover_url: (!item.cover_url.trim().is_empty()).then(|| item.cover_url.clone()),
        ..Track::default()
    }
}

fn mark_item_stem_ready(store: &KaraokeLocalStore, item: &KaraokePlaylistItem) {
    let Some(current) = store
        .list_playlist()
        .into_iter()
        .find(|entry| entry.song_key == item.song_key)
    else {
        return;
    };
    let updated = if current.stem_ready {
        current
    } else {
        let updated = KaraokePlaylistItem {
            stem_ready: true,
            updated_at: now_ms().max(current.updated_at.saturating_add(1)),
            ..current
        };
        store.add_to_playlist(updated.clone());
        updated
    };
    let config = store.load_config();
    if config.cloud_allowed() {
        let _ = KaraokeServerClient::push_playlist_item(&config, &updated);
    }
}

fn process_queue_task(
    store: &KaraokeLocalStore,
    daemon: &PymssWarmDaemon,
    statuses: &Mutex<HashMap<String, KaraokeQueueProgress>>,
    task: QueueTask,
) {
    let QueueTask { item, resolve_audio } = task;
    let stem_key = queue_stem_key(&item);
    {
        let mut guard = statuses.lock().unwrap_or_else(|e| e.into_inner());
        if guard.get(&stem_key).map(|progress| progress.status)
            != Some(KaraokeQueueItemStatus::Queued)
        {
            return;
        }
        guard.insert(
            stem_key.clone(),
            KaraokeQueueProgress {
                status: KaraokeQueueItemStatus::Preparing,
                progress: 0.02,
                detail: "检查本地伴奏缓存…".to_string(),
            },
        );
    }
    let track = decode_playlist_track(&item);
    match run_queue_preparation(store, daemon, statuses, &track, &stem_key, &resolve_audio) {
        Ok((status, detail)) => {
            update_status_if_present(statuses, &stem_key, status, 1.0, &detail);
            mark_item_stem_ready(store, &item);
        }
        Err(error) => {
            let detail = format!("{error:#}");
            let detail = if detail.trim().is_empty() {
                "伴奏解析失败".to_string()
            } else {
                detail
            };
            update_status_if_present(
                statuses,
                &stem_key,
                KaraokeQueueItemStatus::Failed,
                0.0,
                &detail,
            );
        }
    }
}

fn run_queue_preparation(
    store: &KaraokeLocalStore,
    daemon: &PymssWarmDaemon,
    statuses: &Mutex<HashMap<String, KaraokeQueueProgress>>,
    track: &Track,
    stem_key: &str,
    resolve_audio: &AudioResolver,
) -> Result<(KaraokeQueueItemStatus, String)> {
    let mut progress = |fraction: f32, message: &str| {
        let mapped = 0.06 + fraction.clamp(0.0, 1.0) * 0.93;
        update_status_if_present(
            statuses,
            stem_key,
            KaraokeQueueItemStatus::Preparing,
            mapped,
            message,
        );
    };
    let prepared = prepare_ai_stems(
        store,
        daemon,
        resolve_audio.as_ref(),
        track,
        false,
        None,
        None,
        None,
        &mut progress,
    )?;
    if prepared.origin == SOURCE_CLOUD_AI {
        Ok((KaraokeQueueItemStatus::ReadyCloud, "云端伴奏已就绪".to_string()))
    } else {
        Ok((KaraokeQueueItemStatus::ReadyLocal, "本机已就绪".to_string()))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::karaoke_models::PitchBar;
    use std::sync::atomic::AtomicUsize;


    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_karaoke_prep_{label}_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir(&dir).unwrap();
        dir
    }

    fn write_test_wav(path: &Path, sample_rate: u32, channels: u16, frames: usize, sample: i16) {
        let data_bytes = (frames * channels as usize * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
        bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_bytes.to_le_bytes());
        for _ in 0..frames * channels as usize {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        fs::write(path, &bytes).unwrap();
    }

    fn find_python() -> Option<String> {
        for candidate in ["python", "python3"] {
            let mut command = Command::new(candidate);
            command
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if command.status().map(|status| status.success()).unwrap_or(false) {
                return Some(candidate.to_string());
            }
        }
        None
    }

    fn track(title: &str, artist: &str, duration_ms: u64) -> Track {
        Track {
            id: format!("id-{title}"),
            title: title.to_string(),
            artist: artist.to_string(),
            duration_ms,
            ..Track::default()
        }
    }

    fn playlist_item_for(track: &Track) -> KaraokePlaylistItem {
        let song_key = karaoke_song_key(&track.title, &track.artist);
        let stem_key = karaoke_stem_key(&song_key, track.duration_ms);
        KaraokePlaylistItem {
            song_key,
            stem_key,
            title: track.title.clone(),
            artist: track.artist.clone(),
            duration_ms: track.duration_ms,
            track_json: serde_json::to_string(track).unwrap(),
            added_at: 1,
            updated_at: 1,
            ..Default::default()
        }
    }

    #[test]
    fn progress_line_parser_normalizes_percent_and_message() {
        assert_eq!(parse_progress("4 读取音频数据…"), Some((0.04, "读取音频数据…")));
        assert_eq!(parse_progress("100 done"), Some((1.0, "done")));
        assert_eq!(parse_progress("  50   spaced message "), Some((0.5, "spaced message ")));
        assert_eq!(parse_progress("150 too big"), Some((1.0, "too big")));
        assert_eq!(parse_progress("nope"), None);
    }

    #[test]
    fn prepare_local_fast_decodes_wav_and_returns_empty_v2_pitch() {
        let dir = temp_dir("fast");
        let wav = dir.join("tone.wav");
        write_test_wav(&wav, 44_100, 2, 4_410, 8192);

        let mut progress: Vec<(f32, String)> = Vec::new();
        let prepared = prepare_local_fast(&wav, "fast_key", |fraction, message| {
            progress.push((fraction, message.to_string()));
        })
        .expect("prepare_local_fast should succeed");

        assert_eq!(prepared.origin, "local_fast");
        assert_eq!(prepared.stem_key, "fast_key");
        assert_eq!(prepared.pitch_track.version, 2);
        assert!(prepared.pitch_track.bars.is_empty());
        assert_eq!(prepared.pitch_track.sample_rate, 44_100);
        assert_eq!(prepared.pitch_track.hop_ms, 20);

        let temp = prepared.temp_dir.clone().expect("temp dir should be tracked");
        assert_eq!(prepared.acc_pcm, temp.join("acc.pcm"));
        assert_eq!(prepared.voc_pcm, temp.join("voc.pcm"));
        assert!(!temp.join("decoded.pcm").exists(), "decoded.pcm must be removed");
        let acc_len = fs::metadata(&prepared.acc_pcm).unwrap().len();
        let voc_len = fs::metadata(&prepared.voc_pcm).unwrap().len();
        assert!(acc_len > 0, "acc.pcm must not be empty");
        assert_eq!(acc_len, voc_len);
        assert_eq!(acc_len % 8, 0);
        assert_eq!(progress.last().unwrap().0, 1.0);
        assert!(progress.iter().any(|(_, message)| message.contains("解码音频")));

        // Missing input fails cleanly.
        assert!(prepare_local_fast(&dir.join("missing.wav"), "fast_key", |_, _| {}).is_err());

        let _ = fs::remove_dir_all(&temp);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_pymss_status_detects_missing_and_installed_addon() {
        let dir = temp_dir("probe");
        let store = KaraokeLocalStore::new(&dir);
        let missing = probe_pymss_status(&store);
        assert!(!missing.installed);
        assert!(!missing.cuda_ready);
        assert_eq!(missing.addon_dir, store.pymss_addon_dir());
        assert_eq!(missing.disk_bytes, 0);
        assert!(
            missing.python_path.ends_with(Path::new(".venv").join("Scripts").join("python.exe"))
                || missing.python_path.ends_with(Path::new(".venv").join("bin").join("python"))
        );

        // Fake python executable + ready marker: installed, but broken executable cannot report CUDA.
        let python = missing.addon_dir.join(".venv").join("Scripts").join("python.exe");
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::write(&python, b"not a real executable").unwrap();
        fs::write(missing.addon_dir.join("pymss-cu128.ready"), b"ok").unwrap();
        let installed = probe_pymss_status(&store);
        assert!(installed.installed);
        assert!(!installed.cuda_ready);
        assert_eq!(installed.python_path, python);
        assert!(installed.disk_bytes > 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn warm_daemon_protocol_handles_ready_progress_ok_err_idle_and_eof() {
        let Some(python) = find_python() else {
            eprintln!("skipping mock daemon test: python not found in PATH");
            return;
        };
        let dir = temp_dir("daemon_proto");
        let script = dir.join("mock_daemon.py");
        fs::write(
            &script,
            r#"import json, sys
print("READY", flush=True)
for raw in sys.stdin:
    text = raw.strip()
    if not text:
        continue
    req = json.loads(text)
    if req.get("cmd") == "shutdown":
        break
    kind = req.get("kind", "ok")
    if kind == "err":
        print("PROGRESS 40 half", flush=True)
        print("JOB_ERR synthetic failure", flush=True)
        continue
    if kind == "idle":
        print("IDLE_EXIT", flush=True)
        sys.exit(0)
    if kind == "eof":
        sys.exit(0)
    with open(req["acc_pcm"], "wb") as handle:
        handle.write(b"acc")
    with open(req["voc_pcm"], "wb") as handle:
        handle.write(b"voc")
    print("PROGRESS 25 working", flush=True)
    print("PROGRESS 100 done", flush=True)
    print("JOB_OK", flush=True)
"#,
        )
        .unwrap();

        let mut command = hidden_command(Path::new(&python));
        command.arg("-u").arg(&script).env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
        let mut process = DaemonProcess::launch(command).expect("mock daemon should start");

        let acc = dir.join("acc.pcm");
        let voc = dir.join("voc.pcm");
        let ok_request = serde_json::json!({
            "kind": "ok",
            "acc_pcm": acc.to_string_lossy(),
            "voc_pcm": voc.to_string_lossy(),
        })
        .to_string();
        let mut progress = Vec::new();
        let outcome = process.run_job(&ok_request, &mut |fraction, message| {
            progress.push((fraction, message.to_string()));
        });
        assert_eq!(outcome, DaemonJobOutcome::Success);
        assert_eq!(progress, vec![(0.25, "working".to_string()), (1.0, "done".to_string())]);
        assert_eq!(fs::read(&acc).unwrap(), b"acc");
        assert_eq!(fs::read(&voc).unwrap(), b"voc");
        assert!(process.is_alive());

        let mut err_progress = Vec::new();
        let outcome = process.run_job(r#"{"kind":"err"}"#, &mut |fraction, message| {
            err_progress.push((fraction, message.to_string()));
        });
        assert_eq!(outcome, DaemonJobOutcome::JobError("synthetic failure".to_string()));
        assert_eq!(err_progress, vec![(0.4, "half".to_string())]);
        assert!(process.is_alive());

        let outcome = process.run_job(r#"{"kind":"idle"}"#, &mut |_, _| {});
        assert_eq!(
            outcome,
            DaemonJobOutcome::BrokenPipe("pymss 热进程空闲自动退出".to_string())
        );
        process.kill();
        drop(process);

        // A daemon that dies mid-job surfaces EOF as BrokenPipe.
        let mut command = hidden_command(Path::new(&python));
        command.arg("-u").arg(&script);
        let mut process = DaemonProcess::launch(command).unwrap();
        let outcome = process.run_job(r#"{"kind":"eof"}"#, &mut |_, _| {});
        assert!(
            matches!(outcome, DaemonJobOutcome::BrokenPipe(ref detail) if detail.contains("意外退出")),
            "outcome={outcome:?}"
        );
        process.kill();
        drop(process);

        // Graceful shutdown via {"cmd":"shutdown"} reaps the child cleanly.
        let mut command = hidden_command(Path::new(&python));
        command.arg("-u").arg(&script);
        let mut process = DaemonProcess::launch(command).unwrap();
        assert!(process.is_alive());
        process.shutdown();
        assert!(!process.is_alive());
        drop(process);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn warm_daemon_separate_requires_installed_addon() {
        let dir = temp_dir("daemon_missing");
        let store = KaraokeLocalStore::new(&dir);
        let daemon = PymssWarmDaemon::new();
        let orig = dir.join("orig.pcm");
        fs::write(&orig, vec![0u8; 64]).unwrap();
        let error = daemon
            .separate(
                &store,
                &orig,
                &dir.join("acc.pcm"),
                &dir.join("voc.pcm"),
                KaraokePymssModel::BsRoformerHyperAceV2,
                &mut |_, _| {},
            )
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("pymss GPU 选装包未安装"), "message={message}");
        daemon.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_requires_model_and_v5_skips_resolution_and_preserves_old_on_failure() {
        let dir = temp_dir("ai_cache");
        let store = KaraokeLocalStore::new(&dir);
        let daemon = PymssWarmDaemon::new();
        let track = Track {
            title: "晴天".into(),
            artist: "周杰伦".into(),
            duration_ms: 267_000,
            ..Track::default()
        };
        let song_key = karaoke_song_key(&track.title, &track.artist);
        let stem_key = karaoke_stem_key(&song_key, track.duration_ms);
        let cache = store.stem_cache_dir(&stem_key);
        fs::write(cache.join("acc.pcm"), vec![0u8; 16]).unwrap();
        fs::write(cache.join("voc.pcm"), vec![0u8; 16]).unwrap();
        let legacy = PitchTrack {
            version: 1,
            sample_rate: 44_100,
            hop_ms: 20,
            bars: vec![PitchBar { start_ms: 0, end_ms: 300, midi: 60.2 }],
        };
        fs::write(cache.join("pitch.json"), serde_json::to_string(&legacy).unwrap()).unwrap();
        fs::write(cache.join("source.txt"), "local_ai").unwrap();

        fs::write(cache.join("model.txt"), CPU_MODEL).unwrap();
        assert!(!store.is_valid_ai_stem_cache(&stem_key));
        let v5 = PitchTrack { version: 5, ..legacy };
        write_pitch_track(&cache.join("pitch.json"), &v5).unwrap();
        let prepared = prepare_ai_stems(&store, &daemon, &|_| panic!("cache hit resolved audio"), &track, false, None, None, None, |_, _| {}).unwrap();
        assert_eq!(prepared.origin, "cache");
        assert_eq!(prepared.pitch_track, v5);
        let err = prepare_ai_stems(&store, &daemon, &|_| bail!("forced failure"), &track, true, None, None, None, |_, _| {}).unwrap_err();
        assert_eq!(err.to_string(), "forced failure");
        assert!(store.is_valid_ai_stem_cache(&stem_key));
        fs::write(cache.join("model.txt"), "wrong").unwrap();
        assert!(!store.is_valid_ai_stem_cache(&stem_key));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_config_never_authorizes_cloud_and_cloud_requires_consent() {
        let dir = temp_dir("route");
        let store = KaraokeLocalStore::new(&dir);
        let mut cfg = KaraokeServerConfig { server_url: "http://127.0.0.1:1".into(), api_token: "test".into(), ..Default::default() };
        assert!(!cfg.cloud_allowed());
        cfg.use_local_ai_compute = false;
        assert!(!cfg.cloud_allowed());
        store.save_config(&cfg);
        let err = prepare_ai_stems(&store, &PymssWarmDaemon::new(), &|_| panic!("unauthorized"), &Track::default(), false, Some(false), None, None, |_, _| {}).unwrap_err();
        assert!(err.to_string().contains("明确启用"));
        cfg.cloud_ai_explicit = true;
        assert!(cfg.cloud_allowed());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn queue_manager_refresh_statuses_marks_ready_and_keeps_active() {
        let dir = temp_dir("queue_refresh");
        let store = KaraokeLocalStore::new(&dir);
        let item_a = playlist_item_for(&track("本地已好", "歌手A", 267_000));
        let item_b = KaraokePlaylistItem {
            stem_ready: true,
            ..playlist_item_for(&track("云端已好", "歌手B", 200_000))
        };
        let item_c = playlist_item_for(&track("排队中", "歌手C", 180_000));
        let stem_a = karaoke_stem_key(&item_a.song_key, item_a.duration_ms);
        let stem_b = karaoke_stem_key(&item_b.song_key, item_b.duration_ms);
        let stem_c = karaoke_stem_key(&item_c.song_key, item_c.duration_ms);

        let cache = store.stem_cache_dir(&stem_a);
        fs::write(cache.join("model.txt"), CPU_MODEL).unwrap();
        fs::write(cache.join("acc.pcm"), [0; 8]).unwrap();
        fs::write(cache.join("voc.pcm"), [0; 8]).unwrap();
        fs::write(cache.join("pitch.json"), br#"{"version":5,"sample_rate":44100,"hop_ms":20,"bars":[]}"#)
            .unwrap();
        fs::write(cache.join("source.txt"), "local_ai").unwrap();
        for item in [&item_a, &item_b, &item_c] {
            store.add_to_playlist(item.clone());
        }

        let manager = KaraokeQueueManager::new(store.clone());
        manager.statuses.lock().unwrap().insert(
            stem_c.clone(),
            KaraokeQueueProgress {
                status: KaraokeQueueItemStatus::Queued,
                progress: 0.0,
                detail: "排队等待解析".into(),
            },
        );
        manager.refresh_statuses(&[item_a.clone(), item_b.clone(), item_c.clone()]);
        let snapshot = manager.statuses_snapshot();
        assert_eq!(snapshot[&stem_a].status, KaraokeQueueItemStatus::ReadyLocal);
        assert_eq!(snapshot[&stem_a].progress, 1.0);
        assert!(!snapshot.contains_key(&stem_b), "local mode must not assume cloud readiness");
        store.save_config(&KaraokeServerConfig { server_url: "http://127.0.0.1:1".into(), api_token: "test".into(), cloud_ai_explicit: true, use_local_ai_compute: false, ..Default::default() });
        manager.refresh_statuses(&[item_b.clone()]);
        assert_eq!(manager.statuses_snapshot()[&stem_b].status, KaraokeQueueItemStatus::ReadyCloud);
        assert_eq!(manager.statuses_snapshot()[&stem_b].progress, 1.0);
        assert_eq!(snapshot[&stem_c].status, KaraokeQueueItemStatus::Queued);
        assert_eq!(snapshot[&stem_c].detail, "排队等待解析");

        // Active Preparing entries are preserved as well.
        manager.statuses.lock().unwrap().insert(
            stem_a.clone(),
            KaraokeQueueProgress {
                status: KaraokeQueueItemStatus::Preparing,
                progress: 0.5,
                detail: "准备中".into(),
            },
        );
        manager.refresh_statuses(&[item_a.clone()]);
        assert_eq!(manager.statuses_snapshot()[&stem_a].status, KaraokeQueueItemStatus::Preparing);

        manager.remove_item_status(&stem_b);
        assert!(!manager.statuses_snapshot().contains_key(&stem_b));
        manager.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn queue_manager_processes_items_fifo_and_dedupes_active_keys() {
        let dir = temp_dir("queue_fifo");
        let store = KaraokeLocalStore::new(&dir);
        let items: Vec<KaraokePlaylistItem> = [
            track("第一首", "歌手", 100_000),
            track("第二首", "歌手", 110_000),
            track("第三首", "歌手", 120_000),
        ]
        .iter()
        .map(playlist_item_for)
        .collect();
        for item in &items {
            store.add_to_playlist(item.clone());
        }

        let manager = KaraokeQueueManager::new(store.clone());
        let resolved = Arc::new(Mutex::new(Vec::<String>::new()));
        let resolved_thread = resolved.clone();
        let resolver: AudioResolver = Arc::new(move |track: &Track| {
            resolved_thread.lock().unwrap().push(track.title.clone());
            Ok(PathBuf::from("unused.wav"))
        });
        for item in &items {
            manager.enqueue_item(item.clone(), resolver.clone());
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = manager.statuses_snapshot();
            let all_failed = items.iter().all(|item| {
                let key = karaoke_stem_key(&item.song_key, item.duration_ms);
                snapshot
                    .get(&key)
                    .map(|progress| progress.status == KaraokeQueueItemStatus::Failed)
                    .unwrap_or(false)
            });
            if all_failed {
                break;
            }
            assert!(Instant::now() < deadline, "queue items did not finish: {snapshot:?}");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*resolved.lock().unwrap(), vec!["第一首", "第二首", "第三首"]);
        let snapshot = manager.statuses_snapshot();
        let first_key = karaoke_stem_key(&items[0].song_key, items[0].duration_ms);
        assert!(
            snapshot[&first_key].detail.contains("输入音频不存在"),
            "detail={}",
            snapshot[&first_key].detail
        );

        // Duplicate enqueue while active is ignored; re-enqueue after failure is allowed.
        let item_d = playlist_item_for(&track("去重", "歌手", 130_000));
        store.add_to_playlist(item_d.clone());
        let key_d = karaoke_stem_key(&item_d.song_key, item_d.duration_ms);
        let call_count = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let call_count_thread = call_count.clone();
        let blocking_resolver: AudioResolver = Arc::new(move |_: &Track| {
            call_count_thread.fetch_add(1, Ordering::SeqCst);
            let _ = started_tx.send(());
            let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
            Ok(PathBuf::from("unused.wav"))
        });
        manager.enqueue_item(item_d.clone(), blocking_resolver.clone());
        started_rx.recv_timeout(Duration::from_secs(5)).expect("resolver should be called");
        assert_eq!(manager.statuses_snapshot()[&key_d].status, KaraokeQueueItemStatus::Preparing);
        manager.enqueue_item(item_d.clone(), blocking_resolver);
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = manager.statuses_snapshot().get(&key_d).map(|progress| progress.status);
            if status == Some(KaraokeQueueItemStatus::Failed) {
                break;
            }
            assert!(Instant::now() < deadline, "deduped item did not finish");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(call_count.load(Ordering::SeqCst), 1, "active key must be deduped");

        let second_count = Arc::new(AtomicUsize::new(0));
        let second_count_thread = second_count.clone();
        let simple_resolver: AudioResolver = Arc::new(move |_: &Track| {
            second_count_thread.fetch_add(1, Ordering::SeqCst);
            Ok(PathBuf::from("unused.wav"))
        });
        manager.enqueue_item(item_d, simple_resolver);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let finished = manager
                .statuses_snapshot()
                .get(&key_d)
                .map(|progress| progress.status == KaraokeQueueItemStatus::Failed)
                .unwrap_or(false);
            if finished && second_count.load(Ordering::SeqCst) == 1 {
                break;
            }
            assert!(Instant::now() < deadline, "re-enqueue after failure did not run");
            thread::sleep(Duration::from_millis(10));
        }
        manager.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
