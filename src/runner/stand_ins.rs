//! The entries of an agent step, and the turns they take.
//!
//! Entry 0 is the step's own configuration and entry `n` is its `n`th stand-in.
//! An entry gives the step to the next one only when its launch was turned away:
//! the launcher reported so, or the failure holds a limit sentence. Each entry
//! is a fresh launch with the same prompt and inputs.

use super::{RecipeRunner, ResolvedLaunch, after::Ran};
use crate::adapters::{
    Adapter, AgentLaunch, Ending, OVERFLOW_ENV, OVERFLOW_OFF, TurnedAway, USAGE_LIMIT_WAIT_ENV,
    ending, turned_away,
};
use crate::context::RecipeContext;
use crate::models::{
    AgentTurn, LaunchField, check_agent_binary, check_launch_value, diagnostic_identifier,
};
use serde_json::Value;

/// Say on standard error who takes the step, why, and what was read.
fn log_hand_over(step_id: &str, why: &TurnedAway, turn: &AgentTurn, last: usize) {
    let mut reason = why.reason.clone();
    for (name, value) in [("kind", &why.kind), ("reset", &why.reset)] {
        if let Some(value) = value {
            reason.push_str(&format!(" {name}={value}"));
        }
    }
    eprintln!(
        "  Step '{}': {}, read from {}; stand-in {} of {last} takes the step \
         (program {}, model {})",
        diagnostic_identifier(step_id),
        diagnostic_identifier(&reason),
        why.read_from,
        turn.entry,
        turn.agent_binary.as_deref().unwrap_or("of the run"),
        turn.model.as_deref().unwrap_or("not set"),
    );
}

/// Resolve a step's `stand_ins`. A key left out takes the value in `step`,
/// except in an entry that names another program than the step's: a model or an
/// effort of one program may mean nothing to another, so such an entry has only
/// what it names. `run_program` is the program of a step that has none.
///
/// Text written in the recipe is rendered once. A list that arrives as text was
/// rendered as a whole, so its strings are not rendered again: substituted text
/// never becomes another expression. No message echoes a value.
pub(super) fn resolve(
    raw: Option<&Value>,
    ctx: &RecipeContext,
    step: &AgentTurn,
    run_program: Option<&str>,
) -> Result<Vec<AgentTurn>, String> {
    let not_a_list = || "'stand_ins' is not a list of maps".to_string();
    let (entries, written_in_recipe) = match raw {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(entries)) => (entries.clone(), true),
        Some(Value::String(text)) => {
            let rendered = ctx.render(text);
            if rendered.trim().is_empty() {
                return Ok(Vec::new());
            }
            let entries = serde_json::from_str(&rendered).map_err(|_| not_a_list())?;
            (entries, false)
        }
        Some(_) => return Err(not_a_list()),
    };
    let resolve_entry = |(index, entry): (usize, &Value)| {
        let entry = entry.as_object().ok_or_else(not_a_list)?;
        let mut turn = AgentTurn {
            entry: index + 1,
            ..Default::default()
        };
        for (key, value) in entry {
            let text = match value {
                Value::Null => String::new(),
                Value::String(text) if written_in_recipe => ctx.render(text),
                Value::String(text) => text.clone(),
                _ => return Err("a value is not text".to_string()),
            };
            let text = text.trim();
            let (field, checked) = match key.as_str() {
                "agent_binary" => (&mut turn.agent_binary, check_agent_binary(text)),
                "model" => (
                    &mut turn.model,
                    check_launch_value(LaunchField::Model, text),
                ),
                "effort" => (
                    &mut turn.effort,
                    check_launch_value(LaunchField::Effort, text),
                ),
                _ => return Err("a key is not agent_binary, model or effort".to_string()),
            };
            if !text.is_empty() {
                checked?;
                *field = Some(text.to_string());
            }
        }
        let program = step.agent_binary.as_deref().or(run_program);
        if turn.agent_binary.is_none() || turn.agent_binary.as_deref() == program {
            turn.model = turn.model.or_else(|| step.model.clone());
            turn.effort = turn.effort.or_else(|| step.effort.clone());
        }
        turn.agent_binary = turn.agent_binary.or_else(|| step.agent_binary.clone());
        Ok(turn)
    };
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            resolve_entry((index, entry))
                .map_err(|reason| format!("stand_ins entry {}: {reason}", index + 1))
        })
        .collect()
}

impl<A: Adapter> RecipeRunner<A> {
    /// Launch an agent for a step, and its stand-ins when it is turned away.
    ///
    /// Starts with the entry of the last turn in `ran`, so that a repair of
    /// an answer goes to the entry that gave it. Adds one turn per launch and
    /// notes how the last one ended.
    ///
    /// The launcher's usage wait and the short retries of a rate limit are off
    /// on every turn that another entry can follow, so that a limit comes back
    /// at once as a failure. The last entry, and a step without stand-ins, keep
    /// both. A step that names its program or its stand-ins is never moved to
    /// another program by the launcher.
    pub(super) fn run_agent(
        &self,
        resolved: &ResolvedLaunch,
        mut launch: AgentLaunch,
        ran: &mut Ran,
    ) -> anyhow::Result<String> {
        let last = resolved.stand_ins.len();
        let mut entry = ran.turns.last().map_or(0, |turn| turn.entry);
        let mut why: Option<TurnedAway> = None;
        loop {
            let chosen = match entry {
                0 => &resolved.step,
                n => &resolved.stand_ins[n - 1],
            };
            launch.agent_binary.clone_from(&chosen.agent_binary);
            launch.model.clone_from(&chosen.model);
            launch.effort.clone_from(&chosen.effort);
            launch.env.clone_from(&resolved.env);
            if resolved.names_program || last > 0 {
                launch
                    .env
                    .insert(OVERFLOW_ENV.to_string(), OVERFLOW_OFF.to_string());
            }
            launch.can_hand_over = entry < last;
            if launch.can_hand_over {
                launch
                    .env
                    .insert(USAGE_LIMIT_WAIT_ENV.to_string(), "0".to_string());
            }

            let mut turn = chosen.clone();
            if turn.agent_binary.is_none() {
                turn.agent_binary = self.adapter.agent_binary().map(str::to_string);
            }
            if let Some(why) = why {
                log_hand_over(&launch.step_id, &why, &turn, last);
                turn.reason = Some(why.reason);
                turn.kind = why.kind;
                turn.reset = why.reset;
            }
            self.listener.on_agent_turn(&launch.step_id, &turn);
            ran.turns.push(turn);

            let error = match self.adapter.execute_agent_launch(&launch) {
                Ok(output) => {
                    ran.process = Ending::Exited(0);
                    return Ok(output);
                }
                Err(error) => error,
            };
            ran.process = ending(&error);
            self.terminal.observe(&error);
            why = turned_away(&error);
            if entry == last || why.is_none() || self.terminal.is_terminal() {
                return Err(error);
            }
            #[cfg(unix)]
            if let Err(fault) = self.clear_reported_limit(&launch.step_id) {
                // The limit ended the entry: keep its text and log location.
                return Err(error.context(fault.to_string()));
            }
            entry += 1;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Limited;

    impl Adapter for Limited {
        fn execute_agent_step(
            &self,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
            _: Option<&str>,
            _: &str,
            _: Option<&str>,
            _: Option<u64>,
            _: &std::collections::HashMap<String, String>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("You've hit your session limit\n--- stderr-log: kept.log")
        }
        fn execute_bash_step(
            &self,
            _: &str,
            _: &str,
            _: Option<u64>,
            _: &std::collections::HashMap<String, String>,
        ) -> anyhow::Result<String> {
            unreachable!("the test runs an agent step")
        }
        fn is_available(&self) -> bool {
            true
        }
        fn name(&self) -> &str {
            "limited"
        }
    }

    #[test]
    fn a_limit_that_cannot_be_cleared_ends_the_step_and_keeps_its_failure() {
        let mut runner = RecipeRunner::new(Limited);
        runner.recovery = Some(
            serde_json::from_value(serde_json::json!({
                "socket": "/no/such/writer", "token": "t", "prefix": "", "generation": 0
            }))
            .unwrap(),
        );
        let resolved = ResolvedLaunch {
            stand_ins: vec![AgentTurn {
                entry: 1,
                ..Default::default()
            }],
            ..Default::default()
        };
        let launch = resolved.agent_launch("review", "hi".into(), ".", None);
        let mut ran = Ran::default();
        let error = runner.run_agent(&resolved, launch, &mut ran).unwrap_err();
        let text = format!("{error:#}");
        assert_eq!(ran.turns.len(), 1);
        assert!(text.contains("durable recovery failed"), "{text}");
        assert!(text.contains("You've hit your session limit"), "{text}");
        assert!(text.contains("stderr-log: kept.log"), "{text}");
    }
}
