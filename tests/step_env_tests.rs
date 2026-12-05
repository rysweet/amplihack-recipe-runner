//! #228: a step's `env` map passes named `AMPLIHACK_` settings to the program
//! that runs an agent step.
//!
//! The end-to-end tests run the built binary against a stand-in launcher that
//! records the environment of each call, as `tests/step_context_contract_tests.rs`
//! does. The last section drives the adapter trait directly, with a stand-in
//! adapter that implements only `execute_agent_step`.
//!
//! The names and values here are invented for the test and mean nothing to
//! any real launcher.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FIRST: &str = "AMPLIHACK_TEST_STEP_ENV_FIRST";
const SECOND: &str = "AMPLIHACK_TEST_STEP_ENV_SECOND";

// ── harness ────────────────────────────────────────────────────────────────

/// A launcher stand-in that records the environment of each call under `dir`
/// as `env-<n>` (NUL-separated `NAME=value` records), then answers `ok`.
///
/// When the call carries `--output-last-message`, as the Codex path does, the
/// answer goes to the named file instead of stdout.
fn write_recording_launcher(dir: &Path) -> PathBuf {
    let launcher = dir.join("amplihack");
    let d = dir.display();
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/sh\n\
             set -u\n\
             c=$(cat '{d}/count' 2>/dev/null || echo 0)\n\
             c=$((c+1))\n\
             echo \"$c\" > '{d}/count'\n\
             final=\n\
             while [ $# -gt 0 ]; do\n\
             \x20 if [ \"$1\" = --output-last-message ]; then shift; final=$1; fi\n\
             \x20 shift\n\
             done\n\
             cat > /dev/null\n\
             env -0 > '{d}/env-'\"$c\"\n\
             if [ -n \"$final\" ]; then printf 'ok' > \"$final\"; else printf 'ok'; fi\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    launcher
}

/// Run the built binary on `yaml` with the recording launcher in place.
fn run_recipe(dir: &Path, yaml: &str, extra_args: &[&str]) -> Output {
    let launcher = write_recording_launcher(dir);
    let recipe = dir.join("recipe.yaml");
    std::fs::write(&recipe, yaml).unwrap();
    Command::new(env!("CARGO_BIN_EXE_recipe-runner-rs"))
        .arg(&recipe)
        .args(["--output-format", "json"])
        .args(extra_args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("TMPDIR", std::env::temp_dir())
        .env("HOME", dir)
        .env("RECIPE_RUNNER_NO_UPDATE_CHECK", "1")
        .env("AMPLIHACK_RATELIMIT_MAX_RETRIES", "0")
        .env("AMPLIHACK_LAUNCHER_BINARY", &launcher)
        .output()
        .unwrap()
}

/// How many times the stand-in launcher was started.
fn launcher_calls(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("count"))
        .map(|c| c.trim().parse().unwrap())
        .unwrap_or(0)
}

/// The environment of launcher call `n`, as a map.
fn recorded_env(dir: &Path, call: usize) -> HashMap<String, String> {
    let bytes = std::fs::read(dir.join(format!("env-{call}")))
        .unwrap_or_else(|e| panic!("launcher call {call} recorded no environment: {e}"));
    String::from_utf8_lossy(&bytes)
        .split('\0')
        .filter_map(|record| record.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn assert_ran(out: &Output) {
    assert!(
        out.status.success(),
        "run failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn step_output(out: &Output, step_id: &str) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value =
        serde_json::from_str(&stdout[stdout.find('{').expect("JSON result")..]).unwrap();
    json["step_results"]
        .as_array()
        .expect("step_results array")
        .iter()
        .find(|r| r["step_id"] == step_id)
        .unwrap_or_else(|| panic!("no record for step {step_id}: {json}"))["output"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// One agent step called `marked` that sets both test variables.
fn marked_step() -> String {
    format!(
        "  - id: marked\n    type: agent\n    prompt: hello\n    env:\n      {FIRST}: one\n      {SECOND}: \"two words\"\n"
    )
}

// ── agent steps ────────────────────────────────────────────────────────────

#[test]
fn an_agent_step_with_env_starts_a_child_that_receives_each_pair() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_recipe(
        dir.path(),
        &format!("name: e\nsteps:\n{}", marked_step()),
        &[],
    );
    assert_ran(&out);
    let env = recorded_env(dir.path(), 1);
    assert_eq!(env.get(FIRST).map(String::as_str), Some("one"));
    assert_eq!(env.get(SECOND).map(String::as_str), Some("two words"));
}

#[test]
fn an_agent_step_without_env_starts_a_child_that_receives_none_of_them() {
    // The unmarked step runs after the marked one in the same recipe, so a
    // pair that leaked from one launch into the next would show here.
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "name: e\nsteps:\n{}  - id: unmarked\n    type: agent\n    prompt: hello\n",
        marked_step()
    );
    let out = run_recipe(dir.path(), &yaml, &[]);
    assert_ran(&out);
    assert_eq!(launcher_calls(dir.path()), 2);
    let env = recorded_env(dir.path(), 2);
    assert!(!env.contains_key(FIRST), "{env:?}");
    assert!(!env.contains_key(SECOND), "{env:?}");
}

#[test]
fn the_pairs_reach_the_child_when_env_allow_names_neither() {
    // The pairs are added after the allow-list filter.
    let dir = tempfile::tempdir().unwrap();
    let out = run_recipe(
        dir.path(),
        &format!("name: e\nsteps:\n{}", marked_step()),
        &["--env-allow", "PATH", "--env-allow", "HOME"],
    );
    assert_ran(&out);
    let env = recorded_env(dir.path(), 1);
    assert_eq!(env.get(FIRST).map(String::as_str), Some("one"));
    assert_eq!(env.get(SECOND).map(String::as_str), Some("two words"));
}

#[test]
fn the_codex_path_passes_the_same_pairs() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_recipe(
        dir.path(),
        &format!("name: e\nsteps:\n{}", marked_step()),
        &["--agent-binary", "codex"],
    );
    assert_ran(&out);
    let env = recorded_env(dir.path(), 1);
    assert_eq!(env.get(FIRST).map(String::as_str), Some("one"));
    assert_eq!(env.get(SECOND).map(String::as_str), Some("two words"));
}

#[test]
fn values_are_passed_as_written_without_template_rendering() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "name: e\ncontext:\n  chosen: rendered\nsteps:\n  - id: marked\n    type: agent\n    prompt: hello\n    env:\n      {FIRST}: \"{{{{chosen}}}}\"\n"
    );
    let out = run_recipe(dir.path(), &yaml, &[]);
    assert_ran(&out);
    let env = recorded_env(dir.path(), 1);
    assert_eq!(env.get(FIRST).map(String::as_str), Some("{{chosen}}"));
}

// ── bash steps ─────────────────────────────────────────────────────────────

#[test]
fn a_bash_step_is_unchanged() {
    // A bash step with an `env` map runs, and its shell sees none of the pairs.
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "name: e\nsteps:\n  - id: shell\n    type: bash\n    command: \"printf '%s|%s' \\\"${{{FIRST}-unset}}\\\" \\\"${{{SECOND}-unset}}\\\"\"\n    env:\n      {FIRST}: one\n      {SECOND}: two\n"
    );
    let out = run_recipe(dir.path(), &yaml, &[]);
    assert_ran(&out);
    assert_eq!(step_output(&out, "shell"), "unset|unset");
    assert_eq!(launcher_calls(dir.path()), 0);
}

// ── names rejected at load ──────────────────────────────────────────────────

/// Run a recipe whose agent step `odd-step` sets `name`, and return the
/// combined output. The run must fail before any agent starts.
fn run_rejected(name: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "name: e\nsteps:\n  - id: odd-step\n    type: agent\n    prompt: hello\n    env:\n      {name}: x\n"
    );
    let out = run_recipe(dir.path(), &yaml, &[]);
    assert!(
        !out.status.success(),
        "a recipe that sets {name} must not run"
    );
    assert_eq!(launcher_calls(dir.path()), 0, "no agent started");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn a_name_without_the_prefix_is_rejected_at_load_naming_the_step_and_the_variable() {
    for name in [
        "PATH",
        "HOME",
        "ANTHROPIC_BASE_URL",
        "amplihack_lower",
        "AMPLIHACK_",
    ] {
        let output = run_rejected(name);
        assert!(
            output.contains("odd-step"),
            "step not given for {name}: {output}"
        );
        assert!(
            output.contains(name),
            "variable not given for {name}: {output}"
        );
    }
}

#[test]
fn a_variable_the_runner_sets_itself_is_rejected_at_load() {
    for name in [
        "AMPLIHACK_AGENT_BINARY",
        "AMPLIHACK_SESSION_DEPTH",
        "AMPLIHACK_MAX_DEPTH",
        "AMPLIHACK_MAX_SESSIONS",
        "AMPLIHACK_TREE_ID",
        "AMPLIHACK_STEP_ID",
        "AMPLIHACK_STEP_CONTEXT",
        "AMPLIHACK_STEP_EFFORT",
        "AMPLIHACK_RECOVERY_ATTACHMENT",
    ] {
        let output = run_rejected(name);
        assert!(
            output.contains("odd-step"),
            "step not given for {name}: {output}"
        );
        assert!(
            output.contains(name),
            "variable not given for {name}: {output}"
        );
    }
}

#[test]
fn the_prefix_rule_applies_to_a_bash_step_too() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: e\nsteps:\n  - id: shell\n    type: bash\n    command: echo hi\n    env:\n      PATH: /nowhere\n";
    let out = run_recipe(dir.path(), yaml, &[]);
    assert!(!out.status.success());
    let output = String::from_utf8_lossy(&out.stderr);
    assert!(
        output.contains("shell") && output.contains("PATH"),
        "{output}"
    );
}

#[test]
fn a_value_that_is_not_a_string_is_rejected_at_load() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "name: e\nsteps:\n  - id: marked\n    type: agent\n    prompt: hello\n    env:\n      {FIRST}:\n        nested: map\n"
    );
    let out = run_recipe(dir.path(), &yaml, &[]);
    assert!(!out.status.success());
    assert_eq!(launcher_calls(dir.path()), 0);
}

// ── the adapter trait ──────────────────────────────────────────────────────

mod adapter {
    use recipe_runner_rs::parser::RecipeParser;
    use recipe_runner_rs::runner::RecipeRunner;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// An adapter that implements only `execute_agent_step`, and records the
    /// `extra_env` it is handed for each agent step.
    struct LegacyAdapter {
        calls: Arc<Mutex<Vec<HashMap<String, String>>>>,
    }

    impl recipe_runner_rs::adapters::Adapter for LegacyAdapter {
        fn execute_agent_step(
            &self,
            _prompt: &str,
            _agent_name: Option<&str>,
            _system_prompt: Option<&str>,
            _mode: Option<&str>,
            _working_dir: &str,
            _model: Option<&str>,
            _timeout: Option<u64>,
            extra_env: &HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            self.calls.lock().unwrap().push(extra_env.clone());
            Ok("ok".to_string())
        }

        fn execute_bash_step(
            &self,
            _command: &str,
            _working_dir: &str,
            _timeout: Option<u64>,
            _extra_env: &HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            Ok(String::new())
        }

        fn is_available(&self) -> bool {
            true
        }

        fn name(&self) -> &str {
            "legacy"
        }
    }

    #[test]
    fn execute_agent_step_receives_the_steps_env_as_extra_env() {
        let yaml = "name: e\nsteps:\n  - id: marked\n    type: agent\n    prompt: hello\n    env:\n      AMPLIHACK_TEST_STEP_ENV_FIRST: one\n  - id: unmarked\n    type: agent\n    prompt: hello\n";
        let dir = tempfile::tempdir().unwrap();
        let recipe = RecipeParser::new().parse(yaml).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let result = RecipeRunner::new(LegacyAdapter {
            calls: Arc::clone(&calls),
        })
        .with_working_dir(dir.path().to_str().unwrap())
        .with_auto_stage(false)
        .execute(&recipe, None);
        assert!(result.success, "{result:?}");
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            HashMap::from([(
                "AMPLIHACK_TEST_STEP_ENV_FIRST".to_string(),
                "one".to_string()
            )])
        );
        assert!(calls[1].is_empty(), "{:?}", calls[1]);
    }
}
