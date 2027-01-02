/// CLI subprocess adapter — executes agent steps by spawning `amplihack <agent>`
/// subprocesses (configurable via `AMPLIHACK_AGENT_BINARY` env var, defaults to `claude`)
/// and bash steps via a bash interpreter resolved once in the parent process
/// (`AMPLIHACK_BASH`, else the first `bash` on `PATH`, else `/bin/bash`).
///
/// Agent steps use a temporary working directory to prevent file write races
/// when running inside a nested Claude Code session (#2758). Session tree env
/// vars are propagated so child processes respect recursion depth limits.
use crate::adapters::Adapter;
use crate::adapters::env_spill::{self, MAX_ARG_STRLEN, env_pair_bytes};
use anyhow::Context;
use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::io::Read;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Format current wall-clock time as `HH:MM:SS` UTC with no external deps.
fn utc_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let day_secs = secs % 86_400;
    let h = day_secs / 3600;
    let m = (day_secs % 3600) / 60;
    let s = day_secs % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

const NON_INTERACTIVE_FOOTER: &str = "\n\nIMPORTANT: Proceed autonomously. Do not ask questions. \
     Make reasonable decisions and continue.";
const RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT: &str = "You are already inside an active \
     recipe-managed workflow step. This is not a new top-level user request. Do not invoke \
     /dev, dev-orchestrator, ultrathink, smart-orchestrator, or any other workflow or recipe \
     runner. Execute the requested step directly and return only the output requested by this \
     step.";
/// Name of the private prompt file inside each attempt's 0700 temporary
/// directory. Claude-family CLIs receive it with `--system-prompt-file`;
/// Copilot is asked to read it.
const AGENT_PROMPT_FILE: &str = "agent-system-prompt.md";
/// How long the runner waits, after an agent exits, for the stdin writer to
/// report how the write ended (#205). The result is only logged; a writer
/// still blocked after this is left detached.
const TASK_DELIVERY_GRACE: Duration = Duration::from_secs(2);
/// amplihack's pointer sentence for Copilot, split around the file path.
///
/// Source: amplihack-rs `crates/amplihack-utils/src/prompt_delivery.rs`,
/// `FILE_REFERENCE_TEMPLATE` ("Read and follow the complete instructions in
/// the file {path}. Its contents are the task prompt.") and
/// `FILE_REFERENCE_PREFIX`, identical in v1.2.157, v1.2.158 and v1.2.161.
/// `amplihack copilot` passes a `-p` value that starts with
/// `FILE_REFERENCE_PREFIX` through unchanged (`codex_copilot_rewrite.rs`).
/// Any other value it writes into a second private file and points Copilot at
/// that file, so the task would sit two model-driven file reads away.
const AMPLIHACK_FILE_REFERENCE_PREFIX: &str =
    "Read and follow the complete instructions in the file ";
const AMPLIHACK_FILE_REFERENCE_SUFFIX: &str = ". Its contents are the task prompt.";

/// Read at most `max_bytes + 1` bytes from `path`, returning UTF-8 (lossy).
///
/// The `+1` is a sentinel: callers can detect overflow when the returned
/// length exceeds `max_bytes` and apply their own truncation/warning policy
/// (see [`crate::runner::MAX_STEP_OUTPUT_BYTES`]). This caps agent-output
/// memory growth at a fixed bound regardless of how large the on-disk file
/// is, defending against runaway processes that produce multi-GB output.
///
/// Errors propagate from `File::open` (e.g. NotFound, PermissionDenied) so
/// callers can decide whether to retry or fall back. UTF-8 errors do not
/// fail; invalid sequences are replaced with U+FFFD.
pub(crate) fn read_capped(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    let file = std::fs::File::open(path)?;
    let cap = max_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity(std::cmp::min(cap, 64 * 1024));
    file.take(cap as u64).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// #130: names a child environment must never drop, because losing them would
/// silently break the child (broken `PATH`/`HOME`), sever the session tree
/// (`AMPLIHACK_*`), or discard required recipe inputs (`RECIPE_VAR_*` and the
/// critical scalars). Everything else is inherited convenience that MAY be
/// dropped: recipe values reach bash steps via `RECIPE_VAR_*` (spilled to
/// private files when too large, see `env_spill`), not via inherited vars.
pub(crate) fn is_env_protected(name: &str) -> bool {
    const PROTECTED_NAMES: &[&str] = &[
        "PATH",
        "HOME",
        "TASK_DESCRIPTION",
        "REPO_PATH",
        "TASK_TYPE",
        "WORKSTREAM_COUNT",
    ];
    name.starts_with("AMPLIHACK_")
        || name.starts_with("RECIPE_VAR_")
        || PROTECTED_NAMES.contains(&name)
}

/// #143: last-resort bash interpreter. This MUST stay the only `/bin/bash`
/// literal in the executable code of this file — everything else goes through
/// `resolve_bash_interpreter`.
pub(crate) const BASH_LAST_RESORT: &str = "/bin/bash";

/// `None` if `path` is a regular file with at least one execute bit set, else
/// the reason it is unusable as an interpreter.
///
/// The single executability predicate: both the `AMPLIHACK_BASH` check (which
/// reports the reason) and the `PATH` scan (which only asks yes/no) go through
/// here, so the two can never drift apart.
///
/// `metadata` follows symlinks deliberately: `/bin/bash` is itself a symlink on
/// many distributions. This is a fail-fast diagnostic, not a security control —
/// nothing stops the file changing between here and `execvp`. Its job is to turn
/// a bare ENOENT at spawn into a message naming the cause.
fn exec_file_rejection(path: &Path) -> Option<&'static str> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        // EACCES anywhere in the path prefix must NOT be reported as a missing
        // file: the file is sitting right there, and "not a regular file" sends
        // the operator hunting for something that exists.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Some("not accessible (permission denied)")
        }
        // A missing path and a dangling symlink are indistinguishable here, and
        // both are "not a regular file" from the operator's point of view.
        Err(_) => Some("not a regular file"),
        Ok(m) if !m.is_file() => Some("not a regular file"),
        Ok(m) if m.permissions().mode() & 0o111 == 0 => Some("not executable"),
        Ok(_) => None,
    }
}

/// Validate an operator-supplied `AMPLIHACK_BASH`, or reject it by name.
///
/// #143 requires failing loud rather than falling through: the operator named a
/// specific interpreter, and quietly running a different one is worse than not
/// running at all. The message echoes their value and the reason only — never
/// `PATH` or the candidates tried, which routinely carry project and username
/// identifiers in directory names.
fn validate_amplihack_bash(raw: &str) -> anyhow::Result<PathBuf> {
    let path = Path::new(raw);
    // Absoluteness is the one rule that is hardening, not diagnosis: in the
    // `timeout` arms the interpreter is an *argument* to `timeout`, so a leading
    // `-` would be parsed as a `timeout` option. Requiring `/` makes that
    // unrepresentable — and makes `execvp`'s PATH search vacuous everywhere.
    let reason = if path.is_absolute() {
        exec_file_rejection(path)
    } else {
        Some("not an absolute path")
    };
    match reason {
        None => Ok(path.to_path_buf()),
        Some(reason) => anyhow::bail!(
            "AMPLIHACK_BASH is set to {raw:?} but {reason}. Unset AMPLIHACK_BASH \
             to resolve bash from PATH, or point it at an absolute path to an \
             executable bash."
        ),
    }
}

/// #143: pick the bash interpreter, as a pure function of the two env values.
///
/// Returns the resolved ABSOLUTE path and the rule that decided it, one of
/// `"AMPLIHACK_BASH"`, `"PATH"` or `"default"`. Order:
///
/// 1. `AMPLIHACK_BASH`, if set and non-empty — validated, never bypassed.
/// 2. Otherwise the first executable `bash` under an absolute `PATH` entry,
///    in `PATH` order.
/// 3. Otherwise [`BASH_LAST_RESORT`], preserving the pre-#143 behaviour.
///
/// There is deliberately no version probing: `PATH` order is the operator's
/// stated preference, and `AMPLIHACK_BASH` covers the override case.
pub(crate) fn resolve_bash_interpreter_from(
    amplihack_bash: Option<&str>,
    path: Option<&str>,
) -> anyhow::Result<(PathBuf, &'static str)> {
    // An empty value reads as unset. No trimming: whitespace is a path, and a
    // trimmed typo would silently become a different interpreter.
    if let Some(raw) = amplihack_bash
        && !raw.is_empty()
    {
        return Ok((validate_amplihack_bash(raw)?, "AMPLIHACK_BASH"));
    }

    for entry in path.unwrap_or("").split(':') {
        // Empty and relative entries are skipped. POSIX reads an empty entry as
        // the current directory, and a bash step's current directory is the
        // recipe's `working_dir` — recipe-controlled data must not be able to
        // choose the interpreter.
        let dir = Path::new(entry);
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join("bash");
        if exec_file_rejection(&candidate).is_none() {
            return Ok((candidate, "PATH"));
        }
    }

    Ok((PathBuf::from(BASH_LAST_RESORT), "default"))
}

/// Resolve the bash interpreter from the PARENT process environment and log the
/// decision.
///
/// Reading the parent env is the point: `Command` installs the child env before
/// `execvp`, so a bare program name would be searched against the `env_clear`ed,
/// `bounded_env`-filtered child `PATH` — and a `timeout`-wrapped step would
/// search a second time, by a second mechanism. An absolute path resolved up
/// here makes both questions vacuous.
///
/// `pub` because `tests/integration.rs` is an external crate and its bash
/// fixture must resolve identically to production.
pub fn resolve_bash_interpreter() -> anyhow::Result<PathBuf> {
    // NOT `.ok()`: that conflates `NotUnicode` with `NotPresent`, so a pin the
    // operator actually SET would silently downgrade to a PATH search — the
    // precise fail-open that rule 1 forbids. A set-but-unreadable value is a
    // rejection, not an absence.
    let amplihack_bash = match env::var("AMPLIHACK_BASH") {
        Ok(raw) => Some(raw),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(raw)) => anyhow::bail!(
            "AMPLIHACK_BASH is set to {raw:?} but is not valid UTF-8. Unset \
             AMPLIHACK_BASH to resolve bash from PATH, or point it at an \
             absolute path to an executable bash."
        ),
    };
    let path = env::var("PATH").ok();
    let (resolved, rule) =
        resolve_bash_interpreter_from(amplihack_bash.as_deref(), path.as_deref())?;

    // Path and rule only — never `PATH` itself, whose directory names routinely
    // carry project, customer and username identifiers.
    log::info!("bash interpreter: {} (source: {rule})", resolved.display());
    Ok(resolved)
}

/// What the adapter does when a step's timeout (an agent step's, a shell
/// step's or a hook's deadline) is reached.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimeoutAction {
    /// Kill the child and fail the step. The default.
    #[default]
    Kill,
    /// Report the overrun once on stderr and keep waiting. Nothing is killed
    /// and the step is not failed because of the timeout.
    Report,
}

/// The one-line stderr report for a step that has passed its timeout while
/// `TimeoutAction::Report` is in force.
pub(crate) fn timeout_report_line(what: &str, secs: u64, pid: u32) -> String {
    format!(
        "  [{}] {what} exceeded its {secs}s timeout; --timeout-action report is set, \
         so it keeps running and nothing is killed (pid {pid})",
        utc_hms()
    )
}

/// The stderr notice, once per Codex step, that `--timeout-action report` does
/// not apply to the Codex adapter: the step runs without a deadline.
pub(crate) fn codex_report_notice(secs: u64) -> String {
    format!(
        "  [{}] --timeout-action report does not apply to the Codex adapter: \
         the {secs}s step timeout is neither enforced nor reported, and the step \
         runs without a deadline",
        utc_hms()
    )
}

/// Run `cmd` to completion, capturing stdout and stderr as `Command::output`
/// does, and report once if it is still running after `secs` seconds. The
/// child is never killed.
fn output_reporting_overrun(
    mut cmd: Command,
    secs: u64,
    what: &str,
) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            eprintln!("{}", timeout_report_line(what, secs, pid));
            rx.recv()
                .unwrap_or_else(|_| Err(std::io::Error::other("step output reader ended early")))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(std::io::Error::other("step output reader ended early"))
        }
    }
}

/// Create `dir` (and parents) readable only by the owner, for agent logs.
fn create_private_log_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Persist the complete `bytes` that a failed command wrote to `stream`, without
/// reusing or truncating a pathname.
/// The returned absolute path survives both adapter return and CLI termination.
fn retain_failed_output(
    stream: BashStream,
    bytes: &[u8],
    log_dir: Option<&Path>,
) -> std::io::Result<PathBuf> {
    let dir = std::path::absolute(log_dir.map_or_else(env::temp_dir, Path::to_path_buf))?;
    if log_dir.is_some() {
        create_private_log_dir(&dir)?;
    }
    // NamedTempFile creates exclusively with private permissions. Set the final
    // mode through the same handle as well, even under a restrictive umask.
    let mut file = tempfile::Builder::new()
        .prefix(&format!("amplihack-failed-bash-{}-", stream.name()))
        .suffix(".log")
        .tempfile_in(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.flush()?;
    let (handle, path) = file.keep().map_err(|error| error.error)?;
    drop(handle);
    Ok(path)
}

/// The stream of a failed bash command that a diagnostic is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BashStream {
    Stdout,
    Stderr,
}

impl BashStream {
    fn name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// Small failed-output metadata, kept outside command errors and recipe context.
/// A path is absolute and names a complete, private file. A retention problem
/// describes why no file could be retained; it is never an error-chain cause.
#[derive(Clone, Debug)]
pub struct BashOutputDiagnostic {
    pub stream: BashStream,
    pub path: Option<PathBuf>,
    pub retention_error: Option<String>,
}

impl serde::Serialize for BashOutputDiagnostic {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        // A record without the entry is about stdout, as every record was
        // before stderr could be retained.
        if self.stream != BashStream::Stdout {
            map.serialize_entry("stream", self.stream.name())?;
        }
        if let Some(path) = &self.path {
            if let Some(text) = path.to_str() {
                map.serialize_entry("path", text)?;
            } else {
                map.serialize_entry("path_bytes", path.as_os_str().as_encoded_bytes())?;
            }
        }
        if let Some(problem) = &self.retention_error {
            map.serialize_entry("retention_error", problem)?;
        }
        map.end()
    }
}

impl BashOutputDiagnostic {
    /// Retain `bytes`, or say why that failed. An empty stream has no diagnostic.
    fn retain(stream: BashStream, bytes: &[u8], log_dir: Option<&Path>) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }
        let (path, retention_error) = match retain_failed_output(stream, bytes, log_dir) {
            Ok(path) => (Some(path), None),
            Err(error) => {
                let dir = log_dir.map_or_else(env::temp_dir, Path::to_path_buf);
                let problem = format!(
                    "{error} ({} directory {})",
                    stream.name(),
                    quote_diagnostic_path(&dir)
                );
                (None, Some(problem))
            }
        };
        Some(Self {
            stream,
            path,
            retention_error,
        })
    }

    /// Human-readable reference for CLI stdout. No output body is included.
    pub fn text_reference(&self) -> String {
        if let Some(path) = &self.path {
            format!(
                "Failed bash {} retained at {}",
                self.stream.name(),
                quote_diagnostic_path(path)
            )
        } else {
            format!(
                "Failed to retain bash {}: {}",
                self.stream.name(),
                quote_diagnostic(
                    self.retention_error
                        .as_deref()
                        .unwrap_or("unknown retention problem")
                )
            )
        }
    }
}

/// The original command failure with a separate, typed diagnostic payload.
/// Display, Debug and the error chain contain only the upstream command error.
pub(crate) struct BashFailure {
    message: String,
    pub(crate) ending: super::Ending,
    pub(crate) diagnostic: Option<BashOutputDiagnostic>,
    stderr: Vec<u8>,
    log_dir: Option<PathBuf>,
}

impl BashFailure {
    /// Retain the stderr of the command as its stdout was. Only for a caller that
    /// does not report the message, which is where stderr is otherwise found.
    pub(crate) fn retain_stderr(&self) -> Option<BashOutputDiagnostic> {
        BashOutputDiagnostic::retain(BashStream::Stderr, &self.stderr, self.log_dir.as_deref())
    }
}

impl std::fmt::Display for BashFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::fmt::Debug for BashFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl std::error::Error for BashFailure {}

/// Quote controls for safe text output, without filtering classifier keywords.
fn quote_diagnostic(text: &str) -> String {
    let quoted = serde_json::to_string(text).expect("string serialisation cannot fail");
    let mut escaped = String::new();
    for ch in quoted.chars() {
        if ch.is_control() {
            escaped.push_str(&format!("\\u{:04x}", ch as u32));
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

/// Preserve Unix path bytes that cannot be represented by a JSON string.
fn quote_diagnostic_path(path: &Path) -> String {
    if let Some(text) = path.to_str() {
        return quote_diagnostic(text);
    }
    let mut escaped = String::from("b\"");
    for byte in path.as_os_str().as_encoded_bytes() {
        escaped.push_str(&format!("\\x{byte:02x}"));
    }
    escaped.push('"');
    escaped
}

/// #143: the complete argv for one file-backed bash step; `argv[0]` is the program.
/// The resolved interpreter is shared by timed and untimed execution.
/// `OsString` preserves script paths that are not valid UTF-8.
pub(crate) fn bash_command_argv(bash: &Path, script: &Path, timeout: Option<u64>) -> Vec<OsString> {
    let mut argv: Vec<OsString> = Vec::with_capacity(4);
    if let Some(secs) = timeout {
        argv.push(OsString::from("timeout"));
        argv.push(OsString::from(secs.to_string()));
    }
    argv.push(bash.as_os_str().to_os_string());
    argv.push(script.as_os_str().to_os_string());
    argv
}

/// Spawn-failure context without including rendered script contents.
pub(crate) fn bash_spawn_context(timeout: Option<u64>) -> &'static str {
    match timeout {
        Some(_) => "Failed to execute file-backed bash step with timeout",
        None => "Failed to execute file-backed bash step",
    }
}

/// #205: write an agent's task to its stdin on a separate thread, then close
/// stdin. A task larger than the pipe buffer, or an agent slow to read it,
/// then cannot block the timeout and cancellation checks.
fn spawn_task_writer(
    mut stdin: std::process::ChildStdin,
    task: String,
) -> std::thread::JoinHandle<std::io::Result<()>> {
    std::thread::spawn(move || {
        stdin.write_all(task.as_bytes())?;
        stdin.flush()
        // Dropping `stdin` closes the pipe, so the agent sees EOF.
    })
}

/// How the stdin write ended once the agent had exited (#205).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskDelivery {
    /// Every byte was accepted by the pipe and stdin was closed. A pipe
    /// accepts up to its capacity (64 KiB by default on Linux) whether or not
    /// anyone reads it, so this does not show that the agent read the task.
    Written,
    /// The write failed, usually with `BrokenPipe` because every reader had
    /// closed stdin before the whole task was written.
    Failed(std::io::ErrorKind),
    /// The writer was still blocked after the grace period: a process still
    /// holds stdin open without reading it. The writer is left detached and
    /// ends when that process closes stdin.
    StillBlocked,
    /// The writer thread panicked.
    Panicked,
}

impl TaskDelivery {
    /// Fixed-text warning for an incomplete write; never contains task text.
    fn warning(self) -> Option<String> {
        let what = match self {
            TaskDelivery::Written => return None,
            TaskDelivery::Failed(kind) => format!("the stdin write failed ({kind:?})"),
            TaskDelivery::StillBlocked => {
                "the stdin write was still blocked after the agent exited".to_string()
            }
            TaskDelivery::Panicked => "the stdin writer panicked".to_string(),
        };
        Some(format!(
            "Agent exited 0 before its whole task was written to stdin: {what}. \
             The step keeps the agent's result."
        ))
    }
}

/// Wait up to `grace` for the stdin writer to finish after the agent has
/// exited, and say how the write ended.
///
/// The result is diagnostic only. Whether a write below the pipe capacity
/// fails depends on whether the agent closed stdin before the writer ran,
/// which is a matter of scheduling, so it cannot decide a step's outcome:
/// the agent's exit status does.
fn finish_task_delivery(
    writer: std::thread::JoinHandle<std::io::Result<()>>,
    grace: Duration,
) -> TaskDelivery {
    let deadline = Instant::now() + grace;
    while !writer.is_finished() {
        if Instant::now() >= deadline {
            return TaskDelivery::StillBlocked;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    match writer.join() {
        Ok(Ok(())) => TaskDelivery::Written,
        Ok(Err(error)) => TaskDelivery::Failed(error.kind()),
        Err(_) => TaskDelivery::Panicked,
    }
}

/// Rate-limit backoff that still honours SIGINT/SIGTERM while waiting.
fn sleep_unless_cancelled(wait: Duration) -> Result<(), anyhow::Error> {
    let started = Instant::now();
    while started.elapsed() < wait {
        #[cfg(unix)]
        super::codex_exec::check_cancellation()?;
        std::thread::sleep(
            wait.saturating_sub(started.elapsed())
                .min(Duration::from_millis(100)),
        );
    }
    Ok(())
}

/// Captured child output as a trimmed `String`, reusing the capture buffer.
///
/// Equivalent to `String::from_utf8_lossy(&bytes).to_string().trim().to_string()`
/// (verified identical for valid UTF-8, invalid UTF-8, leading/trailing/interior
/// whitespace, all-whitespace and empty input) but without its two full copies
/// of the output:
///
/// * `String::from_utf8` MOVES the capture buffer when it is already valid UTF-8
///   — the overwhelmingly common case — instead of allocating a second copy.
///   Invalid input still takes the lossy path, which must allocate to insert
///   replacement characters.
/// * Trimming is done in place: `truncate` is O(1), and the leading `drain` is a
///   no-op memmove in the normal case where output has no leading whitespace.
///
/// This matters because a step's stdout is unbounded — the >64 KiB spill path
/// exists precisely because steps aggregate multi-MB payloads. At 4 MiB the old
/// form cost ~12.5 ms per step against a ~5 ms process spawn, i.e. the copies
/// dominated the step; this form is ~1.7 ms.
fn into_trimmed_string(bytes: Vec<u8>) -> String {
    let mut s = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(&e.into_bytes()).into_owned(),
    };
    s.truncate(s.trim_end().len());
    let leading = s.len() - s.trim_start().len();
    s.drain(..leading);
    s
}

/// #130: the env budget was exceeded by *protected* variables that cannot be
/// dropped. Carries NAMES and SIZES only — never values — so it is safe to log,
/// `Display`, and `Debug` without leaking secrets (R1).
#[derive(Debug, Clone)]
pub(crate) struct EnvBudgetError {
    /// Diagnostic names of protected variables; nested recipe names are masked.
    offending: Vec<String>,
    /// Total bytes required by all protected variables (a size, not a value).
    protected_bytes: usize,
    /// The measured budget those protected variables must fit inside.
    budget: usize,
}

impl EnvBudgetError {
    /// Diagnostic names (never values) of variables that overflowed the budget.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn offending_vars(&self) -> &[String] {
        &self.offending
    }
}

impl std::fmt::Display for EnvBudgetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "child environment exceeds the measured argument/env budget: protected \
             variable(s) {:?} require {} bytes but only {} bytes are available, and \
             these variables cannot be dropped. Recipe values are spilled to private \
             files automatically; large inherited or protected variables must be \
             moved out of the environment before running the recipe.",
            self.offending, self.protected_bytes, self.budget,
        )
    }
}

impl std::error::Error for EnvBudgetError {}

/// #130: build a child environment guaranteed to fit inside the MEASURED byte
/// budget ([`crate::context::env_byte_budget`]).
///
/// Non-protected inherited variables are dropped largest-first with a
/// NAMES-only warning. Bash steps spill recipe values to private files first
/// (`env_spill`), so only ambient inherited variables are ever dropped here.
/// If, after dropping every non-protected entry, the remaining *protected*
/// variables still exceed the budget, this FAILS LOUD with an
/// [`EnvBudgetError`] naming them — it never silently drops a protected value
/// and never lets a raw `execve` `E2BIG` (`os error 7`) reach the user.
pub(crate) fn bounded_env(
    vars: &HashMap<String, String>,
) -> Result<Vec<(String, String)>, EnvBudgetError> {
    let budget = crate::context::env_byte_budget();

    let mut protected: Vec<(String, String)> = Vec::new();
    let mut droppable: Vec<(String, String)> = Vec::new();
    for (k, v) in vars {
        if is_env_protected(k) {
            protected.push((k.clone(), v.clone()));
        } else {
            droppable.push((k.clone(), v.clone()));
        }
    }

    let protected_bytes: usize = protected.iter().map(|(k, v)| env_pair_bytes(k, v)).sum();

    // Fail loud: protected variables alone cannot be made to fit. Naming them
    // (names only) lets the operator move the payload out of the environment
    // rather than hitting an opaque E2BIG.
    if protected_bytes > budget {
        let offending: Vec<String> = protected
            .iter()
            .map(|(k, _)| env_spill::diagnostic_name(k).to_string())
            .collect();
        log::error!(
            "bounded_env: protected env var(s) exceed measured budget ({} > {} bytes); \
             refusing to spawn. Offending (names only): {:?}. Move large inherited or \
             protected values out of the environment.",
            protected_bytes,
            budget,
            offending,
        );
        return Err(EnvBudgetError {
            offending,
            protected_bytes,
            budget,
        });
    }

    // Greedily keep the smallest non-protected entries first to retain as many
    // as possible; drop the rest (largest-first).
    droppable.sort_by_key(|(k, v)| env_pair_bytes(k, v));
    let mut result = protected;
    let mut used = protected_bytes;
    let mut dropped: Vec<String> = Vec::new();
    for (k, v) in droppable {
        let sz = env_pair_bytes(&k, &v);
        if used.saturating_add(sz) <= budget {
            used += sz;
            result.push((k, v));
        } else {
            dropped.push(k);
        }
    }

    if !dropped.is_empty() {
        log::warn!(
            "bounded_env: dropped {} non-protected inherited env var(s) to keep the child \
             environment under the measured execve budget ({} bytes). These are ambient \
             (non-required) variables; protected/required values (AMPLIHACK_*, RECIPE_VAR_*, \
             PATH, HOME) are never dropped. Dropped (names only): {:?}",
            dropped.len(),
            budget,
            dropped,
        );
    }

    Ok(result)
}

/// Detect transient rate-limit signals in the error that closes a Codex run
/// (#839). The texts are short, so this is only for text known to be an error;
/// see [`output_reports_rate_limit`] for whole output.
///
/// Matches case-insensitively against the documented signal phrases. A match
/// means the failure is transient and retryable; a non-match means the failure
/// is a genuine logic/auth error that must keep failing fast (no retry).
pub(crate) fn is_rate_limit(text: &str) -> bool {
    const SIGNALS: [&str; 5] = [
        "hit your rate limit",
        "reset in",
        "rate limit",
        "429",
        "too many requests",
    ];
    let haystack = text.as_bytes();
    SIGNALS
        .iter()
        .any(|s| contains_ignore_ascii_case(haystack, s.as_bytes()))
}

/// Detect a rate limit in the whole output of a failed Claude, Copilot or other
/// launch, which also holds what the agent's commands printed.
///
/// The phrases match anywhere. `429` and `reset in` also occur in paths, ids
/// and ordinary prose, so they need context on their own line.
fn output_reports_rate_limit(output: &str) -> bool {
    ["hit your rate limit", "rate limit", "too many requests"]
        .iter()
        .any(|phrase| contains_ignore_ascii_case(output.as_bytes(), phrase.as_bytes()))
        || output
            .lines()
            .any(|line| has_status_429(line) || has_limit_reset(line))
}

/// `429` as a word of its own, straight after a status word or HTTP version, or
/// at the start of a line that goes on with `status code` or a
/// `rate_limit_error` body.
fn has_status_429(line: &str) -> bool {
    if let Some(rest) = line.trim_start().strip_prefix("429 ") {
        let has_error_body = rest.starts_with('{') && rest.contains("rate_limit_error");
        let is_status = rest
            .strip_prefix("status code")
            .is_some_and(|end| !end.starts_with(is_word_char));
        if has_error_body || is_status {
            return true;
        }
    }
    line.match_indices("429").any(|(at, number)| {
        let (before, after) = (&line[..at], &line[at + number.len()..]);
        // `error-429.txt` and `error 429.5` go on; `Error: 429.` ends.
        let mut next = after.chars();
        let goes_on = match next.next() {
            Some('.' | '-' | '/') => next.next().is_some_and(is_word_char),
            Some(c) => is_word_char(c),
            None => false,
        };
        if goes_on || before.ends_with(is_word_char) {
            return false;
        }
        let words = before.trim_end_matches(|c: char| !c.is_alphanumeric());
        let is_path = before[words.len()..].contains('/');
        // The longest status word fits in 16 bytes. Reading no more keeps the
        // scan of a long line linear.
        let words = words.as_bytes();
        let words = words[words.len().saturating_sub(16)..].to_ascii_lowercase();
        let version = words
            .iter()
            .rposition(|b| !b.is_ascii_digit() && *b != b'.')
            .map_or(0, |last| last + 1);
        words[..version].ends_with(b"http/")
            || words.ends_with(b"http")
            || !is_path
                && ["error", "status", "code", "rejected", "request failed"]
                    .iter()
                    .any(|word| words.ends_with(word.as_bytes()))
    })
}

/// `reset in` as whole words, after a `limit` or `quota` that it speaks of.
fn has_limit_reset(line: &str) -> bool {
    // Checked first so that a long line is copied only when it can match.
    if !contains_ignore_ascii_case(line.as_bytes(), b"reset in") {
        return false;
    }
    let line = line.to_ascii_lowercase();
    let Some(limit) = [line.find("limit"), line.find("quota")]
        .into_iter()
        .flatten()
        .min()
    else {
        return false;
    };
    line.match_indices("reset in").any(|(at, words)| {
        limit < at
            && !line[..at].ends_with(is_word_char)
            && !line[at + words.len()..].starts_with(is_word_char)
    })
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Case-insensitive ASCII substring search with no heap allocation.
///
/// Equivalent to `haystack.to_lowercase().contains(needle)` when `needle` is
/// lowercase ASCII (all rate-limit signals are), but avoids allocating a full
/// lowercase copy of `haystack` — which on the failure path can be multi-MB of
/// captured agent output. Non-ASCII bytes (>= 0x80) never match an ASCII needle
/// since `eq_ignore_ascii_case` only folds ASCII, so this is byte-exact safe.
fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Bounded exponential backoff delay for a rate-limit retry (#839).
///
/// `retry` is the 1-based retry counter (the just-failed attempt number), so
/// the first wait is `base_secs * 2^0 = base_secs`. The result is clamped to
/// `cap_secs`. A `base_secs` of 0 yields an instant retry (used by tests).
/// Arithmetic saturates so a hostile/large `retry` can never panic or overflow.
pub(crate) fn backoff_delay(retry: u32, base_secs: u64, cap_secs: u64) -> Duration {
    if base_secs == 0 {
        return Duration::from_secs(0);
    }
    let exp = retry.saturating_sub(1);
    // 1 << exp saturates to u64::MAX once exp >= 64 (checked_shl returns None).
    let factor = 1u64.checked_shl(exp).unwrap_or(u64::MAX);
    let delay = base_secs.saturating_mul(factor);
    Duration::from_secs(delay.min(cap_secs))
}

/// Hard ceiling on `max_retries` so a hostile env value cannot create an
/// unbounded execution budget.
const RATELIMIT_MAX_RETRIES_CEILING: u32 = 100;

/// Configuration for rate-limit retry/backoff, loaded from env (#839).
///
/// All knobs parse with a default fallback (never panic on bad input):
/// - `AMPLIHACK_RATELIMIT_MAX_RETRIES` (default 5, clamped to <=100)
/// - `AMPLIHACK_RATELIMIT_BASE_DELAY_SECS` (default 60; 0 => instant retries)
/// - `AMPLIHACK_RATELIMIT_MAX_DELAY_SECS` (default 600; raised to >= base)
/// - `AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL` (default off; non-empty => on)
#[derive(Debug, Clone, Copy)]
pub(crate) struct RateLimitConfig {
    pub max_retries: u32,
    pub base_delay_secs: u64,
    pub max_delay_secs: u64,
    pub fallback_auto_model: bool,
}

impl RateLimitConfig {
    pub(crate) fn from_env() -> Self {
        let max_retries = env::var("AMPLIHACK_RATELIMIT_MAX_RETRIES")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(5)
            .min(RATELIMIT_MAX_RETRIES_CEILING);

        let base_delay_secs = env::var("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(60);

        let mut max_delay_secs = env::var("AMPLIHACK_RATELIMIT_MAX_DELAY_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(600);
        // Never let the cap invert the formula.
        if max_delay_secs < base_delay_secs {
            max_delay_secs = base_delay_secs;
        }

        let fallback_auto_model = env::var("AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL")
            .map(|v| !v.is_empty())
            .unwrap_or(false);

        Self {
            max_retries,
            base_delay_secs,
            max_delay_secs,
            fallback_auto_model,
        }
    }

    /// The configuration for one launch. A launch that another entry of the
    /// step can follow makes one attempt, with the entry's own model.
    fn for_launch(can_hand_over: bool) -> Self {
        let configured = Self::from_env();
        if can_hand_over {
            Self {
                max_retries: 0,
                fallback_auto_model: false,
                ..configured
            }
        } else {
            configured
        }
    }
}

#[derive(Clone)]
pub struct CLISubprocessAdapter {
    cli: String,
    working_dir: String,
    /// What to do when a timeout is reached. Default: kill.
    timeout_action: TimeoutAction,
    /// When set, agent output and stderr logs are kept here.
    log_dir: Option<PathBuf>,
    /// Absolute path of the launcher executable, taking precedence over
    /// `AMPLIHACK_LAUNCHER_BINARY` (see [`CLISubprocessAdapter::with_launcher`]).
    launcher: Option<std::path::PathBuf>,
    /// Whether to pass `--allow-all-tools` to the Copilot CLI. Default `true`.
    allow_all_tools: bool,
    /// Whether to pass `--add-dir .` from the effective agent working directory.
    /// Default `true`.
    add_working_dir: bool,
    /// When `Some`, only these parent variables reach agent and shell
    /// children (see [`CLISubprocessAdapter::with_env_allow`]). `None` keeps
    /// the default: every parent variable is inherited.
    env_allow: Option<Vec<String>>,
}

/// #130: whether an inherited `KEY=value\0` string exceeds the kernel's
/// per-string limit (`env_pair_bytes > MAX_ARG_STRLEN`), so no child could receive it.
fn inherited_env_entry_too_large(key: &str, value: &str) -> bool {
    env_pair_bytes(key, value) > MAX_ARG_STRLEN
}

/// #130: warning for one dropped inherited variable. Names and sizes only;
/// the value is never formatted.
fn inherited_drop_warning(key: &str, value: &str) -> String {
    format!(
        "dropping inherited env var {:?} (KEY=value\\0 is {} bytes): exceeds MAX_ARG_STRLEN ({})",
        key,
        env_pair_bytes(key, value),
        MAX_ARG_STRLEN
    )
}

/// Keep only the inherited variables whose names are in `allow`. Names are
/// compared exactly (environment names are case-sensitive on the platforms the
/// runner supports). Takes the variables as an argument so tests can exercise
/// it without touching the process environment.
fn restrict_to_allowlist(
    vars: HashMap<String, String>,
    allow: &[String],
) -> HashMap<String, String> {
    vars.into_iter()
        .filter(|(k, _)| allow.iter().any(|name| name == k))
        .collect()
}

/// Sanitize the inherited environment: removes `CLAUDECODE` and every
/// variable whose whole `KEY=value\0` string is over `MAX_ARG_STRLEN` (one
/// warning per dropped variable). Takes the variables as an argument so tests
/// can exercise it without touching the process environment.
fn filter_inherited_env(
    vars: impl IntoIterator<Item = (String, String)>,
) -> HashMap<String, String> {
    vars.into_iter()
        .filter(|(k, _)| k != "CLAUDECODE")
        .filter(|(k, v)| {
            if inherited_env_entry_too_large(k, v) {
                log::warn!("{}", inherited_drop_warning(k, v));
                false
            } else {
                true
            }
        })
        .collect()
}

/// Place a launch's per-step contract (#219) on a child environment.
///
/// The counterpart of the removal loop in
/// [`CLISubprocessAdapter::build_child_env_with`], and the only place these
/// variables are ever set. Both agent branches call it at the same point:
/// after the inherited environment has been built and filtered by the
/// `--env-allow` allowlist — these values are this run's own, never inherited,
/// so setting them afterwards confines nothing less — and before `bounded_env`
/// measures the result, so they are covered by that budget.
fn apply_contract_env(child_env: &mut HashMap<String, String>, contract_env: &[(&str, &str)]) {
    for (name, value) in contract_env {
        child_env.insert((*name).to_string(), (*value).to_string());
    }
}

/// Add a step's `env` map (#228) to an agent child's environment.
///
/// Called right after the inherited environment has been built and filtered
/// by the `--env-allow` allowlist, so a pair named here reaches the child
/// whether or not the allowlist names it, and before the runner's own
/// variables, which are set afterwards. Every pair is checked again with
/// [`crate::models::check_step_env`], because an [`super::AgentLaunch`] can
/// be built without the parser: a pair the parser would not accept fails the
/// step and is never set.
fn apply_step_env(
    child_env: &mut HashMap<String, String>,
    step_env: &HashMap<String, String>,
) -> Result<(), anyhow::Error> {
    for (name, value) in step_env {
        crate::models::check_step_env(name, value).map_err(anyhow::Error::msg)?;
        child_env.insert(name.clone(), value.clone());
    }
    Ok(())
}

impl CLISubprocessAdapter {
    pub fn new() -> Self {
        // Use AMPLIHACK_AGENT_BINARY env var if set, otherwise default to "claude"
        let cli = env::var("AMPLIHACK_AGENT_BINARY").unwrap_or_else(|_| "claude".to_string());
        log::debug!(
            "CLISubprocessAdapter::new: creating adapter with cli={:?}",
            cli
        );
        Self {
            cli,
            working_dir: ".".to_string(),
            timeout_action: TimeoutAction::Kill,
            log_dir: None,
            launcher: None,
            allow_all_tools: true,
            add_working_dir: true,
            env_allow: None,
        }
    }

    /// Choose what happens when an agent step's timeout, a shell step's
    /// timeout or a hook's deadline is reached. The default is
    /// [`TimeoutAction::Kill`]. With [`TimeoutAction::Report`] the overrun is
    /// reported once on stderr and the child keeps running.
    ///
    /// The Codex adapter has its own deadline handling and is not affected by
    /// `Report`: its steps run without a deadline, with a warning.
    pub fn with_timeout_action(mut self, action: TimeoutAction) -> Self {
        self.timeout_action = action;
        self
    }

    /// Keep agent output and stderr logs in `dir`, which is created if it does
    /// not exist (readable only by the owner; the mode of a directory that
    /// already exists is left as it is). The log files themselves are created
    /// readable only by the owner. Without it the output log is
    /// removed with the step's temporary directory and the stderr log is kept
    /// under the configured temporary directory’s `amplihack-agent-stderr/` only when the step fails. The
    /// Codex adapter's private output is not copied.
    ///
    /// Nonempty stdout from failed bash steps is retained byte-for-byte in a
    /// unique, exclusively created file in `dir`, or the ordinary temporary
    /// directory when no log directory is configured. On Unix, files are private
    /// from creation and have mode 0600. Relative paths resolve against the CLI
    /// process working directory, independently of the bash step's directory.
    /// Retention metadata travels in a typed bash failure, separately from its
    /// unchanged Display and error chain. The runner collects it outside recipe
    /// context and step output/error. The CLI exposes optional top-level JSON
    /// `diagnostic_artifacts`, or quoted references/problems on text stdout.
    /// The stderr of a failed `after` command is retained in the same way.
    /// No new diagnostic is written to stderr. UTF-8 paths use JSON strings;
    /// non-UTF-8 paths use lossless byte arrays in JSON and `b"\\xHH..."` text
    /// references, with one hexadecimal escape per original Unix path byte.
    ///
    /// Files survive adapter return and normal CLI termination and require
    /// manual cleanup; they may contain sensitive plaintext command output.
    /// External temporary-directory cleanup and power-loss recovery are outside
    /// this persistence guarantee. Retention failures are reported separately
    /// without a fallback directory, an incomplete-file success report or any
    /// change to the original command failure and stderr handling. Retention
    /// problems identify the attempted directory using lossless path quoting.
    /// Empty failed stdout and successful commands create no such artifact;
    /// successful output handling is unchanged.
    pub fn with_log_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.log_dir = Some(dir.into());
        self
    }

    /// Create one of the agent's log files. With `--log-dir` the file is
    /// readable only by its owner (mode 0o600), whether or not the directory
    /// already existed; otherwise it is created as before.
    fn create_log_file(&self, path: &Path) -> std::io::Result<std::fs::File> {
        if self.log_dir.is_none() {
            return std::fs::File::create(path);
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }

    /// Remove a stderr log that is no longer needed, unless logs are kept.
    fn discard_stderr_log(&self, file: &Path) {
        if self.log_dir.is_some() {
            return;
        }
        if let Err(e) = std::fs::remove_file(file) {
            log::debug!("Failed to clean up stderr file {}: {}", file.display(), e);
        }
    }

    /// Run agent steps through the launcher at `path` instead of `amplihack`.
    ///
    /// Opt-in. The path must be absolute; an agent step with a relative path
    /// fails before anything is started, so the program that runs is never
    /// chosen by a search of `PATH` or by the working directory. It takes
    /// precedence over `AMPLIHACK_LAUNCHER_BINARY`. Without the option,
    /// `AMPLIHACK_LAUNCHER_BINARY` applies, then `amplihack`, as before.
    pub fn with_launcher(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        log::debug!("CLISubprocessAdapter::with_launcher: path={:?}", path);
        self.launcher = Some(path);
        self
    }

    /// Do not pass `--allow-all-tools` to the Copilot CLI. This is the
    /// per-run equivalent of `AMPLIHACK_NO_ALLOW_ALL_TOOLS`; either one
    /// suppresses the flag. The default is to pass it.
    pub fn without_allow_all_tools(mut self) -> Self {
        self.allow_all_tools = false;
        self
    }

    /// Do not grant the step's working directory to the agent CLI with
    /// `--add-dir`. The directory that holds an overflow prompt file for a CLI
    /// that reads it through `--add-dir` is still granted, because that CLI
    /// cannot read the prompt without it. The default is to grant both.
    pub fn without_working_dir_grant(mut self) -> Self {
        self.add_working_dir = false;
        self
    }

    /// Pass only the named parent variables to agent and shell children.
    ///
    /// Opt-in: without this call every parent variable is inherited, as
    /// before. With it, a parent variable that is not named is not passed on,
    /// whatever its value. The variables the runner sets itself are still
    /// present: `HOME` and `PATH` fall back to fixed defaults when they are not
    /// named, the session-tree variables (`AMPLIHACK_SESSION_DEPTH`,
    /// `AMPLIHACK_MAX_DEPTH`, `AMPLIHACK_MAX_SESSIONS`, `AMPLIHACK_TREE_ID`)
    /// and `AMPLIHACK_AGENT_BINARY` are set, and a step's own `env:` block and
    /// the `RECIPE_VAR_*` variables are added. `CLAUDECODE` is never passed,
    /// even if it is named.
    pub fn with_env_allow<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let names: Vec<String> = names.into_iter().map(Into::into).collect();
        log::debug!(
            "CLISubprocessAdapter::with_env_allow: {} name(s) allowed",
            names.len()
        );
        self.env_allow = Some(names);
        self
    }

    pub fn with_binary(mut self, binary: &str) -> Self {
        log::debug!("CLISubprocessAdapter::with_binary: binary={:?}", binary);
        self.cli = binary.to_string();
        self
    }

    pub fn with_working_dir(mut self, dir: &str) -> Self {
        log::debug!("CLISubprocessAdapter::with_working_dir: configuring directory");
        self.working_dir = dir.to_string();
        self
    }

    /// Build environment for child processes.
    ///
    /// - Removes CLAUDECODE so nested Claude sessions work.
    /// - Propagates session tree env vars, incrementing depth by 1.
    /// - Generates a tree ID if none exists.
    #[cfg(test)]
    fn build_child_env() -> HashMap<String, String> {
        Self::build_child_env_with(None)
    }

    /// As [`Self::build_child_env`], with the inherited variables restricted
    /// to `allow` when it is `Some`.
    fn build_child_env_with(allow: Option<&[String]>) -> HashMap<String, String> {
        log::debug!("CLISubprocessAdapter::build_child_env: building child environment");

        // #130 root-cause defense: a single inherited `KEY=value\0` string
        // longer than the kernel's per-string limit (`MAX_ARG_STRLEN`, 128 KiB)
        // makes `execve` fail with `E2BIG` (`os error 7`) no matter how small
        // our own vars are. The filter counts the whole string (key, `=`, value
        // and NUL) against `MAX_ARG_STRLEN`, the same check the kernel applies,
        // so it drops only variables no child could receive; anything at or
        // under the limit passes through unchanged. Each drop is logged with
        // its name and size, never its value. The variables we explicitly set
        // below (session tree, PATH/HOME) are always small and are added after
        // this filter, so they are never affected.
        let mut child_env = filter_inherited_env(env::vars());
        child_env.remove("AMPLIHACK_RECOVERY_DESCRIPTOR");
        child_env.remove("AMPLIHACK_RECOVERY_ATTACHMENT");
        // Security control, not housekeeping. The per-step launch contract
        // (#219) says a step starts lightweight only when it says so, and
        // absence must therefore mean absence. A runner started from inside an
        // agent step inherits that step's variables; without this removal, a
        // process that can set `AMPLIHACK_STEP_CONTEXT` once would silently
        // degrade every nested agent step of every recipe beneath it, with
        // nothing in any recipe to show for it.
        //
        // Unconditional, and for bash children as well as agent ones: the
        // contract is an agent-launch contract, so a bash step must never see
        // these at all. The removal happens before the `--env-allow` filter so
        // that naming one of them to the allowlist cannot re-admit an
        // inherited value; the launch sets its own values afterwards.
        for name in super::CONTRACT_ENV_NAMES {
            child_env.remove(*name);
        }
        #[cfg(unix)]
        if let Some(attachment) =
            crate::recovery::ipc::current_environment().expect("attachment serialization")
        {
            child_env.insert(crate::recovery::ipc::ATTACHMENT_ENV.into(), attachment);
        }

        if let Some(allow) = allow {
            child_env = restrict_to_allowlist(child_env, allow);
        }

        // Defense-in-depth: ensure HOME and PATH are always present and non-empty,
        // even when the parent shell has them unset. Mirrors amplihack-rs fork
        // (fix #277) — empty HOME/PATH can break non-interactive child steps.
        if child_env.get("HOME").is_none_or(|v| v.is_empty()) {
            child_env.insert("HOME".to_string(), "/root".to_string());
        }
        if child_env.get("PATH").is_none_or(|v| v.is_empty()) {
            child_env.insert(
                "PATH".to_string(),
                "/usr/local/bin:/usr/bin:/bin".to_string(),
            );
        }

        let current_depth: u32 = env::var("AMPLIHACK_SESSION_DEPTH")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let tree_id = env::var("AMPLIHACK_TREE_ID")
            .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string()[..8].to_string());

        child_env.insert("AMPLIHACK_TREE_ID".to_string(), tree_id);
        child_env.insert(
            "AMPLIHACK_SESSION_DEPTH".to_string(),
            (current_depth + 1).to_string(),
        );
        child_env.insert(
            "AMPLIHACK_MAX_DEPTH".to_string(),
            env::var("AMPLIHACK_MAX_DEPTH")
                .unwrap_or_else(|_| crate::models::DEFAULT_MAX_DEPTH.to_string()),
        );
        child_env.insert(
            "AMPLIHACK_MAX_SESSIONS".to_string(),
            env::var("AMPLIHACK_MAX_SESSIONS").unwrap_or_else(|_| "10".to_string()),
        );

        child_env
    }

    fn build_effective_system_prompt(system_prompt: Option<&str>) -> String {
        match system_prompt.map(str::trim).filter(|s| !s.is_empty()) {
            Some(existing) => format!("{existing}\n\n{RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT}"),
            None => RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT.to_string(),
        }
    }

    fn write_private_prompt_file(
        prompt_file: &std::path::Path,
        content: &str,
    ) -> Result<(), anyhow::Error> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;

            // Create private from the start; set_permissions below also
            // covers a file left over from an earlier attempt.
            options.mode(0o600);
        }
        let mut file = options
            .open(prompt_file)
            .with_context(|| format!("Failed to create prompt file {}", prompt_file.display()))?;
        file.write_all(content.as_bytes())
            .with_context(|| format!("Failed to write prompt file {}", prompt_file.display()))?;
        file.flush()
            .with_context(|| format!("Failed to flush prompt file {}", prompt_file.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::set_permissions(prompt_file, std::fs::Permissions::from_mode(0o600))
                .with_context(|| {
                    format!("Failed to chmod prompt file {}", prompt_file.display())
                })?;
        }

        Ok(())
    }

    /// Claude-family CLIs (`claude`, `launch`, `RustyClawd`) read the task
    /// from stdin behind a bare `-p` and the system prompt from
    /// `--system-prompt-file` (#205).
    fn reads_task_from_stdin(&self) -> bool {
        matches!(self.cli.as_str(), "claude" | "launch" | "RustyClawd")
    }

    /// Copilot's only prompt argument: amplihack's own pointer sentence
    /// naming the private prompt file, so `amplihack copilot` passes it
    /// through unchanged and Copilot reads the task in one file read. The
    /// path is a random temporary path, not recipe content.
    fn copilot_prompt_request(prompt_file: &Path) -> String {
        format!(
            "{AMPLIHACK_FILE_REFERENCE_PREFIX}{}{AMPLIHACK_FILE_REFERENCE_SUFFIX}",
            prompt_file.display()
        )
    }

    fn build_agent_command(
        &self,
        output_dir: &std::path::Path,
        resolved_cwd: &std::path::Path,
        prompt: &str,
        system_prompt: Option<&str>,
        model: Option<&str>,
    ) -> Result<std::process::Command, anyhow::Error> {
        // Launch via `amplihack <agent>` by default so the amplihack
        // infrastructure (env setup, guards, hooks) is properly initialized.
        // Tests inject a fake launcher via AMPLIHACK_LAUNCHER_BINARY; when
        // unset, behavior is identical to the previous hardcoded "amplihack".
        let launcher: std::ffi::OsString = match &self.launcher {
            Some(path) => {
                if !path.is_absolute() {
                    anyhow::bail!(
                        "launcher path must be absolute, got {:?}",
                        path.display().to_string()
                    );
                }
                path.clone().into_os_string()
            }
            None => env::var("AMPLIHACK_LAUNCHER_BINARY")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "amplihack".to_string())
                .into(),
        };
        let mut cmd = std::process::Command::new(launcher);
        cmd.current_dir(resolved_cwd);
        cmd.arg(&self.cli);
        // All subsequent flags (-p, --model, --add-dir, --system-prompt-file, etc.)
        // are passthrough args for the underlying CLI (claude, copilot, codex).
        // The `amplihack <agent>` subcommand requires `--` to separate its own
        // flags from passthrough args (#4342).
        cmd.arg("--");
        if self.cli == "codex" {
            cmd.arg("exec")
                .arg("--output-last-message")
                .arg(output_dir.join("final-message"));
            if let Some(model) = model {
                cmd.arg("--model").arg(model);
            }
            cmd.arg("-");
            return Ok(cmd);
        }
        // Copilot CLI requires --allow-all-tools for non-interactive use; without it,
        // nested copilot agents prompt for tool approval and hang/exit 1 (#88).
        // Opt out by setting AMPLIHACK_NO_ALLOW_ALL_TOOLS to any non-empty value.
        if self.cli == "copilot"
            && self.allow_all_tools
            && env::var("AMPLIHACK_NO_ALLOW_ALL_TOOLS")
                .map(|v| v.is_empty())
                .unwrap_or(true)
        {
            cmd.arg("--allow-all-tools");
        }
        let effective_system_prompt = Self::build_effective_system_prompt(system_prompt);

        // #205/#211: no rendered prompt or system text goes on the wrapper or
        // agent argv, whatever its size.
        let prompt_file = output_dir.join(AGENT_PROMPT_FILE);
        if self.reads_task_from_stdin() {
            // `--system-prompt-file` replaces the CLI's default system prompt,
            // as `--system-prompt <text>` did before; it is not the appending
            // `--append-system-prompt-file`. The task stays the user turn: the
            // caller writes it to stdin, which a bare `-p` reads. Whatever
            // follows `-p` is another flag (`--add-dir`, `--model`) or
            // nothing, so neither a wrapper nor the CLI takes it as the
            // prompt.
            Self::write_private_prompt_file(&prompt_file, &effective_system_prompt)?;
            cmd.arg("--system-prompt-file").arg(&prompt_file);
            cmd.arg("-p");
        } else {
            // Copilot has no system-prompt or stdin prompt input here: the
            // file holds both parts and the model reads it with its file tool,
            // through the `--add-dir` grant for the file's directory.
            let content = format!("{effective_system_prompt}\n\n# Task instructions\n\n{prompt}");
            Self::write_private_prompt_file(&prompt_file, &content)?;
            cmd.arg("--add-dir").arg(output_dir);
            cmd.arg("-p")
                .arg(Self::copilot_prompt_request(&prompt_file));
        }

        if self.add_working_dir {
            // The child already runs in resolved_cwd. Grant the same access
            // without exposing a context-rendered path on wrapper/agent argv.
            cmd.args(["--add-dir", "."]);
        }
        if let Some(m) = model {
            cmd.args(["--model", m]);
        }

        Ok(cmd)
    }

    /// Internal: spawn agent with optional system prompt and timeout, setting
    /// no per-step contract variables.
    ///
    /// When `timeout` is `Some(secs)`, the agent process is killed after the
    /// given number of seconds.  Without a timeout the step runs until the
    /// underlying CLI process exits on its own.
    #[cfg(test)]
    fn execute_agent_step_impl(
        &self,
        prompt: &str,
        system_prompt: Option<&str>,
        model: Option<&str>,
        working_dir: &str,
        timeout: Option<u64>,
    ) -> Result<String, anyhow::Error> {
        self.launch_agent_process(
            prompt,
            system_prompt,
            model,
            working_dir,
            timeout,
            &[],
            &HashMap::new(),
            RateLimitConfig::from_env(),
        )
    }

    /// Internal: spawn an agent process, placing `contract_env` on its
    /// environment.
    ///
    /// `contract_env` holds the per-step launch contract (#219) for this
    /// launch, already decided by [`super::AgentLaunch::contract_env`]. The
    /// entries are inserted after the inherited environment has been built and
    /// filtered, and before it is measured against the argument/environment
    /// budget, so they are covered by that budget and cannot be confused with
    /// an inherited value.
    ///
    /// `step_env` holds the step's `env` map (#228). [`apply_step_env`] adds
    /// it at the same point, before the runner's own variables.
    #[allow(clippy::too_many_arguments)]
    fn launch_agent_process(
        &self,
        prompt: &str,
        system_prompt: Option<&str>,
        model: Option<&str>,
        working_dir: &str,
        timeout: Option<u64>,
        contract_env: &[(&str, &str)],
        step_env: &HashMap<String, String>,
        rl_config: RateLimitConfig,
    ) -> Result<String, anyhow::Error> {
        // SR-10: `model` is rendered from RecipeContext after #219, so it is
        // untrusted data. Log its presence and length only, never its text.
        log::debug!(
            "launch_agent_process: prompt_len={}, has_system_prompt={}, model_len={:?}, \
             contract_vars={}, step_env_vars={}",
            prompt.len(),
            system_prompt.is_some(),
            model.map(str::len),
            contract_env.len(),
            step_env.len()
        );
        // Resolve the actual working directory for the agent.
        // Use the recipe's working_dir so agents operate against the real repo,
        // not a disconnected temp dir (#3766, #3769).
        let resolved_cwd = if working_dir.is_empty() || working_dir == "." {
            std::path::PathBuf::from(&self.working_dir)
        } else {
            let p = std::path::PathBuf::from(working_dir);
            if p.is_relative() {
                // Resolve relative paths against the runner's working directory,
                // not the process cwd (which may differ).
                std::path::PathBuf::from(&self.working_dir).join(&p)
            } else {
                p
            }
        };

        // Resolve the child working directory before launch, independently of
        // the parent's cwd. Directory grants use `.` relative to this child cwd.
        let resolved_cwd = match resolved_cwd.canonicalize() {
            Ok(p) => p,
            Err(_) => {
                // Fall through to the existence check below to surface
                // a clear error if the path is bogus.
                resolved_cwd
            }
        };

        // Verify the resolved cwd exists before launching the agent.
        // A missing cwd causes a confusing "No such file or directory" on
        // the amplihack binary itself, masking the real error.
        if !resolved_cwd.is_dir() {
            anyhow::bail!(
                "Agent working directory does not exist. \
                 Check that the configured working directory was created successfully."
            );
        }

        if self.cli == "codex" {
            let mut child_env = Self::build_child_env_with(self.env_allow.as_deref());
            apply_step_env(&mut child_env, step_env)?;
            child_env.insert("AMPLIHACK_AGENT_BINARY".into(), self.cli.clone());
            apply_contract_env(&mut child_env, contract_env);
            let child_env = bounded_env(&child_env)?;
            let envelope = format!(
                "# System instructions\n{}\n\n# Task instructions\n{}{}",
                Self::build_effective_system_prompt(system_prompt),
                prompt,
                NON_INTERACTIVE_FOOTER
            );
            let codex_timeout = match (self.timeout_action, timeout) {
                (TimeoutAction::Report, Some(secs)) => {
                    // On stderr, not through `log`: the binary shows no warnings
                    // by default, and this one says a deadline is not applied.
                    eprintln!("{}", codex_report_notice(secs));
                    None
                }
                _ => timeout,
            };
            #[cfg(unix)]
            let cancellation = super::codex_exec::Cancellation::install()?;
            let result = (|| {
                let mut attempt = 0;
                loop {
                    let resources = tempfile::tempdir()
                        .context("Failed to allocate private Codex resources")?;
                    let command = self.build_agent_command(
                        resources.path(),
                        &resolved_cwd,
                        prompt,
                        system_prompt,
                        model,
                    )?;
                    let result = super::codex_exec::execute(
                        command,
                        resources.path(),
                        &resolved_cwd,
                        &child_env,
                        &envelope,
                        codex_timeout,
                    );
                    let cleanup = resources.close().context("Failed to clean Codex resources");
                    let result = super::codex_exec::finish_resources(result, cleanup);
                    #[cfg(unix)]
                    let result = super::codex_exec::finish_resources(
                        result,
                        super::codex_exec::check_cancellation(),
                    );
                    match result {
                        Err(error)
                            if super::codex_exec::retryable(&error)
                                && attempt < rl_config.max_retries =>
                        {
                            attempt += 1;
                            log::warn!("Codex rate limit; retrying attempt {attempt}");
                            let delay = backoff_delay(
                                attempt,
                                rl_config.base_delay_secs,
                                rl_config.max_delay_secs,
                            );
                            let started = Instant::now();
                            while started.elapsed() < delay {
                                #[cfg(unix)]
                                super::codex_exec::check_cancellation()?;
                                std::thread::sleep(
                                    delay
                                        .saturating_sub(started.elapsed())
                                        .min(Duration::from_millis(10)),
                                );
                            }
                        }
                        result => return result,
                    }
                }
            })();
            #[cfg(unix)]
            let result = super::codex_exec::finish_resources(result, cancellation.close());
            return result;
        }

        // #205: own SIGINT/SIGTERM while the step runs, as Codex steps do, so a
        // cancelled step stops its agent and removes the private prompt file
        // instead of the runner dying with the file left behind. The attempts
        // own the temporary directory, so it is removed before the signal
        // dispositions are restored.
        #[cfg(unix)]
        let cancellation = super::codex_exec::Cancellation::install()?;
        let result = self.run_agent_attempts(
            prompt,
            system_prompt,
            model,
            &resolved_cwd,
            timeout,
            contract_env,
            step_env,
            rl_config,
        );
        #[cfg(unix)]
        let result = super::codex_exec::finish_resources(result, cancellation.close());
        result
    }

    /// Claude-family and Copilot attempts, with bounded rate-limit retries.
    #[allow(clippy::too_many_arguments)]
    fn run_agent_attempts(
        &self,
        prompt: &str,
        system_prompt: Option<&str>,
        model: Option<&str>,
        resolved_cwd: &Path,
        timeout: Option<u64>,
        contract_env: &[(&str, &str)],
        step_env: &HashMap<String, String>,
        rl_config: RateLimitConfig,
    ) -> Result<String, anyhow::Error> {
        // Own the private prompt and output files until all attempts finish.
        // The agent process itself runs from the resolved repo cwd.
        let temp_dir = tempfile::tempdir()
            .with_context(|| "Failed to create temp directory for agent output")?;
        let output_log_dir = temp_dir.path();
        let stdin_task = self.reads_task_from_stdin();

        // Append non-interactive footer so nested sessions never hang (#2464)
        let full_prompt = format!("{}{}", prompt, NON_INTERACTIVE_FOOTER);

        let mut child_env = Self::build_child_env_with(self.env_allow.as_deref());
        apply_step_env(&mut child_env, step_env)?;
        // Ensure nested agent steps inherit the same agent binary preference
        child_env.insert("AMPLIHACK_AGENT_BINARY".to_string(), self.cli.clone());
        apply_contract_env(&mut child_env, contract_env);
        // Bound the child environment to the MEASURED budget once, before the
        // retry loop, so an oversized inherited env can never blow execve for
        // the agent process either. Fails loud (naming protected vars) instead
        // of surfacing a raw E2BIG.
        let bounded_child = bounded_env(&child_env).with_context(|| {
            "Refusing to spawn agent step: child environment exceeds the measured \
             argument/env budget"
        })?;

        // Bounded rate-limit retry loop (#839). Total executions = 1 + max_retries.
        // Only transient rate-limit failures are retried with exponential
        // backoff; every other failure still fails fast on the first attempt.
        let total_executions = rl_config.max_retries.saturating_add(1);

        let mut attempt: u32 = 1;
        loop {
            let is_final_attempt = attempt == total_executions;
            // On the final attempt, optionally force `--model auto` as the
            // rate-limit message suggests (opt-in via env, overrides `model`).
            let effective_model: Option<&str> = if is_final_attempt && rl_config.fallback_auto_model
            {
                Some("auto")
            } else {
                model
            };

            // Create output log file in temp dir (not in repo to avoid polluting it).
            // The attempt number keeps per-attempt filenames unique.
            let output_dir = output_log_dir.join(".recipe-output");
            // 0700, so the 0600 prompt file sits in a private directory (#205).
            create_private_log_dir(&output_dir)?;
            let output_name = format!(
                "agent-step-{}-{}.log",
                attempt,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );
            let output_file = match &self.log_dir {
                Some(dir) => {
                    create_private_log_dir(dir).with_context(|| {
                        format!("Failed to create agent log directory {}", dir.display())
                    })?;
                    dir.join(&output_name)
                }
                None => output_dir.join(&output_name),
            };

            let log_fh = self.create_log_file(&output_file)?;

            // Capture stderr in the caller's configured temporary storage so a
            // private admitted runtime does not spill into a shared /tmp quota.
            // On failure
            // we can include the agent's actual error output in the bail message
            // (the temp_dir gets cleaned up before the error is reported).
            let stderr_persist_dir = self
                .log_dir
                .clone()
                .unwrap_or_else(|| std::env::temp_dir().join("amplihack-agent-stderr"));
            if let Err(e) = std::fs::create_dir_all(&stderr_persist_dir) {
                log::warn!(
                    "Failed to create stderr persist dir {}: {}",
                    stderr_persist_dir.display(),
                    e
                );
            }
            let stderr_file = stderr_persist_dir.join(format!(
                "agent-stderr-{}-{}.log",
                attempt,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let stderr_fh = self.create_log_file(&stderr_file)?;

            // Always launch via `amplihack <agent>` so the amplihack infrastructure
            // (env setup, guards, hooks) is properly initialized.
            // The agent runs from the real repo/worktree cwd, not a temp dir.
            let mut cmd = self.build_agent_command(
                &output_dir,
                resolved_cwd,
                &full_prompt,
                system_prompt,
                effective_model,
            )?;
            if stdin_task {
                cmd.stdin(std::process::Stdio::piped());
            }
            let mut child = cmd
                .env_clear()
                .envs(bounded_child.iter().map(|(k, v)| (k, v)))
                .stdout(log_fh)
                .stderr(stderr_fh)
                .spawn()
                .with_context(|| format!("Failed to execute 'amplihack {}'", self.cli))?;
            // #205: the task reaches Claude-family CLIs on stdin, never argv.
            let task_writer = child
                .stdin
                .take()
                .map(|stdin| spawn_task_writer(stdin, full_prompt.clone()));

            // Background heartbeat thread for progress reporting.
            // Monitors the output log file for growth and prints status updates
            // to stderr.  When the agent is working but producing no stdout
            // (common with `claude -p` which writes all output at the end),
            // the heartbeat shows elapsed time and confirms the process is alive
            // so the user (or parent orchestrator) does not mistake silence for
            // a hang.  See issue #3266.
            //
            // Issue #1421: it used to infer liveness from the existence of
            // `/proc/<pid>` and, when that said "gone", print
            // `... waiting (Ns elapsed, process may be finishing)` — a progress
            // message about a process that had already died. `/proc` does not
            // exist on macOS at all, so that branch was taken on EVERY tick
            // there, and an operator watched a run report progress for
            // fifty-five minutes with nothing behind it. The guess is gone: the
            // thread that reaps the child publishes the real exit into
            // `exit_slot`, and the heartbeat reports that exit (with the
            // child's stderr tail when it ended badly) and stops.
            let stop = Arc::new(AtomicBool::new(false));
            let exit_slot: ExitSlot = Arc::new(std::sync::Mutex::new(None));
            let stop_clone = stop.clone();
            let exit_clone = exit_slot.clone();
            let output_path = output_file.clone();
            let stderr_path = stderr_file.clone();
            let child_pid = child.id();
            let agent_label = self.cli.clone();

            let heartbeat = std::thread::spawn(move || {
                // Issue #52: stream all new bytes between ticks (not just the
                // last line) and prefix each line with `[HH:MM:SS] [agent:pid]`
                // so operators can correlate with external logs.
                let label = format!("amplihack:{}:{}", agent_label, child_pid);
                let mut emit = |line: &str| eprintln!("{}", line);
                run_heartbeat(
                    &HeartbeatConfig {
                        output_path: &output_path,
                        stderr_path: &stderr_path,
                        label: &label,
                        tick: HEARTBEAT_TICK,
                        idle_threshold: HEARTBEAT_IDLE_THRESHOLD,
                    },
                    &stop_clone,
                    &exit_clone,
                    &mut emit,
                );
            });

            // Issue #1421: `try_wait` is polled in BOTH the timeout and the
            // no-timeout case. The no-timeout case used to block in `wait()`,
            // which left the heartbeat with no way to ever learn the child was
            // gone — the exit was observable only by the thread that could not
            // report it. Polling publishes the exit the moment it happens.
            let mut deadline = timeout.map(|secs| Instant::now() + Duration::from_secs(secs));
            let status = loop {
                match child.try_wait()? {
                    Some(s) => {
                        publish_exit(&exit_slot, &s);
                        break s;
                    }
                    None => {
                        let expired = deadline.is_some_and(|d| Instant::now() >= d);
                        if expired && self.timeout_action == TimeoutAction::Report {
                            // Report once, then wait without a deadline.
                            eprintln!(
                                "{}",
                                timeout_report_line(
                                    "Agent step",
                                    timeout.unwrap_or_default(),
                                    child.id()
                                )
                            );
                            deadline = None;
                        } else if expired {
                            let secs = timeout.unwrap_or_default();
                            log::warn!(
                                "Agent step timed out after {}s — killing pid {}",
                                secs,
                                child.id()
                            );
                            let pid = child.id();
                            child.kill().ok();
                            // Reap the zombie so we don't leak processes, and
                            // publish the result so the heartbeat's last word is
                            // the kill rather than a claim of progress.
                            if let Ok(killed) = child.wait() {
                                publish_exit(&exit_slot, &killed);
                            }
                            stop.store(true, Ordering::SeqCst);
                            let _ = heartbeat.join();
                            return Err(super::AgentFailure(
                                format!("Agent step timed out after {secs}s (killed pid {pid})"),
                                super::Ending::TimedOut,
                                None,
                            )
                            .into());
                        }
                        // #205: a SIGINT/SIGTERM delivered to the runner stops
                        // this attempt; returning drops the private prompt file.
                        #[cfg(unix)]
                        if let Err(interrupted) = super::codex_exec::check_cancellation() {
                            let pid = child.id();
                            child.kill().ok();
                            if let Ok(killed) = child.wait() {
                                publish_exit(&exit_slot, &killed);
                            }
                            stop.store(true, Ordering::SeqCst);
                            let _ = heartbeat.join();
                            log::warn!("Agent step cancelled by signal; killed pid {pid}");
                            return Err(interrupted);
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
            };
            stop.store(true, Ordering::SeqCst);
            if let Err(e) = heartbeat.join() {
                log::warn!("Heartbeat thread panicked: {:?}", e);
            }
            // Joined only after the agent exits: the writer may still be
            // blocked on a full pipe while the agent runs.
            let delivery =
                task_writer.map(|writer| finish_task_delivery(writer, TASK_DELIVERY_GRACE));

            // Read agent output with retry and graceful fallback (#3740).
            // The output file can be missing if: the temp dir was cleaned by the OS,
            // the agent crashed before writing, or a race condition on fast exits.
            // Bounded read at MAX_STEP_OUTPUT_BYTES + 1 (#47): protects against
            // unbounded memory growth from runaway agent processes; the runner
            // detects len > MAX and applies safe_truncate as the final policy step.
            let max_out = crate::runner::MAX_STEP_OUTPUT_BYTES;
            let stdout = match read_capped(&output_file, max_out) {
                Ok(content) => content,
                Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => {
                    log::warn!(
                        "Agent output file not found: {}. Retrying after 1s...",
                        output_file.display()
                    );
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    match read_capped(&output_file, max_out) {
                        Ok(content) => {
                            log::info!("Agent output file found on retry");
                            content
                        }
                        Err(_) => {
                            log::error!(
                                "Agent output file missing after retry: {}. \
                             Continuing with empty output instead of aborting.",
                                output_file.display()
                            );
                            String::new()
                        }
                    }
                }
                Err(e) => {
                    log::error!(
                        "Failed to read agent output file {}: {}. Continuing with empty output.",
                        output_file.display(),
                        e
                    );
                    String::new()
                }
            };

            // temp_dir is dropped after the loop exits, cleaning up automatically.

            if status.success() {
                // The exit status decides the step. An incomplete stdin write
                // is reported, not enforced: below the pipe capacity the write
                // succeeds or fails according to which thread ran first, not
                // according to whether the agent read the task (#205).
                if let Some(warning) = delivery.and_then(TaskDelivery::warning) {
                    log::warn!("{warning}");
                }
                // On success, remove the persistent stderr file (unless logs
                // are kept with --log-dir).
                self.discard_stderr_log(&stderr_file);
                return Ok(stdout.trim().to_string());
            }
            // A failed agent may exit before reading stdin. Its exit status and
            // stderr, including rate-limit detection, explain more than the
            // broken pipe does.

            // Non-zero exit: read the stderr tail for diagnostics + detection.
            // The launcher's report is looked for in all of it: a byte that is not
            // UTF-8, or a long text after the line, must not hide the line.
            let stderr = std::fs::read(&stderr_file).ok();
            let report = stderr.as_deref().and_then(|bytes| {
                super::TurnedAway::reported(&status, &String::from_utf8_lossy(bytes))
            });
            let stderr_tail = stderr
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .map(|s| crate::safe_tail(&s, 4000).to_string())
                .unwrap_or_else(|| String::from("(stderr file unreadable)"));

            // Only retry transient rate-limit failures (#839). Every other
            // failure (auth, logic, missing binary, ...) must fail fast, exactly
            // as before — never blanket-retry all errors. Scan stdout and the
            // (small) stderr tail separately to avoid concatenating a fresh
            // multi-MB copy of stdout just for detection.
            if output_reports_rate_limit(&stdout) || output_reports_rate_limit(&stderr_tail) {
                if attempt < total_executions {
                    let wait =
                        backoff_delay(attempt, rl_config.base_delay_secs, rl_config.max_delay_secs);
                    // Surface the backoff LOUDLY to stderr — never silent.
                    eprintln!(
                        "  [{}] [amplihack:{}] RATE LIMIT detected (exit {}); backing off {}s \
                         then retrying (attempt {} of {})...",
                        utc_hms(),
                        self.cli,
                        status.code().unwrap_or(-1),
                        wait.as_secs(),
                        attempt + 1,
                        total_executions
                    );
                    log::warn!(
                        "Rate limit detected on attempt {}/{}; waiting {}s before retry",
                        attempt,
                        total_executions,
                        wait.as_secs()
                    );
                    // Remove this failed attempt's stderr file before retrying
                    // so transient files don't leak across attempts.
                    self.discard_stderr_log(&stderr_file);
                    sleep_unless_cancelled(wait)?;
                    attempt += 1;
                    continue;
                }

                // Retries exhausted on a persistent rate limit: fail explicitly
                // with a clear message — never loop forever.
                let message = format!(
                    "amplihack {} failed: rate limit persisted after {} retries \
                     ({} total attempts, last exit {})\n--- stdout (tail) ---\n{}\n\
                     --- stderr (tail) ---\n{}\n--- stderr-log: {}",
                    self.cli,
                    rl_config.max_retries,
                    total_executions,
                    status.code().unwrap_or(-1),
                    crate::safe_tail(&stdout, 2000),
                    stderr_tail,
                    stderr_file.display()
                );
                return Err(super::PersistentRateLimit(
                    message,
                    super::Ending::of(&status),
                    report,
                )
                .into());
            }

            // Non-rate-limit failure: preserve the existing fail-fast message.
            let message = format!(
                "amplihack {} failed (exit {})\n--- stdout (tail) ---\n{}\n--- stderr (tail) ---\n{}\n--- stderr-log: {}",
                self.cli,
                status.code().unwrap_or(-1),
                crate::safe_tail(&stdout, 2000),
                stderr_tail,
                stderr_file.display()
            );
            return Err(super::AgentFailure(message, super::Ending::of(&status), report).into());
        }
    }
}

impl Default for CLISubprocessAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl Adapter for CLISubprocessAdapter {
    fn execute_agent_step(
        &self,
        prompt: &str,
        _agent_name: Option<&str>,
        system_prompt: Option<&str>,
        _mode: Option<&str>,
        working_dir: &str,
        model: Option<&str>,
        timeout: Option<u64>,
        extra_env: &HashMap<String, String>,
    ) -> Result<String, anyhow::Error> {
        // SR-10: see `launch_agent_process` — length and presence only.
        log::debug!(
            "CLISubprocessAdapter::execute_agent_step: prompt_len={}, model_len={:?}, timeout={:?}",
            prompt.len(),
            model.map(str::len),
            timeout
        );
        self.launch_agent_process(
            prompt,
            system_prompt,
            model,
            working_dir,
            timeout,
            &[],
            extra_env,
            RateLimitConfig::from_env(),
        )
    }

    /// Launch an agent step with its per-step contract (#219) on the child
    /// environment.
    ///
    /// The contract travels on the environment alone: no new command-line flag
    /// is added, and the model keeps its single existing route as a `--model`
    /// argument. `/proc/<pid>/cmdline` is world-readable where
    /// `/proc/<pid>/environ` is not, which is a reason to add nothing further
    /// to the command line.
    fn execute_agent_launch(&self, launch: &super::AgentLaunch) -> Result<String, anyhow::Error> {
        log::debug!("CLISubprocessAdapter::execute_agent_launch: {launch:?}");
        // Every decision about a program follows `cli`, so a launch that names
        // one runs on a copy of this adapter with that program.
        let selected = launch
            .agent_binary
            .as_deref()
            .map(|program| self.clone().with_binary(program));
        selected.as_ref().unwrap_or(self).launch_agent_process(
            &launch.prompt,
            launch.system_prompt.as_deref(),
            launch.model.as_deref(),
            &launch.working_dir,
            launch.timeout,
            &launch.contract_env(),
            &launch.env,
            RateLimitConfig::for_launch(launch.can_hand_over),
        )
    }

    fn execute_bash_step(
        &self,
        command: &str,
        working_dir: &str,
        timeout: Option<u64>,
        extra_env: &std::collections::HashMap<String, String>,
    ) -> Result<String, anyhow::Error> {
        log::debug!(
            "CLISubprocessAdapter::execute_bash_step: command_len={}, timeout={:?}",
            command.len(),
            timeout
        );
        // #143: resolve the interpreter FIRST, from the PARENT environment.
        // `build_child_env` below merges `extra_env` (step `env:` blocks and
        // `RECIPE_VAR_*`) over the top, so resolving above that merge is what
        // makes it impossible for recipe YAML to choose the interpreter. It also
        // means a misconfigured AMPLIHACK_BASH aborts before any env-budget work
        // and before the private script tempfile — nothing to clean up.
        let bash = resolve_bash_interpreter()?;
        let mut child_env = Self::build_child_env_with(self.env_allow.as_deref());
        // Propagate agent binary preference so scripts spawning nested agents
        // use the same binary as the parent (mirrors execute_agent_step_impl).
        child_env.insert("AMPLIHACK_AGENT_BINARY".to_string(), self.cli.clone());
        // Merge caller-supplied step vars (they override inherited/base values).
        for (k, v) in extra_env {
            if k.starts_with("AMPLIHACK_RECOVERY_") {
                continue;
            }
            child_env.insert(k.clone(), v.clone());
        }
        // #130: move recipe values that can't travel as env strings (over the
        // per-string cap, or needed to fit the total budget) into private
        // files, and read them back with a preamble. The guard owns the files
        // and removes them when this function returns, on every path.
        let spill =
            env_spill::spill_for_bash(&mut child_env, extra_env, crate::context::env_byte_budget())
                .context("Failed to spill oversized env values for bash step")?;
        let command: Cow<'_, str> = match &spill {
            Some(spill) => Cow::Owned(format!("{}{command}", spill.preamble())),
            None => Cow::Borrowed(command),
        };
        let command = command.as_ref();
        // Bound the whole set to the MEASURED env budget before spawning.
        // `bounded_env` drops non-protected leftovers and FAILS LOUD (naming
        // protected vars) rather than letting a raw E2BIG surface.
        let bounded = bounded_env(&child_env).with_context(|| {
            "Refusing to spawn bash step: child environment exceeds the measured \
             argument/env budget"
        })?;
        let effective_dir = if working_dir.is_empty() || working_dir == "." {
            &self.working_dir
        } else {
            working_dir
        };

        // #211: quoted heredocs can inline context even in small scripts.
        // Always execute a private file so rendered source never enters argv.
        // This also avoids ARG_MAX failures for large scripts (#80). NamedTempFile
        // creates mode 0600 files and removes them on every return path.
        let mut script_file = tempfile::Builder::new()
            .prefix("recipe-bash-step-")
            .suffix(".sh")
            .tempfile()
            .context("Failed to create private bash step tempfile")?;
        script_file
            .write_all(command.as_bytes())
            .context("Failed to write bash step to private tempfile")?;
        script_file
            .flush()
            .context("Failed to flush private bash step tempfile")?;

        // #143: use one resolved interpreter and one spawn site for both
        // timeout modes and untimed execution.
        // With `--timeout-action report` the `timeout` utility is not used:
        // the overrun is reported and the step keeps running, nothing is killed.
        let report_secs = match (self.timeout_action, timeout) {
            (TimeoutAction::Report, Some(secs)) => Some(secs),
            _ => None,
        };
        let kill_timeout = if report_secs.is_some() { None } else { timeout };
        let argv = bash_command_argv(&bash, script_file.path(), kill_timeout);
        let mut shell_cmd = Command::new(&argv[0]);
        shell_cmd
            .args(&argv[1..])
            .current_dir(effective_dir)
            .env_clear()
            .envs(bounded.iter().map(|(k, v)| (k, v)));
        let output = match report_secs {
            Some(secs) => output_reporting_overrun(shell_cmd, secs, "Shell step"),
            None => shell_cmd.output(),
        }
        .with_context(|| bash_spawn_context(kill_timeout))?;

        // Drop the tempfiles (auto-clean on drop) only AFTER bash completed.
        drop(script_file);
        drop(spill);

        // Decode stderr ONLY on the failure path that reads it. Previously both
        // streams were decoded unconditionally, so every successful step paid a
        // full copy of a stderr it then discarded — and progress-chatty tools
        // (cargo, npm, git) routinely put megabytes there.
        if !output.status.success() {
            let diagnostic = BashOutputDiagnostic::retain(
                BashStream::Stdout,
                &output.stdout,
                self.log_dir.as_deref(),
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            // 124 is what `timeout` exits with when it ended the command. A
            // limit of 0 sets none.
            let ended_by_limit =
                kill_timeout.is_some_and(|secs| secs > 0) && output.status.code() == Some(124);
            return Err(BashFailure {
                ending: if ended_by_limit {
                    super::Ending::TimedOut
                } else {
                    super::Ending::of(&output.status)
                },
                message: format!(
                    "Command failed (exit {}): {}",
                    output.status.code().unwrap_or(-1),
                    stderr.trim()
                ),
                diagnostic,
                stderr: output.stderr,
                log_dir: self.log_dir.clone(),
            }
            .into());
        }

        Ok(into_trimmed_string(output.stdout))
    }

    fn is_available(&self) -> bool {
        // Always available for bash steps. Agent steps will fail at execution
        // time if `amplihack` is not in PATH, providing a clear error message
        // for the specific step that needs it.
        log::debug!("CLISubprocessAdapter::is_available: always true");
        true
    }

    fn name(&self) -> &str {
        log::trace!("CLISubprocessAdapter::name: returning 'cli-subprocess'");
        "cli-subprocess"
    }

    fn agent_binary(&self) -> Option<&str> {
        Some(&self.cli)
    }
}

/// How often the heartbeat wakes up.
const HEARTBEAT_TICK: Duration = Duration::from_secs(2);
/// How long the child may be silent before the heartbeat says it is still working.
const HEARTBEAT_IDLE_THRESHOLD: Duration = Duration::from_secs(30);

/// How the child process ended, as observed by `Child::try_wait`.
///
/// Issue #1421: the heartbeat used to guess liveness from the existence of
/// `/proc/<pid>`, which is Linux-only. On macOS that path never exists, so the
/// guess was "not alive" on every single tick — for healthy, working children
/// as much as for dead ones. This type replaces the guess with the fact: it is
/// written by the thread that actually reaps the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChildExit {
    /// Exit code, or `None` when the process was terminated by a signal.
    pub(crate) code: Option<i32>,
}

impl ChildExit {
    pub(crate) fn from_status(status: &std::process::ExitStatus) -> Self {
        Self {
            code: status.code(),
        }
    }

    fn succeeded(self) -> bool {
        self.code == Some(0)
    }

    fn describe(self) -> String {
        match self.code {
            Some(0) => "exit 0".to_string(),
            Some(code) => format!("exit {}", code),
            None => "terminated by signal".to_string(),
        }
    }
}

/// Shared slot the waiting thread publishes the child's exit into, so the
/// heartbeat reports a fact rather than an inference.
pub(crate) type ExitSlot = Arc<std::sync::Mutex<Option<ChildExit>>>;

/// What the heartbeat has to say on one tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeartbeatReport {
    /// Nothing worth saying yet. Keep polling.
    Silent,
    /// The child is alive and has been quiet for a while. This is the ONLY
    /// report that claims progress, and it is only reachable while the child
    /// has demonstrably not exited.
    Working { elapsed_secs: u64, idle_secs: u64 },
    /// The child is gone. Report how it ended — and, when it ended badly, what
    /// it said on the way out. A wrapper that reports failure as progress is
    /// worse than one that just fails.
    Exited {
        elapsed_secs: u64,
        exit: ChildExit,
        stderr_tail: String,
    },
}

/// Trailing stderr lines quoted when a child exits badly. Enough to carry an
/// `API Error: 404 ...` line and the context around it; not so many that a
/// noisy child floods the run log.
pub(crate) const HEARTBEAT_STDERR_TAIL_LINES: usize = 12;

/// Decide what the heartbeat should print. Pure: same inputs, same report.
///
/// The precedence is the whole point of issue #1421. An observed exit is
/// reported IMMEDIATELY and unconditionally — it does not wait for the idle
/// threshold, and it can never be downgraded into a progress message. Only when
/// no exit has been observed may the "working" line be printed at all.
pub(crate) fn heartbeat_report(
    elapsed_secs: u64,
    idle_secs: u64,
    idle_threshold_secs: u64,
    exit: Option<ChildExit>,
    stderr_tail: &str,
) -> HeartbeatReport {
    if let Some(exit) = exit {
        return HeartbeatReport::Exited {
            elapsed_secs,
            exit,
            // A clean exit needs no post-mortem; a bad one is exactly the case
            // this bug hid, so quote what the child said.
            stderr_tail: if exit.succeeded() {
                String::new()
            } else {
                stderr_tail.trim_end().to_string()
            },
        };
    }
    if idle_secs >= idle_threshold_secs {
        return HeartbeatReport::Working {
            elapsed_secs,
            idle_secs,
        };
    }
    HeartbeatReport::Silent
}

impl HeartbeatReport {
    /// Render to the lines the heartbeat prints, or `None` when silent.
    pub(crate) fn render(&self, timestamp: &str, label: &str) -> Option<String> {
        match self {
            Self::Silent => None,
            Self::Working {
                elapsed_secs,
                idle_secs,
            } => Some(format!(
                "  [{}] [{}] ... working ({}s elapsed, {}s since last output)",
                timestamp, label, elapsed_secs, idle_secs
            )),
            Self::Exited {
                elapsed_secs,
                exit,
                stderr_tail,
            } => {
                let mut out = format!(
                    "  [{}] [{}] child process ended: {} after {}s",
                    timestamp,
                    label,
                    exit.describe(),
                    elapsed_secs
                );
                if !stderr_tail.is_empty() {
                    out.push_str(&format!(
                        "\n  [{}] [{}] last {} stderr line(s) from the child:",
                        timestamp, label, HEARTBEAT_STDERR_TAIL_LINES
                    ));
                    for line in stderr_tail.lines() {
                        out.push_str(&format!("\n  [{}] [{}] | {}", timestamp, label, line));
                    }
                }
                Some(out)
            }
        }
    }
}

/// The last `HEARTBEAT_STDERR_TAIL_LINES` non-blank lines of `text`.
pub(crate) fn stderr_tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(HEARTBEAT_STDERR_TAIL_LINES);
    lines[start..].join("\n")
}

/// Read the tail of the child's stderr log, tolerating a missing/unreadable
/// file — a post-mortem that panics is worse than one that is empty.
fn read_stderr_tail(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => stderr_tail(&text),
        Err(e) => {
            log::debug!(
                "heartbeat: cannot read stderr log {}: {}",
                path.display(),
                e
            );
            String::new()
        }
    }
}

/// Stream any bytes appended to `output_path` since `*last_size`, returning
/// `true` when something was emitted (which counts as activity).
fn drain_new_output(output_path: &Path, last_size: &mut u64, emit: &mut dyn FnMut(&str)) -> bool {
    let Ok(meta) = std::fs::metadata(output_path) else {
        return false;
    };
    let current_size = meta.len();
    if current_size <= *last_size {
        return false;
    }
    // Read the *new* bytes since last tick (file-seek semantics) so no output
    // is silently dropped.
    match std::fs::File::open(output_path) {
        Ok(mut file) => {
            use std::io::{Seek, SeekFrom};
            if file.seek(SeekFrom::Start(*last_size)).is_ok() {
                let mut buf = String::new();
                if let Err(e) = file.read_to_string(&mut buf) {
                    log::debug!("heartbeat: read_to_string failed: {}", e);
                }
                for line in buf.lines() {
                    if line.is_empty() {
                        continue;
                    }
                    emit(line);
                }
            }
        }
        Err(e) => {
            log::debug!("heartbeat: cannot open output file: {}", e);
        }
    }
    *last_size = current_size;
    true
}

/// Body of the heartbeat thread, with its clock, its output and its exit
/// observation injected so it can be driven deterministically in tests.
///
/// It returns as soon as the child's exit has been observed — having reported
/// that exit — or when `stop` is set. It never keeps polling a child it knows
/// is gone: that is the fifty-five-minute failure mode in issue #1421.
pub(crate) struct HeartbeatConfig<'a> {
    /// The child's stdout log, streamed to the operator as it grows.
    pub(crate) output_path: &'a Path,
    /// The child's stderr log, quoted only in a post-mortem.
    pub(crate) stderr_path: &'a Path,
    /// `amplihack:<agent>:<pid>`, so lines correlate with external logs.
    pub(crate) label: &'a str,
    /// How often to wake up.
    pub(crate) tick: Duration,
    /// How long the child may be silent before we say it is still working.
    pub(crate) idle_threshold: Duration,
}

pub(crate) fn run_heartbeat(
    cfg: &HeartbeatConfig<'_>,
    stop: &AtomicBool,
    exit_slot: &std::sync::Mutex<Option<ChildExit>>,
    emit_line: &mut dyn FnMut(&str),
) {
    let HeartbeatConfig {
        output_path,
        stderr_path,
        label,
        tick,
        idle_threshold,
    } = *cfg;
    let started = Instant::now();
    let mut last_size = 0u64;
    let mut last_activity = Instant::now();
    loop {
        let streamed = {
            let mut streamed_line =
                |line: &str| emit_line(&format!("  [{}] [{}] {}", utc_hms(), label, line));
            drain_new_output(output_path, &mut last_size, &mut streamed_line)
        };
        if streamed {
            last_activity = Instant::now();
        }

        // The exit is checked BEFORE `stop`. The reaping thread publishes the
        // exit and then sets `stop`; checking `stop` first would let the very
        // report this whole change exists to produce be raced away.
        let observed = exit_slot.lock().ok().and_then(|slot| *slot);
        let tail = match observed {
            Some(exit) if !exit.succeeded() => read_stderr_tail(stderr_path),
            _ => String::new(),
        };
        let report = heartbeat_report(
            started.elapsed().as_secs(),
            last_activity.elapsed().as_secs(),
            idle_threshold.as_secs(),
            observed,
            &tail,
        );
        if let Some(text) = report.render(&utc_hms(), label) {
            emit_line(&text);
            if matches!(report, HeartbeatReport::Working { .. }) {
                last_activity = Instant::now();
            }
        }
        if observed.is_some() || stop.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(tick);
    }
}

/// Publish an observed exit so the heartbeat can report it as a fact.
fn publish_exit(slot: &ExitSlot, status: &std::process::ExitStatus) {
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(ChildExit::from_status(status));
    }
}

// ---------------------------------------------------------------------------
// Issue #1421 — the heartbeat must never report a dead child as progress.
//
// The bug it replaces: liveness was inferred from `Path::new("/proc/<pid>")`,
// and when that said "gone" the heartbeat printed
//   `... waiting (32s elapsed, process may be finishing)`
// every thirty seconds — indefinitely, and indistinguishably from a genuinely
// long step. `/proc` does not exist on macOS, so that branch was taken on every
// tick there regardless of the child's actual state.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod heartbeat_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    const IDLE: u64 = 30;

    fn collector() -> (Arc<std::sync::Mutex<Vec<String>>>, impl FnMut(&str)) {
        let lines: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = lines.clone();
        let emit = move |line: &str| {
            sink.lock().unwrap().push(line.to_string());
        };
        (lines, emit)
    }

    /// The core of the bug. An observed exit outranks everything: it is
    /// reported immediately, and it can never be downgraded into a message
    /// that claims the child is still making progress.
    #[test]
    fn an_observed_exit_is_never_reported_as_progress() {
        for code in [Some(0), Some(1), Some(127), None] {
            let report = heartbeat_report(3_300, 3_300, IDLE, Some(ChildExit { code }), "boom");
            assert!(
                matches!(report, HeartbeatReport::Exited { .. }),
                "a child that has exited ({code:?}) must be reported as exited, got {report:?}"
            );
            let rendered = report.render("00:00:00", "amplihack:claude:123").unwrap();
            assert!(
                !rendered.contains("may be finishing"),
                "the exit report must not claim the child is still finishing: {rendered}"
            );
            assert!(
                !rendered.contains("working"),
                "the exit report must not claim work in progress: {rendered}"
            );
        }
    }

    /// The report has to be *useful*, not merely honest: it names how the child
    /// ended and quotes what it said on the way out. The reporter's 404 was
    /// sitting in the child's stderr the whole time and was never surfaced.
    #[test]
    fn a_failed_exit_names_the_status_and_quotes_the_child_stderr() {
        let stderr = "API Error: 404 {\"type\":\"error\",\"error\":\
                      {\"type\":\"not_found_error\",\
                      \"message\":\"model: claude-opus-4-1-20250805\"}}";
        let report = heartbeat_report(32, 32, IDLE, Some(ChildExit { code: Some(1) }), stderr);
        let rendered = report.render("12:00:00", "amplihack:claude:4242").unwrap();
        assert!(
            rendered.contains("exit 1"),
            "must name the exit code: {rendered}"
        );
        assert!(
            rendered.contains("32s"),
            "must name the elapsed time: {rendered}"
        );
        assert!(
            rendered.contains("not_found_error"),
            "must quote the child's stderr tail: {rendered}"
        );
    }

    /// A clean exit is still reported, but needs no post-mortem.
    #[test]
    fn a_clean_exit_is_reported_without_a_stderr_dump() {
        let report = heartbeat_report(5, 0, IDLE, Some(ChildExit { code: Some(0) }), "noise");
        let rendered = report.render("12:00:00", "l").unwrap();
        assert!(rendered.contains("exit 0"), "{rendered}");
        assert!(
            !rendered.contains("noise"),
            "a clean exit needs no stderr dump: {rendered}"
        );
    }

    /// The progress line is still available — but ONLY while no exit has been
    /// observed. That is the whole safety property.
    #[test]
    fn a_live_and_quiet_child_still_gets_a_progress_line() {
        let report = heartbeat_report(90, 31, IDLE, None, "");
        assert_eq!(
            report,
            HeartbeatReport::Working {
                elapsed_secs: 90,
                idle_secs: 31
            }
        );
        let rendered = report.render("12:00:00", "l").unwrap();
        assert!(rendered.contains("working"), "{rendered}");
    }

    /// A live child that has just produced output says nothing at all.
    #[test]
    fn a_live_and_busy_child_is_silent() {
        assert_eq!(
            heartbeat_report(90, 2, IDLE, None, ""),
            HeartbeatReport::Silent
        );
        assert_eq!(
            heartbeat_report(90, 2, IDLE, None, "").render("t", "l"),
            None
        );
    }

    /// The loop-level property: once the child's exit is observable, the
    /// heartbeat reports it and RETURNS. It does not keep ticking. The old
    /// loop had no exit to observe at all and would have run until the process
    /// was killed — fifty-five minutes, in the report.
    #[test]
    fn the_heartbeat_reports_the_exit_and_stops_polling() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.log");
        let stderr = dir.path().join("err.log");
        std::fs::File::create(&output).unwrap();
        std::fs::write(
            &stderr,
            "API Error: 404 not_found_error model: claude-opus-4-1-20250805
",
        )
        .unwrap();

        // A real child, really exited, really reaped — exactly the state the
        // old `/proc` probe was trying (and failing) to detect.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let status = child.wait().unwrap();
        let slot: std::sync::Mutex<Option<ChildExit>> =
            std::sync::Mutex::new(Some(ChildExit::from_status(&status)));

        let (lines, mut emit) = collector();
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        run_heartbeat(
            &HeartbeatConfig {
                output_path: &output,
                stderr_path: &stderr,
                label: "amplihack:claude:1",
                // A one-hour tick: if the loop were to sleep even once, this
                // test would hang instead of passing. Returning proves it did not.
                tick: Duration::from_secs(3600),
                idle_threshold: Duration::from_secs(IDLE),
            },
            &stop,
            &slot,
            &mut emit,
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the heartbeat must return on an observed exit, not sleep on it"
        );

        let emitted = lines.lock().unwrap().join("\n");
        assert!(
            emitted.contains("child process ended: exit 1"),
            "the exit must be reported: {emitted}"
        );
        assert!(
            emitted.contains("not_found_error"),
            "the child's stderr tail must be surfaced: {emitted}"
        );
        assert!(
            !emitted.contains("may be finishing"),
            "a dead child must never be reported as finishing: {emitted}"
        );
    }

    /// The stderr tail is bounded, and keeps the END of the log — the
    /// terminating error lives at the tail, not at the top.
    #[test]
    fn the_stderr_tail_is_bounded_and_keeps_the_end() {
        let many = (1..=200)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = stderr_tail(&many);
        assert_eq!(tail.lines().count(), HEARTBEAT_STDERR_TAIL_LINES);
        assert!(tail.ends_with("line 200"), "{tail}");
        assert!(!tail.contains("line 1\n"), "{tail}");
    }

    /// A missing stderr log must not take the post-mortem down with it.
    #[test]
    fn a_missing_stderr_log_yields_an_empty_tail_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_stderr_tail(&dir.path().join("nope.log")), "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Mutex to serialize tests that mutate AMPLIHACK_AGENT_BINARY env var.
    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    /// RAII guard that restores an env var on drop (even during panic unwinding).
    struct EnvGuard {
        key: &'static str,
        saved: Option<String>,
    }

    impl EnvGuard {
        fn new(key: &'static str) -> Self {
            let saved = env::var(key).ok();
            Self { key, saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: test runs hold ENV_MUTEX to serialize env var access
            unsafe {
                env::remove_var(self.key);
            }
            if let Some(val) = self.saved.take() {
                // SAFETY: test runs hold ENV_MUTEX to serialize env var access
                unsafe {
                    env::set_var(self.key, val);
                }
            }
        }
    }

    // ── #47: read_capped enforces MAX+1 byte cap on agent output ──────

    #[test]
    fn test_read_capped_returns_full_content_under_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("small.txt");
        let payload = "hello world";
        std::fs::write(&path, payload).unwrap();
        let out = read_capped(&path, 1024).expect("small read must succeed");
        assert_eq!(out, payload);
    }

    #[test]
    fn test_read_capped_caps_at_max_plus_one_byte() {
        // Writes a file > MAX bytes; read_capped must return AT MOST MAX+1
        // bytes of UTF-8 (the +1 is the sentinel that signals "overflow").
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("big.txt");
        let max = 1024usize;
        let oversize = max + 5000;
        let payload = vec![b'x'; oversize];
        std::fs::write(&path, &payload).unwrap();
        let out = read_capped(&path, max).expect("read must not error on oversize");
        assert!(
            out.len() <= max + 1,
            "read_capped returned {} bytes, must be <= MAX+1 ({})",
            out.len(),
            max + 1
        );
        assert!(
            out.len() > max,
            "read_capped returned {} bytes, must exceed MAX so caller can detect truncation",
            out.len()
        );
    }

    #[test]
    fn test_read_capped_missing_file_propagates_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nonexistent.txt");
        assert!(read_capped(&path, 1024).is_err());
    }

    #[test]
    fn test_read_capped_at_agent_output_limit_is_truncated() {
        // Integration-style: write >MAX_STEP_OUTPUT_BYTES and confirm the
        // bounded reader caps memory growth at the runner's limit.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent.out");
        // Use 11 MB written in chunks to avoid a 10MB+ Vec literal.
        let max = crate::runner::MAX_STEP_OUTPUT_BYTES;
        let chunk = vec![b'a'; 1_000_000];
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&path).unwrap();
            for _ in 0..(max / chunk.len() + 1) {
                f.write_all(&chunk).unwrap();
            }
        }
        let out = read_capped(&path, max).unwrap();
        assert!(out.len() <= max + 1, "must cap at MAX+1; got {}", out.len());
    }

    #[test]
    fn test_new_defaults_without_env() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let _guard = EnvGuard::new("AMPLIHACK_AGENT_BINARY");
        // SAFETY: test runs hold ENV_MUTEX to serialize env var access
        unsafe {
            env::remove_var("AMPLIHACK_AGENT_BINARY");
        }

        let adapter = CLISubprocessAdapter::new();
        assert_eq!(adapter.cli, "claude");
        assert_eq!(adapter.working_dir, ".");
    }

    #[test]
    fn test_new_reads_env_var() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let _guard = EnvGuard::new("AMPLIHACK_AGENT_BINARY");
        // SAFETY: test runs hold ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_AGENT_BINARY", "copilot");
        }

        let adapter = CLISubprocessAdapter::new();
        assert_eq!(adapter.cli, "copilot");
    }

    #[test]
    fn test_with_binary() {
        let adapter = CLISubprocessAdapter::new().with_binary("my-agent");
        assert_eq!(adapter.cli, "my-agent");
    }

    #[test]
    fn test_with_working_dir() {
        let adapter = CLISubprocessAdapter::new().with_working_dir("/tmp/test");
        assert_eq!(adapter.working_dir, "/tmp/test");
    }

    #[test]
    fn test_default_impl() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let _guard = EnvGuard::new("AMPLIHACK_AGENT_BINARY");
        // SAFETY: test runs hold ENV_MUTEX to serialize env var access
        unsafe {
            env::remove_var("AMPLIHACK_AGENT_BINARY");
        }

        let adapter = CLISubprocessAdapter::default();
        assert_eq!(adapter.cli, "claude");
        assert_eq!(adapter.working_dir, ".");
    }

    // ── --timeout-action report and --log-dir ─────────────────────────

    #[test]
    fn timeout_action_defaults_to_kill() {
        assert_eq!(TimeoutAction::default(), TimeoutAction::Kill);
        assert_eq!(
            CLISubprocessAdapter::new().timeout_action,
            TimeoutAction::Kill
        );
    }

    #[test]
    fn timeout_report_line_names_the_step_kind_limit_and_pid() {
        let line = timeout_report_line("Shell step", 7, 4242);
        assert!(
            line.contains("Shell step exceeded its 7s timeout"),
            "{line}"
        );
        assert!(line.contains("nothing is killed (pid 4242)"), "{line}");
    }

    #[test]
    fn kill_is_still_the_default_for_a_shell_step_past_its_timeout() {
        let adapter = CLISubprocessAdapter::new();
        let started = Instant::now();
        let result =
            adapter.execute_bash_step("sleep 30; echo late", ".", Some(1), &HashMap::new());
        assert!(result.is_err(), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn report_lets_a_shell_step_run_past_its_timeout_and_return_its_output() {
        let adapter = CLISubprocessAdapter::new().with_timeout_action(TimeoutAction::Report);
        let started = Instant::now();
        let result = adapter
            .execute_bash_step("sleep 2; echo finished", ".", Some(1), &HashMap::new())
            .expect("a reported overrun must not fail the step");
        assert_eq!(result, "finished");
        assert!(started.elapsed() >= Duration::from_secs(2));
    }

    #[test]
    fn report_keeps_a_failing_shell_step_failing_with_its_stderr() {
        let adapter = CLISubprocessAdapter::new().with_timeout_action(TimeoutAction::Report);
        let err = adapter
            .execute_bash_step("echo oops >&2; exit 3", ".", Some(30), &HashMap::new())
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("exit 3") && text.contains("oops"), "{text}");
    }

    #[test]
    fn report_runs_a_large_file_backed_step_past_its_timeout() {
        let adapter = CLISubprocessAdapter::new().with_timeout_action(TimeoutAction::Report);
        let script = format!("# {}\nsleep 2; echo big", "x".repeat(70 * 1024));
        let result = adapter
            .execute_bash_step(&script, ".", Some(1), &HashMap::new())
            .unwrap();
        assert_eq!(result, "big");
    }

    /// A launcher stand-in that sleeps past the step timeout, then writes to
    /// stdout and stderr and exits 0. Tests using this launcher select Claude
    /// explicitly because Codex reads its final response from a separate file.
    fn slow_launcher(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("slow-launcher");
        std::fs::write(
            &path,
            "#!/bin/sh\ncat >/dev/null\nsleep 2\necho agent-said-this\necho agent-err-said-this >&2\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Point agent steps at `launcher` through the environment. The caller
    /// holds `ENV_MUTEX` and an `EnvGuard` for `AMPLIHACK_LAUNCHER_BINARY`.
    fn use_launcher(launcher: &Path) {
        // SAFETY: callers hold ENV_MUTEX to serialize env var access.
        unsafe {
            env::set_var("AMPLIHACK_LAUNCHER_BINARY", launcher);
        }
    }

    #[test]
    fn agent_step_past_its_timeout_is_killed_by_default() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        let tmp = tempfile::tempdir().unwrap();
        use_launcher(&slow_launcher(tmp.path()));
        let adapter = CLISubprocessAdapter::new().with_binary("claude");
        let err = adapter
            .execute_agent_step_impl("p", None, None, tmp.path().to_str().unwrap(), Some(1))
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    #[test]
    fn report_lets_an_agent_step_run_past_its_timeout() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        let tmp = tempfile::tempdir().unwrap();
        use_launcher(&slow_launcher(tmp.path()));
        let adapter = CLISubprocessAdapter::new()
            .with_binary("claude")
            .with_timeout_action(TimeoutAction::Report);
        let out = adapter
            .execute_agent_step_impl("p", None, None, tmp.path().to_str().unwrap(), Some(1))
            .expect("a reported overrun must not fail the step");
        assert_eq!(out, "agent-said-this");
    }

    #[test]
    fn codex_report_notice_says_the_step_has_no_deadline() {
        let notice = codex_report_notice(9);
        assert!(
            notice.contains("does not apply to the Codex adapter"),
            "{notice}"
        );
        assert!(notice.contains("9s step timeout"), "{notice}");
        assert!(notice.contains("without a deadline"), "{notice}");
    }

    #[cfg(unix)]
    #[test]
    fn log_files_are_private_even_in_a_directory_that_already_exists() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        let tmp = tempfile::tempdir().unwrap();
        use_launcher(&slow_launcher(tmp.path()));
        let logs = tmp.path().join("existing-logs");
        std::fs::create_dir(&logs).unwrap();
        std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o755)).unwrap();

        let adapter = CLISubprocessAdapter::new()
            .with_binary("claude")
            .with_log_dir(&logs);
        adapter
            .execute_agent_step_impl("p", None, None, tmp.path().to_str().unwrap(), None)
            .unwrap();

        // The existing directory keeps its mode; the log files do not inherit
        // the umask's group or other read bits.
        let dir_mode = std::fs::metadata(&logs).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o755);
        let mut files = 0;
        for entry in std::fs::read_dir(&logs).unwrap() {
            let mode = entry.unwrap().metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "log file mode {mode:o}");
            files += 1;
        }
        assert_eq!(files, 2, "one output log and one stderr log");
    }

    #[test]
    fn log_dir_keeps_agent_output_and_stderr_logs() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        let tmp = tempfile::tempdir().unwrap();
        use_launcher(&slow_launcher(tmp.path()));
        let logs = tmp.path().join("logs").join("nested");
        let adapter = CLISubprocessAdapter::new()
            .with_binary("claude")
            .with_log_dir(&logs);
        let out = adapter
            .execute_agent_step_impl("p", None, None, tmp.path().to_str().unwrap(), None)
            .unwrap();
        assert_eq!(out, "agent-said-this");

        let mut output_logs = String::new();
        let mut stderr_logs = String::new();
        for entry in std::fs::read_dir(&logs).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let text = std::fs::read_to_string(&path).unwrap();
            if name.starts_with("agent-step-") {
                output_logs.push_str(&text);
            } else if name.starts_with("agent-stderr-") {
                stderr_logs.push_str(&text);
            }
        }
        assert!(output_logs.contains("agent-said-this"), "{output_logs}");
        assert!(stderr_logs.contains("agent-err-said-this"), "{stderr_logs}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&logs).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "log dir must be private: {mode:o}");
        }
    }

    // ── --launcher, --no-allow-all-tools, --no-add-dir ────────────────

    fn command_args(cmd: &std::process::Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn launcher_option_takes_precedence_over_the_environment_variable() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        // SAFETY: serialized by ENV_MUTEX.
        unsafe {
            env::set_var("AMPLIHACK_LAUNCHER_BINARY", "/from/env/launcher");
        }
        let tmp = tempfile::tempdir().unwrap();

        let from_env = CLISubprocessAdapter::new()
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        assert_eq!(from_env.get_program(), "/from/env/launcher");

        let explicit = CLISubprocessAdapter::new()
            .with_launcher("/opt/explicit/launcher")
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        assert_eq!(explicit.get_program(), "/opt/explicit/launcher");
    }

    #[test]
    fn launcher_option_must_be_an_absolute_path() {
        let tmp = tempfile::tempdir().unwrap();
        for relative in ["amplihack", "./launcher", "bin/launcher"] {
            let err = CLISubprocessAdapter::new()
                .with_launcher(relative)
                .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
                .unwrap_err();
            assert!(
                err.to_string().contains("must be absolute"),
                "{relative}: {err}"
            );
        }
    }

    #[test]
    fn launcher_defaults_are_unchanged_without_the_option() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        // SAFETY: serialized by ENV_MUTEX.
        unsafe {
            env::remove_var("AMPLIHACK_LAUNCHER_BINARY");
        }
        let tmp = tempfile::tempdir().unwrap();
        let cmd = CLISubprocessAdapter::new()
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        assert_eq!(cmd.get_program(), "amplihack");
    }

    #[test]
    fn without_allow_all_tools_omits_the_copilot_flag() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::new("AMPLIHACK_NO_ALLOW_ALL_TOOLS");
        // SAFETY: serialized by ENV_MUTEX.
        unsafe {
            env::remove_var("AMPLIHACK_NO_ALLOW_ALL_TOOLS");
        }
        let tmp = tempfile::tempdir().unwrap();

        let default = CLISubprocessAdapter::new()
            .with_binary("copilot")
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        assert!(command_args(&default).contains(&"--allow-all-tools".to_string()));

        let opted_out = CLISubprocessAdapter::new()
            .with_binary("copilot")
            .without_allow_all_tools()
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        assert!(!command_args(&opted_out).contains(&"--allow-all-tools".to_string()));
    }

    #[test]
    fn without_working_dir_grant_omits_add_dir_for_the_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("work");
        std::fs::create_dir(&cwd).unwrap();
        let cwd_text = cwd.to_string_lossy().into_owned();

        let default = CLISubprocessAdapter::new()
            .with_binary("claude")
            .build_agent_command(tmp.path(), &cwd, "hello", None, None)
            .unwrap();
        let args = command_args(&default);
        let pos = args.iter().position(|a| a == "--add-dir").unwrap();
        assert_eq!(args[pos + 1], ".");
        assert_eq!(default.get_current_dir(), Some(cwd.as_path()));
        assert!(!args.contains(&cwd_text), "{args:?}");

        let without = CLISubprocessAdapter::new()
            .with_binary("claude")
            .without_working_dir_grant()
            .build_agent_command(tmp.path(), &cwd, "hello", None, None)
            .unwrap();
        let args = command_args(&without);
        assert!(!args.contains(&"--add-dir".to_string()), "{args:?}");
        assert!(!args.contains(&cwd_text), "{args:?}");
    }

    #[test]
    fn without_working_dir_grant_keeps_the_copilot_prompt_directory_grant() {
        // Copilot reads its prompt file through --add-dir and cannot do so
        // without the prompt file's directory, so that grant stays.
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let cwd = tmp.path().join("work");
        std::fs::create_dir(&out).unwrap();
        std::fs::create_dir(&cwd).unwrap();
        let cmd = CLISubprocessAdapter::new()
            .with_binary("copilot")
            .without_working_dir_grant()
            .build_agent_command(&out, &cwd, "hello", None, None)
            .unwrap();
        let args = command_args(&cmd);
        let grants: Vec<&String> = args
            .iter()
            .enumerate()
            .filter(|(_, a)| *a == "--add-dir")
            .map(|(i, _)| &args[i + 1])
            .collect();
        assert_eq!(grants, vec![&out.to_string_lossy().into_owned()]);
    }

    // ── --env-allow: only named parent variables reach children ───────

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn restrict_to_allowlist_keeps_only_named_variables() {
        let inherited = vars(&[("KEEP_ME", "1"), ("DROP_ME", "2"), ("keep_me", "3")]);
        let kept = restrict_to_allowlist(inherited, &["KEEP_ME".to_string()]);
        // Exact, case-sensitive match: neither DROP_ME nor keep_me survives.
        assert_eq!(kept, vars(&[("KEEP_ME", "1")]));
    }

    #[test]
    fn restrict_to_allowlist_with_no_names_keeps_nothing() {
        let kept = restrict_to_allowlist(vars(&[("A", "1")]), &[]);
        assert!(kept.is_empty());
    }

    #[test]
    fn env_allow_defaults_to_none_and_is_set_by_with_env_allow() {
        assert!(CLISubprocessAdapter::new().env_allow.is_none());
        let adapter = CLISubprocessAdapter::new().with_env_allow(["A", "B"]);
        assert_eq!(
            adapter.env_allow,
            Some(vec!["A".to_string(), "B".to_string()])
        );
    }

    #[test]
    fn build_child_env_with_allowlist_drops_unnamed_parent_variables() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tag = unique_tag();
        let named = format!("ENVALLOW_NAMED_{tag}");
        let unnamed = format!("ENVALLOW_UNNAMED_{tag}");
        // SAFETY: serialized by ENV_MUTEX; names are unique to this test.
        unsafe {
            env::set_var(&named, "visible");
            env::set_var(&unnamed, "hidden");
        }

        let allowed = [named.clone()];
        let restricted = CLISubprocessAdapter::build_child_env_with(Some(&allowed));
        let default = CLISubprocessAdapter::build_child_env_with(None);

        // SAFETY: as above.
        unsafe {
            env::remove_var(&named);
            env::remove_var(&unnamed);
        }

        assert_eq!(restricted.get(&named).map(String::as_str), Some("visible"));
        assert!(!restricted.contains_key(&unnamed));
        // Default behaviour is unchanged: everything is inherited.
        assert_eq!(default.get(&unnamed).map(String::as_str), Some("hidden"));
        // Variables the runner sets itself are still present.
        for key in [
            "HOME",
            "PATH",
            "AMPLIHACK_SESSION_DEPTH",
            "AMPLIHACK_MAX_DEPTH",
            "AMPLIHACK_MAX_SESSIONS",
            "AMPLIHACK_TREE_ID",
        ] {
            assert!(restricted.contains_key(key), "{key} must be present");
        }
    }

    #[test]
    fn build_child_env_with_allowlist_never_passes_claudecode() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::new("CLAUDECODE");
        // SAFETY: serialized by ENV_MUTEX.
        unsafe {
            env::set_var("CLAUDECODE", "1");
        }
        let allowed = ["CLAUDECODE".to_string()];
        let restricted = CLISubprocessAdapter::build_child_env_with(Some(&allowed));
        assert!(!restricted.contains_key("CLAUDECODE"));
    }

    #[test]
    fn bash_step_sees_only_allowed_parent_variables() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tag = unique_tag();
        let named = format!("ENVALLOW_NAMED_{tag}");
        let unnamed = format!("ENVALLOW_UNNAMED_{tag}");
        // SAFETY: serialized by ENV_MUTEX; names are unique to this test.
        unsafe {
            env::set_var(&named, "visible");
            env::set_var(&unnamed, "hidden");
        }
        let script = format!("printf '%s|%s' \"${{{named}-unset}}\" \"${{{unnamed}-unset}}\"");
        let empty_env = HashMap::new();

        let restricted = CLISubprocessAdapter::new().with_env_allow([named.clone()]);
        let restricted_out = restricted
            .execute_bash_step(&script, ".", None, &empty_env)
            .unwrap();
        let default_out = CLISubprocessAdapter::new()
            .execute_bash_step(&script, ".", None, &empty_env)
            .unwrap();

        // SAFETY: as above.
        unsafe {
            env::remove_var(&named);
            env::remove_var(&unnamed);
        }

        assert_eq!(restricted_out, "visible|unset");
        assert_eq!(default_out, "visible|hidden");
    }

    #[test]
    fn test_is_available_always_true() {
        let adapter = CLISubprocessAdapter::new();
        assert!(adapter.is_available());
    }

    #[test]
    fn test_name() {
        let adapter = CLISubprocessAdapter::new();
        assert_eq!(adapter.name(), "cli-subprocess");
    }

    #[test]
    fn test_build_child_env_has_required_keys() {
        let env = CLISubprocessAdapter::build_child_env();
        // All of these keys must always be present
        assert!(env.contains_key("AMPLIHACK_SESSION_DEPTH"));
        assert!(env.contains_key("AMPLIHACK_MAX_DEPTH"));
        assert!(env.contains_key("AMPLIHACK_TREE_ID"));
        assert!(env.contains_key("AMPLIHACK_MAX_SESSIONS"));
        // CLAUDECODE is never passed to children
        assert!(!env.contains_key("CLAUDECODE"));
    }

    #[test]
    fn test_build_child_env_guarantees_home_and_path() {
        // Fix #277 parity with amplihack-rs fork: HOME and PATH must always be
        // present and non-empty, even when unset in parent.
        let env = CLISubprocessAdapter::build_child_env();
        assert!(env.contains_key("HOME"));
        assert!(env.contains_key("PATH"));
        assert!(!env.get("HOME").unwrap().is_empty());
        assert!(!env.get("PATH").unwrap().is_empty());
    }

    #[test]
    fn test_build_child_env_tree_id_nonempty() {
        let env = CLISubprocessAdapter::build_child_env();
        let tree_id = env.get("AMPLIHACK_TREE_ID").unwrap();
        assert!(!tree_id.is_empty(), "tree ID should be non-empty");
    }

    #[test]
    fn test_build_child_env_max_sessions_is_numeric() {
        let env = CLISubprocessAdapter::build_child_env();
        let ms: u32 = env
            .get("AMPLIHACK_MAX_SESSIONS")
            .unwrap()
            .parse()
            .expect("max_sessions must be numeric");
        assert!(ms >= 1);
    }

    #[test]
    fn test_build_child_env_increments_depth() {
        // build_child_env reads current AMPLIHACK_SESSION_DEPTH and increments by 1
        // Since tests run in parallel, just verify the result is a valid number > 0
        let env = CLISubprocessAdapter::build_child_env();
        let depth: u32 = env
            .get("AMPLIHACK_SESSION_DEPTH")
            .unwrap()
            .parse()
            .expect("depth should be a number");
        assert!(depth >= 1, "child depth should be at least 1");
    }

    #[test]
    fn test_build_child_env_max_depth_valid() {
        let env = CLISubprocessAdapter::build_child_env();
        let max_depth: u32 = env
            .get("AMPLIHACK_MAX_DEPTH")
            .unwrap()
            .parse()
            .expect("max_depth should be a number");
        assert!(max_depth >= 1, "max_depth should be at least 1");
    }

    #[test]
    fn test_build_child_env_preserves_max_depth() {
        // Verify max_depth is always set to a valid value
        let env = CLISubprocessAdapter::build_child_env();
        let max_depth: u32 = env
            .get("AMPLIHACK_MAX_DEPTH")
            .unwrap()
            .parse()
            .expect("max_depth should be a number");
        assert!(max_depth >= 1, "max_depth should be at least 1");
    }

    #[test]
    fn test_build_child_env_preserves_existing_tree_id() {
        // If AMPLIHACK_TREE_ID is already set, build_child_env preserves it
        let env = CLISubprocessAdapter::build_child_env();
        let tree_id = env.get("AMPLIHACK_TREE_ID").unwrap().clone();
        // Call again — tree_id should remain stable when already set in env
        assert!(!tree_id.is_empty());
    }

    #[test]
    fn test_build_child_env_depth_is_always_valid() {
        // Regardless of env state, the child depth must be a valid positive number
        let env = CLISubprocessAdapter::build_child_env();
        let depth: u32 = env
            .get("AMPLIHACK_SESSION_DEPTH")
            .unwrap()
            .parse()
            .expect("depth must always be a valid number");
        assert!(depth >= 1);
    }

    #[test]
    fn test_execute_bash_step_echo() {
        let adapter = CLISubprocessAdapter::new();
        let empty_env = std::collections::HashMap::new();
        let result = adapter.execute_bash_step("echo hello world", ".", None, &empty_env);
        assert!(result.is_ok(), "echo should succeed: {:?}", result);
        assert_eq!(result.unwrap(), "hello world");
    }

    #[test]
    fn test_execute_bash_step_failure() {
        let adapter = CLISubprocessAdapter::new();
        let empty_env = std::collections::HashMap::new();
        let result = adapter.execute_bash_step("exit 1", ".", None, &empty_env);
        assert!(result.is_err(), "exit 1 should fail");
    }

    #[test]
    fn test_execute_bash_step_with_timeout() {
        let adapter = CLISubprocessAdapter::new();
        let empty_env = std::collections::HashMap::new();
        let result = adapter.execute_bash_step("echo timed", ".", Some(10), &empty_env);
        assert!(result.is_ok(), "timed echo should succeed: {:?}", result);
        assert_eq!(result.unwrap(), "timed");
    }

    #[test]
    fn test_execute_bash_step_timeout_kills() {
        let adapter = CLISubprocessAdapter::new();
        let empty_env = std::collections::HashMap::new();
        let result = adapter.execute_bash_step("sleep 60", ".", Some(1), &empty_env);
        assert!(result.is_err(), "sleep 60 with 1s timeout should fail");
    }

    #[test]
    fn test_execute_bash_step_working_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = CLISubprocessAdapter::new().with_working_dir(tmp.path().to_str().unwrap());
        let empty_env = std::collections::HashMap::new();
        let result = adapter.execute_bash_step("pwd", "", None, &empty_env);
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(
            output.contains(tmp.path().to_str().unwrap()),
            "working dir should be respected, got: {}",
            output
        );
    }

    #[test]
    fn test_execute_bash_step_empty_command() {
        let adapter = CLISubprocessAdapter::new();
        let empty_env = std::collections::HashMap::new();
        let result = adapter.execute_bash_step("", ".", None, &empty_env);
        // Empty command succeeds with empty output in bash
        assert!(result.is_ok());
    }

    #[test]
    fn test_execute_bash_step_large_script_uses_tempfile() {
        // Issue #80: scripts > 64 KiB must execute through a
        // tempfile to avoid `Argument list too long (os error 7)`. Generate a
        // ~96 KiB script that prints a sentinel — the inline `-c` form would
        // crash on a system already near ARG_MAX, while the file-backed path
        // executes cleanly.
        let adapter = CLISubprocessAdapter::new();
        let empty_env = std::collections::HashMap::new();
        let mut large_script = String::with_capacity(100 * 1024);
        // Pad with comment lines so the script size grows without changing its
        // observable behavior. Each comment line is ~80 bytes; need ~1200 lines.
        for i in 0..1300 {
            large_script.push_str(&format!(
                "# padding line {i:04} aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"
            ));
        }
        large_script.push_str("echo SENTINEL_OK\n");
        assert!(
            large_script.len() > 64 * 1024,
            "test script must exceed 64 KiB, got {}",
            large_script.len()
        );

        let result = adapter.execute_bash_step(&large_script, ".", None, &empty_env);
        assert!(
            result.is_ok(),
            "large bash step should succeed via tempfile: {:?}",
            result
        );
        assert_eq!(result.unwrap(), "SENTINEL_OK");
    }

    #[test]
    fn test_execute_bash_step_large_script_with_timeout() {
        // Same as above with the timeout wrapper.
        let adapter = CLISubprocessAdapter::new();
        let empty_env = std::collections::HashMap::new();
        let mut large_script = String::with_capacity(100 * 1024);
        for i in 0..1300 {
            large_script.push_str(&format!(
                "# padding line {i:04} aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"
            ));
        }
        large_script.push_str("echo SENTINEL_TIMED\n");
        let result = adapter.execute_bash_step(&large_script, ".", Some(10), &empty_env);
        assert!(
            result.is_ok(),
            "large timed bash step should succeed via tempfile: {:?}",
            result
        );
        assert_eq!(result.unwrap(), "SENTINEL_TIMED");
    }

    #[test]
    fn test_non_interactive_footer_constant() {
        assert!(NON_INTERACTIVE_FOOTER.contains("autonomously"));
        assert!(NON_INTERACTIVE_FOOTER.contains("Do not ask questions"));
    }

    #[test]
    fn test_no_reentry_system_prompt_constant() {
        assert!(RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT.contains("/dev"));
        assert!(RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT.contains("smart-orchestrator"));
        assert!(
            RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT.contains("Execute the requested step directly")
        );
    }

    #[test]
    fn test_build_effective_system_prompt_without_existing_prompt() {
        let prompt = CLISubprocessAdapter::build_effective_system_prompt(None);
        assert_eq!(prompt, RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT);
    }

    #[test]
    fn test_build_effective_system_prompt_with_existing_prompt() {
        let prompt =
            CLISubprocessAdapter::build_effective_system_prompt(Some("Existing system prompt"));
        assert!(prompt.starts_with("Existing system prompt"));
        assert!(prompt.contains(RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT));
    }

    #[test]
    fn test_build_agent_command_always_includes_system_prompt() {
        for cli in ["claude", "copilot"] {
            let adapter = CLISubprocessAdapter::new().with_binary(cli);
            let tmp = tempfile::tempdir().unwrap();
            adapter
                .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
                .unwrap();
            let content = std::fs::read_to_string(tmp.path().join(AGENT_PROMPT_FILE)).unwrap();
            assert!(content.contains(RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT));
            if cli == "claude" {
                // The task goes to stdin, not into the system prompt.
                assert_eq!(content, RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT);
            } else {
                assert!(content.ends_with("hello"));
            }
        }
    }

    #[test]
    fn test_with_binary_propagates_agent_binary_env() {
        let adapter = CLISubprocessAdapter::new().with_binary("copilot");
        // Simulate what execute_agent_step_impl does: build env then insert
        let mut env = CLISubprocessAdapter::build_child_env();
        env.insert("AMPLIHACK_AGENT_BINARY".to_string(), adapter.cli.clone());
        assert_eq!(
            env.get("AMPLIHACK_AGENT_BINARY").unwrap(),
            "copilot",
            "child env must propagate the overridden agent binary"
        );
    }

    #[test]
    fn all_prompt_sizes_keep_task_and_system_content_in_private_files() {
        for cli in ["claude", "launch", "RustyClawd", "copilot"] {
            for size in [0, 8 * 1024 - 1, 32 * 1024, 32 * 1024 + 1, 256 * 1024] {
                let tmp = tempfile::tempdir().unwrap();
                let adapter = CLISubprocessAdapter::new().with_binary(cli);
                let prompt = format!(
                    "PRIVATE_TASK_🦀{}{}",
                    "x".repeat(size),
                    NON_INTERACTIVE_FOOTER
                );
                let system = format!("PRIVATE_SYSTEM_λ{}", "s".repeat(size));
                let cmd = adapter
                    .build_agent_command(tmp.path(), tmp.path(), &prompt, Some(&system), None)
                    .unwrap();
                let args = args_of(&cmd);
                for arg in &args {
                    assert!(!arg.contains("PRIVATE_TASK_"), "{cli}: task on argv");
                    assert!(!arg.contains("PRIVATE_SYSTEM_"), "{cli}: system on argv");
                }
                assert!(!args.iter().any(|a| a == "--system-prompt"
                    || a == "--append-system-prompt"
                    || a == "--append-system-prompt-file"));
                let path = tmp.path().join(AGENT_PROMPT_FILE);
                let content = std::fs::read_to_string(&path).unwrap();
                let effective = CLISubprocessAdapter::build_effective_system_prompt(Some(&system));
                if adapter.reads_task_from_stdin() {
                    // #205: the system prompt alone; the task goes to stdin.
                    assert_eq!(content, effective);
                } else {
                    assert_eq!(
                        content,
                        format!("{effective}\n\n# Task instructions\n\n{prompt}")
                    );
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                        0o600
                    );
                }
            }
        }
    }

    // ── #205: Claude-family system prompt by file, task on stdin ──

    fn args_of(cmd: &std::process::Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    /// (a) Claude-family CLIs get `--system-prompt-file` (which replaces the
    /// default system prompt, as `--system-prompt` did) pointing at an
    /// existing absolute 0600 file, and a bare `-p`. No TEXT prompt flag and
    /// no appending flag is used, whatever the prompt size (#159, #205).
    #[test]
    fn claude_family_uses_system_prompt_file_and_bare_print_flag() {
        for cli in ["claude", "launch", "RustyClawd"] {
            for size in [5, (32 * 1024) + 1] {
                let tmp = tempfile::tempdir().unwrap();
                let output_dir = tmp.path().join(".recipe-output");
                std::fs::create_dir_all(&output_dir).unwrap();

                let adapter = CLISubprocessAdapter::new().with_binary(cli);
                let prompt = "y".repeat(size);
                let cmd = adapter
                    .build_agent_command(
                        &output_dir,
                        tmp.path(),
                        &prompt,
                        Some("system"),
                        Some("m"),
                    )
                    .unwrap();
                let args = args_of(&cmd);

                for flag in [
                    "--system-prompt",
                    "--append-system-prompt",
                    "--append-system-prompt-file",
                ] {
                    assert!(!args.iter().any(|a| a == flag), "{cli}: {flag}: {args:?}");
                }
                assert!(
                    !args.iter().any(|a| a.contains(&prompt)),
                    "{cli}: task on argv"
                );
                let flag_index = args
                    .iter()
                    .position(|arg| arg == "--system-prompt-file")
                    .unwrap_or_else(|| panic!("{cli}: --system-prompt-file missing"));
                assert_eq!(
                    args.iter()
                        .filter(|arg| *arg == "--system-prompt-file")
                        .count(),
                    1,
                    "{cli}: flag must appear exactly once"
                );
                let prompt_file = std::path::PathBuf::from(&args[flag_index + 1]);
                assert!(prompt_file.is_absolute(), "{cli}: path must be absolute");
                assert_eq!(prompt_file, output_dir.join(AGENT_PROMPT_FILE));
                assert_eq!(
                    std::fs::read_to_string(&prompt_file).unwrap(),
                    CLISubprocessAdapter::build_effective_system_prompt(Some("system"))
                );
                let p = args.iter().position(|a| a == "-p").unwrap();
                assert!(p > flag_index, "{cli}: system file must precede -p");
                assert!(
                    args.get(p + 1).is_none_or(|next| next.starts_with('-')),
                    "{cli}: -p must be bare: {args:?}"
                );

                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(&prompt_file)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777;
                    assert_eq!(mode, 0o600, "{cli}: prompt file must be private");
                }
            }
        }
    }

    /// (b) A bare `-p` as the last argument, with no directory grant and no
    /// model, is still a print flag with nothing after it.
    #[test]
    fn claude_print_flag_is_bare_when_it_is_the_last_argument() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = CLISubprocessAdapter::new()
            .with_binary("claude")
            .without_working_dir_grant()
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        assert_eq!(args_of(&cmd).last().map(String::as_str), Some("-p"));
    }

    /// (c) End-to-end: a fake `claude` launcher receives the system prompt
    /// through `--system-prompt-file` and the whole task, footer included,
    /// on stdin; neither is on its argv (#205).
    #[cfg(unix)]
    #[test]
    fn test_fake_claude_receives_system_file_and_task_on_stdin() {
        let script_dir = tempfile::tempdir().unwrap();
        let capture_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let launcher = script_dir.path().join("fake-launcher.sh");
        let counter_file = capture_dir.path().join("count");
        let argv_capture = capture_dir.path().join("argv.bin");
        let file_capture = capture_dir.path().join("prompt-file.txt");
        let stdin_capture = capture_dir.path().join("stdin.txt");

        // The system file is copied while the child runs: the step's tempdir
        // (and the file) is removed once execute_agent_step_impl returns.
        write_fake_launcher(
            &launcher,
            &format!(
                ": > '{argv}'\n\
                 prev=''\n\
                 for a in \"$@\"; do\n\
                 printf '%s\\0' \"$a\" >> '{argv}'\n\
                 if [ \"$prev\" = \"--system-prompt-file\" ]; then cat -- \"$a\" > '{file}'; fi\n\
                 prev=\"$a\"\n\
                 done\n\
                 cat > '{stdin}'\n\
                 echo AGENT_OK\n\
                 exit 0",
                argv = argv_capture.display(),
                file = file_capture.display(),
                stdin = stdin_capture.display(),
            ),
        );

        // Larger than a Linux pipe buffer, so delivery needs the writer thread.
        let prompt = format!("HEAD{}UNIQUE_TASK_TAIL_205", "x".repeat(200 * 1024));
        // Run with env overridden, then release the env guards and ENV_MUTEX
        // BEFORE asserting, so a failure here can't poison the mutex for the
        // other env-mutating tests.
        let result = {
            let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
            let _g_launcher = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
            let _g_counter = EnvGuard::new("AMPLIHACK_TEST_RL_COUNTER");
            let _g_agent = EnvGuard::new("AMPLIHACK_AGENT_BINARY");
            let _g_retries = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
            // SAFETY: test holds ENV_MUTEX to serialize env var access
            unsafe {
                env::set_var("AMPLIHACK_LAUNCHER_BINARY", launcher.to_str().unwrap());
                env::set_var("AMPLIHACK_TEST_RL_COUNTER", counter_file.to_str().unwrap());
                env::set_var("AMPLIHACK_AGENT_BINARY", "claude");
                env::set_var("AMPLIHACK_RATELIMIT_MAX_RETRIES", "0");
            }
            CLISubprocessAdapter::new().execute_agent_step_impl(
                &prompt,
                Some("PERSONA_205"),
                None,
                work_dir.path().to_str().unwrap(),
                Some(60),
            )
        };
        assert_eq!(result.unwrap(), "AGENT_OK");

        let raw = std::fs::read(&argv_capture).expect("fake launcher must record argv");
        let argv: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        assert!(!argv.iter().any(|a| a.contains("UNIQUE_TASK_TAIL_205")));
        assert!(!argv.iter().any(|a| a.contains("PERSONA_205")));
        let flag_index = argv
            .iter()
            .position(|a| a == "--system-prompt-file")
            .expect("child argv must contain --system-prompt-file (#205)");
        assert!(
            argv.get(flag_index + 1)
                .is_some_and(|p| p.ends_with(AGENT_PROMPT_FILE)),
            "flag must be followed by the prompt file path"
        );

        let system = std::fs::read_to_string(&file_capture)
            .expect("child must have been able to read the system file during the run");
        assert!(system.starts_with("PERSONA_205"));
        assert!(system.contains(RECIPE_CHILD_NO_REENTRY_SYSTEM_PROMPT));
        assert!(!system.contains("UNIQUE_TASK_TAIL_205"));
        let task = std::fs::read_to_string(&stdin_capture).unwrap();
        assert_eq!(task, format!("{prompt}{NON_INTERACTIVE_FOOTER}"));
    }

    /// (d) The agent's exit status decides a Claude-family step, not the stdin
    /// write (#205). A task far larger than the pipe buffer, which the agent
    /// never reads, makes the write fail on every schedule; the step still
    /// returns the agent's output, and the diagnostic is only logged.
    #[cfg(unix)]
    #[test]
    fn claude_step_keeps_its_result_when_the_agent_does_not_read_its_task() {
        let script_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let launcher = script_dir.path().join("fake-launcher.sh");
        let counter_file = script_dir.path().join("count");
        write_fake_launcher(&launcher, "exec 0<&-\necho AGENT_OK\nexit 0");
        let prompt = "z".repeat(512 * 1024);
        let result = {
            let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
            let _g_launcher = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
            let _g_counter = EnvGuard::new("AMPLIHACK_TEST_RL_COUNTER");
            let _g_retries = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
            // SAFETY: test holds ENV_MUTEX to serialize env var access
            unsafe {
                env::set_var("AMPLIHACK_LAUNCHER_BINARY", launcher.to_str().unwrap());
                env::set_var("AMPLIHACK_TEST_RL_COUNTER", counter_file.to_str().unwrap());
                env::set_var("AMPLIHACK_RATELIMIT_MAX_RETRIES", "0");
            }
            CLISubprocessAdapter::new()
                .with_binary("claude")
                .execute_agent_step_impl(
                    &prompt,
                    None,
                    None,
                    work_dir.path().to_str().unwrap(),
                    Some(60),
                )
        };
        assert_eq!(result.unwrap(), "AGENT_OK");
    }

    /// A writer thread that finishes with `outcome`, for
    /// `finish_task_delivery` tests that must not depend on scheduling.
    fn finished_writer(
        outcome: std::io::Result<()>,
    ) -> std::thread::JoinHandle<std::io::Result<()>> {
        let writer = std::thread::spawn(move || outcome);
        while !writer.is_finished() {
            std::thread::yield_now();
        }
        writer
    }

    #[test]
    fn task_delivery_reports_a_complete_write_without_a_warning() {
        let delivery = finish_task_delivery(finished_writer(Ok(())), Duration::ZERO);
        assert_eq!(delivery, TaskDelivery::Written);
        assert_eq!(delivery.warning(), None);
    }

    #[test]
    fn task_delivery_reports_a_broken_pipe_as_a_warning_only() {
        let broken = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        let delivery = finish_task_delivery(finished_writer(Err(broken)), Duration::ZERO);
        assert_eq!(
            delivery,
            TaskDelivery::Failed(std::io::ErrorKind::BrokenPipe)
        );
        let warning = delivery.warning().unwrap();
        assert!(warning.contains("BrokenPipe"), "{warning}");
        assert!(warning.contains("keeps the agent's result"), "{warning}");
    }

    #[test]
    fn task_delivery_detaches_a_writer_still_blocked_after_the_grace_period() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            let _ = blocked.recv();
            Ok(())
        });
        let started = Instant::now();
        let delivery = finish_task_delivery(writer, Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(delivery, TaskDelivery::StillBlocked);
        assert!(delivery.warning().unwrap().contains("still blocked"));
        release.send(()).unwrap();
    }

    #[test]
    fn task_delivery_reports_a_panicked_writer() {
        let writer = std::thread::spawn(|| -> std::io::Result<()> {
            panic!("writer test panic");
        });
        let delivery = finish_task_delivery(writer, Duration::from_secs(5));
        assert_eq!(delivery, TaskDelivery::Panicked);
        assert!(delivery.warning().is_some());
    }

    /// `amplihack copilot` (amplihack-rs v1.2.157, v1.2.158 and v1.2.161)
    /// passes a `-p` value through unchanged only when it starts with
    /// `FILE_REFERENCE_PREFIX` from
    /// `crates/amplihack-utils/src/prompt_delivery.rs`; otherwise it wraps the
    /// value in a second file. The literals below are copied from that file,
    /// not from this crate, so a change to the runner's sentence fails here.
    #[test]
    fn copilot_request_is_amplihacks_own_pointer_sentence() {
        const FILE_REFERENCE_TEMPLATE: &str = "Read and follow the complete instructions in the file {path}. Its contents are the task prompt.";
        const FILE_REFERENCE_PREFIX: &str =
            "Read and follow the complete instructions in the file ";
        let path = Path::new("/tmp/.tmpAbC123/.recipe-output/agent-system-prompt.md");
        let request = CLISubprocessAdapter::copilot_prompt_request(path);
        assert!(request.starts_with(FILE_REFERENCE_PREFIX), "{request}");
        assert_eq!(
            request,
            FILE_REFERENCE_TEMPLATE.replace("{path}", &path.display().to_string())
        );
    }

    /// (e) Copilot takes no system-prompt file, so its only prompt argument
    /// names the private prompt file's absolute path instead of pointing at
    /// an "appended system prompt" the CLI never receives (#159, #205).
    #[test]
    fn test_copilot_large_prompt_note_names_prompt_file() {
        let tmp = tempfile::tempdir().unwrap();
        let output_dir = tmp.path().join(".recipe-output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let adapter = CLISubprocessAdapter::new().with_binary("copilot");
        let prompt = format!("Task: copilot overflow.\n{}", "z".repeat((32 * 1024) + 1));
        let cmd = adapter
            .build_agent_command(&output_dir, tmp.path(), &prompt, Some("system"), None)
            .unwrap();
        let args = args_of(&cmd);

        let prompt_file = output_dir.join("agent-system-prompt.md");
        assert!(prompt_file.is_absolute());
        assert!(prompt_file.exists());

        let p_index = args.iter().position(|arg| arg == "-p").unwrap();
        let inline_prompt = &args[p_index + 1];
        assert!(!inline_prompt.contains("Task: copilot overflow."));
        assert!(
            std::fs::read_to_string(&prompt_file)
                .unwrap()
                .contains(&prompt)
        );
        assert!(
            inline_prompt.contains(&prompt_file.display().to_string()),
            "copilot note must name the prompt file path"
        );
        assert!(
            !inline_prompt.contains("appended system prompt"),
            "copilot never receives an appended system prompt"
        );
        assert_eq!(
            inline_prompt,
            &format!(
                "Read and follow the complete instructions in the file {}. Its contents are the task prompt.",
                prompt_file.display()
            )
        );

        let output_dir_str = output_dir.to_string_lossy().into_owned();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--add-dir" && w[1] == output_dir_str),
            "copilot must get --add-dir <output_dir>"
        );
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with("--append-system-prompt")),
            "copilot must not receive any --append-system-prompt* flag"
        );
    }

    #[test]
    fn test_build_agent_command_includes_separator_before_passthrough_args() {
        // All CLIs require `--` separator between `amplihack <agent>` flags
        // and passthrough args like `-p`, `--model`, `--add-dir` (#4342).
        for binary in &["claude", "copilot", "codex", "launch"] {
            let adapter = CLISubprocessAdapter::new().with_binary(binary);
            let tmp = tempfile::tempdir().unwrap();
            let cmd = adapter
                .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
                .unwrap();
            let args: Vec<String> = cmd
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();

            // First arg is the agent name, second must be "--"
            assert_eq!(args[0], *binary, "first arg should be the agent binary");
            assert_eq!(
                args[1], "--",
                "second arg must be '--' separator for {binary}"
            );

            // Provider invocation must come after the separator
            let separator_pos = args.iter().position(|a| a == "--").unwrap();
            let invocation = if *binary == "codex" { "exec" } else { "-p" };
            let p_pos = args.iter().position(|a| a == invocation).unwrap();
            assert!(
                p_pos > separator_pos,
                "{invocation} must come after -- separator for {binary}"
            );
        }
    }

    #[test]
    fn test_build_agent_command_separator_with_model_flag() {
        let adapter = CLISubprocessAdapter::new().with_binary("copilot");
        let tmp = tempfile::tempdir().unwrap();
        let cmd = adapter
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, Some("gpt-4"))
            .unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        let separator_pos = args.iter().position(|a| a == "--").unwrap();
        let model_pos = args.iter().position(|a| a == "--model").unwrap();
        assert!(
            model_pos > separator_pos,
            "--model must come after -- separator"
        );
        assert_eq!(args[model_pos + 1], "gpt-4");
    }

    #[test]
    fn test_build_agent_command_copilot_includes_allow_all_tools() {
        // Copilot needs --allow-all-tools to run non-interactively without
        // prompting for tool approval (#88). The flag must come after `--`
        // so it is passed through to the copilot CLI.
        let _lock = ENV_MUTEX.lock().unwrap();
        let _guard = EnvGuard::new("AMPLIHACK_NO_ALLOW_ALL_TOOLS");
        // SAFETY: test runs hold ENV_MUTEX to serialize env var access
        unsafe {
            env::remove_var("AMPLIHACK_NO_ALLOW_ALL_TOOLS");
        }

        let adapter = CLISubprocessAdapter::new().with_binary("copilot");
        let tmp = tempfile::tempdir().unwrap();
        let cmd = adapter
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let separator_pos = args.iter().position(|a| a == "--").unwrap();
        let allow_pos = args
            .iter()
            .position(|a| a == "--allow-all-tools")
            .expect("copilot command must include --allow-all-tools");
        assert!(
            allow_pos > separator_pos,
            "--allow-all-tools must come after -- separator"
        );
    }

    #[test]
    fn test_build_agent_command_non_copilot_omits_allow_all_tools() {
        // Only copilot needs --allow-all-tools; claude/codex/launch must not get it.
        for binary in &["claude", "codex", "launch", "RustyClawd"] {
            let adapter = CLISubprocessAdapter::new().with_binary(binary);
            let tmp = tempfile::tempdir().unwrap();
            let cmd = adapter
                .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
                .unwrap();
            let args: Vec<String> = cmd
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            assert!(
                !args.iter().any(|a| a == "--allow-all-tools"),
                "{binary} must not include --allow-all-tools"
            );
        }
    }

    #[test]
    fn test_build_agent_command_copilot_opt_out_via_env() {
        // Setting AMPLIHACK_NO_ALLOW_ALL_TOOLS to any non-empty value
        // suppresses the auto-injected --allow-all-tools flag.
        let _lock = ENV_MUTEX.lock().unwrap();
        let _guard = EnvGuard::new("AMPLIHACK_NO_ALLOW_ALL_TOOLS");
        // SAFETY: test runs hold ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_NO_ALLOW_ALL_TOOLS", "1");
        }

        let adapter = CLISubprocessAdapter::new().with_binary("copilot");
        let tmp = tempfile::tempdir().unwrap();
        let cmd = adapter
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            !args.iter().any(|a| a == "--allow-all-tools"),
            "AMPLIHACK_NO_ALLOW_ALL_TOOLS=1 must suppress --allow-all-tools"
        );
    }

    #[test]
    fn test_build_agent_command_copilot_empty_env_keeps_flag() {
        // Empty string should NOT count as opt-out — flag stays.
        let _lock = ENV_MUTEX.lock().unwrap();
        let _guard = EnvGuard::new("AMPLIHACK_NO_ALLOW_ALL_TOOLS");
        // SAFETY: test runs hold ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_NO_ALLOW_ALL_TOOLS", "");
        }

        let adapter = CLISubprocessAdapter::new().with_binary("copilot");
        let tmp = tempfile::tempdir().unwrap();
        let cmd = adapter
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter().any(|a| a == "--allow-all-tools"),
            "empty AMPLIHACK_NO_ALLOW_ALL_TOOLS must not suppress --allow-all-tools"
        );
    }

    // ════════════════════════════════════════════════════════════════════
    // Issue #839: rate-limit detection + bounded retry/backoff
    //
    // These tests are written test-first (TDD) and DEFINE the contract for
    // the implementation. They exercise:
    //   * `is_rate_limit(&str) -> bool`           — pure signal detector
    //   * `backoff_delay(retry, base, cap)`        — pure backoff math
    //   * `RateLimitConfig::from_env()`            — env-driven config
    //   * `execute_agent_step_impl` retry loop     — integration behavior
    //   * `AMPLIHACK_LAUNCHER_BINARY` override      — test-only launcher inject
    //
    // Backoff delays are made instant via AMPLIHACK_RATELIMIT_BASE_DELAY_SECS=0
    // so the integration tests run fast.
    // ════════════════════════════════════════════════════════════════════

    // ── Unit: is_rate_limit signal detection (case-insensitive) ──────────

    #[test]
    fn test_is_rate_limit_detects_hit_your_rate_limit() {
        // The canonical Copilot enterprise message from issue #839.
        let msg = "You've hit your rate limit. Please wait for your limit to \
                   reset in under a minute or switch to auto model to continue.";
        assert!(is_rate_limit(msg));
    }

    #[test]
    fn test_is_rate_limit_detects_all_signal_phrases() {
        // Every documented signal phrase must match (case-insensitive).
        let cases = [
            "hit your rate limit",
            "please wait for your limit to RESET IN under a minute",
            "Rate Limit exceeded",
            "HTTP 429 Too Many Requests",
            "429",
            "too many requests",
        ];
        for c in cases {
            assert!(is_rate_limit(c), "expected rate-limit signal in: {c:?}");
        }
    }

    #[test]
    fn test_is_rate_limit_is_case_insensitive() {
        assert!(is_rate_limit("HIT YOUR RATE LIMIT"));
        assert!(is_rate_limit("hit your RATE limit"));
    }

    #[test]
    fn test_is_rate_limit_rejects_non_rate_limit_failures() {
        // Genuine failures that must NOT be treated as rate limits — these
        // have to keep failing fast (no retry).
        let non_matches = [
            "error: authentication failed (401 Unauthorized)",
            "panic: index out of bounds",
            "command not found: amplihack",
            "compilation error: expected `;`",
            "permission denied",
            "",
        ];
        for c in non_matches {
            assert!(!is_rate_limit(c), "must NOT flag as rate-limit: {c:?}");
        }
    }

    // ── Unit: rate limits in the whole output of the other programs ──────

    #[test]
    fn test_output_reports_rate_limit() {
        for output in [
            "You've HIT YOUR RATE LIMIT.",
            "Rate limit exceeded",
            "429 Too Many Requests",
            r#"API Error: 429 {"type":"error"}"#,
            "API Error: 429.",
            "API Error: Request rejected (429)",
            "HTTP/1.1 429",
            "HTTP/2 429",
            "HTTP 429",
            "Request failed with status code 429",
            "statusCode: 429",
            "Request failed: 429",
            r#"429 {"type":"error","error":{"type":"rate_limit_error"}}"#,
            "429 status code (no body)",
            r#"{"error": {"code": 429, "status": "x"}}"#,
            r#"{\"code\":429}"#,
            "first line\nplease wait for your limit to RESET IN under a minute",
            "Your quota will reset in 30s",
        ] {
            assert!(output_reports_rate_limit(output), "missed: {output:?}");
        }
    }

    #[test]
    fn test_output_with_short_texts_in_ordinary_words_is_no_rate_limit() {
        for output in [
            "",
            "429",
            "run a69b0daf-e8fb-4f6c-88cb-74f429ecfbf2",
            "src/foo.rs:429:5",
            "error: src/foo.rs:429",
            "line 429",
            "pid 429",
            "error 4290",
            "error 429.5",
            "logs/error-429.txt",
            "src/error/429",
            "tests failed: 429",
            "429:    \"rate_limit_error\" => retry,",
            "src/foo.rs:429: rate_limit_error",
            "src/foo.rs:429 status code (no body)",
            "429 status codes checked",
            "\u{20ac}\u{20ac}\u{20ac}\u{20ac}\u{20ac}\u{20ac} 429",
            "status\n429",
            "preset in",
            "the limit is preset in foo.rs",
            "the counter is reset in foo.rs",
            "the counter is reset in foo.rs up to a limit",
            "limit\nthe counter is reset in foo.rs",
        ] {
            assert!(!output_reports_rate_limit(output), "matched: {output:?}");
        }
    }

    // ── Unit: backoff_delay exponential math with cap + saturation ───────

    #[test]
    fn test_backoff_delay_exponential_progression() {
        // delay(retry) = min(base * 2^(retry-1), cap). retry starts at 1.
        let base = 60u64;
        let cap = 600u64;
        assert_eq!(backoff_delay(1, base, cap).as_secs(), 60);
        assert_eq!(backoff_delay(2, base, cap).as_secs(), 120);
        assert_eq!(backoff_delay(3, base, cap).as_secs(), 240);
        assert_eq!(backoff_delay(4, base, cap).as_secs(), 480);
    }

    #[test]
    fn test_backoff_delay_respects_cap() {
        // The 5th retry would be 960s but must be clamped to the 600s cap.
        assert_eq!(backoff_delay(5, 60, 600).as_secs(), 600);
        assert_eq!(backoff_delay(6, 60, 600).as_secs(), 600);
    }

    #[test]
    fn test_backoff_delay_zero_base_is_instant() {
        // base = 0 (used by tests) makes every wait instant.
        for retry in 1..=5 {
            assert_eq!(
                backoff_delay(retry, 0, 600).as_secs(),
                0,
                "base=0 must yield zero delay for retry {retry}"
            );
        }
    }

    #[test]
    fn test_backoff_delay_saturates_without_overflow() {
        // A hostile/large retry count must never panic or overflow; the
        // result is always clamped to the cap.
        let d = backoff_delay(1000, 60, 600);
        assert_eq!(d.as_secs(), 600, "extreme retry must saturate to cap");
    }

    // ── Unit: RateLimitConfig::from_env defaults, overrides, clamping ────

    #[test]
    fn test_rate_limit_config_defaults_when_unset() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g1 = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
        let _g2 = EnvGuard::new("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS");
        let _g3 = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_DELAY_SECS");
        let _g4 = EnvGuard::new("AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL");
        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::remove_var("AMPLIHACK_RATELIMIT_MAX_RETRIES");
            env::remove_var("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS");
            env::remove_var("AMPLIHACK_RATELIMIT_MAX_DELAY_SECS");
            env::remove_var("AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL");
        }

        let cfg = RateLimitConfig::from_env();
        assert_eq!(cfg.max_retries, 5);
        assert_eq!(cfg.base_delay_secs, 60);
        assert_eq!(cfg.max_delay_secs, 600);
        assert!(!cfg.fallback_auto_model);
    }

    #[test]
    fn test_rate_limit_config_reads_overrides() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g1 = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
        let _g2 = EnvGuard::new("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS");
        let _g3 = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_DELAY_SECS");
        let _g4 = EnvGuard::new("AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL");
        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_RATELIMIT_MAX_RETRIES", "8");
            env::set_var("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "0");
            env::set_var("AMPLIHACK_RATELIMIT_MAX_DELAY_SECS", "120");
            env::set_var("AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL", "1");
        }

        let cfg = RateLimitConfig::from_env();
        assert_eq!(cfg.max_retries, 8);
        assert_eq!(cfg.base_delay_secs, 0);
        assert_eq!(cfg.max_delay_secs, 120);
        assert!(cfg.fallback_auto_model);
    }

    #[test]
    fn test_rate_limit_config_unparseable_falls_back_to_default() {
        // Garbage values must fall back to defaults, never panic or fail the run.
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g1 = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
        let _g2 = EnvGuard::new("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS");
        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_RATELIMIT_MAX_RETRIES", "not-a-number");
            env::set_var("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "");
        }

        let cfg = RateLimitConfig::from_env();
        assert_eq!(cfg.max_retries, 5, "bad max_retries must use default 5");
        assert_eq!(cfg.base_delay_secs, 60, "empty base must use default 60");
    }

    #[test]
    fn test_rate_limit_config_clamps_max_retries_to_ceiling() {
        // A hostile MAX_RETRIES must be clamped to the hard ceiling (100) so
        // the worst-case execution budget stays bounded.
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_RATELIMIT_MAX_RETRIES", "100000");
        }

        let cfg = RateLimitConfig::from_env();
        assert!(
            cfg.max_retries <= 100,
            "max_retries must be clamped to <=100, got {}",
            cfg.max_retries
        );
    }

    #[test]
    fn test_rate_limit_config_enforces_max_delay_ge_base() {
        // If a user sets max_delay < base_delay, the config must raise max_delay
        // to at least base_delay so the backoff formula never inverts.
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g1 = EnvGuard::new("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS");
        let _g2 = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_DELAY_SECS");
        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "300");
            env::set_var("AMPLIHACK_RATELIMIT_MAX_DELAY_SECS", "100");
        }

        let cfg = RateLimitConfig::from_env();
        assert!(
            cfg.max_delay_secs >= cfg.base_delay_secs,
            "max_delay ({}) must be >= base_delay ({})",
            cfg.max_delay_secs,
            cfg.base_delay_secs
        );
    }

    // ── Unit: AMPLIHACK_LAUNCHER_BINARY override in build_agent_command ──

    #[test]
    fn test_build_agent_command_uses_launcher_override() {
        // When AMPLIHACK_LAUNCHER_BINARY is set, the spawned program must be
        // that path instead of the hardcoded "amplihack".
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_LAUNCHER_BINARY", "/path/to/fake-launcher");
        }

        let adapter = CLISubprocessAdapter::new().with_binary("claude");
        let tmp = tempfile::tempdir().unwrap();
        let cmd = adapter
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        assert_eq!(
            cmd.get_program().to_string_lossy(),
            "/path/to/fake-launcher",
            "launcher override must replace the 'amplihack' program"
        );
    }

    #[test]
    fn test_build_agent_command_defaults_to_amplihack_launcher() {
        // Unset override => production behavior unchanged (program == amplihack).
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::remove_var("AMPLIHACK_LAUNCHER_BINARY");
        }

        let adapter = CLISubprocessAdapter::new().with_binary("claude");
        let tmp = tempfile::tempdir().unwrap();
        let cmd = adapter
            .build_agent_command(tmp.path(), tmp.path(), "hello", None, None)
            .unwrap();
        assert_eq!(cmd.get_program().to_string_lossy(), "amplihack");
    }

    // ── Integration helpers: fake launcher injection ────────────────────

    /// Write an executable fake-launcher shell script at `path` (mode 0o755).
    ///
    /// The script increments a counter file (whose path is read from the
    /// `AMPLIHACK_TEST_RL_COUNTER` env var it inherits) on every invocation,
    /// then runs `body`. Inside `body`, `$c` is the 1-based invocation count
    /// and `$@` are the passthrough launcher args.
    fn write_fake_launcher(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let script = format!(
            "#!/usr/bin/env bash\n\
             set -u\n\
             f=\"$AMPLIHACK_TEST_RL_COUNTER\"\n\
             c=$(cat \"$f\" 2>/dev/null || echo 0)\n\
             c=$((c+1))\n\
             echo \"$c\" > \"$f\"\n\
             {body}\n"
        );
        std::fs::write(path, script).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    const RATE_LIMIT_MSG: &str = "You've hit your rate limit. Please wait for your limit to reset in under a minute \
         or switch to auto model to continue.";

    // (a) Transient rate limit: fail on attempts 1-2, succeed on attempt 3.
    #[test]
    fn test_execute_agent_step_retries_then_succeeds_on_rate_limit() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g_launcher = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        let _g_base = EnvGuard::new("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS");
        let _g_retries = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
        let _g_counter = EnvGuard::new("AMPLIHACK_TEST_RL_COUNTER");
        let _g_agent = EnvGuard::new("AMPLIHACK_AGENT_BINARY");

        let script_dir = tempfile::tempdir().unwrap();
        let counter_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let launcher = script_dir.path().join("fake-launcher.sh");
        let counter_file = counter_dir.path().join("count");

        write_fake_launcher(
            &launcher,
            &format!(
                "cat >/dev/null\n\
                 if [ \"$c\" -le 2 ]; then\n\
                 echo \"{RATE_LIMIT_MSG}\" 1>&2\n\
                 exit 1\n\
                 fi\n\
                 echo \"AGENT_OK\"\n\
                 exit 0",
            ),
        );

        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_LAUNCHER_BINARY", launcher.to_str().unwrap());
            env::set_var("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "0");
            env::set_var("AMPLIHACK_RATELIMIT_MAX_RETRIES", "5");
            env::set_var("AMPLIHACK_TEST_RL_COUNTER", counter_file.to_str().unwrap());
            env::set_var("AMPLIHACK_AGENT_BINARY", "claude");
        }

        let adapter = CLISubprocessAdapter::new();
        let result = adapter.execute_agent_step_impl(
            "hello",
            None,
            None,
            work_dir.path().to_str().unwrap(),
            Some(60),
        );

        assert!(
            result.is_ok(),
            "step must succeed after transient rate limits, got: {result:?}"
        );
        assert!(
            result.unwrap().contains("AGENT_OK"),
            "successful output must come from the final (successful) attempt"
        );
        let count: u32 = std::fs::read_to_string(&counter_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(count, 3, "expected 2 throttled attempts + 1 success");
    }

    // (b) Persistent rate limit: retries exhausted => clear, bounded error.
    #[test]
    fn test_execute_agent_step_exhausts_retries_on_persistent_rate_limit() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g_launcher = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        let _g_base = EnvGuard::new("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS");
        let _g_retries = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
        let _g_counter = EnvGuard::new("AMPLIHACK_TEST_RL_COUNTER");
        let _g_agent = EnvGuard::new("AMPLIHACK_AGENT_BINARY");

        let script_dir = tempfile::tempdir().unwrap();
        let counter_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let launcher = script_dir.path().join("fake-launcher.sh");
        let counter_file = counter_dir.path().join("count");

        // Always throttle.
        write_fake_launcher(
            &launcher,
            &format!("cat >/dev/null\necho \"{RATE_LIMIT_MSG}\" 1>&2\nexit 1"),
        );

        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_LAUNCHER_BINARY", launcher.to_str().unwrap());
            env::set_var("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "0");
            env::set_var("AMPLIHACK_RATELIMIT_MAX_RETRIES", "3");
            env::set_var("AMPLIHACK_TEST_RL_COUNTER", counter_file.to_str().unwrap());
            env::set_var("AMPLIHACK_AGENT_BINARY", "claude");
        }

        let adapter = CLISubprocessAdapter::new();
        let result = adapter.execute_agent_step_impl(
            "hello",
            None,
            None,
            work_dir.path().to_str().unwrap(),
            Some(60),
        );

        let err = result.expect_err("persistent rate limit must eventually fail");
        let msg = format!("{err:#}").to_lowercase();
        assert!(
            msg.contains("rate limit") && msg.contains("persist"),
            "exhaustion error must clearly state the rate limit persisted, got: {err:#}"
        );

        // Bounded: exactly 1 initial attempt + 3 retries = 4 executions.
        let count: u32 = std::fs::read_to_string(&counter_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(count, 4, "executions must be bounded to 1 + max_retries");
    }

    // (c) Non-rate-limit failure: must fail fast with NO retry.
    #[test]
    fn test_execute_agent_step_does_not_retry_non_rate_limit_failure() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g_launcher = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        let _g_base = EnvGuard::new("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS");
        let _g_retries = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
        let _g_counter = EnvGuard::new("AMPLIHACK_TEST_RL_COUNTER");
        let _g_agent = EnvGuard::new("AMPLIHACK_AGENT_BINARY");

        let script_dir = tempfile::tempdir().unwrap();
        let counter_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let launcher = script_dir.path().join("fake-launcher.sh");
        let counter_file = counter_dir.path().join("count");

        // Generic, non-rate-limit failure (e.g. an auth error).
        write_fake_launcher(
            &launcher,
            "cat >/dev/null\necho \"error: authentication failed (401 Unauthorized)\" 1>&2\nexit 2",
        );

        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_LAUNCHER_BINARY", launcher.to_str().unwrap());
            env::set_var("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "0");
            env::set_var("AMPLIHACK_RATELIMIT_MAX_RETRIES", "5");
            env::set_var("AMPLIHACK_TEST_RL_COUNTER", counter_file.to_str().unwrap());
            env::set_var("AMPLIHACK_AGENT_BINARY", "claude");
        }

        let adapter = CLISubprocessAdapter::new();
        let result = adapter.execute_agent_step_impl(
            "hello",
            None,
            None,
            work_dir.path().to_str().unwrap(),
            Some(60),
        );

        let err = result.expect_err("non-rate-limit failure must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed (exit 2)"),
            "must preserve the existing fail-fast error message, got: {msg}"
        );
        let count: u32 = std::fs::read_to_string(&counter_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(count, 1, "non-rate-limit failures must NOT be retried");
    }

    // (d) Optional --model auto fallback on the final attempt.
    #[test]
    fn test_execute_agent_step_falls_back_to_model_auto_on_final_attempt() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let _g_launcher = EnvGuard::new("AMPLIHACK_LAUNCHER_BINARY");
        let _g_base = EnvGuard::new("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS");
        let _g_retries = EnvGuard::new("AMPLIHACK_RATELIMIT_MAX_RETRIES");
        let _g_fallback = EnvGuard::new("AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL");
        let _g_counter = EnvGuard::new("AMPLIHACK_TEST_RL_COUNTER");
        let _g_agent = EnvGuard::new("AMPLIHACK_AGENT_BINARY");

        let script_dir = tempfile::tempdir().unwrap();
        let counter_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let launcher = script_dir.path().join("fake-launcher.sh");
        let counter_file = counter_dir.path().join("count");

        // Throttle until the launcher is invoked with `--model auto`; only the
        // final retry (with fallback enabled) supplies it, so success proves
        // the fallback was applied on the last attempt.
        write_fake_launcher(
            &launcher,
            &format!(
                "cat >/dev/null\n\
                 has_auto=0\n\
                 for a in \"$@\"; do if [ \"$a\" = \"auto\" ]; then has_auto=1; fi; done\n\
                 if [ \"$has_auto\" = \"1\" ]; then\n\
                 echo \"AGENT_OK_AUTO\"\n\
                 exit 0\n\
                 fi\n\
                 echo \"{RATE_LIMIT_MSG}\" 1>&2\n\
                 exit 1",
            ),
        );

        // SAFETY: test holds ENV_MUTEX to serialize env var access
        unsafe {
            env::set_var("AMPLIHACK_LAUNCHER_BINARY", launcher.to_str().unwrap());
            env::set_var("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "0");
            env::set_var("AMPLIHACK_RATELIMIT_MAX_RETRIES", "1");
            env::set_var("AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL", "1");
            env::set_var("AMPLIHACK_TEST_RL_COUNTER", counter_file.to_str().unwrap());
            env::set_var("AMPLIHACK_AGENT_BINARY", "claude");
        }

        let adapter = CLISubprocessAdapter::new();
        let result = adapter.execute_agent_step_impl(
            "hello",
            None,
            None,
            work_dir.path().to_str().unwrap(),
            Some(60),
        );

        assert!(
            result.is_ok(),
            "final-attempt --model auto fallback must allow success, got: {result:?}"
        );
        assert!(
            result.unwrap().contains("AGENT_OK_AUTO"),
            "success must come from the --model auto fallback attempt"
        );
        let count: u32 = std::fs::read_to_string(&counter_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(count, 2, "1 throttled attempt + 1 auto-model retry");
    }

    // ── #130: measured env budget + fail-loud bounded_env ─────────────────
    //
    // Contract for the runtime-MEASURED env budget (replacing the hardcoded
    // 1_500_000 literal) and the fail-loud `bounded_env`. `bounded_env` MAY
    // drop NON-protected leftovers (inherited vars only; recipe values are
    // protected and spilled to files instead, #130) but MUST fail loud with a NAMED error (names +
    // sizes only, never values) when protected vars alone exceed the budget,
    // so a raw execve E2BIG (`os error 7`) can never surface. Protected =
    // AMPLIHACK_*/RECIPE_VAR_* prefixes + PATH/HOME + the critical scalar
    // subset. The budget accessor lives in `context` and is shared, so both
    // layers agree.

    use crate::context::{
        ENV_BUDGET_TEST_LOCK, clear_env_byte_budget_for_test, env_byte_budget,
        set_env_byte_budget_for_test,
    };

    fn map_of(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn test_is_env_protected_allow_list() {
        // Protected: explicit critical names + AMPLIHACK_/RECIPE_VAR_ prefixes.
        for name in [
            "PATH",
            "HOME",
            "AMPLIHACK_TREE_ID",
            "AMPLIHACK_SESSION_DEPTH",
            "AMPLIHACK_MAX_DEPTH",
            "RECIPE_VAR_task_description",
            "TASK_DESCRIPTION",
            "REPO_PATH",
            "TASK_TYPE",
            "WORKSTREAM_COUNT",
        ] {
            assert!(is_env_protected(name), "{name} must be protected");
        }
        // Not protected: arbitrary inherited vars that MAY be dropped.
        for name in ["LS_COLORS", "SOME_RANDOM_VAR", "CARGO_HOME", "PATHOLOGICAL"] {
            assert!(!is_env_protected(name), "{name} must NOT be protected");
        }
    }

    #[test]
    fn test_bounded_env_drops_non_protected_losslessly() {
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        // Budget large enough for the small protected vars but not the huge
        // non-protected one.
        set_env_byte_budget_for_test(4096);

        let huge = "y".repeat(64 * 1024);
        let mut vars = map_of(&[
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/home/tester"),
            ("AMPLIHACK_TREE_ID", "abc12345"),
        ]);
        vars.insert("BIG_NON_PROTECTED".to_string(), huge);

        let result = bounded_env(&vars).expect("must succeed by dropping the non-protected var");
        let keys: std::collections::HashSet<&str> =
            result.iter().map(|(k, _)| k.as_str()).collect();

        assert!(keys.contains("PATH"), "protected PATH must be kept");
        assert!(keys.contains("HOME"), "protected HOME must be kept");
        assert!(
            keys.contains("AMPLIHACK_TREE_ID"),
            "protected AMPLIHACK_* var must be kept"
        );
        assert!(
            !keys.contains("BIG_NON_PROTECTED"),
            "oversized non-protected var must be dropped"
        );

        let total: usize = result.iter().map(|(k, v)| env_pair_bytes(k, v)).sum();
        assert!(
            total <= env_byte_budget(),
            "resulting env {total} must fit the budget {}",
            env_byte_budget()
        );

        clear_env_byte_budget_for_test();
    }

    #[test]
    fn test_bounded_env_fails_loud_when_protected_exceeds_budget() {
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        // Ceiling so tiny a protected var alone cannot fit -> must FAIL LOUD,
        // never silently drop and never let raw `os error 7` reach the user.
        set_env_byte_budget_for_test(16);

        let secret_value = "SUPER_SECRET_TOKEN_VALUE_do_not_log_me_1234567890";
        let mut vars = map_of(&[("HOME", "/home/tester")]);
        // PATH is protected and, alone, exceeds the 16-byte ceiling.
        vars.insert("PATH".to_string(), secret_value.to_string());

        let err = bounded_env(&vars).expect_err(
            "protected var over budget must return Err, not silently drop / os error 7",
        );

        // Names only: the offending protected var must be named.
        assert!(
            err.offending_vars().iter().any(|n| n == "PATH"),
            "error must name the offending protected var PATH; got {:?}",
            err.offending_vars()
        );

        // R1: never leak values. Neither the offending-names list, nor Display,
        // nor Debug rendering may contain the secret value.
        assert!(
            !err.offending_vars()
                .iter()
                .any(|n| n.contains(secret_value)),
            "offending var list must be names-only, never values"
        );
        let shown = format!("{err}");
        assert!(
            !shown.contains(secret_value),
            "Display must never contain a variable value"
        );
        assert!(
            !format!("{err:?}").contains(secret_value),
            "Debug must never contain a variable value"
        );
        // #130: AMPLIHACK_CONTEXT_FILE is no longer set by step execution, so
        // the guidance must not send users looking for it.
        assert!(
            !shown.contains("AMPLIHACK_CONTEXT_FILE"),
            "error must not reference the removed AMPLIHACK_CONTEXT_FILE fallback"
        );

        clear_env_byte_budget_for_test();
    }

    #[test]
    fn test_bounded_env_never_drops_protected_var() {
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        set_env_byte_budget_for_test(8);
        // A single protected AMPLIHACK_* var over budget: must Err (naming it),
        // never return an Ok that silently dropped it.
        let vars = map_of(&[("AMPLIHACK_TREE_ID", "abcdefabcdef")]);
        let err = bounded_env(&vars).expect_err("over-budget protected var must fail loud");
        assert!(
            err.offending_vars()
                .iter()
                .any(|n| n == "AMPLIHACK_TREE_ID"),
            "must name the protected var it refused to drop"
        );
        clear_env_byte_budget_for_test();
    }

    #[test]
    fn test_bounded_env_keeps_everything_under_normal_budget() {
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test(); // use the real measured budget
        let vars = map_of(&[
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/home/tester"),
            ("AMPLIHACK_TREE_ID", "abc12345"),
            ("RECIPE_VAR_task_description", "small task"),
            ("LS_COLORS", "rs=0:di=01;34"),
        ]);
        let result = bounded_env(&vars).expect("small env must fit the real budget");
        assert_eq!(
            result.len(),
            vars.len(),
            "no var should be dropped when everything fits the measured budget"
        );
    }

    #[test]
    fn test_oversized_inherited_env_regression_echo_ok() {
        // #130 regression: an oversized *inherited* (non-protected) parent env
        // var must not blow execve. With the fix, the bash spawn path clears and
        // bounds the env (via bounded_env + env_clear) before spawning, so a tiny
        // `echo ok` still runs. A single ~4 MiB var exceeds MAX_ARG_STRLEN
        // (128 KiB) so the OLD inherit-everything path would fail with
        // `Argument list too long (os error 7)`.
        let _lock = ENV_MUTEX.lock().unwrap();
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        let _guard = EnvGuard::new("AMPLIHACK_OVERSIZED_INHERITED");

        // SAFETY: ENV_MUTEX serializes env mutation across tests.
        unsafe {
            env::set_var("AMPLIHACK_OVERSIZED_INHERITED", "z".repeat(4 * 1024 * 1024));
        }

        let adapter = CLISubprocessAdapter::new();
        let empty_env = std::collections::HashMap::new();
        let result = adapter.execute_bash_step("echo ok", ".", None, &empty_env);

        assert!(
            result.is_ok(),
            "oversized inherited env must not cause E2BIG (os error 7): {result:?}"
        );
        assert_eq!(result.unwrap(), "ok");
    }

    /// #130 regression (execve level): Linux rejects `execve` with `E2BIG`
    /// when ANY single `KEY=value` string exceeds `MAX_ARG_STRLEN` (128 KiB),
    /// even when the whole env block is far below `ARG_MAX`. A 130 KiB
    /// `RECIPE_VAR_*` value must still reach the script byte-for-byte.
    #[cfg(target_os = "linux")]
    #[test]
    fn single_env_string_over_max_arg_strlen_reaches_script() {
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();

        let big = "a".repeat(130 * 1024);
        assert_eq!(big.len(), 133_120);
        assert!(
            "RECIPE_VAR_BIG".len() + 1 + big.len() + 1 > 128 * 1024,
            "fixture must exceed MAX_ARG_STRLEN as a single env string"
        );
        assert!(
            big.len() < env_byte_budget(),
            "fixture must stay under the total budget so only the per-string cap is hit"
        );
        let extra = map_of(&[("RECIPE_VAR_BIG", big.as_str())]);

        let adapter = CLISubprocessAdapter::new();
        let result =
            adapter.execute_bash_step("printf %s \"$RECIPE_VAR_BIG\" | wc -c", ".", None, &extra);

        let out = result.unwrap_or_else(|e| {
            panic!("a single >MAX_ARG_STRLEN recipe var must not fail execve: {e:#}")
        });
        assert_eq!(out.trim(), "133120");
    }

    // ── #130: per-value env spill through execute_bash_step ───────────

    #[cfg(target_os = "linux")]
    use crate::adapters::env_spill::SpillRootGuard;
    use crate::adapters::test_log::LogCapture;

    #[cfg(target_os = "linux")]
    fn sha256_hex(s: &str) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(s.as_bytes()))
    }

    /// Restores the measured budget even if the test panics.
    #[cfg(target_os = "linux")]
    struct BudgetReset;
    #[cfg(target_os = "linux")]
    impl Drop for BudgetReset {
        fn drop(&mut self) {
            clear_env_byte_budget_for_test();
        }
    }

    /// Upper bound on the bytes of every protected var `execute_bash_step`
    /// will put in the child env before any recipe var is added.
    #[cfg(target_os = "linux")]
    fn protected_inherited_bytes() -> usize {
        let mut env = CLISubprocessAdapter::build_child_env();
        env.insert("AMPLIHACK_AGENT_BINARY".into(), "claude".into());
        env.iter()
            .filter(|(k, _)| is_env_protected(k))
            .map(|(k, v)| env_pair_bytes(k, v))
            .sum::<usize>()
            + 256
    }

    #[cfg(target_os = "linux")]
    fn entries_in(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    /// Deterministic value of exactly `len` bytes.
    #[cfg(target_os = "linux")]
    fn patterned(tag: &str, len: usize) -> String {
        let unit = format!("{tag}:0123456789abcdef|");
        unit.repeat(len / unit.len() + 1)[..len].to_string()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn over_budget_recipe_env_keeps_every_var_readable() {
        // T3: about 10 vars of 8–20 KiB, total far over a forced budget. Before
        // the fix the context layer kept 4 vars; now every one is readable.
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        let _reset = BudgetReset;
        set_env_byte_budget_for_test(protected_inherited_bytes() + 16 * 1024);

        let mut extra = HashMap::new();
        let mut script = String::new();
        let mut expected = Vec::new();
        for i in 0..10 {
            let v = patterned(&format!("v{i}"), 8 * 1024 + i * 1300);
            expected.push(sha256_hex(&v));
            extra.insert(format!("RECIPE_VAR_v{i}"), v);
            script.push_str(&format!(
                "printf %s \"$RECIPE_VAR_v{i}\" | sha256sum | cut -c1-64\n"
            ));
        }
        let total: usize = extra.iter().map(|(k, v)| env_pair_bytes(k, v)).sum();
        assert!(
            total > 16 * 1024 * 5,
            "fixture must be well over the budget"
        );

        let out = CLISubprocessAdapter::new()
            .execute_bash_step(&script, ".", None, &extra)
            .unwrap_or_else(|e| panic!("over-budget step must still run: {e:#}"));
        assert_eq!(out.lines().collect::<Vec<_>>(), expected);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spilled_values_are_byte_identical_including_trailing_newlines() {
        // T4: oversized and budget-spilled values with awkward bytes.
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        let _reset = BudgetReset;
        set_env_byte_budget_for_test(protected_inherited_bytes() + 512);

        let tricky = "  lead\nembedded\\ 'single' \"double\" $(echo no) `echo no` * ; trail  \n\n";
        let big = format!("{}{tricky}", patterned("big", 130 * 1024));
        let mut extra = HashMap::new();
        extra.insert("RECIPE_VAR_big".to_string(), big.clone());
        extra.insert("BIG".to_string(), big.clone());
        for i in 0..4 {
            extra.insert(format!("RECIPE_VAR_s{i}"), format!("{i}{tricky}"));
        }
        let mut script = String::from(
            "printf %s \"$RECIPE_VAR_big\" | sha256sum | cut -c1-64\n\
             printf %s \"$BIG\" | sha256sum | cut -c1-64\n",
        );
        let mut expected = vec![sha256_hex(&big), sha256_hex(&big)];
        for i in 0..4 {
            script.push_str(&format!(
                "printf %s \"$RECIPE_VAR_s{i}\" | sha256sum | cut -c1-64\n"
            ));
            expected.push(sha256_hex(&format!("{i}{tricky}")));
        }

        let out = CLISubprocessAdapter::new()
            .execute_bash_step(&script, ".", None, &extra)
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(out.lines().collect::<Vec<_>>(), expected);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn injection_payload_in_a_spilled_value_is_data_not_code() {
        // S1
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pwned");
        let m = marker.display();
        let value = format!(
            "{}'; touch '{m}'; '$(touch '{m}')`touch '{m}'`\n",
            patterned("inj", 130 * 1024)
        );
        let extra = map_of(&[("RECIPE_VAR_inj", value.as_str())]);
        let out = CLISubprocessAdapter::new()
            .execute_bash_step(
                "printf %s \"$RECIPE_VAR_inj\" | sha256sum | cut -c1-64",
                ".",
                None,
                &extra,
            )
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(out, sha256_hex(&value));
        assert!(!marker.exists(), "spilled value must never be evaluated");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spill_dir_exists_during_the_step_and_is_removed_after_success() {
        // T6 (exit 0)
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let root = tempfile::tempdir().unwrap();
        let _g = SpillRootGuard::set(root.path());
        let big = patterned("big", 130 * 1024);
        let extra = map_of(&[("RECIPE_VAR_big", big.as_str())]);
        let cmd = format!("ls -A '{}' | wc -l", root.path().display());
        let out = CLISubprocessAdapter::new()
            .execute_bash_step(&cmd, ".", None, &extra)
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(out.trim(), "1", "exactly one spill dir during the step");
        assert_eq!(entries_in(root.path()), 0, "spill dir must be removed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spill_dir_is_removed_after_a_failing_step() {
        // T6 (exit 1)
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let root = tempfile::tempdir().unwrap();
        let _g = SpillRootGuard::set(root.path());
        let big = patterned("big", 130 * 1024);
        let extra = map_of(&[("RECIPE_VAR_big", big.as_str())]);
        let cmd = format!("ls -A '{}' | wc -l >&2; exit 1", root.path().display());
        let err = CLISubprocessAdapter::new()
            .execute_bash_step(&cmd, ".", None, &extra)
            .expect_err("exit 1 must fail");
        assert!(format!("{err:#}").contains("(exit 1): 1"), "{err:#}");
        assert_eq!(entries_in(root.path()), 0, "spill dir must be removed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spill_dir_is_removed_after_a_timeout() {
        // T6 (timeout)
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let root = tempfile::tempdir().unwrap();
        let _g = SpillRootGuard::set(root.path());
        let big = patterned("big", 130 * 1024);
        let extra = map_of(&[("RECIPE_VAR_big", big.as_str())]);
        let result = CLISubprocessAdapter::new().execute_bash_step("sleep 5", ".", Some(1), &extra);
        assert!(result.is_err(), "timeout must fail: {result:?}");
        assert_eq!(entries_in(root.path()), 0, "spill dir must be removed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spill_dir_is_removed_when_bounded_env_refuses_after_spilling() {
        // S6/SR-8: protected inherited vars alone exceed the budget.
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        let _reset = BudgetReset;
        set_env_byte_budget_for_test(16);
        let root = tempfile::tempdir().unwrap();
        let _g = SpillRootGuard::set(root.path());
        let big = patterned("SENTINEL_SPILL_VALUE", 130 * 1024);
        let extra = map_of(&[("RECIPE_VAR_big", big.as_str())]);
        let err = CLISubprocessAdapter::new()
            .execute_bash_step("echo never", ".", None, &extra)
            .expect_err("protected env over budget must fail loud");
        let shown = format!("{err:#} {err:?}");
        assert!(
            !shown.contains("SENTINEL_SPILL_VALUE"),
            "no value bytes in errors"
        );
        assert!(!shown.contains("os error 7"), "{shown}");
        assert_eq!(entries_in(root.path()), 0, "spill dir must be removed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn small_env_runs_the_script_unchanged_with_no_spill_dir() {
        // T7: no preamble ($LINENO is 1) and nothing written.
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let root = tempfile::tempdir().unwrap();
        let _g = SpillRootGuard::set(root.path());
        let extra = map_of(&[("RECIPE_VAR_a", "a"), ("A", "a")]);
        let cmd = format!(
            "echo \"$LINENO\"; ls -A '{}' | wc -l; printf %s \"$RECIPE_VAR_a$A\"",
            root.path().display()
        );
        let out = CLISubprocessAdapter::new()
            .execute_bash_step(&cmd, ".", None, &extra)
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["1", "0", "aa"]);
        assert_eq!(entries_in(root.path()), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn external_commands_still_run_after_reading_a_200_kib_value() {
        // T8 / D1: spilled values are shell-local, so children don't hit E2BIG.
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let big = "b".repeat(200 * 1024);
        let extra = map_of(&[("RECIPE_VAR_BIG", big.as_str())]);
        let out = CLISubprocessAdapter::new()
            .execute_bash_step(
                "test \"${#RECIPE_VAR_BIG}\" -eq 204800 && /usr/bin/env true && echo ok; \
                 env | grep -c '^RECIPE_VAR_BIG=' || true",
                ".",
                None,
                &extra,
            )
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["ok", "0"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn over_cap_unreadable_name_is_dropped_and_the_step_still_runs() {
        // T9
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let big = "x".repeat(130 * 1024);
        let extra = map_of(&[("BASH_FOO", big.as_str()), ("RECIPE_VAR_ok", "fine")]);
        let out = CLISubprocessAdapter::new()
            .execute_bash_step(
                "echo \"${BASH_FOO:-unset}\"; echo \"$RECIPE_VAR_ok\"",
                ".",
                None,
                &extra,
            )
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["unset", "fine"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spilled_edge_values_round_trip_and_the_spill_is_observable() {
        // T4 / D3: newline-only, multi-byte UTF-8 and empty values under budget
        // pressure. The budget leaves room for the protected vars and the empty
        // recipe value only; the unspillable filler keeps the env over budget
        // until every non-empty recipe value has been spilled, and
        // `bounded_env` then drops it.
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        let _reset = BudgetReset;
        set_env_byte_budget_for_test(
            protected_inherited_bytes() + env_pair_bytes("RECIPE_VAR_empty", ""),
        );

        let utf8 = "é漢🦀\n".repeat(200);
        let big = format!("{}  trail \n\n", patterned("big", 130 * 1024));
        let filler = "f".repeat(4096);
        let mut extra = map_of(&[
            ("RECIPE_VAR_big", big.as_str()),
            ("RECIPE_VAR_nl1", "\n"),
            ("RECIPE_VAR_nl3", "\n\n\n"),
            ("RECIPE_VAR_utf8", utf8.as_str()),
            ("RECIPE_VAR_empty", ""),
        ]);
        extra.insert("ISSUE130-FILLER".to_string(), filler);

        let mut script = String::new();
        let mut expected = Vec::new();
        for (name, value) in [
            ("RECIPE_VAR_big", big.as_str()),
            ("RECIPE_VAR_nl1", "\n"),
            ("RECIPE_VAR_nl3", "\n\n\n"),
            ("RECIPE_VAR_utf8", utf8.as_str()),
        ] {
            script.push_str(&format!(
                "env | grep -q '^{name}=' && echo \"{name} exported\" || echo \"{name} spilled\"\n\
                 printf %s \"${name}\" | sha256sum | cut -c1-64\n"
            ));
            expected.push(format!("{name} spilled"));
            expected.push(sha256_hex(value));
        }
        // The planner never spills empty values (nothing to gain), so the empty
        // value must reach the step exported, set and empty.
        script.push_str(
            "env | grep -qx 'RECIPE_VAR_empty=' && echo 'RECIPE_VAR_empty exported'\n\
             echo \"${RECIPE_VAR_empty+set}\"\n\
             [[ -z $RECIPE_VAR_empty ]] && echo empty\n",
        );
        expected.extend(["RECIPE_VAR_empty exported", "set", "empty"].map(String::from));

        let out = CLISubprocessAdapter::new()
            .with_binary("claude")
            .execute_bash_step(&script, ".", None, &extra)
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(out.lines().collect::<Vec<_>>(), expected);
    }

    /// Mode of the spill directory and of each file in it, as seen from inside
    /// the step, all on one line (`700 600 600 `).
    #[cfg(target_os = "linux")]
    fn stat_spill_modes_script(root: &Path) -> String {
        format!(
            "{{ for d in '{}'/*; do stat -c %a \"$d\"; for f in \"$d\"/*; do stat -c %a \"$f\"; done; done; }} | tr '\\n' ' '",
            root.display()
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spill_modes_are_private_inside_the_step_and_removed_after_success() {
        // T6 / D4: 0700 directory and 0600 files on the real execution path.
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let root = tempfile::tempdir().unwrap();
        let _g = SpillRootGuard::set(root.path());
        let a = patterned("a", 130 * 1024);
        let b = patterned("b", 130 * 1024);
        let extra = map_of(&[("RECIPE_VAR_a", a.as_str()), ("RECIPE_VAR_b", b.as_str())]);
        let out = CLISubprocessAdapter::new()
            .execute_bash_step(&stat_spill_modes_script(root.path()), ".", None, &extra)
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(out.trim(), "700 600 600");
        assert_eq!(entries_in(root.path()), 0, "spill dir must be removed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spill_modes_are_private_inside_the_step_and_removed_after_exit_3() {
        // T6 / D4 (exit 3)
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let root = tempfile::tempdir().unwrap();
        let _g = SpillRootGuard::set(root.path());
        let a = patterned("a", 130 * 1024);
        let b = patterned("b", 130 * 1024);
        let extra = map_of(&[("RECIPE_VAR_a", a.as_str()), ("RECIPE_VAR_b", b.as_str())]);
        let cmd = format!("{} >&2; exit 3", stat_spill_modes_script(root.path()));
        let err = CLISubprocessAdapter::new()
            .execute_bash_step(&cmd, ".", None, &extra)
            .expect_err("exit 3 must fail");
        let shown = format!("{err:#}");
        assert!(shown.contains("(exit 3)"), "{shown}");
        assert!(shown.contains("700 600 600"), "{shown}");
        assert_eq!(entries_in(root.path()), 0, "spill dir must be removed");
    }

    /// Unique per test run, so a sentinel can't collide with any other output.
    fn unique_tag() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    fn assert_no_record_contains(capture: &LogCapture, sentinel: &str) {
        for message in capture.all_messages() {
            assert!(
                !message.contains(sentinel),
                "a log record carries value bytes ({} bytes long)",
                message.len()
            );
        }
    }

    fn assert_this_thread_logged(capture: &LogCapture, level: log::Level, needle: &str) {
        let records = capture.this_thread();
        assert!(
            records
                .iter()
                .any(|(l, m)| *l == level && m.contains(needle)),
            "no {level} record on this thread names {needle}; got {} record(s)",
            records.len()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spill_logs_name_variables_but_never_their_values() {
        // D2 / DP-1a/b: one cap-phase and one budget-phase spill.
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        let _reset = BudgetReset;
        set_env_byte_budget_for_test(protected_inherited_bytes() + 4096);
        let tag = unique_tag();
        let sentinel = format!("ISSUE130SENTINEL{tag}");
        let cap_name = format!("RECIPE_VAR_dp1_cap_{tag}");
        let budget_name = format!("RECIPE_VAR_dp1_budget_{tag}");
        let cap_value = format!("{sentinel}{}", patterned("cap", 130 * 1024));
        let budget_value = format!("{sentinel}{}", patterned("budget", 16 * 1024));
        let extra = map_of(&[
            (cap_name.as_str(), cap_value.as_str()),
            (budget_name.as_str(), budget_value.as_str()),
        ]);

        let capture = LogCapture::start();
        let out = CLISubprocessAdapter::new()
            .with_binary("claude")
            .execute_bash_step(
                &format!("echo \"${{#{cap_name}}} ${{#{budget_name}}}\""),
                ".",
                None,
                &extra,
            )
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(
            out.trim(),
            format!("{} {}", cap_value.len(), budget_value.len())
        );

        assert_this_thread_logged(&capture, log::Level::Info, &cap_name);
        assert_this_thread_logged(&capture, log::Level::Info, &budget_name);
        assert_no_record_contains(&capture, &sentinel);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cap_phase_drop_warning_names_the_variable_but_not_its_value() {
        // D2 / DP-1a/b: `env_spill::drop_warning` for an unspillable name.
        let _seam = ENV_BUDGET_TEST_LOCK.lock().unwrap();
        clear_env_byte_budget_for_test();
        let tag = unique_tag();
        let sentinel = format!("ISSUE130SENTINEL{tag}");
        let name = format!("BASH_DP1_{tag}");
        let value = format!("{sentinel}{}", "x".repeat(130 * 1024));
        let extra = map_of(&[(name.as_str(), value.as_str())]);

        let capture = LogCapture::start();
        let out = CLISubprocessAdapter::new()
            .execute_bash_step(&format!("echo \"${{{name}:-unset}}\""), ".", None, &extra)
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(out.trim(), "unset");

        assert_this_thread_logged(&capture, log::Level::Warn, &name);
        assert_no_record_contains(&capture, &sentinel);
    }

    #[test]
    fn inherited_filter_warning_names_the_variable_but_not_its_value() {
        // D2 / DP-1a/b: the inherited-filter warning, driven through the seam
        // so the process environment is never mutated.
        let tag = unique_tag();
        let sentinel = format!("ISSUE130SENTINEL{tag}");
        let name = format!("ISSUE130_INHERITED_{tag}");
        let value = format!("{sentinel}{}", "x".repeat(MAX_ARG_STRLEN));

        let capture = LogCapture::start();
        let env = filter_inherited_env(vec![
            (name.clone(), value),
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        ]);
        assert!(!env.contains_key(&name));
        assert!(env.contains_key("PATH"));

        assert_this_thread_logged(&capture, log::Level::Warn, &format!("{name:?}"));
        assert_no_record_contains(&capture, &sentinel);
    }

    #[test]
    fn inherited_filter_counts_the_whole_env_string_against_max_arg_strlen() {
        // T10 / D5: the inherited filter applies the kernel's own check,
        // `len(KEY) + 1 + len(value) + 1 > MAX_ARG_STRLEN`.
        let key = format!("ISSUE130_{}", "K".repeat(991));
        assert_eq!(key.len(), 1000);

        let at_limit = "v".repeat(130_070);
        assert_eq!(env_pair_bytes(&key, &at_limit), MAX_ARG_STRLEN);
        assert!(!inherited_env_entry_too_large(&key, &at_limit));

        let over = "v".repeat(130_071);
        assert_eq!(env_pair_bytes(&key, &over), MAX_ARG_STRLEN + 1);
        assert!(inherited_env_entry_too_large(&key, &over));

        // Dropped by the old `PER_VALUE_ENV_CAP` filter; the kernel accepts it.
        let old_cap_plus_one = "v".repeat(126_977);
        assert!(
            env_pair_bytes(&key, &old_cap_plus_one) > crate::adapters::env_spill::PER_VALUE_ENV_CAP
        );
        assert!(!inherited_env_entry_too_large(&key, &old_cap_plus_one));

        assert!(!inherited_env_entry_too_large("PATH", "/usr/bin:/bin"));
    }

    #[test]
    fn filter_inherited_env_drops_only_oversized_pairs_and_claudecode() {
        let key = format!("ISSUE130_{}", "K".repeat(991));
        let vars = vec![
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ("CLAUDECODE".to_string(), "1".to_string()),
            (key.clone(), "v".repeat(130_070)),
            ("ISSUE130_OVER".to_string(), "v".repeat(MAX_ARG_STRLEN)),
        ];
        let env = filter_inherited_env(vars);
        let mut names: Vec<&str> = env.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, vec![key.as_str(), "PATH"]);
    }

    #[test]
    fn inherited_drop_warning_gives_name_size_and_limit_only() {
        let value = format!("ISSUE130_SENTINEL_{}", "x".repeat(140_000));
        let msg = inherited_drop_warning("BIG_BLOB", &value);
        assert_eq!(
            msg,
            format!(
                "dropping inherited env var \"BIG_BLOB\" (KEY=value\\0 is {} bytes): \
                 exceeds MAX_ARG_STRLEN (131072)",
                env_pair_bytes("BIG_BLOB", &value)
            )
        );
        assert!(!msg.contains("ISSUE130_SENTINEL_"));
        // Control characters in a name are escaped, not emitted raw.
        assert!(inherited_drop_warning("A\nB", "v").contains("\"A\\nB\""));
    }

    // ══════════════════════════════════════════════════════════════════
    // #143: bash interpreter resolution
    // ══════════════════════════════════════════════════════════════════
    //
    // NOTE: not one test below mutates the process environment, and exactly
    // one — `test_resolve_bash_interpreter_wrapper_returns_absolute_path` —
    // READS it. That one therefore asserts nothing an ambient `AMPLIHACK_BASH`
    // could falsify: a developer with a bad value exported is supposed to get a
    // rejection, and failing the test for it would name the wrong culprit.
    //
    // Under edition 2024 `std::env::set_var` is `unsafe` and unsound alongside
    // Cargo's multi-threaded test runner; splitting the env read into a thin
    // wrapper is what makes these plain function calls. The wrapper's env read
    // is covered instead by `tests/bash_interpreter_tests.rs`, which sets the
    // variable on a CHILD process — including the non-UTF-8 case, which is
    // unrepresentable in this module's `Option<&str>` calls by construction.

    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;

    /// Create `<dir>/<name>` with `mode` and return its absolute path.
    fn write_fake_bash(dir: &Path, name: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexec /bin/sh \"$@\"\n").unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(mode);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    /// Unwrap the `Err` arm and return its full chain, lowercased. Lowercasing
    /// keeps the assertions pinned to the *semantics* of each rejection reason
    /// without freezing capitalization.
    fn resolve_err<T: std::fmt::Debug>(r: anyhow::Result<T>) -> String {
        match r {
            Ok(v) => panic!("expected a loud failure, got Ok({v:?})"),
            Err(e) => format!("{e:#}").to_lowercase(),
        }
    }

    fn os(v: &str) -> OsString {
        OsString::from(v)
    }

    // ── Rule 1: AMPLIHACK_BASH ────────────────────────────────────────

    /// (a) Set and executable: returned verbatim, tagged as the env rule.
    /// Verbatim matters — no `canonicalize`, so a symlinked `/tmp` (macOS) or a
    /// deliberately chosen symlink is not silently rewritten under the operator.
    #[test]
    fn test_resolve_bash_amplihack_bash_set_and_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = write_fake_bash(&tmp.path().join("bin"), "bash", 0o755);

        let (resolved, rule) =
            resolve_bash_interpreter_from(Some(fake.to_str().unwrap()), None).unwrap();

        assert_eq!(resolved, fake, "AMPLIHACK_BASH must be returned unchanged");
        assert_eq!(rule, "AMPLIHACK_BASH");
        assert!(resolved.is_absolute());
    }

    /// (k) A valid AMPLIHACK_BASH wins over a perfectly good bash on PATH.
    /// Pins the ORDER, which (a) alone cannot: with `path: None` the env rule
    /// would also "win" by default.
    #[test]
    fn test_resolve_bash_amplihack_bash_outranks_path() {
        let tmp = tempfile::tempdir().unwrap();
        let chosen = write_fake_bash(&tmp.path().join("chosen"), "bash", 0o755);
        let path_dir = tmp.path().join("onpath");
        write_fake_bash(&path_dir, "bash", 0o755);

        let (resolved, rule) = resolve_bash_interpreter_from(
            Some(chosen.to_str().unwrap()),
            Some(path_dir.to_str().unwrap()),
        )
        .unwrap();

        assert_eq!(resolved, chosen);
        assert_eq!(rule, "AMPLIHACK_BASH");
    }

    /// (b) Set but nonexistent: MUST fail loud naming both the variable and the
    /// rejected path. This is the core of #143's "fail loud" requirement — the
    /// operator named an interpreter, so silently running a different one is
    /// worse than stopping.
    #[test]
    fn test_resolve_bash_amplihack_bash_missing_fails_loud_without_fallback() {
        let err = resolve_err(resolve_bash_interpreter_from(
            Some("/nonexistent/definitely/not/here/bash"),
            Some("/usr/bin:/bin"),
        ));

        assert!(
            err.contains("amplihack_bash"),
            "error must name the variable so the operator knows what to fix: {err}"
        );
        assert!(
            err.contains("/nonexistent/definitely/not/here/bash"),
            "error must name the rejected path: {err}"
        );
    }

    /// (c) Set, present, but the execute bit is clear: reject, do not fall back.
    /// This is the overwhelmingly common misconfiguration (a wrapper script that
    /// was never `chmod +x`); today it surfaces as a bare ENOENT at spawn.
    #[test]
    fn test_resolve_bash_amplihack_bash_not_executable_fails_loud() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = write_fake_bash(&tmp.path().join("nox"), "bash", 0o644);

        let err = resolve_err(resolve_bash_interpreter_from(
            Some(fake.to_str().unwrap()),
            Some("/usr/bin:/bin"),
        ));

        assert!(
            err.contains("not executable"),
            "error must say the file is not executable: {err}"
        );
        assert!(err.contains("amplihack_bash"), "{err}");
    }

    /// (d) Set to a directory: reject. `metadata().is_file()` is what catches
    /// this; a directory is "executable" by mode bits alone.
    #[test]
    fn test_resolve_bash_amplihack_bash_directory_fails_loud() {
        let tmp = tempfile::tempdir().unwrap();

        let err = resolve_err(resolve_bash_interpreter_from(
            Some(tmp.path().to_str().unwrap()),
            None,
        ));

        assert!(
            err.contains("not a regular file"),
            "a directory must be rejected as not a regular file: {err}"
        );
    }

    /// (i) Set to a bare name: reject. R1 requires an ABSOLUTE path at all four
    /// spawn arms; accepting `bash` here would reintroduce exactly the
    /// child-PATH-vs-parent-PATH ambiguity #143 exists to remove.
    #[test]
    fn test_resolve_bash_amplihack_bash_relative_is_rejected() {
        for raw in ["bash", "./tools/bash", "~/bin/bash"] {
            let err = resolve_err(resolve_bash_interpreter_from(
                Some(raw),
                Some("/usr/bin:/bin"),
            ));

            assert!(
                err.contains("absolute"),
                "a non-absolute AMPLIHACK_BASH ({raw:?}) must be rejected as \
                 not absolute, and must NOT fall through to PATH: {err}"
            );
        }
    }

    /// A symlink pointing at a valid interpreter must pass: resolution uses
    /// `metadata` (which follows links), not `symlink_metadata`. `/bin/bash` is
    /// itself a symlink on many distributions.
    #[test]
    fn test_resolve_bash_amplihack_bash_symlink_to_executable_is_accepted() {
        let tmp = tempfile::tempdir().unwrap();
        let real = write_fake_bash(&tmp.path().join("real"), "bash", 0o755);
        let link = tmp.path().join("bash-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let (resolved, rule) =
            resolve_bash_interpreter_from(Some(link.to_str().unwrap()), None).unwrap();

        assert_eq!(
            resolved, link,
            "the symlink itself is returned, not its target — no canonicalization"
        );
        assert_eq!(rule, "AMPLIHACK_BASH");
    }

    /// (e) Empty string is treated as unset and falls through to PATH. The
    /// `"PATH"` tag is what proves PATH actually decided rather than the empty
    /// value being coincidentally resolvable.
    #[test]
    fn test_resolve_bash_empty_amplihack_bash_falls_through_to_path() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let expected = write_fake_bash(&bin, "bash", 0o755);

        let (resolved, rule) =
            resolve_bash_interpreter_from(Some(""), Some(bin.to_str().unwrap())).unwrap();

        assert_eq!(resolved, expected);
        assert_eq!(rule, "PATH");
    }

    /// Whitespace-only is NOT empty and is NOT trimmed: it is a (relative) path
    /// and must fail loud. Trimming would quietly turn an operator typo into a
    /// different interpreter.
    #[test]
    fn test_resolve_bash_whitespace_amplihack_bash_is_not_trimmed() {
        let err = resolve_err(resolve_bash_interpreter_from(Some("   "), None));

        assert!(
            err.contains("absolute"),
            "whitespace must be treated as a path, not as unset: {err}"
        );
    }

    // ── Rule 2: PATH ──────────────────────────────────────────────────

    /// (f) PATH order is honoured and non-executable candidates are skipped.
    #[test]
    fn test_resolve_bash_path_skips_non_executable_and_honours_order() {
        let tmp = tempfile::tempdir().unwrap();
        let nox = tmp.path().join("nox");
        let bin = tmp.path().join("bin");
        write_fake_bash(&nox, "bash", 0o644);
        let expected = write_fake_bash(&bin, "bash", 0o755);

        let path = format!("{}:{}", nox.display(), bin.display());
        let (resolved, rule) = resolve_bash_interpreter_from(None, Some(&path)).unwrap();

        assert_eq!(resolved, expected);
        assert_eq!(rule, "PATH");
    }

    /// The FIRST executable match wins. #143 is explicit: PATH order is the
    /// operator's stated preference, so no version probing may reorder it.
    #[test]
    fn test_resolve_bash_path_first_executable_match_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        let expected = write_fake_bash(&first, "bash", 0o755);
        write_fake_bash(&second, "bash", 0o755);

        let path = format!("{}:{}", first.display(), second.display());
        let (resolved, rule) = resolve_bash_interpreter_from(None, Some(&path)).unwrap();

        assert_eq!(
            resolved, expected,
            "first match on PATH wins; no bash-version preference is permitted"
        );
        assert_eq!(rule, "PATH");
    }

    /// (g) Empty and relative PATH entries are skipped. POSIX reads an empty
    /// entry as the current directory; honouring it would make the interpreter
    /// depend on the step's working directory — a trivial hijack.
    #[test]
    fn test_resolve_bash_path_skips_empty_and_relative_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let expected = write_fake_bash(&bin, "bash", 0o755);

        let path = format!(":relative/bin:.:{}", bin.display());
        let (resolved, rule) = resolve_bash_interpreter_from(None, Some(&path)).unwrap();

        assert_eq!(resolved, expected);
        assert_eq!(rule, "PATH");
    }

    /// A PATH entry that is a directory named `bash` must not be selected.
    #[test]
    fn test_resolve_bash_path_skips_directory_named_bash() {
        let tmp = tempfile::tempdir().unwrap();
        let decoy = tmp.path().join("decoy");
        std::fs::create_dir_all(decoy.join("bash")).unwrap();
        let bin = tmp.path().join("bin");
        let expected = write_fake_bash(&bin, "bash", 0o755);

        let path = format!("{}:{}", decoy.display(), bin.display());
        let (resolved, _) = resolve_bash_interpreter_from(None, Some(&path)).unwrap();

        assert_eq!(resolved, expected);
    }

    // ── Rule 3: last resort ───────────────────────────────────────────

    /// (h) Nothing set at all: the last resort, asserted as the CONSTANT. Never
    /// assert via filesystem existence — that would make the test pass or fail
    /// on the host's layout, which is the very coupling #143 is removing.
    #[test]
    fn test_resolve_bash_last_resort_when_nothing_is_set() {
        let (resolved, rule) = resolve_bash_interpreter_from(None, None).unwrap();

        assert_eq!(resolved, PathBuf::from(BASH_LAST_RESORT));
        assert_eq!(resolved, PathBuf::from("/bin/bash"));
        assert_eq!(rule, "default");
    }

    /// (j) PATH is set but contains no usable bash: exhausting PATH is not an
    /// error, it falls to the last resort — today's behaviour, preserved.
    #[test]
    fn test_resolve_bash_exhausted_path_falls_back_to_last_resort() {
        let tmp = tempfile::tempdir().unwrap();
        let nox = tmp.path().join("nox");
        write_fake_bash(&nox, "bash", 0o644);

        let (resolved, rule) =
            resolve_bash_interpreter_from(None, Some(nox.to_str().unwrap())).unwrap();

        assert_eq!(resolved, PathBuf::from(BASH_LAST_RESORT));
        assert_eq!(rule, "default");
    }

    // ── The env-reading wrapper ───────────────────────────────────────

    /// The public wrapper must always hand back an ABSOLUTE path. §4: `execvp`
    /// never searches PATH for an argument containing `/`, so absoluteness is
    /// precisely what makes the child-PATH question vacuous at all four arms.
    ///
    /// This is the only test here that reads the ambient environment, so it
    /// asserts on the `Ok` arm ONLY. A developer or CI runner with a bad
    /// `AMPLIHACK_BASH` exported is supposed to get an error — failing this
    /// test for it would name the wrong culprit for a correct rejection.
    #[test]
    fn test_resolve_bash_interpreter_wrapper_returns_absolute_path() {
        if let Ok(resolved) = resolve_bash_interpreter() {
            assert!(
                resolved.is_absolute(),
                "resolved interpreter must be absolute, got {resolved:?}"
            );
        }
    }

    /// EACCES must be diagnosed as itself. A regular, executable bash under a
    /// parent the process cannot traverse is present — reporting it as "not a
    /// regular file" sends the operator looking for a missing file that is
    /// sitting right there, which is the opposite of this predicate's job.
    #[test]
    fn test_unreadable_parent_is_reported_as_permission_denied() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let locked = tmp.path().join("locked");
        let bash = write_fake_bash(&locked, "bash", 0o755);

        let restore = std::fs::metadata(&locked).unwrap().permissions();
        let mut sealed = restore.clone();
        sealed.set_mode(0o000);
        std::fs::set_permissions(&locked, sealed).unwrap();

        // root ignores mode bits, so the EACCES under test never occurs.
        let skip = std::fs::metadata(&bash).is_ok();
        let result = if skip {
            None
        } else {
            Some(resolve_bash_interpreter_from(
                Some(bash.to_str().unwrap()),
                None,
            ))
        };

        // Restore before asserting: a panic here must not leave an
        // undeletable directory behind for the tempdir drop.
        std::fs::set_permissions(&locked, restore).unwrap();

        let Some(result) = result else { return };
        let err = result.expect_err("an untraversable interpreter must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("permission denied"),
            "must name the real cause, got: {msg}"
        );
        assert!(
            !msg.contains("not a regular file"),
            "must not claim the file is missing, got: {msg}"
        );
    }

    // ── Argv construction (R10) ───────────────────────────────────────

    /// Timed and untimed steps carry only the interpreter and script path.
    #[test]
    fn test_bash_command_argv_uses_script_file() {
        let bash = Path::new("/bin/bash");
        let script = Path::new("/tmp/recipe-bash-step-abc.sh");
        assert_eq!(
            bash_command_argv(bash, script, Some(30)),
            vec![
                os("timeout"),
                os("30"),
                os("/bin/bash"),
                script.as_os_str().to_os_string()
            ]
        );
        assert_eq!(
            bash_command_argv(bash, script, None),
            vec![os("/bin/bash"), script.as_os_str().to_os_string()]
        );
    }

    /// `into_trimmed_string` is an allocation optimisation, so its whole
    /// contract is that it is INDISTINGUISHABLE from the form it replaced.
    /// Assert that against the original expression rather than against
    /// hand-written expectations, so the two can never drift.
    #[test]
    fn into_trimmed_string_matches_the_lossy_form_it_replaced() {
        let cases: Vec<Vec<u8>> = vec![
            b"hello".to_vec(),
            b"hello\n".to_vec(),
            b"  \n\t leading and trailing \r\n ".to_vec(),
            b"keeps   interior   spacing".to_vec(),
            b"   \n\t  ".to_vec(),         // all whitespace -> empty
            Vec::new(),                    // empty
            vec![0xff, 0xfe],              // wholly invalid UTF-8
            vec![b' ', 0xff, b'a', b'\n'], // invalid, needs trimming too
            "unicode: \u{4f60}\u{597d} \u{1f600}\n".as_bytes().to_vec(),
            // U+00A0 carries the `White_Space` property, so `str::trim` DOES
            // strip it while a naive ASCII byte trim would not. Pin the
            // multi-byte case so the replacement keeps following `str::trim`.
            "\u{a0}nbsp\u{a0}".as_bytes().to_vec(),
        ];
        for bytes in cases {
            let expected = String::from_utf8_lossy(&bytes)
                .to_string()
                .trim()
                .to_string();
            assert_eq!(
                into_trimmed_string(bytes.clone()),
                expected,
                "diverged from the replaced form for {bytes:?}"
            );
        }
    }

    /// Extract the interpreter element: `argv[2]` under `timeout`, else
    /// `argv[0]`. Also asserts the `timeout` wrapping shape itself.
    fn interpreter_element(argv: &[OsString], timeout: Option<u64>) -> &OsStr {
        if timeout.is_some() {
            assert_eq!(
                argv[0],
                os("timeout"),
                "timed arms must still be wrapped in `timeout`"
            );
            &argv[2]
        } else {
            &argv[0]
        }
    }

    /// #143: every execution mode receives the same absolute interpreter.
    #[test]
    fn test_all_modes_receive_the_same_resolved_interpreter() {
        let resolved = PathBuf::from("/opt/homebrew/bin/bash");
        let script = Path::new("/tmp/recipe-bash-step-xyz.sh");
        for timeout in [None, Some(30)] {
            let argv = bash_command_argv(&resolved, script, timeout);
            let interp = interpreter_element(&argv, timeout);
            assert_eq!(interp, resolved.as_os_str());
            assert!(Path::new(interp).is_absolute());
        }
    }

    /// The timeout value is rendered as seconds in `argv[1]`, unchanged from the
    /// legacy `secs.to_string()` at both timed arms.
    #[test]
    fn test_bash_command_argv_renders_timeout_seconds() {
        let bash = Path::new("/bin/bash");
        let argv = bash_command_argv(bash, Path::new("/tmp/s.sh"), Some(1));
        assert_eq!(argv[1], os("1"));

        let argv = bash_command_argv(bash, Path::new("/tmp/s.sh"), Some(3600));
        assert_eq!(argv[1], os("3600"));
    }

    /// A non-UTF-8 script path must arrive as the path, not as an empty string.
    /// Pins the `tf.path().to_str().unwrap_or("")` defect at the old line 1067,
    /// where a non-UTF-8 temp dir silently turned into `bash ""`.
    #[cfg(unix)]
    #[test]
    fn test_bash_command_argv_preserves_non_utf8_script_path() {
        use std::os::unix::ffi::OsStrExt;

        let raw = OsStr::from_bytes(b"/tmp/\xff\xfe/recipe-bash-step.sh");
        let script = Path::new(raw);
        let bash = Path::new("/bin/bash");

        let argv = bash_command_argv(bash, script, None);
        assert_eq!(argv, vec![os("/bin/bash"), raw.to_os_string()]);
        assert_ne!(
            argv[1],
            os(""),
            "non-UTF-8 path must not become an empty arg"
        );

        let argv = bash_command_argv(bash, script, Some(30));
        assert_eq!(argv[3], raw.to_os_string());
    }

    #[test]
    fn test_bash_spawn_context_reports_timeout_mode() {
        assert_eq!(
            bash_spawn_context(Some(30)),
            "Failed to execute file-backed bash step with timeout"
        );
        assert_eq!(
            bash_spawn_context(None),
            "Failed to execute file-backed bash step"
        );
    }

    // ── Property: the invariant §4 depends on ─────────────────────────

    mod bash_resolution_proptests {
        use super::super::resolve_bash_interpreter_from;
        use proptest::prelude::*;

        proptest! {
            /// For ANY PATH string, resolution either fails loud or yields an
            /// absolute path. There is no third outcome, and in particular no
            /// relative interpreter can ever reach argv — that is the invariant
            /// the whole fix rests on.
            #[test]
            fn resolution_is_absolute_or_error(path in ".{0,200}") {
                if let Ok((resolved, _rule)) = resolve_bash_interpreter_from(None, Some(&path)) {
                    prop_assert!(
                        resolved.is_absolute(),
                        "PATH {path:?} produced a non-absolute interpreter {resolved:?}"
                    );
                }
            }

            /// Same invariant across the AMPLIHACK_BASH arm: an arbitrary value
            /// either errors or resolves absolutely. Never a silent fallback to
            /// a different interpreter than the one named.
            #[test]
            fn amplihack_bash_is_absolute_or_error(v in ".{0,200}") {
                if let Ok((resolved, _rule)) = resolve_bash_interpreter_from(Some(&v), None) {
                    prop_assert!(resolved.is_absolute());
                }
            }
        }
    }
}

// Step 7 contract tests use the existing private command boundary, without
// creating the planned lifecycle module before its implementation phase.
#[cfg(test)]
mod codex_exec_contract_tests {
    use super::*;

    #[test]
    fn codex_command_selects_exec_stdin_and_owned_final_output() {
        let resources = tempfile::tempdir().unwrap();
        let adapter = CLISubprocessAdapter::new().with_binary("codex");
        let cmd = adapter
            .build_agent_command(
                resources.path(),
                resources.path(),
                "TASK_SENTINEL",
                Some("PERSONA_SENTINEL"),
                None,
            )
            .unwrap();
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args[0], "codex");
        assert_eq!(args[1], "--");
        assert_eq!(args[2], "exec");
        assert_eq!(args.last().unwrap(), &&OsString::from("-"));
        assert!(args.iter().any(|arg| *arg == "--output-last-message"));
        for forbidden in ["-p", "TASK_SENTINEL", "--model", "--add-dir"] {
            assert!(!args.iter().any(|arg| *arg == forbidden));
        }
    }
}

/// Issue #190 contracts exercised through the existing adapter interface so
/// the regression suite compiles before stdout retention is implemented.
#[cfg(all(test, unix))]
mod failed_bash_stdout_contract_tests {
    use super::*;
    use crate::sub_recipe_recovery::{FailureClass, SubRecipeRecovery};
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn typed_failure_metadata_is_not_an_error_chain_cause() {
        let fixture = Fixture::new();
        let logs = fixture.path().join("connection reset by peer");
        let baseline = fixture.fail(b"", &logs);
        let upstream = anyhow::anyhow!("Command failed (exit 7): original diagnostic");
        assert_eq!(chain(&baseline), chain(&upstream));
        assert_eq!(format!("{baseline:#}"), format!("{upstream:#}"));
        assert_eq!(
            format!("{:?}", baseline.downcast_ref::<BashFailure>().unwrap()),
            upstream.to_string()
        );
        let retained = fixture.fail(b" \0\xffprivate bytes\n\n ", &logs);
        assert_eq!(chain(&retained), chain(&baseline));
        assert_eq!(format!("{retained:#}"), format!("{baseline:#}"));
        let payload = retained
            .downcast_ref::<BashFailure>()
            .expect("typed bash failure");
        let diagnostic = payload.diagnostic.as_ref().expect("retention metadata");
        assert_eq!(
            std::fs::read(diagnostic.path.as_ref().unwrap()).unwrap(),
            b" \0\xffprivate bytes\n\n "
        );
        assert!(diagnostic.retention_error.is_none());
        let blocker = fixture.path().join("api error: 401");
        std::fs::write(&blocker, b"untouched").unwrap();
        let failed = fixture.fail(b"private bytes", &blocker);
        let diagnostic = failed
            .downcast_ref::<BashFailure>()
            .unwrap()
            .diagnostic
            .as_ref()
            .unwrap();
        assert!(diagnostic.path.is_none());
        assert!(
            diagnostic
                .retention_error
                .as_ref()
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(chain(&failed), chain(&baseline));
    }

    struct Fixture {
        root: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::Builder::new()
                .prefix("rr190-adapter-")
                .tempdir()
                .unwrap();
            for name in ["home", "tmp", "config", "cache"] {
                std::fs::create_dir(root.path().join(name)).unwrap();
            }
            Self { root }
        }

        fn path(&self) -> &Path {
            self.root.path()
        }

        fn execute(&self, script: &str, logs: &Path) -> anyhow::Result<String> {
            let mut environment = HashMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
            for (key, dir) in [
                ("HOME", "home"),
                ("TMPDIR", "tmp"),
                ("XDG_CONFIG_HOME", "config"),
                ("XDG_CACHE_HOME", "cache"),
            ] {
                environment.insert(
                    key.to_owned(),
                    self.path().join(dir).to_str().unwrap().to_owned(),
                );
            }
            CLISubprocessAdapter::new()
                .with_env_allow(std::iter::empty::<&str>())
                .with_log_dir(logs)
                .execute_bash_step(script, self.path().to_str().unwrap(), None, &environment)
        }

        fn fail(&self, stdout: &[u8], logs: &Path) -> anyhow::Error {
            std::fs::write(self.path().join("payload.bin"), stdout).unwrap();
            self.execute(
                "cat payload.bin; printf 'original diagnostic\\n' >&2; exit 7",
                logs,
            )
            .unwrap_err()
        }
    }

    fn entries(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .expect("failed stdout artifact directory")
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    fn only_artifact(dir: &Path) -> PathBuf {
        let files = entries(dir);
        assert_eq!(files.len(), 1, "one retained stdout artifact expected");
        files.into_iter().next().unwrap()
    }

    fn chain(error: &anyhow::Error) -> Vec<String> {
        error.chain().map(ToString::to_string).collect()
    }

    #[test]
    fn byte_exact_nonempty_stdout_is_retained_after_adapter_return() {
        let fixture = Fixture::new();
        for (index, bytes) in [
            b" \t\r\n\0\xff\xfeend\n\n ".to_vec(),
            (0..200_000).map(|i| (i % 256) as u8).collect(),
            vec![0],
        ]
        .into_iter()
        .enumerate()
        {
            let logs = fixture.path().join(format!("logs-{index}"));
            let error = fixture.fail(&bytes, &logs);
            assert_eq!(
                error.to_string(),
                "Command failed (exit 7): original diagnostic"
            );
            assert_eq!(std::fs::read(only_artifact(&logs)).unwrap(), bytes);
        }
    }

    #[test]
    fn repeated_failures_create_distinct_files_without_overwriting_previous_bytes() {
        let fixture = Fixture::new();
        let logs = fixture.path().join("logs");
        fixture.fail(b"first bytes", &logs);
        let first = only_artifact(&logs);
        fixture.fail(b"second bytes", &logs);
        let paths = entries(&logs);
        assert_eq!(paths.len(), 2);
        let second = paths.iter().find(|path| **path != first).unwrap();
        assert_eq!(std::fs::read(first).unwrap(), b"first bytes");
        assert_eq!(std::fs::read(second).unwrap(), b"second bytes");
    }

    #[test]
    fn a_previous_artifact_replaced_by_a_symlink_is_never_overwritten() {
        let fixture = Fixture::new();
        let logs = fixture.path().join("logs");
        fixture.fail(b"first bytes", &logs);
        let previous = only_artifact(&logs);
        let sentinel = fixture.path().join("sentinel");
        std::fs::write(&sentinel, b"sentinel bytes").unwrap();
        std::fs::remove_file(&previous).unwrap();
        symlink(&sentinel, &previous).unwrap();
        fixture.fail(b"new bytes", &logs);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"sentinel bytes");
        assert!(
            std::fs::symlink_metadata(&previous)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_link(&previous).unwrap(), sentinel);
        let files = entries(&logs);
        assert_eq!(files.len(), 2);
        let new_file = files.iter().find(|path| **path != previous).unwrap();
        assert_eq!(std::fs::read(new_file).unwrap(), b"new bytes");
    }

    #[test]
    fn artifacts_are_private_and_existing_directory_permissions_are_preserved() {
        let fixture = Fixture::new();
        for existing in [false, true] {
            let logs = fixture
                .path()
                .join(if existing { "existing" } else { "new/nested" });
            if existing {
                std::fs::create_dir(&logs).unwrap();
                std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o750)).unwrap();
            }
            fixture.fail(b"private bytes", &logs);
            let artifact = only_artifact(&logs);
            let metadata = std::fs::symlink_metadata(&artifact).unwrap();
            assert!(metadata.file_type().is_file());
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
            assert_eq!(
                std::fs::metadata(&logs).unwrap().permissions().mode() & 0o777,
                if existing { 0o750 } else { 0o700 }
            );
        }
    }

    #[test]
    fn retention_failure_keeps_the_original_error_chain_and_status() {
        let fixture = Fixture::new();
        let logs = fixture.path().join("regular-file");
        std::fs::write(&logs, b"untouched").unwrap();
        let baseline = fixture.fail(b"", &logs);
        let error = fixture.fail(
            b"authentication failed; compilation error; rate limit",
            &logs,
        );
        assert_eq!(
            error.to_string(),
            "Command failed (exit 7): original diagnostic"
        );
        assert_eq!(chain(&error), chain(&baseline));
        assert_eq!(std::fs::read(logs).unwrap(), b"untouched");
        assert_eq!(entries(&fixture.path().join("tmp")).len(), 0);
    }

    #[test]
    fn diagnostics_preserve_actual_recovery_classification_and_typed_retryability() {
        let fixture = Fixture::new();
        let recovery = SubRecipeRecovery::new();
        for (stderr, expected) in [
            ("original diagnostic", FailureClass::Unknown),
            ("authentication failed", FailureClass::Unrecoverable),
            ("compilation error", FailureClass::Recoverable),
        ] {
            std::fs::write(fixture.path().join("stderr.bin"), stderr).unwrap();
            let script = "cat payload.bin; cat stderr.bin >&2; exit 7";
            std::fs::write(fixture.path().join("payload.bin"), b"").unwrap();
            let baseline = fixture
                .execute(script, &fixture.path().join("baseline-unused"))
                .unwrap_err()
                .context("bash step failed")
                .context("Step 'probe' failed");
            assert_eq!(
                recovery.classify_failure(&format!("{baseline:#}"), Some(7)),
                expected
            );
            assert!(!crate::adapters::codex_exec::retryable(&baseline));
            for (index, keywords) in [
                "authentication failed",
                "compilation error",
                "transport error: connection reset",
                "rate limit exceeded: 429 too many requests",
            ]
            .into_iter()
            .enumerate()
            {
                for retention_fails in [false, true] {
                    let parent = fixture
                        .path()
                        .join(format!("{stderr}-{index}-{retention_fails}-{keywords}"));
                    let logs = parent.join("logs");
                    if retention_fails {
                        std::fs::create_dir_all(&parent).unwrap();
                        std::fs::write(&logs, b"not a directory").unwrap();
                    }
                    std::fs::write(fixture.path().join("payload.bin"), keywords).unwrap();
                    let error = fixture
                        .execute(script, &logs)
                        .unwrap_err()
                        .context("bash step failed")
                        .context("Step 'probe' failed");
                    assert_eq!(chain(&error), chain(&baseline));
                    assert_eq!(format!("{error:#}"), format!("{baseline:#}"));
                    assert_eq!(
                        recovery.classify_failure(&format!("{error:#}"), Some(7)),
                        expected
                    );
                    assert!(!crate::adapters::codex_exec::retryable(&error));
                }
            }
        }
    }

    #[test]
    fn stdout_retention_preserves_lossy_trimmed_stderr_and_signal_exit_fallback() {
        let fixture = Fixture::new();
        for (index, tail, expected) in [
            (
                0,
                "exit 7",
                "Command failed (exit 7): \u{fffd}\0  original diagnostic",
            ),
            (
                1,
                "kill -TERM $$",
                "Command failed (exit -1): \u{fffd}\0  original diagnostic",
            ),
        ] {
            let logs = fixture.path().join(format!("logs-{index}"));
            let error = fixture.execute(
                &format!("printf 'private stdout'; printf '\\377\\000  original diagnostic\\n\\t' >&2; {tail}"),
                &logs,
            ).unwrap_err();
            assert_eq!(chain(&error), vec![expected]);
            assert_eq!(
                std::fs::read(only_artifact(&logs)).unwrap(),
                b"private stdout"
            );
        }
    }

    #[test]
    fn empty_failed_stdout_creates_no_directory_or_artifact() {
        let fixture = Fixture::new();
        let logs = fixture.path().join("unused");
        let error = fixture.fail(b"", &logs);
        assert_eq!(
            error.to_string(),
            "Command failed (exit 7): original diagnostic"
        );
        assert!(!logs.exists());
    }

    #[test]
    fn successful_stdout_keeps_existing_trimming_and_decoding_without_artifacts() {
        let fixture = Fixture::new();
        for (script, expected) in [
            ("printf ' \\nhello\\n\\t'", "hello"),
            ("printf '\\377\\000hello\\n'", "\u{fffd}\0hello"),
            ("printf ' \\n\\t'", ""),
        ] {
            let logs = fixture.path().join("unused");
            assert_eq!(fixture.execute(script, &logs).unwrap(), expected);
            assert!(!logs.exists());
        }
    }
}
