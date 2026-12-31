//! Which failures of an agent step count as a rate limit.
//!
//! Every test runs the built binary with a stand-in `amplihack` on `PATH`. For
//! a Codex step it passes the call to a stand-in `codex`, as the launcher does.
//! The base delay is zero and the retry count is the default, and the tests
//! count starts.
//!
//! Reference: `docs/src/rate-limit-handling.md`.
#![cfg(unix)]

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

/// One initial start and the default five retries.
const ALL_STARTS: usize = 6;

const LAUNCHER: &str = r#"#!/bin/sh
program=$1
shift 2
exec "$program" "$@"
"#;

/// Start `n` writes the file `stderr-<n>`, or `stderr` without one, and fails.
/// With neither it answers.
const PROGRAM: &str = r#"#!/bin/sh
d=$(cd "$(dirname "$0")/.." && pwd)
echo start >> "$d/starts"
n=$(($(wc -l < "$d/starts")))
cat > /dev/null
for file in "$d/stderr-$n" "$d/stderr"; do
  if [ -f "$file" ]; then cat "$file" >&2; exit 1; fi
done
final= prev=
for a in "$@"; do
  [ "$prev" = --output-last-message ] && final=$a
  prev=$a
done
if [ -n "$final" ]; then printf answer > "$final"; else printf answer; fi
"#;

struct Outcome {
    starts: usize,
    result: Value,
}

impl Outcome {
    fn succeeded(&self) -> bool {
        self.result["success"] == true
    }
}

fn executable(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Runs one agent step with `program`, whose stderr is set up by `files`.
fn run(program: &str, files: &[(&str, &str)]) -> Outcome {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in ["bin", "work", "tmp"] {
        std::fs::create_dir(root.join(dir)).unwrap();
    }
    executable(&root.join("bin/amplihack"), LAUNCHER);
    executable(&root.join("bin").join(program), PROGRAM);
    for (name, text) in files {
        std::fs::write(root.join(name), text).unwrap();
    }
    let recipe = root.join("work/recipe.yaml");
    std::fs::write(
        &recipe,
        "name: r\nsteps:\n  - {id: work, type: agent, prompt: hi}\n",
    )
    .unwrap();
    let search = format!(
        "{}:{}",
        root.join("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let out = Command::new(env!("CARGO_BIN_EXE_recipe-runner-rs"))
        .arg(&recipe)
        .args(["--output-format", "json", "--no-auto-stage"])
        .args(["--agent-binary", program])
        .current_dir(root.join("work"))
        .env_clear()
        .env("PATH", search)
        .env("HOME", root)
        .env("TMPDIR", root.join("tmp"))
        .env("RECIPE_RUNNER_NO_UPDATE_CHECK", "1")
        .env("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "0")
        .output()
        .unwrap();
    let result = serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "no JSON result ({error}): {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let starts = std::fs::read_to_string(root.join("starts")).map_or(0, |s| s.lines().count());
    Outcome { starts, result }
}

#[test]
fn codex_transcript_text_about_a_rate_limit_does_not_start_the_step_again() {
    let run = run(
        "codex",
        &[(
            "stderr",
            "exec\nsed -n 429p notes.txt\nthe rate limit will reset in a minute\n\
             ERROR: the model is not supported\ntokens used\n1,234\n",
        )],
    );
    assert!(!run.succeeded(), "{}", run.result);
    assert_eq!(run.starts, 1, "{}", run.result);
}

#[test]
fn codex_at_its_usage_limit_starts_once() {
    let run = run(
        "codex",
        &[(
            "stderr",
            "exec\nls /tmp/a69b0daf-e8fb-4f6c-88cb-74f429ecfbf2\n\
             ERROR: You've hit your usage limit. Try again later.\n",
        )],
    );
    assert!(!run.succeeded(), "{}", run.result);
    assert_eq!(run.starts, 1, "{}", run.result);
    let text = run.result.to_string();
    assert!(text.contains("Codex exec failed with status"), "{text}");
    assert!(!text.contains("service rate limit"), "{text}");
}

#[test]
fn codex_that_closes_with_a_rate_limit_is_started_again() {
    let limited = "exec\nls\nERROR: exceeded retry limit, last status: 429 Too Many Requests\n\
                   tokens used\n1,234\n";

    let lasting = run("codex", &[("stderr", limited)]);
    assert!(!lasting.succeeded(), "{}", lasting.result);
    assert_eq!(lasting.starts, ALL_STARTS, "{}", lasting.result);
    let text = lasting.result.to_string();
    assert!(text.contains("service rate limit"), "{text}");

    let short = run("codex", &[("stderr-1", limited)]);
    assert!(short.succeeded(), "{}", short.result);
    assert_eq!(short.starts, 2, "{}", short.result);
}

#[test]
fn another_program_with_429_in_a_path_or_a_name_starts_once() {
    let run = run(
        "claude",
        &[(
            "stderr",
            "error: src/foo.rs:429:5: expected `;`\n\
             see /tmp/a69b0daf-e8fb-4f6c-88cb-74f429ecfbf2\n",
        )],
    );
    assert!(!run.succeeded(), "{}", run.result);
    assert_eq!(run.starts, 1, "{}", run.result);
}

#[test]
fn another_program_at_a_rate_limit_is_started_again() {
    let run = run(
        "claude",
        &[("stderr-1", "API Error: Request rejected (429)\n")],
    );
    assert!(run.succeeded(), "{}", run.result);
    assert_eq!(run.starts, 2, "{}", run.result);
}
