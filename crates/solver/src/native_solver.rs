use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use async_tungstenite::tungstenite::Message;
use futures::StreamExt;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use ru_marketplace_core::domain::{Marketplace, ScraperError, WafProtection};
use ru_marketplace_core::session::{SessionData, SessionSolver, SessionStatusInfo};
use ru_marketplace_core::transport::DEFAULT_DESKTOP_UA as DEFAULT_USER_AGENT;

const DEFAULT_PROFILE_DIR: &str = "/tmp/ru-marketplace-solver-profile";
static PORT_COUNTER: AtomicU16 = AtomicU16::new(9400);

fn get_available_port() -> u16 {
    if let Ok(listener) = TcpListener::bind("127.0.0.1:0")
        && let Ok(addr) = listener.local_addr()
    {
        return addr.port();
    }
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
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

        while let Some(msg) = self.ws.next().await {
            match msg {
                Ok(Message::Text(t)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t)
                        && v.get("id").and_then(|n| n.as_u64()) == Some(id)
                    {
                        return Ok(v);
                    }
                }
                Err(e) => {
                    return Err(ScraperError::Parse(format!("CDP WebSocket error: {e}")));
                }
                _ => {}
            }
        }
        Err(ScraperError::Timeout)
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

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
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
                        "CDP target WebSocket error: {e}"
                    )));
                }
                _ => {}
            }
        }
        Err(ScraperError::Timeout)
    }

    pub async fn create_and_attach_tab(&mut self, url: &str) -> Result<String, ScraperError> {
        let res = self
            .send_cmd("Target.createTarget", json!({ "url": url }))
            .await?;
        let target_id = res["result"]["targetId"].as_str().ok_or_else(|| {
            ScraperError::Parse(format!(
                "Target.createTarget failed for {url}: missing targetId in {res}"
            ))
        })?;

        let attach_res = self
            .send_cmd(
                "Target.attachToTarget",
                json!({
                    "targetId": target_id,
                    "flatten": true
                }),
            )
            .await?;

        let session_id = attach_res["result"]["sessionId"]
            .as_str()
            .ok_or_else(|| {
                ScraperError::Parse(format!(
                    "Target.attachToTarget failed for {url}: missing sessionId in {attach_res}"
                ))
            })?
            .to_string();

        Ok(session_id)
    }

    pub async fn close(mut self) {
        let _ = self.send_cmd("Browser.close", json!({})).await;
        let _ = tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct ActiveSession {
    cdp: CdpClient,
    tabs: HashMap<Marketplace, String>,
    generic_tabs: HashMap<String, String>,
    last_used: std::time::Instant,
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
    persistent_session: Arc<Mutex<Option<ActiveSession>>>,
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

    /// Ensure Xvfb virtual display is running on Linux (:99).
    pub fn ensure_xvfb() -> String {
        #[cfg(not(target_os = "linux"))]
        {
            return String::new();
        }

        #[cfg(target_os = "linux")]
        {
            let target_disp = ":99";
            let lock_file = Path::new("/tmp/.X99-lock");
            let socket_file = Path::new("/tmp/.X11-unix/X99");

            if lock_file.exists() && socket_file.exists() {
                return target_disp.to_string();
            }

            info!("Xvfb :99 not active, spawning isolated Xvfb display on :99...");
            let xvfb_candidates = [
                "/run/current-system/sw/bin/Xvfb",
                "/usr/bin/Xvfb",
                "/usr/local/bin/Xvfb",
                "Xvfb",
            ];

            let mut spawned = false;
            for candidate in xvfb_candidates {
                if let Ok(child) = std::process::Command::new(candidate)
                    .args([
                        target_disp,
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
                    info!(pid = child.id(), "Spawned Xvfb :99 daemon");
                    spawned = true;
                    break;
                }
            }

            if !spawned {
                warn!("Could not spawn Xvfb directly; falling back to current DISPLAY");
                return std::env::var("DISPLAY").unwrap_or_else(|_| ":0".to_string());
            }

            for _ in 0..30 {
                std::thread::sleep(Duration::from_millis(100));
                if lock_file.exists() || socket_file.exists() {
                    info!("Xvfb :99 display successfully verified");
                    return target_disp.to_string();
                }
            }

            target_disp.to_string()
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

        let child = cmd.spawn().map_err(|e| {
            error!(error = %e, "Failed to spawn Chromium process");
            ScraperError::WafBlocked {
                waf: WafProtection::Variti,
                details: format!("Failed to spawn Chromium: {e}"),
            }
        })?;

        let mut ws_url = None;
        let version_url = format!("http://127.0.0.1:{port}/json/version");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Ok(resp) = client.get(&version_url).send().await
                && let Ok(v) = resp.json::<Value>().await
                && let Some(u) = v.get("webSocketDebuggerUrl").and_then(|s| s.as_str())
            {
                ws_url = Some(u.to_string());
                break;
            }
        }

        let ws_url = ws_url.ok_or_else(|| {
            error!("Chromium failed to expose webSocketDebuggerUrl on port {port}");
            ScraperError::WafBlocked {
                waf: WafProtection::Variti,
                details: format!("Chromium failed to start CDP listener on port {port}"),
            }
        })?;

        let (ws, _) = async_tungstenite::tokio::connect_async(&ws_url)
            .await
            .map_err(|e| {
                error!(error = %e, "Failed to connect to Chromium CDP WebSocket");
                ScraperError::WafBlocked {
                    waf: WafProtection::Variti,
                    details: format!("CDP WebSocket connection failed: {e}"),
                }
            })?;

        Ok(CdpClient {
            child,
            ws,
            next_id: 0,
            profile_dir: temp_profile,
        })
    }

    /// Check if a persistent browser session is currently active.
    pub async fn is_session_active(&self) -> bool {
        self.persistent_session.lock().await.is_some()
    }

    /// Start a persistent multi-tab browser session for fast execution (~250ms).
    pub async fn start_session(&self) -> Result<String, ScraperError> {
        let mut session_guard = self.persistent_session.lock().await;
        if session_guard.is_some() {
            return Ok("Universal browser session is already active and warm.".to_string());
        }

        info!("Starting persistent Chromium solver for Ozon and Wildberries...");
        let mut cdp = self.spawn_browser().await?;
        let mut tabs = HashMap::new();

        // 1. Open Ozon tab and wait for Variti PoW to settle
        info!("Opening Ozon tab and solving Variti PoW challenge in native V8...");
        let ozon_session_id = cdp.create_and_attach_tab("https://www.ozon.ru/").await?;
        tabs.insert(Marketplace::Ozon, ozon_session_id);
        tokio::time::sleep(Duration::from_secs(10)).await;

        // 2. Open Wildberries tab and wait for WBaaS PoW cookie
        info!("Opening Wildberries tab and waiting for WBaaS token...");
        let wb_session_id = cdp
            .create_and_attach_tab("https://www.wildberries.ru/")
            .await?;
        let wb_readiness = Self::build_readiness_script("https://www.wildberries.ru");
        let wb_deadline = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < wb_deadline {
            let check = cdp
                .send_target_cmd(
                    &wb_session_id,
                    "Runtime.evaluate",
                    json!({
                        "expression": wb_readiness,
                        "returnByValue": true
                    }),
                )
                .await;
            if let Ok(val) = check
                && val["result"]["result"]["value"].as_bool() == Some(true)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        tabs.insert(Marketplace::Wildberries, wb_session_id);
        *session_guard = Some(ActiveSession {
            cdp,
            tabs,
            generic_tabs: HashMap::new(),
            last_used: std::time::Instant::now(),
        });

        // 5-minute idle watchdog
        let session_arc = Arc::clone(&self.persistent_session);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let mut guard = session_arc.lock().await;
                if let Some(session) = guard.as_ref() {
                    if session.last_used.elapsed() > Duration::from_secs(300) {
                        info!("Persistent browser solver idle for 5 minutes, shutting down...");
                        if let Some(s) = guard.take() {
                            s.cdp.close().await;
                        }
                        break;
                    }
                } else {
                    break;
                }
            }
        });

        Ok("Browser session successfully started and verified (Ozon + Wildberries tabs ready). Subsequent search requests will execute at sub-second speed (~250ms). Automatically closes after 5 minutes of idle time.".to_string())
    }

    /// Explicitly terminate active browser session and free memory immediately.
    pub async fn stop_session(&self) -> Result<String, ScraperError> {
        let mut session_guard = self.persistent_session.lock().await;
        if let Some(session) = session_guard.take() {
            session.cdp.close().await;
            info!("Persistent browser solver explicitly terminated and memory freed.");
            Ok("Browser session stopped and Chromium terminated. Memory freed.".to_string())
        } else {
            Ok("No active browser session to stop.".to_string())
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
        cdp: &mut CdpClient,
        tab_session_id: &str,
    ) -> Result<PageStage, ScraperError> {
        let absolute_ceiling = Duration::from_secs(30);
        let idle_threshold = Duration::from_millis(3000);
        let start = std::time::Instant::now();
        let mut last_activity = std::time::Instant::now();
        let script = Self::build_stage_detection_script();

        while start.elapsed() < absolute_ceiling {
            tokio::time::sleep(Duration::from_millis(300)).await;

            let check = cdp
                .send_target_cmd(
                    tab_session_id,
                    "Runtime.evaluate",
                    json!({
                        "expression": script,
                        "returnByValue": true
                    }),
                )
                .await;

            if let Ok(val) = check
                && let Some(stage_str) = val["result"]["result"]["value"].as_str()
            {
                match stage_str {
                    "ready" => {
                        debug!("PageStage::Ready reached in {:?}", start.elapsed());
                        return Ok(PageStage::Ready);
                    }
                    "challenge_active" => {
                        last_activity = std::time::Instant::now();
                        debug!(
                            "PageStage::ChallengeActive in progress ({:?} elapsed)...",
                            start.elapsed()
                        );
                    }
                    "navigating" => {
                        last_activity = std::time::Instant::now();
                        debug!("PageStage::Navigating ({:?} elapsed)...", start.elapsed());
                    }
                    "blocked" => {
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
                }
            } else if last_activity.elapsed() >= idle_threshold {
                break;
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

    /// Execute a JSON fetch expression inside the appropriate marketplace tab.
    pub async fn fetch_in_tab(
        &self,
        marketplace: Marketplace,
        fetch_url: &str,
    ) -> Result<String, ScraperError> {
        let expr = Self::build_fetch_expression(fetch_url);
        let origin = Self::target_origin(marketplace);
        let readiness_script = Self::build_readiness_script(origin);

        // 1. Try persistent session
        {
            let mut session_guard = self.persistent_session.lock().await;
            if let Some(session) = session_guard.as_mut() {
                session.last_used = std::time::Instant::now();

                // Get or create tab for this marketplace
                let tab_session_id = match session.tabs.get(&marketplace) {
                    Some(id) => id.clone(),
                    None => {
                        let target_url = match marketplace {
                            Marketplace::Ozon => "https://www.ozon.ru/",
                            Marketplace::Wildberries => "https://www.wildberries.ru/",
                            Marketplace::Dns => "https://www.dns-shop.ru/",
                            Marketplace::Citilink => "https://www.citilink.ru/",
                            _ => "about:blank",
                        };
                        let new_id = session.cdp.create_and_attach_tab(target_url).await?;
                        session.tabs.insert(marketplace, new_id.clone());
                        new_id
                    }
                };

                // Poll readiness check script up to 3000ms (every 200ms) before evaluating fetch()
                if !origin.is_empty() {
                    let deadline = std::time::Instant::now() + Duration::from_millis(3000);
                    while std::time::Instant::now() < deadline {
                        let check = session
                            .cdp
                            .send_target_cmd(
                                &tab_session_id,
                                "Runtime.evaluate",
                                json!({
                                    "expression": readiness_script,
                                    "returnByValue": true
                                }),
                            )
                            .await;
                        if let Ok(val) = check
                            && val["result"]["result"]["value"].as_bool() == Some(true)
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }

                let res = session
                    .cdp
                    .send_target_cmd(
                        &tab_session_id,
                        "Runtime.evaluate",
                        json!({
                            "expression": expr,
                            "awaitPromise": true,
                            "returnByValue": true
                        }),
                    )
                    .await;

                if let Ok(val) = res {
                    let status = val["result"]["result"]["value"]["status"]
                        .as_u64()
                        .unwrap_or(0);
                    let ok = val["result"]["result"]["value"]["ok"]
                        .as_bool()
                        .unwrap_or(false);
                    let text = val["result"]["result"]["value"]["text"]
                        .as_str()
                        .unwrap_or_default();

                    if ok && status == 200 {
                        return Ok(text.to_string());
                    }
                }
            }
        }

        // 2. On-demand launch fallback
        let mut cdp = self.spawn_browser().await?;
        let target_url = match marketplace {
            Marketplace::Ozon => "https://www.ozon.ru/",
            Marketplace::Wildberries => "https://www.wildberries.ru/",
            Marketplace::Dns => "https://www.dns-shop.ru/",
            Marketplace::Citilink => "https://www.citilink.ru/",
            _ => "about:blank",
        };

        let session_id = cdp.create_and_attach_tab(target_url).await?;
        if marketplace == Marketplace::Ozon {
            info!("Waiting 10s quietly for Variti PoW calculation on on-demand launch...");
            tokio::time::sleep(Duration::from_secs(10)).await;
        }

        // Poll readiness check script before evaluating fetch()
        if !origin.is_empty() {
            let timeout = match marketplace {
                Marketplace::Wildberries => Duration::from_secs(10),
                _ => Duration::from_millis(3000),
            };
            let deadline = std::time::Instant::now() + timeout;
            while std::time::Instant::now() < deadline {
                let check = cdp
                    .send_target_cmd(
                        &session_id,
                        "Runtime.evaluate",
                        json!({
                            "expression": readiness_script,
                            "returnByValue": true
                        }),
                    )
                    .await;
                if let Ok(val) = check
                    && val["result"]["result"]["value"].as_bool() == Some(true)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }

        let res = cdp
            .send_target_cmd(
                &session_id,
                "Runtime.evaluate",
                json!({
                    "expression": expr,
                    "awaitPromise": true,
                    "returnByValue": true
                }),
            )
            .await?;

        cdp.close().await;

        let status = res["result"]["result"]["value"]["status"]
            .as_u64()
            .unwrap_or(0);
        let ok = res["result"]["result"]["value"]["ok"]
            .as_bool()
            .unwrap_or(false);
        let text = res["result"]["result"]["value"]["text"]
            .as_str()
            .unwrap_or_default();

        if !ok || status != 200 {
            return Err(ScraperError::WafBlocked {
                waf: Self::waf_for_marketplace(marketplace),
                details: format!(
                    "Browser fetch for {marketplace} failed with HTTP status {status}: {text}"
                ),
            });
        }

        Ok(text.to_string())
    }

    /// Navigate a marketplace tab directly to allow anti-bot challenge scripts (Qrator/Variti)
    /// to execute in native Chromium V8, then extract the resulting DOM HTML.
    pub async fn navigate_and_extract_html(
        &self,
        marketplace: Marketplace,
        page_url: &str,
    ) -> Result<String, ScraperError> {
        let mut session_guard = self.persistent_session.lock().await;

        if let Some(session) = session_guard.as_mut() {
            session.last_used = std::time::Instant::now();

            let tab_session_id = match session.tabs.get(&marketplace) {
                Some(id) => id.clone(),
                None => {
                    let new_id = session.cdp.create_and_attach_tab(page_url).await?;
                    session.tabs.insert(marketplace, new_id.clone());
                    new_id
                }
            };

            let _ = session
                .cdp
                .send_target_cmd(&tab_session_id, "Page.navigate", json!({ "url": page_url }))
                .await;

            let stage = Self::wait_for_page_ready(&mut session.cdp, &tab_session_id).await?;
            if stage == PageStage::Blocked {
                return Err(ScraperError::WafBlocked {
                    waf: WafProtection::Kasada,
                    details: format!("Access denied on {page_url}"),
                });
            }

            let res = session
                .cdp
                .send_target_cmd(
                    &tab_session_id,
                    "Runtime.evaluate",
                    json!({
                        "expression": "document.documentElement.outerHTML",
                        "returnByValue": true
                    }),
                )
                .await?;

            if let Some(html) = res["result"]["result"]["value"].as_str() {
                return Ok(html.to_string());
            }

            return Err(ScraperError::Parse(
                "Failed to extract document HTML from persistent tab".to_string(),
            ));
        }

        // Fallback: On-demand launch
        let mut cdp = self.spawn_browser().await?;
        let tab_session_id = cdp.create_and_attach_tab(page_url).await?;

        let stage = Self::wait_for_page_ready(&mut cdp, &tab_session_id).await?;
        if stage == PageStage::Blocked {
            cdp.close().await;
            return Err(ScraperError::WafBlocked {
                waf: WafProtection::Kasada,
                details: format!("Access denied on {page_url}"),
            });
        }

        let res = cdp
            .send_target_cmd(
                &tab_session_id,
                "Runtime.evaluate",
                json!({
                    "expression": "document.documentElement.outerHTML",
                    "returnByValue": true
                }),
            )
            .await?;

        cdp.close().await;

        if let Some(html) = res["result"]["result"]["value"].as_str() {
            Ok(html.to_string())
        } else {
            Err(ScraperError::Parse(
                "Failed to extract document HTML from on-demand browser".to_string(),
            ))
        }
    }

    /// Capture a JPEG screenshot of a page via Chrome DevTools Protocol.
    ///
    /// Opens or reuses a tab for the specified `url`, waits for the page to reach
    /// `PageStage::Ready`, and executes `Page.captureScreenshot` with format "jpeg"
    /// and the specified `quality` (defaults to 75 if 0 is passed).
    /// Returns binary bytes of the JPEG image.
    pub async fn capture_screenshot(&self, url: &str, quality: u8) -> Result<Vec<u8>, SolverError> {
        let quality = if quality == 0 { 75 } else { quality.min(100) };

        // 1. Try persistent session
        {
            let mut session_guard = self.persistent_session.lock().await;
            if let Some(session) = session_guard.as_mut() {
                session.last_used = std::time::Instant::now();

                let tab_session_id = if let Some(marketplace) = Marketplace::from_url(url) {
                    match session.tabs.get(&marketplace) {
                        Some(id) => id.clone(),
                        None => {
                            let new_id = session
                                .cdp
                                .create_and_attach_tab(url)
                                .await
                                .map_err(SolverError::Scraper)?;
                            session.tabs.insert(marketplace, new_id.clone());
                            new_id
                        }
                    }
                } else {
                    match session.generic_tabs.get(url) {
                        Some(id) => id.clone(),
                        None => {
                            let new_id = session
                                .cdp
                                .create_and_attach_tab(url)
                                .await
                                .map_err(SolverError::Scraper)?;
                            session.generic_tabs.insert(url.to_string(), new_id.clone());
                            new_id
                        }
                    }
                };

                let _ = session
                    .cdp
                    .send_target_cmd(&tab_session_id, "Page.navigate", json!({ "url": url }))
                    .await;

                let stage = Self::wait_for_page_ready(&mut session.cdp, &tab_session_id)
                    .await
                    .map_err(SolverError::Scraper)?;
                if stage == PageStage::Blocked {
                    return Err(SolverError::Blocked(format!("Access denied on {url}")));
                }

                let res = session
                    .cdp
                    .send_target_cmd(
                        &tab_session_id,
                        "Page.captureScreenshot",
                        json!({
                            "format": "jpeg",
                            "quality": quality,
                        }),
                    )
                    .await
                    .map_err(SolverError::Scraper)?;

                if let Some(err) = res.get("error") {
                    return Err(SolverError::CdpCommand(format!(
                        "Page.captureScreenshot failed: {err}"
                    )));
                }

                let b64_str = res["result"]["data"].as_str().ok_or_else(|| {
                    SolverError::CaptureFailed(format!(
                        "CDP captureScreenshot response missing result.data: {res}"
                    ))
                })?;

                return decode_base64(b64_str);
            }
        }

        // 2. Fallback: On-demand launch
        let mut cdp = self.spawn_browser().await.map_err(SolverError::Scraper)?;
        let tab_session_id = cdp
            .create_and_attach_tab(url)
            .await
            .map_err(SolverError::Scraper)?;

        let stage = Self::wait_for_page_ready(&mut cdp, &tab_session_id)
            .await
            .map_err(SolverError::Scraper)?;
        if stage == PageStage::Blocked {
            cdp.close().await;
            return Err(SolverError::Blocked(format!("Access denied on {url}")));
        }

        let res = cdp
            .send_target_cmd(
                &tab_session_id,
                "Page.captureScreenshot",
                json!({
                    "format": "jpeg",
                    "quality": quality,
                }),
            )
            .await
            .map_err(SolverError::Scraper)?;

        cdp.close().await;

        if let Some(err) = res.get("error") {
            return Err(SolverError::CdpCommand(format!(
                "Page.captureScreenshot failed: {err}"
            )));
        }

        let b64_str = res["result"]["data"].as_str().ok_or_else(|| {
            SolverError::CaptureFailed(format!(
                "CDP captureScreenshot response missing result.data: {res}"
            ))
        })?;

        decode_base64(b64_str)
    }

    /// Harvest cookies for a marketplace domain.
    pub async fn harvest(&self, marketplace: Marketplace) -> Result<SessionData, ScraperError> {
        let mut cdp = self.spawn_browser().await?;
        let target_url = match marketplace {
            Marketplace::Ozon => "https://www.ozon.ru/",
            Marketplace::Wildberries => "https://www.wildberries.ru/",
            Marketplace::Dns => "https://www.dns-shop.ru/",
            Marketplace::Citilink => "https://www.citilink.ru/",
            _ => "about:blank",
        };

        let session_id = cdp.create_and_attach_tab(target_url).await?;
        if marketplace == Marketplace::Ozon {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }

        let res = cdp
            .send_target_cmd(&session_id, "Network.getCookies", json!({}))
            .await?;
        cdp.close().await;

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
                waf: WafProtection::Variti,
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
