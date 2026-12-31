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
const PROGRAM: &str = "AMPLIHACK_AGENT_BINARY";

/// Call `n` writes `argv-<n>` (NUL-separated), `env-<n>` and `stdin-<n>`.
/// The files `fail-<program>[-<model>]` and `answer-<program>[-<model>]`
/// choose the outcome; without one the answer is `from <program>`.
const LAUNCHER: &str = r#"#!/bin/sh
d=$(cd "$(dirname "$0")/.." && pwd)
n=$(($(cat "$d/count" 2>/dev/null || echo 0) + 1))
echo "$n" > "$d/count"
for a in "$@"; do printf '%s\0' "$a"; done > "$d/argv-$n"
env > "$d/env-$n"
cat > "$d/stdin-$n"
program=$1 final= model= prev=
for a in "$@"; do
  [ "$prev" = --output-last-message ] && final=$a
  [ "$prev" = --model ] && model=$a
  prev=$a
done
for name in "$program-$model" "$program"; do
  if [ -f "$d/fail-$name" ]; then cat "$d/fail-$name" >&2; exit 1; fi
done
answer="from $program"
for name in "$program" "$program-$model"; do
  if [ -f "$d/answer-$name" ]; then answer=$(cat "$d/answer-$name"); fi
done
if [ -n "$final" ]; then printf '%s' "$answer" > "$final"; else printf '%s' "$answer"; fi
"#;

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

    /// Calls for `who` (a program, or `<program>-<model>`) fail with `text`.
    fn fails(self, who: &str, text: &str) -> Self {
        std::fs::write(self.root.join(format!("fail-{who}")), text).unwrap();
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
            .env("AMPLIHACK_RATELIMIT_MAX_RETRIES", "0")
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
            &[("AMPLIHACK_TREE_ID", "tree"), (WAIT, "3600")],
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
            ("AMPLIHACK_RATELIMIT_MAX_RETRIES", "0"),
            (WAIT, "3600"),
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
