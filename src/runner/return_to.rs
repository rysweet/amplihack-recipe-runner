//! Going back to an earlier step of the same recipe (`return_to`).
//!
//! [`Returns`] knows which step wrote which name, so that a return can set the
//! outputs of the steps that run again to null. For a recipe with durable
//! recovery it also describes the returns in force, so that a resumed run can
//! make them again.

use crate::context::{PASS_VARIABLE, RecipeContext};
use crate::models::{
    Recipe, ReturnTo, Step, StepExecutionError, StepResult, StepStatus, StepType,
    diagnostic_identifier,
};
use crate::recovery::model::{StoredReturn, StoredReturns};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Check every `return_to` of a recipe before a step starts.
///
/// The target may be inherited, so a recipe that still has an `extends` is
/// checked in full once that is resolved.
pub(crate) fn validate_returns(recipe: &Recipe) -> Result<(), StepExecutionError> {
    for (index, step) in recipe.steps.iter().enumerate() {
        let Some(return_to) = &step.return_to else {
            continue;
        };
        let target = diagnostic_identifier(&return_to.step);
        let found: Vec<usize> = recipe
            .steps
            .iter()
            .enumerate()
            .filter(|(_, other)| other.id == return_to.step)
            .map(|(found, _)| found)
            .collect();
        let reason = if step.parallel_group.is_some() {
            "return_to is not allowed on a step in a parallel group".to_string()
        } else if recipe.extends.is_some() {
            continue;
        } else {
            match found[..] {
                [] => format!("return_to names the unknown step '{target}'"),
                [found] if found == index => "return_to names the step itself".to_string(),
                [found] if found > index => {
                    format!("return_to names the later step '{target}'; name an earlier one")
                }
                [found] if recipe.steps[found].parallel_group.is_some() => {
                    format!("return_to names step '{target}', which is in a parallel group")
                }
                [_] => continue,
                _ => format!("return_to names '{target}', which is the id of more than one step"),
            }
        };
        return Err(StepExecutionError {
            step_id: step.id.clone(),
            message: format!("Step '{}': {reason}", diagnostic_identifier(&step.id)),
        });
    }
    Ok(())
}

/// Where the run goes on after `step`, when that is not the next step.
///
/// Only a step that ran is asked: it completed, or failed without ending the
/// run. The error says why `when` could not be read.
pub(super) fn wanted<'a>(
    step: &'a Step,
    result: &StepResult,
    ctx: &RecipeContext,
) -> Result<Option<&'a ReturnTo>, String> {
    let Some(return_to) = &step.return_to else {
        return Ok(None);
    };
    let ran = match result.status {
        StepStatus::Completed | StepStatus::Degraded => true,
        StepStatus::Failed => step.is_nonfatal(),
        _ => false,
    };
    if !ran {
        return Ok(None);
    }
    match ctx.evaluate(&return_to.when) {
        Ok(holds) => Ok(holds.then_some(return_to)),
        Err(error) => Err(format!(
            "Step '{}': return_to condition error: {error}",
            diagnostic_identifier(&step.id)
        )),
    }
}

/// The names that hold the output of `step`: its `output`, and which entry
/// answered when the step has stand-ins.
fn output_names(step: &Step, ctx: &RecipeContext) -> Vec<String> {
    let Some(output) = &step.output else {
        return Vec::new();
    };
    let answered_by = format!("{output}_answered_by");
    let has_entry = ctx
        .data()
        .get(&answered_by)
        .is_some_and(super::is_answering_entry);
    let mut names = vec![output.clone()];
    names.extend(has_entry.then_some(answered_by));
    names
}

/// The passes of one run of a recipe that has a step with `return_to`.
pub(super) struct Returns<'a> {
    recipe: &'a Recipe,
    /// The step that last wrote each name.
    writers: HashMap<String, usize>,
    /// The names that [`Self::starts`] marked for the running step.
    marked: Vec<String>,
    /// The run has just gone back, so it does not come to the step anew.
    went_back: bool,
    /// The context in which the run came to each target. Kept only for a
    /// recipe whose returns are stored.
    arrivals: HashMap<usize, HashMap<String, Value>>,
    /// The returns that a resume makes again. An entry whose step the run has
    /// not reached yet comes from the interrupted run.
    stored: Option<StoredReturns>,
}

impl<'a> Returns<'a> {
    /// `None` for a recipe without the field.
    pub(super) fn new(recipe: &'a Recipe) -> Option<Self> {
        recipe
            .steps
            .iter()
            .any(|step| step.return_to.is_some())
            .then(|| Self {
                recipe,
                writers: HashMap::new(),
                marked: Vec::new(),
                went_back: false,
                arrivals: HashMap::new(),
                stored: None,
            })
    }

    /// Store the returns of this run, and make those of `interrupted` again.
    /// Returns `false` when they belong to another definition of the recipe.
    #[cfg(unix)]
    pub(super) fn store(&mut self, interrupted: Option<StoredReturns>) -> anyhow::Result<bool> {
        let definition = crate::recovery::model::fingerprint(self.recipe)?;
        let fits = interrupted
            .as_ref()
            .is_none_or(|stored| stored.definition == definition);
        self.stored = Some(
            interrupted
                .filter(|_| fits)
                .unwrap_or_else(|| StoredReturns {
                    definition,
                    returns: Vec::new(),
                }),
        );
        Ok(fits)
    }

    pub(super) fn stored(&self) -> Option<&StoredReturns> {
        self.stored.as_ref()
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.recipe.steps.iter().position(|step| step.id == id)
    }

    /// What a checkpoint says of the names: the step that wrote each, or none
    /// when a return set it to null.
    pub(super) fn written_by(&self, ctx: &RecipeContext) -> BTreeMap<String, Option<String>> {
        let cleared = ctx.cleared().iter().map(|name| (name.clone(), None));
        let written = self.writers.iter().map(|(name, writer)| {
            let step = self.recipe.steps[*writer].id.clone();
            (name.clone(), Some(step))
        });
        cleared.chain(written).collect()
    }

    /// Take over what a checkpoint says of the names.
    pub(super) fn resume(
        &mut self,
        written_by: &BTreeMap<String, Option<String>>,
        ctx: &mut RecipeContext,
    ) {
        for (name, step) in written_by {
            match step {
                Some(step) => {
                    if let Some(writer) = self.position(step) {
                        self.writers.insert(name.clone(), writer);
                    }
                }
                None if ctx.data().get(name) == Some(&Value::Null) => ctx.clear(name),
                None => {}
            }
        }
    }

    /// The run comes to the step at `index`.
    pub(super) fn arrive(&mut self, index: usize, ctx: &mut RecipeContext) {
        let Some(stored) = &self.stored else {
            return;
        };
        if std::mem::take(&mut self.went_back) {
            return;
        }
        let id = &self.recipe.steps[index].id;
        let targets = self
            .recipe
            .steps
            .iter()
            .filter_map(|s| s.return_to.as_ref());
        if !targets.into_iter().any(|target| target.step == *id) {
            return;
        }
        self.arrivals.insert(index, ctx.to_map());
        // A return of this run replaces the entries from its target on, so an
        // entry found here was made by the interrupted run.
        let Some(entry) = stored.returns.iter().find(|entry| entry.step == *id) else {
            return;
        };
        for (name, value) in &entry.changes {
            if value.is_null() {
                ctx.clear(name);
            } else {
                ctx.set(name, value.clone());
            }
        }
        for (name, step) in &entry.written_by {
            if let Some(writer) = self.position(step) {
                ctx.settle(name);
                self.writers.insert(name.clone(), writer);
            }
        }
        ctx.begin_pass(entry.pass);
    }

    /// The step at `index` starts. Mark every name, so that one which the step
    /// sets to the same value is seen too. What the step itself wrote in an
    /// earlier pass has been read by the steps before it, so a child recipe need
    /// not start with it. A mark of the recipe that started this one stays.
    pub(super) fn starts(&mut self, index: usize, ctx: &mut RecipeContext) {
        let names = ctx.data().keys();
        self.marked = names
            .filter(|name| *name != PASS_VARIABLE && !ctx.is_kept(name))
            .cloned()
            .collect();
        let writers = &self.writers;
        ctx.keep(
            self.marked
                .iter()
                .map(|name| (name.clone(), writers.get(name) == Some(&index))),
        );
    }

    /// Take the marks of [`Self::starts`] away, once the step is recorded.
    pub(super) fn settle(&mut self, ctx: &mut RecipeContext) {
        for name in self.marked.drain(..) {
            ctx.settle(&name);
        }
    }

    /// The step at `index` ended with `status`. Note the names it wrote. When
    /// it wrote none, a value that it kept from an earlier pass becomes null.
    pub(super) fn ended(
        &mut self,
        index: usize,
        status: StepStatus,
        before: &RecipeContext,
        ctx: &mut RecipeContext,
    ) {
        if matches!(status, StepStatus::Skipped | StepStatus::Failed) {
            self.writers.retain(|name, writer| {
                if *writer == index {
                    ctx.clear(name);
                }
                *writer != index
            });
            return;
        }
        let step = &self.recipe.steps[index];
        let mut names = output_names(step, ctx);
        if step.effective_type() == StepType::Recipe {
            // The context of a child comes back whole. What differs is its own,
            // and so is what it set anew to the same value.
            let old = before.data();
            let set = ctx
                .data()
                .iter()
                .filter(|(k, v)| old.get(*k) != Some(v) || ctx.set_again_since(before, k));
            names.extend(set.map(|(name, _)| name.clone()));
        }
        for name in names {
            if ctx.cleared().contains(&name) {
                self.writers.remove(&name);
            } else {
                self.writers.insert(name, index);
            }
        }
    }

    /// Go back from the step at `from` to `target`. Returns its index, and the
    /// names that a store of this return leaves out, each with its writer.
    pub(super) fn go_back(
        &mut self,
        from: usize,
        target: &str,
        ctx: &mut RecipeContext,
    ) -> (usize, Vec<(String, String)>) {
        let to = self.position(target).expect("validated target");
        let again = to..from;
        let mut lost: BTreeSet<String> = self.recipe.steps[again.clone()]
            .iter()
            .flat_map(|step| output_names(step, ctx))
            .filter(|name| !self.writers.contains_key(name))
            .collect();
        self.writers.retain(|name, writer| {
            let runs_again = again.contains(writer);
            if runs_again {
                lost.insert(name.clone());
            }
            !runs_again
        });
        for name in &lost {
            ctx.clear(name);
        }
        let pass = ctx.pass().unwrap_or(1) + 1;
        ctx.begin_pass(pass);
        self.went_back = true;
        (to, self.describe(to, from, pass, ctx))
    }

    /// Put the return to the step at `to` among the stored ones.
    fn describe(
        &mut self,
        to: usize,
        from: usize,
        pass: u64,
        ctx: &RecipeContext,
    ) -> Vec<(String, String)> {
        let steps = &self.recipe.steps;
        let (Some(stored), Some(arrival)) = (&mut self.stored, self.arrivals.get(&to)) else {
            return Vec::new();
        };
        let mut entry = StoredReturn {
            step: steps[to].id.clone(),
            pass,
            changes: BTreeMap::new(),
            written_by: BTreeMap::new(),
        };
        let mut left_out = Vec::new();
        let may_save = |name: &String| {
            let policy = self.recipe.recovery.as_ref();
            policy.is_some_and(|policy| policy.persist.context.contains(name))
        };
        for (name, value) in ctx.data() {
            if name == PASS_VARIABLE {
                continue;
            }
            let writer = self.writers.get(name);
            // A null that a return set is not the null that was there before.
            let same = arrival.get(name) == Some(value) && !ctx.cleared().contains(name);
            if !same && !value.is_null() && !may_save(name) {
                left_out.push((steps[*writer.unwrap_or(&from)].id.clone(), name.clone()));
                continue;
            }
            if !same {
                entry.changes.insert(name.clone(), value.clone());
            }
            if let Some(writer) = writer {
                entry
                    .written_by
                    .insert(name.clone(), steps[*writer].id.clone());
            }
        }
        let earlier: BTreeSet<&str> = steps[..to].iter().map(|s| s.id.as_str()).collect();
        stored
            .returns
            .retain(|entry| earlier.contains(entry.step.as_str()));
        stored.returns.push(entry);
        left_out.sort();
        left_out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_return_clears_which_entry_answered_unless_the_returning_step_wrote_it() {
        let recipe: Recipe = serde_json::from_value(json!({"name": "r", "steps": [
            {"id": "a", "prompt": "p", "output": "x"},
            {"id": "b", "prompt": "p", "output": "y",
             "return_to": {"step": "a", "when": "true"}},
        ]}))
        .unwrap();
        let entry = json!({"entry": 0, "agent_binary": null, "model": null, "effort": null});
        let before = RecipeContext::new(HashMap::new());
        let mut ctx = before.clone();
        for name in ["x", "x_answered_by", "y", "y_answered_by"] {
            ctx.set(name, entry.clone());
        }
        let mut returns = Returns::new(&recipe).unwrap();
        ctx.begin_pass(1);
        returns.ended(0, StepStatus::Completed, &before, &mut ctx);
        returns.ended(1, StepStatus::Completed, &before, &mut ctx);
        assert_eq!(returns.go_back(1, "a", &mut ctx).0, 0);
        assert_eq!(ctx.data()["x"], Value::Null);
        assert_eq!(ctx.data()["x_answered_by"], Value::Null);
        assert_eq!(ctx.data()["y"], entry);
        assert_eq!(ctx.data()["y_answered_by"], entry);
        assert_eq!(ctx.pass(), Some(2));
    }
}
