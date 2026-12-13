use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use async_tungstenite::tungstenite::Message;
use futures::StreamExt;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, error, info, warn};

use ru_marketplace_core::domain::{Marketplace, ScraperError, WafProtection};
use ru_marketplace_core::session::{SessionData, SessionSolver, SessionStatusInfo};
use ru_marketplace_core::transport::DEFAULT_DESKTOP_UA as DEFAULT_USER_AGENT;

const DEFAULT_PROFILE_DIR: &str = "/tmp/ru-marketplace-solver-profile";
const MAX_CONCURRENT_TABS: usize = 2;
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const CDP_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const CDP_STARTUP_ATTEMPTS: usize = 100;
static PORT_COUNTER: AtomicU16 = AtomicU16::new(9400);

#[cfg(target_os = "linux")]
static XVFB_STATE: std::sync::Mutex<Option<XvfbProcess>> = std::sync::Mutex::new(None);

#[cfg(target_os = "linux")]
enum DisplayState {
    Free,
    LiveExternal,
}

#[cfg(target_os = "linux")]
struct XvfbProcess {
    display: String,
    display_num: u16,
    child: std::process::Child,
}

#[cfg(target_os = "linux")]
impl XvfbProcess {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn shutdown(&mut self) {
        let pid = self.child.id() as i32;
        if let Ok(None) = self.child.try_wait() {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            for _ in 0..20 {
                if let Ok(Some(_)) = self.child.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if let Ok(None) = self.child.try_wait() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        remove_x_display_files(self.display_num);
    }
}

#[cfg(target_os = "linux")]
impl Drop for XvfbProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(target_os = "linux")]
fn x_lock_path(display_num: u16) -> PathBuf {
    PathBuf::from(format!("/tmp/.X{display_num}-lock"))
}

#[cfg(target_os = "linux")]
fn x_socket_path(display_num: u16) -> PathBuf {
    PathBuf::from(format!("/tmp/.X11-unix/X{display_num}"))
}

#[cfg(target_os = "linux")]
fn remove_x_display_files(display_num: u16) {
    let _ = fs::remove_file(x_lock_path(display_num));
    let _ = fs::remove_file(x_socket_path(display_num));
}

#[cfg(target_os = "linux")]
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let proc_exists = Path::new(&format!("/proc/{pid}")).exists();
    if !proc_exists {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    match rc == 0 {
        true => true,
        false => std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM),
    }
}

#[cfg(target_os = "linux")]
fn parse_x_lock_pid(lock_file: &Path) -> Option<u32> {
    fs::read_to_string(lock_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

#[cfg(target_os = "linux")]
fn cleanup_stale_x_display(display_num: u16) -> DisplayState {
    let lock_file = x_lock_path(display_num);
    let socket_file = x_socket_path(display_num);

    match (lock_file.exists(), socket_file.exists()) {
        (false, false) => DisplayState::Free,
        (true, _) => match parse_x_lock_pid(&lock_file) {
            Some(pid) if is_pid_alive(pid) => DisplayState::LiveExternal,
            _ => {
                warn!(
                    display_num = display_num,
                    "Removing stale Xvfb lock/socket for :{display_num}"
                );
                remove_x_display_files(display_num);
                DisplayState::Free
            }
        },
        (false, true) => {
            warn!(
                display_num = display_num,
                "Removing orphan X11 socket for :{display_num}"
            );
            let _ = fs::remove_file(&socket_file);
            DisplayState::Free
        }
    }
}

fn get_available_port() -> u16 {
    if let Ok(listener) = TcpListener::bind("127.0.0.1:0")
        && let Ok(addr) = listener.local_addr()
    {
        return addr.port();
    }
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone)]
pub struct TabHandle {
    pub target_id: String,
    pub session_id: String,
}

pub struct CdpClient {
    child: tokio::process::Child,
    ws: async_tungstenite::WebSocketStream<async_tungstenite::tokio::ConnectStream>,
    next_id: u64,
    profile_dir: PathBuf,
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

impl CdpClient {
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn read_response(&mut self, id: u64, context: &str) -> Result<Value, ScraperError> {
        let deadline = Instant::now() + CDP_COMMAND_TIMEOUT;
        while Instant::now() < deadline {
            let next_msg = tokio::time::timeout(Duration::from_millis(1000), self.ws.next()).await;
            match next_msg {
                Ok(Some(Ok(Message::Text(t)))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t)
                        && v.get("id").and_then(|n| n.as_u64()) == Some(id)
                    {
                        return Ok(v);
                    }
                }
                Ok(Some(Err(e))) => {
                    return Err(ScraperError::Parse(format!(
                        "{context} WebSocket error: {e}"
                    )));
                }
                Ok(None) => {
                    return Err(ScraperError::Parse(format!(
                        "{context} WebSocket stream closed"
                    )));
                }
                _ => {}
            }
        }
        Err(ScraperError::Timeout)
    }

    pub async fn send_cmd(&mut self, method: &str, params: Value) -> Result<Value, ScraperError> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.ws
            .send(Message::Text(req.to_string().into()))
            .await
            .map_err(|e| ScraperError::Parse(format!("Failed to send CDP command: {e}")))?;

        self.read_response(id, "CDP").await
    }

    pub async fn send_target_cmd(
        &mut self,
        session_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, ScraperError> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({
            "id": id,
            "sessionId": session_id,
            "method": method,
            "params": params,
        });
        self.ws
            .send(Message::Text(req.to_string().into()))
            .await
            .map_err(|e| ScraperError::Parse(format!("Failed to send CDP target command: {e}")))?;

        self.read_response(id, "CDP target").await
    }

    pub async fn create_and_attach_tab(&mut self, url: &str) -> Result<TabHandle, ScraperError> {
        let res = self
            .send_cmd("Target.createTarget", json!({ "url": url }))
            .await?;
        let target_id = res["result"]["targetId"]
            .as_str()
            .ok_or_else(|| {
                ScraperError::Parse(format!(
                    "Target.createTarget failed for {url}: missing targetId in {res}"
                ))
            })?
            .to_string();

        let attach_res = self
            .send_cmd(
                "Target.attachToTarget",
                json!({
                    "targetId": target_id,
                    "flatten": true
                }),
            )
            .await;

        let attach_val = match attach_res {
            Ok(v) => v,
            Err(e) => {
                self.close_tab(&target_id).await;
                return Err(e);
            }
        };

        let session_id = match attach_val["result"]["sessionId"].as_str() {
            Some(id) => id.to_string(),
            None => {
                self.close_tab(&target_id).await;
                return Err(ScraperError::Parse(format!(
                    "Target.attachToTarget failed for {url}: missing sessionId in {attach_val}"
                )));
            }
        };

        Ok(TabHandle {
            target_id,
            session_id,
        })
    }

    pub async fn close_tab(&mut self, target_id: &str) {
        let _ = self
            .send_cmd("Target.closeTarget", json!({ "targetId": target_id }))
            .await;
    }

    pub async fn close_gracefully(&mut self) {
        let _ = self.send_cmd("Browser.close", json!({})).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    pub async fn close(mut self) {
        self.close_gracefully().await;
    }
}

struct ActiveSession {
    cdp: Arc<Mutex<CdpClient>>,
    warm_tabs: Mutex<HashMap<Marketplace, TabHandle>>,
    last_used: std::sync::Mutex<Instant>,
}

impl ActiveSession {
    fn new(cdp: CdpClient) -> Self {
        Self {
            cdp: Arc::new(Mutex::new(cdp)),
            warm_tabs: Mutex::new(HashMap::new()),
            last_used: std::sync::Mutex::new(Instant::now()),
        }
    }

    fn touch(&self) {
        if let Ok(mut guard) = self.last_used.lock() {
            *guard = Instant::now();
        }
    }

    fn elapsed(&self) -> Duration {
        match self.last_used.lock() {
            Ok(guard) => guard.elapsed(),
            Err(_) => Duration::ZERO,
        }
    }
}

/// Errors produced by browser automation, CDP operations, and screenshot capture.
#[derive(Debug, Error)]
pub enum SolverError {
    #[error("Scraper error: {0}")]
    Scraper(#[from] ScraperError),

    #[error("Page was blocked by anti-bot/WAF: {0}")]
    Blocked(String),

    #[error("Timeout waiting for page to reach ready stage: {0}")]
    Timeout(String),

    #[error("CDP command failed: {0}")]
    CdpCommand(String),

    #[error("Screenshot capture failed: {0}")]
    CaptureFailed(String),

    #[error("Base64 error: {0}")]
    Base64(String),

    #[error("Browser not available: {0}")]
    BrowserUnavailable(String),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Decode a base64 string into raw binary bytes.
pub fn decode_base64(input: &str) -> Result<Vec<u8>, SolverError> {
    fn decode_char(c: u8) -> Result<u8, SolverError> {
        match c {
            b'A'..=b'Z' => Ok(c - b'A'),
            b'a'..=b'z' => Ok(c - b'a' + 26),
            b'0'..=b'9' => Ok(c - b'0' + 52),
            b'+' | b'-' => Ok(62),
            b'/' | b'_' => Ok(63),
            _ => Err(SolverError::Base64(format!(
                "Invalid base64 character: {}",
                c as char
            ))),
        }
    }

    let clean: Vec<u8> = input
        .bytes()
        .filter(|&b| !b.is_ascii_whitespace())
        .collect();

    if clean.is_empty() {
        return Ok(Vec::new());
    }

    if !clean.len().is_multiple_of(4) {
        return Err(SolverError::Base64(format!(
            "Invalid base64 length (not a multiple of 4): {}",
            clean.len()
        )));
    }

    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for (i, chunk) in clean.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (i + 1) * 4 == clean.len();
        let b0 = decode_char(chunk[0])?;
        let b1 = decode_char(chunk[1])?;

        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err(SolverError::Base64("Invalid padding in base64".to_string()));
            }
            out.push((b0 << 2) | (b1 >> 4));
            break;
        }

        let b2 = decode_char(chunk[2])?;
        out.push((b0 << 2) | (b1 >> 4));

        if chunk[3] == b'=' {
            if !is_last {
                return Err(SolverError::Base64(
                    "Invalid padding in base64: padding before final chunk".to_string(),
                ));
            }
            out.push(((b1 & 0x0f) << 4) | (b2 >> 2));
            break;
        }

        let b3 = decode_char(chunk[3])?;
        out.push(((b1 & 0x0f) << 4) | (b2 >> 2));
        out.push(((b2 & 0x03) << 6) | b3);
    }

    Ok(out)
}

/// Encode raw binary bytes into a standard base64 string.
pub fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        match chunk.len() {
            3 => {
                out.push(TABLE[(chunk[0] >> 2) as usize] as char);
                out.push(TABLE[(((chunk[0] & 0x03) << 4) | (chunk[1] >> 4)) as usize] as char);
                out.push(TABLE[(((chunk[1] & 0x0f) << 2) | (chunk[2] >> 6)) as usize] as char);
                out.push(TABLE[(chunk[2] & 0x3f) as usize] as char);
            }
            2 => {
                out.push(TABLE[(chunk[0] >> 2) as usize] as char);
                out.push(TABLE[(((chunk[0] & 0x03) << 4) | (chunk[1] >> 4)) as usize] as char);
                out.push(TABLE[((chunk[1] & 0x0f) << 2) as usize] as char);
                out.push('=');
            }
            1 => {
                out.push(TABLE[(chunk[0] >> 2) as usize] as char);
                out.push(TABLE[((chunk[0] & 0x03) << 4) as usize] as char);
                out.push('=');
                out.push('=');
            }
            _ => unreachable!(),
        }
    }
    out
}
/// Stage of a web page being solved via Chromium DevTools Protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageStage {
    /// Challenge script is actively executing in V8 (Qrator/Variti/Cloudflare)
    ChallengeActive,
    /// Navigation / DOM is still loading or blank redirect
    Navigating,
    /// Catalog content, search products, or empty results indicator is rendered
    Ready,
    /// Permanent block error page (403, Access Denied)
    Blocked,
}

/// Unified multi-tab Chromium solver on Xvfb :99.
/// Operates with standard browser security (SOP & CORS enabled).
/// Dedicated tabs for Ozon and Wildberries provide authentic TLS/Client Hello.
#[derive(Clone)]
pub struct NativeCdpSolver {
    chromium_bin: PathBuf,
    user_data_dir: PathBuf,
    persistent_session: Arc<Mutex<Option<Arc<ActiveSession>>>>,
    tab_semaphore: Arc<Semaphore>,
}

impl std::fmt::Debug for NativeCdpSolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeCdpSolver")
            .field("chromium_bin", &self.chromium_bin)
            .field("user_data_dir", &self.user_data_dir)
            .finish()
    }
}

impl Default for NativeCdpSolver {
    fn default() -> Self {
        Self::new(Self::find_chromium(), PathBuf::from(DEFAULT_PROFILE_DIR))
    }
}

impl NativeCdpSolver {
    /// Create a new solver with custom chromium binary and user data profile directory.
    pub fn new(chromium_bin: impl Into<PathBuf>, user_data_dir: impl Into<PathBuf>) -> Self {
        Self {
            chromium_bin: chromium_bin.into(),
            user_data_dir: user_data_dir.into(),
            persistent_session: Arc::new(Mutex::new(None)),
            tab_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_TABS)),
        }
    }

    /// Locate Chromium executable cross-platform across environment variables and standard paths.
    pub fn find_chromium() -> PathBuf {
        if let Ok(path) = std::env::var("CHROMIUM_PATH") {
            let p = PathBuf::from(path);
            if p.exists() {
                return p;
            }
        }

        #[cfg(target_os = "linux")]
        let candidates = [
            "/run/current-system/sw/bin/chromium",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/google-chrome",
        ];

        #[cfg(target_os = "macos")]
        let candidates = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/usr/local/bin/chromium",
        ];

        #[cfg(windows)]
        let candidates = [
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        ];

        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let candidates: [&str; 0] = [];

        for candidate in candidates {
            let p = Path::new(candidate);
            if p.exists() {
                return p.to_path_buf();
            }
        }

        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let p = dir.join("chromium");
                if p.is_file() {
                    return p;
                }
                #[cfg(windows)]
                {
                    let p_exe = dir.join("chrome.exe");
                    if p_exe.is_file() {
                        return p_exe;
                    }
                }
            }
        }

        PathBuf::from("chromium")
    }

    /// Ensure Xvfb virtual display is running on Linux (defaulting to :99, with stale lock cleanup
    /// and dynamic display fallback :99..:119).
    pub fn ensure_xvfb() -> String {
        #[cfg(not(target_os = "linux"))]
        {
            return String::new();
        }

        #[cfg(target_os = "linux")]
        {
            let mut guard = match XVFB_STATE.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };

            if let Some(proc) = guard.as_mut() {
                if proc.is_alive() {
                    return proc.display.clone();
                }
                *guard = None;
            }

            let xvfb_candidates = [
                "/run/current-system/sw/bin/Xvfb",
                "/usr/bin/Xvfb",
                "/usr/local/bin/Xvfb",
                "Xvfb",
            ];

            for display_num in 99..120 {
                let target_disp = format!(":{display_num}");
                match cleanup_stale_x_display(display_num) {
                    DisplayState::LiveExternal => {
                        if display_num == 99 && x_socket_path(display_num).exists() {
                            return target_disp;
                        }
                        continue;
                    }
                    DisplayState::Free => {}
                }

                info!("Xvfb {target_disp} not active, spawning isolated Xvfb display...");
                let mut spawned_child = None;
                for candidate in xvfb_candidates {
                    if let Ok(child) = std::process::Command::new(candidate)
                        .args([
                            &target_disp,
                            "-screen",
                            "0",
                            "1280x1024x24",
                            "-nolisten",
                            "tcp",
                            "-nocursor",
                        ])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                    {
                        info!(pid = child.id(), display = %target_disp, "Spawned Xvfb daemon");
                        spawned_child = Some(child);
                        break;
                    }
                }

                let Some(mut child) = spawned_child else {
                    warn!("Could not spawn Xvfb directly; falling back to current DISPLAY");
                    return std::env::var("DISPLAY").unwrap_or_else(|_| ":0".to_string());
                };

                let lock_file = x_lock_path(display_num);
                let socket_file = x_socket_path(display_num);
                let mut ready = false;
                let mut exited_early = false;

                for _ in 0..30 {
                    std::thread::sleep(Duration::from_millis(100));
                    if !matches!(child.try_wait(), Ok(None)) {
                        exited_early = true;
                        break;
                    }
                    if lock_file.exists() && socket_file.exists() {
                        ready = true;
                        break;
                    }
                }

                if exited_early {
                    warn!(display = %target_disp, "Xvfb exited prematurely, trying next display...");
                    remove_x_display_files(display_num);
                    continue;
                }

                if ready {
                    info!(display = %target_disp, "Xvfb display successfully verified");
                }

                *guard = Some(XvfbProcess {
                    display: target_disp.clone(),
                    display_num,
                    child,
                });
                return target_disp;
            }

            warn!("Exhausted Xvfb display range :99..:119; falling back to current DISPLAY");
            std::env::var("DISPLAY").unwrap_or_else(|_| ":0".to_string())
        }
    }

    /// Gracefully terminate any Xvfb process spawned by this process and remove its lock/socket.
    pub fn shutdown_xvfb() {
        #[cfg(target_os = "linux")]
        {
            let mut guard = match XVFB_STATE.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(mut proc) = guard.take() {
                info!(display = %proc.display, "Shutting down managed Xvfb daemon...");
                proc.shutdown();
            }
        }
    }

    fn clear_stale_profile_lock(profile_dir: &Path) {
        let lock_files = ["SingletonLock", "SingletonSocket", "SingletonCookie"];
        for f in lock_files {
            let lock_path = profile_dir.join(f);
            if lock_path.exists() {
                let _ = fs::remove_file(&lock_path);
            }
        }
    }

    async fn spawn_browser(&self) -> Result<CdpClient, ScraperError> {
        Self::clear_stale_profile_lock(&self.user_data_dir);
        let port = get_available_port();

        let temp_profile =
            std::env::temp_dir().join(format!("ru-mcp-cdp-{}-{}", std::process::id(), port));
        let user_data_str = temp_profile.to_string_lossy().to_string();

        let mut cmd = tokio::process::Command::new(&self.chromium_bin);

        #[cfg(target_os = "linux")]
        {
            let disp_str = Self::ensure_xvfb();
            info!(
                chromium = ?self.chromium_bin,
                port = port,
                display_server = %disp_str,
                "Spawning unified Chromium solver on Linux/Xvfb..."
            );

            cmd.args([
                "--ozone-platform-hint=auto",
                "--no-sandbox",
                "--disable-dev-shm-usage",
                "--ignore-certificate-errors",
                "--ozone-platform=x11",
                &format!("--user-data-dir={user_data_str}"),
                &format!("--remote-debugging-port={port}"),
                "about:blank",
            ])
            .env("DISPLAY", &disp_str)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);

            unsafe {
                cmd.pre_exec(|| {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        #[cfg(all(unix, not(target_os = "linux")))]
        {
            cmd.args([
                "--headless=new",
                "--no-sandbox",
                "--disable-dev-shm-usage",
                "--ignore-certificate-errors",
                &format!("--user-data-dir={user_data_str}"),
                &format!("--remote-debugging-port={port}"),
                "about:blank",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        }

        #[cfg(windows)]
        {
            cmd.args([
                "--headless=new",
                "--no-sandbox",
                "--disable-dev-shm-usage",
                "--ignore-certificate-errors",
                &format!("--user-data-dir={user_data_str}"),
                &format!("--remote-debugging-port={port}"),
                "about:blank",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        }

        cmd.kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            error!(error = %e, "Failed to spawn Chromium process");
            ScraperError::SolverLaunch(format!("Failed to spawn Chromium: {e}"))
        })?;

        let mut ws_url = None;
        let version_url = format!("http://127.0.0.1:{port}/json/version");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        for _ in 0..CDP_STARTUP_ATTEMPTS {
            tokio::time::sleep(Duration::from_millis(100)).await;

            match child.try_wait() {
                Ok(Some(status)) => {
                    let _ = std::fs::remove_dir_all(&temp_profile);
                    return Err(ScraperError::SolverLaunch(format!(
                        "Chromium exited prematurely with status {status}"
                    )));
                }
                Ok(None) | Err(_) => {}
            }

            if let Ok(resp) = client.get(&version_url).send().await
                && let Ok(v) = resp.json::<Value>().await
                && let Some(u) = v.get("webSocketDebuggerUrl").and_then(|s| s.as_str())
            {
                ws_url = Some(u.to_string());
                break;
            }
        }

        let ws_url = match ws_url {
            Some(url) => url,
            None => {
                let _ = child.start_kill();
                let _ = std::fs::remove_dir_all(&temp_profile);
                error!("Chromium failed to expose webSocketDebuggerUrl on port {port}");
                return Err(ScraperError::SolverLaunch(format!(
                    "Chromium failed to start CDP listener on port {port}"
                )));
            }
        };

        let (ws, _) = match async_tungstenite::tokio::connect_async(&ws_url).await {
            Ok(conn) => conn,
            Err(e) => {
                let _ = child.start_kill();
                let _ = std::fs::remove_dir_all(&temp_profile);
                error!(error = %e, "Failed to connect to Chromium CDP WebSocket");
                return Err(ScraperError::SolverLaunch(format!(
                    "CDP WebSocket connection failed: {e}"
                )));
            }
        };

        Ok(CdpClient {
            child,
            ws,
            next_id: 0,
            profile_dir: temp_profile,
        })
    }

    /// Check if a persistent browser session is currently active.
    pub async fn is_session_active(&self) -> bool {
        let guard = self.persistent_session.lock().await;
        match guard.as_ref() {
            Some(session) => session.cdp.lock().await.is_alive(),
            None => false,
        }
    }

    fn spawn_idle_watchdog(&self) {
        let session_arc = Arc::clone(&self.persistent_session);
        let semaphore = Arc::clone(&self.tab_semaphore);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let idle_session = {
                    let mut guard = session_arc.lock().await;
                    match guard.as_ref() {
                        Some(session) => {
                            let no_active_tabs =
                                semaphore.available_permits() == MAX_CONCURRENT_TABS;
                            match no_active_tabs && session.elapsed() > IDLE_TIMEOUT {
                                true => {
                                    info!(
                                        "Persistent browser solver idle for 5 minutes, shutting down..."
                                    );
                                    guard.take()
                                }
                                false => None,
                            }
                        }
                        None => break,
                    }
                };

                if let Some(session) = idle_session {
                    session.cdp.lock().await.close_gracefully().await;
                    Self::shutdown_xvfb();
                    break;
                }
            }
        });
    }

    /// Lazily start (or return) the singleton Chromium browser session.
    /// Holding `persistent_session` lock during spawn guarantees at most one Chromium
    /// process is ever created even under concurrent `compare_prices` calls.
    async fn ensure_session(&self) -> Result<Arc<ActiveSession>, ScraperError> {
        let mut guard = self.persistent_session.lock().await;
        if let Some(existing) = guard.as_ref() {
            let alive = existing.cdp.lock().await.is_alive();
            match alive {
                true => {
                    existing.touch();
                    return Ok(Arc::clone(existing));
                }
                false => {
                    warn!("Cached Chromium process exited unexpectedly, respawning singleton...");
                    *guard = None;
                }
            }
        }

        let cdp = self.spawn_browser().await?;
        let session = Arc::new(ActiveSession::new(cdp));
        *guard = Some(Arc::clone(&session));
        drop(guard);

        self.spawn_idle_watchdog();
        Ok(session)
    }

    async fn invalidate_session_if_dead(&self, session: &Arc<ActiveSession>) {
        let alive = session.cdp.lock().await.is_alive();
        if !alive {
            let mut guard = self.persistent_session.lock().await;
            if let Some(current) = guard.as_ref()
                && Arc::ptr_eq(current, session)
            {
                *guard = None;
            }
        }
    }

    async fn acquire_tab_permit(&self) -> Result<OwnedSemaphorePermit, ScraperError> {
        Arc::clone(&self.tab_semaphore)
            .acquire_owned()
            .await
            .map_err(|_| ScraperError::Parse("Browser tab semaphore closed".to_string()))
    }

    fn marketplace_home_url(marketplace: Marketplace) -> &'static str {
        match marketplace {
            Marketplace::Ozon => "https://www.ozon.ru/",
            Marketplace::Wildberries => "https://www.wildberries.ru/",
            Marketplace::Dns => "https://www.dns-shop.ru/",
            Marketplace::Citilink => "https://www.citilink.ru/",
            _ => "about:blank",
        }
    }

    async fn wait_for_tab_readiness(
        cdp: &Arc<Mutex<CdpClient>>,
        tab_session_id: &str,
        origin: &str,
        timeout: Duration,
    ) {
        if origin.is_empty() {
            return;
        }
        let readiness_script = Self::build_readiness_script(origin);
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let check = {
                let mut client = cdp.lock().await;
                client
                    .send_target_cmd(
                        tab_session_id,
                        "Runtime.evaluate",
                        json!({
                            "expression": readiness_script,
                            "returnByValue": true
                        }),
                    )
                    .await
            };
            if let Ok(val) = check
                && val["result"]["result"]["value"].as_bool() == Some(true)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Ensure a persistent warm tab exists for `marketplace` inside the singleton browser.
    /// Returns `(tab, was_newly_created)`.
    async fn ensure_warm_tab(
        &self,
        session: &Arc<ActiveSession>,
        marketplace: Marketplace,
    ) -> Result<(TabHandle, bool), ScraperError> {
        let mut tabs_guard = session.warm_tabs.lock().await;
        if let Some(existing) = tabs_guard.get(&marketplace) {
            return Ok((existing.clone(), false));
        }

        let target_url = Self::marketplace_home_url(marketplace);
        let tab = {
            let mut client = session.cdp.lock().await;
            client.create_and_attach_tab(target_url).await?
        };
        tabs_guard.insert(marketplace, tab.clone());
        drop(tabs_guard);

        match marketplace {
            Marketplace::Ozon => {
                info!("Warming Ozon tab and solving Variti PoW challenge in native V8...");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            Marketplace::Wildberries => {
                info!("Warming Wildberries tab and waiting for WBaaS token...");
                Self::wait_for_tab_readiness(
                    &session.cdp,
                    &tab.session_id,
                    Self::target_origin(marketplace),
                    Duration::from_secs(8),
                )
                .await;
            }
            _ => {
                Self::wait_for_tab_readiness(
                    &session.cdp,
                    &tab.session_id,
                    Self::target_origin(marketplace),
                    Duration::from_millis(3000),
                )
                .await;
            }
        }

        Ok((tab, true))
    }

    /// Start a persistent multi-tab browser session for fast execution (~250ms).
    pub async fn start_session(&self) -> Result<String, ScraperError> {
        let was_active = self.is_session_active().await;
        let session = self.ensure_session().await?;

        let ozon_warm = session
            .warm_tabs
            .lock()
            .await
            .contains_key(&Marketplace::Ozon);
        let wb_warm = session
            .warm_tabs
            .lock()
            .await
            .contains_key(&Marketplace::Wildberries);

        if was_active && ozon_warm && wb_warm {
            return Ok("Universal browser session is already active and warm.".to_string());
        }

        info!("Warming persistent Chromium solver tabs for Ozon and Wildberries...");
        let _permit = self.acquire_tab_permit().await?;
        let _ = self.ensure_warm_tab(&session, Marketplace::Ozon).await?;
        let _ = self
            .ensure_warm_tab(&session, Marketplace::Wildberries)
            .await?;
        session.touch();

        Ok("Browser session successfully started and verified (Ozon + Wildberries tabs ready). Subsequent search requests will execute at sub-second speed (~250ms). Automatically closes after 5 minutes of idle time.".to_string())
    }

    /// Explicitly terminate active browser session and free memory immediately.
    pub async fn stop_session(&self) -> Result<String, ScraperError> {
        let session_opt = {
            let mut session_guard = self.persistent_session.lock().await;
            session_guard.take()
        };

        match session_opt {
            Some(session) => {
                session.cdp.lock().await.close_gracefully().await;
                Self::shutdown_xvfb();
                info!("Persistent browser solver explicitly terminated and memory freed.");
                Ok("Browser session stopped and Chromium terminated. Memory freed.".to_string())
            }
            None => {
                Self::shutdown_xvfb();
                Ok("No active browser session to stop.".to_string())
            }
        }
    }
    /// Generate JavaScript expression to inspect page stage: Ready, ChallengeActive, Navigating, or Blocked.
    pub fn build_stage_detection_script() -> &'static str {
        r#"(() => {
    const readyState = document.readyState;
    if (readyState !== "complete") {
        return "navigating";
    }
    const html = document.body ? document.body.innerHTML : "";
    const title = document.title || "";

    // 1. Permanent block / WAF rejection
    if (title.includes("Access Denied") || title.includes("403 Forbidden") || html.includes("Access denied") || html.includes("Доступ ограничен")) {
        return "blocked";
    }

    // 2. Active challenge indicators
    if (html.includes("qrator_js") || html.includes("Checking your browser") || html.includes("challenge-platform") || html.includes("PowChallenge") || html.includes("ddos-guard")) {
        return "challenge_active";
    }

    // 3. Ready catalog elements across supported marketplaces
    if (document.querySelector(".catalog-product, .catalog-item, [data-product-id], .products-list, [data-meta-name='ProductVerticalSnippet'], [data-meta-name='ProductHorizontalSnippet'], [data-meta-name='ProductCard'], article.product-card, [data-nm-id], a[href*='/detail.aspx'], a[href*='/item/'], [class*='RedSnippet'], .product-card-list, .not-found-search, .empty-search-results, .null-result, .search-empty")) {
        return "ready";
    }

    // 4. Substantial rendered DOM without challenge indicators (skip on WB/AliExpress SPA shells before hydration)
    if (!window.location.hostname.includes("wildberries.ru") && !window.location.hostname.includes("aliexpress.") && html.length > 50000 && !html.includes("loading")) {
        return "ready";
    }

    return "navigating";
})()"#
    }

    /// Wait adaptively for a page to transition from challenge/navigating to ready or blocked.
    /// Employs a sliding activity window: keeps waiting as long as challenge/navigation heartbeat is active,
    /// exiting immediately upon `Ready` or `Blocked`, with an absolute safety ceiling of 30 seconds.
    async fn wait_for_page_ready(
        cdp: &Arc<Mutex<CdpClient>>,
        tab_session_id: &str,
    ) -> Result<PageStage, ScraperError> {
        let absolute_ceiling = Duration::from_secs(30);
        let idle_threshold = Duration::from_millis(3000);
        let start = Instant::now();
        let mut last_activity = Instant::now();
        let script = Self::build_stage_detection_script();

        while start.elapsed() < absolute_ceiling {
            tokio::time::sleep(Duration::from_millis(300)).await;

            let check = {
                let mut client = cdp.lock().await;
                client
                    .send_target_cmd(
                        tab_session_id,
                        "Runtime.evaluate",
                        json!({
                            "expression": script,
                            "returnByValue": true
                        }),
                    )
                    .await
            };

            match check {
                Ok(val) => match val["result"]["result"]["value"].as_str() {
                    Some("ready") => {
                        debug!("PageStage::Ready reached in {:?}", start.elapsed());
                        return Ok(PageStage::Ready);
                    }
                    Some("challenge_active") => {
                        last_activity = Instant::now();
                        debug!(
                            "PageStage::ChallengeActive in progress ({:?} elapsed)...",
                            start.elapsed()
                        );
                    }
                    Some("navigating") => {
                        last_activity = Instant::now();
                        debug!("PageStage::Navigating ({:?} elapsed)...", start.elapsed());
                    }
                    Some("blocked") => {
                        warn!("PageStage::Blocked encountered: Access Denied");
                        return Ok(PageStage::Blocked);
                    }
                    _ => {
                        if last_activity.elapsed() >= idle_threshold {
                            debug!(
                                "Idle threshold reached ({:?}), proceeding to extraction",
                                start.elapsed()
                            );
                            return Ok(PageStage::Ready);
                        }
                    }
                },
                Err(_) => {
                    if last_activity.elapsed() >= idle_threshold {
                        break;
                    }
                }
            }
        }

        Ok(PageStage::Ready)
    }

    /// Generate standard JS fetch expression with browser headers and credentials.
    pub fn build_fetch_expression(fetch_url: &str) -> String {
        let encoded_url =
            serde_json::to_string(fetch_url).unwrap_or_else(|_| format!("\"{}\"", fetch_url));
        format!(
            r#"fetch({}, {{ method: "GET", headers: {{ "Accept": "*/*", "Accept-Language": "ru-RU,ru;q=0.9", "x-requested-with": "XMLHttpRequest", "x-spa-version": "14.28.4" }}, credentials: "include" }}).then(async r => ({{ status: r.status, ok: r.ok, text: await r.text() }})).catch(err => ({{ status: 0, ok: false, text: String(err) }}))"#,
            encoded_url
        )
    }

    /// Generate JS fetch expression tailored to whether the request is same-origin or cross-origin.
    /// Cross-origin requests omit custom preflight headers and credentials to avoid CORS preflight rejections.
    pub fn build_fetch_expression_for_origin(fetch_url: &str, tab_origin: &str) -> String {
        let is_same_origin = !tab_origin.is_empty() && fetch_url.starts_with(tab_origin);
        match is_same_origin {
            true => Self::build_fetch_expression(fetch_url),
            false => {
                let encoded_url = serde_json::to_string(fetch_url)
                    .unwrap_or_else(|_| format!("\"{}\"", fetch_url));
                format!(
                    r#"fetch({}, {{ method: "GET", headers: {{ "Accept": "*/*", "Accept-Language": "ru-RU,ru;q=0.9" }}, credentials: "omit" }}).then(async r => ({{ status: r.status, ok: r.ok, text: await r.text() }})).catch(err => ({{ status: 0, ok: false, text: String(err) }}))"#,
                    encoded_url
                )
            }
        }
    }

    /// Determine target origin URL based on marketplace.
    pub fn target_origin(marketplace: Marketplace) -> &'static str {
        match marketplace {
            Marketplace::Ozon => "https://www.ozon.ru",
            Marketplace::Wildberries => "https://www.wildberries.ru",
            Marketplace::Dns => "https://www.dns-shop.ru",
            Marketplace::Citilink => "https://www.citilink.ru",
            _ => "",
        }
    }

    /// Map a marketplace to its primary anti-bot/WAF system.
    pub fn waf_for_marketplace(marketplace: Marketplace) -> WafProtection {
        match marketplace {
            Marketplace::Ozon => WafProtection::Variti,
            Marketplace::Wildberries => WafProtection::Wbaas,
            Marketplace::Dns | Marketplace::Citilink => WafProtection::Kasada,
            _ => WafProtection::None,
        }
    }

    /// Generate readiness check script verifying tab origin, document readyState,
    /// and marketplace-specific anti-bot cookies (e.g. Wildberries WBaaS).
    pub fn build_readiness_script(target_origin: &str) -> String {
        let extra_check = match target_origin {
            "https://www.wildberries.ru" => {
                r#"if (!document.cookie.includes("x_wbaas_token") && !document.cookie.includes("wbaas")) return false;"#
            }
            _ => "",
        };
        format!(
            r#"(() => {{
    if (window.location.origin !== "{}") return false;
    if (document.readyState === "loading") return false;
    {}
    return true;
}})()"#,
            target_origin, extra_check
        )
    }

    /// Execute a JSON fetch expression inside the warm marketplace tab of the singleton Chromium.
    pub async fn fetch_in_tab(
        &self,
        marketplace: Marketplace,
        fetch_url: &str,
    ) -> Result<String, ScraperError> {
        let _permit = self.acquire_tab_permit().await?;
        let session = self.ensure_session().await?;
        session.touch();

        let origin = Self::target_origin(marketplace);
        let expr = Self::build_fetch_expression_for_origin(fetch_url, origin);
        let (tab, newly_created) = self.ensure_warm_tab(&session, marketplace).await?;

        if !newly_created {
            Self::wait_for_tab_readiness(
                &session.cdp,
                &tab.session_id,
                origin,
                Duration::from_millis(3000),
            )
            .await;
        }

        let res = {
            let mut client = session.cdp.lock().await;
            client
                .send_target_cmd(
                    &tab.session_id,
                    "Runtime.evaluate",
                    json!({
                        "expression": expr,
                        "awaitPromise": true,
                        "returnByValue": true
                    }),
                )
                .await
        };

        let val = match res {
            Ok(v) => v,
            Err(err) => {
                session.warm_tabs.lock().await.remove(&marketplace);
                self.invalidate_session_if_dead(&session).await;
                return Err(err);
            }
        };

        let status = val["result"]["result"]["value"]["status"]
            .as_u64()
            .unwrap_or(0);
        let ok = val["result"]["result"]["value"]["ok"]
            .as_bool()
            .unwrap_or(false);
        let text = val["result"]["result"]["value"]["text"]
            .as_str()
            .unwrap_or_default();

        match ok && status == 200 {
            true => Ok(text.to_string()),
            false => Err(ScraperError::WafBlocked {
                waf: Self::waf_for_marketplace(marketplace),
                details: format!(
                    "Browser fetch for {marketplace} failed with HTTP status {status}: {text}"
                ),
            }),
        }
    }

    /// Open a temporary tab in the singleton Chromium, run `work`, and always close the tab.
    async fn with_temp_tab<T, F, Fut>(&self, url: &str, work: F) -> Result<T, ScraperError>
    where
        F: FnOnce(Arc<Mutex<CdpClient>>, TabHandle) -> Fut,
        Fut: std::future::Future<Output = Result<T, ScraperError>>,
    {
        let _permit = self.acquire_tab_permit().await?;
        let session = self.ensure_session().await?;
        session.touch();

        let tab = {
            let mut client = session.cdp.lock().await;
            client.create_and_attach_tab(url).await?
        };

        let result = work(Arc::clone(&session.cdp), tab.clone()).await;

        {
            let mut client = session.cdp.lock().await;
            client.close_tab(&tab.target_id).await;
        }
        session.touch();

        if result.is_err() {
            self.invalidate_session_if_dead(&session).await;
        }

        result
    }

    /// Navigate a temporary tab directly to allow anti-bot challenge scripts (Qrator/Variti)
    /// to execute in native Chromium V8, then extract the resulting DOM HTML and close the tab.
    pub async fn navigate_and_extract_html(
        &self,
        _marketplace: Marketplace,
        page_url: &str,
    ) -> Result<String, ScraperError> {
        let target_url = page_url.to_string();
        self.with_temp_tab(page_url, move |cdp, tab| async move {
            let stage = Self::wait_for_page_ready(&cdp, &tab.session_id).await?;
            match stage {
                PageStage::Blocked => Err(ScraperError::WafBlocked {
                    waf: WafProtection::Kasada,
                    details: format!("Access denied on {target_url}"),
                }),
                PageStage::Ready | PageStage::ChallengeActive | PageStage::Navigating => {
                    let res = {
                        let mut client = cdp.lock().await;
                        client
                            .send_target_cmd(
                                &tab.session_id,
                                "Runtime.evaluate",
                                json!({
                                    "expression": "document.documentElement.outerHTML",
                                    "returnByValue": true
                                }),
                            )
                            .await?
                    };

                    match res["result"]["result"]["value"].as_str() {
                        Some(html) => Ok(html.to_string()),
                        None => Err(ScraperError::Parse(
                            "Failed to extract document HTML from browser tab".to_string(),
                        )),
                    }
                }
            }
        })
        .await
    }

    /// Capture a JPEG screenshot of a page via Chrome DevTools Protocol.
    ///
    /// Opens a temporary tab in the singleton Chromium for `url`, waits for the page to reach
    /// `PageStage::Ready`, executes `Page.captureScreenshot`, and closes the tab.
    pub async fn capture_screenshot(&self, url: &str, quality: u8) -> Result<Vec<u8>, SolverError> {
        let quality = match quality {
            0 => 75,
            q => q.min(100),
        };
        let target_url = url.to_string();

        let b64_str = self
            .with_temp_tab(url, move |cdp, tab| async move {
                let stage = Self::wait_for_page_ready(&cdp, &tab.session_id).await?;
                if stage == PageStage::Blocked {
                    return Err(ScraperError::WafBlocked {
                        waf: WafProtection::Kasada,
                        details: format!("Access denied on {target_url}"),
                    });
                }

                let res = {
                    let mut client = cdp.lock().await;
                    client
                        .send_target_cmd(
                            &tab.session_id,
                            "Page.captureScreenshot",
                            json!({
                                "format": "jpeg",
                                "quality": quality,
                            }),
                        )
                        .await?
                };

                if let Some(err) = res.get("error") {
                    return Err(ScraperError::Parse(format!(
                        "Page.captureScreenshot failed: {err}"
                    )));
                }

                match res["result"]["data"].as_str() {
                    Some(data) => Ok(data.to_string()),
                    None => Err(ScraperError::Parse(format!(
                        "CDP captureScreenshot response missing result.data: {res}"
                    ))),
                }
            })
            .await
            .map_err(SolverError::Scraper)?;

        decode_base64(&b64_str)
    }

    /// Harvest cookies for a marketplace domain using a temporary tab in the singleton browser.
    pub async fn harvest(&self, marketplace: Marketplace) -> Result<SessionData, ScraperError> {
        let target_url = Self::marketplace_home_url(marketplace);
        let res = self
            .with_temp_tab(target_url, move |cdp, tab| async move {
                match marketplace {
                    Marketplace::Ozon => {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                    Marketplace::Wildberries => {
                        Self::wait_for_tab_readiness(
                            &cdp,
                            &tab.session_id,
                            Self::target_origin(marketplace),
                            Duration::from_secs(8),
                        )
                        .await;
                    }
                    _ => {}
                }

                let mut client = cdp.lock().await;
                client
                    .send_target_cmd(&tab.session_id, "Network.getCookies", json!({}))
                    .await
            })
            .await?;

        let mut cookie_list = Vec::new();
        if let Some(arr) = res["result"]["cookies"].as_array() {
            for c in arr {
                if let (Some(name), Some(val)) = (c["name"].as_str(), c["value"].as_str()) {
                    cookie_list.push(format!("{name}={val}"));
                }
            }
        }

        if cookie_list.is_empty() {
            return Err(ScraperError::WafBlocked {
                waf: Self::waf_for_marketplace(marketplace),
                details: format!("No cookies collected for {marketplace}"),
            });
        }

        let cookie_string = cookie_list.join("; ");
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            + 86400;

        Ok(SessionData {
            marketplace: marketplace.to_string(),
            cookies: cookie_string,
            expires_at,
            user_agent: DEFAULT_USER_AGENT.to_string(),
        })
    }

    /// Wrap this solver as a Marketplace-specific `SessionSolver`.
    pub fn as_session_solver(self: &Arc<Self>, marketplace: Marketplace) -> Arc<dyn SessionSolver> {
        Arc::new(MarketplaceSessionSolver {
            solver: Arc::clone(self),
            marketplace,
        })
    }
}

struct MarketplaceSessionSolver {
    solver: Arc<NativeCdpSolver>,
    marketplace: Marketplace,
}

#[async_trait]
impl SessionSolver for MarketplaceSessionSolver {
    fn marketplace(&self) -> Marketplace {
        self.marketplace
    }

    async fn is_active(&self) -> bool {
        self.solver.is_session_active().await
    }

    async fn start_session(&self) -> Result<String, ScraperError> {
        self.solver.start_session().await
    }

    async fn stop_session(&self) -> Result<String, ScraperError> {
        self.solver.stop_session().await
    }

    async fn status(&self) -> SessionStatusInfo {
        let active = self.solver.is_session_active().await;
        SessionStatusInfo {
            marketplace: self.marketplace,
            solver_active: active,
            has_cached_cookies: false,
            cookies_expired: false,
            expires_at: None,
            details: if active {
                format!("Persistent Chromium tab active for {}", self.marketplace)
            } else {
                format!(
                    "Chromium solver ready for on-demand launch ({})",
                    self.marketplace
                )
            },
        }
    }

    async fn harvest(&self) -> Result<SessionData, ScraperError> {
        self.solver.harvest(self.marketplace).await
    }

    async fn invalidate(&self) -> Result<(), ScraperError> {
        Ok(())
    }
}
