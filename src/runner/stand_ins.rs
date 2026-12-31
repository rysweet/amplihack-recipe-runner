//! The entries of an agent step, and the turns they take.
//!
//! Entry 0 is the step's own configuration and entry `n` is its `n`th stand-in.
//! An entry gives the step to the next one only when its turn failed on a usage
//! or rate limit. Each entry is a fresh launch with the same prompt and inputs.

use super::{RecipeRunner, ResolvedLaunch};
use crate::adapters::{Adapter, AgentLaunch, USAGE_LIMIT_WAIT_ENV, limit_reason};
use crate::context::RecipeContext;
use crate::models::{
    AgentTurn, LaunchField, check_agent_binary, check_launch_value, diagnostic_identifier,
};
use serde_json::Value;

/// Resolve a step's `stand_ins`. A key left out takes the value in `step`.
///
/// Text written in the recipe is rendered once. A list that arrives as text was
/// rendered as a whole, so its strings are not rendered again: substituted text
/// never becomes another expression. No message echoes a value.
pub(super) fn resolve(
    raw: Option<&Value>,
    ctx: &RecipeContext,
    step: &AgentTurn,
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
            ..step.clone()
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
    /// Launch an agent for a step, and its stand-ins after a limit.
    ///
    /// Starts with the entry of the last turn in `turns`, so that a repair of
    /// an answer goes to the entry that gave it. Adds one turn per launch.
    ///
    /// The launcher's usage wait is off on every turn that another entry can
    /// follow, so that a spent allowance comes back as a failure. The last
    /// entry, and a step without stand-ins, keep the usual wait.
    pub(super) fn run_agent(
        &self,
        resolved: &ResolvedLaunch,
        mut launch: AgentLaunch,
        turns: &mut Vec<AgentTurn>,
    ) -> anyhow::Result<String> {
        let last = resolved.stand_ins.len();
        let mut entry = turns.last().map_or(0, |turn| turn.entry);
        let mut reason = None;
        loop {
            let chosen = match entry {
                0 => &resolved.step,
                n => &resolved.stand_ins[n - 1],
            };
            launch.agent_binary.clone_from(&chosen.agent_binary);
            launch.model.clone_from(&chosen.model);
            launch.effort.clone_from(&chosen.effort);
            launch.env.clone_from(&resolved.env);
            if entry < last {
                launch
                    .env
                    .insert(USAGE_LIMIT_WAIT_ENV.to_string(), "0".to_string());
            }

            let mut turn = AgentTurn {
                reason,
                ..chosen.clone()
            };
            if turn.agent_binary.is_none() {
                turn.agent_binary = self.adapter.agent_binary().map(str::to_string);
            }
            if let Some(reason) = reason {
                eprintln!(
                    "  Step '{}': {reason}; stand-in {entry} of {last} takes the step \
                     (program {}, model {})",
                    diagnostic_identifier(&launch.step_id),
                    turn.agent_binary.as_deref().unwrap_or("of the run"),
                    turn.model.as_deref().unwrap_or("not set"),
                );
            }
            self.listener.on_agent_turn(&launch.step_id, &turn);
            turns.push(turn);

            let error = match self.adapter.execute_agent_launch(&launch) {
                Ok(output) => return Ok(output),
                Err(error) => error,
            };
            self.terminal.observe(&error);
            reason = limit_reason(&error);
            if entry == last || reason.is_none() || self.terminal.is_terminal() {
                return Err(error);
            }
            entry += 1;
        }
    }
}
