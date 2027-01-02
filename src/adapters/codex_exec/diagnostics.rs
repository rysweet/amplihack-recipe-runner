//! Bounded diagnostic tails and secret-safe failure categories.
#[cfg(unix)]
use std::time::{Duration, Instant};
#[derive(Debug, thiserror::Error)]
#[error("Codex exec failed with status {status}: {classification}")]
pub(in crate::adapters) struct ExitFailure {
    pub(super) status: std::process::ExitStatus,
    pub rate_limited: bool,
    pub(super) classification: &'static str,
    pub(super) turned_away: Option<crate::adapters::TurnedAway>,
}

/// The prompt did not reach the launcher whole. How its process ended is not
/// part of this failure; only the launcher's report of a launch that it turned
/// away is kept.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(super) struct UndeliveredPrompt {
    message: String,
    source: Option<std::io::Error>,
    pub(super) turned_away: Option<crate::adapters::TurnedAway>,
}

#[cfg(unix)]
impl UndeliveredPrompt {
    pub(super) fn new(message: impl Into<String>, source: Option<std::io::Error>) -> Self {
        Self {
            message: message.into(),
            source,
            turned_away: None,
        }
    }
}

#[cfg(unix)]
pub(super) type DiagnosticReader = std::thread::JoinHandle<std::io::Result<Vec<u8>>>;
// Nonblocking readers also finish when detached descendants retain a pipe.
#[cfg(unix)]
pub(super) fn drain_diagnostics<R: std::io::Read + std::os::fd::AsRawFd + Send + 'static>(
    mut pipe: R,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<std::io::Result<Vec<u8>>> {
    std::thread::spawn(move || {
        let result = (|| {
            let fd = pipe.as_raw_fd();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let mut stored = Vec::with_capacity(64 * 1024);
            let mut buffer = [0; 8192];
            let mut completion = None;
            let mut completion_bytes = 0;
            loop {
                if stop.load(std::sync::atomic::Ordering::Acquire) {
                    let deadline = completion
                        .get_or_insert_with(|| Instant::now() + Duration::from_millis(50));
                    // Preserve queued terminal messages even if this reader was
                    // first scheduled after shutdown. Detached writers cannot
                    // extend completion indefinitely, even with continuous data.
                    if Instant::now() >= *deadline || completion_bytes >= 1024 * 1024 {
                        return Ok(stored);
                    }
                }
                match pipe.read(&mut buffer) {
                    Ok(0) => return Ok(stored),
                    Ok(count) => {
                        if completion.is_some() {
                            completion_bytes += count;
                        }
                        let excess = (stored.len() + count).saturating_sub(64 * 1024);
                        stored.drain(..excess);
                        stored.extend_from_slice(&buffer[..count]);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if stop.load(std::sync::atomic::Ordering::Acquire) {
                            return Ok(stored);
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error),
                }
            }
        })();
        if result.is_err() {
            stop.store(true, std::sync::atomic::Ordering::Release);
        }
        result
    })
}

// Match the complete known rejection line, never arbitrary directory-related text.
pub(super) fn trusted_directory_failure(diagnostic: &str) -> Option<&'static str> {
    diagnostic
        .lines()
        .any(|line| {
            line.trim().eq_ignore_ascii_case(
                "Not inside a trusted directory and --skip-git-repo-check was not specified.",
            )
        })
        .then_some("working directory rejected: not inside a trusted directory; run from the intended existing Git checkout and set the recipe working directory to that checkout")
}

/// The error a failed `codex exec` ends with: the last `ERROR: ` line of its
/// stderr, with only the token count after it. Whatever precedes it is the
/// transcript, where a limit may be text that a command printed.
fn closing_error(diagnostic: &str) -> Option<&str> {
    let end = diagnostic.trim_end();
    let end = match end.rsplit_once("\ntokens used\n") {
        Some((end, count)) if count.starts_with(|c: char| c.is_ascii_digit()) => end,
        _ => end,
    };
    end.rsplit_once("\nERROR: ").map(|(_, error)| error)
}

/// Whether a closing error reports a spent allowance, which no short wait
/// restores, whatever else it says.
fn spent_allowance(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    ["usage limit", "usage_limit_exceeded", "out of credits"]
        .iter()
        .any(|text| error.contains(text))
}

/// Whether a failed run ended at a rate limit. Only the closing error says so,
/// and a run that a signal ended has none. A known local trust rejection is
/// terminal whatever the other lines hold.
#[cfg(unix)]
pub(super) fn ended_at_rate_limit(status: std::process::ExitStatus, diagnostic: &str) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal().is_none()
        && trusted_directory_failure(diagnostic).is_none()
        && closing_error(diagnostic).is_some_and(|error| {
            !spent_allowance(error) && crate::adapters::cli_subprocess::is_rate_limit(error)
        })
}

/// The category of a run that ended at a usage limit. It holds a sentence that
/// [`crate::adapters::mentions_usage_limit`] reads.
#[cfg(unix)]
pub(super) const USAGE_LIMIT: &str =
    "Codex reported: you've reached your usage limit; wait for its reset or use another account";

/// Whether a failed run ended at the usage limit of the account. As for a rate
/// limit, only the closing error says so. It must open with the sentence of
/// Codex: another text may quote one.
#[cfg(unix)]
pub(super) fn ended_at_usage_limit(status: std::process::ExitStatus, diagnostic: &str) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal().is_none()
        && trusted_directory_failure(diagnostic).is_none()
        && closing_error(diagnostic).is_some_and(|error| {
            let error = error.to_lowercase().replace('\u{2019}', "'");
            [
                "you've hit your usage limit",
                "usage limit reached. you've reached your usage limit",
            ]
            .iter()
            .any(|sentence| error.starts_with(sentence))
        })
}

// Emit only fixed categories: arbitrary service output may contain credentials or prompts.
pub(super) fn classify_failure(diagnostic: &str, rate_limited: bool) -> &'static str {
    if let Some(category) = trusted_directory_failure(diagnostic) {
        return category;
    }
    let text = diagnostic.to_ascii_lowercase();
    if rate_limited {
        "service rate limit; retry later or check account quota"
    } else if [
        "unauthorized",
        "authentication",
        "401",
        "invalid api key",
        "not logged in",
    ]
    .iter()
    .any(|marker| text.contains(marker))
    {
        "authentication rejected; check Codex login and credentials"
    } else if ["connection", "network", "dns", "502", "503"]
        .iter()
        .any(|marker| text.contains(marker))
    {
        "service connection failed; check connectivity and service availability"
    } else if ["unexpected argument", "unrecognized", "invalid value"]
        .iter()
        .any(|marker| text.contains(marker))
    {
        "CLI invocation rejected; check launcher and Codex CLI compatibility"
    } else {
        "unclassified service or launcher failure; check Codex login, configuration and service availability"
    }
}

#[cfg(unix)]
pub(super) fn join_readers(
    stdout: DiagnosticReader,
    stderr: DiagnosticReader,
    failures: &mut Vec<String>,
) -> Vec<u8> {
    let mut diagnostic = Vec::new();
    for (name, reader) in [("stdout", stdout), ("stderr", stderr)] {
        match reader.join() {
            Ok(Ok(bytes)) => {
                if name == "stderr" {
                    diagnostic = bytes;
                }
            }
            Ok(Err(error)) => {
                failures.push(format!("Failed to drain Codex {name} diagnostics: {error}"))
            }
            Err(_) => failures.push(format!(
                "Failed to drain Codex {name} diagnostics: reader panicked"
            )),
        }
    }
    diagnostic
}
