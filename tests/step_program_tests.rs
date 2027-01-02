//! The program of an agent step (`agent_binary`) and its stand-ins
//! (`stand_ins`).
//!
//! Every test runs the built binary against a small stand-in `amplihack` on
//! `PATH`. It records each call and answers, or fails, as the test set it up.
//!
//! Reference: `docs/src/yaml-format.md#program-of-a-step-agent_binary`.
#![cfg(unix)]

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

/// The runner reads this client text as a spent allowance.
const USAGE_LIMIT: &str = "You've hit your session limit";
const WAIT: &str = "AMPLIHACK_USAGE_LIMIT_WAIT";
const OVERFLOW: &str = "AMPLIHACK_OVERFLOW_HARNESSES";
const EFFORT: &str = "AMPLIHACK_STEP_EFFORT";
const RETRIES: &str = "AMPLIHACK_RATELIMIT_MAX_RETRIES";
const PROGRAM: &str = "AMPLIHACK_AGENT_BINARY";

/// Call `n` writes `argv-<n>` (NUL-separated), `env-<n>` and `stdin-<n>`.
/// The files `fail-<program>[-<model>]` and `answer-<program>[-<model>]`
/// choose the outcome; without one the answer is `from <program>`. A failure
/// has the status in `status-<...>`, or 1, and first prints `stdout-<...>`. A
/// script `report-<program>` runs before the outcome, with the call's
/// environment. A program with a file `unread-<program>` leaves its stdin alone.
const LAUNCHER: &str = r#"#!/bin/sh
d=$(cd "$(dirname "$0")/.." && pwd)
n=$(($(cat "$d/count" 2>/dev/null || echo 0) + 1))
echo "$n" > "$d/count"
for a in "$@"; do printf '%s\0' "$a"; done > "$d/argv-$n"
env > "$d/env-$n"
[ -f "$d/unread-$1" ] || cat > "$d/stdin-$n"
program=$1 final= model= prev=
for a in "$@"; do
  [ "$prev" = --output-last-message ] && final=$a
  [ "$prev" = --model ] && model=$a
  prev=$a
done
if [ -f "$d/report-$program" ]; then
  sh "$d/report-$program" >&2 || { echo "the report failed" >&2; exit 1; }
fi
for name in "$program-$model" "$program"; do
  if [ -f "$d/fail-$name" ]; then
    if [ -f "$d/stdout-$name" ]; then cat "$d/stdout-$name"; fi
    cat "$d/fail-$name" >&2
    exit "$(cat "$d/status-$name" 2>/dev/null || echo 1)"
  fi
done
answer="from $program"
for name in "$program" "$program-$model"; do
  if [ -f "$d/answer-$name" ]; then answer=$(cat "$d/answer-$name"); fi
done
if [ -n "$final" ]; then printf '%s' "$answer" > "$final"; else printf '%s' "$answer"; fi
"#;

/// Tells the launcher's report test what to do. Unset in an ordinary test run.
const REPORT: &str = "STEP_PROGRAM_TESTS_REPORT";

struct Host {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

struct Run {
    code: Option<i32>,
    result: Value,
    stderr: String,
    /// The events of the run's log.
    log: Vec<Value>,
}

impl Host {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for dir in ["bin", "work", "tmp"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        let launcher = root.join("bin/amplihack");
        std::fs::write(&launcher, LAUNCHER).unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { _tmp: tmp, root }
    }

    /// Another recipe, which a recipe step can name.
    fn child(self, name: &str, recipe: &str) -> Self {
        std::fs::write(self.root.join(format!("work/{name}.yaml")), recipe).unwrap();
        self
    }

    /// Calls for `who` answer with `text`.
    fn answers(self, who: &str, text: &str) -> Self {
        std::fs::write(self.root.join(format!("answer-{who}")), text).unwrap();
        self
    }

    /// Calls for `who` (a program, or `<program>-<model>`) fail with `text`.
    fn fails(self, who: &str, text: &str) -> Self {
        std::fs::write(self.root.join(format!("fail-{who}")), text).unwrap();
        self
    }

    /// Calls for `who` fail with `text` and the exit status `status`.
    fn exits(self, who: &str, status: i32, text: &str) -> Self {
        std::fs::write(self.root.join(format!("status-{who}")), status.to_string()).unwrap();
        self.fails(who, text)
    }

    /// Calls for `who` that fail print `text` on standard output first.
    fn prints(self, who: &str, text: &str) -> Self {
        std::fs::write(self.root.join(format!("stdout-{who}")), text).unwrap();
        self
    }

    /// Calls for `program` end without reading their standard input.
    fn leaves_its_prompt(self, program: &str) -> Self {
        std::fs::write(self.root.join(format!("unread-{program}")), "").unwrap();
        self
    }

    /// Calls for `program` first run this test binary's
    /// `launcher_reports_to_the_recovery_writer` with `report`.
    fn reports(self, program: &str, report: &str) -> Self {
        let test = std::env::current_exe().unwrap();
        std::fs::write(
            self.root.join(format!("report-{program}")),
            format!(
                "{REPORT}={report} exec '{}' --exact launcher_reports_to_the_recovery_writer\n",
                test.display()
            ),
        )
        .unwrap();
        self
    }

    fn run(&self, recipe: &str, args: &[&str], parent: &[(&str, &str)]) -> Run {
        let path = self.root.join("work/recipe.yaml");
        std::fs::write(&path, recipe).unwrap();
        let search = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let out = Command::new(env!("CARGO_BIN_EXE_recipe-runner-rs"))
            .arg(&path)
            .args(["--output-format", "json", "--progress", "--no-auto-stage"])
            .args(args)
            .current_dir(self.root.join("work"))
            .env_clear()
            .env("PATH", search)
            .env("HOME", &self.root)
            .env("TMPDIR", self.root.join("tmp"))
            .env("RECIPE_RUNNER_NO_UPDATE_CHECK", "1")
            .env(RETRIES, "0")
            .env("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "0")
            .envs(parent.iter().copied())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let log = std::fs::read_dir(self.root.join("tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "log"))
            .flat_map(|path| {
                let text = std::fs::read_to_string(path).unwrap();
                text.lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect::<Vec<Value>>()
            })
            .collect();
        Run {
            code: out.status.code(),
            result: serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
            stderr,
            log,
        }
    }

    fn calls(&self) -> usize {
        std::fs::read_to_string(self.root.join("count"))
            .map_or(0, |text| text.trim().parse().unwrap())
    }

    fn argv(&self, call: usize) -> Vec<String> {
        let raw = std::fs::read_to_string(self.root.join(format!("argv-{call}"))).unwrap();
        raw.split_terminator('\0').map(str::to_owned).collect()
    }

    fn env(&self, call: usize) -> BTreeMap<String, String> {
        std::fs::read_to_string(self.root.join(format!("env-{call}")))
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }

    /// The program of each call, in order.
    fn programs(&self) -> Vec<String> {
        (1..=self.calls())
            .map(|call| self.argv(call)[0].clone())
            .collect()
    }
}

impl Run {
    fn succeeded(&self) -> bool {
        assert!(!self.result.is_null(), "no JSON result: {}", self.stderr);
        self.result["success"] == true
    }

    /// Why the last turn of the step was taken.
    fn reason(&self, id: &str) -> Option<&str> {
        self.step(id)["turns"].as_array()?.last()?["reason"].as_str()
    }

    fn step(&self, id: &str) -> &Value {
        self.result["step_results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["step_id"] == id)
            .unwrap_or_else(|| panic!("no record of step {id}: {}", self.result))
    }

    /// The agent turns that the run's log reports for a step.
    fn logged_turns(&self, id: &str) -> Vec<&Value> {
        self.log
            .iter()
            .filter(|event| event["type"] == "agent_turn" && event["step"] == id)
            .collect()
    }
}

#[test]
fn a_step_runs_with_its_own_program_and_the_others_with_the_program_of_the_run() {
    let host = Host::new();
    let run = host.run(
        r#"
name: r
steps:
  - {id: before, type: agent, prompt: hi}
  - {id: review, type: agent, prompt: hi, agent_binary: codex}
  - {id: after, type: agent, prompt: hi}
"#,
        &["--agent-binary", "claude"],
        &[],
    );
    assert!(run.succeeded(), "{}", run.result);
    assert_eq!(host.programs(), ["claude", "codex", "claude"]);
    // The environment of the child agrees with the program that was launched.
    for (call, program) in [(1, "claude"), (2, "codex"), (3, "claude")] {
        assert_eq!(host.env(call)[PROGRAM], program);
    }
    assert!(host.argv(2).contains(&"exec".to_owned()));
    assert_eq!(run.step("review")["output"], "from codex");
}

#[test]
fn a_usage_limit_gives_the_step_to_the_next_entry_and_an_ordinary_failure_does_not() {
    let recipe = r#"
name: r
steps:
  - id: review
    type: agent
    prompt: hi
    stand_ins: [{agent_binary: codex}]
"#;
    let limited = Host::new().fails("claude", USAGE_LIMIT);
    let run = limited.run(recipe, &[], &[]);
    assert!(run.succeeded(), "{}", run.result);
    assert_eq!(limited.programs(), ["claude", "codex"]);
    assert_eq!(run.step("review")["output"], "from codex");

    let broken = Host::new().fails("claude", "the file does not exist");
    let run = broken.run(recipe, &[], &[]);
    assert!(!run.succeeded());
    assert_eq!(broken.programs(), ["claude"]);
}

#[test]
fn the_log_and_the_record_name_who_answered_and_why_a_stand_in_was_taken() {
    let host = Host::new().fails("claude", USAGE_LIMIT);
    let run = host.run(
        r#"
name: r
steps:
  - id: review
    type: agent
    prompt: hi
    model: first-model
    stand_ins: [{agent_binary: copilot, model: second-model}]
"#,
        &[],
        &[],
    );
    assert!(run.succeeded(), "{}", run.result);
    let record = run.step("review");
    assert_eq!(record["agent_binary"], "copilot");
    assert_eq!(record["model"], "second-model");
    let turns = json!([
        {"entry": 0, "agent_binary": "claude", "model": "first-model"},
        {"entry": 1, "agent_binary": "copilot", "model": "second-model", "reason": "usage_limit"},
    ]);
    assert_eq!(record["turns"], turns);

    let logged = run.logged_turns("review");
    assert_eq!(logged.len(), 2);
    for (event, turn) in logged.iter().zip(turns.as_array().unwrap()) {
        for (key, value) in turn.as_object().unwrap() {
            assert_eq!(&event[key], value, "{key} in {event}");
        }
    }
}

#[test]
fn an_unknown_program_fails_the_step_before_any_launch() {
    for field in [
        "agent_binary: gpt",
        "stand_ins: [{agent_binary: codex}, {agent_binary: gpt}]",
    ] {
        let host = Host::new();
        let run = host.run(
            &format!(
                "name: r\nsteps:\n  - id: review\n    type: agent\n    prompt: hi\n    {field}\n"
            ),
            &[],
            &[],
        );
        assert!(!run.succeeded());
        assert_eq!(host.calls(), 0, "{field}");
        let error = run.step("review")["error"].as_str().unwrap();
        assert!(error.contains("review"), "{error}");
        assert!(!error.contains("gpt"), "the value is not echoed: {error}");
    }
}

#[test]
fn a_recipe_without_the_fields_gives_the_same_arguments_and_environment() {
    let recipe = "name: r\nsteps:\n  - {id: review, type: agent, prompt: hi, model: some-model}\n";
    for (program, expected) in [
        (
            "claude",
            &[
                "claude",
                "--",
                "--system-prompt-file",
                "<tmp>",
                "-p",
                "--add-dir",
                ".",
                "--model",
                "some-model",
            ][..],
        ),
        (
            "copilot",
            &[
                "copilot",
                "--",
                "--allow-all-tools",
                "--add-dir",
                "<tmp>",
                "-p",
                "<tmp>",
                "--add-dir",
                ".",
                "--model",
                "some-model",
            ][..],
        ),
        (
            "codex",
            &[
                "codex",
                "--",
                "exec",
                "--output-last-message",
                "<tmp>",
                "--model",
                "some-model",
                "-",
            ][..],
        ),
    ] {
        let host = Host::new();
        let tmp = host.root.join("tmp").display().to_string();
        let run = host.run(
            recipe,
            &["--agent-binary", program],
            &[
                ("AMPLIHACK_TREE_ID", "tree"),
                (WAIT, "3600"),
                (OVERFLOW, "copilot"),
            ],
        );
        assert!(run.succeeded(), "{}", run.result);
        assert_eq!(host.calls(), 1);

        // Only the random private paths are masked.
        let argv: Vec<String> = host
            .argv(1)
            .into_iter()
            .map(|arg| {
                if arg.contains(&tmp) {
                    "<tmp>".to_owned()
                } else {
                    arg
                }
            })
            .collect();
        assert_eq!(argv, expected);

        let mut env = host.env(1);
        for set_by_the_shell in ["PWD", "OLDPWD", "SHLVL", "_"] {
            env.remove(set_by_the_shell);
        }
        assert!(env.remove("PATH").is_some());
        let home = host.root.display().to_string();
        let expected: BTreeMap<String, String> = [
            ("HOME", home.as_str()),
            ("TMPDIR", tmp.as_str()),
            ("RECIPE_RUNNER_NO_UPDATE_CHECK", "1"),
            (RETRIES, "0"),
            ("AMPLIHACK_RATELIMIT_BASE_DELAY_SECS", "0"),
            (WAIT, "3600"),
            (OVERFLOW, "copilot"),
            ("AMPLIHACK_TREE_ID", "tree"),
            ("AMPLIHACK_SESSION_DEPTH", "1"),
            ("AMPLIHACK_MAX_DEPTH", "6"),
            ("AMPLIHACK_MAX_SESSIONS", "10"),
            ("AMPLIHACK_STEP_ID", "review"),
            (PROGRAM, program),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
        assert_eq!(env, expected);
        assert_eq!(run.code, Some(0));
    }
}

#[test]
fn a_program_and_the_whole_list_come_from_the_context() {
    let recipe = r#"
name: r
context: {reviewer: "", others: ""}
steps:
  - id: review
    type: agent
    prompt: hi
    agent_binary: "{{reviewer}}"
    stand_ins: "{{others}}"
"#;
    let host = Host::new().fails("copilot", USAGE_LIMIT);
    let run = host.run(
        recipe,
        &[
            "--set",
            "reviewer= copilot ",
            "--set",
            r#"others=[{"agent_binary": "codex", "model": "{{reviewer}}"}]"#,
        ],
        &[],
    );
    // Text that came from the context is not rendered again.
    assert_eq!(host.programs(), ["copilot", "codex"], "{}", run.result);
    assert!(host.argv(2).contains(&"{{reviewer}}".to_owned()));

    // Both empty: the program of the run, and no stand-in.
    let host = Host::new().fails("claude", USAGE_LIMIT);
    let run = host.run(recipe, &[], &[]);
    assert!(!run.succeeded());
    assert_eq!(host.programs(), ["claude"]);
    assert!(!host.env(1).contains_key(WAIT));
}

#[test]
fn a_list_that_is_not_right_fails_the_step_before_any_launch() {
    for list in [
        "codex",
        "{agent_binary: codex}",
        "[codex]",
        "[{program: codex}]",
        "[{model: 5}]",
        "[{model: \"--flag\"}]",
        "'[{\"agent_binary\": \"gpt\"}]'",
    ] {
        let host = Host::new();
        let recipe = format!(
            "name: r\nsteps:\n  - {{id: review, type: agent, prompt: hi, stand_ins: {list}}}\n"
        );
        let run = host.run(&recipe, &[], &[]);
        assert!(!run.succeeded(), "{list}");
        assert_eq!(host.calls(), 0, "{list}");
        let error = run.step("review")["error"].as_str().unwrap();
        assert!(error.contains("review"), "{error}");
    }
}

#[test]
fn stand_ins_belong_to_agent_steps() {
    let host = Host::new();
    let run = host.run(
        "name: r\nsteps:\n  - {id: build, command: 'true', stand_ins: []}\n",
        &[],
        &[],
    );
    assert_ne!(run.code, Some(0));
    assert!(run.result.is_null());
    assert!(run.stderr.contains("build"), "{}", run.stderr);
}

#[test]
fn only_the_last_entry_waits_and_the_last_failure_ends_the_step() {
    let mut host = Host::new();
    for program in ["claude", "gemini", "copilot"] {
        host = host.fails(program, USAGE_LIMIT);
    }
    let run = host.run(
        r#"
name: r
steps:
  - id: review
    type: agent
    prompt: hi
    model: first-model
    effort: high
    env: {AMPLIHACK_USAGE_LIMIT_WAIT: "60"}
    stand_ins: [{agent_binary: gemini, model: null}, {agent_binary: copilot, model: second-model, effort: low}]
"#,
        &[],
        &[],
    );
    assert!(!run.succeeded());
    assert_eq!(host.programs(), ["claude", "gemini", "copilot"]);
    assert_eq!(host.env(1)[WAIT], "0");
    assert_eq!(host.env(2)[WAIT], "0");
    assert_eq!(host.env(3)[WAIT], "60");
    let record = run.step("review");
    assert_eq!(record["agent_binary"], "copilot");
    assert_eq!(record["model"], "second-model");
    assert_eq!(record["turns"][2]["effort"], "low");
    assert_eq!(record["turns"].as_array().unwrap().len(), 3);
}

#[test]
fn a_successful_answer_that_mentions_a_limit_is_an_answer() {
    for text in [
        USAGE_LIMIT,
        "You've hit your weekly limit",
        "You've hit your usage limit",
    ] {
        for program in ["claude", "codex"] {
            let host = Host::new().answers(program, text);
            let run = host.run(ONE_STAND_IN, &["--agent-binary", program], &[]);
            assert!(run.succeeded(), "{}", run.result);
            assert_eq!(host.programs(), [program]);
            assert_eq!(run.step("review")["output"], text);
        }
    }
}

/// A step of the program of the run, and one stand-in.
const ONE_STAND_IN: &str = r#"
name: r
steps:
  - {id: review, type: agent, prompt: hi, stand_ins: [{agent_binary: copilot}]}
"#;

/// The texts, each the failure of the first entry, after which the stand-in did
/// not take the step for a usage limit.
fn not_handed_on<'a>(program: &str, texts: &[&'a str]) -> Vec<&'a str> {
    texts
        .iter()
        .copied()
        .filter(|text| {
            let host = Host::new().fails(program, text);
            let run = host.run(ONE_STAND_IN, &["--agent-binary", program], &[]);
            host.programs() != [program, "copilot"]
                || !run.succeeded()
                || run.reason("review") != Some("usage_limit")
        })
        .collect()
}

#[test]
fn every_limit_sentence_of_claude_gives_the_step_to_the_next_entry() {
    let missed = not_handed_on(
        "claude",
        &[
            "You've hit your session limit · resets 3pm (UTC)",
            "You've hit your weekly limit · resets Jan 5, 3pm (UTC)",
            "You\u{2019}ve hit your weekly limit · resets Jan 5, 3pm (UTC)",
            "You've hit your 5-hour limit · resets 3pm (UTC)",
            "You've hit your usage limit · resets 3pm (UTC)",
            "You've hit your Opus limit · resets Jan 5, 3pm (UTC)",
            "You've hit your Sonnet limit · resets Jan 5, 3pm (UTC)",
            "You've hit your Fable limit · resets Jan 5, 3pm (UTC)",
            "You've hit your org's monthly spend limit · resets Feb 1",
            // The launcher waits at any limit in this form, whatever its name.
            "You've hit your monthly limit · resets Feb 1",
            "  You\u{2019}ve hit your Haiku limit · resets Jan 5, 3pm (UTC)",
            "Claude AI usage limit reached|1767625200",
        ],
    );
    assert!(missed.is_empty(), "not read as a usage limit: {missed:#?}");
}

#[test]
fn every_limit_sentence_of_codex_gives_the_step_to_the_next_entry() {
    let missed = not_handed_on(
        "codex",
        &[
            "transcript\nERROR: You've hit your usage limit. Try again in 3 hours.\n",
            "transcript\nERROR: You\u{2019}ve hit your usage limit.\ntokens used\n1,234\n",
            "transcript\nERROR: Usage limit reached. You've reached your usage limit.\n",
        ],
    );
    assert!(missed.is_empty(), "not read as a usage limit: {missed:#?}");
}

#[test]
fn a_failure_that_only_mentions_a_limit_ends_the_step() {
    for (program, text) in [
        ("claude", "Opus limit reached · now using Sonnet"),
        ("claude", "the page describes the weekly limit"),
        ("claude", "You've hit your daily limit"),
        ("claude", "You've hit your hourly limit"),
        (
            "claude",
            "the page says You've hit your monthly limit · resets Feb 1",
        ),
        ("claude", "Claude AI usage limit reached"),
        ("claude", "Claude AI usage limit reached|soon"),
        (
            "claude",
            "it prints Claude AI usage limit reached|1767625200",
        ),
        (
            "claude",
            "You've hit your stride\nthe spend limit is a setting",
        ),
        (
            "codex",
            "You've hit your usage limit\nERROR: the model is not supported",
        ),
        (
            "codex",
            "transcript\nERROR: the page says You've hit your usage limit",
        ),
        (
            "codex",
            "transcript\nERROR: Your workspace is out of credits.",
        ),
    ] {
        let host = Host::new().fails(program, text);
        let run = host.run(ONE_STAND_IN, &["--agent-binary", program], &[]);
        assert!(!run.succeeded(), "{text}");
        assert_eq!(host.programs(), [program], "{text}");
    }
}

#[test]
fn an_entry_for_another_program_starts_without_the_model_and_effort_of_the_step() {
    // The step, the entry, and the model and effort of the entry's launch.
    let own = (Some("first-model"), Some("high"));
    for (step, entry, expected) in [
        ("", "{agent_binary: copilot}", (None, None)),
        ("", "{agent_binary: copilot, model: ''}", (None, None)),
        (
            "",
            "{model: second-model, agent_binary: copilot}",
            (Some("second-model"), None),
        ),
        (
            "",
            "{effort: low, agent_binary: copilot}",
            (None, Some("low")),
        ),
        ("", "{}", own),
        ("", "{agent_binary: ''}", own),
        ("", "{agent_binary: claude}", own),
        ("", "{model: second-model}", (Some("second-model"), own.1)),
        ("agent_binary: codex", "{agent_binary: ' codex '}", own),
        (
            "agent_binary: codex",
            "{agent_binary: claude}",
            (None, None),
        ),
    ] {
        // The second launch may be limited too: the test reads how it started.
        let host = Host::new()
            .fails("claude", USAGE_LIMIT)
            .fails("codex", "transcript\nERROR: 429 Too Many Requests");
        host.run(
            &format!(
                "name: r\nsteps:\n  - id: review\n    type: agent\n    prompt: hi\n    \
                 model: first-model\n    effort: high\n    stand_ins: [{entry}]\n    {step}\n"
            ),
            &[],
            &[],
        );
        assert_eq!(host.calls(), 2, "{step} {entry}");
        let argv = host.argv(2);
        let model = argv
            .iter()
            .position(|arg| arg == "--model")
            .map(|at| argv[at + 1].as_str());
        let env = host.env(2);
        let effort = env.get(EFFORT).map(String::as_str);
        assert_eq!((model, effort), expected, "{step} {entry}");
    }
}

#[test]
fn an_entry_that_another_can_follow_is_launched_once_at_a_rate_limit() {
    for (program, text) in [
        ("claude", "429 Too Many Requests"),
        ("codex", "transcript\nERROR: 429 Too Many Requests"),
    ] {
        let args = ["--agent-binary", program];
        let retries = [(RETRIES, "2")];

        let host = Host::new().fails(program, text);
        let run = host.run(ONE_STAND_IN, &args, &retries);
        assert!(run.succeeded(), "{}", run.result);
        assert_eq!(host.programs(), [program, "copilot"]);
        assert_eq!(run.reason("review"), Some("rate_limit"));

        // The last entry is retried as a step without stand-ins is.
        let host = Host::new()
            .fails(program, text)
            .fails("copilot", "429 Too Many Requests");
        let run = host.run(ONE_STAND_IN, &args, &retries);
        assert!(!run.succeeded());
        assert_eq!(host.programs(), [program, "copilot", "copilot", "copilot"]);

        let host = Host::new().fails(program, text);
        let run = host.run(
            "name: r\nsteps:\n  - {id: review, type: agent, prompt: hi}\n",
            &args,
            &retries,
        );
        assert!(!run.succeeded());
        assert_eq!(host.programs(), [program; 3]);
    }
}

#[test]
fn the_single_launch_of_an_entry_that_another_can_follow_keeps_its_model() {
    for retries in ["0", "2"] {
        let host = Host::new().fails("claude", "429 Too Many Requests");
        host.run(
            "name: r\nsteps:\n  - {id: review, type: agent, prompt: hi, model: first-model, stand_ins: [{agent_binary: copilot}]}\n",
            &[],
            &[
                (RETRIES, retries),
                ("AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL", "1"),
            ],
        );
        assert_eq!(host.programs(), ["claude", "copilot"]);
        assert!(host.argv(1).contains(&"first-model".to_owned()));
        assert!(!host.argv(1).contains(&"auto".to_owned()));
    }
}

#[test]
fn the_launchers_overflow_is_off_for_every_entry_of_a_step_with_stand_ins() {
    let host = Host::new()
        .fails("claude", USAGE_LIMIT)
        .fails("gemini", USAGE_LIMIT);
    let run = host.run(
        r#"
name: r
steps:
  - id: review
    type: agent
    prompt: hi
    env: {AMPLIHACK_OVERFLOW_HARNESSES: codex}
    stand_ins: [{agent_binary: gemini}, {agent_binary: copilot}]
"#,
        &[],
        &[(OVERFLOW, "codex")],
    );
    assert!(run.succeeded(), "{}", run.result);
    assert_eq!(host.programs(), ["claude", "gemini", "copilot"]);
    for call in 1..=3 {
        assert_eq!(host.env(call)[OVERFLOW], "off", "launch {call}");
    }
}

#[test]
fn the_launchers_overflow_is_off_for_a_step_that_names_only_its_program() {
    for parent in [&[][..], &[(OVERFLOW, "codex")][..]] {
        let host = Host::new();
        let run = host.run(
            "name: r\nsteps:\n  - {id: review, type: agent, prompt: hi, agent_binary: gemini}\n",
            &[],
            parent,
        );
        assert!(run.succeeded(), "{}", run.result);
        assert_eq!(host.programs(), ["gemini"]);
        assert_eq!(host.env(1).get(OVERFLOW).map(String::as_str), Some("off"));
    }
}

#[test]
fn the_launchers_overflow_is_left_alone_for_a_step_that_names_neither() {
    let host = Host::new().child(
        "child",
        "name: child\nsteps:\n  - {id: inherits, type: agent, prompt: hi}\n",
    );
    let recipe = r#"
name: r
context: {reviewer: ""}
steps:
  - {id: plain, type: agent, prompt: hi}
  - {id: empty, type: agent, prompt: hi, agent_binary: "{{reviewer}}", stand_ins: []}
  - {id: nested, type: recipe, recipe: child, agent_binary: codex}
"#;
    let run = host.run(recipe, &["-R", "."], &[]);
    assert!(run.succeeded(), "{}", run.result);
    let run = host.run(recipe, &["-R", "."], &[(OVERFLOW, "copilot")]);
    assert!(run.succeeded(), "{}", run.result);
    assert_eq!(host.calls(), 6);
    for call in 1..=3 {
        assert!(!host.env(call).contains_key(OVERFLOW), "launch {call}");
        assert_eq!(host.env(call + 3)[OVERFLOW], "copilot");
    }
}

/// Not a test of its own: a stand-in launcher runs it to report as amplihack
/// does. See [`Host::reports`].
#[test]
fn launcher_reports_to_the_recovery_writer() {
    use recipe_runner_rs::recovery::{
        ipc::{Client, notify},
        model::Outcome,
    };
    let Ok(report) = std::env::var(REPORT) else {
        return;
    };
    let client = Client::from_environment().unwrap().expect("an attachment");
    match report.as_str() {
        "limit" => notify(Outcome::UsageLimit).unwrap(),
        // The launcher renews before it tries again, which revokes the
        // attachment that the runner gave it.
        "renewed-limit" => client
            .renew()
            .unwrap()
            .outcome(Outcome::UsageLimit)
            .unwrap(),
        // Succeeds only with an attachment that is still valid.
        "running" => notify(Outcome::Running).unwrap(),
        other => panic!("unknown report {other}"),
    }
}

#[test]
fn a_limit_reported_for_one_entry_is_not_the_cause_of_a_later_ordinary_failure() {
    use recipe_runner_rs::recovery::{
        admission::Admission,
        model::{Outcome, Tree},
        private_fs::{Directory, parse},
    };
    for (report, stand_in, cause) in [
        ("limit", "the file does not exist", None),
        ("renewed-limit", "the file does not exist", None),
        ("limit", USAGE_LIMIT, Some("usage_limit")),
    ] {
        let mut host = Host::new()
            .fails("claude", USAGE_LIMIT)
            .reports("claude", report)
            .fails("copilot", stand_in);
        // A stand-in that is limited reports it; another one shows that its
        // attachment is valid only in the case that revoked the first.
        host = match (report, cause) {
            (_, Some(_)) => host.reports("copilot", "limit"),
            ("renewed-limit", _) => host.reports("copilot", "running"),
            _ => host,
        };
        let state = host.root.join("state");
        let dir = state.join("runs/a");
        Directory::open(&state, true).unwrap();
        Directory::open(&dir, true).unwrap();
        let admission =
            Admission::begin(&state, &dir, Some("one"), false, "settings".into()).unwrap();
        let descriptor = admission.descriptor_path().display().to_string();
        let run = host.run(ONE_STAND_IN, &["--recovery-descriptor", &descriptor], &[]);

        assert!(!run.succeeded());
        assert_eq!(host.programs(), ["claude", "copilot"]);
        let error = run.step("review")["error"].as_str().unwrap();
        assert!(!error.contains("the report failed"), "{error}");
        assert!(error.contains(stand_in), "{error}");
        assert_eq!(run.result["failure_cause"]["class"].as_str(), cause);
        let stored = std::fs::read(admission.descriptor.directory.join("tree.json")).unwrap();
        let tree: Tree = parse(&stored).unwrap();
        assert_eq!(tree.outcome == Outcome::UsageLimit, cause.is_some());
    }
}

#[test]
fn a_later_step_can_read_which_entry_answered() {
    let host = Host::new().fails("claude", USAGE_LIMIT);
    let run = host.run(
        r#"
name: r
steps:
  - {id: review, type: agent, prompt: hi, output: verdict, stand_ins: [{agent_binary: codex}]}
  - {id: a, type: agent, prompt: hi, output: one, parallel_group: g, stand_ins: [{agent_binary: copilot}]}
  - {id: b, type: agent, prompt: hi, output: two, parallel_group: g, agent_binary: gemini}
  - id: read
    condition: "verdict_answered_by['agent_binary'] == 'codex'"
    command: 'printf "%s" {{verdict_answered_by}}'
"#,
        &[],
        &[],
    );
    assert!(run.succeeded(), "{}", run.result);
    let context = &run.result["context"];
    assert_eq!(
        context["verdict_answered_by"],
        json!({"entry": 1, "agent_binary": "codex", "model": null, "effort": null})
    );
    assert_eq!(context["one_answered_by"]["agent_binary"], "copilot");
    assert!(context.get("two_answered_by").is_none());
    let read: Value = serde_json::from_str(run.step("read")["output"].as_str().unwrap()).unwrap();
    assert_eq!(read, context["verdict_answered_by"]);
}

#[test]
fn a_new_answer_without_stand_ins_clears_who_gave_the_earlier_one() {
    let host = Host::new().fails("claude-limited", USAGE_LIMIT).child(
        "child",
        "name: child\nsteps:\n  - {id: again, type: agent, prompt: hi, output: verdict}\n",
    );
    let review = "{id: review, type: agent, prompt: hi, model: limited, output: verdict, stand_ins: [{agent_binary: codex}]}";
    for later in [
        "{id: again, type: agent, prompt: hi, output: verdict}",
        "{id: again, command: echo hi, output: verdict}",
        "{id: again, command: echo hi, output: verdict, parallel_group: g}",
        "{id: nested, type: recipe, recipe: child}",
    ] {
        let run = host.run(
            &format!("name: r\nsteps:\n  - {review}\n  - {later}\n"),
            &["-R", "."],
            &[],
        );
        assert!(run.succeeded(), "{}", run.result);
        let context = &run.result["context"];
        assert_ne!(context["verdict"], "from codex", "{later}");
        assert!(context["verdict_answered_by"].is_null(), "{later}");
    }
}

#[test]
fn a_variable_of_the_recipe_that_ends_in_answered_by_is_kept() {
    let host = Host::new();
    let run = host.run(
        "name: r\ncontext: {verdict_answered_by: {agent_binary: mine}}\nsteps:\n  - {id: review, type: agent, prompt: hi, output: verdict}\n",
        &[],
        &[],
    );
    assert!(run.succeeded(), "{}", run.result);
    assert_eq!(
        run.result["context"]["verdict_answered_by"],
        json!({"agent_binary": "mine"})
    );
}

#[test]
fn a_repair_starts_with_the_entry_that_answered() {
    let recipe = r#"
name: r
steps:
  - id: review
    type: agent
    prompt: hi
    parse_json: true
    output: verdict
    stand_ins: [{agent_binary: copilot}, {agent_binary: gemini}]
"#;
    let host = Host::new()
        .fails("claude", USAGE_LIMIT)
        .answers("copilot", "not JSON");
    let run = host.run(recipe, &[], &[]);
    assert_eq!(host.programs(), ["claude", "copilot", "copilot"]);
    let record = run.step("review");
    assert_eq!(record["status"], "degraded");
    assert_eq!(record["output"], "not JSON");
    assert_eq!(record["agent_binary"], "copilot");
    assert_eq!(run.result["context"]["verdict_answered_by"]["entry"], 1);
    assert!(record["turns"][2].get("reason").is_none());
}

#[test]
fn a_recipe_step_chooses_the_program_of_its_child_run() {
    let host = Host::new()
        .child(
            "child",
            r#"
name: child
hooks: {pre_step: 'printf "%s" "$AMPLIHACK_AGENT_BINARY" > hook-saw'}
steps:
  - {id: plain, type: agent, prompt: hi}
  - {id: named, type: agent, prompt: hi, agent_binary: gemini}
  - {id: script, command: 'printf "%s" "$AMPLIHACK_AGENT_BINARY"', output: script_saw}
  - {id: deeper, type: recipe, recipe: grandchild}
"#,
        )
        .child(
            "grandchild",
            "name: grandchild\nsteps:\n  - {id: deep, type: agent, prompt: hi}\n",
        );
    let run = host.run(
        r#"
name: r
steps:
  - {id: nested, type: recipe, recipe: child, agent_binary: codex}
  - {id: after, type: agent, prompt: hi}
  - {id: script_after, command: 'printf "%s" "$AMPLIHACK_AGENT_BINARY"'}
"#,
        &["-R", "."],
        &[],
    );
    assert!(run.succeeded(), "{}", run.result);
    assert_eq!(host.programs(), ["codex", "gemini", "codex", "claude"]);
    assert_eq!(run.step("nested")["agent_binary"], "codex");
    assert_eq!(run.result["context"]["script_saw"], "codex");
    let hook = std::fs::read_to_string(host.root.join("work/hook-saw")).unwrap();
    assert_eq!(hook, "codex");
    // The parent's own steps see the program of the run.
    assert_eq!(run.step("script_after")["output"], "claude");
}

#[test]
fn a_recovered_run_repeats_a_step_only_when_its_program_changed() {
    use recipe_runner_rs::recovery::{admission::Admission, private_fs::Directory};

    let recipe = |field: &str| {
        format!(
            r#"
name: r
recovery: {{version: 1, persist: {{context: [verdict, nested], outputs: [review, nested, plain]}}}}
steps:
  - {{id: review, type: agent, prompt: hi, output: verdict, auto_stage: false, recovery: {{replay: reuse}}, {field}}}
  - {{id: last, type: agent, prompt: hi, model: limited}}
"#
        )
    };
    let nested = |field: &str| {
        format!(
            r#"
name: r
recovery: {{version: 1, persist: {{context: [], outputs: [nested]}}}}
steps:
  - {{id: nested, type: recipe, recipe: child, auto_stage: false, recovery: {{replay: reuse}}, {field}}}
  - {{id: last, type: agent, prompt: hi, model: limited}}
"#
        )
    };
    let codex = "agent_binary: codex";
    let copilot = "agent_binary: copilot";
    for (first, second, repeated) in [
        (recipe(codex), recipe(codex), None),
        (recipe(codex), recipe(copilot), Some("copilot")),
        (nested(codex), nested(codex), None),
        (nested(codex), nested(copilot), Some("copilot")),
    ] {
        let host = Host::new()
            .child(
                "child",
                "name: child\nrecovery: {version: 1, persist: {context: [], outputs: [plain]}}\nsteps:\n  - {id: plain, type: agent, prompt: hi, auto_stage: false, recovery: {replay: reuse}}\n",
            )
            .fails("claude-limited", USAGE_LIMIT);
        let state = host.root.join("state");
        Directory::open(&state, true).unwrap();
        for (id, recipe) in [("a", &first), ("b", &second)] {
            let dir = state.join("runs").join(id);
            Directory::open(&dir, true).unwrap();
            let admission =
                Admission::begin(&state, &dir, Some("one"), false, "settings".into()).unwrap();
            let descriptor = admission.descriptor_path().display().to_string();
            host.run(
                recipe,
                &["-R", ".", "--recovery-descriptor", &descriptor],
                &[],
            );
        }
        let expected: Vec<&str> = ["codex", "claude"]
            .into_iter()
            .chain(repeated)
            .chain(["claude"])
            .collect();
        assert_eq!(host.programs(), expected, "{second}");
    }
}

/// The launcher's status for a launch that was turned away.
const TURNED_AWAY: i32 = 83;
/// The start of the line that the launcher writes with that status.
const REPORT_LINE: &str = "amplihack.launch.turned_away";

/// The step went from `program` to its stand-in, each launched once, and the
/// stand-in's turn is `turn` in the record and in the log.
fn assert_handed_over(host: &Host, run: &Run, program: &str, turn: Value) {
    assert!(run.succeeded(), "{}", run.result);
    assert_eq!(host.programs(), [program, "copilot"]);
    assert_eq!(run.step("review")["output"], "from copilot");
    assert_eq!(run.step("review")["turns"][1], turn);
    let mut logged = run.logged_turns("review")[1].clone();
    let event = logged.as_object_mut().unwrap();
    for (key, value) in turn.as_object().unwrap() {
        assert_eq!(event.remove(key).as_ref(), Some(value), "{key}");
    }
    for field in ["reason", "kind", "reset"] {
        assert!(!event.contains_key(field), "{field} is only in the log");
    }
}

/// The lines on which the runner says that a stand-in takes the step.
fn hand_over_lines(run: &Run) -> Vec<&str> {
    run.stderr
        .lines()
        .filter(|line| line.contains("takes the step"))
        .collect()
}

#[test]
fn a_launch_that_the_launcher_turned_away_gives_the_step_to_the_next_entry() {
    for program in ["claude", "codex"] {
        for (fields, turn) in [
            (
                "reason=usage_limit kind=weekly reset=2026-10-18T15:30:00Z",
                json!({"entry": 1, "agent_binary": "copilot", "reason": "usage_limit",
                       "kind": "weekly", "reset": "2026-10-18T15:30:00Z"}),
            ),
            (
                "reason=usage_limit kind=credits",
                json!({"entry": 1, "agent_binary": "copilot", "reason": "usage_limit",
                       "kind": "credits"}),
            ),
            (
                "reason=usage_limit",
                json!({"entry": 1, "agent_binary": "copilot", "reason": "usage_limit"}),
            ),
            (
                "reason=rate_limit",
                json!({"entry": 1, "agent_binary": "copilot", "reason": "rate_limit"}),
            ),
            (
                "reason=sign_in_rejected",
                json!({"entry": 1, "agent_binary": "copilot", "reason": "sign_in_rejected"}),
            ),
            (
                "reason=program_unavailable",
                json!({"entry": 1, "agent_binary": "copilot", "reason": "program_unavailable"}),
            ),
            // A later launcher may have another word and another field.
            (
                "reason=quota_moved colour=blue",
                json!({"entry": 1, "agent_binary": "copilot", "reason": "quota_moved"}),
            ),
        ] {
            let text = format!("starting\n{REPORT_LINE} {fields}\nthe launch ended\n");
            let host = Host::new().exits(program, TURNED_AWAY, &text);
            let run = host.run(
                ONE_STAND_IN,
                &["--agent-binary", program],
                &[(RETRIES, "2")],
            );
            assert_handed_over(&host, &run, program, turn);
        }
    }
}

#[test]
fn the_launchers_line_is_found_wherever_it_stands_on_standard_error() {
    // Far above the end of the text, and beside a byte that is not UTF-8.
    let mut text = format!("{REPORT_LINE} reason=program_unavailable\n").into_bytes();
    text.extend(b"\xff\n");
    text.extend("a further line\n".repeat(1000).bytes());
    for program in ["claude", "codex"] {
        let host = Host::new().exits(program, TURNED_AWAY, "");
        std::fs::write(host.root.join(format!("fail-{program}")), &text).unwrap();
        let run = host.run(ONE_STAND_IN, &["--agent-binary", program], &[]);
        assert_handed_over(
            &host,
            &run,
            program,
            json!({"entry": 1, "agent_binary": "copilot", "reason": "program_unavailable"}),
        );
    }
}

#[test]
fn the_last_of_several_lines_of_the_launcher_counts() {
    let host = Host::new().exits(
        "claude",
        TURNED_AWAY,
        &format!(
            "{REPORT_LINE} reason=usage_limit kind=weekly\n{REPORT_LINE} reason=sign_in_rejected\n\
             {REPORT_LINE} reason=\n"
        ),
    );
    let run = host.run(ONE_STAND_IN, &[], &[]);
    assert_handed_over(
        &host,
        &run,
        "claude",
        json!({"entry": 1, "agent_binary": "copilot", "reason": "sign_in_rejected"}),
    );
}

/// A step of Codex with a prompt that no pipe holds whole.
fn long_prompt() -> String {
    ONE_STAND_IN.replace("prompt: hi", &format!("prompt: {}", "x".repeat(300_000)))
}

#[test]
fn a_codex_launcher_that_ends_before_it_reads_its_prompt_is_turned_away_alike() {
    let host = Host::new().leaves_its_prompt("codex").exits(
        "codex",
        TURNED_AWAY,
        &format!("{REPORT_LINE} reason=program_unavailable\n"),
    );
    let run = host.run(&long_prompt(), &["--agent-binary", "codex"], &[]);
    assert_handed_over(
        &host,
        &run,
        "codex",
        json!({"entry": 1, "agent_binary": "copilot", "reason": "program_unavailable"}),
    );
}

#[test]
fn a_codex_prompt_that_is_not_delivered_fails_the_step_without_the_status_or_the_line() {
    let line = format!("{REPORT_LINE} reason=program_unavailable\n");
    for (status, text) in [(1, line.as_str()), (TURNED_AWAY, "no such program")] {
        let host = Host::new()
            .leaves_its_prompt("codex")
            .exits("codex", status, text);
        let run = host.run(&long_prompt(), &["--agent-binary", "codex"], &[]);
        assert!(!run.succeeded(), "{status} {text}");
        assert_eq!(host.programs(), ["codex"], "{status} {text}");
        let error = run.step("review")["error"].as_str().unwrap();
        assert!(error.contains("Codex stdin"), "{error}");
    }
}

#[test]
fn the_reason_of_the_launcher_is_recorded_when_a_limit_sentence_stands_beside_it() {
    for (program, sentence) in [
        ("claude", "429 Too Many Requests"),
        ("claude", USAGE_LIMIT),
        ("codex", "ERROR: 429 Too Many Requests"),
    ] {
        let host = Host::new().exits(
            program,
            TURNED_AWAY,
            &format!("{REPORT_LINE} reason=sign_in_rejected\n{sentence}\n"),
        );
        let run = host.run(
            ONE_STAND_IN,
            &["--agent-binary", program],
            &[(RETRIES, "2")],
        );
        assert_handed_over(
            &host,
            &run,
            program,
            json!({"entry": 1, "agent_binary": "copilot", "reason": "sign_in_rejected"}),
        );
    }
}

#[test]
fn the_log_says_whether_the_launcher_or_a_limit_sentence_was_read() {
    let host = Host::new().exits(
        "claude",
        TURNED_AWAY,
        &format!(
            "{REPORT_LINE} reason=usage_limit kind=week\u{1b}[1mly reset=2026-10-18T15:30:00Z\n"
        ),
    );
    let run = host.run(ONE_STAND_IN, &[], &[]);
    let lines = hand_over_lines(&run);
    assert_eq!(lines.len(), 1, "{}", run.stderr);
    for part in [
        "usage_limit",
        "kind=week\\u{1b}[1mly",
        "reset=2026-10-18T15:30:00Z",
        "launcher's report",
    ] {
        assert!(lines[0].contains(part), "{part} in {}", lines[0]);
    }

    for (sentence, reason) in [
        (USAGE_LIMIT, "usage_limit"),
        ("429 Too Many Requests", "rate_limit"),
    ] {
        let host = Host::new().fails("claude", sentence);
        let run = host.run(ONE_STAND_IN, &[], &[]);
        let lines = hand_over_lines(&run);
        assert_eq!(lines.len(), 1, "{}", run.stderr);
        assert!(lines[0].contains(reason), "{}", lines[0]);
        assert!(lines[0].contains("limit sentence"), "{}", lines[0]);
    }
}

#[test]
fn a_status_or_a_line_alone_does_not_give_the_step_to_the_next_entry() {
    let line = format!("{REPORT_LINE} reason=usage_limit\n");
    for program in ["claude", "codex"] {
        for (status, stdout, stderr) in [
            (TURNED_AWAY, "", "the work failed"),
            (1, "", "the work failed"),
            (1, "", line.as_str()),
            // Only standard error holds the launcher's line.
            (TURNED_AWAY, &format!("text\n{line}text\n"), "failed"),
            // Not at the start of a line, and without a reason.
            (TURNED_AWAY, "", &format!("the page says {line}")),
            (
                TURNED_AWAY,
                "",
                &format!("{REPORT_LINE} reason= kind=weekly\n"),
            ),
        ] {
            let host = Host::new()
                .exits(program, status, stderr)
                .prints(program, stdout);
            let run = host.run(ONE_STAND_IN, &["--agent-binary", program], &[]);
            assert!(!run.succeeded(), "{status} {stdout} {stderr}");
            assert_eq!(host.programs(), [program], "{status} {stdout} {stderr}");
        }
    }
}

#[test]
fn a_limit_sentence_without_the_launchers_line_is_read_whatever_the_status() {
    for status in [1, 7, TURNED_AWAY] {
        for (program, text, reason) in [
            ("claude", USAGE_LIMIT, "usage_limit"),
            ("claude", "429 Too Many Requests", "rate_limit"),
            (
                "codex",
                "transcript\nERROR: You've hit your usage limit.",
                "usage_limit",
            ),
            (
                "codex",
                "transcript\nERROR: 429 Too Many Requests",
                "rate_limit",
            ),
        ] {
            let host = Host::new().exits(program, status, text);
            let run = host.run(ONE_STAND_IN, &["--agent-binary", program], &[]);
            assert_handed_over(
                &host,
                &run,
                program,
                json!({"entry": 1, "agent_binary": "copilot", "reason": reason}),
            );
        }
    }
}

#[test]
fn a_last_entry_that_is_turned_away_ends_the_step_with_its_failure() {
    let line = |reason: &str| format!("{REPORT_LINE} reason={reason}\n");
    // The line neither starts the short retries of the last entry nor stops them.
    for (beside, launches) in [("", 1), ("429 Too Many Requests\n", 3)] {
        let host = Host::new()
            .exits("claude", TURNED_AWAY, &line("sign_in_rejected"))
            .exits(
                "copilot",
                TURNED_AWAY,
                &format!("{}{beside}", line("program_unavailable")),
            );
        let run = host.run(ONE_STAND_IN, &[], &[(RETRIES, "2")]);
        assert!(!run.succeeded());
        let mut expected = vec!["claude"];
        expected.extend(vec!["copilot"; launches]);
        assert_eq!(host.programs(), expected);
        let record = run.step("review");
        assert_eq!(record["agent_binary"], "copilot");
        assert_eq!(record["turns"].as_array().unwrap().len(), 2);
        assert_eq!(run.reason("review"), Some("sign_in_rejected"));
        let error = record["error"].as_str().unwrap();
        assert!(error.contains("program_unavailable"), "{error}");
    }
}

#[test]
fn a_step_without_stand_ins_fails_as_before_when_its_launch_is_turned_away() {
    let line = format!("{REPORT_LINE} reason=usage_limit kind=weekly reset=2026-10-18T15:30:00Z\n");
    let limited = format!("{line}ERROR: 429 Too Many Requests\n");
    let told = r#"printf '%s %s %s' "$AMPLIHACK_STEP_OUTCOME" "${AMPLIHACK_STEP_EXIT_STATUS-unset}" "$AMPLIHACK_STEP_AGENT_BINARY" > told"#;
    let tails = |text: &str| {
        format!("--- stdout (tail) ---\n\n--- stderr (tail) ---\n{text}\n--- stderr-log: <log>")
    };
    // The program, its text, the number of its launches and its failure. A
    // failure of `None` is that of a prompt that was not delivered.
    for (program, text, launches, failure) in [
        (
            "claude",
            &line,
            1,
            Some(format!(
                "amplihack claude failed (exit 83)\n{}",
                tails(&line)
            )),
        ),
        (
            "claude",
            &limited,
            3,
            Some(format!(
                "amplihack claude failed: rate limit persisted after 2 retries \
                 (3 total attempts, last exit 83)\n{}",
                tails(&limited)
            )),
        ),
        (
            "codex",
            &line,
            1,
            Some(
                "Codex exec failed with status exit status: 83: unclassified service or \
                 launcher failure; check Codex login, configuration and service availability"
                    .to_owned(),
            ),
        ),
        (
            "codex",
            &limited,
            3,
            Some(
                "Codex exec failed with status exit status: 83: service rate limit; retry \
                 later or check account quota"
                    .to_owned(),
            ),
        ),
        ("codex", &line, 1, None),
    ] {
        let mut host = Host::new().exits(program, TURNED_AWAY, text);
        let mut prompt = "hi".to_owned();
        if failure.is_none() {
            host = host.leaves_its_prompt(program);
            prompt = "x".repeat(300_000);
        }
        let recipe = json!({"name": "r", "steps": [{
            "id": "review", "type": "agent", "prompt": prompt, "model": "some-model", "after": told,
        }]});
        let run = host.run(
            &recipe.to_string(),
            &["--agent-binary", program],
            &[(RETRIES, "2"), (WAIT, "3600"), (OVERFLOW, "copilot")],
        );
        assert!(!run.succeeded());
        assert_eq!(run.code, Some(1));
        assert_eq!(host.programs(), vec![program; launches]);
        for call in 1..=launches {
            assert!(host.argv(call).contains(&"some-model".to_owned()));
            assert_eq!(host.env(call)[WAIT], "3600");
            assert_eq!(host.env(call)[OVERFLOW], "copilot");
        }

        let mut record = run.step("review").clone();
        let fields = record.as_object_mut().unwrap();
        assert!(fields.remove("duration").is_some());
        let error = fields.remove("error").unwrap();
        let error = error.as_str().unwrap();
        let mut status = "83";
        if let Some(failure) = failure {
            // Only the path of the kept text is random.
            let error = match error.split_once("--- stderr-log: ") {
                Some((text, _)) => format!("{text}--- stderr-log: <log>"),
                None => error.to_owned(),
            };
            assert_eq!(
                error,
                format!("Step 'review' failed: agent step failed: {failure}")
            );
        } else {
            assert!(error.contains("Codex stdin"), "{error}");
            status = "unset";
        }
        // The record has these fields and no others.
        assert_eq!(
            record,
            json!({"step_id": "review", "status": "failed", "output": "",
                   "agent_binary": program, "model": "some-model"})
        );
        assert!(hand_over_lines(&run).is_empty());
        let told = std::fs::read_to_string(host.root.join("work/told")).unwrap();
        assert_eq!(told, format!("failed {status} {program}"));
    }
}
