//! The command of one step that runs after it and is told how it ended
//! (`after`).
//!
//! Every test runs the built binary with small bash steps and, where a step is
//! an agent step, a small script in place of every agent. Steps and hooks note
//! what they do in the file `$EVENTS`. The command `sh "$TOLD"` notes what
//! `after` was told. No test waits or reads a clock.
//!
//! Reference: `docs/src/yaml-format.md#a-command-after-a-step-after`.
#![cfg(unix)]

use recipe_runner_rs::recovery::{admission::Admission, private_fs::Directory};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

/// Notes `after <id> <outcome> <status> <program> <model> <mode> [<output>]`,
/// with `-` for a name that is not set, and the path of the output file.
const TOLD: &str = r#"
file=$AMPLIHACK_STEP_OUTPUT_FILE
echo "$file" >> "$FLAGS/paths"
echo "after ${AMPLIHACK_STEP_ID--} ${AMPLIHACK_STEP_OUTCOME--}" \
  "${AMPLIHACK_STEP_EXIT_STATUS--} ${AMPLIHACK_STEP_AGENT_BINARY--}" \
  "${AMPLIHACK_STEP_MODEL--} $(ls -l "$file" | cut -c1-10) [$(cat "$file")]" >> "$EVENTS"
"#;

const HOOKS: &str = r#"
hooks:
  pre_step: echo pre >> "$EVENTS"
  post_step: echo post >> "$EVENTS"
  on_error: echo error >> "$EVENTS"
"#;

/// Answers with the name of its program.
const ANSWERS: &str = "cat > /dev/null\necho \"from $1\"";

struct Host {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

struct Run {
    code: Option<i32>,
    result: Value,
    stderr: String,
}

impl Run {
    fn step(&self, id: &str) -> &Value {
        self.result["step_results"]
            .as_array()
            .unwrap_or_else(|| panic!("no result: {}", self.stderr))
            .iter()
            .find(|step| step["step_id"] == id)
            .unwrap_or_else(|| panic!("no record of step {id}: {}", self.result))
    }
}

impl Host {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for dir in ["work", "tmp", "state"] {
            Directory::open(&root.join(dir), true).unwrap();
        }
        std::fs::write(root.join("told"), TOLD).unwrap();
        Self { _tmp: tmp, root }
    }

    /// Another recipe, which a recipe step can name.
    fn recipe(&self, name: &str, text: &str) {
        std::fs::write(self.root.join(format!("work/{name}.yaml")), text).unwrap();
    }

    /// The script that runs in place of every agent. `$1` is the program.
    fn agent(&self, script: &str) {
        let path = self.root.join("launcher");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(path, PermissionsExt::from_mode(0o755)).unwrap();
    }

    fn run(&self, recipe: &str) -> Run {
        self.run_with(recipe, &[], &[])
    }

    fn run_with(&self, recipe: &str, args: &[&str], parent: &[(&str, &str)]) -> Run {
        self.recipe("main", recipe);
        let out = Command::new(env!("CARGO_BIN_EXE_recipe-runner-rs"))
            .arg(self.root.join("work/main.yaml"))
            .args(["--no-auto-stage", "--output-format", "json"])
            .args(["-R".as_ref(), self.root.join("work").as_os_str()])
            .args(args)
            .current_dir(self.root.join("work"))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            // No test starts a real agent: without a script there is no program.
            .env("AMPLIHACK_LAUNCHER_BINARY", self.root.join("launcher"))
            .env("HOME", &self.root)
            .env("TMPDIR", self.root.join("tmp"))
            .env("EVENTS", self.root.join("events"))
            .env("TOLD", self.root.join("told"))
            .env("FLAGS", &self.root)
            .env("RUST_LOG", "warn")
            .env("RECIPE_RUNNER_NO_UPDATE_CHECK", "1")
            .env("AMPLIHACK_RATELIMIT_MAX_RETRIES", "0")
            .envs(parent.iter().copied())
            .output()
            .unwrap();
        Run {
            code: out.status.code(),
            result: serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    /// One attempt of a run with durable recovery. A later attempt has another
    /// id and takes over what the earlier one stored.
    fn attempt(&self, id: &str, recipe: &str) -> Run {
        let dir = self.root.join("state/runs").join(id);
        Directory::open(&dir, true).unwrap();
        let admission = Admission::begin(
            &self.root.join("state"),
            &dir,
            Some("repo/issue/recipe"),
            false,
            "settings".into(),
        )
        .unwrap();
        let descriptor = admission.descriptor_path();
        self.run_with(
            recipe,
            &["--recovery-descriptor", descriptor.to_str().unwrap()],
            &[],
        )
    }

    /// What the steps noted since the last call.
    fn events(&self) -> Vec<String> {
        let path = self.root.join("events");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines().map(str::to_owned).collect()
    }

    /// Check that `after` was given `count` files and that none is left.
    fn output_files_are_gone(&self, count: usize) {
        let paths = std::fs::read_to_string(self.root.join("paths")).unwrap_or_default();
        assert_eq!(paths.lines().count(), count, "{paths}");
        for path in paths.lines().map(PathBuf::from) {
            assert!(path.starts_with(self.root.join("tmp")), "{path:?}");
            assert!(!path.exists(), "{path:?} is left");
        }
    }
}

#[test]
fn after_a_success_it_runs_before_post_step_and_reads_the_output() {
    let host = Host::new();
    let run = host.run(&format!(
        r#"
name: r
{HOOKS}
steps:
  - id: work
    command: echo work >> "$EVENTS"; echo made
    output: made
    after: sh "$TOLD"; echo "context" {{{{made}}}} >> "$EVENTS"
"#
    ));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "pre",
            "work",
            "after work succeeded 0 - - -rw------- [made]",
            "context made",
            "post"
        ]
    );
    assert_eq!(run.step("work")["output"], "made");
    host.output_files_are_gone(1);
    assert!(!run.stderr.contains("unknown field"), "{}", run.stderr);
}

#[test]
fn after_a_failure_it_runs_before_on_error_and_reads_the_exit_status() {
    let host = Host::new();
    let run = host.run(&format!(
        r#"
name: r
{HOOKS}
steps:
  - {{id: work, command: exit 7, after: sh "$TOLD"}}
"#
    ));
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["pre", "after work failed 7 - - -rw------- []", "error"]
    );
    assert_eq!(run.step("work")["status"], "failed");
    host.output_files_are_gone(1);
}

#[test]
fn after_a_timeout_it_reads_timed_out_and_no_exit_status() {
    let host = Host::new();
    host.agent("while :; do :; done");
    let run = host.run(
        r#"
name: r
steps:
  - id: shell
    command: "while :; do :; done"
    timeout: 1
    continue_on_error: true
    after: sh "$TOLD"
  - id: agent
    prompt: hi
    model: m
    timeout: 1
    continue_on_error: true
    after: sh "$TOLD"
  - id: codex
    prompt: hi
    agent_binary: codex
    timeout: 1
    after: sh "$TOLD"
"#,
    );
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "after shell timed_out - - - -rw------- []",
            "after agent timed_out - claude m -rw------- []",
            "after codex timed_out - codex - -rw------- []"
        ]
    );
}

#[test]
fn a_command_that_does_not_end_is_ended_by_the_limit_of_the_step() {
    let host = Host::new();
    let run = host.run(
        r#"
name: r
steps:
  - id: work
    command: echo made
    timeout: 1
    after: sh "$TOLD"; while :; do :; done
  - {id: next, command: echo next >> "$EVENTS"}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["after work succeeded 0 - - -rw------- [made]", "next"]
    );
    assert_eq!(run.step("work")["status"], "completed");
    assert!(
        run.stderr
            .contains("after failed for step 'work': exit status 124, from its limit of 1 s or from the command itself"),
        "{}",
        run.stderr
    );
    host.output_files_are_gone(1);
}

#[test]
fn a_command_that_exits_with_124_is_not_said_to_have_met_the_limit() {
    let host = Host::new();
    let run = host.run(
        r#"
name: r
steps:
  - {id: limited, command: echo made, timeout: 600, after: exit 124}
  - {id: free, command: echo made, after: exit 124}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    for warning in [
        "after failed for step 'limited': exit status 124, from its limit of 600 s or from the command itself",
        "after failed for step 'free': exit status 124\n",
    ] {
        assert!(run.stderr.contains(warning), "{}", run.stderr);
    }
}

#[test]
fn a_stand_in_that_answered_is_the_one_it_is_told() {
    let host = Host::new();
    host.agent(&format!(
        "[ \"$1\" = claude ] && {{ echo \"You've hit your session limit\" >&2; exit 1; }}\n{ANSWERS}"
    ));
    let run = host.run(
        r#"
name: r
steps:
  - id: review
    prompt: hi
    model: first
    stand_ins: [{agent_binary: copilot, model: second}]
    after: sh "$TOLD"
"#,
    );
    assert_eq!(run.code, Some(0), "{}{}", run.result, run.stderr);
    assert_eq!(
        host.events(),
        ["after review succeeded 0 copilot second -rw------- [from copilot]"]
    );
}

#[test]
fn a_failed_agent_step_tells_its_exit_status_and_program() {
    let host = Host::new();
    host.agent(
        "cat > /dev/null\n[ \"$1\" = copilot ] && { echo 'rate limit exceeded' >&2; exit 8; }\nexit 9",
    );
    let run = host.run(
        r#"
name: r
steps:
  - {id: review, prompt: hi, continue_on_error: true, after: sh "$TOLD"}
  - {id: codex, prompt: hi, agent_binary: codex, continue_on_error: true, after: sh "$TOLD"}
  - {id: limited, prompt: hi, agent_binary: copilot, after: sh "$TOLD"}
"#,
    );
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "after review failed 9 claude - -rw------- []",
            "after codex failed 9 codex - -rw------- []",
            "after limited failed 8 copilot - -rw------- []"
        ]
    );
}

#[test]
fn only_a_limit_that_ended_the_step_is_a_timeout() {
    let host = Host::new();
    let run = host.run(
        r#"
name: r
steps:
  - {id: none, command: exit 124, continue_on_error: true, after: sh "$TOLD"}
  - {id: zero, command: exit 124, timeout: 0, continue_on_error: true, after: sh "$TOLD"}
  - {id: signal, command: kill -9 $$, after: sh "$TOLD"}
"#,
    );
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "after none failed 124 - - -rw------- []",
            "after zero failed 124 - - -rw------- []",
            "after signal failed - - - -rw------- []"
        ]
    );
}

#[test]
fn a_repair_that_fails_does_not_change_whose_answer_was_kept() {
    let host = Host::new();
    host.agent(&format!(
        "[ -f \"$FLAGS/asked\" ] && exit 9\n: > \"$FLAGS/asked\"\n{ANSWERS}"
    ));
    let run = host.run(
        r#"
name: r
steps:
  - {id: review, prompt: hi, parse_json: true, after: sh "$TOLD"}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.step("review")["status"], "degraded");
    assert_eq!(
        host.events(),
        ["after review succeeded 0 claude - -rw------- [from claude]"]
    );
}

#[test]
fn an_answer_that_is_refused_fails_with_the_status_of_its_process() {
    let host = Host::new();
    host.agent(ANSWERS);
    let run = host.run(
        r#"
name: r
steps:
  - id: review
    prompt: hi
    parse_json: true
    parse_json_required: true
    after: sh "$TOLD"
"#,
    );
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["after review failed 0 claude - -rw------- []"]
    );
}

#[test]
fn a_failing_command_is_reported_and_changes_nothing() {
    let host = Host::new();
    let run = host.run(
        r#"
name: r
steps:
  - id: work
    command: echo made
    output: made
    after: sh "$TOLD"; echo marker-value >&2; exit 3
  - id: next
    command: echo "next" {{made}} >> "$EVENTS"
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["after work succeeded 0 - - -rw------- [made]", "next made"]
    );
    let step = run.step("work");
    assert_eq!(step["status"], "completed");
    assert_eq!(step["output"], "made");
    assert_eq!(step["error"], "");
    assert!(
        run.stderr
            .contains("after failed for step 'work': exit status 3"),
        "{}",
        run.stderr
    );
    for secret in ["marker-value", "TOLD"] {
        assert!(!run.stderr.contains(secret), "{}", run.stderr);
    }
    host.output_files_are_gone(1);
}

#[test]
fn a_command_that_cannot_be_started_is_reported_with_the_cause() {
    let host = Host::new();
    // The output file of `after` has no folder to be created in.
    let run = host.run(
        r#"
name: r
steps:
  - id: work
    command: rm -r "$FLAGS/tmp"; echo made
    after: echo after >> "$EVENTS"
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(host.events().is_empty());
    assert_eq!(run.step("work")["status"], "completed");
    assert_eq!(run.step("work")["output"], "made");
    let warning = run
        .stderr
        .lines()
        .find(|line| line.contains("after failed for step 'work'"))
        .unwrap_or_else(|| panic!("no warning: {}", run.stderr));
    for part in [
        "it could not be run: Failed to create the output file",
        "No such file or directory",
        host.root.join("tmp").to_str().unwrap(),
    ] {
        assert!(warning.contains(part), "{warning}");
    }
}

#[test]
fn what_a_failing_command_printed_is_kept_in_a_file_that_the_run_names() {
    let host = Host::new();
    host.agent(ANSWERS);
    let run = host.run(
        r#"
name: r
steps:
  - id: serial
    command: echo from the step; exit 1
    continue_on_error: true
    after: echo from serial; exit 3
  - {id: silent, command: 'true', after: exit 3}
  - {id: agent, prompt: hi, after: echo from agent; exit 3}
  - {id: grouped, parallel_group: g, command: 'true', after: echo from grouped; exit 3}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let kept: Vec<_> = run.result["diagnostic_artifacts"]
        .as_array()
        .unwrap_or_else(|| panic!("no files: {}", run.result))
        .iter()
        .map(|record| {
            let text = std::fs::read_to_string(record["path"].as_str().unwrap()).unwrap();
            (record["step_id"].as_str().unwrap(), text)
        })
        .collect();
    assert_eq!(
        kept,
        [
            ("serial", "from the step\n".to_string()),
            ("serial", "from serial\n".to_string()),
            ("agent", "from agent\n".to_string()),
            ("grouped", "from grouped\n".to_string()),
        ]
    );
}

#[test]
fn the_errors_of_a_failing_command_are_kept_in_a_file_that_the_run_names() {
    let host = Host::new();
    host.agent(ANSWERS);
    let recipe = r#"
name: r
steps:
  - id: serial
    command: echo step-error >&2; exit 1
    continue_on_error: true
    after: echo serial-denied >&2; exit 3
  - {id: both, command: 'true', after: echo both-out; echo both-denied >&2; exit 3}
  - {id: fine, command: 'true', after: echo fine-noise >&2}
  - {id: agent, prompt: hi, after: echo agent-denied >&2; exit 3}
  - {id: limit, command: 'true', timeout: 1, after: echo limit-denied >&2; exec sleep 60}
  - {id: grouped, parallel_group: g, command: 'true', after: echo grouped-denied >&2; exit 3}
"#;
    let logs = host.root.join("logs");
    for (args, folder) in [
        (vec![], host.root.join("tmp")),
        (vec!["--log-dir", logs.to_str().unwrap()], logs.clone()),
    ] {
        let run = host.run_with(recipe, &args, &[]);
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        let kept: Vec<_> = run.result["diagnostic_artifacts"]
            .as_array()
            .unwrap_or_else(|| panic!("no files: {}", run.result))
            .iter()
            .map(|record| {
                let path = PathBuf::from(record["path"].as_str().unwrap());
                assert_eq!(path.parent().unwrap(), folder);
                let mode = path.metadata().unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
                (
                    record["step_id"].as_str().unwrap(),
                    record["stream"].as_str(),
                    std::fs::read_to_string(path).unwrap(),
                )
            })
            .collect();
        // The step's own errors are in its record, and a command that succeeds
        // leaves nothing.
        let errors = Some("stderr");
        assert_eq!(
            kept,
            [
                ("serial", errors, "serial-denied\n".to_string()),
                ("both", None, "both-out\n".to_string()),
                ("both", errors, "both-denied\n".to_string()),
                ("agent", errors, "agent-denied\n".to_string()),
                ("limit", errors, "limit-denied\n".to_string()),
                ("grouped", errors, "grouped-denied\n".to_string()),
            ]
        );
        for secret in ["-denied", "both-out", "fine-noise"] {
            assert!(!run.stderr.contains(secret), "{}", run.stderr);
        }
    }
}

#[test]
fn errors_that_cannot_be_kept_are_reported_as_such() {
    let host = Host::new();
    std::fs::write(host.root.join("blocked"), "").unwrap();
    let run = host.run_with(
        r#"
name: r
steps:
  - {id: work, command: 'true', after: echo denied >&2; exit 3}
"#,
        &["--log-dir", host.root.join("blocked").to_str().unwrap()],
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let records = run.result["diagnostic_artifacts"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["step_id"], "work");
    assert_eq!(records[0]["stream"], "stderr");
    assert!(records[0].get("path").is_none());
    let problem = records[0]["retention_error"].as_str().unwrap();
    assert!(problem.contains("stderr directory"), "{problem}");
    assert!(!run.stderr.contains("denied"), "{}", run.stderr);
}

#[test]
fn a_step_that_was_not_started_runs_no_command() {
    let host = Host::new();
    let recipe = r#"
name: r
steps:
  - {id: skipped, condition: "1 == 2", command: 'true', after: sh "$TOLD"}
  - {id: tagged, when_tags: [other], command: 'true', after: sh "$TOLD"}
  - {id: grouped, parallel_group: g, condition: "1 == 2", command: 'true', after: sh "$TOLD"}
  - {id: condition, condition: "(", command: 'true', continue_on_error: true, after: sh "$TOLD"}
  - {id: launch, prompt: hi, agent_binary: unknown, continue_on_error: true, after: sh "$TOLD"}
"#;
    let run = host.run_with(recipe, &["--include-tags", "wanted"], &[]);
    assert_eq!(run.step("skipped")["status"], "skipped");
    assert_eq!(run.step("tagged")["status"], "skipped");
    assert_eq!(run.step("condition")["status"], "failed");
    assert_eq!(run.step("launch")["status"], "failed");
    assert!(host.events().is_empty());
}

#[test]
fn a_dry_run_runs_no_command_and_says_so() {
    let host = Host::new();
    let run = host.run_with(
        r#"
name: r
steps:
  - {id: work, command: 'true', after: sh "$TOLD"}
  - {id: grouped, parallel_group: g, command: 'true', after: sh "$TOLD"}
"#,
        &["--dry-run"],
        &[("RUST_LOG", "info")],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(host.events().is_empty());
    for id in ["work", "grouped"] {
        assert!(
            run.stderr
                .contains(&format!("DRY RUN: would run after for step '{id}'")),
            "{}",
            run.stderr
        );
    }
}

/// `work` may be restored; `limited` meets a usage limit while the flag is set.
fn recoverable(after: &str) -> String {
    format!(
        r#"
name: r
recovery:
  version: 1
  persist: {{context: [made], outputs: [work]}}
steps:
  - id: work
    command: echo work >> "$EVENTS"; echo made
    output: made
    recovery: {{replay: reuse}}
    after: {after}
  - id: limited
    command: if [ -f "$FLAGS/limit" ]; then echo "You've hit your session limit" >&2; exit 1; fi
"#
    )
}

#[test]
fn a_restored_step_runs_no_command() {
    let host = Host::new();
    let recipe = recoverable("sh \"$TOLD\"");
    std::fs::write(host.root.join("limit"), "").unwrap();
    assert_ne!(host.attempt("a", &recipe).code, Some(0));
    assert_eq!(
        host.events(),
        ["work", "after work succeeded 0 - - -rw------- [made]"]
    );
    std::fs::remove_file(host.root.join("limit")).unwrap();
    let run = host.attempt("b", &recipe);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(host.events().is_empty());
}

#[test]
fn a_step_whose_command_failed_is_not_restored() {
    let host = Host::new();
    let recipe = recoverable("echo after >> \"$EVENTS\"; exit 1");
    std::fs::write(host.root.join("limit"), "").unwrap();
    assert_ne!(host.attempt("a", &recipe).code, Some(0));
    assert_eq!(host.events(), ["work", "after"]);
    std::fs::remove_file(host.root.join("limit")).unwrap();
    let run = host.attempt("b", &recipe);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["work", "after"]);
}

#[test]
fn a_stopped_run_runs_no_command() {
    let host = Host::new();
    host.agent("echo agent >> \"$EVENTS\"\nkill -TERM $PPID");
    let run = host.run(&format!(
        r#"
name: r
{HOOKS}
steps:
  - {{id: review, prompt: hi, after: sh "$TOLD"}}
"#
    ));
    assert_ne!(run.code, Some(0));
    assert!(
        run.step("review")["error"]
            .as_str()
            .unwrap()
            .contains("cancelled by signal"),
        "{}",
        run.result
    );
    assert_eq!(host.events(), ["pre", "agent"]);
}

#[test]
fn a_run_stopped_during_a_parallel_group_runs_no_command() {
    let host = Host::new();
    let pipe = host.root.join("pipe");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    // The bash step ends when the agent closes the pipe, which is after the
    // signal and, as a rule, before the runner looks at the agent again.
    host.agent("exec 3> \"$FLAGS/pipe\"\nkill -TERM $PPID");
    let run = host.run(
        r#"
name: r
steps:
  - {id: a, parallel_group: g, command: cat "$FLAGS/pipe", after: sh "$TOLD"}
  - {id: b, parallel_group: g, prompt: hi, after: sh "$TOLD"}
"#,
    );
    assert_ne!(run.code, Some(0));
    assert!(
        run.step("b")["error"]
            .as_str()
            .unwrap()
            .contains("cancelled by signal"),
        "{}",
        run.result
    );
    assert!(host.events().is_empty());
}

#[test]
fn a_recipe_with_a_return_runs_it_once_in_each_pass_before_the_return() {
    let host = Host::new();
    let run = host.run(
        r#"
name: r
steps:
  - id: first
    command: echo "first {{recipe_pass}}" >> "$EVENTS"
  - id: check
    command: echo "pass {{recipe_pass}}"
    after: sh "$TOLD"
    return_to: {step: first, when: recipe_pass < 2}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "first 1",
            "after check succeeded 0 - - -rw------- [pass 1]",
            "first 2",
            "after check succeeded 0 - - -rw------- [pass 2]"
        ]
    );
}

#[test]
fn a_recipe_step_tells_its_outcome_and_no_exit_status() {
    let host = Host::new();
    host.recipe(
        "child",
        "name: child\nsteps:\n  - {id: inner, command: 'exit {{status}}'}\n",
    );
    let run = host.run(
        r#"
name: r
steps:
  - id: good
    type: recipe
    recipe: child
    agent_binary: codex
    model: m
    context: {status: 0}
    after: sh "$TOLD"
  - id: bad
    type: recipe
    recipe: child
    context: {status: 4}
    continue_on_error: true
    after: sh "$TOLD"
  - id: missing
    type: recipe
    recipe: nowhere
    after: sh "$TOLD"
"#,
    );
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    let events = host.events();
    assert!(
        events[0].starts_with("after good succeeded - - - -rw------- [Recipe"),
        "{events:?}"
    );
    assert_eq!(
        events[events.len() - 2..],
        [
            "after bad failed - - - -rw------- []",
            "after missing failed - - - -rw------- []"
        ]
    );
}

#[test]
fn each_step_of_a_parallel_group_runs_its_own_command() {
    let recipe = r#"
name: r
recovery: {version: 1, persist: {context: [], outputs: []}}
steps:
  - id: a
    parallel_group: g
    command: echo from a
    output: out
    after: sh "$TOLD"; echo "a has" {{out}} >> "$EVENTS"
  - {id: b, parallel_group: g, command: exit 5, continue_on_error: true, after: sh "$TOLD"}
  - {id: c, parallel_group: g, prompt: hi, after: sh "$TOLD"; exit 1}
"#;
    let host = Host::new();
    host.agent(ANSWERS);
    for recovery in [false, true] {
        let run = if recovery {
            host.attempt("a", recipe)
        } else {
            host.run(recipe)
        };
        assert_eq!(run.code, Some(0), "{}{}", run.result, run.stderr);
        let mut events = host.events();
        events.sort();
        assert_eq!(
            events,
            [
                "a has from a",
                "after a succeeded 0 - - -rw------- [from a]",
                "after b failed 5 - - -rw------- []",
                "after c succeeded 0 claude - -rw------- [from claude]"
            ],
            "recovery: {recovery}"
        );
    }
}

#[test]
fn a_name_that_does_not_apply_is_not_inherited() {
    let host = Host::new();
    host.recipe("child", "name: child\nsteps: [{id: i, command: 'true'}]\n");
    let run = host.run_with(
        r#"
name: r
context: {amplihack_step_model: alias, AMPLIHACK_STEP_OUTCOME: alias}
steps:
  - {id: shell, command: 'true', after: sh "$TOLD"}
  - {id: child, type: recipe, recipe: child, after: sh "$TOLD"}
"#,
        &[],
        &[
            ("AMPLIHACK_STEP_ID", "outer"),
            ("AMPLIHACK_STEP_OUTCOME", "outer"),
            ("AMPLIHACK_STEP_EXIT_STATUS", "outer"),
            ("AMPLIHACK_STEP_AGENT_BINARY", "outer"),
            ("AMPLIHACK_STEP_MODEL", "outer"),
            ("AMPLIHACK_STEP_OUTPUT_FILE", "/outer"),
        ],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let events = host.events();
    assert_eq!(events[0], "after shell succeeded 0 - - -rw------- []");
    assert!(
        events[1].starts_with("after child succeeded - - - -rw------- [Recipe"),
        "{events:?}"
    );
}

#[test]
fn a_recipe_without_the_field_runs_its_steps_and_hooks_as_before() {
    let host = Host::new();
    host.agent(
        "env | grep '^AMPLIHACK_STEP_' >> \"$EVENTS\"\necho \"args $*\" >> \"$EVENTS\"\ncat > /dev/null\necho answer",
    );
    let note =
        |name: &str| format!("echo {name} $(env | grep -c '^AMPLIHACK_STEP_') >> \"$EVENTS\"");
    let run = host.run(&format!(
        r#"
name: r
hooks:
  pre_step: {pre}
  post_step: {post}
  on_error: {error}
steps:
  - {{id: a, command: {a}}}
  - {{id: skipped, condition: "1 == 2", command: 'true'}}
  - {{id: fails, command: exit 1, continue_on_error: true}}
  - {{id: p, parallel_group: g, command: {p}}}
  - {{id: review, prompt: hi, model: m, output: review}}
"#,
        pre = json!(note("pre")),
        post = json!(note("post")),
        error = json!(note("error")),
        a = json!(note("a")),
        p = json!(note("p")),
    ));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mut events = host.events();
    // The path of the private prompt file differs in each run.
    let args = events.iter().position(|e| e.starts_with("args ")).unwrap();
    let args = events.remove(args);
    assert!(args.starts_with("args claude "), "{args}");
    assert!(args.contains("--model m"), "{args}");
    assert_eq!(
        events,
        [
            "pre 0",
            "a 0",
            "post 0",
            "pre 0",
            "post 0",
            "pre 0",
            "error 0",
            "pre 0",
            "p 0",
            "post 0",
            "pre 0",
            "AMPLIHACK_STEP_ID=review",
            "post 0"
        ]
    );
    assert_eq!(run.result["context"], json!({"review": "answer"}));
    assert!(run.step("a").get("after").is_none());
}
