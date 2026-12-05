//! WorkBuddy / WorkBuddy AI local desktop connector.
//!
//! WorkBuddy's desktop app runs a local control sidecar over a Windows Named Pipe
//! (or Unix domain socket on macOS/Linux). Asking `session.create` starts a local
//! `codebuddy --serve` ACP session authenticated with the user's desktop login,
//! without reading or exporting any credentials.

use super::client::{Completion, StreamEvent, StreamOutcome};
use super::error::GatewayError;
use futures::StreamExt;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg_attr(not(windows), allow(dead_code))]
struct Edition {
    id: &'static str,
    label: &'static str,
    folder: &'static str,
    win_dirs: &'static [&'static str],
    mac_app: &'static str,
    internal_env: bool,
}

const EDITIONS: &[Edition] = &[
    Edition {
        id: "china",
        label: "WorkBuddy（国内版）",
        folder: ".workbuddy",
        win_dirs: &["WorkBuddy", "workbuddy"],
        mac_app: "/Applications/WorkBuddy.app",
        internal_env: true,
    },
    Edition {
        id: "international",
        label: "WorkBuddy AI（国际版）",
        folder: ".workbuddy-ai",
        win_dirs: &["WorkBuddy AI", "WorkBuddyAI", "workbuddy-ai"],
        mac_app: "/Applications/WorkBuddy AI.app",
        internal_env: false,
    },
];

#[derive(Debug, Clone)]
pub struct WorkBuddyPlace {
    pub label: &'static str,
    pub folder: &'static str,
    pub internal_env: bool,
    pub config_dir: PathBuf,
    pub installed: bool,
    pub control: Option<String>,
    pub cli: Option<PathBuf>,
    pub node: Option<PathBuf>,
    pub product: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct WorkBuddyProbe {
    pub installed: bool,
    pub ready: bool,
    pub binary_path: Option<String>,
    pub detail: String,
}

/// Pure-Rust SHA-1 (RFC 3174) used solely to compute WorkBuddy's 12-hex-char temp folder scope.
pub fn sha1_hex(input: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64) * 8;
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn newest_entries(dir: &Path, mut keep: impl FnMut(&str) -> bool) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<(SystemTime, PathBuf)> = read
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if !keep(&name) {
                return None;
            }
            let mtime = entry.metadata().ok()?.modified().unwrap_or(UNIX_EPOCH);
            Some((mtime, entry.path()))
        })
        .collect();
    items.sort_by_key(|b| std::cmp::Reverse(b.0));
    items.into_iter().map(|(_, p)| p).collect()
}

fn cli_inside_root(root: &Path) -> Option<PathBuf> {
    let relative = ["app.asar.unpacked", "cli", "bin", "codebuddy"]
        .into_iter()
        .collect::<PathBuf>();
    let mut roots = vec![root.to_path_buf()];
    // Recent desktop releases install the executable below
    // <install>/versions/<version>/resources. Prefer the newest version and
    // never recurse through the whole installation directory.
    roots.extend(newest_entries(&root.join("versions"), |name| {
        name.split(['.', '-'])
            .next()
            .is_some_and(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
    }));
    for candidate_root in roots {
        for base in [candidate_root.clone(), candidate_root.join("resources")] {
            let cli = base.join(&relative);
            if cli.is_file() {
                return Some(cli);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut roots = vec![root.to_path_buf()];
        roots.extend(newest_entries(&root.join("versions"), |name| {
            name.split(['.', '-'])
                .next()
                .is_some_and(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        }));
        for candidate_root in roots {
            let mac = candidate_root
                .join("Contents")
                .join("Resources")
                .join(&relative);
            if mac.is_file() {
                return Some(mac);
            }
        }
    }
    None
}

fn resolve_custom_cli(custom: &str) -> Option<PathBuf> {
    let trimmed = custom.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    if path.is_file() {
        if path.file_name().and_then(|n| n.to_str()) == Some("codebuddy") {
            return Some(path);
        }
        // User pointed at WorkBuddy.exe -> inspect its parent folder.
        if let Some(parent) = path.parent() {
            if let Some(cli) = cli_inside_root(parent) {
                return Some(cli);
            }
        }
    }
    if path.is_dir() {
        return cli_inside_root(&path);
    }
    None
}

#[cfg(windows)]
fn registry_workbuddy_roots() -> Vec<(String, PathBuf)> {
    let mut roots = Vec::new();
    let hives = [
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall",
        r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall",
        r"HKLM\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
    ];
    for hive in hives {
        let mut cmd = std::process::Command::new("reg");
        cmd.args(["query", hive, "/s"])
            .creation_flags(CREATE_NO_WINDOW);
        let Ok(out) = cmd.output() else { continue };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut display_name = String::new();
        let mut install_loc = String::new();
        let mut display_icon = String::new();
        let flush = |name: &str, loc: &str, icon: &str, out_roots: &mut Vec<(String, PathBuf)>| {
            if !name.to_ascii_lowercase().contains("workbuddy") {
                return;
            }
            if !loc.is_empty() {
                out_roots.push((name.to_string(), PathBuf::from(loc)));
            }
            if !icon.is_empty() {
                let cleaned = icon
                    .split(',')
                    .next()
                    .unwrap_or(icon)
                    .trim()
                    .trim_matches('"');
                let icon_path = PathBuf::from(cleaned);
                if let Some(parent) = icon_path.parent() {
                    out_roots.push((name.to_string(), parent.to_path_buf()));
                }
            }
        };
        for line in text.lines() {
            if line.starts_with("HKEY_") {
                flush(&display_name, &install_loc, &display_icon, &mut roots);
                display_name.clear();
                install_loc.clear();
                display_icon.clear();
                continue;
            }
            let trimmed = line.trim();
            let mut parts = trimmed.splitn(3, "    ").filter(|s| !s.trim().is_empty());
            let (Some(key), Some(_reg_type), Some(val)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            match key.trim() {
                "DisplayName" => display_name = val.trim().to_string(),
                "InstallLocation" => install_loc = val.trim().trim_matches('"').to_string(),
                "DisplayIcon" => display_icon = val.trim().to_string(),
                _ => {}
            }
        }
        flush(&display_name, &install_loc, &display_icon, &mut roots);
    }
    roots
}

fn discover_places(custom_path: Option<&str>) -> Vec<WorkBuddyPlace> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let custom_cli = custom_path.and_then(resolve_custom_cli);
    #[cfg(windows)]
    let reg_roots = registry_workbuddy_roots();

    let uuid_re = Regex::new(r#""controlPipeUuid"\s*:\s*"([a-f0-9]{8})""#).expect("uuid regex");
    let mut result = Vec::new();

    for edition in EDITIONS {
        let config_dir = home.join(edition.folder);
        let scope = &sha1_hex(config_dir.to_string_lossy().as_bytes())[..12];

        let mut control = None;
        #[cfg(windows)]
        {
            let temp = std::env::var_os("TEMP")
                .or_else(|| std::env::var_os("TMP"))
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let pid_file = temp.join("wb").join(scope).join("sidecar.pid");
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                if let Some(caps) = uuid_re.captures(&raw) {
                    control = Some(format!(
                        r"\\.\pipe\workbuddy-{scope}-sidecar-control-{}",
                        &caps[1]
                    ));
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = &uuid_re;
            let uid = current_uid();
            let uid_hash = &sha1_hex(uid.to_string().as_bytes())[..6];
            let sock_dir = std::env::temp_dir()
                .join(format!("wb-{uid_hash}"))
                .join(scope);
            control = newest_entries(&sock_dir, |n| {
                n.starts_with("sidecar-") && n.ends_with(".sock")
            })
            .into_iter()
            .next()
            .map(|p| p.to_string_lossy().to_string());
        }

        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(cli) = &custom_cli {
            candidates.push(cli.clone());
        }
        if let Ok(res_dir) = std::env::var("WORKBUDDY_RESOURCES_PATH") {
            if let Some(cli) = cli_inside_root(Path::new(&res_dir)) {
                candidates.push(cli);
            }
        }
        if let Ok(inst_dir) = std::env::var("WORKBUDDY_INSTALL_DIR") {
            if let Some(cli) = cli_inside_root(Path::new(&inst_dir)) {
                candidates.push(cli);
            }
        }
        #[cfg(windows)]
        {
            for env_key in ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"] {
                if let Some(base) = std::env::var_os(env_key).map(PathBuf::from) {
                    for dir_name in edition.win_dirs {
                        if let Some(cli) = cli_inside_root(&base.join("Programs").join(dir_name)) {
                            candidates.push(cli);
                        }
                        if let Some(cli) = cli_inside_root(&base.join(dir_name)) {
                            candidates.push(cli);
                        }
                    }
                }
            }
            for (disp_name, root) in &reg_roots {
                let is_intl = disp_name.to_ascii_lowercase().contains("workbuddy ai");
                if (edition.id == "international") == is_intl {
                    if let Some(cli) = cli_inside_root(root) {
                        candidates.push(cli);
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            if let Some(cli) = cli_inside_root(Path::new(edition.mac_app)) {
                candidates.push(cli);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = edition.mac_app;

        let cli = candidates.into_iter().find(|p| p.is_file());
        let node_versions = config_dir.join("binaries").join("node").join("versions");
        let node = newest_entries(&node_versions, |n| {
            !n.contains("installing") && !n.contains("extract")
        })
        .into_iter()
        .map(|dir| {
            if cfg!(windows) {
                dir.join("node.exe")
            } else {
                dir.join("bin").join("node")
            }
        })
        .find(|p| p.is_file())
        .or_else(|| super::harness::find_on_path(if cfg!(windows) { "node.exe" } else { "node" }));

        let cache = config_dir.join("cache");
        let exact_product = cache.join("acc-product-config-v3.json");
        let product = if exact_product.is_file() {
            Some(exact_product)
        } else {
            newest_entries(&cache, |n| {
                n.starts_with("acc-product-config-v3-") && n.ends_with(".json")
            })
            .into_iter()
            .next()
        };

        result.push(WorkBuddyPlace {
            label: edition.label,
            folder: edition.folder,
            internal_env: edition.internal_env,
            installed: config_dir.is_dir() || cli.is_some(),
            config_dir,
            control,
            cli,
            node,
            product,
        });
    }
    result
}

#[cfg(not(windows))]
fn current_uid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(uid) = rest.split_whitespace().next().and_then(|s| s.parse().ok()) {
                    return uid;
                }
            }
        }
    }
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(0)
}

fn app_process_running() -> bool {
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("tasklist");
        cmd.args(["/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW);
        if let Ok(out) = cmd.output() {
            let stdout = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
            return stdout.contains("\"workbuddy");
        }
        false
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("pgrep")
            .args(["-f", "/WorkBuddy( AI)?\\.app/Contents/MacOS/"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

async fn sidecar_call(
    control_path: &str,
    method: &str,
    params: Value,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let request_line = format!(
        "{}\n",
        serde_json::to_string(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
        )
        .map_err(|e| e.to_string())?
    );
    let io_fut = async {
        #[cfg(windows)]
        let stream = {
            use tokio::net::windows::named_pipe::ClientOptions;
            let mut tries = 0;
            loop {
                match ClientOptions::new().open(control_path) {
                    Ok(client) => break client,
                    Err(e) if e.raw_os_error() == Some(231) && tries < 5 => {
                        tries += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
        };
        #[cfg(unix)]
        let stream = tokio::net::UnixStream::connect(control_path)
            .await
            .map_err(|e| e.to_string())?;

        let (reader, mut writer) = tokio::io::split(stream);
        writer
            .write_all(request_line.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        writer.flush().await.map_err(|e| e.to_string())?;
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let matches_id = frame.get("id").and_then(Value::as_i64) == Some(1)
                || frame.get("id").and_then(Value::as_str) == Some("1");
            if !matches_id {
                continue;
            }
            if let Some(err) = frame.get("error").filter(|e| !e.is_null()) {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("WorkBuddy 拒绝了会话请求");
                return Err(msg.to_string());
            }
            return Ok(frame.get("result").cloned().unwrap_or(Value::Null));
        }
        Err("WorkBuddy 控制通道提前关闭".into())
    };

    tokio::select! {
        _ = cancel.cancelled() => Err("cancelled".into()),
        res = tokio::time::timeout(timeout, io_fut) => match res {
            Ok(inner) => inner,
            Err(_) => Err("连接 WorkBuddy 控制通道超时".into()),
        }
    }
}

fn sidecar_unavailable_detail(label: &str, running: bool) -> String {
    if running {
        format!(
            "已检测到 {label}，但未检测到可用的外置 ACP 控制服务；普通对话不会唤醒该服务。请确认桌面版本支持外置 Agent，或改用 API 模型"
        )
    } else {
        format!("已安装 {label}，请先打开并登录 WorkBuddy 桌面端")
    }
}

pub async fn probe(custom_path: Option<&str>) -> WorkBuddyProbe {
    let places = discover_places(custom_path);
    let cancel = CancellationToken::new();
    for place in &places {
        let Some(control) = &place.control else {
            continue;
        };
        if sidecar_call(
            control,
            "session.list",
            json!({}),
            Duration::from_millis(2000),
            &cancel,
        )
        .await
        .is_ok()
        {
            if let Some(cli) = &place.cli {
                return WorkBuddyProbe {
                    installed: true,
                    ready: true,
                    binary_path: Some(cli.to_string_lossy().to_string()),
                    detail: format!("{}运行中，可直接免 API 调用", place.label),
                };
            }
        }
    }
    if let Some(found) = places.iter().find(|p| p.installed || p.cli.is_some()) {
        let path = found.cli.as_ref().map(|p| p.to_string_lossy().to_string());
        let detail = sidecar_unavailable_detail(found.label, app_process_running());
        return WorkBuddyProbe {
            installed: true,
            ready: false,
            binary_path: path,
            detail,
        };
    }
    WorkBuddyProbe {
        installed: false,
        ready: false,
        binary_path: None,
        detail: "未检测到 WorkBuddy，安装并登录 WorkBuddy 桌面端后可免 API 使用".into(),
    }
}

async fn find_live_workbuddy(
    custom_path: Option<&str>,
    cancel: &CancellationToken,
) -> Result<WorkBuddyPlace, GatewayError> {
    let places = discover_places(custom_path);
    let mut live = Vec::new();
    for place in &places {
        let Some(control) = &place.control else {
            continue;
        };
        if sidecar_call(
            control,
            "session.list",
            json!({}),
            Duration::from_secs(3),
            cancel,
        )
        .await
        .is_ok()
        {
            live.push(place.clone());
        }
    }
    if live.len() > 1 {
        return Err(GatewayError::Harness(
            "本机同时打开了国内版和国际版两个 WorkBuddy，请关闭其中一个后再试".into(),
        ));
    }
    let Some(place) = live.into_iter().next() else {
        if !places.iter().any(|p| p.installed || p.cli.is_some()) {
            return Err(GatewayError::Harness(
                "未在本机找到 WorkBuddy，请先安装并登录 WorkBuddy 桌面端".into(),
            ));
        }
        let found = places.iter().find(|p| p.installed || p.cli.is_some());
        let label = found.map(|p| p.label).unwrap_or("WorkBuddy");
        return Err(GatewayError::Harness(sidecar_unavailable_detail(
            label,
            app_process_running(),
        )));
    };
    if place.cli.is_none() {
        return Err(GatewayError::Harness(format!(
            "{}已运行，但未能定位其内置 CLI（可在模型配置的“程序路径”中指定 WorkBuddy 安装目录）",
            place.label
        )));
    }
    if place.node.is_none() {
        return Err(GatewayError::Harness(format!(
            "{}已运行，但未找到可用的 Node 运行时（请先在 WorkBuddy 中正常使用一次以完成运行时初始化）",
            place.label
        )));
    }
    Ok(place)
}

fn random_hex_secret() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let a = sha1_hex(format!("examops-wb-{pid}-{nanos}-{seq}").as_bytes());
    let b = sha1_hex(format!("{seq}-{nanos}-salt-{pid}").as_bytes());
    format!("{a}{}", &b[..24])
}

fn new_session_id() -> String {
    let hex = random_hex_secret();
    format!(
        "{}-{}-4{}-a{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn stream_workbuddy(
    http: &reqwest::Client,
    custom_path: Option<&str>,
    model_override: Option<&str>,
    prompt: &str,
    cwd: &Path,
    timeout_secs: u64,
    cancel: &CancellationToken,
    mut on_event: impl FnMut(StreamEvent<'_>),
) -> StreamOutcome {
    let started = Instant::now();
    let finish = |mut completion: Completion, error: Option<GatewayError>| {
        completion.elapsed_ms = started.elapsed().as_millis() as u64;
        StreamOutcome { completion, error }
    };

    let place = match find_live_workbuddy(custom_path, cancel).await {
        Ok(p) => p,
        Err(e) => return finish(Completion::default(), Some(e)),
    };
    let control = place.control.clone().expect("live control");
    let cli = place.cli.clone().expect("live cli");
    let node = place.node.clone().expect("live node");

    let password = random_hex_secret();
    let session_id = new_session_id();

    let mut env_map: HashMap<String, String> = HashMap::new();
    let node_dir = node
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let sys_path = std::env::var("PATH")
        .or_else(|_| std::env::var("Path"))
        .unwrap_or_default();
    let sep = if cfg!(windows) { ";" } else { ":" };
    env_map.insert(
        "PATH".into(),
        if node_dir.is_empty() {
            sys_path
        } else {
            format!("{node_dir}{sep}{sys_path}")
        },
    );
    if let Some(home) = home_dir() {
        env_map.insert("HOME".into(), home.to_string_lossy().to_string());
    }
    #[cfg(windows)]
    {
        for key in [
            "SystemRoot",
            "SystemDrive",
            "WINDIR",
            "USERPROFILE",
            "USERNAME",
            "APPDATA",
            "LOCALAPPDATA",
            "TEMP",
            "TMP",
            "COMSPEC",
            "PATHEXT",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramData",
        ] {
            if let Ok(val) = std::env::var(key) {
                env_map.insert(key.into(), val);
            }
        }
    }
    let cfg_str = place.config_dir.to_string_lossy().to_string();
    env_map.insert("CODEBUDDY_FORCE_LITE_WB_BUNDLE".into(), "1".into());
    env_map.insert("CODEBUDDY_CONFIG_DIR".into(), cfg_str.clone());
    env_map.insert("WORKBUDDY_CONFIG_DIR".into(), cfg_str);
    env_map.insert("WORKBUDDY_DATA_FOLDER_NAME".into(), place.folder.into());
    env_map.insert("CODEBUDDY_HOST".into(), "workbuddy-desktop".into());
    if let Some(product) = &place.product {
        env_map.insert(
            "ACC_PRODUCT_CONFIG_PATH".into(),
            product.to_string_lossy().to_string(),
        );
    }
    if place.internal_env {
        env_map.insert("CODEBUDDY_INTERNET_ENVIRONMENT".into(), "internal".into());
    }
    env_map.insert("CODEBUDDY_GATEWAY_AUTH_MODE".into(), "password".into());
    env_map.insert("CODEBUDDY_GATEWAY_PASSWORD".into(), password.clone());
    env_map.insert("CODEBUDDY_GATEWAY_DISABLE_API_DOCS".into(), "1".into());
    env_map.insert("DISABLE_AUTOUPDATER".into(), "1".into());
    env_map.insert("CODEBUDDY_DISABLE_CRON".into(), "1".into());

    let mut args = vec![
        cli.to_string_lossy().to_string(),
        "--serve".to_string(),
        "--session-id".to_string(),
        session_id.clone(),
        "--permission-mode".to_string(),
        "dontAsk".to_string(),
    ];
    if let Some(model) = model_override {
        args.push("--model".to_string());
        args.push(model.to_string());
    }

    let create_params = json!({
        "sessionId": session_id,
        "command": node.to_string_lossy(),
        "args": args,
        "cwd": cwd.to_string_lossy(),
        "env": env_map,
        "port": 0,
    });

    let created = match sidecar_call(
        &control,
        "session.create",
        create_params,
        Duration::from_secs(45),
        cancel,
    )
    .await
    {
        Ok(v) => v,
        Err(msg) if msg == "cancelled" => {
            return finish(Completion::default(), Some(GatewayError::Cancelled))
        }
        Err(msg) => {
            return finish(
                Completion::default(),
                Some(GatewayError::Harness(format!(
                    "WorkBuddy 无法创建会话：{msg}"
                ))),
            )
        }
    };

    let runtime_id = created
        .get("runtimeId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let endpoint = created
        .get("acpEndpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let endpoint_re = Regex::new(r"^http://127\.0\.0\.1:\d{1,5}/api/v1/acp$").expect("endpoint re");

    let mut completion = Completion::default();
    let mut connection_id = String::new();
    let mut session_token = String::new();

    let run_result: Result<(), GatewayError> = async {
        if runtime_id.is_empty() || !endpoint_re.is_match(&endpoint) {
            return Err(GatewayError::Harness(
                "WorkBuddy 返回了无法识别的本地会话地址，请确认已登录并升级至兼容版本".into(),
            ));
        }

        let connect_fut = http
            .post(format!("{endpoint}/connect"))
            .bearer_auth(&password)
            .header("x-codebuddy-request", "1")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .send();
        let connect_res = tokio::select! {
            _ = cancel.cancelled() => return Err(GatewayError::Cancelled),
            r = tokio::time::timeout(Duration::from_secs(15), connect_fut) => {
                r.map_err(|_| GatewayError::Timeout)?.map_err(|e| GatewayError::Harness(format!("连接 WorkBuddy 会话失败：{e}")))?
            }
        };
        if !connect_res.status().is_success() {
            return Err(GatewayError::Harness(format!(
                "WorkBuddy 会话握手失败（HTTP {}），请确认 WorkBuddy 已登录账号",
                connect_res.status().as_u16()
            )));
        }
        let ids: Value = connect_res
            .json()
            .await
            .map_err(|e| GatewayError::Harness(format!("解析 WorkBuddy 会话握手失败：{e}")))?;
        connection_id = ids.get("connectionId").and_then(Value::as_str).unwrap_or("").to_string();
        session_token = ids.get("sessionToken").and_then(Value::as_str).unwrap_or("").to_string();
        if connection_id.is_empty() {
            return Err(GatewayError::Harness("WorkBuddy 未返回有效的连接标识".into()));
        }

        acp_call(
            http,
            &endpoint,
            &password,
            &connection_id,
            &session_token,
            "examops-1",
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": { "name": "examops", "version": env!("CARGO_PKG_VERSION") },
                "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false }
            }),
            timeout_secs,
            cancel,
            &mut completion,
            &mut on_event,
        )
        .await?;

        acp_call(
            http,
            &endpoint,
            &password,
            &connection_id,
            &session_token,
            "examops-2",
            "session/load",
            json!({ "sessionId": session_id, "cwd": cwd.to_string_lossy(), "mcpServers": [] }),
            timeout_secs,
            cancel,
            &mut completion,
            &mut on_event,
        )
        .await?;

        completion.text.clear();
        completion.reasoning.clear();

        let result = acp_call(
            http,
            &endpoint,
            &password,
            &connection_id,
            &session_token,
            "examops-3",
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": prompt }] }),
            timeout_secs,
            cancel,
            &mut completion,
            &mut on_event,
        )
        .await?;

        if let Some(stop) = result.get("stopReason").and_then(Value::as_str) {
            completion.finish_reason = Some(stop.to_string());
        }
        if completion.text.is_empty() && completion.reasoning.is_empty() {
            return Err(GatewayError::InvalidResponse("WorkBuddy 未返回任何回答内容".into()));
        }
        Ok(())
    }
    .await;

    // Always clean up the background session in WorkBuddy, even on timeout or cancellation.
    let cleanup_cancel = CancellationToken::new();
    if !endpoint.is_empty() && !connection_id.is_empty() {
        let mut req = http
            .delete(&endpoint)
            .bearer_auth(&password)
            .header("x-codebuddy-request", "1")
            .header("acp-connection-id", &connection_id)
            .timeout(Duration::from_millis(1500));
        if !session_token.is_empty() {
            req = req.header("acp-session-token", &session_token);
        }
        let _ = req.send().await;
    }
    let mut kill_params = json!({ "sessionId": session_id });
    if !runtime_id.is_empty() {
        kill_params["expectedRuntimeId"] = json!(runtime_id);
    }
    let _ = sidecar_call(
        &control,
        "session.kill",
        kill_params,
        Duration::from_millis(2500),
        &cleanup_cancel,
    )
    .await;

    match run_result {
        Ok(()) => finish(completion, None),
        Err(err) => finish(completion, Some(err)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn acp_call(
    http: &reqwest::Client,
    endpoint: &str,
    password: &str,
    connection_id: &str,
    session_token: &str,
    req_id: &str,
    method: &str,
    params: Value,
    timeout_secs: u64,
    cancel: &CancellationToken,
    completion: &mut Completion,
    on_event: &mut impl FnMut(StreamEvent<'_>),
) -> Result<Value, GatewayError> {
    let mut req = http
        .post(endpoint)
        .bearer_auth(password)
        .header("x-codebuddy-request", "1")
        .header("acp-connection-id", connection_id)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .json(&json!({ "jsonrpc": "2.0", "id": req_id, "method": method, "params": params }));
    if !session_token.is_empty() {
        req = req.header("acp-session-token", session_token);
    }

    let idle = Duration::from_secs(timeout_secs.clamp(10, 900));
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(GatewayError::Cancelled),
        res = tokio::time::timeout(idle, req.send()) => {
            res.map_err(|_| GatewayError::Timeout)?.map_err(|e| GatewayError::Harness(format!("请求 WorkBuddy 会话失败：{e}")))?
        }
    };
    if !response.status().is_success() {
        return Err(GatewayError::Harness(format!(
            "WorkBuddy 会话拒绝了 {method}（HTTP {}）",
            response.status().as_u16()
        )));
    }
    let is_sse = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/event-stream"))
        .unwrap_or(false);

    let finish_frame = |frame: Value| -> Result<Value, GatewayError> {
        if let Some(err) = frame.get("error").filter(|e| !e.is_null()) {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            return Err(GatewayError::Harness(format!("WorkBuddy 执行失败：{msg}")));
        }
        Ok(frame.get("result").cloned().unwrap_or(Value::Null))
    };

    if !is_sse {
        let frame: Value = response
            .json()
            .await
            .map_err(|e| GatewayError::Harness(format!("WorkBuddy 返回了无效 JSON：{e}")))?;
        return finish_frame(frame);
    }

    let mut bytes = response.bytes_stream();
    let mut buffer = String::new();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(GatewayError::Cancelled),
            next = tokio::time::timeout(idle, bytes.next()) => next,
        };
        let chunk = match next {
            Err(_) => return Err(GatewayError::Timeout),
            Ok(None) => break,
            Ok(Some(Err(e))) => {
                return Err(if completion.text.is_empty() {
                    GatewayError::Harness(format!("读取 WorkBuddy 流失败：{e}"))
                } else {
                    GatewayError::Interrupted(e.to_string())
                });
            }
            Ok(Some(Ok(b))) => b,
        };
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(at) = buffer.find('\n') {
            let line = buffer[..at].trim().to_string();
            buffer.drain(..=at);
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let Ok(frame) = serde_json::from_str::<Value>(data.trim()) else {
                continue;
            };
            if frame.get("id").and_then(Value::as_str) == Some(req_id)
                && frame.get("method").is_none()
            {
                return finish_frame(frame);
            }
            if let Some(update) = frame.pointer("/params/update") {
                let kind = update
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if kind == "agent_message_chunk" {
                    if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            on_event(StreamEvent::Text(text));
                            completion.text.push_str(text);
                        }
                    }
                } else if kind == "agent_thought_chunk" {
                    if let Some(thought) = update.pointer("/content/text").and_then(Value::as_str) {
                        if !thought.is_empty() {
                            on_event(StreamEvent::Reasoning(thought));
                            completion.reasoning.push_str(thought);
                        }
                    }
                }
            }
            // Never block on an unexpected permission request in headless Q&A mode.
            if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                if let Some(perm_id) = frame.get("id").cloned() {
                    let reject_opt = frame
                        .pointer("/params/options")
                        .and_then(Value::as_array)
                        .and_then(|opts| {
                            opts.iter().find(|o| {
                                o.get("kind")
                                    .and_then(Value::as_str)
                                    .map(|k| k.starts_with("reject"))
                                    .unwrap_or(false)
                            })
                        })
                        .and_then(|o| o.get("optionId"))
                        .and_then(Value::as_str);
                    let outcome = match reject_opt {
                        Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                        None => json!({ "outcome": "cancelled" }),
                    };
                    let mut reply = http
                        .post(endpoint)
                        .bearer_auth(password)
                        .header("x-codebuddy-request", "1")
                        .header("acp-connection-id", connection_id)
                        .json(&json!({ "jsonrpc": "2.0", "id": perm_id, "result": { "outcome": outcome } }));
                    if !session_token.is_empty() {
                        reply = reply.header("acp-session-token", session_token);
                    }
                    let _ = reply.send().await;
                }
            }
        }
    }
    Err(if completion.text.is_empty() {
        GatewayError::Harness(format!("WorkBuddy 会话在 {method} 完成前关闭了连接"))
    } else {
        GatewayError::Interrupted("WorkBuddy 流提前结束".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_install_root(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "examops-workbuddy-discovery-{}-{}-{label}",
            std::process::id(),
            nonce
        ));
        std::fs::create_dir_all(&root).expect("create test install root");
        root
    }

    fn write_versioned_cli(root: &Path, version: &str) -> PathBuf {
        let cli = root
            .join("versions")
            .join(version)
            .join("resources")
            .join("app.asar.unpacked")
            .join("cli")
            .join("bin")
            .join("codebuddy");
        std::fs::create_dir_all(cli.parent().expect("cli parent")).expect("create cli directory");
        std::fs::write(&cli, b"test").expect("write test cli");
        cli
    }

    #[test]
    fn discovers_versioned_desktop_install() {
        let root = test_install_root("versioned");
        let expected = write_versioned_cli(&root, "5.12.3");
        assert_eq!(cli_inside_root(&root), Some(expected));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn custom_launcher_path_finds_versioned_cli() {
        let root = test_install_root("custom-launcher");
        let expected = write_versioned_cli(&root, "5.12.3");
        let launcher = root.join(if cfg!(windows) {
            "WorkBuddy.exe"
        } else {
            "WorkBuddy"
        });
        std::fs::write(&launcher, b"test").expect("write test launcher");
        assert_eq!(
            resolve_custom_cli(&launcher.to_string_lossy()),
            Some(expected)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unavailable_message_does_not_suggest_obsolete_wakeup() {
        let detail = sidecar_unavailable_detail("WorkBuddy（国内版）", true);
        assert!(detail.contains("外置 ACP 控制服务"));
        assert!(!detail.contains("发起一次对话"));
    }

    #[test]
    fn sha1_matches_rfc3174_and_workbuddy_scopes() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            &sha1_hex(r"C:\Users\Yuki Wong\.workbuddy".as_bytes())[..12],
            "243f88845bfb"
        );
    }
}
