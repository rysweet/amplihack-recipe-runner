//! A step that sends the run back to an earlier step (`return_to`).
//!
//! Every test but the last runs the built binary with small bash steps, which
//! note what they do in the file `$EVENTS`. No test waits or reads a clock.
//!
//! Reference: `docs/src/yaml-format.md#going-back-to-an-earlier-step-return_to`.
#![cfg(unix)]

use recipe_runner_rs::{
    adapters::cli_subprocess::CLISubprocessAdapter,
    models::RecipeCheckpoint,
    parser::RecipeParser,
    recovery::{admission::Admission, private_fs::Directory},
    runner::RecipeRunner,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;

struct Host {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// The events of the run's log.
    log: Vec<Value>,
}

impl Run {
    fn result(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}{}", self.stdout, self.stderr))
    }

    /// The id and status of every step result, in order.
    fn steps(&self) -> Vec<String> {
        self.result()["step_results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                format!(
                    "{} {}",
                    s["step_id"].as_str().unwrap(),
                    s["status"].as_str().unwrap()
                )
            })
            .collect()
    }

    /// The returns that the log names: from, to and the pass that begins.
    fn returns(&self) -> Vec<Value> {
        self.log
            .iter()
            .filter(|event| event["type"] == "return")
            .map(|event| json!([event["from"], event["to"], event["pass"]]))
            .collect()
    }
}

impl Host {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for dir in ["work", "tmp", "state"] {
            Directory::open(&root.join(dir), true).unwrap();
        }
        Self { _tmp: tmp, root }
    }

    /// Another recipe, which a recipe step or `extends` can name.
    fn recipe(&self, name: &str, text: &str) {
        std::fs::write(self.root.join(format!("work/{name}.yaml")), text).unwrap();
    }

    /// The script that runs in place of every agent.
    fn agent(&self, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.root.join("launcher");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(path, PermissionsExt::from_mode(0o755)).unwrap();
    }

    /// While the flag exists, a step that tests for it meets a usage limit.
    fn flag(&self, name: &str, set: bool) {
        let path = self.root.join(name);
        if set {
            std::fs::write(path, "").unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }

    fn run(&self, recipe: &str, args: &[&str]) -> Run {
        self.run_beneath(recipe, args, None)
    }

    /// A run whose recovery store another process keeps, as the parent does
    /// when a step of a recoverable run starts the runner.
    fn run_beneath(&self, recipe: &str, args: &[&str], attachment: Option<&str>) -> Run {
        self.recipe("main", recipe);
        for entry in std::fs::read_dir(self.root.join("tmp")).unwrap() {
            let _ = std::fs::remove_file(entry.unwrap().path());
        }
        let out = Command::new(env!("CARGO_BIN_EXE_recipe-runner-rs"))
            .arg(self.root.join("work/main.yaml"))
            .args(["--progress", "--no-auto-stage"])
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
            .env("FLAGS", &self.root)
            .env("RECIPE_RUNNER_NO_UPDATE_CHECK", "1")
            .envs(attachment.map(|value| ("AMPLIHACK_RECOVERY_ATTACHMENT", value)))
            .output()
            .unwrap();
        let log = std::fs::read_dir(self.root.join("tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "log"))
            .flat_map(|path| {
                std::fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect::<Vec<Value>>()
            })
            .collect();
        Run {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            log,
        }
    }

    fn json(&self, recipe: &str) -> Run {
        self.run(recipe, &["--output-format", "json"])
    }

    /// One attempt of a run with durable recovery.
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
        self.run(
            recipe,
            &[
                "--output-format",
                "json",
                "--recovery-descriptor",
                descriptor.to_str().unwrap(),
            ],
        )
    }

    fn tree(&self, id: &str) -> Value {
        let path = format!("state/runs/{id}/recovery/tree.json");
        serde_json::from_slice(&std::fs::read(self.root.join(path)).unwrap()).unwrap()
    }

    /// What the steps noted since the last call.
    fn events(&self) -> Vec<String> {
        let path = self.root.join("events");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines().map(str::to_owned).collect()
    }
}

#[test]
fn a_return_runs_the_steps_between_again_in_order() {
    let host = Host::new();
    let run = host.json(
        r#"
name: loop
steps:
  - {id: first, command: 'echo "first {{recipe_pass}}" >> "$EVENTS"'}
  - {id: second, command: 'echo "second {{recipe_pass}}" >> "$EVENTS"'}
  - id: third
    command: echo "third {{recipe_pass}}" >> "$EVENTS"
    return_to: {step: first, when: recipe_pass < 3}
  - {id: last, command: 'echo last >> "$EVENTS"'}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "first 1", "second 1", "third 1", "first 2", "second 2", "third 2", "first 3",
            "second 3", "third 3", "last"
        ]
    );
    let pass = ["first completed", "second completed", "third completed"];
    let mut expected = pass.repeat(3);
    expected.push("last completed");
    assert_eq!(run.steps(), expected);
    assert_eq!(
        run.returns(),
        [json!(["third", "first", 2]), json!(["third", "first", 3])]
    );
    assert!(
        run.stderr.contains("third → first (pass 3)"),
        "{}",
        run.stderr
    );
    assert_eq!(run.result()["context"]["recipe_pass"], 3);
}

#[test]
fn a_recipe_step_returns_on_what_its_child_exported() {
    let host = Host::new();
    host.recipe(
        "check",
        r#"
name: check
steps:
  - id: decide
    command: if [ "{{work_done}}" = twice ]; then echo go; else echo again; fi
    output: check_next
"#,
    );
    let run = host.json(
        r#"
name: parent
steps:
  - id: prepare
    command: echo "prepare after '{{check_next}}'" >> "$EVENTS"
  - id: work
    command: if [ "{{recipe_pass}}" = 2 ]; then echo twice; else echo once; fi
    output: work_done
  - id: check
    type: recipe
    recipe: check
    return_to:
      step: prepare
      when: "check_next == 'again' and recipe_pass < 4"
  - {id: on, command: 'echo "on {{check_next}}" >> "$EVENTS"'}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["prepare after ''", "prepare after 'again'", "on go"]
    );
    assert_eq!(run.returns(), [json!(["check", "prepare", 2])]);
}

#[test]
fn a_step_skipped_in_a_later_pass_has_no_output_of_an_earlier_one() {
    let host = Host::new();
    host.recipe(
        "child",
        "name: child\nsteps:\n  - {id: c, command: echo exported, output: from_child}\n",
    );
    let run = host.json(
        r#"
name: outputs
context: {kept_input: given}
steps:
  - {id: start, command: 'echo "start [{{once}}] [{{from_child}}] [{{reason}}] [{{kept_input}}]" >> "$EVENTS"'}
  - {id: once, condition: recipe_pass == 1, command: echo value, output: once}
  - {id: child, condition: recipe_pass == 1, recipe: child, output: child_result}
  - id: back
    command: echo because {{recipe_pass}}
    output: reason
    return_to: {step: start, when: recipe_pass < 2}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["start [] [] [] [given]", "start [] [] [because 1] [given]"]
    );
    let context = &run.result()["context"];
    for name in ["once", "from_child", "child_result"] {
        assert_eq!(context.get(name), Some(&Value::Null), "{name}: {context}");
    }
    assert_eq!(context["reason"], "because 2");
    assert_eq!(context["kept_input"], "given");
}

#[test]
fn a_return_keeps_a_value_from_before_the_target_but_not_a_default() {
    let host = Host::new();
    let run = host.json(
        r#"
name: shared-names
context: {default: given}
steps:
  - {id: early, command: echo early, output: shared}
  - {id: start, command: 'echo "[{{shared}}] [{{default}}]" >> "$EVENTS"'}
  - {id: again, condition: recipe_pass == 3, command: echo late, output: shared}
  - {id: never, condition: recipe_pass > 9, command: echo never, output: default}
  - {id: back, command: 'true', return_to: {step: start, when: recipe_pass < 4}}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["[early] [given]", "[early] []", "[early] []", "[] []"]
    );
}

#[test]
fn a_kept_output_becomes_null_when_its_step_is_skipped_or_fails_later() {
    for ending in ["condition: recipe_pass == 1", "continue_on_error: true"] {
        let host = Host::new();
        let run = host.json(&format!(
            r#"
name: kept
steps:
  - {{id: start, command: 'echo "start [{{{{reason}}}}]" >> "$EVENTS"'}}
  - id: back
    command: test "{{{{recipe_pass}}}}" = 1 && echo again
    output: reason
    {ending}
    return_to: {{step: start, when: reason == 'again'}}
  - {{id: end, command: 'echo "end [{{{{reason}}}}]" >> "$EVENTS"'}}
"#
        ));
        assert_eq!(run.code, Some(0), "{ending}: {}", run.stderr);
        assert_eq!(
            host.events(),
            ["start []", "start [again]", "end []"],
            "{ending}"
        );
        assert_eq!(
            run.result()["context"].get("reason"),
            Some(&Value::Null),
            "{ending}"
        );
    }
}

#[test]
fn a_child_starts_a_later_pass_with_its_own_defaults() {
    let host = Host::new();
    host.recipe(
        "child",
        r#"
name: child
context: {mode: fast, given: own}
steps:
  - {id: c, command: 'echo "child {{mode}} {{given}} pass {{recipe_pass}}" >> "$EVENTS"'}
  - {id: change, command: echo slow, output: mode}
"#,
    );
    let run = host.json(
        r#"
name: parent
steps:
  - {id: child, recipe: child, context: {given: explicit}}
  - {id: back, command: 'true', return_to: {step: child, when: recipe_pass < 2}}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["child fast explicit pass 1", "child fast explicit pass 2"]
    );
}

/// The child writes its decision only when it wants a return, so without its
/// default it would read `again` in every later pass and never stop.
#[test]
fn a_returning_child_starts_a_later_pass_with_its_own_defaults() {
    let host = Host::new();
    let decide = r#"
context: {check_next: ""}
steps:
  - {id: see, command: 'echo "child [{{check_next}}] in pass {{recipe_pass}}" >> "$EVENTS"'}
  - {id: decide, condition: recipe_pass == 1, command: echo again, output: check_next}
"#;
    host.recipe("check", &format!("name: check{decide}"));
    // The same child beneath a recipe that has no default of its own.
    host.recipe(
        "wrapper",
        "name: wrapper\nsteps:\n  - {id: inner, recipe: check}\n",
    );
    for child in ["check", "wrapper"] {
        let run = host.json(&format!(
            r#"
name: parent
recursion: {{max_total_steps: 20}}
steps:
  - {{id: prepare, command: 'echo "prepare after [{{{{check_next}}}}]" >> "$EVENTS"'}}
  - id: check
    type: recipe
    recipe: {child}
    return_to: {{step: prepare, when: "check_next == 'again'"}}
  - {{id: on, command: 'echo "on [{{{{check_next}}}}]" >> "$EVENTS"'}}
"#
        ));
        assert_eq!(run.code, Some(0), "{child}: {}", run.stderr);
        assert_eq!(
            host.events(),
            [
                "prepare after []",
                "child [] in pass 1",
                "prepare after [again]",
                "child [] in pass 2",
                "on []"
            ],
            "{child}"
        );
        assert_eq!(run.returns(), [json!(["check", "prepare", 2])], "{child}");
    }
}

/// The child fails in the second pass and an agent recovers the step. What the
/// step exported in the first pass is then no decision of the second.
#[test]
fn a_recovered_child_does_not_leave_its_earlier_decision() {
    let host = Host::new();
    host.agent("echo 'STATUS: COMPLETE'");
    // The first child has a default for the name, the second has none.
    for default in ["context: {next: none}", ""] {
        host.recipe(
            "check",
            &format!(
                r#"
name: check
{default}
steps:
  - {{id: try, command: 'test {{{{recipe_pass}}}} = 1'}}
  - {{id: decide, command: echo again, output: next}}
"#
            ),
        );
        host.recipe(
            "wrapper",
            "name: wrapper\nsteps:\n  - {id: inner, recipe: check, recovery_on_failure: true}\n",
        );
        host.recipe(
            "after",
            r#"
name: after
context: {next: default}
steps:
  - {id: see, command: 'echo "after {{next}}" >> "$EVENTS"'}
"#,
        );
        for child in ["check", "wrapper"] {
            let run = host.json(&format!(
                r#"
name: parent
recursion: {{max_total_steps: 20}}
steps:
  - {{id: start, command: 'echo "start [{{{{next}}}}]" >> "$EVENTS"'}}
  - id: check
    type: recipe
    recipe: {child}
    recovery_on_failure: true
    return_to: {{step: start, when: "next == 'again'"}}
  - {{id: end, command: 'echo "end [{{{{next}}}}]" >> "$EVENTS"'}}
  - {{id: after, recipe: after}}
"#
            ));
            assert_eq!(run.code, Some(0), "{child} {default}: {}", run.stderr);
            assert_eq!(
                host.events(),
                ["start []", "start [again]", "end []", "after default"],
                "{child} {default}"
            );
        }
    }
}

/// An agent recovers a step beneath the returning one. Only what the failed recipe,
/// or one that it starts, can set is no longer known. The rest carries over.
#[test]
fn a_recovery_beneath_a_returning_child_leaves_the_other_values() {
    let host = Host::new();
    host.agent("echo 'STATUS: COMPLETE'");
    host.recipe(
        "decide",
        "name: decide\nsteps:\n  - {id: decide, command: echo again, output: next}\n",
    );
    host.recipe(
        "wrapper",
        r#"
name: wrapper
steps:
  - {id: find, command: echo bug, output: findings, condition: recipe_pass == 1}
  - {id: inner, recipe: check, recovery_on_failure: true}
  - {id: note, command: 'echo "note [{{findings}}] [{{next}}]" >> "$EVENTS"'}
"#,
    );
    // The failed recipe sets the name itself, starts a recipe that does, or
    // starts one whose name is known only when the step runs.
    for (last, findings) in [
        ("{id: last, command: echo again, output: next}", "bug"),
        ("{id: last, recipe: decide}", "bug"),
        ("{id: last, recipe: '{{which}}'}", ""),
    ] {
        host.recipe(
            "check",
            &format!(
                r#"
name: check
steps:
  - {{id: try, command: 'test {{{{recipe_pass}}}} = 1'}}
  - {last}
"#
            ),
        );
        let run = host.json(
            r#"
name: parent
context: {which: decide}
recursion: {max_total_steps: 20}
steps:
  - {id: start, command: 'echo start >> "$EVENTS"'}
  - {id: check, recipe: wrapper, return_to: {step: start, when: "next == 'again'"}}
  - {id: end, command: 'echo "end [{{findings}}]" >> "$EVENTS"'}
"#,
        );
        assert_eq!(run.code, Some(0), "{last}: {}", run.stderr);
        assert_eq!(
            host.events(),
            [
                "start".to_string(),
                "note [bug] [again]".to_string(),
                "start".to_string(),
                format!("note [{findings}] []"),
                format!("end [{findings}]"),
            ],
            "{last}"
        );
    }
}

/// A name without a default carries over, and the step's own `context` can hand
/// the child what it decided before, also for a name with a default.
#[test]
fn a_returning_child_reads_an_earlier_value_without_a_default_or_when_given_it() {
    let host = Host::new();
    host.recipe(
        "check",
        r#"
name: check
context: {given: own, plain: own}
steps:
  - {id: see, command: 'echo "{{given}} {{plain}} [{{bare}}]" >> "$EVENTS"'}
  - {id: a, command: 'echo given-{{recipe_pass}}', output: given}
  - {id: b, command: 'echo plain-{{recipe_pass}}', output: plain}
  - {id: c, command: 'echo bare-{{recipe_pass}}', output: bare}
"#,
    );
    let run = host.json(
        r#"
name: parent
steps:
  - {id: start, command: 'true'}
  - id: check
    recipe: check
    context: {given: "{{given}}"}
    return_to: {step: start, when: recipe_pass < 2}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), [" own []", "given-1 own [bare-1]"]);
}

/// A decision made anew in this pass is not an earlier one, although it is the
/// same: a later step of the child reads it in place of its default.
#[test]
fn a_decision_repeated_beneath_a_returning_child_reaches_the_next_step() {
    let host = Host::new();
    host.recipe(
        "decide",
        "name: decide\nsteps:\n  - {id: d, command: echo again, output: check_next}\n",
    );
    host.recipe(
        "act",
        r#"
name: act
context: {check_next: none}
steps:
  - {id: see, command: 'echo "act on {{check_next}}" >> "$EVENTS"'}
"#,
    );
    host.recipe(
        "check",
        "name: check\nsteps:\n  - {id: one, recipe: decide}\n  - {id: two, recipe: act}\n",
    );
    let run = host.json(
        r#"
name: parent
steps:
  - {id: start, command: 'true'}
  - {id: check, recipe: check, return_to: {step: start, when: recipe_pass < 3}}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["act on again"; 3]);
}

/// The same when the step that repeated the decision is restored by a resume.
#[test]
fn a_repeated_decision_that_a_resume_restores_reaches_the_next_step() {
    let host = Host::new();
    host.recipe(
        "act",
        r#"
name: act
context: {check_next: none}
steps:
  - {id: see, command: 'echo "act on {{check_next}}" >> "$EVENTS"; if [ {{recipe_pass}} = 2 ] && [ -f "$FLAGS/limit" ]; then echo "You''ve hit your session limit" >&2; exit 1; fi'}
"#,
    );
    host.recipe(
        "check",
        r#"
name: check
recovery: {version: 1, persist: {context: [check_next], outputs: [one]}}
steps:
  - {id: one, command: 'echo one >> "$EVENTS"; echo again', output: check_next, recovery: {replay: reuse}}
  - {id: two, recipe: act}
"#,
    );
    let recipe = r#"
name: parent
recovery: {version: 1, persist: {context: [check_next], outputs: [start]}}
steps:
  - {id: start, command: 'true', recovery: {replay: reuse}}
  - {id: check, recipe: check, return_to: {step: start, when: recipe_pass < 2}}
"#;
    host.flag("limit", true);
    let run = host.attempt("a", recipe);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["one", "act on again", "one", "act on again"]
    );
    host.flag("limit", false);
    let run = host.attempt("b", recipe);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["act on again"]);
}

/// A resume in the second pass gives the returning child the same start.
#[test]
fn a_returning_child_starts_with_its_defaults_after_a_resume() {
    let host = Host::new();
    host.recipe(
        "check",
        r#"
name: check
context: {check_next: ""}
steps:
  - {id: see, command: 'echo "child [{{check_next}}]" >> "$EVENTS"'}
  - {id: decide, condition: recipe_pass == 1, command: echo again, output: check_next}
"#,
    );
    let recipe = r#"
name: parent
recursion: {max_total_steps: 20}
recovery: {version: 1, persist: {context: [check_next], outputs: [work]}}
steps:
  - id: work
    command: echo "work [{{check_next}}]" >> "$EVENTS"; if [ {{recipe_pass}} = 2 ] && [ -f "$FLAGS/limit" ]; then echo "You've hit your session limit" >&2; exit 1; fi
  - id: check
    type: recipe
    recipe: check
    return_to: {step: work, when: "check_next == 'again'"}
"#;
    host.flag("limit", true);
    let run = host.attempt("a", recipe);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(host.events(), ["work []", "child []", "work [again]"]);
    host.flag("limit", false);
    let run = host.attempt("b", recipe);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["work [again]", "child []"]);
}

/// A recipe step in the loop that sets a kept value anew owns it from then on,
/// also when the value is the same.
#[test]
fn a_kept_value_that_an_earlier_step_sets_again_is_not_an_old_one() {
    let host = Host::new();
    host.recipe(
        "find",
        r#"
name: find
steps:
  - {id: f, command: 'if [ {{recipe_pass}} = 1 ]; then echo first; else echo same; fi', output: topic}
"#,
    );
    host.recipe(
        "check",
        r#"
name: check
context: {topic: none}
steps:
  - {id: see, command: 'echo "check {{topic}}" >> "$EVENTS"'}
  - {id: set, command: echo same, output: topic}
"#,
    );
    for (condition, seen) in [
        (
            "recipe_pass < 9",
            &["check first", "check same", "end same"][..],
        ),
        ("recipe_pass == 1", &["check first", "end same"]),
    ] {
        let run = host.json(&format!(
            r#"
name: parent
steps:
  - {{id: find, recipe: find}}
  - id: check
    recipe: check
    condition: {condition}
    return_to: {{step: find, when: recipe_pass < 2}}
  - {{id: end, command: 'echo "end {{{{topic}}}}" >> "$EVENTS"'}}
"#
        ));
        assert_eq!(run.code, Some(0), "{condition}: {}", run.stderr);
        assert_eq!(host.events(), seen, "{condition}");
    }
}

/// The same when a resume restores the step that set the value again.
#[test]
fn a_kept_value_that_a_restored_step_set_again_is_not_an_old_one() {
    let host = Host::new();
    host.recipe(
        "find",
        r#"
name: find
recovery: {version: 1, persist: {context: [topic], outputs: [f]}}
steps:
  - {id: f, command: 'echo find >> "$EVENTS"; if [ {{recipe_pass}} = 1 ]; then echo first; else echo same; fi', output: topic, recovery: {replay: reuse}}
"#,
    );
    host.recipe(
        "check",
        r#"
name: check
context: {topic: none}
steps:
  - {id: see, command: 'echo "check {{topic}}" >> "$EVENTS"'}
  - {id: set, command: echo same, output: topic}
"#,
    );
    let recipe = r#"
name: parent
recovery: {version: 1, persist: {context: [topic], outputs: [find]}}
steps:
  - {id: find, recipe: find, recovery: {replay: reuse}}
  - {id: limit, command: 'if [ {{recipe_pass}} = 2 ] && [ -f "$FLAGS/limit" ]; then echo "You''ve hit your session limit" >&2; exit 1; fi'}
  - {id: check, recipe: check, return_to: {step: find, when: recipe_pass < 2}}
"#;
    host.flag("limit", true);
    let run = host.attempt("a", recipe);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(host.events(), ["find", "check first", "find"]);
    host.flag("limit", false);
    let run = host.attempt("b", recipe);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["check same"]);
}

/// What a child sets counts as its own, also when the recipe's `context` holds
/// the same value. A value handed on in the step's `context` does not.
#[test]
fn an_export_equal_to_a_value_of_the_context_becomes_null_too() {
    let host = Host::new();
    host.recipe(
        "find",
        "name: find\nsteps:\n  - {id: f, command: echo same, output: topic}\n",
    );
    for initial in ["other", "same"] {
        let run = host.json(&format!(
            r#"
name: parent
context: {{topic: {initial}, task: given}}
steps:
  - {{id: look, command: 'echo "look [{{{{topic}}}}] [{{{{task}}}}]" >> "$EVENTS"'}}
  - {{id: find, recipe: find, condition: recipe_pass == 1, context: {{task: "{{{{task}}}}"}}}}
  - {{id: back, command: 'true', return_to: {{step: look, when: recipe_pass < 2}}}}
"#
        ));
        assert_eq!(run.code, Some(0), "{initial}: {}", run.stderr);
        assert_eq!(
            host.events(),
            [
                format!("look [{initial}] [given]"),
                "look [] [given]".to_string()
            ],
            "{initial}"
        );
    }
}

/// A child with a loop of its own hands the knowledge of an earlier decision on
/// to the recipes that it starts.
#[test]
fn a_child_with_its_own_loop_passes_on_which_values_are_old() {
    let host = Host::new();
    host.recipe(
        "check",
        r#"
name: check
context: {check_next: ""}
steps:
  - {id: see, command: 'echo "check [{{check_next}}] {{round}}" >> "$EVENTS"'}
  - {id: decide, condition: round == 'one', command: echo again, output: check_next}
"#,
    );
    host.recipe(
        "wrapper",
        r#"
name: wrapper
steps:
  - {id: first, command: 'true'}
  - {id: loop, command: 'true', return_to: {step: first, when: recipe_pass < 2}}
  - {id: inner, recipe: check}
"#,
    );
    let run = host.json(
        r#"
name: parent
recursion: {max_total_steps: 40}
steps:
  - {id: prepare, command: 'if [ {{recipe_pass}} = 1 ]; then echo one; else echo two; fi', output: round}
  - {id: check, recipe: wrapper, return_to: {step: prepare, when: "check_next == 'again'"}}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["check [] one", "check [] two"]);
}

/// A resume knows what an uninterrupted run knows of a name whose value is the
/// one that the target first saw: who wrote it, or that a return set it to null.
#[test]
fn a_resume_knows_who_wrote_a_value_that_did_not_change() {
    let limit = r#"{id: limit, command: 'if [ {{recipe_pass}} = 2 ] && [ -f "$FLAGS/limit" ]; then echo "You''ve hit your session limit" >&2; exit 1; fi'}"#;
    let kept = format!(
        r#"
name: kept
recovery: {{version: 1, persist: {{context: [topic], outputs: []}}}}
steps:
  - {{id: set, command: echo again, output: topic}}
  - {limit}
  - {{id: check, condition: recipe_pass == 1, command: echo again, output: topic, return_to: {{step: limit, when: recipe_pass < 2}}}}
  - {{id: end, command: 'echo "end [{{{{topic}}}}]" >> "$EVENTS"'}}
"#
    );
    let cleared = format!(
        r#"
name: cleared
context: {{mode: null}}
recovery: {{version: 1, persist: {{context: [mode], outputs: []}}}}
steps:
  - {limit}
  - {{id: child, recipe: child}}
  - {{id: back, command: 'true', return_to: {{step: limit, when: recipe_pass < 2}}}}
"#
    );
    for (recipe, first, second) in [
        (&kept, &[][..], &["end []"][..]),
        (&cleared, &["child []"], &["child [fast]"]),
    ] {
        let host = Host::new();
        host.recipe(
            "child",
            r#"
name: child
context: {mode: fast}
steps:
  - {id: see, command: 'echo "child [{{mode}}]" >> "$EVENTS"'}
  - {id: change, command: echo slow, output: mode}
"#,
        );
        let run = host.json(recipe);
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        assert_eq!(host.events(), [first, second].concat(), "uninterrupted");

        host.flag("limit", true);
        let run = host.attempt("a", recipe);
        assert_eq!(run.code, Some(1), "{}", run.stderr);
        assert_eq!(host.events(), first);
        host.flag("limit", false);
        let run = host.attempt("b", recipe);
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        assert_eq!(host.events(), second, "resumed");
    }
}

#[test]
fn the_runner_owns_the_name_of_the_pass_only_in_a_recipe_with_the_field() {
    let host = Host::new();
    host.recipe(
        "child",
        r#"
name: child
steps:
  - {id: c, command: 'echo "child {{recipe_pass}}" >> "$EVENTS"'}
  - {id: again, command: 'true', return_to: {step: c, when: recipe_pass < 3}}
"#,
    );
    let steps = r#"
  - {id: a, command: echo 7, output: recipe_pass}
  - {id: b, command: 'echo "parent {{recipe_pass}}" >> "$EVENTS"'}
  - {id: child, recipe: child}
  - id: c
    command: echo "parent {{recipe_pass}}" >> "$EVENTS"
"#;
    let run = host.json(&format!(
        "name: owns\ncontext: {{recipe_pass: 9}}\nsteps:{steps}    return_to: {{step: c0, when: 'false'}}\n"
    ).replace("steps:\n", "steps:\n  - {id: c0, command: 'true'}\n"));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["parent 1", "child 1", "child 2", "child 3", "parent 1"]
    );

    let run = host.json(&format!(
        "name: free\ncontext: {{recipe_pass: 9}}\nsteps:{steps}"
    ));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["parent 7", "child 1", "child 2", "child 3", "parent 7"]
    );
    assert_eq!(run.result()["context"]["recipe_pass"], 7);
}

#[test]
fn a_loop_that_does_not_stop_ends_at_the_total_step_limit() {
    let host = Host::new();
    let run = host.json(
        r#"
name: endless
recursion: {max_total_steps: 7}
steps:
  - {id: a, command: 'echo a >> "$EVENTS"'}
  - {id: b, command: 'echo b >> "$EVENTS"', return_to: {step: a, when: 'true'}}
"#,
    );
    assert_eq!(run.code, Some(1));
    assert_eq!(host.events(), ["a", "b", "a", "b", "a", "b", "a"]);
    let result = run.result();
    let last = result["step_results"].as_array().unwrap().last().unwrap();
    assert_eq!(last["error"], "Total step limit (7) exceeded");
}

#[test]
fn a_return_that_cannot_work_is_refused_when_the_recipe_loads() {
    let group = "parallel_group: g, ";
    for (target, on_a, on_b, reason) in [
        ("c", "", "", "later"),
        ("b", "", "", "itself"),
        ("nowhere", "", "", "unknown"),
        ("a", group, "", "parallel group"),
        ("a", "", group, "parallel group"),
    ] {
        let host = Host::new();
        let run = host.json(&format!(
            r#"
name: refused
steps:
  - {{id: a, {on_a}command: 'echo a >> "$EVENTS"'}}
  - {{id: b, {on_b}command: 'true', return_to: {{step: {target}, when: 'true'}}}}
  - {{id: c, command: 'true'}}
"#
        ));
        assert_eq!(run.code, Some(2), "{target}: {}", run.stderr);
        assert!(
            run.stderr.contains("Step 'b'") && run.stderr.contains(reason),
            "{target}: {}",
            run.stderr
        );
        assert!(host.events().is_empty());
    }
    for value in [
        "{step: a, when: 'true', max: 3}",
        "{step: a, when: 'true', then: a}",
        "{step: a}",
        "{when: 'true'}",
    ] {
        let host = Host::new();
        let run = host.json(&format!(
            "name: refused\nsteps:\n  - {{id: a, command: 'true'}}\n  - {{id: b, command: 'true', return_to: {value}}}\n"
        ));
        assert_eq!(run.code, Some(2), "{value}: {}", run.stderr);
    }
}

#[test]
fn an_extending_recipe_returns_to_an_inherited_step() {
    let host = Host::new();
    host.recipe(
        "base",
        "name: base\nsteps:\n  - {id: a, command: 'echo a >> \"$EVENTS\"'}\n",
    );
    let extending = |target: &str| {
        format!(
            "name: child\nextends: base\nsteps:\n  - {{id: b, command: 'echo b >> \"$EVENTS\"', return_to: {{step: {target}, when: recipe_pass < 2}}}}\n"
        )
    };
    let run = host.json(&extending("a"));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["a", "b", "a", "b"]);

    // An unknown target is known only once the base is read. No step runs.
    let run = host.json(&extending("nowhere"));
    assert_eq!(run.code, Some(1));
    assert!(host.events().is_empty());
    let result = run.result();
    assert_eq!(result["step_results"][0]["step_id"], "b");
    assert!(
        result["step_results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Step 'b'")
    );
}

#[test]
fn validate_only_checks_a_return_of_an_extending_recipe() {
    let host = Host::new();
    host.recipe("base", "name: base\nsteps:\n  - {id: a, command: 'true'}\n");
    let extending = |base: &str, target: &str| {
        format!(
            "name: child\nextends: {base}\nsteps:\n  - {{id: b, command: 'true', return_to: {{step: {target}, when: 'false'}}}}\n  - {{id: c, command: 'true'}}\n"
        )
    };
    let run = host.run(&extending("base", "a"), &["--validate-only"]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    for (base, target, reason) in [
        ("base", "c", "later step 'c'"),
        ("base", "nowhere", "unknown step 'nowhere'"),
        ("missing", "a", "Parent recipe 'missing' not found"),
    ] {
        let run = host.run(&extending(base, target), &["--validate-only"]);
        assert_eq!(run.code, Some(2), "{reason}: {}", run.stdout);
        assert!(run.stderr.contains(reason), "{reason}: {}", run.stderr);
        assert!(!run.stdout.contains("is valid"), "{}", run.stdout);
    }

    // The base holds the field, and the extending recipe repeats its target.
    host.recipe(
        "loop",
        "name: loop\nsteps:\n  - {id: a, command: 'true'}\n  - {id: b, command: 'true', return_to: {step: a, when: 'false'}}\n",
    );
    let run = host.run(
        "name: child\nextends: loop\nsteps:\n  - {id: a, command: 'true'}\n",
        &["--validate-only"],
    );
    assert_eq!(run.code, Some(2), "{}", run.stdout);
    assert!(run.stderr.contains("more than one step"), "{}", run.stderr);

    // Without the field, a base that is not found is no error here, as before.
    let run = host.run(
        "name: child\nextends: missing\nsteps:\n  - {id: a, command: 'true'}\n",
        &["--validate-only"],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
}

const HOOKS: &str = r#"
hooks:
  pre_step: echo pre >> "$EVENTS"
  post_step: echo post >> "$EVENTS"
  on_error: echo error >> "$EVENTS"
"#;

#[test]
fn a_recipe_without_the_field_runs_its_steps_and_hooks_as_before() {
    let host = Host::new();
    let run = host.json(&format!(
        r#"
name: plain
{HOOKS}
steps:
  - {{id: a, command: 'echo a >> "$EVENTS"; echo out', output: a}}
  - {{id: skipped, condition: a == 'other', command: 'echo never >> "$EVENTS"'}}
  - {{id: fails, command: 'echo fails >> "$EVENTS"; exit 1', continue_on_error: true}}
  - {{id: p, parallel_group: g, command: 'echo p >> "$EVENTS"'}}
  - {{id: z, command: 'echo z >> "$EVENTS"'}}
"#
    ));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "pre", "a", "post", "pre", "post", "pre", "fails", "error", "pre", "p", "post", "pre",
            "z", "post"
        ]
    );
    assert_eq!(run.result()["context"], json!({"a": "out"}));
    assert!(run.returns().is_empty());
}

#[test]
fn a_return_is_read_after_the_hooks_of_the_step() {
    let host = Host::new();
    let run = host.json(&format!(
        r#"
name: hooks
{HOOKS}
steps:
  - {{id: a, command: 'echo a >> "$EVENTS"'}}
  - id: b
    command: echo b >> "$EVENTS"; exit 1
    continue_on_error: true
    return_to: {{step: a, when: recipe_pass < 2}}
"#
    ));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let pass = ["pre", "a", "post", "pre", "b", "error"];
    assert_eq!(host.events(), pass.repeat(2));
}

#[test]
fn a_return_is_not_read_after_a_skipped_step_or_a_fatal_failure() {
    for (step, code) in [
        ("condition: 'false', command: 'true'", 0),
        ("command: exit 1", 1),
    ] {
        let host = Host::new();
        let run = host.json(&format!(
            r#"
name: unread
steps:
  - {{id: a, command: 'echo a >> "$EVENTS"'}}
  - {{id: b, {step}, return_to: {{step: a, when: 'true'}}}}
"#
        ));
        assert_eq!(run.code, Some(code), "{step}: {}", run.stderr);
        assert_eq!(host.events(), ["a"], "{step}");
    }
}

#[test]
fn a_when_that_cannot_be_read_fails_the_step() {
    for (more, code, last) in [
        ("", 1, vec![]),
        ("continue_on_error: true", 0, vec!["pre", "z", "post"]),
    ] {
        let host = Host::new();
        let run = host.json(&format!(
            r#"
name: unreadable
{HOOKS}
steps:
  - {{id: a, command: 'echo a >> "$EVENTS"'}}
  - id: b
    command: echo b >> "$EVENTS"
    return_to: {{step: a, when: "recipe_pass <"}}
    {more}
  - {{id: z, command: 'echo z >> "$EVENTS"'}}
"#
        ));
        assert_eq!(run.code, Some(code), "{}", run.stderr);
        let mut expected = vec!["pre", "a", "post", "pre", "b", "post"];
        expected.extend(last);
        assert_eq!(host.events(), expected);
        let failed = &run.result()["step_results"][1];
        assert_eq!(failed["status"], "failed");
        let error = failed["error"].as_str().unwrap();
        assert!(
            error.contains("'b'") && error.contains("return_to"),
            "{error}"
        );
    }
}

#[test]
fn a_dry_run_reports_the_field_and_returns_nowhere() {
    let recipe = r#"
name: dry
steps:
  - {id: a, command: 'echo a >> "$EVENTS"'}
  - {id: b, command: 'true', return_to: {step: a, when: recipe_pass < 5}}
"#;
    let host = Host::new();
    let run = host.run(recipe, &["--dry-run", "--output-format", "json"]);
    assert_eq!(run.steps(), ["a skipped", "b skipped"]);
    assert_eq!(
        run.result()["step_results"][1]["return_to"],
        json!({"step": "a", "when": "recipe_pass < 5"})
    );
    for args in ["--dry-run", "--explain"] {
        let run = host.run(recipe, &[args]);
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        assert_eq!(
            run.stdout
                .matches("returns to 'a' if recipe_pass < 5")
                .count(),
            1,
            "{args}: {}",
            run.stdout
        );
    }
    assert!(host.events().is_empty());
}

/// A recipe whose steps may all be reused. Pass 1 returns from `check` to
/// `work`; `test` meets a usage limit while the flag `limit` is set.
const RECOVERABLE: &str = r#"
name: recoverable
recovery:
  version: 1
  persist:
    context: [plan, made, reason]
    outputs: [plan, work, test, check, end]
steps:
  - id: plan
    command: echo "plan {{recipe_pass}} [{{reason}}]" >> "$EVENTS"; echo planned
    output: plan
    recovery: {replay: reuse}
  - id: work
    command: echo "work {{recipe_pass}} [{{reason}}]" >> "$EVENTS"; echo made {{recipe_pass}}
    output: made
    recovery: {replay: reuse}
  - id: test
    command: echo "test {{recipe_pass}} [{{made}}]" >> "$EVENTS"; if [ {{recipe_pass}} = 2 ] && [ -f "$FLAGS/limit" ]; then echo "You've hit your session limit" >&2; exit 1; fi
    recovery: {replay: reuse}
  - id: check
    command: echo "check {{recipe_pass}}" >> "$EVENTS"; echo reason {{recipe_pass}}
    output: reason
    recovery: {replay: reuse}
    return_to: {step: work, when: recipe_pass < 2}
  - id: end
    command: echo "end {{recipe_pass}} [{{reason}}]" >> "$EVENTS"
    recovery: {replay: reuse}
"#;

#[test]
fn a_reusable_step_of_the_first_pass_runs_again_in_the_second() {
    let host = Host::new();
    let run = host.attempt("a", RECOVERABLE);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "plan 1 []",
            "work 1 []",
            "test 1 [made 1]",
            "check 1",
            "work 2 [reason 1]",
            "test 2 [made 2]",
            "check 2",
            "end 2 [reason 2]"
        ]
    );
    // The store holds the latest pass alone.
    let tree = host.tree("a");
    let passes: Vec<_> = tree["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["result"]["step_id"].as_str().unwrap(),
                r["probe"]["inputs"]["recipe_pass"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        passes,
        [
            ("plan", 1),
            ("work", 2),
            ("test", 2),
            ("check", 2),
            ("end", 2)
        ]
    );
}

#[test]
fn a_resume_in_the_second_pass_keeps_what_that_pass_had_finished() {
    let host = Host::new();
    host.flag("limit", true);
    let run = host.attempt("a", RECOVERABLE);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(host.events().last().unwrap(), "test 2 [made 2]");
    host.flag("limit", false);

    let run = host.attempt("b", RECOVERABLE);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        ["test 2 [made 2]", "check 2", "end 2 [reason 2]"]
    );
    let result = run.result();
    assert_eq!(result["context"]["recipe_pass"], 2);
    let restored: Vec<_> = result["recovery"]["restored_steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["step_id"].as_str().unwrap())
        .collect();
    assert_eq!(restored, ["plan", "work"]);
}

#[test]
fn a_resume_makes_the_returns_to_two_steps_again() {
    let host = Host::new();
    let recipe = r#"
name: two
recovery: {version: 1, persist: {context: [x, y], outputs: [a, b, c, d]}}
steps:
  - id: a
    command: echo "a {{recipe_pass}} [{{x}}{{y}}]" >> "$EVENTS"
    recovery: {replay: reuse}
  - id: b
    command: echo "b {{recipe_pass}} [{{x}}{{y}}]" >> "$EVENTS"; echo b{{recipe_pass}}
    output: x
    recovery: {replay: reuse}
    return_to: {step: a, when: recipe_pass == 1}
  - id: c
    command: echo "c {{recipe_pass}} [{{x}}{{y}}]" >> "$EVENTS"
    recovery: {replay: reuse}
  - id: d
    command: echo "d {{recipe_pass}} [{{x}}{{y}}]" >> "$EVENTS"; if [ {{recipe_pass}} = 3 ] && [ -f "$FLAGS/limit" ]; then echo "You've hit your session limit" >&2; exit 1; fi; echo d{{recipe_pass}}
    output: y
    recovery: {replay: reuse}
    return_to: {step: c, when: recipe_pass == 2}
"#;
    host.flag("limit", true);
    let run = host.attempt("a", recipe);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "a 1 []",
            "b 1 []",
            "a 2 [b1]",
            "b 2 [b1]",
            "c 2 [b2]",
            "d 2 [b2]",
            "c 3 [b2d2]",
            "d 3 [b2d2]"
        ]
    );
    host.flag("limit", false);
    let run = host.attempt("b", recipe);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["d 3 [b2d2]"]);
}

#[test]
fn a_recipe_without_a_policy_returns_in_a_recoverable_run() {
    let host = Host::new();
    let run = host.attempt(
        "a",
        r#"
name: plain
steps:
  - {id: a, command: 'echo a >> "$EVENTS"'}
  - {id: b, command: 'true', return_to: {step: a, when: recipe_pass < 3}}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["a", "a", "a"]);
    assert!(host.tree("a").get("returns").is_none());
}

/// The recovery writer of a parent that does not know returns: it refuses their
/// operations and accepts every other one.
fn older_parent(socket: &std::path::Path) -> String {
    use std::io::{Read, Write};
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    let client = json!({"socket": socket, "token": "t", "prefix": "p", "generation": 0});
    let attachment = client.to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut length = [0; 4];
            stream.read_exact(&mut length).unwrap();
            let mut frame = vec![0; u32::from_be_bytes(length) as usize];
            stream.read_exact(&mut frame).unwrap();
            let request: Value = serde_json::from_slice(&frame).unwrap();
            let operation = &request["operation"];
            let reply = match operation["operation"].as_str().unwrap() {
                "go_back" | "returns" => json!({"value": null, "error": "rejected"}),
                "enter" | "attach" | "renew" => json!({"value": client, "error": null}),
                _ => json!({"value": null, "error": null}),
            };
            let reply = reply.to_string();
            stream
                .write_all(&(reply.len() as u32).to_be_bytes())
                .unwrap();
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });
    attachment
}

#[test]
fn a_parent_that_cannot_store_a_return_is_named_before_a_step_runs() {
    let host = Host::new();
    let attachment = older_parent(&host.root.join("s"));
    for policy in [
        "",
        "recovery: {version: 1, persist: {context: [], outputs: []}}\n",
    ] {
        let run = |field: &str| {
            host.run_beneath(
                &format!(
                    "name: nested\n{policy}steps:\n  - {{id: a, command: 'echo a >> \"$EVENTS\"'}}\n  - {{id: b, command: 'echo b >> \"$EVENTS\"'{field}}}\n"
                ),
                &["--output-format", "json"],
                Some(&attachment),
            )
        };
        let refused = run(", return_to: {step: a, when: recipe_pass < 2}");
        assert_eq!(refused.code, Some(1), "{}", refused.stderr);
        assert!(host.events().is_empty());
        let error = refused.result()["step_results"][0]["error"].to_string();
        assert!(error.contains("return_to"), "{error}");
        assert!(error.contains("older version"), "{error}");

        let without = run("");
        assert_eq!(without.code, Some(0), "{}", without.stderr);
        assert_eq!(host.events(), ["a", "b"]);
    }
}

#[test]
fn a_changed_recipe_starts_from_its_first_pass() {
    let host = Host::new();
    host.flag("limit", true);
    host.attempt("a", RECOVERABLE);
    host.events();
    host.flag("limit", false);
    let changed = RECOVERABLE.replace("recipe_pass < 2}", "recipe_pass < 1}");
    let run = host.attempt("b", &changed);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        host.events(),
        [
            "work 1 []",
            "test 1 [made 1]",
            "check 1",
            "end 1 [reason 1]"
        ]
    );
    assert!(run.stderr.contains("recipe changed"), "{}", run.stderr);
}

#[test]
fn an_output_that_may_not_be_saved_is_left_out_of_the_store_with_a_warning() {
    let host = Host::new();
    host.flag("limit", true);
    let recipe = RECOVERABLE.replace("[plan, made, reason]", "[plan, made]");
    let run = host.attempt("a", &recipe);
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr
            .lines()
            .any(|l| l.contains("'check'") && l.contains("'reason'")),
        "{}",
        run.stderr
    );
    assert!(!host.tree("a")["returns"].to_string().contains("reason 1"));
}

#[test]
fn a_resume_forgets_a_kept_output_when_its_step_is_skipped() {
    let host = Host::new();
    host.flag("limit", true);
    let recipe = RECOVERABLE.replace(
        "  - id: check\n",
        "  - id: check\n    condition: recipe_pass == 1\n",
    );
    host.attempt("a", &recipe);
    host.events();
    host.flag("limit", false);
    let run = host.attempt("b", &recipe);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["test 2 [made 2]", "end 2 []"]);
}

#[test]
fn a_child_without_the_field_reuses_its_steps_in_a_later_pass_of_its_parent() {
    let host = Host::new();
    host.recipe(
        "child",
        r#"
name: child
recovery: {version: 1, persist: {context: [one], outputs: [one, two]}}
steps:
  - id: one
    command: echo "one {{recipe_pass}}" >> "$EVENTS"; echo x
    output: one
    recovery: {replay: reuse}
  - id: two
    command: echo "two {{recipe_pass}}" >> "$EVENTS"; if [ {{recipe_pass}} = 2 ] && [ -f "$FLAGS/limit" ]; then echo "You've hit your session limit" >&2; exit 1; fi
    recovery: {replay: reuse}
"#,
    );
    let parent = r#"
name: parent
recovery: {version: 1, persist: {context: [one], outputs: []}}
steps:
  - {id: child, recipe: child}
  - {id: back, command: 'true', return_to: {step: child, when: recipe_pass < 2}}
"#;
    host.flag("limit", true);
    let run = host.attempt("a", parent);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(host.events(), ["one 1", "two 1", "one 2", "two 2"]);
    host.flag("limit", false);
    let run = host.attempt("b", parent);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["two 2"]);
}

#[test]
fn a_return_in_the_parent_forgets_the_passes_of_its_child() {
    let host = Host::new();
    host.recipe(
        "child",
        r#"
name: child
recovery: {version: 1, persist: {context: [], outputs: []}}
steps:
  - {id: c, command: 'echo "child {{recipe_pass}}" >> "$EVENTS"'}
  - {id: again, command: 'true', return_to: {step: c, when: recipe_pass < 2}}
"#,
    );
    let run = host.attempt(
        "a",
        r#"
name: parent
recovery: {version: 1, persist: {context: [], outputs: []}}
steps:
  - {id: child, recipe: child}
  - {id: back, command: 'true', return_to: {step: child, when: recipe_pass < 2}}
"#,
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["child 1", "child 2", "child 1", "child 2"]);
}

#[test]
fn a_run_without_a_return_stores_what_it_stored_before() {
    let host = Host::new();
    let recipe = "name: plain\nrecovery: {version: 1, persist: {context: [], outputs: [a]}}\nsteps:\n  - {id: a, command: 'echo a >> \"$EVENTS\"', recovery: {replay: reuse}}\n  - {id: b, command: 'if [ -f \"$FLAGS/limit\" ]; then echo \"You''ve hit your session limit\" >&2; exit 1; fi'}\n";
    host.flag("limit", true);
    host.attempt("a", recipe);
    // The shape that earlier builds wrote, which this build reads.
    let tree = host.tree("a");
    let mut keys: Vec<_> = tree.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "blockages",
            "generation",
            "identity",
            "outcome",
            "records",
            "report",
            "repositories",
            "revision",
            "run_id",
            "schema_version",
            "sequence"
        ]
    );
    assert_eq!(tree["records"][0]["probe"]["inputs"], json!({}));
    host.flag("limit", false);
    let run = host.attempt("b", recipe);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(host.events(), ["a"]);
}

/// Checkpoints have no option on the command line, so this uses the library.
#[test]
fn a_checkpoint_after_a_return_leaves_out_the_steps_that_run_again() {
    let host = Host::new();
    let name = format!("return-{}", uuid::Uuid::new_v4());
    let events = host.root.join("events");
    let recipe = RecipeParser::new()
        .parse(&format!(
            r#"
name: {name}
steps:
  - {{id: a, command: 'echo "a {{{{recipe_pass}}}}" >> {events}'}}
  - {{id: b, command: 'echo "b {{{{recipe_pass}}}}" >> {events}; test "{{{{recipe_pass}}}}" = 1 -o -f {flag}'}}
  - {{id: c, command: 'echo "c {{{{recipe_pass}}}}" >> {events}', return_to: {{step: b, when: recipe_pass < 2}}}}
"#,
            events = events.display(),
            flag = host.root.join("go").display(),
        ))
        .unwrap();
    let runner = || {
        RecipeRunner::new(CLISubprocessAdapter::new())
            .with_working_dir(host.root.to_str().unwrap())
            .with_checkpoints(true)
    };
    let path = std::env::temp_dir().join(format!(
        "amplihack-checkpoint-{name}-{}.json",
        std::process::id()
    ));
    let first = runner().execute(&recipe, None);
    let checkpoint = RecipeCheckpoint::load(&path);
    let _ = std::fs::remove_file(&path);
    let checkpoint = checkpoint.unwrap();
    assert!(!first.success);
    assert_eq!(host.events(), ["a 1", "b 1", "c 1", "b 2"]);
    assert_eq!(checkpoint.completed_steps, ["a"]);
    assert_eq!(checkpoint.context["recipe_pass"], 2);

    host.flag("go", true);
    let second = runner()
        .with_resume_from(&checkpoint)
        .execute(&recipe, Some(checkpoint.context.clone()));
    let _ = std::fs::remove_file(&path);
    assert!(second.success);
    assert_eq!(host.events(), ["b 2", "c 2"]);
}

/// A resume from a checkpoint skips steps of an earlier pass. A return after it
/// still knows what they wrote, so the run goes on as one without an interruption.
#[test]
fn a_return_after_a_checkpoint_clears_what_a_child_exported_before_it() {
    // Interrupted in the first pass, and after a return.
    for (stops_in, before) in [
        (1, vec!["1 fresh-1 used"]),
        (2, vec!["1 fresh-1 used", "2  "]),
    ] {
        let host = Host::new();
        let name = format!("return-{}", uuid::Uuid::new_v4());
        host.recipe(
            "child",
            r#"
name: child
context: {mode: fresh}
steps:
  - {id: s, command: 'echo "{{mode}}-{{recipe_pass}}"', output: exported}
  - {id: t, command: 'echo used', output: mode}
"#,
        );
        let recipe = RecipeParser::new()
            .parse(&format!(
                r#"
name: {name}
steps:
  - {{id: a, type: recipe, recipe: child, condition: recipe_pass != 2}}
  - {{id: b, command: 'echo "{{{{recipe_pass}}}} {{{{exported}}}} {{{{mode}}}}" >> {events}; test "{{{{recipe_pass}}}}" != {stops_in} -o -f {flag}'}}
  - {{id: c, command: 'true', return_to: {{step: a, when: recipe_pass < 3}}}}
"#,
                events = host.root.join("events").display(),
                flag = host.root.join("go").display(),
            ))
            .unwrap();
        let runner = || {
            RecipeRunner::new(CLISubprocessAdapter::new())
                .with_working_dir(host.root.to_str().unwrap())
                .with_recipe_search_dirs(vec![host.root.join("work")])
                .with_checkpoints(true)
        };
        let path = std::env::temp_dir().join(format!(
            "amplihack-checkpoint-{name}-{}.json",
            std::process::id()
        ));
        let first = runner().execute(&recipe, None);
        let checkpoint = RecipeCheckpoint::load(&path);
        let _ = std::fs::remove_file(&path);
        let checkpoint = checkpoint.unwrap();
        assert!(!first.success);
        assert_eq!(host.events(), before);
        assert_eq!(checkpoint.completed_steps, ["a"]);

        host.flag("go", true);
        let second = runner()
            .with_resume_from(&checkpoint)
            .execute(&recipe, Some(checkpoint.context.clone()));
        let _ = std::fs::remove_file(&path);
        assert!(second.success);
        let mut after = vec![*before.last().unwrap()];
        after.extend(["2  ", "3 fresh-3 used"].iter().skip(stops_in - 1));
        assert_eq!(host.events(), after);
    }
}
