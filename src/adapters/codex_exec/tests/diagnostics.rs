use super::super::diagnostics::{
    USAGE_LIMIT, classify_failure, drain_diagnostics, ended_at_rate_limit, ended_at_usage_limit,
};
use std::{os::unix::process::ExitStatusExt, process::ExitStatus};

/// Whether a run that exited with status 1 ended at a rate limit.
fn limited(stderr: &str) -> bool {
    ended_at_rate_limit(ExitStatus::from_raw(1 << 8), stderr)
}

#[test]
fn only_the_closing_error_is_a_rate_limit() {
    for stderr in [
        "transcript\nERROR: Rate limit reached",
        "transcript\nERROR: last status: 429 Too Many Requests\ntokens used\n1,234\n",
        "transcript\nERROR: other\nmore\nERROR: too many requests\n",
    ] {
        assert!(limited(stderr), "missed: {stderr:?}");
    }
    for stderr in [
        "",
        "429 rate limit, reset in a minute",
        "transcript\nerror: rate limit",
        "transcript\nnot the start ERROR: rate limit",
        "transcript\nERROR: rate limit\nmore\nERROR: other\ntokens used\n429\n",
    ] {
        assert!(!limited(stderr), "matched: {stderr:?}");
    }
}

#[test]
fn a_signalled_run_has_no_closing_error() {
    let stderr = "transcript\nERROR: rate limit";
    assert!(limited(stderr));
    assert!(!ended_at_rate_limit(ExitStatus::from_raw(9), stderr));
}

#[test]
fn a_spent_allowance_is_no_rate_limit() {
    for error in [
        "You've hit your usage limit. It will reset in 3 hours.",
        "You\u{2019}ve hit your Usage Limit (429 Too Many Requests)",
        "429: usage_limit_exceeded",
        "rate limit: your workspace is out of credits",
    ] {
        assert!(!limited(&format!("transcript\nERROR: {error}")), "{error}");
    }
}

#[test]
fn only_a_closing_error_that_opens_with_the_sentence_is_a_usage_limit() {
    let exited = ExitStatus::from_raw(1 << 8);
    let sentence = "transcript\nERROR: You've hit your usage limit.";
    assert!(ended_at_usage_limit(exited, sentence));
    assert!(!ended_at_usage_limit(ExitStatus::from_raw(9), sentence));
    for stderr in [
        "transcript\nYou've hit your usage limit.",
        "transcript\nERROR: You've hit your usage limit.\nmore\nERROR: other",
        "transcript\nERROR: the page says: You've hit your usage limit.",
        "transcript\nERROR: 429: usage_limit_exceeded",
        "transcript\nERROR: Your workspace is out of credits.",
    ] {
        assert!(!ended_at_usage_limit(exited, stderr), "matched: {stderr:?}");
    }
    assert!(crate::adapters::mentions_usage_limit(USAGE_LIMIT));
}

#[test]
fn a_trust_failure_is_no_limit() {
    let rejected =
        "Not inside a trusted directory and --skip-git-repo-check was not specified.\nERROR: ";
    assert!(!limited(&format!("{rejected}rate limit")));
    assert!(!ended_at_usage_limit(
        ExitStatus::from_raw(1 << 8),
        &format!("{rejected}You've hit your usage limit.")
    ));
}

#[test]
fn readers_cap_stored_bytes_and_report_failure() {
    use std::io::Write;
    use std::os::fd::FromRawFd;
    fn pair() -> (std::fs::File, std::fs::File) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe {
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        }
    }
    let (reader, mut writer) = pair();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handle = drain_diagnostics(reader, stop.clone());
    writer.write_all(&vec![b'x'; 1024 * 1024]).unwrap();
    writer
        .write_all(b"authentication failed: SECRET_CANARY")
        .unwrap();
    drop(writer);
    let tail = handle.join().unwrap().unwrap();
    assert_eq!(tail.len(), 64 * 1024);
    assert!(tail.ends_with(b"authentication failed: SECRET_CANARY"));
    assert!(classify_failure(&String::from_utf8_lossy(&tail), false).contains("auth"));

    struct Broken(std::fs::File);
    impl std::os::fd::AsRawFd for Broken {
        fn as_raw_fd(&self) -> i32 {
            self.0.as_raw_fd()
        }
    }
    impl std::io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("injected reader failure"))
        }
    }
    let (reader, _) = pair();
    assert!(
        drain_diagnostics(Broken(reader), stop)
            .join()
            .unwrap()
            .is_err()
    );
}

#[test]
fn continuously_readable_diagnostics_observe_stop() {
    struct Continuous {
        file: std::fs::File,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        reads: usize,
    }
    impl std::os::fd::AsRawFd for Continuous {
        fn as_raw_fd(&self) -> i32 {
            self.file.as_raw_fd()
        }
    }
    impl std::io::Read for Continuous {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            assert!(self.reads <= 228, "reader ignored bounded completion");
            buffer.fill(b'x');
            if self.reads == 100 {
                self.stop.store(true, std::sync::atomic::Ordering::Release);
            }
            Ok(buffer.len())
        }
    }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pipe = Continuous {
        file: tempfile::tempfile().unwrap(),
        stop: stop.clone(),
        reads: 0,
    };
    assert_eq!(
        drain_diagnostics(pipe, stop).join().unwrap().unwrap().len(),
        64 * 1024
    );
}

#[test]
fn failure_categories_never_echo_provider_secrets() {
    for (message, limited) in [
        ("authentication failed SECRET_CANARY", false),
        ("rate limit SECRET_CANARY", true),
        ("unknown provider error SECRET_CANARY", false),
    ] {
        let category = classify_failure(message, limited);
        assert!(!category.contains("SECRET_CANARY"));
        assert!(!category.is_empty());
    }
}

#[test]
fn known_trusted_directory_rejection_is_actionable_and_secret_safe() {
    let rejection = "Not inside a trusted directory and --skip-git-repo-check was not specified.";
    let expected = "working directory rejected: not inside a trusted directory; run from the intended existing Git checkout and set the recipe working directory to that checkout";
    for message in [
        rejection.to_string(),
        rejection.to_ascii_uppercase(),
        format!(
            "  {rejection}\r\nauthentication network rate limit SECRET_CANARY PRIVATE_PROMPT /synthetic/private/PATH_CANARY"
        ),
    ] {
        for limited in [false, true] {
            assert_eq!(classify_failure(&message, limited), expected);
        }
    }
}

#[test]
fn other_directory_errors_are_not_classified_as_the_known_rejection() {
    for message in [
        "trusted directory SECRET_CANARY",
        "Not inside a trusted directory SECRET_CANARY",
        "--skip-git-repo-check was not specified. SECRET_CANARY",
        "unknown provider error SECRET_CANARY",
    ] {
        assert!(classify_failure(message, false).starts_with("unclassified"));
    }
}
