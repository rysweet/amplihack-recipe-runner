//! Owned noninteractive Codex attempts. Progress is diagnostic, never a result.
use std::{path::Path, process::Command};
#[cfg(unix)]
mod anchor_child;
#[cfg(all(unix, any(not(target_os = "linux"), test)))]
mod anchor_fifo;
#[cfg(unix)]
mod anchor_io;
mod cancellation;
mod diagnostics;
#[cfg(unix)]
mod final_output;
#[cfg(unix)]
mod group_anchor;
#[cfg(unix)]
mod group_cleanup;
#[cfg(unix)]
mod launcher_cleanup;
#[cfg(unix)]
mod process;
#[cfg(unix)]
mod signal_observations;
pub(crate) use cancellation::Interruption;
#[cfg(unix)]
pub(super) use cancellation::{Cancellation, check_cancellation};
pub(super) use diagnostics::ExitFailure;
use diagnostics::UndeliveredPrompt;
#[cfg(unix)]
use diagnostics::{
    DiagnosticReader, USAGE_LIMIT, classify_failure, drain_diagnostics, ended_at_rate_limit,
    ended_at_usage_limit, join_readers, trusted_directory_failure,
};
#[cfg(unix)]
use final_output::read_final_output;
#[cfg(unix)]
use process::OwnedProcess;
#[cfg(all(test, unix))]
use std::time::{Duration, Instant};
#[cfg(unix)]
pub(super) fn execute(
    command: Command,
    resources: &Path,
    cwd: &Path,
    environment: &[(String, String)],
    envelope: &str,
    timeout: Option<u64>,
) -> anyhow::Result<String> {
    execute_with_readers(
        command,
        resources,
        cwd,
        environment,
        envelope,
        timeout,
        |stdout, stderr, stop| {
            (
                drain_diagnostics(stdout, stop.clone()),
                drain_diagnostics(stderr, stop),
            )
        },
    )
}

#[cfg(unix)]
fn execute_with_readers(
    command: Command,
    resources: &Path,
    cwd: &Path,
    environment: &[(String, String)],
    envelope: &str,
    timeout: Option<u64>,
    readers: impl FnOnce(
        std::process::ChildStdout,
        std::process::ChildStderr,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> (DiagnosticReader, DiagnosticReader),
) -> anyhow::Result<String> {
    let mut process =
        OwnedProcess::spawn_with_timeout(command, resources, cwd, environment, timeout)?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stdout, stderr) = readers(
        process.child.stdout.take().unwrap(),
        process.child.stderr.take().unwrap(),
        stop.clone(),
    );
    let execution = process.deliver_and_wait(envelope, timeout, &stop);
    let mut failures = Vec::new();
    process.shutdown(&mut failures);
    stop.store(true, std::sync::atomic::Ordering::Release);
    let diagnostic = join_readers(stdout, stderr, &mut failures);
    let diagnostic = String::from_utf8_lossy(&diagnostic);
    let trust_failure = trusted_directory_failure(&diagnostic);
    // Classify the drained diagnostic before adding cleanup errors, so a
    // nonzero child status remains discoverable even when teardown fails.
    let execution = execution
        .map_err(|mut error| {
            // A launcher can turn the launch away before it reads its prompt.
            // Its status is known now: the shutdown has reaped it.
            if let Some(failure) = error.downcast_mut::<UndeliveredPrompt>()
                && let Ok(Some(status)) = process.child.try_wait()
            {
                failure.turned_away = super::TurnedAway::reported(&status, &diagnostic);
            }
            // Early launcher rejection can interrupt stdin delivery. Retain its
            // safe category without replacing the primary error or its type.
            match trust_failure {
                Some(category) => error.context(category),
                None => error,
            }
        })
        .and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                let rate_limited = ended_at_rate_limit(status, &diagnostic);
                Err(ExitFailure {
                    status,
                    rate_limited,
                    classification: if ended_at_usage_limit(status, &diagnostic) {
                        USAGE_LIMIT
                    } else {
                        classify_failure(&diagnostic, rate_limited)
                    },
                    turned_away: super::TurnedAway::reported(&status, &diagnostic),
                }
                .into())
            }
        });
    let execution = combine_result(execution, check_cancellation());
    let cleanup = if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!(failures.join("; cleanup: ")))
    };
    combine_result(execution, cleanup)?;
    read_final_output(&resources.join("final-message"))
}

/// Context marker: preserves the primary error while making failed cleanup terminal.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct CleanupFailure(String);

pub(super) fn retryable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Interruption>().is_none()
        && error.downcast_ref::<CleanupFailure>().is_none()
        && error
            .downcast_ref::<ExitFailure>()
            .is_some_and(|e| e.rate_limited)
}

/// How a Codex process that failed ended, when `error` holds its exit status.
pub(super) fn exit_ending(error: &anyhow::Error) -> Option<super::Ending> {
    let failure = error.downcast_ref::<ExitFailure>()?;
    Some(super::Ending::of(&failure.status))
}

/// The launcher's report that it turned a Codex launch away, when `error` holds
/// one.
pub(super) fn launcher_report(error: &anyhow::Error) -> Option<&super::TurnedAway> {
    if let Some(failure) = error.downcast_ref::<ExitFailure>() {
        failure.turned_away.as_ref()
    } else {
        let failure = error.downcast_ref::<UndeliveredPrompt>()?;
        failure.turned_away.as_ref()
    }
}

fn combine_result<T>(result: anyhow::Result<T>, cleanup: anyhow::Result<()>) -> anyhow::Result<T> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => {
            if error.downcast_ref::<Interruption>().is_some() {
                Err(error)
            } else {
                let detail = format!("{error:#}");
                Err(error.context(CleanupFailure(detail)))
            }
        }
        (Err(error), Err(cleanup)) => {
            if cleanup.downcast_ref::<Interruption>().is_some() {
                if error.downcast_ref::<Interruption>().is_some() {
                    let failed = error.downcast_ref::<CleanupFailure>().is_some()
                        || cleanup.downcast_ref::<CleanupFailure>().is_some();
                    let detail = format!("{error:#}; cleanup: {cleanup:#}");
                    let primary = error.context(detail.clone());
                    return Err(if failed {
                        primary.context(CleanupFailure(detail))
                    } else {
                        primary
                    });
                }
                let detail = format!("execution: {error:#}");
                let interrupted = cleanup.context(detail.clone());
                if error.downcast_ref::<CleanupFailure>().is_some()
                    || interrupted.downcast_ref::<CleanupFailure>().is_some()
                {
                    Err(interrupted.context(CleanupFailure(detail)))
                } else {
                    Err(interrupted)
                }
            } else {
                let detail = format!("{error:#}; cleanup: {cleanup:#}");
                Err(error.context(CleanupFailure(detail)))
            }
        }
    }
}

#[cfg(not(unix))]
pub(super) fn execute(
    _: Command,
    _: &Path,
    _: &Path,
    _: &[(String, String)],
    _: &str,
    _: Option<u64>,
) -> anyhow::Result<String> {
    anyhow::bail!("Codex exec requires Unix process-group containment on this platform")
}

#[cfg(all(test, unix))]
mod tests;

pub(super) fn finish_resources(
    result: anyhow::Result<String>,
    cleanup: anyhow::Result<()>,
) -> anyhow::Result<String> {
    combine_result(result, cleanup)
}
