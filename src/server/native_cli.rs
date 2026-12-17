//! Native command-line access to the tool handlers, without MCP framing.
//!
//! `call` runs one tool through a per-user session daemon so element indices
//! from `get_app_state` and the lazily created uinput pointer/keyboard persist
//! across invocations, exactly as they do inside one MCP session. `tools`
//! prints the catalogue from the same router the MCP server uses. Images are
//! written to files and reported by path instead of inline base64.

use super::*;
use anyhow::{anyhow, bail, Context};
use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::{
    fs::{DirBuilder, OpenOptions},
    io::Write as _,
    os::fd::AsRawFd,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::PathBuf,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{Notify, Semaphore},
};

const SOCKET_ENV: &str = "COMPUTER_USE_LINUX_SOCKET";
const IDLE_ENV: &str = "COMPUTER_USE_LINUX_DAEMON_IDLE_SECS";
const SCREENSHOT_DIR_ENV: &str = "COMPUTER_USE_LINUX_SCREENSHOT_DIR";
const DEFAULT_IDLE_SECS: u64 = 1800;
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(10);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_CLI_CLIENTS: usize = 32;
const MAX_SCREENSHOT_FILES: usize = 100;
const MAX_SCREENSHOT_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Tools reachable from the CLI. `run_shell` is excluded: every agent that
/// drives this CLI already has a shell.
pub(crate) const CLI_TOOLS: &[&str] = &[
    "doctor",
    "setup_accessibility",
    "setup_window_targeting",
    "reset_portal_session",
    "list_apps",
    "list_desktop_apps",
    "launch_app",
    "list_windows",
    "focused_window",
    "activate_window",
    "move_window",
    "resize_window",
    "get_app_state",
    "get_tree_page",
    "screenshot",
    "click",
    "drag",
    "scroll",
    "press_key",
    "type_text",
    "paste",
    "perform_action",
    "set_value",
    "focus_element",
    "select_text",
    "annotate",
    "clear_annotations",
    "watch_screen",
    "wait_for_change",
    "run_batch",
    "complete_interaction",
];

/// Exit codes: 0 success, 1 the tool ran and reported failure, 2 the request
/// was rejected before dispatch or the daemon could not be reached.
pub(crate) async fn run(args: &[String]) -> Result<i32> {
    match args.first().map(String::as_str) {
        Some("tools") => {
            print_json(&tool_catalogue(args.get(1).map(String::as_str))?);
            Ok(0)
        }
        Some("call") => {
            let mut rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
            let in_process = take_flag(&mut rest, "--no-daemon");
            let (tool, arguments) = match rest.as_slice() {
                [tool] => (*tool, "{}"),
                [tool, arguments] => (*tool, *arguments),
                _ => {
                    return Ok(usage_error(
                        "usage: call TOOL [JSON_ARGUMENTS] [--no-daemon]",
                    ))
                }
            };
            let arguments = match parse_arguments(tool, arguments) {
                Ok(arguments) => arguments,
                Err(error) => return Ok(usage_error(&format!("{error:#}"))),
            };
            let response = if in_process {
                crate::diagnostics::init_session_bus_env_at_startup();
                execute(&ComputerUseLinux::default(), tool, arguments).await
            } else {
                request_daemon(tool, arguments).await
            };
            Ok(emit(response))
        }
        Some("daemon") => {
            crate::diagnostics::init_session_bus_env_at_startup();
            serve(&socket_location()).await?;
            Ok(0)
        }
        Some("stop") => {
            let loc = socket_location();
            let stopped = match UnixStream::connect(&loc.path).await {
                Ok(stream) if verify_peer_uid(&stream).is_ok() => {
                    exchange(stream, &json!({"tool": "__stop"})).await.is_ok()
                }
                _ => false,
            };
            print_json(&json!({"ok": true, "stopped": stopped}));
            Ok(0)
        }
        _ => Ok(usage_error(
            "usage: tools [TOOL] | call TOOL [JSON] | daemon | stop",
        )),
    }
}

fn take_flag(args: &mut Vec<&str>, flag: &str) -> bool {
    let before = args.len();
    args.retain(|arg| *arg != flag);
    args.len() != before
}

fn print_json(value: &Value) {
    println!("{}", serde_json::to_string(value).unwrap_or_default());
}

fn usage_error(message: &str) -> i32 {
    print_json(&json!({"ok": false, "error": message}));
    2
}

/// Print the response and map it to an exit code.
fn emit(response: Result<Value>) -> i32 {
    match response {
        Ok(value) => {
            let failed = value.get("ok") == Some(&Value::Bool(false))
                || value.get("is_error") == Some(&Value::Bool(true));
            print_json(&value);
            i32::from(failed)
        }
        Err(error) => usage_error(&format!("{error:#}")),
    }
}

/// Validate before anything reaches the desktop: known tool, JSON object,
/// and only argument names the tool's schema declares. Upstream parameter
/// structs ignore unknown fields, which would turn a typo such as `windw_id`
/// into an untargeted action.
fn validate_arguments_value(tool: &str, arguments: &Value) -> Result<()> {
    if !CLI_TOOLS.contains(&tool) {
        bail!(
            "unknown tool '{tool}'. Run `tools` for the list; run_shell is not exposed, use your own shell"
        );
    }
    let Value::Object(fields) = arguments else {
        bail!("arguments for {tool} must be a JSON object");
    };
    let known = schema_properties(tool);
    let unknown: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|key| !known.iter().any(|name| name == key))
        .collect();
    if !unknown.is_empty() {
        bail!(
            "unknown argument(s) for {tool}: {}. Accepted: {}",
            unknown.join(", "),
            if known.is_empty() {
                "none".to_string()
            } else {
                known.join(", ")
            }
        );
    }
    Ok(())
}

fn parse_arguments(tool: &str, raw: &str) -> Result<Value> {
    if !CLI_TOOLS.contains(&tool) {
        bail!(
            "unknown tool '{tool}'. Run `tools` for the list; run_shell is not exposed, use your own shell"
        );
    }
    let arguments: Value =
        serde_json::from_str(raw).with_context(|| format!("arguments for {tool} are not JSON"))?;
    validate_arguments_value(tool, &arguments)?;
    Ok(arguments)
}

fn cli_router() -> rmcp::handler::server::router::tool::ToolRouter<ComputerUseLinux> {
    ComputerUseLinux::default().router_with_options(true, false, false)
}

fn schema_properties(tool: &str) -> Vec<String> {
    cli_router()
        .list_all()
        .into_iter()
        .find(|entry| entry.name == tool)
        .and_then(|entry| entry.input_schema.get("properties").cloned())
        .and_then(|properties| {
            properties
                .as_object()
                .map(|map| map.keys().cloned().collect())
        })
        .unwrap_or_default()
}

fn tool_catalogue(tool: Option<&str>) -> Result<Value> {
    let tools: Vec<_> = cli_router()
        .list_all()
        .into_iter()
        .filter(|entry| CLI_TOOLS.contains(&entry.name.as_ref()))
        .collect();
    match tool {
        None => Ok(Value::Array(
            tools
                .iter()
                .map(|entry| {
                    let description = entry.description.as_deref().unwrap_or_default();
                    let summary = description.split(". ").next().unwrap_or(description);
                    json!({
                        "name": entry.name,
                        "summary": summary.trim_end_matches('.'),
                        "read_only": entry.annotations.as_ref().and_then(|a| a.read_only_hint),
                    })
                })
                .collect(),
        )),
        Some(name) => {
            let entry = tools
                .into_iter()
                .find(|entry| entry.name == name)
                .ok_or_else(|| anyhow!("unknown tool '{name}'"))?;
            Ok(json!({
                "name": entry.name,
                "description": entry.description,
                "arguments": entry.input_schema.get("properties"),
                "required": entry.input_schema.get("required"),
            }))
        }
    }
}

fn params<T: DeserializeOwned>(tool: &str, arguments: Value) -> Result<Parameters<T>> {
    serde_json::from_value(arguments)
        .map(Parameters)
        .with_context(|| format!("invalid arguments for {tool}"))
}

fn output<T: Serialize>(Json(value): Json<T>) -> Result<Value> {
    serde_json::to_value(value).context("failed to serialize tool output")
}

/// Run one tool against a server instance. Argument errors surface as `Err`.
async fn execute(server: &ComputerUseLinux, tool: &str, arguments: Value) -> Result<Value> {
    let a = arguments;
    match tool {
        "doctor" => output(server.doctor().await),
        "setup_accessibility" => output(server.setup_accessibility().await),
        "setup_window_targeting" => output(server.setup_window_targeting().await),
        "reset_portal_session" => output(server.reset_portal_session(params(tool, a)?).await),
        "list_apps" => output(server.list_apps().await),
        "list_desktop_apps" => output(server.list_desktop_apps().await),
        "launch_app" => output(server.launch_app(params(tool, a)?).await),
        "get_tree_page" => output(server.get_tree_page(params(tool, a)?).await),
        "list_windows" => output(server.list_windows().await),
        "focused_window" => output(server.focused_window().await),
        "activate_window" => content_result(server.activate_window(params(tool, a)?).await),
        "move_window" => content_result(server.move_window(params(tool, a)?).await),
        "resize_window" => content_result(server.resize_window(params(tool, a)?).await),
        "get_app_state" => content_result(server.get_app_state(params(tool, a)?).await),
        "screenshot" => content_result(Ok(server.screenshot(params(tool, a)?).await)),
        "click" => content_result(server.click(params(tool, a)?).await),
        "drag" => content_result(server.drag(params(tool, a)?).await),
        "scroll" => content_result(server.scroll(params(tool, a)?).await),
        "press_key" => content_result(server.press_key(params(tool, a)?).await),
        "type_text" => content_result(server.type_text(params(tool, a)?).await),
        "paste" => output(server.paste(params(tool, a)?).await),
        "perform_action" => content_result(server.perform_action(params(tool, a)?).await),
        "set_value" => content_result(server.set_value(params(tool, a)?).await),
        "focus_element" => output(server.focus_element(params(tool, a)?).await),
        "select_text" => output(server.select_text(params(tool, a)?).await),
        "annotate" => output(server.annotate(params(tool, a)?).await),
        "clear_annotations" => output(server.clear_annotations(params(tool, a)?).await),
        "watch_screen" => content_result(Ok(server.watch_screen(params(tool, a)?).await)),
        "wait_for_change" => content_result(Ok(server.wait_for_change(params(tool, a)?).await)),
        "run_batch" => content_result(Ok(server.run_batch(params(tool, a)?).await)),
        // An explicit CLI call is the opt-in, so the MCP env gate does not apply.
        "complete_interaction" => serde_json::to_value(
            send_completion_notification(Path::new("notify-send"), Duration::from_secs(2)).await,
        )
        .context("failed to serialize completion output"),
        _ => bail!("unknown tool '{tool}'"),
    }
}

/// Flatten a content-bearing result into one JSON object: structured content
/// or JSON text blocks become fields, images become files under `images`.
fn content_result(result: Result<CallToolResult, ErrorData>) -> Result<Value> {
    let result = match result {
        Ok(result) => result,
        // Bad argument values are a rejected request (exit 2); any other error
        // means the tool ran and failed, which the contract reports as ok:false (exit 1).
        Err(error) if error.code == rmcp::model::ErrorCode::INVALID_PARAMS => {
            bail!("{}", error.message)
        }
        Err(error) => return Ok(json!({"ok": false, "error": error.message})),
    };
    let mut merged = match result.structured_content {
        Some(Value::Object(map)) => map,
        Some(other) => serde_json::Map::from_iter([("result".to_string(), other)]),
        None => serde_json::Map::new(),
    };
    let mut images = Vec::new();
    let mut texts = Vec::new();
    for block in serde_json::to_value(&result.content)?
        .as_array()
        .into_iter()
        .flatten()
    {
        match block.get("type").and_then(Value::as_str) {
            Some("image") => {
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mime = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png");
                images.push(json!({"path": write_image(data, mime)?, "mime_type": mime}));
            }
            Some("text") => {
                let text = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match serde_json::from_str::<Value>(text) {
                    Ok(Value::Object(fields)) => {
                        for (key, value) in fields {
                            merged.entry(key).or_insert(value);
                        }
                    }
                    _ => texts.push(Value::String(text.to_string())),
                }
            }
            _ => {}
        }
    }
    if !images.is_empty() {
        merged.insert("images".into(), Value::Array(images));
    }
    if !texts.is_empty() && merged.is_empty() {
        merged.insert("text".into(), Value::Array(texts));
    }
    if result.is_error == Some(true) {
        merged.insert("is_error".into(), Value::Bool(true));
    }
    Ok(Value::Object(merged))
}

struct ScreenshotLocation {
    dir: PathBuf,
    is_override: bool,
}

fn screenshot_location() -> ScreenshotLocation {
    if let Some(dir) = env::var_os(SCREENSHOT_DIR_ENV) {
        return ScreenshotLocation {
            dir: PathBuf::from(dir),
            is_override: true,
        };
    }
    let cache = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(env::temp_dir);
    ScreenshotLocation {
        dir: cache.join("computer-use-linux").join("screenshots"),
        is_override: false,
    }
}

fn ensure_private_screenshot_dir(dir: &Path, is_override: bool) -> Result<()> {
    if !dir.exists() {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("cannot stat {}", dir.display()))?;
    if !meta.file_type().is_dir() {
        bail!(
            "screenshot directory {} must be a real directory, not a symlink",
            dir.display()
        );
    }
    let expected_uid = unsafe { libc::geteuid() };
    if meta.uid() != expected_uid {
        bail!(
            "screenshot directory {} is owned by uid {} (expected {expected_uid})",
            dir.display(),
            meta.uid()
        );
    }
    if is_override {
        // Never chmod a user-supplied screenshot directory (e.g. ~/Pictures);
        // only reject group/world-writable directories without sticky bit?
        // Actually check it's not world-writable so other local users cannot
        // pre-plant files.
        if (meta.mode() & 0o002) != 0 {
            bail!(
                "screenshot directory {} is world-writable (mode {:04o}); refusing to use unsafe override",
                dir.display(),
                meta.mode() & 0o7777
            );
        }
        return Ok(());
    }
    if (meta.mode() & 0o777) != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("cannot set 0700 on {}", dir.display()))?;
    }
    Ok(())
}

/// Matches only screenshot files written by this tool:
/// `<secs>-<9-digit-nanos>-<pid>-<seq>.<png|jpg>`.
fn is_tool_screenshot_filename(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if ext != "png" && ext != "jpg" {
        return false;
    }
    let mut parts = stem.split('-');
    let Some(secs) = parts.next() else {
        return false;
    };
    let Some(nanos) = parts.next() else {
        return false;
    };
    let Some(pid) = parts.next() else {
        return false;
    };
    let Some(seq) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    !secs.is_empty()
        && secs.bytes().all(|b| b.is_ascii_digit())
        && nanos.len() == 9
        && nanos.bytes().all(|b| b.is_ascii_digit())
        && !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
}

fn prune_screenshots(dir: &Path, max_files: usize, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut kept: Vec<(PathBuf, SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let matches_pattern = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_tool_screenshot_filename);
        if !matches_pattern {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        let expired = now
            .duration_since(modified)
            .is_ok_and(|age| age > max_age);
        if expired {
            let _ = std::fs::remove_file(&path);
        } else {
            kept.push((path, modified));
        }
    }
    if kept.len() > max_files {
        kept.sort_by(|a, b| b.1.cmp(&a.1));
        for (path, _) in kept.into_iter().skip(max_files) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn write_image(base64_data: &str, mime: &str) -> Result<String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_data)
        .context("image block is not valid base64")?;
    let extension = if mime == "image/jpeg" { "jpg" } else { "png" };
    let location = screenshot_location();
    ensure_private_screenshot_dir(&location.dir, location.is_override)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = location.dir.join(format!(
        "{}-{:09}-{}-{seq}.{extension}",
        stamp.as_secs(),
        stamp.subsec_nanos(),
        std::process::id(),
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    file.write_all(&bytes)
        .with_context(|| format!("cannot write {}", path.display()))?;
    if !location.is_override {
        prune_screenshots(&location.dir, MAX_SCREENSHOT_FILES, MAX_SCREENSHOT_AGE);
    }
    Ok(path.display().to_string())
}

#[derive(Debug, Clone)]
struct SocketLocation {
    path: PathBuf,
    is_override: bool,
}

fn socket_location() -> SocketLocation {
    if let Some(path) = env::var_os(SOCKET_ENV) {
        return SocketLocation {
            path: PathBuf::from(path),
            is_override: true,
        };
    }
    let base = env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::temp_dir().join(format!("computer-use-linux-{}", unsafe { libc::geteuid() }))
        });
    SocketLocation {
        path: base.join("computer-use-linux").join("cli.sock"),
        is_override: false,
    }
}

fn verify_strict_private_dir(dir: &Path, expected_uid: u32) -> Result<()> {
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("cannot stat socket directory {}", dir.display()))?;
    if !meta.file_type().is_dir() {
        bail!(
            "socket directory {} must be a real directory, not a symlink",
            dir.display()
        );
    }
    if meta.uid() != expected_uid {
        bail!(
            "socket directory {} is owned by uid {} (expected {expected_uid})",
            dir.display(),
            meta.uid()
        );
    }
    let mode = meta.mode() & 0o777;
    if mode != 0o700 {
        bail!(
            "socket directory {} has insecure mode {mode:04o} (expected 0700)",
            dir.display()
        );
    }
    Ok(())
}

fn create_strict_private_dir(dir: &Path, expected_uid: u32) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("cannot create socket directory {}", dir.display()));
        }
    }
    verify_strict_private_dir(dir, expected_uid)
}

/// Validate or create the directory holding `socket`.
///
/// For override paths (`COMPUTER_USE_LINUX_SOCKET`), we never `chmod` the
/// parent directory (which could be `$HOME`); we only verify that it exists,
/// is a real directory owned by the current user, and is not group/world writable.
/// For default paths, we create only our own subdirectory (`0700`) via single-level
/// `mkdir` and verify ownership/mode with `lstat`.
fn ensure_safe_socket_dir(socket: &Path, is_override: bool) -> Result<()> {
    let parent = socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .context("socket path has no parent directory")?;
    let uid = unsafe { libc::geteuid() };
    if is_override {
        let meta = std::fs::symlink_metadata(parent).with_context(|| {
            format!(
                "socket override parent directory {} does not exist or is unreadable",
                parent.display()
            )
        })?;
        if !meta.file_type().is_dir() {
            bail!(
                "socket override parent {} must be a real directory, not a symlink",
                parent.display()
            );
        }
        if meta.uid() != uid {
            bail!(
                "socket override parent {} is owned by uid {} (expected {uid})",
                parent.display(),
                meta.uid()
            );
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o022 != 0 {
            bail!(
                "socket override parent {} is group- or world-writable (mode {mode:04o})",
                parent.display()
            );
        }
        return Ok(());
    }

    let has_runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .is_some();
    if !has_runtime_dir {
        let fallback_base = parent
            .parent()
            .context("default fallback socket directory missing parent")?;
        create_strict_private_dir(fallback_base, uid)?;
    } else if let Some(runtime_base) = parent.parent() {
        let meta = std::fs::symlink_metadata(runtime_base)
            .with_context(|| format!("cannot stat runtime directory {}", runtime_base.display()))?;
        if !meta.file_type().is_dir() || meta.uid() != uid || (meta.mode() & 0o022) != 0 {
            bail!(
                "XDG_RUNTIME_DIR {} is not a safe user-owned directory",
                runtime_base.display()
            );
        }
    }
    create_strict_private_dir(parent, uid)
}

fn verify_peer_uid(stream: &UnixStream) -> Result<()> {
    let cred = stream
        .peer_cred()
        .context("cannot read Unix socket peer credentials")?;
    let expected_uid = unsafe { libc::geteuid() };
    if cred.uid() != expected_uid {
        bail!(
            "rejecting Unix socket peer uid {} (expected {expected_uid})",
            cred.uid()
        );
    }
    Ok(())
}

fn socket_lock_path(socket: &Path) -> PathBuf {
    let mut os = socket.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn acquire_socket_lock(socket: &Path) -> Result<std::fs::File> {
    let lock_path = socket_lock_path(socket);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .with_context(|| format!("cannot open socket lock {}", lock_path.display()))?;
    loop {
        // SAFETY: `file.as_raw_fd()` is a valid open file descriptor.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(file);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err).with_context(|| format!("cannot lock {}", lock_path.display()));
    }
}

/// One JSON line out, one JSON line back.
async fn exchange(mut stream: UnixStream, request: &Value) -> Result<Value> {
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    stream.write_all(&line).await?;
    stream.shutdown().await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    serde_json::from_str(&response).context("daemon returned an unreadable response")
}

async fn request_daemon(tool: &str, arguments: Value) -> Result<Value> {
    let loc = socket_location();
    let request = json!({"tool": tool, "arguments": arguments});
    for _ in 0..2 {
        let stream = connect_or_start(&loc).await?;
        let reply = exchange(stream, &request).await?;
        // The daemon exits instead of answering when its binary was replaced.
        if reply.get("restart") == Some(&Value::Bool(true)) {
            sleep(Duration::from_millis(100)).await;
            continue;
        }
        return match reply.get("error").and_then(Value::as_str) {
            Some(error) if reply.get("result").is_none() => Err(anyhow!("{error}")),
            _ => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
        };
    }
    bail!("daemon kept restarting; run `stop` and retry")
}

async fn connect_or_start(loc: &SocketLocation) -> Result<UnixStream> {
    let socket = &loc.path;
    ensure_safe_socket_dir(socket, loc.is_override)?;
    if let Ok(stream) = UnixStream::connect(socket).await {
        verify_peer_uid(&stream)?;
        return Ok(stream);
    }
    let log = socket.with_file_name("daemon.log");
    let stderr = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&log)?;
    Command::new(env::current_exe()?)
        .arg("daemon")
        .env(SOCKET_ENV, socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .process_group(0)
        .spawn()
        .context("failed to start the computer-use-linux daemon")?;
    let deadline = tokio::time::Instant::now() + DAEMON_START_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if let Ok(stream) = UnixStream::connect(socket).await {
            verify_peer_uid(&stream)?;
            return Ok(stream);
        }
        sleep(Duration::from_millis(50)).await;
    }
    bail!("daemon did not start within 5s; see {}", log.display())
}

fn binary_stamp(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

async fn serve(loc: &SocketLocation) -> Result<()> {
    let socket = loc.path.as_path();
    ensure_safe_socket_dir(socket, loc.is_override)?;
    let socket_for_lock = socket.to_path_buf();
    let lock = tokio::task::spawn_blocking(move || acquire_socket_lock(&socket_for_lock))
        .await
        .context("socket lock task panicked")??;
    if let Ok(stream) = UnixStream::connect(socket).await {
        if verify_peer_uid(&stream).is_ok() {
            return Ok(()); // another daemon already owns the session
        }
    }
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("cannot listen on {}", socket.display()))?;
    let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600));
    let bound_id = std::fs::symlink_metadata(socket)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));
    drop(lock);

    let exe = env::current_exe()?;
    let started_from = binary_stamp(&exe);
    let idle = Duration::from_secs(
        env::var(IDLE_ENV)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_IDLE_SECS),
    );
    let server = ComputerUseLinux::default();
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let in_flight = Arc::new(AtomicUsize::new(0));
    let activity = Arc::new(Notify::new());
    let client_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CLI_CLIENTS));
    let mut idle_deadline = tokio::time::Instant::now() + idle;

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        eprintln!("computer-use-linux daemon: accept failed: {error}");
                        sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                idle_deadline = tokio::time::Instant::now() + idle;
                let Ok(permit) = Arc::clone(&client_sem).try_acquire_owned() else {
                    eprintln!("computer-use-linux daemon: too many concurrent CLI connections");
                    drop(stream);
                    continue;
                };
                let server = server.clone();
                let stale = binary_stamp(&exe) != started_from;
                let shutdown_tx = shutdown_tx.clone();
                let in_flight = Arc::clone(&in_flight);
                let activity = Arc::clone(&activity);
                in_flight.fetch_add(1, Ordering::AcqRel);
                tokio::spawn(async move {
                    let _permit = permit;
                    match handle(&server, stream, stale).await {
                        Ok(true) => {}
                        Ok(false) => {
                            let _ = shutdown_tx.send(true);
                        }
                        Err(error) => eprintln!("computer-use-linux daemon: {error:#}"),
                    }
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    activity.notify_one();
                });
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = activity.notified() => {
                idle_deadline = tokio::time::Instant::now() + idle;
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                if in_flight.load(Ordering::Acquire) == 0 {
                    break;
                }
                idle_deadline = tokio::time::Instant::now() + idle;
            }
        }
    }

    // Stop accepting new connections immediately, then drain any in-flight
    // requests (e.g. an active drag/type holding release guards) with a bounded
    // grace period before tearing down the socket and exiting.
    drop(listener);
    const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
    if !drain_in_flight(&in_flight, &activity, SHUTDOWN_DRAIN_TIMEOUT).await {
        eprintln!(
            "computer-use-linux daemon: shutdown drain timed out with {} request(s) still in flight",
            in_flight.load(Ordering::Acquire)
        );
    }

    let socket_for_cleanup = socket.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        let _lock = acquire_socket_lock(&socket_for_cleanup).ok();
        let same_socket = bound_id.is_none()
            || std::fs::symlink_metadata(&socket_for_cleanup)
                .ok()
                .map(|meta| (meta.dev(), meta.ino()))
                == bound_id;
        if same_socket {
            let _ = std::fs::remove_file(&socket_for_cleanup);
        }
    })
    .await;
    Ok(())
}

async fn drain_in_flight(
    in_flight: &AtomicUsize,
    activity: &Notify,
    max_wait: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let notified = activity.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if in_flight.load(Ordering::Acquire) == 0 {
            return true;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return in_flight.load(Ordering::Acquire) == 0;
        }
        let _ = tokio::time::timeout(remaining, notified).await;
    }
}

async fn read_bounded_line<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    max_bytes: usize,
    read_timeout: Duration,
) -> Result<String> {
    let mut limited = BufReader::new(reader.take((max_bytes + 1) as u64));
    let mut buf = Vec::new();
    timeout(read_timeout, limited.read_until(b'\n', &mut buf))
        .await
        .context("client request read timed out")?
        .context("failed to read client request")?;
    if buf.len() > max_bytes {
        bail!("client request exceeds {max_bytes} byte limit");
    }
    String::from_utf8(buf).context("client request is not valid UTF-8")
}

/// Returns whether the daemon should keep serving.
async fn handle(server: &ComputerUseLinux, stream: UnixStream, stale: bool) -> Result<bool> {
    verify_peer_uid(&stream)?;
    let (reader, mut writer) = stream.into_split();
    let line = read_bounded_line(reader, MAX_REQUEST_BYTES, CLIENT_READ_TIMEOUT).await?;
    let request: Value = serde_json::from_str(&line).context("unreadable request")?;
    let tool = request
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (reply, keep_serving) = if stale {
        (json!({"restart": true}), false)
    } else if tool == "__stop" {
        (json!({"result": {"ok": true}}), false)
    } else {
        let arguments = request.get("arguments").cloned().unwrap_or(json!({}));
        let reply = match validate_arguments_value(tool, &arguments) {
            Err(error) => json!({"error": format!("{error:#}")}),
            Ok(()) => match execute(server, tool, arguments).await {
                Ok(result) => json!({"result": result}),
                Err(error) => json!({"error": format!("{error:#}")}),
            },
        };
        (reply, true)
    };
    let mut bytes = serde_json::to_vec(&reply)?;
    bytes.push(b'\n');
    timeout(CLIENT_WRITE_TIMEOUT, writer.write_all(&bytes))
        .await
        .context("client reply write timed out")?
        .context("failed to write client reply")?;
    Ok(keep_serving)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_exposes_every_router_tool_except_run_shell() {
        let mut routed: Vec<String> = cli_router()
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .filter(|name| name != "run_shell")
            .collect();
        let mut exposed: Vec<String> = CLI_TOOLS.iter().map(|name| name.to_string()).collect();
        routed.sort();
        exposed.sort();
        assert_eq!(routed, exposed);
    }

    #[test]
    fn arguments_reject_unknown_tool_fields_and_non_objects() {
        assert!(parse_arguments("run_shell", "{}").is_err());
        assert!(parse_arguments("click", "[1]").is_err());
        let typo = parse_arguments("click", r#"{"windw_id": 4}"#).unwrap_err();
        assert!(format!("{typo:#}").contains("windw_id"));
        assert!(parse_arguments("doctor", r#"{"x": 1}"#).is_err());
        assert!(parse_arguments("click", r#"{"x": 1, "y": 2}"#).is_ok());
    }

    #[test]
    fn image_blocks_become_files_and_text_json_becomes_fields() {
        let dir = std::env::temp_dir().join(format!("cul-cli-test-{}", std::process::id()));
        std::env::set_var(SCREENSHOT_DIR_ENV, &dir);
        let result = CallToolResult::success(vec![
            ContentBlock::image("aGVsbG8=".to_string(), "image/png".to_string()),
            ContentBlock::text(r#"{"width": 2, "scale": 1.5}"#.to_string()),
        ]);
        let value = content_result(Ok(result)).unwrap();
        std::env::remove_var(SCREENSHOT_DIR_ENV);
        assert_eq!(value["width"], 2);
        let path = value["images"][0]["path"].as_str().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tool_errors_fail_the_tool_but_bad_params_reject_the_request() {
        let failed =
            content_result(Err(ErrorData::internal_error("no output shows it", None))).unwrap();
        assert_eq!(failed, json!({"ok": false, "error": "no output shows it"}));
        assert!(content_result(Err(ErrorData::invalid_params("bad x", None))).is_err());
    }

    #[test]
    fn override_socket_dir_does_not_chmod_parent_and_rejects_unsafe_parents() {
        let base = std::env::temp_dir().join(format!(
            "cul-safe-sock-test-{}-{}",
            std::process::id(),
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Override inside a 0755 user-owned dir (like $HOME) succeeds and MUST NOT chmod it.
        let sock = base.join("cli.sock");
        ensure_safe_socket_dir(&sock, true).expect("0755 user-owned parent is valid");
        let mode_after = std::fs::symlink_metadata(&base).unwrap().mode() & 0o777;
        assert_eq!(mode_after, 0o755, "override parent permissions must not be modified");

        // World-writable parent (like /tmp) must be rejected.
        let world_dir = base.join("world");
        std::fs::create_dir(&world_dir).unwrap();
        std::fs::set_permissions(&world_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_safe_socket_dir(&world_dir.join("cli.sock"), true).is_err());

        // Symlinked parent must be rejected.
        let link_dir = base.join("link");
        std::os::unix::fs::symlink(&base, &link_dir).unwrap();
        assert!(ensure_safe_socket_dir(&link_dir.join("cli.sock"), true).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn read_bounded_line_enforces_cap_and_timeout() {
        let big = format!("{}\n", "a".repeat(128));
        let err = read_bounded_line(big.as_bytes(), 64, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("64 byte limit"));

        let (_client, server) = UnixStream::pair().unwrap();
        let err = read_bounded_line(server, 64, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("timed out"));
    }

    #[test]
    fn write_image_sets_0700_dir_0600_file_and_prunes_only_tool_screenshots() {
        let dir = std::env::temp_dir().join(format!(
            "cul-shot-perms-test-{}-{}",
            std::process::id(),
            getrandom::u64().unwrap()
        ));
        ensure_private_screenshot_dir(&dir, false).unwrap();
        assert_eq!(std::fs::symlink_metadata(&dir).unwrap().mode() & 0o777, 0o700);
        // Create user photos that do NOT match the tool's filename pattern.
        let user_photo = dir.join("vacation.jpg");
        std::fs::write(&user_photo, b"photo").unwrap();
        let user_png = dir.join("shot-0.png");
        std::fs::write(&user_png, b"user-png").unwrap();

        // Create 5 tool-named screenshots.
        for i in 0..5 {
            let path = dir.join(format!("170000000{i}-000000123-4242-{i}.png"));
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .unwrap();
            file.write_all(b"png").unwrap();
            assert_eq!(std::fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o600);
        }
        prune_screenshots(&dir, 3, Duration::from_secs(3600));
        assert!(user_photo.exists(), "user photo must never be pruned");
        assert!(user_png.exists(), "non-matching png must never be pruned");
        let tool_remaining = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(is_tool_screenshot_filename)
            })
            .count();
        assert_eq!(tool_remaining, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn override_screenshot_dir_is_not_chmodded_and_preserves_user_files() {
        let dir = std::env::temp_dir().join(format!(
            "cul-shot-override-test-{}-{}",
            std::process::id(),
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        ensure_private_screenshot_dir(&dir, true).expect("0755 user-owned override must succeed");
        assert_eq!(
            std::fs::symlink_metadata(&dir).unwrap().mode() & 0o777,
            0o755,
            "override screenshot dir permissions must not be changed to 0700"
        );

        // World-writable override directory must still be rejected.
        let world = dir.join("world");
        std::fs::create_dir(&world).unwrap();
        std::fs::set_permissions(&world, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_private_screenshot_dir(&world, true).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn drain_in_flight_waits_for_active_requests_and_respects_timeout() {
        let in_flight = Arc::new(AtomicUsize::new(1));
        let activity = Arc::new(Notify::new());

        let in_flight_bg = Arc::clone(&in_flight);
        let activity_bg = Arc::clone(&activity);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            in_flight_bg.fetch_sub(1, Ordering::AcqRel);
            activity_bg.notify_one();
        });
        assert!(
            drain_in_flight(&in_flight, &activity, Duration::from_secs(1)).await,
            "drain should succeed once in-flight request finishes"
        );

        // Stuck request hits bounded grace timeout rather than hanging forever.
        in_flight.store(1, Ordering::Release);
        assert!(
            !drain_in_flight(&in_flight, &activity, Duration::from_millis(40)).await,
            "drain should return false when timeout expires"
        );
    }
}
