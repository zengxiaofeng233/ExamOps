//! Standalone WorkBuddy Code CLI integration over the official ACP stdio protocol.
//!
//! Unlike the legacy desktop sidecar, this mode starts `codebuddy --acp` directly
//! and therefore does not depend on a running WorkBuddy desktop process.

use super::client::{Completion, StreamEvent, StreamOutcome};
use super::error::GatewayError;
#[cfg(not(windows))]
use super::harness::home_dir;
use super::harness::{find_on_path, path_dirs, ResolvedCli, CREATE_NO_WINDOW};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

pub fn discover(custom: Option<&str>) -> Result<ResolvedCli, String> {
    if let Some(raw) = custom.map(str::trim).filter(|s| !s.is_empty()) {
        let path = PathBuf::from(raw.trim_matches('"'));
        if !path.exists() {
            return Err(format!("指定的 WorkBuddy Code CLI 路径不存在：{raw}"));
        }
        return resolve_path(&path);
    }

    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            for exe in ["codebuddy.exe", "cbc.exe"] {
                let native = local.join("codebuddy").join("bin").join(exe);
                if native.is_file() {
                    return Ok(ResolvedCli {
                        bin: native,
                        prefix_args: Vec::new(),
                        env: HashMap::new(),
                    });
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = home_dir() {
            for name in ["codebuddy", "cbc"] {
                let native = home.join(".local").join("bin").join(name);
                if native.is_file() {
                    return Ok(ResolvedCli {
                        bin: native,
                        prefix_args: Vec::new(),
                        env: HashMap::new(),
                    });
                }
            }
        }
    }

    for dir in path_dirs() {
        #[cfg(windows)]
        {
            // Prefer the package entry point over the .cmd shim: ExamOps can then
            // invoke Node directly without opening a console window.
            if dir.join("codebuddy.cmd").is_file() {
                let pkg = dir
                    .join("node_modules")
                    .join("@tencent-ai")
                    .join("codebuddy-code");
                if let Some(cli) = resolve_npm_package(&pkg) {
                    return Ok(cli);
                }
            }
            for name in ["codebuddy.exe", "cbc.exe"] {
                let exe = dir.join(name);
                if exe.is_file() {
                    return Ok(ResolvedCli {
                        bin: exe,
                        prefix_args: Vec::new(),
                        env: HashMap::new(),
                    });
                }
            }
        }
        #[cfg(not(windows))]
        {
            for name in ["codebuddy", "cbc"] {
                if let Some(bin) = find_on_path(name) {
                    return Ok(ResolvedCli {
                        bin,
                        prefix_args: Vec::new(),
                        env: HashMap::new(),
                    });
                }
            }
            if dir.join("codebuddy").is_file() {
                let pkg = dir
                    .join("node_modules")
                    .join("@tencent-ai")
                    .join("codebuddy-code");
                if let Some(cli) = resolve_npm_package(&pkg) {
                    return Ok(cli);
                }
            }
        }
    }
    Err("未检测到独立 WorkBuddy Code CLI。请在终端运行 `npm install -g @tencent-ai/codebuddy-code`，再运行 `codebuddy` 完成登录".into())
}

pub(crate) fn resolve_path(path: &Path) -> Result<ResolvedCli, String> {
    if path.is_dir() {
        if let Some(cli) = resolve_npm_package(path) {
            return Ok(cli);
        }
        return Err(format!(
            "目录中未找到 WorkBuddy Code CLI：{}",
            path.display()
        ));
    }
    let text = path.to_string_lossy();
    if text.contains("app.asar.unpacked") {
        return Err("这是 WorkBuddy 桌面端内置 CLI，不支持独立 ACP 模式。请安装独立版本：npm install -g @tencent-ai/codebuddy-code".into());
    }
    #[cfg(windows)]
    if path.extension().and_then(|s| s.to_str()) == Some("cmd") {
        if let Some(pkg) = path.parent().map(|p| {
            p.join("node_modules")
                .join("@tencent-ai")
                .join("codebuddy-code")
        }) {
            if let Some(cli) = resolve_npm_package(&pkg) {
                return Ok(cli);
            }
        }
    }
    if path.extension().and_then(|s| s.to_str()) == Some("js") {
        if let Some(node) = find_on_path(if cfg!(windows) { "node.exe" } else { "node" }) {
            return Ok(ResolvedCli {
                bin: node,
                prefix_args: vec![path.to_string_lossy().into()],
                env: HashMap::new(),
            });
        }
    }
    Ok(ResolvedCli {
        bin: path.to_path_buf(),
        prefix_args: Vec::new(),
        env: HashMap::new(),
    })
}

fn resolve_npm_package(pkg: &Path) -> Option<ResolvedCli> {
    let raw = std::fs::read_to_string(pkg.join("package.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let rel = val.get("bin")?.get("codebuddy")?.as_str()?;
    let script = pkg.join(rel);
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

pub async fn stream(
    cli: ResolvedCli,
    model: Option<&str>,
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
    let result = run(
        &cli,
        model,
        prompt,
        cwd,
        timeout_secs,
        cancel,
        &mut on_event,
    )
    .await;
    let mut completion = Completion::default();
    match result {
        Ok(text) => {
            completion.text = text;
            completion.finish_reason = Some("stop".into());
            finish(completion, None)
        }
        Err(err) => finish(completion, Some(err)),
    }
}

async fn run(
    cli: &ResolvedCli,
    model: Option<&str>,
    prompt: &str,
    cwd: &Path,
    timeout_secs: u64,
    cancel: &CancellationToken,
    on_event: &mut impl FnMut(StreamEvent<'_>),
) -> Result<String, GatewayError> {
    let mut command = Command::new(&cli.bin);
    command
        .args(&cli.prefix_args)
        .args([
            "--acp",
            "--permission-mode",
            "dontAsk",
            "--tools",
            "",
            "--no-session-persistence",
        ])
        .current_dir(cwd)
        .envs(&cli.env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(model) = model {
        command.args(["--model", model]);
    }
    // WorkBuddy desktop injects host/session variables into child processes. They
    // change the standalone CLI's product route and must not leak into ACP mode.
    for (key, _) in std::env::vars() {
        let upper = key.to_ascii_uppercase();
        if upper.starts_with("CODEBUDDY_")
            || upper.starts_with("WORKBUDDY_")
            || upper.starts_with("CLIENT_INFO_")
            || matches!(upper.as_str(), "ELECTRON_RUN_AS_NODE" | "NODE_OPTIONS")
        {
            command.env_remove(key);
        }
    }
    command
        .env("DISABLE_AUTOUPDATER", "1")
        .env("CODEBUDDY_DISABLE_CRON", "1");
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let mut child = command.spawn().map_err(|e| {
        GatewayError::Harness(format!(
            "无法启动 WorkBuddy Code CLI（{}）：{e}",
            cli.bin.display()
        ))
    })?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout).lines();
    let stderr_handle = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            let mut text = String::new();
            let mut chunk = [0u8; 2048];
            while let Ok(n) = tokio::io::AsyncReadExt::read(&mut stderr, &mut chunk).await {
                if n == 0 {
                    break;
                }
                if text.len() < 16_384 {
                    text.push_str(&String::from_utf8_lossy(
                        &chunk[..n.min(16_384 - text.len())],
                    ));
                }
            }
            text
        })
    });

    let handshake_timeout = Duration::from_secs(timeout_secs.clamp(10, 900).min(45));
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":1,
            "clientInfo":{"name":"ExamOps","version":env!("CARGO_PKG_VERSION")},
            "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}
        }}),
    )
    .await?;
    let init = read_response(&mut reader, &mut stdin, 1, handshake_timeout, cancel).await?;
    if let Some(err) = rpc_error(&init) {
        let _ = child.kill().await;
        return Err(classify(err));
    }

    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{
            "cwd":cwd.to_string_lossy(),"mcpServers":[]
        }}),
    )
    .await?;
    let created = read_response(&mut reader, &mut stdin, 2, handshake_timeout, cancel).await?;
    if let Some(err) = rpc_error(&created) {
        let _ = child.kill().await;
        return Err(classify(err));
    }
    let session_id = created
        .get("result")
        .and_then(|r| r.get("sessionId"))
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::Harness("WorkBuddy Code CLI 未返回 ACP 会话 ID".into()))?
        .to_string();

    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
            "sessionId":session_id,"prompt":[{"type":"text","text":prompt}]
        }}),
    )
    .await?;

    let idle = Duration::from_secs(timeout_secs.clamp(10, 900));
    let mut answer = String::new();
    let mut reasoning = false;
    loop {
        let line = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                return Err(GatewayError::Cancelled);
            }
            res = tokio::time::timeout(idle, reader.next_line()) => match res {
                Ok(Ok(line)) => line,
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    return Err(GatewayError::Harness(format!("读取 WorkBuddy ACP 输出失败：{e}")));
                }
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(GatewayError::Timeout);
                }
            }
        };
        let Some(line) = line else {
            let _ = child.kill().await;
            break;
        };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if message.get("id").and_then(Value::as_u64) == Some(3) {
            if let Some(err) = rpc_error(&message) {
                let _ = child.kill().await;
                return Err(classify(err));
            }
            break;
        }
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            if let Some(id) = message.get("id") {
                // ExamOps grants no file/terminal capabilities. Decline any
                // unsolicited tool request rather than silently approving it.
                let result = if method == "session/request_permission" {
                    json!({"outcome":{"outcome":"cancelled"}})
                } else {
                    Value::Null
                };
                let _ = send(&mut stdin, json!({"jsonrpc":"2.0","id":id,"result":result})).await;
            }
            if method == "session/update" {
                if let Some(update) = message.get("params").and_then(|p| p.get("update")) {
                    let kind = update
                        .get("sessionUpdate")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let content = update.get("content");
                    if kind == "agent_message_chunk" {
                        if let Some(text) =
                            content.and_then(|c| c.get("text")).and_then(Value::as_str)
                        {
                            answer.push_str(text);
                            on_event(StreamEvent::Text(text));
                        }
                    } else if kind == "agent_thought_chunk" {
                        reasoning = true;
                        if let Some(text) =
                            content.and_then(|c| c.get("text")).and_then(Value::as_str)
                        {
                            on_event(StreamEvent::Reasoning(text));
                        }
                    }
                }
            }
        }
    }

    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    if answer.trim().is_empty() && !reasoning {
        let stderr = match stderr_handle {
            Some(handle) => handle.await.unwrap_or_default(),
            None => String::new(),
        };
        let detail = stderr
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("at "))
            .last()
            .unwrap_or("");
        if !detail.is_empty() {
            return Err(classify(detail));
        }
        return Err(GatewayError::Harness(
            "WorkBuddy Code CLI 未返回回答内容".into(),
        ));
    }
    Ok(answer)
}

async fn send(stdin: &mut tokio::process::ChildStdin, value: Value) -> Result<(), GatewayError> {
    let mut line = serde_json::to_vec(&value)
        .map_err(|e| GatewayError::Harness(format!("序列化 ACP 请求失败：{e}")))?;
    line.push(b'\n');
    stdin
        .write_all(&line)
        .await
        .map_err(|e| GatewayError::Harness(format!("发送 ACP 请求失败：{e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| GatewayError::Harness(format!("刷新 ACP 输入失败：{e}")))
}

async fn read_response(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    stdin: &mut tokio::process::ChildStdin,
    id: u64,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Value, GatewayError> {
    tokio::time::timeout(timeout, async {
        loop {
            let line = tokio::select! {
                _ = cancel.cancelled() => return Err(GatewayError::Cancelled),
                line = reader.next_line() => line.map_err(|e| GatewayError::Harness(format!("读取 ACP 握手失败：{e}")))?
            };
            let Some(line) = line else {
                return Err(GatewayError::Harness("WorkBuddy Code CLI 在 ACP 握手期间退出".into()));
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(message);
            }
            if let (Some(request_id), Some(method)) = (message.get("id"), message.get("method").and_then(Value::as_str)) {
                let result = if method == "session/request_permission" {
                    json!({"outcome":{"outcome":"cancelled"}})
                } else {
                    Value::Null
                };
                send(stdin, json!({"jsonrpc":"2.0","id":request_id,"result":result})).await?;
            }
        }
    })
    .await
    .map_err(|_| GatewayError::Harness("WorkBuddy Code CLI ACP 握手超时".into()))?
}

fn rpc_error(message: &Value) -> Option<&str> {
    message.get("error")?.get("message")?.as_str()
}

fn classify(raw: &str) -> GatewayError {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("authentication required")
        || lower.contains("not logged in")
        || lower.contains("unauthorized")
        || lower.contains("please sign in")
        || lower.contains("login required")
    {
        return GatewayError::Harness(
            "WorkBuddy Code CLI 尚未登录。请在终端运行 `codebuddy`，选择微信 / Google / GitHub 登录后重试".into(),
        );
    }
    if lower.contains("quota")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
    {
        return GatewayError::Harness(format!(
            "WorkBuddy Code CLI 账号额度已达上限或触发限流：{raw}"
        ));
    }
    GatewayError::Harness(format!("WorkBuddy Code CLI 调用失败：{raw}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_error_has_actionable_login_hint() {
        let err = classify("Authentication required");
        assert!(err.to_string().contains("codebuddy"));
        assert!(err.to_string().contains("登录"));
    }

    #[test]
    fn package_resolution_reads_npm_bin_entry() {
        assert!(resolve_npm_package(Path::new("C:/definitely-missing/package")).is_none());
    }
}
