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
    // A key left out takes the value of the step.
    assert!(host.argv(2).contains(&"first-model".to_owned()));
    let record = run.step("review");
    assert_eq!(record["agent_binary"], "copilot");
    assert_eq!(record["model"], "second-model");
    assert_eq!(record["turns"][1]["effort"], "high");
    assert_eq!(record["turns"][2]["effort"], "low");
    assert_eq!(record["turns"].as_array().unwrap().len(), 3);
}

#[test]
fn a_rate_limit_that_outlasts_the_retries_gives_the_step_to_the_next_entry() {
    for (program, text) in [
        ("claude", "429 Too Many Requests"),
        ("codex", "transcript\nERROR: 429 Too Many Requests"),
    ] {
        let host = Host::new().fails(program, text);
        let run = host.run(
            "name: r\nsteps:\n  - {id: review, type: agent, prompt: hi, stand_ins: [{agent_binary: copilot}]}\n",
            &["--agent-binary", program],
            &[],
        );
        assert!(run.succeeded(), "{}", run.result);
        assert_eq!(host.programs(), [program, "copilot"]);
        assert_eq!(run.step("review")["turns"][1]["reason"], "rate_limit");
    }
}

#[test]
fn a_successful_answer_that_mentions_a_limit_is_an_answer() {
    let host = Host::new().answers("claude", USAGE_LIMIT);
    let run = host.run(
        "name: r\nsteps:\n  - {id: review, type: agent, prompt: hi, stand_ins: [{agent_binary: codex}]}\n",
        &[],
        &[],
    );
    assert!(run.succeeded(), "{}", run.result);
    assert_eq!(host.programs(), ["claude"]);
    assert_eq!(run.step("review")["output"], USAGE_LIMIT);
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
