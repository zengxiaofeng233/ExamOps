//! Local AI Harness discovery, prompt packaging, and streaming execution.
//!
//! Connects ExamOps directly to locally installed coding/agent harnesses
//! (Antigravity, WorkBuddy, Codex, Claude Code, DeepSeek Harness, OpenCode,
//! Kimi Code, or a custom CLI command) so students can study using their
//! existing desktop/CLI sign-in without paying separate API token bills.

use super::client::{ChatMessage, ChatOptions, Completion, StreamEvent, StreamOutcome};
use super::error::GatewayError;
use super::profiles::{HarnessKind, ResolvedProfile};
use super::workbuddy;
use super::workbuddy_cli;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use std::sync::OnceLock;

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
#[cfg(windows)]
static STORE_CODEX_CACHE: OnceLock<Option<PathBuf>> = OnceLock::new();

#[derive(Debug, Clone, Serialize)]
pub struct HarnessStatus {
    pub id: String,
    pub label: String,
    pub description: String,
    /// Installed / binary found on this machine.
    pub available: bool,
    /// Ready to answer right now (e.g. for WorkBuddy, the desktop app & sidecar are open).
    pub ready: bool,
    pub binary_path: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedCli {
    pub bin: PathBuf,
    pub prefix_args: Vec<String>,
    pub env: HashMap<String, String>,
}

/// Self-cleaning temporary workspace for a single harness invocation.
struct TempRunDir {
    path: PathBuf,
}

impl TempRunDir {
    fn create() -> Result<Self, GatewayError> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("examops-harness-{pid}-{seq}"));
        std::fs::create_dir_all(&path)
            .map_err(|e| GatewayError::Harness(format!("无法创建临时运行目录：{e}")))?;
        Ok(TempRunDir { path })
    }
}

impl Drop for TempRunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn home_dir() -> Option<PathBuf> {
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

pub(crate) fn path_dirs() -> Vec<PathBuf> {
    let raw = std::env::var_os("PATH")
        .or_else(|| std::env::var_os("Path"))
        .unwrap_or_default();
    std::env::split_paths(&raw)
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

/// npm and other package-manager shims are often installed in directories that
/// are absent from the PATH inherited by a desktop application (especially when
/// ExamOps is launched from Explorer rather than a terminal).
pub(crate) fn package_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = path_dirs();
    for key in [
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
    ] {
        if let Some(base) = std::env::var_os(key).map(PathBuf::from) {
            for suffix in ["npm", "nodejs", "node"] {
                dirs.push(base.join(suffix));
            }
        }
    }
    if let Some(home) = home_dir() {
        for suffix in [".npm-global/bin", ".bun/bin", ".local/bin", "scoop/shims"] {
            dirs.push(home.join(suffix));
        }
    }
    dirs.into_iter().fold(Vec::new(), |mut unique, dir| {
        if !unique.contains(&dir) {
            unique.push(dir);
        }
        unique
    })
}

/// Microsoft Store packages live in versioned, access-restricted directories.
/// Enumerating by package prefix avoids relying on desktop PATH aliases.
#[cfg(windows)]
fn windows_apps_roots() -> Vec<PathBuf> {
    let Some(base) = std::env::var_os("ProgramFiles").map(PathBuf::from) else {
        return Vec::new();
    };
    let root = base.join("WindowsApps");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    entries.flatten().map(|entry| entry.path()).collect()
}

#[cfg(windows)]
fn npm_package_cli(dir: &Path, package: &str, bin_key: &str) -> Option<ResolvedCli> {
    let pkg = dir.join("node_modules").join(package);
    for candidate in [
        pkg.join("bin").join(format!("{bin_key}.exe")),
        pkg.join(format!("{bin_key}.exe")),
    ] {
        if candidate.is_file() {
            return Some(ResolvedCli {
                bin: candidate,
                prefix_args: Vec::new(),
                env: HashMap::new(),
            });
        }
    }
    if let Some(cli) = resolve_npm_node_bin(&pkg, bin_key) {
        return Some(cli);
    }
    let Ok(entries) = std::fs::read_dir(pkg.join("node_modules")) else {
        return None;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(&format!("{bin_key}-win32-"))
            && !name.starts_with(&format!("{bin_key}-windows-"))
        {
            continue;
        }
        for candidate in [
            entry.path().join(format!("{bin_key}.exe")),
            entry.path().join("bin").join(format!("{bin_key}.exe")),
        ] {
            if candidate.is_file() {
                return Some(ResolvedCli {
                    bin: candidate,
                    prefix_args: Vec::new(),
                    env: HashMap::new(),
                });
            }
        }
    }
    None
}

pub fn find_on_path(binary_name: &str) -> Option<PathBuf> {
    path_dirs().into_iter().map(|d| d.join(binary_name)).find(|p| p.is_file())
}

fn description_of(kind: HarnessKind) -> &'static str {
    match kind {
        HarnessKind::Antigravity => {
            "使用本机 Antigravity CLI（agy）已登录的 Google 账号免费/免 API 调用"
        }
        HarnessKind::Workbuddy => {
            "连接正在运行的腾讯 WorkBuddy / WorkBuddy AI 桌面端，复用桌面登录态（旧版兼容）"
        }
        HarnessKind::WorkbuddyCli => "通过官方 ACP 协议调用独立 WorkBuddy Code CLI，无需启动桌面端",
        HarnessKind::Codex => "使用本机 OpenAI Codex（ChatGPT 订阅或本机配置）直接回答问题",
        HarnessKind::Claude => "使用本机 Claude Code CLI（Claude Pro / Max 订阅）回答问题",
        HarnessKind::Dsh => "连接本机 DeepSeek Harness 桌面端无头会话",
        HarnessKind::Opencode => "使用本机 OpenCode CLI 已配置的模型回答问题",
        HarnessKind::Kimi => "使用本机 Kimi Code CLI 回答问题",
        HarnessKind::Custom => "运行任意自定义命令行程序（通过标准输入传入提示词，读取标准输出）",
    }
}

/// Probes all supported local harnesses so the UI can show one-click connection cards.
pub async fn detect_all() -> Vec<HarnessStatus> {
    let mut out = Vec::with_capacity(HarnessKind::ALL.len());
    for &kind in HarnessKind::ALL {
        match kind {
            HarnessKind::Workbuddy => {
                let wb = workbuddy::probe(None).await;
                out.push(HarnessStatus {
                    id: kind.id().into(),
                    label: kind.label().into(),
                    description: description_of(kind).into(),
                    available: wb.installed,
                    ready: wb.ready,
                    binary_path: wb.binary_path,
                    detail: wb.detail,
                });
            }
            HarnessKind::Custom => {
                out.push(HarnessStatus {
                    id: kind.id().into(),
                    label: kind.label().into(),
                    description: description_of(kind).into(),
                    available: true,
                    ready: true,
                    binary_path: None,
                    detail: "可填写任意接受标准输入的本地 CLI 命令".into(),
                });
            }
            other => match discover_cli(other, None) {
                Ok(cli) => {
                    let display = cli.bin.to_string_lossy().to_string();
                    out.push(HarnessStatus {
                        id: other.id().into(),
                        label: other.label().into(),
                        description: description_of(other).into(),
                        available: true,
                        ready: true,
                        binary_path: Some(display.clone()),
                        detail: format!("已检测到：{display}"),
                    });
                }
                Err(msg) => {
                    out.push(HarnessStatus {
                        id: other.id().into(),
                        label: other.label().into(),
                        description: description_of(other).into(),
                        available: false,
                        ready: false,
                        binary_path: None,
                        detail: msg,
                    });
                }
            },
        }
    }
    out
}

pub fn discover_cli(kind: HarnessKind, custom: Option<&str>) -> Result<ResolvedCli, String> {
    if let Some(raw) = custom.map(str::trim).filter(|s| !s.is_empty()) {
        if kind == HarnessKind::Custom {
            return parse_custom_command(raw);
        }
        let direct = PathBuf::from(raw.trim_matches('"'));
        if kind == HarnessKind::WorkbuddyCli {
            return workbuddy_cli::resolve_path(&direct);
        }
        if direct.is_file() {
            if kind == HarnessKind::Dsh
                && direct.file_name().and_then(|n| n.to_str()) == Some("DeepSeek Harness.exe")
            {
                if let Some(parent) = direct.parent() {
                    if let Some(dsh) = dsh_from_app_dir(parent) {
                        return Ok(dsh);
                    }
                }
            }
            return Ok(ResolvedCli {
                bin: direct,
                prefix_args: Vec::new(),
                env: HashMap::new(),
            });
        }
        return Err(format!("指定的 {} 程序路径不存在：{raw}", kind.label()));
    }

    match kind {
        HarnessKind::Antigravity => find_antigravity().ok_or_else(|| {
            "未检测到 Antigravity CLI（agy），请先安装 agy 并完成登录，或手动填写 agy 路径".into()
        }),
        HarnessKind::Codex => find_codex().ok_or_else(|| {
            "未检测到 Codex。请运行 `npm install -g @openai/codex`，再运行 `codex login`；也可安装 Codex 桌面版".into()
        }),
        HarnessKind::Claude => find_claude().ok_or_else(|| {
            "未检测到 Claude Code。请运行 `npm install -g @anthropic-ai/claude-code`，再运行 `claude` 完成登录".into()
        }),
        HarnessKind::Dsh => find_dsh().ok_or_else(|| {
            "未检测到 DeepSeek Harness，请先安装 DeepSeek Harness 桌面端".into()
        }),
        HarnessKind::Opencode => find_opencode().ok_or_else(|| {
            "未检测到 OpenCode。请运行 `npm install -g opencode-ai`，再运行 `opencode auth login` 或配置模型服务商".into()
        }),
        HarnessKind::Kimi => find_kimi().ok_or_else(|| {
            "未检测到 Kimi Code（kimi），请先安装 Kimi Code CLI".into()
        }),
        HarnessKind::Custom => Err("自定义命令 Harness 请填写启动命令".into()),
        HarnessKind::Workbuddy => Err("WorkBuddy 通过桌面控制通道连接".into()),
        HarnessKind::WorkbuddyCli => workbuddy_cli::discover(custom),
    }
}

fn find_antigravity() -> Option<ResolvedCli> {
    let mut candidates = Vec::new();
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            candidates.push(local.join("agy").join("bin").join("agy.exe"));
        }
        if let Some(home) = home_dir() {
            candidates.push(home.join(".local").join("bin").join("agy.exe"));
        }
        for dir in path_dirs() {
            candidates.push(dir.join("agy.exe"));
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = home_dir() {
            candidates.push(home.join(".local").join("bin").join("agy"));
        }
        for dir in path_dirs() {
            candidates.push(dir.join("agy"));
        }
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .map(|bin| ResolvedCli { bin, prefix_args: Vec::new(), env: HashMap::new() })
}

fn find_codex() -> Option<ResolvedCli> {
    #[cfg(windows)]
    {
        let dirs = package_bin_dirs();
        for dir in &dirs {
            let exe = dir.join("codex.exe");
            if exe.is_file() {
                return Some(ResolvedCli {
                    bin: exe,
                    prefix_args: Vec::new(),
                    env: HashMap::new(),
                });
            }
        }
        // The desktop app downloads a versioned native CLI into LocalAppData.
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            let bin_root = local.join("OpenAI").join("Codex").join("bin");
            if let Ok(entries) = std::fs::read_dir(&bin_root) {
                let mut versions: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
                versions.sort();
                for version in versions.into_iter().rev() {
                    let exe = version.join("codex.exe");
                    if exe.is_file() {
                        return Some(ResolvedCli {
                            bin: exe,
                            prefix_args: Vec::new(),
                            env: HashMap::new(),
                        });
                    }
                }
            }
        }
        // Microsoft Store / desktop package (OpenAI.Codex_<version>_x64__...).
        let mut store_roots = windows_apps_roots();
        store_roots.sort();
        for root in store_roots.into_iter().rev() {
            if !root
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("OpenAI.Codex_"))
            {
                continue;
            }
            let exe = root.join("app").join("resources").join("codex.exe");
            if exe.is_file() {
                return Some(ResolvedCli {
                    bin: exe,
                    prefix_args: Vec::new(),
                    env: HashMap::new(),
                });
            }
        }
        // npm global @openai/codex vendor binary
        for dir in &dirs {
            if let Some(cli) = npm_package_cli(dir, "@openai/codex", "codex") {
                return Some(cli);
            }
            if !dir.join("codex.cmd").is_file() {
                continue;
            }
            for scope in [
                dir.join("node_modules")
                    .join("@openai")
                    .join("codex")
                    .join("node_modules")
                    .join("@openai"),
                dir.join("node_modules").join("@openai"),
            ] {
                let Ok(entries) = std::fs::read_dir(&scope) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.starts_with("codex-win32-") {
                        continue;
                    }
                    let Ok(targets) = std::fs::read_dir(entry.path().join("vendor")) else {
                        continue;
                    };
                    for target in targets.flatten() {
                        let exe = target.path().join("bin").join("codex.exe");
                        if exe.is_file() {
                            return Some(ResolvedCli {
                                bin: exe,
                                prefix_args: Vec::new(),
                                env: HashMap::new(),
                            });
                        }
                    }
                }
            }
        }
        // ~/.codex/config.toml path hint for Microsoft Store Codex
        let codex_home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".codex")));
        if let Some(cfg_dir) = codex_home {
            if let Ok(raw) = std::fs::read_to_string(cfg_dir.join("config.toml")) {
                let normalized = raw.replace("\\\\", "\\");
                if let Ok(re) = Regex::new(
                    r"[A-Za-z]:\\[^'\x22\r\n]*?\\OpenAI\.Codex_[^\\'\x22\r\n]+\\app\\resources\\",
                ) {
                    if let Some(m) = re.find(&normalized) {
                        let exe = PathBuf::from(m.as_str()).join("codex.exe");
                        if exe.is_file() {
                            return Some(ResolvedCli {
                                bin: exe,
                                prefix_args: Vec::new(),
                                env: HashMap::new(),
                            });
                        }
                    }
                }
            }
        }
        // Microsoft Store AppxPackage lookup (cached so repeated probes are instant)
        let store = STORE_CODEX_CACHE.get_or_init(|| {
            let mut cmd = std::process::Command::new("powershell.exe");
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-AppxPackage OpenAI.Codex | Sort-Object Version | Select-Object -Last 1).InstallLocation",
            ])
            .creation_flags(CREATE_NO_WINDOW);
            let out = cmd.output().ok()?;
            if !out.status.success() {
                return None;
            }
            let root = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .rfind(|l| !l.is_empty())?
                .to_string();
            let exe = PathBuf::from(root).join("app").join("resources").join("codex.exe");
            exe.is_file().then_some(exe)
        });
        if let Some(exe) = store {
            return Some(ResolvedCli {
                bin: exe.clone(),
                prefix_args: Vec::new(),
                env: HashMap::new(),
            });
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Some(bin) = find_on_path("codex") {
            return Some(ResolvedCli {
                bin,
                prefix_args: Vec::new(),
                env: HashMap::new(),
            });
        }
        #[cfg(target_os = "macos")]
        if let Some(home) = home_dir() {
            for root in [PathBuf::from("/Applications"), home.join("Applications")] {
                for app in ["ChatGPT.app", "Codex.app"] {
                    let res = root.join(app).join("Contents").join("Resources");
                    for rel in [
                        res.join("codex-cli").join("bin").join("codex"),
                        res.join("codex"),
                    ] {
                        if rel.is_file() {
                            return Some(ResolvedCli {
                                bin: rel,
                                prefix_args: Vec::new(),
                                env: HashMap::new(),
                            });
                        }
                    }
                }
            }
        }
        None
    }
}

fn find_claude() -> Option<ResolvedCli> {
    #[cfg(windows)]
    {
        if let Some(home) = home_dir() {
            let native = home.join(".local").join("bin").join("claude.exe");
            if native.is_file() {
                return Some(ResolvedCli {
                    bin: native,
                    prefix_args: Vec::new(),
                    env: HashMap::new(),
                });
            }
        }
        let dirs = package_bin_dirs();
        for dir in &dirs {
            if let Some(cli) = npm_package_cli(dir, "@anthropic-ai/claude-code", "claude") {
                return Some(cli);
            }
            let s = dir.to_string_lossy().to_ascii_lowercase();
            if s.ends_with("\\windowsapps") || s.ends_with("\\windowsapps\\") {
                continue;
            }
            let exe = dir.join("claude.exe");
            if exe.is_file() {
                return Some(ResolvedCli {
                    bin: exe,
                    prefix_args: Vec::new(),
                    env: HashMap::new(),
                });
            }
        }
        for dir in &dirs {
            if !dir.join("claude.cmd").is_file() {
                continue;
            }
            let main_pkg = dir
                .join("node_modules")
                .join("@anthropic-ai")
                .join("claude-code");
            for candidate in [
                main_pkg.join("bin").join("claude.exe"),
                main_pkg.join("claude.exe"),
            ] {
                if candidate.is_file() {
                    return Some(ResolvedCli {
                        bin: candidate,
                        prefix_args: Vec::new(),
                        env: HashMap::new(),
                    });
                }
            }
            for scope in [
                main_pkg.join("node_modules").join("@anthropic-ai"),
                dir.join("node_modules").join("@anthropic-ai"),
            ] {
                let Ok(entries) = std::fs::read_dir(&scope) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if !entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("claude-code-win32-")
                    {
                        continue;
                    }
                    for candidate in [
                        entry.path().join("claude.exe"),
                        entry.path().join("bin").join("claude.exe"),
                    ] {
                        if candidate.is_file() {
                            return Some(ResolvedCli {
                                bin: candidate,
                                prefix_args: Vec::new(),
                                env: HashMap::new(),
                            });
                        }
                    }
                }
            }
            if let Some(js) = resolve_npm_node_bin(&main_pkg, "claude") {
                return Some(js);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = home_dir() {
            let local = home.join(".local").join("bin").join("claude");
            if local.is_file() {
                return Some(ResolvedCli {
                    bin: local,
                    prefix_args: Vec::new(),
                    env: HashMap::new(),
                });
            }
        }
        find_on_path("claude").map(|bin| ResolvedCli {
            bin,
            prefix_args: Vec::new(),
            env: HashMap::new(),
        })
    }
}

fn dsh_from_app_dir(dir: &Path) -> Option<ResolvedCli> {
    #[cfg(windows)]
    let (bin, resources) = (dir.join("DeepSeek Harness.exe"), dir.join("resources"));
    #[cfg(not(windows))]
    let (bin, resources) = (
        dir.join("Contents").join("MacOS").join("DeepSeek Harness"),
        dir.join("Contents").join("Resources"),
    );
    if !bin.is_file() || !resources.join("app.asar").exists() {
        return None;
    }
    let cli_js = resources
        .join("app.asar")
        .join("dsh")
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh-desktop-host")
        .join("lib")
        .join("cli.js");
    let mut env = HashMap::new();
    env.insert("ELECTRON_RUN_AS_NODE".into(), "1".into());
    Some(ResolvedCli {
        bin,
        prefix_args: vec!["--expose-internals".into(), cli_js.to_string_lossy().into()],
        env,
    })
}

fn find_dsh() -> Option<ResolvedCli> {
    #[cfg(windows)]
    {
        let keys = [
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\1bf39983-50d0-5fe0-9ef4-cece76f67c5e",
            r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\1bf39983-50d0-5fe0-9ef4-cece76f67c5e",
            r"HKLM\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\1bf39983-50d0-5fe0-9ef4-cece76f67c5e",
            r"HKCU\Software\1bf39983-50d0-5fe0-9ef4-cece76f67c5e",
        ];
        let mut dirs = Vec::new();
        for key in keys {
            let mut cmd = std::process::Command::new("reg");
            cmd.args(["query", key, "/v", "InstallLocation"]).creation_flags(CREATE_NO_WINDOW);
            if let Ok(out) = cmd.output() {
                if out.status.success() {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    for line in stdout.lines() {
                        if let Some(pos) = line.find("REG_") {
                            if let Some(val) = line[pos..].split_whitespace().skip(1).collect::<Vec<_>>().join(" ").into() {
                                if !val.is_empty() {
                                    dirs.push(PathBuf::from(val));
                                }
                            }
                        }
                    }
                }
            }
        }
        for p in path_dirs() {
            if p.join("dsh.cmd").is_file() {
                // <app>\resources\runtime\cli\bin -> <app>
                if let Some(app_dir) = p.parent().and_then(|a| a.parent()).and_then(|b| b.parent()).and_then(|c| c.parent()) {
                    dirs.push(app_dir.to_path_buf());
                }
            }
        }
        for env_key in ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(env_key).map(PathBuf::from) {
                dirs.push(base.join("Programs").join("DeepSeek Harness"));
                dirs.push(base.join("DeepSeek Harness"));
            }
        }
        for dir in dirs {
            if let Some(found) = dsh_from_app_dir(&dir) {
                return Some(found);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = home_dir() {
            for dir in [PathBuf::from("/Applications/DeepSeek Harness.app"), home.join("Applications/DeepSeek Harness.app")] {
                if let Some(found) = dsh_from_app_dir(&dir) {
                    return Some(found);
                }
            }
        }
        find_on_path("dsh").map(|bin| ResolvedCli { bin, prefix_args: Vec::new(), env: HashMap::new() })
    }
}

fn find_opencode() -> Option<ResolvedCli> {
    #[cfg(windows)]
    {
        let dirs = package_bin_dirs();
        for dir in &dirs {
            let exe = dir.join("opencode.exe");
            if exe.is_file() {
                return Some(ResolvedCli {
                    bin: exe,
                    prefix_args: Vec::new(),
                    env: HashMap::new(),
                });
            }
        }
        if let Some(home) = home_dir() {
            let exe = home.join(".opencode").join("bin").join("opencode.exe");
            if exe.is_file() {
                return Some(ResolvedCli {
                    bin: exe,
                    prefix_args: Vec::new(),
                    env: HashMap::new(),
                });
            }
        }
        // OpenCode Desktop ships its full headless CLI under resources/.
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            for exe in [
                local
                    .join("Programs")
                    .join("@opencodedesktop")
                    .join("resources")
                    .join("opencode-cli.exe"),
                local.join("opencode").join("bin").join("opencode.exe"),
            ] {
                if exe.is_file() {
                    return Some(ResolvedCli {
                        bin: exe,
                        prefix_args: Vec::new(),
                        env: HashMap::new(),
                    });
                }
            }
        }
        for dir in &dirs {
            if let Some(cli) = npm_package_cli(dir, "opencode-ai", "opencode") {
                return Some(cli);
            }
            if !dir.join("opencode.cmd").is_file() {
                continue;
            }
            let pkg = dir.join("node_modules").join("opencode-ai");
            let direct = pkg.join("bin").join("opencode.exe");
            if direct.is_file() {
                return Some(ResolvedCli {
                    bin: direct,
                    prefix_args: Vec::new(),
                    env: HashMap::new(),
                });
            }
            for scope in [pkg.join("node_modules"), dir.join("node_modules")] {
                let Ok(entries) = std::fs::read_dir(&scope) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("opencode-windows-")
                    {
                        let exe = entry.path().join("bin").join("opencode.exe");
                        if exe.is_file() {
                            return Some(ResolvedCli {
                                bin: exe,
                                prefix_args: Vec::new(),
                                env: HashMap::new(),
                            });
                        }
                    }
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Some(bin) = find_on_path("opencode") {
            return Some(ResolvedCli {
                bin,
                prefix_args: Vec::new(),
                env: HashMap::new(),
            });
        }
        home_dir()
            .map(|h| h.join(".opencode").join("bin").join("opencode"))
            .filter(|p| p.is_file())
            .map(|bin| ResolvedCli {
                bin,
                prefix_args: Vec::new(),
                env: HashMap::new(),
            })
    }
}

fn find_kimi() -> Option<ResolvedCli> {
    #[cfg(windows)]
    {
        if let Some(home) = home_dir() {
            let exe = home.join(".kimi-code").join("bin").join("kimi.exe");
            if exe.is_file() {
                return Some(ResolvedCli { bin: exe, prefix_args: Vec::new(), env: HashMap::new() });
            }
        }
        let dirs = path_dirs();
        for dir in &dirs {
            let exe = dir.join("kimi.exe");
            if exe.is_file() {
                return Some(ResolvedCli { bin: exe, prefix_args: Vec::new(), env: HashMap::new() });
            }
        }
        for dir in &dirs {
            if !dir.join("kimi.cmd").is_file() {
                continue;
            }
            let pkg = dir.join("node_modules").join("@moonshot-ai").join("kimi-code");
            if let Some(js) = resolve_npm_node_bin(&pkg, "kimi") {
                return Some(js);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = home_dir() {
            let exe = home.join(".kimi-code").join("bin").join("kimi");
            if exe.is_file() {
                return Some(ResolvedCli { bin: exe, prefix_args: Vec::new(), env: HashMap::new() });
            }
        }
        find_on_path("kimi").map(|bin| ResolvedCli { bin, prefix_args: Vec::new(), env: HashMap::new() })
    }
}

#[cfg(windows)]
fn resolve_npm_node_bin(pkg_dir: &Path, bin_key: &str) -> Option<ResolvedCli> {
    let raw = std::fs::read_to_string(pkg_dir.join("package.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let rel = match val.get("bin")? {
        Value::String(s) => s.as_str(),
        Value::Object(map) => map.get(bin_key)?.as_str()?,
        _ => return None,
    };
    let script = pkg_dir.join(rel);
    if !script.is_file() {
        return None;
    }
    let node = find_on_path(if cfg!(windows) { "node.exe" } else { "node" })?;
    Some(ResolvedCli {
        bin: node,
        prefix_args: vec![script.to_string_lossy().into()],
        env: HashMap::new(),
    })
}

pub fn split_command_line(command: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if c == '\\' => {
                if let Some(&next) = chars.peek() {
                    if next == '"' || next == '\\' {
                        current.push(chars.next().unwrap());
                        continue;
                    }
                }
                current.push(c);
            }
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            None => current.push(c),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn parse_custom_command(raw: &str) -> Result<ResolvedCli, String> {
    let tokens = split_command_line(raw);
    let Some(first) = tokens.first() else {
        return Err("请填写有效的命令".into());
    };
    let direct = PathBuf::from(first);
    let bin = if direct.is_file() {
        direct
    } else if let Some(found) = find_on_path(first) {
        found
    } else if cfg!(windows) && !first.to_ascii_lowercase().ends_with(".exe") {
        find_on_path(&format!("{first}.exe")).unwrap_or(direct)
    } else {
        direct
    };
    Ok(ResolvedCli {
        bin,
        prefix_args: tokens[1..].to_vec(),
        env: HashMap::new(),
    })
}

fn write_dsh_patch(cwd: &Path) -> Result<String, GatewayError> {
    let desktop_patch = dsh_desktop_patch_contents().unwrap_or_default();
    let content = build_dsh_patch(&desktop_patch);
    let filename = "examops-dsh.yml";
    std::fs::write(cwd.join(filename), content)
        .map_err(|e| GatewayError::Harness(format!("写入 DeepSeek Harness 配置补丁失败：{e}")))?;
    Ok(filename.to_string())
}

fn dsh_desktop_patch_contents() -> Option<String> {
    let mut candidates = Vec::new();
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
        candidates.push(appdata.join("DeepSeek Harness").join("cordis.patch.yml"));
        candidates.push(appdata.join("com.deepseek.dsh").join("cordis.patch.yml"));
    }
    if let Some(home) = home_dir() {
        candidates.push(home.join(".dsh").join("cordis.patch.yml"));
        candidates.push(home.join(".config").join("DeepSeek Harness").join("cordis.patch.yml"));
    }
    candidates.into_iter().find_map(|p| std::fs::read_to_string(p).ok())
}

pub fn build_dsh_patch(desktop_patch: &str) -> String {
    let mut entries: Vec<Vec<String>> = Vec::new();
    let mut active = false;
    for line in desktop_patch.replace("\r\n", "\n").lines() {
        if line.starts_with("- ") {
            entries.push(vec![line.to_string()]);
            active = true;
        } else if active && (line.starts_with(' ') || line.starts_with('\t') || line.trim().is_empty()) {
            if let Some(last) = entries.last_mut() {
                last.push(line.to_string());
            }
        } else if !line.trim().is_empty() && !line.starts_with('#') {
            active = false;
        }
    }
    let id_re = Regex::new(r#"(?m)^(?:- |\s+)id:\s*["']?([\w-]+)"#).expect("id re");
    let copied: Vec<String> = entries
        .into_iter()
        .filter_map(|lines| {
            let block = lines.join("\n");
            let id = id_re.captures(&block).and_then(|c| c.get(1)).map(|m| m.as_str()).unwrap_or("");
            if id == "agent-default-model" || id.starts_with("llm-") {
                Some(block.trim_end().to_string())
            } else {
                None
            }
        })
        .collect();

    let mut out = vec![
        "# Generated by ExamOps for headless Q&A".to_string(),
        "- id: credentials\n  name: \"@deepseek-ai/dsh-credentials-local\"\n  disabled: false".to_string(),
        "- id: authorization\n  name: \"@deepseek-ai/dsh-authorization\"\n  disabled: false".to_string(),
        "- id: deepseek-account\n  name: \"@deepseek-ai/dsh-deepseek-account\"\n  disabled: false".to_string(),
    ];
    out.extend(copied);
    out.push(String::new());
    out.join("\n")
}

/// Decodes data-URL images (`data:image/png;base64,...`) into files inside `dir`.
fn materialize_images(dir: &Path, messages: &[ChatMessage]) -> Result<Vec<(usize, Vec<PathBuf>)>, GatewayError> {
    let mut per_msg = Vec::new();
    let mut counter = 0usize;
    for (idx, msg) in messages.iter().enumerate() {
        if msg.images.is_empty() {
            continue;
        }
        let mut files = Vec::new();
        for url in &msg.images {
            let Some((header, b64)) = url.split_once(";base64,") else {
                continue;
            };
            let ext = match header {
                "data:image/jpeg" | "data:image/jpg" => "jpg",
                "data:image/webp" => "webp",
                _ => "png",
            };
            let bytes = BASE64
                .decode(b64.trim())
                .map_err(|e| GatewayError::Harness(format!("解析附图数据失败：{e}")))?;
            counter += 1;
            let file_path = dir.join(format!("attached_image_{counter}.{ext}"));
            std::fs::write(&file_path, bytes)
                .map_err(|e| GatewayError::Harness(format!("写入临时附图失败：{e}")))?;
            files.push(file_path);
        }
        if !files.is_empty() {
            per_msg.push((idx, files));
        }
    }
    Ok(per_msg)
}

/// Combines system instructions, RAG course material, conversation history, and
/// the student's current prompt into one self-contained prompt for a local Harness.
pub fn build_prompt(
    messages: &[ChatMessage],
    options: &ChatOptions,
    image_map: &[(usize, Vec<PathBuf>)],
    native_images: bool,
) -> String {
    let mut sections = Vec::new();

    let mut preamble = String::from(
        "【ExamOps 调用说明】你当前作为学习工作台的 AI 助教引擎运行。所有课程资料、引用片段与历史对话均已完整附在下方提示词中；请不要浏览或修改工作目录，也不要执行任何终端命令，直接根据下方内容回答。",
    );
    if !image_map.is_empty() && !native_images {
        preamble.push_str("（若下方列出了附图文件路径，可直接读取对应图片文件以识别题目或手写答案。）");
    }
    if options.json {
        preamble.push_str("\n【输出格式要求】本次任务只允许输出纯 JSON 对象或数组，严禁输出任何多余解释文字。");
    }
    sections.push(preamble);

    let systems: Vec<&str> = messages
        .iter()
        .filter(|m| m.role == "system" && !m.content.trim().is_empty())
        .map(|m| m.content.as_str())
        .collect();
    if !systems.is_empty() {
        sections.push(format!("=== 系统规则与参考资料 ===\n{}", systems.join("\n\n")));
    }

    let non_system: Vec<(usize, &ChatMessage)> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role != "system")
        .collect();

    if non_system.len() > 1 {
        let mut hist = String::from("=== 历史对话 ===");
        for &(orig_idx, msg) in &non_system[..non_system.len() - 1] {
            let speaker = if msg.role == "user" { "学生" } else { "助教" };
            hist.push_str(&format!("\n\n【{speaker}】\n{}", msg.content));
            if !native_images {
                if let Some((_, files)) = image_map.iter().find(|(i, _)| *i == orig_idx) {
                    let names: Vec<_> = files.iter().map(|f| f.to_string_lossy().to_string()).collect();
                    hist.push_str(&format!("\n（附图文件：{}）", names.join("、")));
                }
            }
        }
        sections.push(hist);
    }

    if let Some(&(orig_idx, last)) = non_system.last() {
        let mut current = format!("=== 当前学生输入 ===\n{}", last.content);
        if !native_images {
            if let Some((_, files)) = image_map.iter().find(|(i, _)| *i == orig_idx) {
                let names: Vec<_> = files.iter().map(|f| f.to_string_lossy().to_string()).collect();
                current.push_str(&format!("\n\n【学生上传的附图文件（请读取识别）】\n{}", names.join("\n")));
            }
        }
        sections.push(current);
    }

    sections.join("\n\n")
}

/// Lists models from a harness when supported (e.g. `agy models`), else returns helpful hints.
pub async fn list_models(
    kind: HarnessKind,
    custom_path: Option<&str>,
    timeout_secs: u64,
) -> Result<Vec<String>, GatewayError> {
    match kind {
        HarnessKind::Antigravity => {
            let cli = discover_cli(kind, custom_path).map_err(GatewayError::Harness)?;
            let mut cmd = tokio::process::Command::new(&cli.bin);
            cmd.args(&cli.prefix_args).arg("models");
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            if let Ok(Ok(out)) =
                tokio::time::timeout(Duration::from_secs(timeout_secs.clamp(5, 30)), cmd.output())
                    .await
            {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    let mut models: Vec<String> = text
                        .lines()
                        .map(str::trim)
                        .filter(|l| {
                            !l.is_empty()
                                && !l.starts_with("Fetching")
                                && !l.starts_with("Available")
                        })
                        .filter_map(|l| l.split_whitespace().next())
                        .filter(|tok| {
                            tok.chars()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                        })
                        .map(str::to_string)
                        .collect();
                    if !models.is_empty() {
                        models.sort();
                        models.dedup();
                        return Ok(models);
                    }
                }
            }
            Ok(vec!["flash".into(), "pro".into(), "flash_lite".into()])
        }
        HarnessKind::Codex | HarnessKind::Claude => Ok(Vec::new()),
        HarnessKind::Opencode => {
            let cli = discover_cli(kind, custom_path).map_err(GatewayError::Harness)?;
            let mut cmd = tokio::process::Command::new(&cli.bin);
            cmd.args(&cli.prefix_args).args(["models"]).envs(&cli.env);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            if let Ok(Ok(out)) = tokio::time::timeout(
                Duration::from_secs(timeout_secs.clamp(5, 30)),
                cmd.output(),
            )
            .await
            {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    let models: Vec<String> = text
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty() && line.contains('/'))
                        .map(str::to_string)
                        .collect();
                    if !models.is_empty() {
                        return Ok(models);
                    }
                }
            }
            Ok(Vec::new())
        }
        _ => Ok(Vec::new()),
    }
}

fn kill_process_tree(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).spawn();
    }
}

pub async fn stream(
    http: &reqwest::Client,
    profile: &ResolvedProfile,
    kind: HarnessKind,
    messages: &[ChatMessage],
    options: &ChatOptions,
    cancel: &CancellationToken,
    mut on_event: impl FnMut(StreamEvent<'_>),
) -> StreamOutcome {
    let started = Instant::now();
    let finish = |mut completion: Completion, error: Option<GatewayError>| {
        completion.elapsed_ms = started.elapsed().as_millis() as u64;
        StreamOutcome { completion, error }
    };

    let temp_dir = match TempRunDir::create() {
        Ok(d) => d,
        Err(e) => return finish(Completion::default(), Some(e)),
    };
    let image_map = match materialize_images(&temp_dir.path, messages) {
        Ok(m) => m,
        Err(e) => return finish(Completion::default(), Some(e)),
    };
    let all_images: Vec<PathBuf> = image_map
        .iter()
        .flat_map(|(_, files)| files.clone())
        .collect();
    let custom_path = (!profile.endpoint.trim().is_empty()).then_some(profile.endpoint.as_str());
    let model_override = profile.model_override.as_deref();

    if kind == HarnessKind::WorkbuddyCli {
        let cli = match discover_cli(kind, custom_path) {
            Ok(cli) => cli,
            Err(msg) => return finish(Completion::default(), Some(GatewayError::Harness(msg))),
        };
        let prompt = build_prompt(messages, options, &image_map, false);
        return workbuddy_cli::stream(
            cli,
            model_override,
            &prompt,
            &temp_dir.path,
            profile.timeout_secs,
            cancel,
            on_event,
        )
        .await;
    }

    if kind == HarnessKind::Workbuddy {
        let prompt = build_prompt(messages, options, &image_map, false);
        return workbuddy::stream_workbuddy(
            http,
            custom_path,
            model_override,
            &prompt,
            &temp_dir.path,
            profile.timeout_secs,
            cancel,
            on_event,
        )
        .await;
    }

    let cli = match discover_cli(kind, custom_path) {
        Ok(c) => c,
        Err(msg) => return finish(Completion::default(), Some(GatewayError::Harness(msg))),
    };

    let native_images = kind == HarnessKind::Codex;
    let prompt = build_prompt(messages, options, &image_map, native_images);

    let mut args = cli.prefix_args.clone();
    let mut env_overrides = cli.env.clone();
    let mut stdin_payload: Option<String> = None;

    match kind {
        HarnessKind::Antigravity => {
            let settings = json!({
                "agentMode": "",
                "permissions": { "allow": [] }
            })
            .to_string();
            args.extend([
                "--input-format".into(),
                "stream-json".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--disable-slash-commands".into(),
                "--settings".into(),
                settings,
            ]);
            if let Some(m) = model_override {
                args.extend(["--model".into(), m.into()]);
            }
            if !all_images.is_empty() {
                args.extend(["--add-dir".into(), temp_dir.path.to_string_lossy().into()]);
            }
            stdin_payload = Some(format!(
                "{}\n",
                json!({ "event": "user", "message": { "content": prompt } })
            ));
        }
        HarnessKind::Codex => {
            args.extend([
                "exec".into(),
                "--skip-git-repo-check".into(),
                "--ephemeral".into(),
                "--json".into(),
                "-s".into(),
                "read-only".into(),
            ]);
            if let Some(m) = model_override {
                args.extend(["-m".into(), m.into()]);
            }
            for img in &all_images {
                args.extend(["-i".into(), img.to_string_lossy().into()]);
            }
            args.push("-".into());
            stdin_payload = Some(prompt);
        }
        HarnessKind::Claude => {
            args.extend([
                "-p".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--verbose".into(),
                "--include-partial-messages".into(),
            ]);
            if let Some(m) = model_override {
                args.extend(["--model".into(), m.into()]);
            }
            if all_images.is_empty() {
                // `--tools=` must stay a single argv item. With `--tools`, "",
                // Claude consumes the following prompt as the tool-list value.
                args.push("--tools=".into());
            } else {
                args.extend([
                    "--tools".into(),
                    "Read".into(),
                    "--add-dir".into(),
                    temp_dir.path.to_string_lossy().into(),
                ]);
            }
            stdin_payload = Some(prompt);
        }
        HarnessKind::Dsh => {
            let patch = match write_dsh_patch(&temp_dir.path) {
                Ok(p) => p,
                Err(e) => return finish(Completion::default(), Some(e)),
            };
            env_overrides.insert("DSH_PERMISSION_MODE".into(), "workspace-write".into());
            args.extend([
                "--profile".into(),
                "headless".into(),
                "--patch".into(),
                patch,
                "--json".into(),
                "-".into(),
            ]);
            stdin_payload = Some(prompt);
        }
        HarnessKind::Opencode => {
            args.extend(["run".into(), "--format".into(), "json".into()]);
            if let Some(m) = model_override {
                args.extend(["-m".into(), m.into()]);
            }
            stdin_payload = Some(prompt);
        }
        HarnessKind::Kimi => {
            args.extend(["--output-format".into(), "stream-json".into()]);
            if let Some(m) = model_override {
                args.extend(["--model".into(), m.into()]);
            }
            args.extend(["-p".into(), prompt]);
        }
        HarnessKind::Custom => {
            stdin_payload = Some(prompt);
        }
        HarnessKind::Workbuddy | HarnessKind::WorkbuddyCli => unreachable!(),
    }

    let mut command = tokio::process::Command::new(&cli.bin);
    command
        .args(&args)
        .current_dir(&temp_dir.path)
        .envs(&env_overrides)
        .stdin(if stdin_payload.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return finish(
                Completion::default(),
                Some(GatewayError::Harness(format!(
                    "无法启动 {}（{}）：{e}",
                    kind.label(),
                    cli.bin.display()
                ))),
            )
        }
    };
    let pid = child.id();

    if let Some(payload) = stdin_payload {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload.as_bytes()).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        }
    }

    let stderr_handle = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 2048];
            while let Ok(n) = stderr.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if buf.len() < 16_384 {
                    let room = 16_384 - buf.len();
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
            String::from_utf8_lossy(&buf).to_string()
        })
    });

    let stdout = child.stdout.take().expect("piped stdout");
    let idle = Duration::from_secs(profile.timeout_secs.clamp(10, 900));
    let mut completion = Completion::default();
    let mut state = ParserState::default();

    let stream_res: Result<(), GatewayError> = if kind == HarnessKind::Custom {
        let mut reader = stdout;
        let mut buf = [0u8; 4096];
        let mut pending = Vec::new();
        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => {
                    kill_process_tree(pid);
                    let _ = child.kill().await;
                    return finish(completion, Some(GatewayError::Cancelled));
                }
                res = tokio::time::timeout(idle, reader.read(&mut buf)) => res,
            };
            match next {
                Err(_) => {
                    kill_process_tree(pid);
                    let _ = child.kill().await;
                    break Err(GatewayError::Timeout);
                }
                Ok(Err(e)) => break Err(GatewayError::Harness(format!("读取输出失败：{e}"))),
                Ok(Ok(0)) => {
                    if !pending.is_empty() {
                        let s = String::from_utf8_lossy(&pending);
                        on_event(StreamEvent::Text(&s));
                        completion.text.push_str(&s);
                    }
                    break Ok(());
                }
                Ok(Ok(n)) => {
                    pending.extend_from_slice(&buf[..n]);
                    match std::str::from_utf8(&pending) {
                        Ok(valid) => {
                            if !valid.is_empty() {
                                on_event(StreamEvent::Text(valid));
                                completion.text.push_str(valid);
                            }
                            pending.clear();
                        }
                        Err(err) => {
                            let valid_up_to = err.valid_up_to();
                            if valid_up_to > 0 {
                                let valid =
                                    std::str::from_utf8(&pending[..valid_up_to]).unwrap_or("");
                                on_event(StreamEvent::Text(valid));
                                completion.text.push_str(valid);
                                pending.drain(..valid_up_to);
                            }
                        }
                    }
                }
            }
        }
    } else {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => {
                    kill_process_tree(pid);
                    let _ = child.kill().await;
                    return finish(completion, Some(GatewayError::Cancelled));
                }
                res = tokio::time::timeout(idle, lines.next_line()) => res,
            };
            match next {
                Err(_) => {
                    kill_process_tree(pid);
                    let _ = child.kill().await;
                    break Err(GatewayError::Timeout);
                }
                Ok(Err(e)) => {
                    break Err(GatewayError::Harness(format!(
                        "读取 {} 输出失败：{e}",
                        kind.label()
                    )))
                }
                Ok(Ok(None)) => break Ok(()),
                Ok(Ok(Some(line))) => {
                    if let Err(err) =
                        parse_json_line(kind, &line, &mut state, &mut completion, &mut on_event)
                    {
                        kill_process_tree(pid);
                        let _ = child.kill().await;
                        break Err(err);
                    }
                }
            }
        }
    };

    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .ok()
        .and_then(Result::ok);
    let stderr_text = match stderr_handle {
        Some(h) => h.await.unwrap_or_default(),
        None => String::new(),
    };

    if let Err(err) = stream_res {
        return finish(completion, Some(err));
    }

    if let Some(err_msg) = state.explicit_error {
        return finish(completion, Some(classify_harness_error(kind, &err_msg)));
    }

    let exit_ok = status.map(|s| s.success()).unwrap_or(true);
    if completion.text.trim().is_empty() && completion.reasoning.trim().is_empty() {
        let detail = clean_stderr(&stderr_text);
        if !detail.is_empty() {
            return finish(completion, Some(classify_harness_error(kind, &detail)));
        }
        let code = status.and_then(|s| s.code()).unwrap_or(-1);
        return finish(
            completion,
            Some(GatewayError::Harness(if !exit_ok {
                format!(
                    "{} 异常退出（代码 {code}），请确认已在终端或桌面端登录该工具",
                    kind.label()
                )
            } else {
                format!("{} 未返回任何回答内容", kind.label())
            })),
        );
    }

    completion.finish_reason = Some("stop".into());
    finish(completion, None)
}

#[derive(Default)]
struct ParserState {
    saw_tool_after_text: bool,
    codex_items: HashMap<String, usize>,
    codex_reasoning: HashMap<String, usize>,
    explicit_error: Option<String>,
}

fn emit_text(
    delta: &str,
    state: &mut ParserState,
    completion: &mut Completion,
    on_event: &mut impl FnMut(StreamEvent<'_>),
) {
    if delta.is_empty() {
        return;
    }
    if state.saw_tool_after_text {
        state.saw_tool_after_text = false;
        if !completion.text.is_empty() && !completion.text.ends_with('\n') {
            on_event(StreamEvent::Text("\n\n"));
            completion.text.push_str("\n\n");
        }
    }
    on_event(StreamEvent::Text(delta));
    completion.text.push_str(delta);
}

fn emit_reasoning(
    delta: &str,
    completion: &mut Completion,
    on_event: &mut impl FnMut(StreamEvent<'_>),
) {
    if delta.is_empty() {
        return;
    }
    on_event(StreamEvent::Reasoning(delta));
    completion.reasoning.push_str(delta);
}

fn parse_json_line(
    kind: HarnessKind,
    line: &str,
    state: &mut ParserState,
    completion: &mut Completion,
    on_event: &mut impl FnMut(StreamEvent<'_>),
) -> Result<(), GatewayError> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return Ok(());
    }
    let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
        return Ok(());
    };

    match kind {
        HarnessKind::Antigravity => match event.get("event").and_then(Value::as_str) {
                Some("step_update") => {
                    if let Some(step) = event.get("step_update") {
                        match step.get("step_type").and_then(Value::as_str) {
                            Some("agent_response") => {
                                if let Some(delta) = step.get("text_delta").and_then(Value::as_str) {
                                    emit_text(delta, state, completion, on_event);
                                }
                            }
                            Some("thinking") | Some("thought") => {
                                let delta = step
                                    .get("text_delta")
                                    .or_else(|| step.get("thought_delta"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                emit_reasoning(delta, completion, on_event);
                            }
                            Some("tool") if !completion.text.is_empty() => {
                                state.saw_tool_after_text = true;
                            }
                            _ => {}
                        }
                    }
                }
                Some("result") => {
                    if let Some(res) = event.get("result") {
                    let status = res
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("SUCCESS");
                        if status != "SUCCESS" {
                        let msg = extract_error_field(res.get("error"))
                            .unwrap_or_else(|| format!("执行状态：{status}"));
                            state.explicit_error = Some(msg);
                        } else if completion.text.is_empty() {
                            if let Some(full) = res.get("response").and_then(Value::as_str) {
                                emit_text(full, state, completion, on_event);
                            }
                        }
                    }
                }
                _ => {}
        },
        HarnessKind::Codex => {
            let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "item.updated" | "item.completed" | "item.started" => {
                    if let Some(item) = event.get("item") {
                        let item_id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("default")
                            .to_string();
                        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                        if item_type == "agent_message" {
                            if let Some(full) = item.get("text").and_then(Value::as_str) {
                                let prev = state.codex_items.get(&item_id).copied().unwrap_or(0);
                                if full.len() > prev && full.is_char_boundary(prev) {
                                    emit_text(&full[prev..], state, completion, on_event);
                                    state.codex_items.insert(item_id, full.len());
                                }
                            }
                        } else if item_type == "reasoning" {
                            if let Some(full) = item.get("text").and_then(Value::as_str) {
                                let prev =
                                    state.codex_reasoning.get(&item_id).copied().unwrap_or(0);
                                if full.len() > prev && full.is_char_boundary(prev) {
                                    emit_reasoning(&full[prev..], completion, on_event);
                                    state.codex_reasoning.insert(item_id, full.len());
                                }
                            }
                        }
                    }
                }
                "error" | "turn.failed" => {
                    let msg = event
                        .get("message")
                        .and_then(Value::as_str)
                        .or_else(|| event.pointer("/error/message").and_then(Value::as_str))
                        .unwrap_or("Codex 执行失败");
                    state.explicit_error = Some(msg.to_string());
                }
                _ => {}
            }
        }
        HarnessKind::Claude => {
            let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "stream_event" => {
                    if let Some(delta) = event.pointer("/event/delta") {
                        match delta.get("type").and_then(Value::as_str) {
                            Some("text_delta") => {
                                if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                    emit_text(t, state, completion, on_event);
                                }
                            }
                            Some("thinking_delta") => {
                                if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                                    emit_reasoning(t, completion, on_event);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "assistant" => {
                    if completion.text.is_empty() {
                        if let Some(arr) =
                            event.pointer("/message/content").and_then(Value::as_array)
                        {
                            for block in arr {
                                if block.get("type").and_then(Value::as_str) == Some("text") {
                                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                                        emit_text(t, state, completion, on_event);
                                    }
                                }
                            }
                        }
                    }
                }
                "result" => {
                    if event.get("is_error").and_then(Value::as_bool) == Some(true) {
                        let msg = event
                            .get("result")
                            .and_then(Value::as_str)
                            .unwrap_or("Claude Code 执行失败");
                        state.explicit_error = Some(msg.to_string());
                    } else if completion.text.is_empty() {
                        if let Some(res) = event.get("result").and_then(Value::as_str) {
                            emit_text(res, state, completion, on_event);
                        }
                    }
                }
                _ => {}
            }
        }
        HarnessKind::Dsh => {
            let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "text_delta" | "delta" => {
                    if let Some(t) = event
                        .get("text")
                        .or_else(|| event.get("delta"))
                        .and_then(Value::as_str)
                    {
                        emit_text(t, state, completion, on_event);
                    }
                }
                "final" => {
                    if event.pointer("/reason/kind").and_then(Value::as_str) == Some("error") {
                        let code = event
                            .pointer("/reason/error/code")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let msg = event
                            .pointer("/reason/error/message")
                            .and_then(Value::as_str)
                            .unwrap_or("DeepSeek Harness 失败");
                        state.explicit_error = Some(if code.is_empty() {
                            msg.to_string()
                        } else {
                            format!("{code}: {msg}")
                        });
                    } else if completion.text.is_empty() {
                        if let Some(t) = event.get("text").and_then(Value::as_str) {
                            emit_text(t, state, completion, on_event);
                        }
                    }
                }
                "error" => {
                    if let Some(msg) = event.get("message").and_then(Value::as_str) {
                        state.explicit_error = Some(msg.to_string());
                    }
                }
                _ => {}
            }
        }
        HarnessKind::Opencode => match event.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = event.pointer("/part/text").and_then(Value::as_str) {
                        emit_text(t, state, completion, on_event);
                    }
                }
                Some("error") => {
                    let msg = event
                        .pointer("/error/data/message")
                        .or_else(|| event.pointer("/error/message"))
                        .or_else(|| event.pointer("/error/name"))
                        .and_then(Value::as_str)
                        .unwrap_or("OpenCode 执行出错");
                    state.explicit_error = Some(msg.to_string());
                }
                _ => {}
        },
        HarnessKind::Kimi => {
            if event.get("role").and_then(Value::as_str) == Some("assistant") {
                if let Some(content) = event.get("content").and_then(Value::as_str) {
                    emit_text(content, state, completion, on_event);
                }
            } else if event.get("type").and_then(Value::as_str) == Some("error") {
                if let Some(msg) = event.get("message").and_then(Value::as_str) {
                    state.explicit_error = Some(msg.to_string());
                }
            }
        }
        HarnessKind::Custom | HarnessKind::Workbuddy | HarnessKind::WorkbuddyCli => {}
    }
    Ok(())
}

fn extract_error_field(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(s) = v.as_str() {
        return (!s.is_empty()).then(|| s.to_string());
    }
    for key in ["message", "detail", "type"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn clean_stderr(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("at "))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" ")
}

fn classify_harness_error(kind: HarnessKind, raw: &str) -> GatewayError {
    let lower = raw.to_ascii_lowercase();
    let label = kind.label();
    if lower.contains("please sign in") || lower.contains("not logged in") || lower.contains("unauthorized") || lower.contains("login required") {
        let hint = match kind {
            HarnessKind::Antigravity => "请先在终端运行 `agy` 完成 Google 账号登录",
            HarnessKind::Codex => "请先打开 Codex 应用或在终端运行 `codex login` 完成登录",
            HarnessKind::Claude => "请先在终端运行 `claude` 完成账号登录",
            _ => "请先在该工具中完成账号登录",
        };
        return GatewayError::Harness(format!("{label} 尚未登录（{raw}）。{hint}"));
    }
    if lower.contains("quota") || lower.contains("rate limit") || lower.contains("too many requests") {
        return GatewayError::Harness(format!("{label} 当前账号额度已达上限或触发限流：{raw}"));
    }
    GatewayError::Harness(format!("{label} 调用失败：{raw}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_splitter_handles_quotes_and_spaces() {
        assert_eq!(
            split_command_line(r#""C:\Program Files\My Agent\agent.exe" run --flag "hello world""#),
            vec![r"C:\Program Files\My Agent\agent.exe", "run", "--flag", "hello world"]
        );
    }

    #[test]
    fn antigravity_codex_and_claude_ndjson_parsers_stream_deltas_cleanly() {
        let mut comp = Completion::default();
        let mut state = ParserState::default();
        let mut deltas = Vec::new();
        for line in [
            r#"{"event":"init","conversation_id":"abc"}"#,
            r#"{"event":"step_update","step_update":{"step_type":"thinking","text_delta":"先分析定义"}}"#,
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"【教材】导数是"}}"#,
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"变化率 [S1]。"}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"【教材】导数是变化率 [S1]。"}}"#,
        ] {
            parse_json_line(HarnessKind::Antigravity, line, &mut state, &mut comp, &mut |ev| {
                if let StreamEvent::Text(t) = ev {
                    deltas.push(t.to_string());
                }
            })
            .unwrap();
        }
        assert_eq!(comp.text, "【教材】导数是变化率 [S1]。");
        assert_eq!(comp.reasoning, "先分析定义");
        assert_eq!(deltas, vec!["【教材】导数是", "变化率 [S1]。"]);

        // Codex incremental & completed deduplication
        let mut comp = Completion::default();
        let mut state = ParserState::default();
        for line in [
            r#"{"type":"thread.started","thread_id":"t1"}"#,
            r#"{"type":"item.updated","item":{"id":"m1","type":"agent_message","text":"你好"}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"你好，同学！"}}"#,
        ] {
            parse_json_line(HarnessKind::Codex, line, &mut state, &mut comp, &mut |_| {}).unwrap();
        }
        assert_eq!(comp.text, "你好，同学！");

        // Claude stream_event
        let mut comp = Completion::default();
        let mut state = ParserState::default();
        for line in [
            r#"{"type":"stream_event","event":{"delta":{"type":"text_delta","text":"极限存在"}}}"#,
            r#"{"type":"result","is_error":false,"result":"极限存在"}"#,
        ] {
            parse_json_line(HarnessKind::Claude, line, &mut state, &mut comp, &mut |_| {}).unwrap();
        }
        assert_eq!(comp.text, "极限存在");
    }

    #[test]
    fn prompt_builder_packages_system_history_and_json_rules() {
        let msgs = vec![
            ChatMessage::system("规则与 <<<资料 S1>>>"),
            ChatMessage::user("第一问"),
            ChatMessage { role: "assistant".into(), content: "第一答".into(), images: Vec::new() },
            ChatMessage::user("第二问"),
        ];
        let built = build_prompt(&msgs, &ChatOptions { json: true, ..Default::default() }, &[], false);
        assert!(built.contains("<<<资料 S1>>>"));
        assert!(built.contains("【学生】\n第一问"));
        assert!(built.contains("【助教】\n第一答"));
        assert!(built.contains("=== 当前学生输入 ===\n第二问"));
        assert!(built.contains("只允许输出纯 JSON"));
    }

    /// Diagnostic for desktop/package-manager discovery without sending a prompt.
    /// Run with: cargo test ai::harness::tests::detect_installed_cli_runtimes -- --ignored --nocapture
    #[test]
    #[ignore = "depends on locally installed harness packages"]
    fn detect_installed_cli_runtimes() {
        for kind in [HarnessKind::Codex, HarnessKind::Claude, HarnessKind::Opencode] {
            match discover_cli(kind, None) {
                Ok(cli) => println!("{} => {}", kind.label(), cli.bin.display()),
                Err(error) => println!("{} => NOT FOUND: {error}", kind.label()),
            }
        }
    }

    #[test]
    fn dsh_patch_preserves_model_and_enables_account_plugins() {
        let raw = "- id: agent-default-model\n  config:\n    model: deepseek-reasoner\n- id: unrelated\n  disabled: true\n";
        let patch = build_dsh_patch(raw);
        assert!(patch.contains("@deepseek-ai/dsh-deepseek-account"));
        assert!(patch.contains("deepseek-reasoner"));
        assert!(!patch.contains("unrelated"));
    }

    #[tokio::test]
    async fn custom_harness_streams_through_gateway_end_to_end() {
        use crate::ai::client::Gateway;
        use crate::ai::profiles::{from_input, ProfileInput, PROVIDER_HARNESS};

        #[cfg(windows)]
        let cmd = r#"powershell -NoProfile -NonInteractive -Command "[Console]::InputEncoding = [Text.Encoding]::UTF8; [Console]::OutputEncoding = [Text.Encoding]::UTF8; $null = [Console]::In.ReadToEnd(); Write-Output '【教材】导数是瞬时变化率 [S1]。'""#;
        #[cfg(not(windows))]
        let cmd = r#"sh -c "cat >/dev/null; printf '【教材】导数是瞬时变化率 [S1]。'""#;

        let input = ProfileInput {
            name: "测试本机 Harness".into(),
            provider_kind: PROVIDER_HARNESS.into(),
            harness: "custom".into(),
            base_url: cmd.into(),
            timeout_secs: 30,
            ..ProfileInput::default()
        };
        let resolved = from_input(&input, None).unwrap();
        let gateway = Gateway::new();
        let mut streamed = String::new();
        let outcome = gateway
            .stream(
                &resolved,
                &[ChatMessage::system("参考资料"), ChatMessage::user("导数是什么？")],
                &ChatOptions::default(),
                &CancellationToken::new(),
                |ev| {
                    if let StreamEvent::Text(delta) = ev {
                        streamed.push_str(delta);
                    }
                },
            )
            .await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(streamed.contains("【教材】导数是瞬时变化率 [S1]。"));
        assert!(outcome.completion.text.contains("【教材】导数是瞬时变化率 [S1]。"));
    }
}
