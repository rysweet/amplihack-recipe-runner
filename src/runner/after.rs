//! The command of one step that runs after it (`after`).
//!
//! It runs inside the step, once the output is stored and before the recipe's
//! `post_step` or `on_error`, as a hook runs but under the step's `timeout`. It
//! is told how the step ended, and it never changes the result of the step.

use super::{
    DiagnosticArtifact, bash_env, record_bash_diagnostic, record_bash_stderr,
    terminal::TerminalState,
};
use crate::adapters::{Adapter, Ending, STEP_ID_ENV, ending, step_id_fits_env, stop_signalled};
use crate::context::RecipeContext;
use crate::models::{AgentTurn, Step, StepResult, StepStatus, StepType, diagnostic_identifier};
use anyhow::Context;
use log::{info, warn};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Mutex;

const OUTCOME_ENV: &str = "AMPLIHACK_STEP_OUTCOME";
const EXIT_STATUS_ENV: &str = "AMPLIHACK_STEP_EXIT_STATUS";
const AGENT_BINARY_ENV: &str = "AMPLIHACK_STEP_AGENT_BINARY";
const MODEL_ENV: &str = "AMPLIHACK_STEP_MODEL";
const OUTPUT_FILE_ENV: &str = "AMPLIHACK_STEP_OUTPUT_FILE";

/// What a step that was started has run so far.
#[derive(Default)]
pub(super) struct Ran {
    /// Every agent launch of the step, in order.
    pub(super) turns: Vec<AgentTurn>,
    /// How the last process of the step ended. A recipe step has none.
    pub(super) process: Ending,
}

/// What the command needs from the runner. The worker of a parallel bash step
/// has these, but not the runner itself.
pub(super) struct After<'a, A> {
    pub(super) adapter: &'a A,
    pub(super) working_dir: &'a str,
    pub(super) program: Option<&'a str>,
    pub(super) terminal: &'a TerminalState,
    pub(super) diagnostics: &'a Mutex<Vec<DiagnosticArtifact>>,
}

impl<A: Adapter> After<'_, A> {
    /// Run the command of a step that was started and has ended with `result`.
    /// `ctx` holds the step's output.
    pub(super) fn run(&self, step: &Step, ctx: &RecipeContext, ran: &Ran, result: &mut StepResult) {
        let Some(command) = &step.after else {
            return;
        };
        if self.terminal.is_terminal() || stop_signalled() {
            return;
        }
        let id = diagnostic_identifier(&step.id);
        info!("Running after for step '{id}'");
        let Err(error) = self.execute(command, step, ctx, ran, result) else {
            return;
        };
        record_bash_diagnostic(self.diagnostics, &step.id, &error);
        record_bash_stderr(self.diagnostics, &step.id, &error);
        self.terminal.observe(&error);
        result.after_failed = true;
        // Once the command ran, the text of the error can hold what it printed, so
        // only the ending is told here, and the files recorded above hold what it
        // printed. `BashFailure` always has a known ending. An
        // unknown one comes from the runner, before any process of the command:
        // the text is then the cause, and nothing else tells it.
        let reason = match ending(&error) {
            Ending::Exited(status) => format!("exit status {status}"),
            Ending::Signalled => "ended by a signal".to_string(),
            // A command that itself exits with 124 has this ending too.
            Ending::TimedOut => format!(
                "exit status 124, from its limit of {} s or from the command itself",
                step.timeout.unwrap_or_default()
            ),
            Ending::Unknown => format!("it could not be run: {error:#}"),
        };
        warn!("after failed for step '{id}': {reason}");
    }

    fn execute(
        &self,
        command: &str,
        step: &Step,
        ctx: &RecipeContext,
        ran: &Ran,
        result: &StepResult,
    ) -> anyhow::Result<()> {
        // Private (0600), and removed when this function returns.
        let mut file = tempfile::Builder::new()
            .prefix("recipe-step-output-")
            .tempfile_in(std::path::absolute(std::env::temp_dir())?)
            .context("Failed to create the output file")?;
        file.write_all(result.output.as_bytes())
            .and_then(|()| file.flush())
            .context("Failed to write the output file")?;
        let path = file.path().to_str().context("path is not UTF-8")?;

        let mut env = bash_env(ctx, self.program);
        let absent = tell(&mut env, step, ran, result, path);
        // A variable of the runner's parent reaches a bash step, and leaving a
        // name out of `env` does not take it away.
        let script = format!("unset {}\n{}", absent.join(" "), ctx.render_shell(command));
        self.adapter
            .execute_bash_step(&script, self.working_dir, step.timeout, &env)?;
        Ok(())
    }
}

/// Put what the command is told into `env`. Returns the names that do not
/// apply; a context variable of such a name is taken out.
fn tell(
    env: &mut HashMap<String, String>,
    step: &Step,
    ran: &Ran,
    result: &StepResult,
    output_file: &str,
) -> Vec<&'static str> {
    let failed = result.status == StepStatus::Failed;
    // An answer is kept only from a process that succeeded, even when a later
    // repair of it failed.
    let process = if !failed && step.effective_type() != StepType::Recipe {
        Ending::Exited(0)
    } else {
        ran.process
    };
    let outcome = match (failed, process) {
        (false, _) => "succeeded",
        (true, Ending::TimedOut) => "timed_out",
        (true, _) => "failed",
    };
    let status = match process {
        Ending::Exited(status) => Some(status.to_string()),
        _ => None,
    };
    // The result names the turn whose answer was kept, or the last one.
    let launched = !ran.turns.is_empty();
    let told = [
        (
            STEP_ID_ENV,
            step_id_fits_env(&step.id).then(|| step.id.clone()),
        ),
        (OUTCOME_ENV, Some(outcome.to_string())),
        (EXIT_STATUS_ENV, status),
        (
            AGENT_BINARY_ENV,
            result.agent_binary.clone().filter(|_| launched),
        ),
        (MODEL_ENV, result.model.clone().filter(|_| launched)),
        (OUTPUT_FILE_ENV, Some(output_file.to_string())),
    ];
    let mut absent = Vec::new();
    for (name, value) in told {
        match value {
            Some(value) => {
                env.insert(name.to_string(), value);
            }
            None => {
                env.remove(name);
                absent.push(name);
            }
        }
    }
    absent
}

/// Say in the log of a dry run that the command would run.
pub(super) fn dry_run(step: &Step) {
    if step.after.is_some() {
        info!(
            "DRY RUN: would run after for step '{}'",
            diagnostic_identifier(&step.id)
        );
    }
}
