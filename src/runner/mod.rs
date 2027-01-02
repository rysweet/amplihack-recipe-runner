/// Recipe execution engine.
///
/// Runs a parsed Recipe step-by-step through an adapter, managing context
/// accumulation, conditional execution, template rendering, and fail-fast behavior.
///
mod after;
pub mod audit;
pub mod json_parser;
pub mod listeners;
pub(crate) mod return_to;
mod stand_ins;
pub mod sub_recipe_paths;
mod terminal;
use after::{After, Ran};
use terminal::{ParallelOutcome, TerminalFailure, TerminalState};

#[cfg(test)]
pub(crate) mod cleanup_test_observer;

use crate::adapters::cli_subprocess::{BashFailure, BashOutputDiagnostic};
use crate::adapters::{Adapter, AgentLaunch, Ending, ending};
use crate::agent_resolver::{AgentResolveError, AgentResolver};
use crate::context::{PASS_VARIABLE, RecipeContext};
use crate::discovery;
use crate::models::{
    AgentTurn, LaunchField, Recipe, RecipeResult, Step, StepContextMode, StepExecutionError,
    StepResult, StepStatus, StepType, check_agent_binary, check_launch_value,
    diagnostic_identifier,
};
use crate::parser::{RecipeParser, resolve_extends};
use log::{error, info, warn};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;

use crate::models::DEFAULT_MAX_DEPTH;

use json_parser::parse_json_output;
pub use listeners::{ExecutionListener, FileLogListener, NullListener, StderrListener};
use return_to::Returns;

/// Maximum number of threads to spawn per parallel group.
const MAX_PARALLEL_STEPS: usize = 50;

/// Maximum size of step output stored in memory (10 MB).
pub const MAX_STEP_OUTPUT_BYTES: usize = 10_000_000;

/// A step's launch parameters, rendered once and checked once.
///
/// Rendering lives here rather than in an adapter because every launch site
/// needs the same answer, and because an empty render must leave the
/// launcher's own default in place rather than produce `--model ""`.
#[derive(Clone, Debug, Default)]
struct ResolvedLaunch {
    /// The program, model and effort of the step itself. The program is absent
    /// when the step neither names nor inherits one.
    step: AgentTurn,
    /// Whether the step itself names its program, rather than inherits it.
    names_program: bool,
    /// Who takes the step next when its launch is turned away. Empty for any
    /// step that is not an agent step.
    stand_ins: Vec<AgentTurn>,
    context_mode: Option<StepContextMode>,
    /// The step's `env` map (#228), as written and never rendered. Empty for
    /// any step that is not an agent step, which does not pass it on.
    env: HashMap<String, String>,
}

/// Render `raw` with `ctx`, trim it, and treat an empty result as absent.
///
/// `RecipeContext::render` replaces an unknown variable with the empty string
/// and warns, so an empty result is the natural way a template that resolved
/// to nothing arrives here. Absent means the launcher's default stands.
fn render_launch_value(raw: Option<&str>, ctx: &RecipeContext) -> Option<String> {
    let rendered = ctx.render(raw?);
    let trimmed = rendered.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

impl ResolvedLaunch {
    /// Resolve a step's program, model, effort, context mode and stand-ins
    /// against `ctx`. `inherited` is the program that a parent recipe step
    /// named; the step takes it when it names none. `run_program` is the
    /// program of the run, which a step without either one uses.
    ///
    /// Fails the step when a rendered value could not reach an argument vector
    /// or an environment safely. The rules themselves live in
    /// [`crate::models::check_launch_value`], shared with the parser's pass
    /// over literal values so that the two surfaces cannot apply different
    /// rules to a value they both check. The message names the field; the step
    /// id is already in `StepExecutionError`'s `Display`. It never echoes the
    /// rejected value, which can carry a secret or a terminal escape sequence
    /// into stderr, the recorded step error and a CI log.
    fn resolve(
        step: &Step,
        ctx: &RecipeContext,
        inherited: Option<&str>,
        run_program: Option<&str>,
    ) -> Result<Self, StepExecutionError> {
        let is_agent = step.effective_type() == StepType::Agent;
        let failure = |message: String| StepExecutionError {
            step_id: step.id.clone(),
            message,
        };
        // Render, trim, then check. `check_launch_value` reports against the
        // quoted field name, so prefixing `rendered` names the value the rules
        // actually saw rather than the one the recipe wrote.
        let checked =
            |field: LaunchField, raw: Option<&str>| -> Result<Option<String>, StepExecutionError> {
                let value = render_launch_value(raw, ctx);
                if let Some(v) = value.as_deref() {
                    check_launch_value(field, v)
                        .map_err(|reason| failure(format!("rendered {reason}")))?;
                }
                Ok(value)
            };

        let model = checked(LaunchField::Model, step.model.as_deref())?;
        let effort = checked(LaunchField::Effort, step.effort.as_deref())?;
        let named = render_launch_value(step.agent_binary.as_deref(), ctx);
        if let Some(name) = named.as_deref() {
            check_agent_binary(name).map_err(|reason| failure(format!("rendered {reason}")))?;
        }
        let names_program = named.is_some();
        let own = AgentTurn {
            agent_binary: named.or_else(|| inherited.map(str::to_string)),
            model,
            effort,
            ..Default::default()
        };
        let stand_ins = if is_agent {
            stand_ins::resolve(step.stand_ins.as_ref(), ctx, &own, run_program).map_err(failure)?
        } else {
            Vec::new()
        };

        Ok(Self {
            step: own,
            names_program,
            stand_ins,
            // `and_then` rather than a rejection: the parser already refused
            // anything that is not `minimal`, so the only direction this can
            // fall is losing a declared `minimal` and starting the agent
            // normally — less saving, never more access.
            context_mode: step
                .context_mode
                .as_deref()
                .and_then(StepContextMode::parse),
            env: if is_agent {
                step.env.clone()
            } else {
                HashMap::new()
            },
        })
    }

    /// Build the launch for an agent process acting for `step`.
    ///
    /// `context_mode` is passed in rather than read from `self` because not
    /// every launch carries the step's declaration: a sub-recipe recovery
    /// launch has to reason about a failure and is never started lightweight.
    fn agent_launch(
        &self,
        step_id: &str,
        prompt: String,
        working_dir: &str,
        context_mode: Option<StepContextMode>,
    ) -> AgentLaunch {
        AgentLaunch {
            prompt,
            agent_name: None,
            system_prompt: None,
            mode: None,
            working_dir: working_dir.to_string(),
            model: self.step.model.clone(),
            effort: self.step.effort.clone(),
            context_mode,
            step_id: step_id.to_string(),
            timeout: None,
            env: self.env.clone(),
            agent_binary: self.step.agent_binary.clone(),
            can_hand_over: false,
        }
    }
}

/// Store a step's output under its `output` name. When the step has stand-ins,
/// `<output>_answered_by` tells later steps which entry gave the answer. Another
/// step that takes the same `output` name sets an earlier entry to null: null,
/// unlike a removed key, also reaches the parent of a child recipe.
fn store_output(ctx: &mut RecipeContext, step: &Step, result: &StepResult) {
    let Some(key) = &step.output else {
        return;
    };
    let value = serde_json::from_str(&result.output)
        .unwrap_or_else(|_| Value::String(result.output.clone()));
    ctx.set(key, value);
    let answered_by_key = format!("{key}_answered_by");
    if let Some(entry) = result.answered_by {
        let answered_by = serde_json::json!({
            "entry": entry,
            "agent_binary": result.agent_binary,
            "model": result.model,
            "effort": result.effort,
        });
        ctx.set(&answered_by_key, answered_by);
    } else if ctx
        .data()
        .get(&answered_by_key)
        .is_some_and(is_answering_entry)
    {
        ctx.set(&answered_by_key, Value::Null);
    }
}

/// Whether `value` is an entry that [`store_output`] wrote, and not a variable
/// of the recipe that has the same name.
fn is_answering_entry(value: &Value) -> bool {
    value.as_object().is_some_and(|map| {
        map.len() == 4
            && ["entry", "agent_binary", "model", "effort"]
                .iter()
                .all(|key| map.contains_key(*key))
    })
}

/// The names to which the `context` of a recipe step gives a value of its own. One
/// that it hands on as it is does not count.
fn names_handed_to_child(step: &Step) -> impl Iterator<Item = String> {
    let given = step.sub_context.iter().flatten();
    given
        .filter(|(name, value)| value.as_str() != Some(&format!("{{{{{name}}}}}")))
        .map(|(name, _)| name.clone())
}

/// The variables of a bash step or hook. `program` is the one that a parent
/// recipe step named, so that a nested run in the script resolves the same one.
fn bash_env(ctx: &RecipeContext, program: Option<&str>) -> HashMap<String, String> {
    let mut env = ctx.shell_env_for_step();
    if let Some(program) = program {
        env.insert("AMPLIHACK_AGENT_BINARY".to_string(), program.to_string());
    }
    env
}

/// A retained output of a failed bash command, or a retention problem, from this
/// invocation.
/// Kept separate from step errors/output and exported recipe context.
#[derive(Clone, Debug, serde::Serialize)]
pub struct DiagnosticArtifact {
    pub step_id: String,
    #[serde(flatten)]
    pub diagnostic: BashOutputDiagnostic,
}

fn record_bash_diagnostic(
    records: &Mutex<Vec<DiagnosticArtifact>>,
    step_id: &str,
    error: &anyhow::Error,
) {
    if let Some(failure) = error.downcast_ref::<BashFailure>() {
        record_diagnostic(records, step_id, failure.diagnostic.clone());
    }
}

/// Retain and record the stderr of a failed command whose message is not reported.
fn record_bash_stderr(
    records: &Mutex<Vec<DiagnosticArtifact>>,
    step_id: &str,
    error: &anyhow::Error,
) {
    if let Some(failure) = error.downcast_ref::<BashFailure>() {
        record_diagnostic(records, step_id, failure.retain_stderr());
    }
}

fn record_diagnostic(
    records: &Mutex<Vec<DiagnosticArtifact>>,
    step_id: &str,
    diagnostic: Option<BashOutputDiagnostic>,
) {
    if let Some(diagnostic) = diagnostic {
        records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(DiagnosticArtifact {
                step_id: step_id.to_owned(),
                diagnostic,
            });
    }
}

/// Executes recipes by delegating steps to an adapter.
pub struct RecipeRunner<A: Adapter> {
    adapter: A,
    agent_resolver: AgentResolver,
    working_dir: String,
    dry_run: bool,
    auto_stage: bool,
    terminal: TerminalState,
    diagnostic_artifacts: Mutex<Vec<DiagnosticArtifact>>,
    depth: Cell<u32>,
    /// The program that a parent recipe step named for the recipe that is
    /// running now. Absent means the adapter's own program.
    program: RefCell<Option<String>>,
    total_steps: Cell<u32>,
    max_depth: Cell<u32>,
    max_total_steps: Cell<u32>,
    recipe_search_dirs: Vec<PathBuf>,
    /// Directory containing the top-level recipe file that was loaded at
    /// runner entry. Used as the highest-priority anchor when resolving
    /// sub-recipes referenced by `recipe:`-typed steps. See
    /// [`sub_recipe_paths::anchored_search_dirs`].
    recipe_origin_dir: Option<PathBuf>,
    /// Whether sub-recipes may also be found in the anchored and default
    /// locations, and whether an agent step may run without its agent
    /// definition. See [`Self::with_default_search`].
    default_search: bool,
    audit_dir: Option<PathBuf>,
    require_audit: bool,
    active_tags: Vec<String>,
    exclude_tags: Vec<String>,
    listener: Box<dyn ExecutionListener>,
    /// Step IDs to skip (already completed in a prior run).
    resume_completed: Vec<String>,
    /// The pass in which the prior run saved its checkpoint.
    resume_pass: Option<u64>,
    /// Which step wrote each name before the prior run saved its checkpoint.
    resume_written_by: BTreeMap<String, Option<String>>,
    /// Whether to save checkpoints after each step.
    save_checkpoints: bool,
    #[cfg(unix)]
    recovery: Option<crate::recovery::ipc::Client>,
    #[cfg(unix)]
    recovery_settings: String,
    #[cfg(unix)]
    invocation_path: RefCell<String>,
    #[cfg(unix)]
    recovery_source: RefCell<Option<PathBuf>>,
}

impl<A: Adapter> RecipeRunner<A> {
    pub fn new(adapter: A) -> Self {
        info!("RecipeRunner::new: creating runner with default settings");
        Self {
            adapter,
            agent_resolver: AgentResolver::default(),
            working_dir: ".".to_string(),
            dry_run: false,
            auto_stage: true,
            terminal: TerminalState::default(),
            diagnostic_artifacts: Mutex::new(Vec::new()),
            depth: Cell::new(0),
            program: RefCell::new(None),
            total_steps: Cell::new(0),
            max_depth: Cell::new(DEFAULT_MAX_DEPTH),
            max_total_steps: Cell::new(200),
            recipe_search_dirs: Vec::new(),
            recipe_origin_dir: None,
            default_search: true,
            audit_dir: None,
            require_audit: false,
            active_tags: Vec::new(),
            exclude_tags: Vec::new(),
            listener: Box::new(NullListener),
            resume_completed: Vec::new(),
            resume_pass: None,
            resume_written_by: BTreeMap::new(),
            save_checkpoints: false,
            #[cfg(unix)]
            recovery: None,
            #[cfg(unix)]
            recovery_settings: String::new(),
            #[cfg(unix)]
            invocation_path: RefCell::new(String::new()),
            #[cfg(unix)]
            recovery_source: RefCell::new(None),
        }
    }

    /// Attach an admitted launch to the runner-owned durable writer.
    #[cfg(unix)]
    pub fn with_recovery(mut self, client: crate::recovery::ipc::Client, settings: String) -> Self {
        self.recovery = Some(client);
        self.recovery_settings = settings;
        self
    }

    /// Exact source file for durable delegated definition coverage.
    #[cfg(unix)]
    pub fn with_recipe_file(self, path: PathBuf) -> Self {
        *self.recovery_source.borrow_mut() = Some(path);
        self
    }

    pub fn with_working_dir(mut self, dir: &str) -> Self {
        log::debug!("RecipeRunner::with_working_dir: dir={:?}", dir);
        self.working_dir = dir.to_string();
        self
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        log::debug!("RecipeRunner::with_dry_run: dry_run={}", dry_run);
        self.dry_run = dry_run;
        self
    }

    pub fn with_auto_stage(mut self, auto_stage: bool) -> Self {
        log::debug!("RecipeRunner::with_auto_stage: auto_stage={}", auto_stage);
        self.auto_stage = auto_stage;
        self
    }

    pub fn with_agent_resolver(mut self, resolver: AgentResolver) -> Self {
        log::debug!("RecipeRunner::with_agent_resolver: setting custom agent resolver");
        self.agent_resolver = resolver;
        self
    }

    pub fn with_recipe_search_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        log::debug!("RecipeRunner::with_recipe_search_dirs: {} dirs", dirs.len());
        self.recipe_search_dirs = dirs;
        self
    }

    /// With `false`, sub-recipes resolve only from the directories given to
    /// [`Self::with_recipe_search_dirs`] (no anchored or default locations),
    /// and an agent step whose agent definition the agent resolver cannot
    /// find fails instead of running without it. The default is `true`.
    pub fn with_default_search(mut self, default_search: bool) -> Self {
        log::debug!(
            "RecipeRunner::with_default_search: default_search={}",
            default_search
        );
        self.default_search = default_search;
        self
    }

    /// Set the directory containing the top-level recipe file (typically the
    /// parent of the file path passed to `recipe-runner-rs`). This anchors
    /// sub-recipe resolution to the same location the user invoked the
    /// recipe from, so a sub-recipe co-located with its parent is found
    /// even when `recipe-runner-rs`'s subprocess `cwd` differs from the
    /// invocation directory. See issue rysweet/amplihack-rs#480.
    pub fn with_recipe_origin_dir(mut self, dir: PathBuf) -> Self {
        log::debug!("RecipeRunner::with_recipe_origin_dir: dir={:?}", dir);
        self.recipe_origin_dir = Some(dir);
        self
    }

    #[cfg(test)]
    pub fn with_depth(self, depth: u32) -> Self {
        log::debug!("RecipeRunner::with_depth: depth={}", depth);
        self.depth.set(depth);
        self
    }

    /// When set, a failure to open the audit log fails the run before any
    /// step starts, and a failure to write an entry fails that step and stops
    /// the run.
    pub fn with_require_audit(mut self, require_audit: bool) -> Self {
        log::debug!(
            "RecipeRunner::with_require_audit: require_audit={}",
            require_audit
        );
        self.require_audit = require_audit;
        self
    }

    pub fn with_audit_dir(mut self, dir: PathBuf) -> Self {
        log::debug!("RecipeRunner::with_audit_dir: dir={:?}", dir);
        self.audit_dir = Some(dir);
        self
    }

    pub fn with_tags(mut self, include: Vec<String>, exclude: Vec<String>) -> Self {
        log::debug!(
            "RecipeRunner::with_tags: include={:?}, exclude={:?}",
            include,
            exclude
        );
        self.active_tags = include;
        self.exclude_tags = exclude;
        self
    }

    pub fn with_listener(mut self, listener: Box<dyn ExecutionListener>) -> Self {
        log::debug!("RecipeRunner::with_listener: setting custom execution listener");
        self.listener = listener;
        self
    }

    /// Resume from a checkpoint — skip steps that were already completed.
    pub fn with_resume_from(mut self, checkpoint: &crate::models::RecipeCheckpoint) -> Self {
        log::info!(
            "Resuming from checkpoint: {} completed steps",
            checkpoint.completed_steps.len()
        );
        self.resume_completed = checkpoint.completed_steps.clone();
        self.resume_pass = checkpoint
            .context
            .get(PASS_VARIABLE)
            .and_then(Value::as_u64);
        self.resume_written_by = checkpoint.written_by.clone();
        self
    }

    /// Enable checkpoint saving after each step.
    pub fn with_checkpoints(mut self, enabled: bool) -> Self {
        self.save_checkpoints = enabled;
        self
    }

    /// Snapshot of failed bash stdout diagnostics from the latest invocation.
    /// Public execute resets these records; nested recipes accumulate into them.
    pub fn diagnostic_artifacts(&self) -> Vec<DiagnosticArtifact> {
        self.diagnostic_artifacts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Execute a recipe and return the result.
    pub fn execute(
        &self,
        recipe: &Recipe,
        user_context: Option<HashMap<String, Value>>,
    ) -> RecipeResult {
        self.diagnostic_artifacts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.terminal.reset();
        info!(
            "RecipeRunner::execute: recipe='{}', dry_run={}",
            diagnostic_identifier(&recipe.name),
            self.dry_run
        );
        // Resolve extends (single-level inheritance) if set
        let mut recipe = recipe.clone();
        if recipe.extends.is_some()
            && let Err(e) = resolve_extends(&mut recipe, &self.recipe_search_dirs)
        {
            error!("Failed to resolve extends: {}", e);
            return RecipeResult {
                recipe_name: recipe.name.clone(),
                success: false,
                step_results: vec![],
                context: HashMap::new(),
                duration: None,
            };
        }

        // Apply recipe-level recursion limits
        self.max_depth.set(recipe.recursion.max_depth);
        self.max_total_steps.set(recipe.recursion.max_total_steps);

        if !self.dry_run && !self.adapter.is_available() {
            return RecipeResult {
                recipe_name: recipe.name.clone(),
                success: false,
                step_results: vec![],
                context: HashMap::new(),
                duration: None,
            };
        }

        // Pre-flight context validation (#3741)
        if !recipe.context_validation.is_empty() {
            let merged_ctx = {
                let mut ctx = recipe.context.clone();
                if let Some(ref uc) = user_context {
                    for (k, v) in uc {
                        ctx.insert(k.clone(), v.clone());
                    }
                }
                ctx
            };
            let errors = validate_context(&recipe.context_validation, &merged_ctx);
            if !errors.is_empty() {
                let msg = format!(
                    "=== PRE-FLIGHT VALIDATION FAILED for '{}' ===\n{}\n\nFix the above, then retry.",
                    diagnostic_identifier(&recipe.name),
                    errors.join("\n")
                );
                error!("{}", msg);
                return RecipeResult {
                    recipe_name: recipe.name.clone(),
                    success: false,
                    step_results: vec![StepResult {
                        step_id: "preflight-validation".to_string(),
                        status: StepStatus::Failed,
                        output: String::new(),
                        error: msg,
                        duration: None,
                        ..Default::default()
                    }],
                    context: HashMap::new(),
                    duration: None,
                };
            }
        }

        #[cfg(unix)]
        if let Some(client) = &self.recovery {
            *self.invocation_path.borrow_mut() = if client.prefix.is_empty() {
                recipe.name.clone()
            } else {
                format!("{}/{}", client.prefix, recipe.name)
            };
        }
        self.run_steps(&recipe, user_context, None)
    }

    /// Core step execution loop shared by `execute()` and `execute_with_depth()`.
    ///
    /// Handles serial and parallel step execution, hooks, tag filtering,
    /// audit logging, and listener notifications.
    fn run_steps(
        &self,
        recipe: &Recipe,
        user_context: Option<HashMap<String, Value>>,
        mut parent: Option<&mut RecipeContext>,
    ) -> RecipeResult {
        // Validate the whole effective recipe before any execution side effects,
        // including for programmatically constructed and inherited recipes.
        if let Err(error) = sub_recipe_paths::validate_recipe_references(recipe)
            .and_then(|()| return_to::validate_returns(recipe))
        {
            error!("{}", error.message);
            return RecipeResult {
                recipe_name: recipe.name.clone(),
                success: false,
                step_results: vec![StepResult {
                    step_id: error.step_id,
                    status: StepStatus::Failed,
                    output: String::new(),
                    error: error.message,
                    duration: None,
                    ..Default::default()
                }],
                context: HashMap::new(),
                duration: None,
            };
        }
        info!(
            "run_steps: recipe='{}', steps={}",
            diagnostic_identifier(&recipe.name),
            recipe.steps.len()
        );
        let start = Instant::now();

        let mut initial: HashMap<String, Value> = recipe.context.clone();
        if let Some(uc) = user_context {
            initial.extend(uc);
        }
        let mut ctx = RecipeContext::new(initial);
        if let Some(parent) = &parent {
            ctx.inherit_passes(parent);
        }
        let mut returns = Returns::new(recipe);
        if let Some(returns) = &mut returns {
            // A checkpoint is of the top recipe.
            let top = self.depth.get() == 0;
            ctx.begin_pass(self.resume_pass.filter(|_| top).unwrap_or(1));
            if top {
                returns.resume(&self.resume_written_by, &mut ctx);
            }
        }
        #[cfg(unix)]
        if let Some(returns) = &mut returns
            && let Err(error) = self.load_returns(recipe, returns)
        {
            return RecipeResult {
                recipe_name: recipe.name.clone(),
                success: false,
                step_results: vec![recovery_failure(&recipe.steps[0], error)],
                context: ctx.to_map(),
                duration: Some(start.elapsed()),
            };
        }

        let mut step_results = Vec::new();
        let mut success = true;
        let mut resume_completed = self.resume_completed.clone();
        // The completed steps that a return left standing, and the first step
        // result after that return.
        let mut standing: Vec<String> = Vec::new();
        let mut since_return = 0;

        let audit_file = self.open_audit_log(&recipe.name);
        if self.require_audit && audit_file.is_none() {
            error!(
                "Audit log for recipe '{}' could not be opened and an audit log is required; no step runs",
                diagnostic_identifier(&recipe.name)
            );
            return RecipeResult {
                recipe_name: recipe.name.clone(),
                success: false,
                step_results: vec![StepResult {
                    step_id: "audit-log".to_string(),
                    status: StepStatus::Failed,
                    output: String::new(),
                    error: "audit log could not be opened and an audit log is required".to_string(),
                    duration: None,
                    ..Default::default()
                }],
                context: ctx.to_map(),
                duration: Some(start.elapsed()),
            };
        }

        let mut step_idx = 0;
        while step_idx < recipe.steps.len() {
            if let Some(group_name) = &recipe.steps[step_idx].parallel_group {
                let group_name = group_name.clone();
                let group_start = step_idx;
                while step_idx < recipe.steps.len()
                    && recipe.steps[step_idx].parallel_group.as_deref() == Some(&group_name)
                {
                    step_idx += 1;
                }
                let group_steps: Vec<&Step> = recipe.steps[group_start..step_idx].iter().collect();
                let results_before = step_results.len();

                if self.total_steps.get() >= self.max_total_steps.get() {
                    error!(
                        "Total step limit ({}) reached, stopping execution",
                        self.max_total_steps.get()
                    );
                    let failed_id = group_steps
                        .first()
                        .map(|s| s.id.clone())
                        .unwrap_or_else(|| "unknown".to_string());
                    step_results.push(StepResult {
                        step_id: failed_id,
                        status: StepStatus::Failed,
                        output: String::new(),
                        error: format!(
                            "Total step limit ({}) exceeded",
                            self.max_total_steps.get()
                        ),
                        duration: None,
                        ..Default::default()
                    });
                    success = false;
                    break;
                }

                #[cfg(unix)]
                if self.recovery.is_some() && !self.dry_run {
                    let (results, failed) = self.execute_recoverable_group(
                        &group_steps,
                        recipe,
                        group_start,
                        &mut ctx,
                        &audit_file,
                    );
                    step_results.extend(results);
                    if failed {
                        success = false;
                        break;
                    }
                    note_group(
                        &mut returns,
                        group_start,
                        &group_steps,
                        &step_results[results_before..],
                        &mut ctx,
                    );
                    continue;
                }

                let mut pre_hook_failure = None;
                for (idx, gs) in group_steps.iter().enumerate() {
                    self.listener.on_step_start(&gs.id, gs.effective_type());
                    self.run_hook(&recipe.hooks.pre_step, "pre_step", &gs.id, &ctx);
                    if self.terminal.is_terminal() {
                        pre_hook_failure = Some(idx);
                        break;
                    }
                }

                let group_results = if let Some(idx) = pre_hook_failure {
                    vec![(idx, self.execute_step(group_steps[idx], &mut ctx))]
                } else {
                    self.execute_parallel_group(&group_steps, recipe, &ctx, &*self.listener)
                };

                let mut group_failed = false;
                for (idx, mut result) in group_results {
                    let gs = group_steps[idx];
                    self.total_steps.set(self.total_steps.get() + 1);
                    let failed = result.status == StepStatus::Failed;

                    let terminal_before_hook = self.terminal.is_terminal();
                    if failed {
                        self.run_hook(&recipe.hooks.on_error, "on_error", &gs.id, &ctx);
                    } else {
                        self.run_hook(&recipe.hooks.post_step, "post_step", &gs.id, &ctx);
                    }

                    // Retain outcomes of siblings that completed before terminal
                    // observation. A newly terminal hook belongs to this step.
                    if !terminal_before_hook {
                        self.terminal.apply(&mut result);
                    }
                    let audit_failed = self.audit_entry_failed(&audit_file, &mut result);
                    let failed = result.status == StepStatus::Failed;
                    self.listener.on_step_complete(&result);

                    if !failed {
                        store_output(&mut ctx, gs, &result);
                    }

                    if self.terminal.is_terminal() || audit_failed || (failed && !gs.is_nonfatal())
                    {
                        group_failed = true;
                    }

                    if failed && gs.is_nonfatal() && !self.terminal.is_terminal() {
                        warn!(
                            "Step '{}' failed but continue_on_error is set, continuing",
                            diagnostic_identifier(&gs.id)
                        );
                    }

                    step_results.push(result);
                }

                if group_failed {
                    success = false;
                    break;
                }
                note_group(
                    &mut returns,
                    group_start,
                    &group_steps,
                    &step_results[results_before..],
                    &mut ctx,
                );
            } else {
                let step = &recipe.steps[step_idx];
                if let Some(returns) = &mut returns {
                    returns.arrive(step_idx, &mut ctx);
                }

                if self.total_steps.get() >= self.max_total_steps.get() {
                    error!(
                        "Total step limit ({}) reached, stopping execution",
                        self.max_total_steps.get()
                    );
                    step_results.push(StepResult {
                        step_id: step.id.clone(),
                        status: StepStatus::Failed,
                        output: String::new(),
                        error: format!(
                            "Total step limit ({}) exceeded",
                            self.max_total_steps.get()
                        ),
                        duration: None,
                        ..Default::default()
                    });
                    success = false;
                    break;
                }

                if self.should_skip_by_tags(step) {
                    info!(
                        "Skipping step '{}': excluded by tag filter",
                        diagnostic_identifier(&step.id)
                    );
                    step_results.push(StepResult {
                        step_id: step.id.clone(),
                        status: StepStatus::Skipped,
                        output: String::new(),
                        error: String::new(),
                        duration: None,
                        ..Default::default()
                    });
                    step_idx += 1;
                    continue;
                }

                // Resume support: skip steps already completed in a prior run
                if resume_completed.contains(&step.id) {
                    info!(
                        "Skipping step '{}': already completed (resume)",
                        diagnostic_identifier(&step.id)
                    );
                    step_results.push(StepResult {
                        step_id: step.id.clone(),
                        status: StepStatus::Skipped,
                        output: String::new(),
                        error: "skipped (resume from checkpoint)".to_string(),
                        duration: None,
                        ..Default::default()
                    });
                    step_idx += 1;
                    continue;
                }

                if let Some(returns) = &mut returns {
                    returns.starts(step_idx, &mut ctx);
                }
                let before = ctx.clone();
                #[cfg(unix)]
                let recovery_probe = match self.recovery_probe(recipe, step, step_idx, &ctx) {
                    Ok(probe) => probe,
                    Err(error) => {
                        step_results.push(recovery_failure(step, error));
                        success = false;
                        break;
                    }
                };
                #[cfg(unix)]
                if let (Some(client), Some(probe)) = (&self.recovery, &recovery_probe) {
                    match client.begin(probe.clone()) {
                        Ok(Some(record)) => {
                            crate::recovery::replay::apply(&mut ctx, &record);
                            if let Some(returns) = &mut returns {
                                returns.ended(step_idx, record.result.status, &before, &mut ctx);
                                returns.settle(&mut ctx);
                            }
                            self.total_steps
                                .set(self.total_steps.get() + 1 + record.descendants.len() as u32);
                            step_results.push(record.result);
                            step_idx += 1;
                            continue;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            step_results.push(recovery_failure(step, error));
                            success = false;
                            break;
                        }
                    }
                }
                #[cfg(unix)]
                let recovery_scope = match self.recovery_scope(step) {
                    Ok(scope) => scope,
                    Err(error) => {
                        step_results.push(recovery_failure(step, error));
                        success = false;
                        break;
                    }
                };
                self.listener.on_step_start(&step.id, step.effective_type());
                let _pre_hook_ok =
                    self.run_hook(&recipe.hooks.pre_step, "pre_step", &step.id, &ctx);

                let mut result = self.execute_step(step, &mut ctx);
                self.total_steps.set(self.total_steps.get() + 1);
                if let Some(returns) = &mut returns {
                    returns.ended(step_idx, result.status, &before, &mut ctx);
                }

                let failed = result.status == StepStatus::Failed;

                let _post_hook_ok = if failed {
                    self.run_hook(&recipe.hooks.on_error, "on_error", &step.id, &ctx)
                } else {
                    self.run_hook(&recipe.hooks.post_step, "post_step", &step.id, &ctx)
                };

                self.terminal.apply(&mut result);
                let mut return_to = None;
                if !self.terminal.is_terminal() {
                    match return_to::wanted(step, &result, &ctx) {
                        Ok(wanted) => return_to = wanted,
                        Err(reason) => {
                            error!("{reason}");
                            if !result.error.is_empty() {
                                result.error.push('\n');
                            }
                            result.error.push_str(&reason);
                            result.status = StepStatus::Failed;
                        }
                    }
                }
                let audit_failed = self.audit_entry_failed(&audit_file, &mut result);
                let failed = result.status == StepStatus::Failed;
                self.listener.on_step_complete(&result);

                // A step that sends the run back runs again, so it leaves
                // neither a record nor a checkpoint entry.
                #[cfg(unix)]
                if !failed
                    && return_to.is_none()
                    && !self.dry_run
                    && let (Some(client), Some(probe)) = (
                        &self.recovery,
                        recovery_probe.map(|mut probe| {
                            probe.permitted &= _pre_hook_ok && _post_hook_ok;
                            probe
                        }),
                    )
                    && let Err(error) = crate::recovery::replay::finalize(
                        client,
                        (recipe, step),
                        probe,
                        &before,
                        &ctx,
                        &result,
                        &self.working_dir,
                    )
                {
                    step_results.push(recovery_failure(step, error));
                    success = false;
                    break;
                }

                if let Some(returns) = &mut returns {
                    returns.settle(&mut ctx);
                }

                // Save checkpoint after each step for resume-on-failure
                if self.save_checkpoints && !failed && return_to.is_none() {
                    let mut completed = standing.clone();
                    completed.extend(completed_ids(&step_results[since_return..]));
                    completed.push(step.id.clone());
                    save_checkpoint(recipe, completed, &ctx, returns.as_ref());
                }

                if self.terminal.is_terminal() || audit_failed || (failed && !step.is_nonfatal()) {
                    step_results.push(result);
                    success = false;
                    break;
                }

                if failed && step.is_nonfatal() && !self.terminal.is_terminal() {
                    warn!(
                        "Step '{}' failed but continue_on_error is set, continuing",
                        diagnostic_identifier(&step.id)
                    );
                }

                step_results.push(result);
                let (Some(return_to), Some(returns)) = (return_to, &mut returns) else {
                    step_idx += 1;
                    continue;
                };
                let (target, left_out) = returns.go_back(step_idx, &return_to.step, &mut ctx);
                let again: Vec<String> = recipe.steps[target..]
                    .iter()
                    .map(|step| step.id.clone())
                    .collect();
                for (writer, name) in left_out {
                    eprintln!(
                        "recipe recovery: the value of '{}' from step '{}' is not listed under \
                         persist.context; a resumed run will not have it",
                        diagnostic_identifier(&name),
                        diagnostic_identifier(&writer)
                    );
                }
                #[cfg(unix)]
                if let Some(client) = &self.recovery {
                    // The step gives its attachment back while the store still
                    // knows that it started.
                    drop(recovery_scope);
                    let path = self.invocation_path.borrow().clone();
                    if let Err(error) =
                        client.go_back(path, again.clone(), returns.stored().cloned())
                    {
                        step_results.push(recovery_failure(step, error));
                        success = false;
                        break;
                    }
                }
                resume_completed.retain(|id| !again.contains(id));
                standing.extend(completed_ids(&step_results[since_return..]));
                standing.retain(|id| !again.contains(id));
                since_return = step_results.len();
                if self.save_checkpoints {
                    save_checkpoint(recipe, standing.clone(), &ctx, Some(&*returns));
                }
                let pass = ctx.pass().unwrap_or(1);
                info!(
                    "Step '{}' returns to step '{}' (pass {pass})",
                    diagnostic_identifier(&step.id),
                    diagnostic_identifier(&return_to.step)
                );
                self.listener.on_return(&step.id, &return_to.step, pass);
                step_idx = target;
            }
        }

        if let Some(parent) = &mut parent {
            parent.settle_as(&ctx);
        }
        RecipeResult {
            recipe_name: recipe.name.clone(),
            success: success && !self.terminal.is_terminal(),
            step_results,
            context: ctx.to_map(),
            duration: Some(start.elapsed()),
        }
    }

    /// Take over the returns that an interrupted run of this recipe stored. A
    /// recipe without a recovery policy stores none: no step of it is restored.
    /// It asks too, so that a store that cannot take a return stops the recipe
    /// before its first step and not after the first pass.
    #[cfg(unix)]
    fn load_returns(&self, recipe: &Recipe, returns: &mut Returns) -> anyhow::Result<()> {
        let Some(client) = self.recovery.as_ref().filter(|_| !self.dry_run) else {
            return Ok(());
        };
        let path = self.invocation_path.borrow().clone();
        let interrupted = client.returns(path.clone())?;
        if recipe.recovery.as_ref().is_none_or(|p| p.version != 1) {
            return Ok(());
        }
        if !returns.store(interrupted)? {
            eprintln!("recipe recovery: stored pass dropped, the recipe changed: {path}");
            client.go_back(path, Vec::new(), None)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn recovery_probe(
        &self,
        recipe: &Recipe,
        step: &Step,
        index: usize,
        ctx: &RecipeContext,
    ) -> anyhow::Result<Option<crate::recovery::model::Probe>> {
        if self.recovery.is_none() || self.dry_run {
            return Ok(None);
        }
        let mut coverage = serde_json::Value::Null;
        if let Some(agent) = &step.agent {
            coverage = serde_json::json!({"agent_definition":self.agent_resolver.resolve(agent).ok().map(|s|crate::recovery::model::digest(s.as_bytes()))});
        }
        if let Some(name) = &step.recipe {
            let name = ctx.render(name);
            coverage = match self.find_recipe_path(&name) {
                Some(path) => self.recovery_coverage(Path::new(&path), 0)?,
                None => serde_json::json!({"missing":name}),
            };
        }
        let settings = crate::recovery::model::fingerprint(&(
            &self.recovery_settings,
            &self.working_dir,
            self.auto_stage,
            &self.active_tags,
            &self.exclude_tags,
            self.default_search,
            self.max_depth.get(),
            self.max_total_steps.get(),
            self.adapter.name(),
        ))?;
        // Only a step that a parent's program reaches depends on it, so that
        // other records, and all records of recipes without one, stay valid.
        let settings = match self.inherited_program_used(recipe, step, ctx) {
            Some(program) => crate::recovery::model::fingerprint(&(settings, program))?,
            None => settings,
        };
        let mut probe = crate::recovery::replay::probe(
            recipe,
            step,
            index,
            &self.invocation_path.borrow(),
            ctx,
            &self.working_dir,
            &settings,
            coverage,
        )?;
        if let Some(path) = self.recovery_source.borrow().as_ref() {
            let path = path.canonicalize()?;
            probe.definitions.insert(
                path.display().to_string(),
                crate::recovery::model::digest(&crate::recovery::resources::read_file(&path)?),
            );
        }
        Ok(Some(probe))
    }
    /// The program inherited from a parent recipe step, when it differs from
    /// the run's and a process of this step is started with it: a bash step, a
    /// hook, or an agent or child recipe that names no program itself.
    #[cfg(unix)]
    fn inherited_program_used(
        &self,
        recipe: &Recipe,
        step: &Step,
        ctx: &RecipeContext,
    ) -> Option<String> {
        let inherited = self.program.borrow().clone()?;
        let hooks = &recipe.hooks;
        let used = step.effective_type() == StepType::Bash
            || hooks.pre_step.is_some()
            || hooks.post_step.is_some()
            || hooks.on_error.is_some()
            || step.after.is_some()
            || render_launch_value(step.agent_binary.as_deref(), ctx).is_none();
        (used && self.adapter.agent_binary() != Some(&inherited)).then_some(inherited)
    }
    #[cfg(unix)]
    fn recovery_coverage(&self, path: &Path, depth: u32) -> anyhow::Result<Value> {
        anyhow::ensure!(
            depth <= self.max_depth.get(),
            "recovery child coverage recursion exceeded"
        );
        let canonical = path.canonicalize()?;
        let bytes = crate::recovery::resources::read_file(&canonical)?;
        let recipe = RecipeParser::new().parse_file(path)?;
        let mut children = Vec::new();
        if let Some(base) = &recipe.extends
            && let Some(path) = self.find_recipe_path(base)
        {
            children.push(self.recovery_coverage(Path::new(&path), depth + 1)?);
        }
        for step in &recipe.steps {
            if let Some(name) = &step.recipe {
                if crate::context::contains_template_expression(name) {
                    return Ok(
                        serde_json::json!({"unverifiable":uuid::Uuid::new_v4().to_string()}),
                    );
                }
                if let Some(path) = self.find_recipe_path(name) {
                    children.push(self.recovery_coverage(Path::new(&path), depth + 1)?);
                }
            }
        }
        Ok(
            serde_json::json!({"definition":crate::recovery::model::digest(&bytes),"children":children}),
        )
    }
    #[cfg(unix)]
    fn recovery_scope(&self, step: &Step) -> anyhow::Result<crate::recovery::ipc::Scope> {
        let client = self
            .recovery
            .as_ref()
            .map(|c| c.attach(format!("{}/{}", self.invocation_path.borrow(), step.id)))
            .transpose()?;
        Ok(crate::recovery::ipc::enter_owned(
            client,
            self.recovery.clone(),
        ))
    }
    /// Clear a limit that was reported for a step, before its next entry starts.
    ///
    /// The launcher may have renewed the attachment it was given, which revokes
    /// it. So the runner attaches again, and renews that: this clears the
    /// report, and the next entry has an attachment that is valid.
    #[cfg(unix)]
    fn clear_reported_limit(&self, step_id: &str) -> anyhow::Result<()> {
        if let Some(owner) = &self.recovery {
            let prefix = format!("{}/{step_id}", self.invocation_path.borrow());
            let renewed = owner
                .attach(prefix)
                .and_then(|client| client.renew())
                .map_err(|error| anyhow::anyhow!("durable recovery failed: {error}"))?;
            crate::recovery::ipc::replace_current(renewed);
        }
        Ok(())
    }
    #[cfg(unix)]
    fn execute_recoverable_group(
        &self,
        steps: &[&Step],
        recipe: &Recipe,
        start: usize,
        ctx: &mut RecipeContext,
        audit: &Option<std::fs::File>,
    ) -> (Vec<StepResult>, bool) {
        let base = ctx.clone();
        let mut results = Vec::new();
        let mut failed = false;
        // Recipe adapters already execute non-bash members sequentially. Bash
        // members retain the original concurrent execution path below.
        let mut pending = Vec::new();
        let mut probes = Vec::new();
        let mut restored = std::collections::BTreeMap::new();
        let client = self.recovery.as_ref().expect("recovery group");
        for (idx, step) in steps.iter().enumerate() {
            let probe = match self.recovery_probe(recipe, step, start + idx, &base) {
                Ok(Some(p)) => p,
                Ok(None) => unreachable!("recovery group is admitted"),
                Err(e) => return (vec![recovery_failure(step, e)], true),
            };
            match client.begin(probe.clone()) {
                Ok(Some(record)) => {
                    restored.insert(idx, record);
                }
                Ok(None) => {
                    pending.push((idx, *step));
                    probes.push(probe);
                }
                Err(e) => return (vec![recovery_failure(step, e)], true),
            }
        }
        let mut pre_hooks = std::collections::BTreeMap::new();
        for (idx, step) in &pending {
            self.listener.on_step_start(&step.id, step.effective_type());
            pre_hooks.insert(
                *idx,
                self.run_hook(&recipe.hooks.pre_step, "pre_step", &step.id, &base),
            );
        }
        // Each bash worker gets its own server-bound invocation capability.
        let group_steps: Vec<_> = pending.iter().map(|(_, s)| *s).collect();
        let group_results =
            self.execute_parallel_group(&group_steps, recipe, &base, &*self.listener);
        let mut newly = std::collections::BTreeMap::new();
        for (pending_idx, result) in group_results {
            newly.insert(
                pending[pending_idx].0,
                (result, probes[pending_idx].clone()),
            );
        }
        for (idx, step) in steps.iter().enumerate() {
            self.total_steps.set(self.total_steps.get() + 1);
            if let Some(record) = restored.remove(&idx) {
                crate::recovery::replay::apply(ctx, &record);
                results.push(record.result);
                continue;
            }
            let Some((mut result, mut probe)) = newly.remove(&idx) else {
                failed = true;
                continue;
            };
            let post_hook_ok = if result.status == StepStatus::Failed {
                self.run_hook(&recipe.hooks.on_error, "on_error", &step.id, ctx)
            } else {
                self.run_hook(&recipe.hooks.post_step, "post_step", &step.id, ctx)
            };
            probe.permitted &= post_hook_ok && pre_hooks.get(&idx) == Some(&true);
            self.terminal.apply(&mut result);
            self.audit_entry_failed(audit, &mut result);
            let mut after = base.clone();
            if result.status != StepStatus::Failed {
                store_output(&mut after, step, &result);
                store_output(ctx, step, &result);
            }
            if matches!(result.status, StepStatus::Completed | StepStatus::Skipped)
                && let Err(e) = crate::recovery::replay::finalize(
                    client,
                    (recipe, step),
                    probe,
                    &base,
                    &after,
                    &result,
                    &self.working_dir,
                )
            {
                result = recovery_failure(step, e);
            }
            if result.status == StepStatus::Failed && !step.is_nonfatal() {
                failed = true;
            }
            self.listener.on_step_complete(&result);
            results.push(result);
        }
        (results, failed || self.terminal.is_terminal())
    }

    fn should_skip_by_tags(&self, step: &Step) -> bool {
        log::debug!(
            "should_skip_by_tags: step='{}', when_tags={:?}",
            diagnostic_identifier(&step.id),
            step.when_tags
        );
        if step.when_tags.is_empty() {
            return false;
        }
        // If exclude_tags match any step tag, skip
        if !self.exclude_tags.is_empty() {
            for tag in &step.when_tags {
                if self.exclude_tags.contains(tag) {
                    return true;
                }
            }
        }
        // If active_tags is set, step must have at least one matching tag
        if !self.active_tags.is_empty() {
            return !step.when_tags.iter().any(|t| self.active_tags.contains(t));
        }
        false
    }

    fn run_hook(
        &self,
        hook: &Option<String>,
        hook_name: &str,
        step_id: &str,
        ctx: &RecipeContext,
    ) -> bool {
        if self.terminal.is_terminal() {
            return false;
        }
        if let Some(cmd) = hook {
            // A dry run executes nothing, hooks included: they are arbitrary
            // shell commands with effects of their own.
            if self.dry_run {
                info!(
                    "DRY RUN: would run {} hook for step '{}'",
                    hook_name,
                    diagnostic_identifier(step_id)
                );
                return true;
            }
            let rendered = ctx.render_shell(cmd);
            let env_vars = bash_env(ctx, self.program.borrow().as_deref());
            info!(
                "Running {} hook for step '{}'",
                hook_name,
                diagnostic_identifier(step_id)
            );
            if let Err(e) =
                self.adapter
                    .execute_bash_step(&rendered, &self.working_dir, Some(30), &env_vars)
            {
                self.terminal.observe(&e);
                warn!(
                    "{} hook failed for step '{}': {}",
                    hook_name,
                    diagnostic_identifier(step_id),
                    e
                );
                return false;
            }
        }
        true
    }

    fn open_audit_log(&self, recipe_name: &str) -> Option<std::fs::File> {
        log::debug!("open_audit_log: recipe_name={:?}", recipe_name);
        let dir = self.audit_dir.as_ref()?;
        audit::open_audit_log(dir, recipe_name)
    }

    /// Writes the step's audit entry. When an audit log is required and the
    /// entry cannot be written, marks the step failed and returns `true`.
    fn audit_entry_failed(&self, file: &Option<std::fs::File>, result: &mut StepResult) -> bool {
        if self.write_audit_entry(file, result) || !self.require_audit {
            return false;
        }
        result.status = StepStatus::Failed;
        result.error = if result.error.is_empty() {
            "audit log entry could not be written and an audit log is required".to_string()
        } else {
            format!(
                "{}; audit log entry could not be written and an audit log is required",
                result.error
            )
        };
        true
    }

    fn write_audit_entry(&self, file: &Option<std::fs::File>, result: &StepResult) -> bool {
        log::debug!(
            "write_audit_entry: step_id={:?}, status={:?}",
            result.step_id,
            result.status
        );
        audit::write_audit_entry(file, result)
    }

    /// Run a step and, when it was started, its `after`.
    fn execute_step(&self, step: &Step, ctx: &mut RecipeContext) -> StepResult {
        let mut ran = None;
        let mut result = self.execute_step_alone(step, ctx, &mut ran);
        if let Some(ran) = &ran {
            After {
                adapter: &self.adapter,
                working_dir: &self.working_dir,
                program: self.program.borrow().as_deref(),
                terminal: &self.terminal,
                diagnostics: &self.diagnostic_artifacts,
            }
            .run(step, ctx, ran, &mut result);
        }
        result
    }

    /// Run a step without its `after`. `ran` stays `None` unless the step
    /// passed its condition and its launch checks.
    fn execute_step_alone(
        &self,
        step: &Step,
        ctx: &mut RecipeContext,
        ran: &mut Option<Ran>,
    ) -> StepResult {
        let step_start = Instant::now();
        if let Some(error) = self.terminal.diagnostic() {
            return StepResult {
                step_id: step.id.clone(),
                status: StepStatus::Failed,
                output: String::new(),
                error,
                duration: Some(step_start.elapsed()),
                ..Default::default()
            };
        }

        if self.dry_run {
            info!(
                "DRY RUN: would execute step '{}'",
                diagnostic_identifier(&step.id)
            );
            after::dry_run(step);
            let output = if step.parse_json {
                serde_json::json!({"dry_run": true, "step": step.id}).to_string()
            } else {
                "[dry run]".to_string()
            };
            // Populate context placeholder so downstream steps can reference this output
            if let Some(ref output_key) = step.output {
                ctx.set(
                    output_key,
                    serde_json::Value::String("(dry-run)".to_string()),
                );
            }
            return StepResult {
                step_id: step.id.clone(),
                status: StepStatus::Skipped,
                output,
                error: String::new(),
                duration: Some(step_start.elapsed()),
                return_to: step.return_to.clone(),
                ..Default::default()
            };
        }

        // Evaluate condition
        if let Some(ref condition) = step.condition {
            match ctx.evaluate(condition) {
                Ok(true) => {}
                Ok(false) => {
                    info!(
                        "Skipping step '{}': condition is false",
                        diagnostic_identifier(&step.id)
                    );
                    return StepResult {
                        step_id: step.id.clone(),
                        status: StepStatus::Skipped,
                        output: String::new(),
                        error: String::new(),
                        duration: Some(step_start.elapsed()),
                        ..Default::default()
                    };
                }
                Err(e) => {
                    error!(
                        "Condition evaluation FAILED for step '{}': {}",
                        diagnostic_identifier(&step.id),
                        e
                    );
                    return StepResult {
                        step_id: step.id.clone(),
                        status: StepStatus::Failed,
                        output: String::new(),
                        error: format!("Condition error: {}", e),
                        duration: Some(step_start.elapsed()),
                        ..Default::default()
                    };
                }
            }
        }

        // Resolve the launch after every early return, so a step that never
        // launches reports no launch, and before the dispatch, so a value that
        // cannot travel fails the step rather than the spawn.
        //
        // A bash step is the one type that can never launch an agent, so it
        // has no launch to resolve, to validate or to record: `model:` and
        // `effort:` on a bash step stay as inert as they were before #219,
        // neither failing the step over a shape nothing reads nor appearing in
        // its record. Every other type keeps resolving — a recipe step's
        // resolved values are the ones its recovery launch would use.
        let launch = if step.effective_type() == StepType::Bash {
            ResolvedLaunch::default()
        } else {
            match ResolvedLaunch::resolve(
                step,
                ctx,
                self.program.borrow().as_deref(),
                self.adapter.agent_binary(),
            ) {
                Ok(launch) => launch,
                Err(e) => {
                    error!("{}", e);
                    return StepResult {
                        step_id: step.id.clone(),
                        status: StepStatus::Failed,
                        output: String::new(),
                        error: e.to_string(),
                        duration: Some(step_start.elapsed()),
                        ..Default::default()
                    };
                }
            }
        };
        let ran = ran.insert(Ran::default());
        // The record of a step that got this far. It names the turn whose
        // answer was `kept` or, for a failed step, the last turn.
        let record = |turns: &[AgentTurn], kept: Option<usize>, status, output, error| {
            let turn = match kept {
                Some(index) => turns.get(index),
                None => turns.last(),
            };
            let has_stand_ins = !launch.stand_ins.is_empty();
            let launched = turn.unwrap_or(&launch.step);
            // An agent step names its program only once it has launched one. A
            // recipe step has no turns; its program is that of the child run.
            let names_program = turn.is_some() || step.effective_type() == StepType::Recipe;
            StepResult {
                step_id: step.id.clone(),
                status,
                output,
                error,
                duration: Some(step_start.elapsed()),
                context_mode: launch.context_mode.map(|m| m.as_str().to_string()),
                model: launched.model.clone(),
                effort: launched.effort.clone(),
                agent_binary: launched.agent_binary.clone().filter(|_| names_program),
                turns: if has_stand_ins {
                    turns.to_vec()
                } else {
                    Vec::new()
                },
                answered_by: kept
                    .and(turn)
                    .filter(|_| has_stand_ins)
                    .map(|turn| turn.entry),
                return_to: None,
                after_failed: false,
            }
        };
        let failed = |turns: &[AgentTurn], error| {
            record(turns, None, StepStatus::Failed, String::new(), error)
        };

        // Execute the step
        let output = match self.dispatch_step(step, ctx, &launch, ran) {
            Ok(o) => {
                if o.len() > MAX_STEP_OUTPUT_BYTES
                    && self.adapter.name() == "codex"
                    && step.effective_type() == StepType::Agent
                {
                    return failed(
                        &ran.turns,
                        format!("Codex final output exceeds {MAX_STEP_OUTPUT_BYTES}-byte limit"),
                    );
                }
                if o.len() > MAX_STEP_OUTPUT_BYTES {
                    warn!(
                        "Step '{}' output truncated from {} to {} bytes",
                        diagnostic_identifier(&step.id),
                        o.len(),
                        MAX_STEP_OUTPUT_BYTES
                    );
                    crate::safe_truncate(&o, MAX_STEP_OUTPUT_BYTES).to_string()
                } else {
                    o
                }
            }
            Err(e) => {
                // Keep the quoted sub-recipe diagnostic convention. Generic
                // step errors also escape their identifier in Display.
                let diagnostic = if step.effective_type() == StepType::Recipe {
                    format!("Step {:?} failed: {}", e.step_id, e.message)
                } else {
                    e.to_string()
                };
                error!("{}", diagnostic);
                return failed(&ran.turns, diagnostic);
            }
        };

        // A worker may publish terminality during this admitted primary call.
        if let Some(error) = self.terminal.diagnostic() {
            return failed(&ran.turns, error);
        }
        // The last turn answered. A step that launched no agent has none.
        let mut kept = ran.turns.len().checked_sub(1);

        // Parse JSON if requested — retry once on failure.
        // When parse_json fails, respect continue_on_error: if set, complete
        // with raw output instead of failing the recipe (#2954).
        let (final_output, step_status, step_error) = if step.parse_json && !output.is_empty() {
            match parse_json_output(&output, &step.id) {
                Some(parsed) => (
                    serde_json::to_string(&parsed).unwrap_or_else(|_| output.clone()),
                    StepStatus::Completed,
                    String::new(),
                ),
                None => {
                    // Retry: re-execute with explicit JSON instruction
                    warn!(
                        "Step '{}': parse_json failed on first attempt. Retrying with JSON reminder.",
                        diagnostic_identifier(&step.id)
                    );
                    let retry_result =
                        self.retry_for_json(step, ctx, &launch, ran)
                            .and_then(|retry_output| {
                                parse_json_output(&retry_output, &step.id).map(|parsed| {
                                    info!(
                                        "Step '{}': parse_json succeeded on retry.",
                                        diagnostic_identifier(&step.id)
                                    );
                                    serde_json::to_string(&parsed).unwrap_or(retry_output)
                                })
                            });

                    if let Some(diagnostic) = self.terminal.diagnostic().as_ref() {
                        return failed(&ran.turns, diagnostic.clone());
                    }

                    match retry_result {
                        Some(parsed_output) => {
                            kept = ran.turns.len().checked_sub(1);
                            (parsed_output, StepStatus::Completed, String::new())
                        }
                        None => {
                            if step.parse_json_required {
                                error!(
                                    "Step '{}': parse_json failed (parse_json_required=true)",
                                    diagnostic_identifier(&step.id)
                                );
                                (
                                    String::new(),
                                    StepStatus::Failed,
                                    "parse_json failed: output is not valid JSON".to_string(),
                                )
                            } else {
                                warn!(
                                    "Step '{}': parse_json failed, using raw output (degraded)",
                                    diagnostic_identifier(&step.id)
                                );
                                (output, StepStatus::Degraded, String::new())
                            }
                        }
                    }
                }
            }
        } else {
            (output, StepStatus::Completed, String::new())
        };

        if step_status == StepStatus::Failed {
            kept = None;
        }
        let mut result = record(&ran.turns, kept, step_status, final_output, step_error);

        // Store output in context (only if step didn't fail; degraded steps store raw output)
        if result.status != StepStatus::Failed {
            store_output(ctx, step, &result);
        }

        // Auto-stage git changes after agent steps
        if step.effective_type() == StepType::Agent {
            self.maybe_auto_stage(step);
        }

        result.duration = Some(step_start.elapsed());
        result
    }

    fn dispatch_step(
        &self,
        step: &Step,
        ctx: &mut RecipeContext,
        launch: &ResolvedLaunch,
        ran: &mut Ran,
    ) -> Result<String, StepExecutionError> {
        log::debug!(
            "dispatch_step: step='{}', type={:?}",
            diagnostic_identifier(&step.id),
            step.effective_type()
        );
        if let Some(message) = self.terminal.diagnostic() {
            return Err(StepExecutionError {
                step_id: step.id.clone(),
                message,
            });
        }
        // Render working_dir through template engine so {{worktree_setup.worktree_path}} resolves
        let raw_working_dir = step.working_dir.as_deref().unwrap_or(&self.working_dir);
        let working_dir_rendered = ctx.render(raw_working_dir);
        let working_dir = working_dir_rendered.as_str();
        let st = step.effective_type();

        match st {
            StepType::Recipe => self.execute_sub_recipe(step, ctx, launch),
            StepType::Bash => {
                let rendered = ctx.render_shell(step.command.as_deref().unwrap_or(""));
                let env_vars = bash_env(ctx, self.program.borrow().as_deref());
                let executed =
                    self.adapter
                        .execute_bash_step(&rendered, working_dir, step.timeout, &env_vars);
                ran.process = executed.as_ref().map_or_else(ending, |_| Ending::Exited(0));
                executed
                    .map(|output| output.trim_end().to_string())
                    .map_err(|e| {
                        record_bash_diagnostic(&self.diagnostic_artifacts, &step.id, &e);
                        self.terminal.observe(&e);
                        StepExecutionError {
                            step_id: step.id.clone(),
                            message: format!("bash step failed: {:#}", e),
                        }
                    })
            }
            StepType::Agent => {
                let rendered_prompt = ctx.render(step.prompt.as_deref().unwrap_or(""));

                // Resolve agent system prompt if agent reference is provided
                let mut agent_name: Option<&str> = None;
                let mut agent_system_prompt: Option<String> = None;
                if let Some(ref agent_ref) = step.agent {
                    agent_name = Some(agent_ref.as_str());
                    match self.agent_resolver.resolve(agent_ref) {
                        Ok(content) => agent_system_prompt = Some(content),
                        Err(e) if !self.default_search => {
                            return Err(StepExecutionError {
                                step_id: step.id.clone(),
                                message: format!(
                                    "agent definition '{}' not resolved and default search is off: {}",
                                    agent_ref, e
                                ),
                            });
                        }
                        Err(AgentResolveError::NotFound { .. })
                        | Err(AgentResolveError::InvalidReference(_)) => {
                            warn!(
                                "Could not resolve agent '{}', proceeding without system prompt",
                                agent_ref
                            );
                        }
                    }
                }

                let agent_launch = AgentLaunch {
                    agent_name: agent_name.map(str::to_string),
                    system_prompt: agent_system_prompt,
                    mode: step.mode.clone(),
                    timeout: step.timeout,
                    ..launch.agent_launch(
                        &step.id,
                        rendered_prompt,
                        working_dir,
                        launch.context_mode,
                    )
                };
                self.run_agent(launch, agent_launch, ran)
                    .map_err(|e| StepExecutionError {
                        step_id: step.id.clone(),
                        message: format!("agent step failed: {:#}", e),
                    })
            }
        }
    }

    fn execute_sub_recipe(
        &self,
        step: &Step,
        ctx: &mut RecipeContext,
        launch: &ResolvedLaunch,
    ) -> Result<String, StepExecutionError> {
        log::debug!(
            "execute_sub_recipe: step='{}', depth={}",
            diagnostic_identifier(&step.id),
            self.depth.get()
        );
        let current_depth = self.depth.get();
        if current_depth >= self.max_depth.get() {
            return Err(StepExecutionError {
                step_id: step.id.clone(),
                message: format!(
                    "Maximum recipe recursion depth ({}) exceeded. Check for circular recipe references.",
                    self.max_depth.get()
                ),
            });
        }

        let raw_recipe_name = step.recipe.as_ref().ok_or_else(|| StepExecutionError {
            step_id: step.id.clone(),
            message: "Recipe step is missing the 'recipe' field".to_string(),
        })?;

        // #211: a name rendered from context can carry context values, so its
        // diagnostics omit the name and the nested parser and inheritance
        // detail, which can quote the selected file. A fixed name is recipe
        // text, so it and the underlying errors are reported in full.
        let rendered_name = crate::context::contains_template_expression(raw_recipe_name);
        // Resolve against incoming context, before applying child overrides.
        // Render once: substituted text must never become another expression.
        let recipe_name = ctx.render(raw_recipe_name);
        let shown_name = (!rendered_name).then_some(recipe_name.as_str());
        let label = shown_name.map_or_else(String::new, |name| format!(" '{name}'"));
        sub_recipe_paths::validate_sub_recipe_name(&recipe_name).map_err(|reason| {
            let name = shown_name.map_or_else(String::new, |name| format!(" {name:?}"));
            StepExecutionError {
                step_id: step.id.clone(),
                message: format!(
                    "Invalid resolved sub-recipe name{name}: {reason}. {}",
                    sub_recipe_paths::RECIPE_NAME_GUIDANCE
                ),
            }
        })?;

        // Use discovery module to find the recipe, falling back to local search dirs
        let path = self
            .find_recipe_path(&recipe_name)
            .ok_or_else(|| StepExecutionError {
                step_id: step.id.clone(),
                message: format!(
                    "Sub-recipe{label} not found. Searched the following directories (in order):\n{}",
                    self.sub_recipe_search_diagnostic()
                ),
            })?;

        let parser = RecipeParser::new();
        let mut sub_recipe =
            parser
                .parse_file(Path::new(&path))
                .map_err(|e| StepExecutionError {
                    step_id: step.id.clone(),
                    message: match shown_name {
                        Some(name) => format!("Failed to parse sub-recipe '{name}': {e}"),
                        None => "Failed to parse sub-recipe".to_string(),
                    },
                })?;

        // Resolve extends (single-level inheritance) if the sub-recipe uses it
        if sub_recipe.extends.is_some() {
            resolve_extends(&mut sub_recipe, &self.recipe_search_dirs).map_err(|e| {
                StepExecutionError {
                    step_id: step.id.clone(),
                    message: match shown_name {
                        Some(name) => {
                            format!("Failed to resolve extends for sub-recipe '{name}': {e}")
                        }
                        None => "Failed to resolve extends for sub-recipe".to_string(),
                    },
                }
            })?;
        }

        // Merge: current context + step-level sub_context overrides
        let mut merged = ctx.to_map();
        // What a return set to null, and what this step wrote in an earlier
        // pass, gives way to the child's default, so that the child does not
        // take its previous decision for a new one.
        merged.retain(|k, _| !(ctx.gives_way(k) && sub_recipe.context.contains_key(k)));
        // The child has these from its default or from the step's `context`.
        let mut parent = ctx.clone();
        let given = step.sub_context.iter().flat_map(|given| given.keys());
        for name in sub_recipe.context.keys().chain(given) {
            if ctx.gives_way(name) {
                parent.settle(name);
            }
        }
        if let Some(ref sub_ctx) = step.sub_context {
            for (k, v) in sub_ctx {
                let rendered_value = if let Value::String(s) = v {
                    let rendered = ctx.render(s);
                    Value::String(rendered)
                } else {
                    v.clone()
                };
                merged.insert(k.clone(), rendered_value);
            }
        }

        // Increment depth, execute, then restore
        self.depth.set(current_depth + 1);
        #[cfg(unix)]
        let previous_path = self.invocation_path.borrow().clone();
        #[cfg(unix)]
        let previous_source = self.recovery_source.replace(Some(PathBuf::from(&path)));
        #[cfg(unix)]
        if self.recovery.is_some() {
            *self.invocation_path.borrow_mut() =
                format!("{}/{}/{}", previous_path, step.id, sub_recipe.name);
        }
        // The child run has the step's program: its own, or the one it inherits.
        let previous_program = self.program.replace(launch.step.agent_binary.clone());
        let sub_result = self.execute_with_depth(&sub_recipe, Some(merged), &mut parent);
        self.program.replace(previous_program);
        #[cfg(unix)]
        {
            *self.invocation_path.borrow_mut() = previous_path;
            *self.recovery_source.borrow_mut() = previous_source;
        }
        self.depth.set(current_depth);

        if !sub_result.success {
            let failure_summary = self.describe_sub_recipe_failure(&sub_result);
            if step.recovery_on_failure && !self.terminal.is_terminal() {
                let working_dir = step.working_dir.as_deref().unwrap_or(&self.working_dir);
                let recovery_prompt = format!(
                    "Sub-recipe '{}' failed.\n{}\n\n\
                     Attempt to complete the remaining work. If you succeed, end with 'STATUS: COMPLETE'. \
                     If recovery is impossible, explain why.",
                    recipe_name, failure_summary
                );

                // The recovery call works on the step's behalf, so it keeps the
                // step's rendered program, model and effort rather than falling
                // back to the launcher default.
                //
                // It is never started lightweight: it has to reason about a
                // failure it was not given the context for. Passing `None`
                // here says so at the launch, rather than leaving it to the
                // parse-time rule that a recipe step cannot declare a context
                // mode at all.
                let recovery = self.run_agent(
                    launch,
                    launch.agent_launch(&step.id, recovery_prompt, working_dir, None),
                    // The process of a recovery is not the step's own.
                    &mut Ran::default(),
                );
                match recovery {
                    Ok(output)
                        if !self.terminal.is_terminal()
                            && (output.to_lowercase().contains("status: complete")
                                || output.to_lowercase().contains("recovered")) =>
                    {
                        info!("Sub-recipe{label} recovered via agent");
                        // The child did not end, so what it set in an earlier
                        // pass is no decision of this one. Other names stay.
                        let mut names: BTreeSet<_> = names_handed_to_child(step).collect();
                        let known =
                            self.names_set_by(&sub_recipe, &mut BTreeSet::new(), &mut names);
                        ctx.clear_earlier(known.then_some(&names));
                        return Ok(output);
                    }
                    _ => {
                        let mut message = format!(
                            "Sub-recipe{label} failed and agentic recovery was unsuccessful.\n{}",
                            failure_summary
                        );
                        if let Some(diagnostic) = self.terminal.diagnostic().as_ref() {
                            message.push('\n');
                            message.push_str(diagnostic);
                        }
                        return Err(StepExecutionError {
                            step_id: step.id.clone(),
                            message,
                        });
                    }
                }
            }

            return Err(StepExecutionError {
                step_id: step.id.clone(),
                message: format!("Sub-recipe{label} failed.\n{}", failure_summary),
            });
        }

        // Merge sub-recipe context back into parent. A child that counts its
        // own passes keeps their number to itself.
        let counts_passes = Returns::new(&sub_recipe).is_some();
        for (k, v) in &sub_result.context {
            if ctx.data().get(k) != Some(v) && !(counts_passes && k == PASS_VARIABLE) {
                ctx.set(k, v.clone());
            }
        }
        ctx.settle_as(&parent);

        info!(
            "Sub-recipe{label} completed successfully (depth {})",
            current_depth + 1
        );
        Ok(format!("{}", sub_result))
    }

    /// Collect the names that `recipe` can set in the context of the step that
    /// starts it, with those of the recipes that it starts. Returns `false` when
    /// one of these cannot be read, or is named only when its step runs.
    fn names_set_by(
        &self,
        recipe: &Recipe,
        seen: &mut BTreeSet<String>,
        names: &mut BTreeSet<String>,
    ) -> bool {
        names.extend(recipe.context.keys().cloned());
        recipe.steps.iter().all(|step| {
            if let Some(output) = &step.output {
                names.extend([output.clone(), format!("{output}_answered_by")]);
            }
            let Some(name) = &step.recipe else {
                return true;
            };
            names.extend(names_handed_to_child(step));
            if crate::context::contains_template_expression(name) {
                return false;
            }
            if !seen.insert(name.clone()) {
                return true;
            }
            let child = self.find_recipe_path(name).and_then(|path| {
                let mut child = RecipeParser::new().parse_file(Path::new(&path)).ok()?;
                if child.extends.is_some() {
                    resolve_extends(&mut child, &self.recipe_search_dirs).ok()?;
                }
                Some(child)
            });
            child.is_some_and(|child| self.names_set_by(&child, seen, names))
        })
    }

    fn describe_sub_recipe_failure(&self, sub_result: &RecipeResult) -> String {
        log::debug!(
            "describe_sub_recipe_failure: recipe='{}'",
            diagnostic_identifier(&sub_result.recipe_name)
        );
        let failed: Vec<String> = sub_result
            .step_results
            .iter()
            .filter(|r| r.status == StepStatus::Failed)
            .map(|r| {
                let (detail_source, detail) = if !r.error.trim().is_empty() {
                    ("error", r.error.trim().to_string())
                } else if !r.output.trim().is_empty() {
                    (
                        "output tail",
                        crate::safe_tail(r.output.trim(), 200).to_string(),
                    )
                } else {
                    ("no detail", "no additional detail".to_string())
                };
                format!(
                    "- {} [{}]: {}",
                    diagnostic_identifier(&r.step_id),
                    detail_source,
                    detail
                )
            })
            .collect();
        let completed: Vec<String> = sub_result
            .step_results
            .iter()
            .filter(|r| r.status == StepStatus::Completed)
            .map(|r| diagnostic_identifier(&r.step_id))
            .collect();

        let mut sections: Vec<String> = Vec::new();
        if !failed.is_empty() {
            sections.push(format!("Failed steps:\n{}", failed.join("\n")));
        }
        if !completed.is_empty() {
            sections.push(format!("Completed steps: {}", completed.join(", ")));
        }
        if sections.is_empty() {
            "No child step details captured.".to_string()
        } else {
            sections.join("\n")
        }
    }

    /// Execute a recipe at the current recursion depth.
    ///
    /// Delegates to the shared `run_steps()` implementation. Unlike `execute()`,
    /// this skips extends resolution and recursion limit setup (already done by caller).
    fn execute_with_depth(
        &self,
        recipe: &Recipe,
        user_context: Option<HashMap<String, Value>>,
        parent: &mut RecipeContext,
    ) -> RecipeResult {
        log::debug!(
            "execute_with_depth: recipe='{}', depth={}",
            diagnostic_identifier(&recipe.name),
            self.depth.get()
        );
        self.run_steps(recipe, user_context, Some(parent))
    }

    fn find_recipe_path(&self, name: &str) -> Option<String> {
        log::debug!("find_recipe_path: searching for recipe");
        // Security: reject names with path separators / parent-dir markers
        // before any filesystem resolution. Failures bubble up as part of
        // the Zero-BS diagnostic emitted by the caller.
        if let Err(reason) = sub_recipe_paths::validate_sub_recipe_name(name) {
            log::warn!(
                "find_recipe_path: rejecting unsafe sub-recipe name: {}",
                reason
            );
            return None;
        }

        // 1. Explicit user-provided search dirs win first (matches the prior
        //    behavior; preserves -R / --recipe-dir override semantics).
        if !self.recipe_search_dirs.is_empty()
            && let Some(path) = discovery::find_recipe(name, Some(&self.recipe_search_dirs))
        {
            return Some(path.display().to_string());
        }

        // With default search off, only the explicit directories count.
        if !self.default_search {
            return None;
        }

        // 2. Anchored search: recipe-local → working_dir → walk-up to .git.
        //    These dirs are computed from the runner's `working_dir` (-C
        //    arg) rather than the subprocess cwd, so resolution is stable
        //    regardless of how `recipe-runner-rs` was invoked.
        let anchored = sub_recipe_paths::anchored_search_dirs(
            self.recipe_origin_dir.as_deref(),
            Path::new(&self.working_dir),
        );
        if !anchored.is_empty()
            && let Some(path) = discovery::find_recipe(name, Some(&anchored))
        {
            // Defense in depth: ensure the resolved file physically lives
            // within one of the anchored roots, so a symlink in those roots
            // cannot be used to read an arbitrary file off the filesystem.
            if sub_recipe_paths::is_within_any(&path, &anchored) {
                return Some(path.display().to_string());
            }
            log::warn!("find_recipe_path: rejecting candidate outside anchored search roots");
        }

        // 3. Fall back to discovery module's default search dirs
        //    (~/.amplihack, $AMPLIHACK_HOME, etc.).
        if let Some(path) = discovery::find_recipe(name, None) {
            return Some(path.display().to_string());
        }

        None
    }

    /// Build the human-readable list of directories that were consulted while
    /// trying to resolve a sub-recipe. Used to produce a Zero-BS diagnostic
    /// when resolution fails — the user must be told exactly where we looked
    /// (paths only; no raw env-var values, to avoid leaking secrets).
    fn sub_recipe_search_diagnostic(&self) -> String {
        let mut all: Vec<PathBuf> = Vec::new();
        all.extend(self.recipe_search_dirs.iter().cloned());
        if !self.default_search {
            return Self::format_search_dirs(all)
                + "  (default search is off: no anchored or default locations)\n";
        }
        all.extend(sub_recipe_paths::anchored_search_dirs(
            self.recipe_origin_dir.as_deref(),
            Path::new(&self.working_dir),
        ));
        // The discovery module's defaults are private, but their contents
        // are stable and documented; enumerate them here so the diagnostic
        // is complete without exposing internal helpers.
        if let Some(home) = dirs::home_dir() {
            all.push(
                home.join(".amplihack")
                    .join("amplifier-bundle")
                    .join("recipes"),
            );
            all.push(home.join(".amplihack").join(".claude").join("recipes"));
        }
        if let Ok(amplihack_home) = std::env::var("AMPLIHACK_HOME")
            && !amplihack_home.is_empty()
        {
            all.push(
                PathBuf::from(amplihack_home)
                    .join("amplifier-bundle")
                    .join("recipes"),
            );
        }
        all.push(PathBuf::from("amplifier-bundle").join("recipes"));
        all.push(
            PathBuf::from("src")
                .join("amplihack")
                .join("amplifier-bundle")
                .join("recipes"),
        );
        all.push(PathBuf::from(".claude").join("recipes"));
        Self::format_search_dirs(all)
    }

    /// One `  - <dir>` line per directory, de-duplicated in order, marking
    /// directories that do not exist.
    fn format_search_dirs(all: Vec<PathBuf>) -> String {
        let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        let mut lines = String::new();
        for d in all {
            if seen.insert(d.clone()) {
                lines.push_str("  - ");
                lines.push_str(&d.display().to_string());
                if !d.is_dir() {
                    lines.push_str(" (does not exist)");
                }
                lines.push('\n');
            }
        }
        lines
    }

    /// Retry an agent step with an explicit JSON-only instruction.
    fn retry_for_json(
        &self,
        step: &Step,
        ctx: &mut RecipeContext,
        launch: &ResolvedLaunch,
        ran: &mut Ran,
    ) -> Option<String> {
        log::debug!("retry_for_json: step='{}'", diagnostic_identifier(&step.id));
        if self.terminal.is_terminal() || step.effective_type() != StepType::Agent {
            return None; // No pending repair after terminal observation
        }

        let original_prompt = step.prompt.as_deref().unwrap_or("");
        let retry_prompt = format!(
            "{}\n\nIMPORTANT: Your previous response was not valid JSON. \
             Return ONLY a valid JSON object. No markdown fences, no explanation, \
             no text before or after. Just the raw JSON object starting with {{ and ending with }}.",
            original_prompt
        );

        let result = if self.adapter.name() == "codex" {
            let mut repair_step = step.clone();
            repair_step.prompt = Some(retry_prompt);
            self.dispatch_step(&repair_step, ctx, launch, ran)
                .map_err(anyhow::Error::new)
        } else {
            // The repair call is the same step's work, so it inherits the
            // step's whole declaration — model, effort and context mode — as
            // the Codex path above does by re-dispatching a copy of the step.
            // It starts with the entry that gave the answer.
            self.run_agent(
                launch,
                launch.agent_launch(
                    &step.id,
                    ctx.render(&retry_prompt),
                    step.working_dir.as_deref().unwrap_or(&self.working_dir),
                    launch.context_mode,
                ),
                ran,
            )
        };
        match result {
            Ok(output) => Some(output),
            Err(e) => {
                warn!(
                    "Retry for step '{}' failed: {}",
                    diagnostic_identifier(&step.id),
                    e
                );
                None
            }
        }
    }

    fn maybe_auto_stage(&self, step: &Step) {
        log::debug!(
            "maybe_auto_stage: step='{}', auto_stage={:?}",
            diagnostic_identifier(&step.id),
            step.auto_stage
        );
        // A step can opt out of staging, but cannot opt in when the runner has
        // staging turned off (for example with --no-auto-stage).
        let should_stage = self.auto_stage && step.auto_stage.unwrap_or(true);
        if !should_stage {
            return;
        }

        let working_dir = step.working_dir.as_deref().unwrap_or(&self.working_dir);
        if let Some(staged) = git_stage_all(working_dir) {
            let count = staged.lines().count();
            info!(
                "Auto-staged {} file(s) after step '{}'",
                count,
                diagnostic_identifier(&step.id)
            );
        }
    }

    /// Execute a group of steps that share the same `parallel_group`.
    ///
    /// Bash steps run concurrently via `std::thread::scope`; non-bash steps
    /// (agent, recipe) fall back to sequential execution within the group
    /// since adapters may not be thread-safe for those step types.
    fn execute_parallel_group(
        &self,
        steps: &[&Step],
        _recipe: &Recipe,
        ctx: &RecipeContext,
        _listener: &dyn ExecutionListener,
    ) -> Vec<(usize, StepResult)> {
        log::debug!("execute_parallel_group: {} steps", steps.len());
        if steps.len() > MAX_PARALLEL_STEPS {
            warn!(
                "Parallel group has {} steps (limit {}); excess steps will run sequentially",
                steps.len(),
                MAX_PARALLEL_STEPS
            );
        }
        let adapter = &self.adapter;
        let default_wd = self.working_dir.as_str();
        let dry_run = self.dry_run;
        let mut results: Vec<Option<StepResult>> = vec![None; steps.len()];
        if self.terminal.is_terminal() {
            let mut ctx_clone = ctx.clone();
            return vec![(0, self.execute_step(steps[0], &mut ctx_clone))];
        }
        let terminal = &self.terminal;
        let diagnostics = &self.diagnostic_artifacts;
        let program = self.program.borrow().clone();
        let program = program.as_deref();

        std::thread::scope(|s| {
            let mut handles = Vec::new();

            for (idx, step) in steps.iter().enumerate() {
                if self.terminal.is_terminal() {
                    break;
                }
                if self.should_skip_by_tags(step) {
                    results[idx] = Some(StepResult {
                        step_id: step.id.clone(),
                        status: StepStatus::Skipped,
                        output: String::new(),
                        error: String::new(),
                        duration: None,
                        ..Default::default()
                    });
                    continue;
                }

                if step.effective_type() == StepType::Bash && handles.len() < MAX_PARALLEL_STEPS {
                    let ctx_clone = ctx.clone();
                    #[cfg(unix)]
                    let recovery_client = self
                        .recovery
                        .as_ref()
                        .map(|c| c.attach(format!("{}/{}", self.invocation_path.borrow(), step.id)))
                        .transpose();
                    #[cfg(unix)]
                    let recovery_owner = self.recovery.clone();
                    let handle = s.spawn(move || {
                        #[cfg(unix)]
                        let _scope = match recovery_client {
                            Ok(client) => crate::recovery::ipc::enter_owned(client, recovery_owner),
                            Err(error) => return recovery_failure(step, error).into(),
                        };
                        Self::execute_bash_step_parallel(
                            step,
                            &ctx_clone,
                            adapter,
                            default_wd,
                            dry_run,
                            program,
                            terminal,
                            diagnostics,
                        )
                    });
                    handles.push((idx, handle));
                } else {
                    // Non-bash steps or excess parallel steps fall back to sequential
                    let mut ctx_clone = ctx.clone();
                    #[cfg(unix)]
                    let _scope = match self.recovery_scope(step) {
                        Ok(scope) => scope,
                        Err(error) => {
                            results[idx] = Some(recovery_failure(step, error));
                            continue;
                        }
                    };
                    let result = self.execute_step(step, &mut ctx_clone);
                    results[idx] = Some(result);
                }
            }

            for (idx, handle) in handles {
                match handle.join() {
                    Ok(outcome) => {
                        self.terminal.merge(outcome.terminal);
                        results[idx] = Some(outcome.result);
                    }
                    Err(panic_info) => {
                        let panic_msg = if let Some(s) = panic_info.downcast_ref::<String>() {
                            s.clone()
                        } else if let Some(s) = panic_info.downcast_ref::<&str>() {
                            s.to_string()
                        } else {
                            "unknown panic".to_string()
                        };
                        log::error!(
                            "Thread panicked during parallel step '{}': {}",
                            steps[idx].id,
                            panic_msg
                        );
                        results[idx] = Some(StepResult {
                            step_id: steps[idx].id.clone(),
                            status: StepStatus::Failed,
                            output: String::new(),
                            error: format!(
                                "Thread panicked during parallel execution: {}",
                                panic_msg
                            ),
                            duration: None,
                            ..Default::default()
                        });
                    }
                }
            }
        });

        results
            .into_iter()
            .enumerate()
            .filter_map(|(idx, result)| result.map(|result| (idx, result)))
            .collect()
    }

    /// Execute a single bash step in a parallel context without `&mut RecipeContext`.
    #[allow(clippy::too_many_arguments)]
    fn execute_bash_step_parallel(
        step: &Step,
        ctx: &RecipeContext,
        adapter: &A,
        default_working_dir: &str,
        dry_run: bool,
        program: Option<&str>,
        terminal: &TerminalState,
        diagnostics: &Mutex<Vec<DiagnosticArtifact>>,
    ) -> ParallelOutcome {
        log::debug!(
            "execute_bash_step_parallel: step='{}', dry_run={}",
            diagnostic_identifier(&step.id),
            dry_run
        );
        let step_start = Instant::now();

        if dry_run {
            after::dry_run(step);
            return StepResult {
                step_id: step.id.clone(),
                status: StepStatus::Skipped,
                output: "(dry-run)".to_string(),
                error: String::new(),
                duration: Some(step_start.elapsed()),
                ..Default::default()
            }
            .into();
        }

        if let Some(ref condition) = step.condition {
            match ctx.evaluate(condition) {
                Ok(true) => {}
                Ok(false) => {
                    return StepResult {
                        step_id: step.id.clone(),
                        status: StepStatus::Skipped,
                        output: String::new(),
                        error: String::new(),
                        duration: Some(step_start.elapsed()),
                        ..Default::default()
                    }
                    .into();
                }
                Err(e) => {
                    return StepResult {
                        step_id: step.id.clone(),
                        status: StepStatus::Failed,
                        output: String::new(),
                        error: format!("Condition error: {}", e),
                        duration: Some(step_start.elapsed()),
                        ..Default::default()
                    }
                    .into();
                }
            }
        }

        let rendered = ctx.render_shell(step.command.as_deref().unwrap_or(""));
        let env_vars = bash_env(ctx, program);
        let working_dir = step.working_dir.as_deref().unwrap_or(default_working_dir);

        let mut failure = None;
        let executed = adapter.execute_bash_step(&rendered, working_dir, step.timeout, &env_vars);
        let ran = Ran {
            process: executed.as_ref().map_or_else(ending, |_| Ending::Exited(0)),
            ..Default::default()
        };
        let mut result = match executed {
            Ok(raw_output) => {
                // Strip trailing whitespace/newlines from bash output so that
                // condition comparisons like `count != '1'` work correctly.
                let output = raw_output.trim_end().to_string();
                // Apply parse_json if requested
                let (final_output, status, error) = if step.parse_json && !output.is_empty() {
                    match parse_json_output(&output, &step.id) {
                        Some(parsed) => (
                            serde_json::to_string(&parsed).unwrap_or(output),
                            StepStatus::Completed,
                            String::new(),
                        ),
                        None => {
                            if step.parse_json_required {
                                (
                                    String::new(),
                                    StepStatus::Failed,
                                    "parse_json failed: output is not valid JSON".to_string(),
                                )
                            } else {
                                warn!(
                                    "Step '{}': parse_json failed on bash step, using raw output (degraded)",
                                    diagnostic_identifier(&step.id)
                                );
                                (output, StepStatus::Degraded, String::new())
                            }
                        }
                    }
                } else {
                    (output, StepStatus::Completed, String::new())
                };
                StepResult {
                    step_id: step.id.clone(),
                    status,
                    output: final_output,
                    error,
                    duration: Some(step_start.elapsed()),
                    ..Default::default()
                }
            }
            Err(e) => {
                record_bash_diagnostic(diagnostics, &step.id, &e);
                failure = TerminalFailure::classify(&e);
                terminal.merge(failure.clone());
                // Test-only acknowledgment at the actual worker error conversion.
                // Publication precedes this acknowledgment and owner joins.
                #[cfg(test)]
                cleanup_test_observer::converted();
                StepResult {
                    step_id: step.id.clone(),
                    status: StepStatus::Failed,
                    output: String::new(),
                    error: format!("{e:#}"),
                    duration: Some(step_start.elapsed()),
                    ..Default::default()
                }
            }
        };
        if step.after.is_some() {
            // The group stores its outputs once all of it has ended.
            let mut ctx = ctx.clone();
            if result.status != StepStatus::Failed {
                store_output(&mut ctx, step, &result);
            }
            After {
                adapter,
                working_dir: default_working_dir,
                program,
                terminal,
                diagnostics,
            }
            .run(step, &ctx, &ran, &mut result);
        }
        ParallelOutcome {
            result,
            terminal: failure,
        }
    }
}

/// Validate context variables against the recipe's context_validation rules.
/// Returns a list of error messages (empty = all valid).
fn validate_context(rules: &HashMap<String, String>, ctx: &HashMap<String, Value>) -> Vec<String> {
    let mut errors = Vec::new();
    for (var_name, rule) in rules {
        let value = ctx.get(var_name);
        match rule.as_str() {
            "nonempty" => {
                let is_empty = match value {
                    None => true,
                    Some(Value::Null) => true,
                    Some(Value::String(s)) => s.trim().is_empty(),
                    _ => false,
                };
                if is_empty {
                    errors.push(format!(
                        "  ✗ '{}' is required but empty or missing",
                        var_name
                    ));
                }
            }
            "git_repo" => {
                let path = match value {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    _ => {
                        errors.push(format!(
                            "  ✗ '{}' is required (must be a git repo path)",
                            var_name
                        ));
                        continue;
                    }
                };
                let resolved = if path == "." {
                    std::env::current_dir()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| ".".to_string())
                } else {
                    path.clone()
                };
                if !std::path::Path::new(&resolved).is_dir() {
                    errors.push(format!("  ✗ '{}' path does not exist", var_name));
                } else if !std::path::Path::new(&resolved).join(".git").exists()
                    && git_for_given_dir()
                        .current_dir(&resolved)
                        .args(["rev-parse", "--git-dir"])
                        .output()
                        .map(|o| !o.status.success())
                        .unwrap_or(true)
                {
                    errors.push(format!("  ✗ '{}' path is not a git repository", var_name));
                }
            }
            "path" => match value {
                Some(Value::String(s)) if !s.is_empty() => {
                    if !std::path::Path::new(s.as_str()).exists() {
                        errors.push(format!("  ✗ '{}' path does not exist", var_name));
                    }
                }
                _ => {
                    errors.push(format!(
                        "  ✗ '{}' is required (must be a valid path)",
                        var_name
                    ));
                }
            },
            "optional" | "" => {} // no validation
            other => {
                log::warn!(
                    "Unknown context_validation type '{}' for '{}'",
                    other,
                    var_name
                );
            }
        }
    }
    errors
}

/// Environment variables that make git use a repository other than the one
/// containing its working directory. Git sets GIT_DIR for hooks that run in a
/// worktree, as an absolute path, so a runner started from such a hook would
/// otherwise stage in, and validate against, the hook's repository.
const GIT_LOCATION_VARS: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"];

/// A `git` command that finds its repository from its working directory (or
/// `-C`), not from GIT_DIR, GIT_WORK_TREE or GIT_INDEX_FILE in the runner's
/// environment.
fn git_for_given_dir() -> Command {
    let mut command = Command::new("git");
    for name in GIT_LOCATION_VARS {
        command.env_remove(name);
    }
    command
}

fn git_stage_all(working_dir: &str) -> Option<String> {
    log::debug!("git_stage_all: working_dir={:?}", working_dir);
    let result = git_for_given_dir()
        .args(["add", "-A"])
        .current_dir(working_dir)
        .output()
        .ok()?;

    if !result.status.success() {
        return None;
    }

    let diff = git_for_given_dir()
        .args(["diff", "--cached", "--name-only"])
        .current_dir(working_dir)
        .output()
        .ok()?;

    let staged = String::from_utf8_lossy(&diff.stdout).trim().to_string();
    if staged.is_empty() {
        None
    } else {
        Some(staged)
    }
}

fn chrono_now() -> String {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = duration.as_secs();
    let hours = (secs / 3600) % 24;
    let mins = (secs / 60) % 60;
    let s = secs % 60;
    format!("{:02}:{:02}:{:02}Z", hours, mins, s)
}

/// Note the names that the members of a parallel group wrote.
fn note_group(
    returns: &mut Option<Returns>,
    start: usize,
    steps: &[&Step],
    results: &[StepResult],
    ctx: &mut RecipeContext,
) {
    let Some(returns) = returns else {
        return;
    };
    let before = ctx.clone();
    for (offset, step) in steps.iter().enumerate() {
        if let Some(result) = results.iter().find(|result| result.step_id == step.id) {
            returns.ended(start + offset, result.status, &before, ctx);
        }
    }
}

fn completed_ids(results: &[StepResult]) -> impl Iterator<Item = String> + '_ {
    results
        .iter()
        .filter(|r| r.status == StepStatus::Completed)
        .map(|r| r.step_id.clone())
}

fn save_checkpoint(
    recipe: &Recipe,
    completed_steps: Vec<String>,
    ctx: &RecipeContext,
    returns: Option<&Returns>,
) {
    let checkpoint = crate::models::RecipeCheckpoint {
        recipe_name: recipe.name.clone(),
        completed_steps,
        context: ctx.data().clone(),
        timestamp: chrono_now(),
        written_by: returns.map(|r| r.written_by(ctx)).unwrap_or_default(),
    };
    if let Err(e) = checkpoint.save(&recipe.name) {
        warn!("Failed to save checkpoint: {}", e);
    }
}

#[cfg(unix)]
fn recovery_failure(step: &Step, error: anyhow::Error) -> StepResult {
    StepResult {
        step_id: step.id.clone(),
        status: StepStatus::Failed,
        output: String::new(),
        error: format!("durable recovery failed: {error}"),
        duration: None,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::Adapter;

    #[test]
    fn failed_stdout_records_reset_on_public_execute_including_early_return() {
        use crate::adapters::cli_subprocess::CLISubprocessAdapter;
        let root = tempfile::tempdir().unwrap();
        let runner = RecipeRunner::new(
            CLISubprocessAdapter::new()
                .with_env_allow([
                    "HOME",
                    "TMPDIR",
                    "XDG_CONFIG_HOME",
                    "XDG_CACHE_HOME",
                    "PATH",
                ])
                .with_log_dir(root.path()),
        )
        .with_working_dir(root.path().to_str().unwrap())
        .with_auto_stage(false);
        let failure = RecipeParser::new().parse("name: probe\nsteps:\n  - id: failure\n    type: bash\n    command: printf 'private bytes'; exit 7\n").unwrap();
        for _ in 0..2 {
            let result = runner.execute(&failure, None);
            assert!(!result.success);
            let records = runner.diagnostic_artifacts();
            assert_eq!(
                records.len(),
                1,
                "fresh invocation must replace previous records"
            );
            assert_eq!(records[0].step_id, "failure");
            assert_eq!(
                std::fs::read(records[0].diagnostic.path.as_ref().unwrap()).unwrap(),
                b"private bytes"
            );
            assert!(!result.to_string().contains("amplihack-failed-bash-stdout"));
            assert!(
                !serde_json::to_string(&result.context)
                    .unwrap()
                    .contains("amplihack-failed-bash-stdout")
            );
        }
        let invalid = RecipeParser::new().parse("name: invalid\ncontext_validation:\n  required: nonempty\nsteps:\n  - id: unused\n    type: bash\n    command: true\n").unwrap();
        assert!(!runner.execute(&invalid, None).success);
        assert!(
            runner.diagnostic_artifacts().is_empty(),
            "early return must also reset records"
        );
        let success = RecipeParser::new().parse("name: success\nsteps:\n  - id: ok\n    type: bash\n    command: printf 'ordinary output'\n").unwrap();
        assert!(runner.execute(&success, None).success);
        assert!(runner.diagnostic_artifacts().is_empty());
    }

    #[test]
    fn failed_stdout_metadata_does_not_change_context_environment_or_result_display() {
        use crate::adapters::cli_subprocess::CLISubprocessAdapter;
        let root = tempfile::tempdir().unwrap();
        let runner = RecipeRunner::new(
            CLISubprocessAdapter::new()
                .with_env_allow([
                    "HOME",
                    "TMPDIR",
                    "XDG_CONFIG_HOME",
                    "XDG_CACHE_HOME",
                    "PATH",
                ])
                .with_log_dir(root.path()),
        )
        .with_working_dir(root.path().to_str().unwrap())
        .with_auto_stage(false);
        let document = "name: probe\ncontext:\n  sentinel: unchanged\n  amplihack_tree_id: fixture-tree\nsteps:\n  - id: failure\n    type: bash\n    command: PAYLOAD; exit 7\n    fatal: false\n  - id: after\n    type: bash\n    command: /usr/bin/env | /usr/bin/sort\n";
        let mut baseline = runner.execute(
            &RecipeParser::new()
                .parse(&document.replace("PAYLOAD", "true"))
                .unwrap(),
            None,
        );
        let mut candidate = runner.execute(
            &RecipeParser::new()
                .parse(&document.replace("PAYLOAD", "printf 'private bytes'"))
                .unwrap(),
            None,
        );
        assert!(candidate.success);
        assert_eq!(runner.diagnostic_artifacts().len(), 1);
        assert_eq!(candidate.context, baseline.context);
        assert_eq!(
            candidate.step_results[1].output,
            baseline.step_results[1].output
        );
        assert_eq!(
            candidate.step_results[0].error,
            baseline.step_results[0].error
        );
        baseline.duration = None;
        candidate.duration = None;
        for step in baseline
            .step_results
            .iter_mut()
            .chain(candidate.step_results.iter_mut())
        {
            step.duration = None;
        }
        assert_eq!(candidate.to_string(), baseline.to_string());
    }

    struct MockAdapter;

    impl Adapter for MockAdapter {
        fn execute_agent_step(
            &self,
            prompt: &str,
            _agent_name: Option<&str>,
            _system_prompt: Option<&str>,
            _mode: Option<&str>,
            _working_dir: &str,
            _model: Option<&str>,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            if prompt.starts_with("Sub-recipe '") {
                return Ok("STATUS: COMPLETE".to_string());
            }
            if prompt == "ordinary failure" {
                anyhow::bail!("Codex exec cancelled by signal 15 (ordinary diagnostic text)");
            }
            Ok(format!(
                "Agent response for: {}",
                &prompt[..prompt.len().min(50)]
            ))
        }

        fn execute_bash_step(
            &self,
            command: &str,
            _working_dir: &str,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            Ok(format!("Bash output for: {}", command))
        }

        fn is_available(&self) -> bool {
            true
        }
        fn name(&self) -> &str {
            "mock"
        }
    }

    struct EnvCaptureAdapter(std::sync::Mutex<Option<HashMap<String, String>>>);

    impl Adapter for EnvCaptureAdapter {
        fn execute_agent_step(
            &self,
            _prompt: &str,
            _agent_name: Option<&str>,
            _system_prompt: Option<&str>,
            _mode: Option<&str>,
            _working_dir: &str,
            _model: Option<&str>,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            anyhow::bail!("agent execution is not used by this test")
        }

        fn execute_bash_step(
            &self,
            _command: &str,
            _working_dir: &str,
            _timeout: Option<u64>,
            extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            *self.0.lock().unwrap() = Some(extra_env.clone());
            Ok("not-json".to_string())
        }

        fn is_available(&self) -> bool {
            true
        }

        fn name(&self) -> &str {
            "env-capture"
        }
    }

    struct ResetEnvBudget;

    impl Drop for ResetEnvBudget {
        fn drop(&mut self) {
            crate::context::clear_env_byte_budget_for_test();
        }
    }

    #[test]
    fn required_json_failure_with_tiny_budget_passes_full_env() {
        // #130: a tiny budget no longer swaps the env for AMPLIHACK_CONTEXT_FILE;
        // the adapter receives every var and handles oversize itself.
        let _budget_lock = crate::context::ENV_BUDGET_TEST_LOCK.lock().unwrap();
        crate::context::set_env_byte_budget_for_test(1);
        let _reset = ResetEnvBudget;
        let recipe = RecipeParser::new()
            .parse(
                "name: invalid-json\nsteps:\n  - id: parse\n    type: bash\n    command: echo invalid\n    parse_json: true\n    parse_json_required: true\n    parallel_group: cleanup\n",
            )
            .unwrap();
        let context = RecipeContext::new(HashMap::from([(
            "large".to_string(),
            Value::String("x".repeat(8192)),
        )]));
        let adapter = EnvCaptureAdapter(std::sync::Mutex::new(None));

        let outcome = RecipeRunner::execute_bash_step_parallel(
            &recipe.steps[0],
            &context,
            &adapter,
            ".",
            false,
            None,
            &TerminalState::default(),
            &Mutex::new(Vec::new()),
        );

        assert_eq!(outcome.result.status, StepStatus::Failed);
        assert!(outcome.result.error.contains("parse_json failed"));
        let env = adapter.0.lock().unwrap().clone().unwrap();
        assert!(!env.contains_key("AMPLIHACK_CONTEXT_FILE"));
        assert_eq!(env.get("RECIPE_VAR_large").map(String::len), Some(8192));
        assert_eq!(env.get("LARGE").map(String::len), Some(8192));
    }

    #[cfg(target_os = "linux")]
    fn sha256_hex(s: &str) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(s.as_bytes()))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn large_step_output_reaches_the_next_bash_step_byte_for_byte() {
        // T2 (#130): a 200 KiB step output followed by a bash step that reads
        // it through RECIPE_VAR_<name> and its legacy alias. Before the fix the
        // second step died with `Argument list too long (os error 7)`.
        let _budget_lock = crate::context::ENV_BUDGET_TEST_LOCK.lock().unwrap();
        crate::context::clear_env_byte_budget_for_test();
        let unit = "abcdefghijklmnopqrstuvwxyz0123456789\n";
        let produced = unit.repeat(204_800 / unit.len() + 1)[..204_800].to_string();
        // The runner trims captured step output.
        let expected = sha256_hex(produced.trim());

        let recipe = RecipeParser::new()
            .parse(
                "name: big-output\nsteps:\n  - id: gen\n    type: bash\n    command: \"yes abcdefghijklmnopqrstuvwxyz0123456789 | head -c 204800\"\n    output: gen\n  - id: read\n    type: bash\n    command: |\n      printf %s \"$RECIPE_VAR_gen\" | sha256sum | cut -c1-64\n      printf %s \"$GEN\" | sha256sum | cut -c1-64\n",
            )
            .unwrap();
        let runner =
            RecipeRunner::new(crate::adapters::cli_subprocess::CLISubprocessAdapter::new())
                .with_auto_stage(false);
        let result = runner.execute(&recipe, None);

        assert!(result.success, "{:?}", result.step_results);
        assert_eq!(result.step_results[0].output.len(), produced.trim().len());
        assert_eq!(
            result.step_results[1].output.lines().collect::<Vec<_>>(),
            vec![expected.as_str(), expected.as_str()]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn oversized_context_value_keeps_trailing_newlines_end_to_end() {
        // #130: user-supplied context is not trimmed, so a spilled value must
        // come back with its trailing newlines intact.
        let _budget_lock = crate::context::ENV_BUDGET_TEST_LOCK.lock().unwrap();
        crate::context::clear_env_byte_budget_for_test();
        let report = format!("{}\n  tail with spaces  \n\n", "r".repeat(130 * 1024));

        let recipe = RecipeParser::new()
            .parse(
                "name: trailing\nsteps:\n  - id: read\n    type: bash\n    command: |\n      printf %s \"$RECIPE_VAR_report\" | sha256sum | cut -c1-64\n      printf %s \"$REPORT\" | sha256sum | cut -c1-64\n",
            )
            .unwrap();
        let runner =
            RecipeRunner::new(crate::adapters::cli_subprocess::CLISubprocessAdapter::new())
                .with_auto_stage(false);
        let result = runner.execute(
            &recipe,
            Some(HashMap::from([(
                "report".to_string(),
                Value::String(report.clone()),
            )])),
        );

        assert!(result.success, "{:?}", result.step_results);
        let expected = sha256_hex(&report);
        assert_eq!(
            result.step_results[0].output.lines().collect::<Vec<_>>(),
            vec![expected.as_str(), expected.as_str()]
        );
    }

    /// Records the model of every agent call; the first call of each prompt
    /// gets output that is not JSON.
    struct ModelRecordingAdapter(std::sync::Mutex<Vec<Option<String>>>);

    impl Adapter for ModelRecordingAdapter {
        fn execute_agent_step(
            &self,
            prompt: &str,
            _agent_name: Option<&str>,
            _system_prompt: Option<&str>,
            _mode: Option<&str>,
            _working_dir: &str,
            model: Option<&str>,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            self.0.lock().unwrap().push(model.map(str::to_string));
            if prompt == "ordinary failure" {
                anyhow::bail!("ordinary failure");
            }
            if prompt.contains("previous response was not valid JSON") {
                return Ok(r#"{"ok":true}"#.to_string());
            }
            Ok("not json".to_string())
        }

        fn execute_bash_step(
            &self,
            command: &str,
            _working_dir: &str,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            Ok(format!("Bash output for: {}", command))
        }

        fn is_available(&self) -> bool {
            true
        }

        fn name(&self) -> &str {
            "model-recording"
        }
    }

    #[test]
    fn json_repair_call_keeps_the_step_model() {
        let recipe = RecipeParser::new()
            .parse("name: repair\nsteps:\n  - id: ask\n    type: agent\n    prompt: give json\n    model: step-model\n    parse_json: true\n")
            .unwrap();
        let runner =
            RecipeRunner::new(ModelRecordingAdapter(Default::default())).with_auto_stage(false);
        let result = runner.execute(&recipe, None);
        assert!(result.success, "{result:?}");
        let models = runner.adapter.0.lock().unwrap().clone();
        assert_eq!(
            models,
            vec![Some("step-model".to_string()); 2],
            "primary and repair calls"
        );
    }

    #[test]
    fn sub_recipe_recovery_call_keeps_the_step_model() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("child.yaml"),
            "name: child\nsteps:\n  - id: fail\n    type: agent\n    prompt: ordinary failure\n    model: child-model\n",
        )
        .unwrap();
        let recipe = RecipeParser::new()
            .parse("name: parent\nsteps:\n  - id: child\n    type: recipe\n    recipe: child\n    model: step-model\n    recovery_on_failure: true\n")
            .unwrap();
        let runner = RecipeRunner::new(ModelRecordingAdapter(Default::default()))
            .with_working_dir(root.path().to_str().unwrap())
            .with_auto_stage(false);
        runner.execute(&recipe, None);
        let models = runner.adapter.0.lock().unwrap().clone();
        assert_eq!(
            models,
            vec![
                Some("child-model".to_string()),
                Some("step-model".to_string())
            ],
            "the child's own call, then the recovery call"
        );
    }

    #[test]
    fn ordinary_nested_failure_still_runs_recovery() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("child.yaml"),
            "name: child\nsteps:\n  - id: fail\n    type: agent\n    prompt: ordinary failure\n",
        )
        .unwrap();
        let recipe = RecipeParser::new()
            .parse("name: parent\nsteps:\n  - id: child\n    type: recipe\n    recipe: child\n    recovery_on_failure: true\n  - id: after\n    type: bash\n    command: echo continued\n")
            .unwrap();
        let runner = RecipeRunner::new(MockAdapter)
            .with_working_dir(root.path().to_str().unwrap())
            .with_auto_stage(false);
        let result = runner.execute(&recipe, None);
        assert!(result.success, "{result:?}");
        assert_eq!(result.step_results.len(), 2);
        assert_eq!(result.step_results[0].output, "STATUS: COMPLETE");
    }

    #[test]
    fn ordinary_nonfatal_errors_still_continue_without_matching_diagnostic_text() {
        for policy in ["continue_on_error: true", "fatal: false"] {
            let recipe = RecipeParser::new().parse(&format!(
                "name: ordinary\nsteps:\n  - id: fail\n    type: agent\n    prompt: ordinary failure\n    {policy}\n  - id: after\n    type: bash\n    command: echo continued\n"
            )).unwrap();
            let runner = RecipeRunner::new(MockAdapter).with_auto_stage(false);
            let result = runner.execute(&recipe, None);
            assert!(result.success);
            assert_eq!(result.step_results.len(), 2);
            assert_eq!(result.step_results[1].status, StepStatus::Completed);
        }
    }

    #[test]
    fn test_execute_simple_recipe() {
        let yaml = r#"
name: "test"
steps:
  - id: "step1"
    command: "echo hello"
    output: "result"
"#;
        let parser = RecipeParser::new();
        let recipe = parser.parse(yaml).unwrap();
        let runner = RecipeRunner::new(MockAdapter);
        let result = runner.execute(&recipe, None);
        assert!(result.success);
        assert_eq!(result.step_results.len(), 1);
        assert_eq!(result.step_results[0].status, StepStatus::Completed);
    }

    #[test]
    fn test_conditional_skip() {
        let yaml = r#"
name: "test"
context:
  status: "CONVERGED"
steps:
  - id: "skip-me"
    command: "echo should skip"
    condition: "status != 'CONVERGED'"
  - id: "run-me"
    command: "echo should run"
    condition: "status == 'CONVERGED'"
"#;
        let parser = RecipeParser::new();
        let recipe = parser.parse(yaml).unwrap();
        let runner = RecipeRunner::new(MockAdapter);
        let result = runner.execute(&recipe, None);
        assert!(result.success);
        assert_eq!(result.step_results[0].status, StepStatus::Skipped);
        assert_eq!(result.step_results[1].status, StepStatus::Completed);
    }

    #[test]
    fn test_dry_run() {
        let yaml = r#"
name: "test"
steps:
  - id: "step1"
    command: "echo hello"
"#;
        let parser = RecipeParser::new();
        let recipe = parser.parse(yaml).unwrap();
        let runner = RecipeRunner::new(MockAdapter).with_dry_run(true);
        let result = runner.execute(&recipe, None);
        assert!(result.success);
        assert_eq!(result.step_results[0].output, "[dry run]");
    }

    /// Counts every call that would start a process.
    struct CallCountingAdapter(std::sync::atomic::AtomicUsize);

    impl Adapter for CallCountingAdapter {
        fn execute_agent_step(
            &self,
            _prompt: &str,
            _agent_name: Option<&str>,
            _system_prompt: Option<&str>,
            _mode: Option<&str>,
            _working_dir: &str,
            _model: Option<&str>,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("agent".to_string())
        }

        fn execute_bash_step(
            &self,
            _command: &str,
            _working_dir: &str,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("bash".to_string())
        }

        fn is_available(&self) -> bool {
            true
        }

        fn name(&self) -> &str {
            "call-counting"
        }
    }

    fn staged_files(repo: &std::path::Path) -> String {
        let out = git_for_given_dir()
            .args(["diff", "--cached", "--name-only"])
            .current_dir(repo)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo_with_untracked_file() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let init = git_for_given_dir()
            .args(["init", "-q"])
            .current_dir(repo.path())
            .status()
            .unwrap();
        assert!(init.success(), "git init");
        std::fs::write(repo.path().join("work.txt"), "agent output\n").unwrap();
        repo
    }

    #[test]
    fn no_auto_stage_wins_over_a_step_that_asks_for_staging() {
        let yaml = "name: stage\nsteps:\n  - id: work\n    type: agent\n    prompt: do work\n    auto_stage: true\n";
        let recipe = RecipeParser::new().parse(yaml).unwrap();
        for (runner_stages, expected) in [(false, ""), (true, "work.txt")] {
            let repo = repo_with_untracked_file();
            let result = RecipeRunner::new(MockAdapter)
                .with_working_dir(repo.path().to_str().unwrap())
                .with_auto_stage(runner_stages)
                .execute(&recipe, None);
            assert!(result.success, "{result:?}");
            assert_eq!(
                staged_files(repo.path()),
                expected,
                "runner auto_stage {runner_stages}"
            );
        }
    }

    /// Set only in the child process that
    /// `runner_git_ignores_git_location_variables` starts.
    const GIT_LOCATION_CHILD: &str = "RECIPE_RUNNER_GIT_LOCATION_CHILD";

    /// Runs only in that child, where GIT_DIR, GIT_WORK_TREE and GIT_INDEX_FILE
    /// name another repository: staging and the git_repo check use the
    /// directory the runner was given.
    #[test]
    fn git_location_child_checks() {
        if std::env::var_os(GIT_LOCATION_CHILD).is_none() {
            return;
        }
        let yaml = "name: stage\nsteps:\n  - id: work\n    type: agent\n    prompt: do work\n";
        let recipe = RecipeParser::new().parse(yaml).unwrap();
        // In a repository, the step's file is staged in that repository.
        let repo = repo_with_untracked_file();
        let result = RecipeRunner::new(MockAdapter)
            .with_working_dir(repo.path().to_str().unwrap())
            .execute(&recipe, None);
        assert!(result.success, "{result:?}");
        assert_eq!(staged_files(repo.path()), "work.txt");
        // In a directory outside any repository, nothing is staged.
        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join("work.txt"), "agent output\n").unwrap();
        let result = RecipeRunner::new(MockAdapter)
            .with_working_dir(plain.path().to_str().unwrap())
            .execute(&recipe, None);
        assert!(result.success, "{result:?}");
        // The git_repo check finds no repository for that directory.
        let rules = HashMap::from([("repo".to_string(), "git_repo".to_string())]);
        let ctx = HashMap::from([(
            "repo".to_string(),
            Value::String(plain.path().to_str().unwrap().to_string()),
        )]);
        let errors = validate_context(&rules, &ctx);
        assert!(
            errors.len() == 1 && errors[0].contains("is not a git repository"),
            "{errors:?}"
        );
    }

    /// Git sets GIT_DIR for hooks that run in a worktree. Runs the staging
    /// test and the child checks with GIT_DIR, GIT_WORK_TREE and
    /// GIT_INDEX_FILE naming a worktree of another repository, and requires
    /// that repository to be unchanged.
    #[test]
    fn runner_git_ignores_git_location_variables() {
        let root = tempfile::tempdir().unwrap();
        let enclosing = root.path().join("enclosing");
        let worktree = root.path().join("enclosing-wt");
        let tmp = root.path().join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        let git = |args: &[&str]| {
            let out = git_for_given_dir()
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            out.stdout
        };
        let e = enclosing.to_str().unwrap();
        git(&["init", "-q", e]);
        std::fs::write(enclosing.join("keep.txt"), "keep\n").unwrap();
        git(&["-C", e, "add", "keep.txt"]);
        git(&["-C", e, "commit", "-q", "-m", "base"]);
        git(&[
            "-C",
            e,
            "worktree",
            "add",
            "-q",
            "-b",
            "wt",
            worktree.to_str().unwrap(),
        ]);
        let gitdir = enclosing.join(".git");
        let wt_gitdir = gitdir.join("worktrees/enclosing-wt");
        let snapshot = || {
            let files: Vec<Vec<u8>> = [
                gitdir.join("config"),
                gitdir.join("HEAD"),
                gitdir.join("index"),
                wt_gitdir.join("HEAD"),
                wt_gitdir.join("index"),
            ]
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();
            (files, git(&["-C", e, "for-each-ref"]))
        };
        let before = snapshot();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runner::tests::no_auto_stage_wins_over_a_step_that_asks_for_staging",
                "runner::tests::git_location_child_checks",
                "--test-threads=1",
            ])
            .env("GIT_DIR", &wt_gitdir)
            .env("GIT_WORK_TREE", &worktree)
            .env("GIT_INDEX_FILE", wt_gitdir.join("index"))
            .env("GIT_CEILING_DIRECTORIES", root.path())
            .env("TMPDIR", &tmp)
            .env(GIT_LOCATION_CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success()
                && stdout.contains("running 2 tests")
                && stdout.contains("2 passed"),
            "child: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            snapshot() == before,
            "the repository named by GIT_DIR changed"
        );
    }

    #[test]
    fn required_audit_log_that_cannot_be_opened_runs_no_step() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where the audit directory should be: it cannot be created.
        let not_a_dir = dir.path().join("audit");
        std::fs::write(&not_a_dir, "").unwrap();
        let recipe = RecipeParser::new()
            .parse("name: audited\nsteps:\n  - id: one\n    command: echo one\n")
            .unwrap();
        for (required, expect_success, expect_calls) in [(true, false, 0), (false, true, 1)] {
            let runner = RecipeRunner::new(CallCountingAdapter(Default::default()))
                .with_auto_stage(false)
                .with_audit_dir(not_a_dir.clone())
                .with_require_audit(required);
            let result = runner.execute(&recipe, None);
            assert_eq!(
                result.success, expect_success,
                "required {required}: {result:?}"
            );
            assert_eq!(
                runner.adapter.0.load(std::sync::atomic::Ordering::SeqCst),
                expect_calls,
                "required {required}"
            );
            if required {
                assert_eq!(result.step_results[0].step_id, "audit-log");
            }
        }
    }

    #[test]
    fn test_dry_run_starts_no_hook_or_step() {
        let yaml = r#"
name: "dry-run-hooks"
hooks:
  pre_step: "echo pre"
  post_step: "echo post"
  on_error: "echo err"
steps:
  - id: "serial"
    command: "echo serial"
  - id: "left"
    command: "echo left"
    parallel_group: "pair"
  - id: "right"
    prompt: "say right"
    parallel_group: "pair"
"#;
        let recipe = RecipeParser::new().parse(yaml).unwrap();
        let runner = RecipeRunner::new(CallCountingAdapter(Default::default())).with_dry_run(true);
        let result = runner.execute(&recipe, None);
        assert!(result.success, "dry run should succeed: {:?}", result);
        assert_eq!(result.step_results.len(), 3);
        assert_eq!(
            runner.adapter.0.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a dry run must not reach the adapter for any hook or step"
        );
    }

    #[test]
    fn without_default_search_an_unresolved_agent_definition_fails_before_the_adapter() {
        let yaml =
            "name: agent\nsteps:\n  - id: ask\n    agent: amplihack:absent\n    prompt: hello\n";
        let recipe = RecipeParser::new().parse(yaml).unwrap();
        let work = tempfile::tempdir().unwrap();
        let runner = |default_search: bool| {
            RecipeRunner::new(CallCountingAdapter(Default::default()))
                .with_working_dir(work.path().to_str().unwrap())
                .with_auto_stage(false)
                .with_agent_resolver(AgentResolver::from_dirs(
                    vec![work.path().to_path_buf()],
                    false,
                ))
                .with_default_search(default_search)
        };
        let calls = |r: &RecipeRunner<CallCountingAdapter>| {
            r.adapter.0.load(std::sync::atomic::Ordering::SeqCst)
        };

        let off = runner(false);
        let result = off.execute(&recipe, None);
        assert!(!result.success, "{result:?}");
        assert!(
            result.step_results[0]
                .error
                .contains("agent definition 'amplihack:absent' not resolved"),
            "{:?}",
            result.step_results[0]
        );
        assert_eq!(calls(&off), 0, "the agent step must not reach the adapter");

        // With default search on, the step runs without the definition, as before.
        let on = runner(true);
        assert!(on.execute(&recipe, None).success);
        assert_eq!(calls(&on), 1);
    }

    #[test]
    fn without_default_search_a_sub_recipe_resolves_only_from_explicit_dirs() {
        let work = tempfile::tempdir().unwrap();
        let explicit = tempfile::tempdir().unwrap();
        let child = "name: child\nsteps:\n  - id: one\n    command: echo child\n";
        // Anchored location: the working directory's amplifier-bundle/recipes.
        let near = work.path().join("amplifier-bundle").join("recipes");
        std::fs::create_dir_all(&near).unwrap();
        std::fs::write(near.join("child.yaml"), child).unwrap();
        let recipe = RecipeParser::new()
            .parse("name: parent\nsteps:\n  - id: call\n    type: recipe\n    recipe: child\n")
            .unwrap();
        let runner = |default_search: bool, dirs: Vec<PathBuf>| {
            RecipeRunner::new(CallCountingAdapter(Default::default()))
                .with_working_dir(work.path().to_str().unwrap())
                .with_auto_stage(false)
                .with_recipe_search_dirs(dirs)
                .with_default_search(default_search)
        };

        assert!(runner(true, Vec::new()).execute(&recipe, None).success);

        let result = runner(false, Vec::new()).execute(&recipe, None);
        assert!(!result.success);
        let error = &result.step_results[0].error;
        assert!(
            error.contains("Sub-recipe 'child' not found")
                && error.contains("default search is off"),
            "{error}"
        );

        std::fs::write(explicit.path().join("child.yaml"), child).unwrap();
        let result = runner(false, vec![explicit.path().to_path_buf()]).execute(&recipe, None);
        assert!(result.success, "{result:?}");
    }

    /// A mock adapter that returns output with trailing newlines, simulating
    /// real shell behavior where commands like `echo 1` produce "1\n".
    struct TrailingNewlineAdapter;

    impl Adapter for TrailingNewlineAdapter {
        fn execute_agent_step(
            &self,
            _prompt: &str,
            _agent_name: Option<&str>,
            _system_prompt: Option<&str>,
            _mode: Option<&str>,
            _working_dir: &str,
            _model: Option<&str>,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            Ok("agent output\n".to_string())
        }

        fn execute_bash_step(
            &self,
            _command: &str,
            _working_dir: &str,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            // Simulate `echo 1` which produces "1\n"
            Ok("1\n".to_string())
        }

        fn is_available(&self) -> bool {
            true
        }
        fn name(&self) -> &str {
            "trailing-newline-mock"
        }
    }

    /// Bash step output should have trailing whitespace stripped so that
    /// condition comparisons like `count != '1'` work correctly.
    /// Regression test for amplihack#3058.
    #[test]
    fn test_bash_output_trailing_whitespace_stripped() {
        let yaml = r#"
name: "test-trim"
steps:
  - id: "count"
    command: "echo 1"
    output: "workstream_count"
  - id: "check"
    command: "echo matched"
    condition: "workstream_count == '1'"
    output: "check_result"
"#;
        let parser = RecipeParser::new();
        let recipe = parser.parse(yaml).unwrap();
        let runner = RecipeRunner::new(TrailingNewlineAdapter);
        let result = runner.execute(&recipe, None);
        assert!(result.success);
        // The count step should store trimmed "1" — serde_json parses it as Number(1)
        let count_val = result.context.get("workstream_count").unwrap();
        assert!(
            count_val.is_number() || count_val == &Value::String("1".to_string()),
            "bash output should be trimmed (no trailing newline); got {:?}",
            count_val
        );
        // The condition step should NOT be skipped — values_equal coerces
        // Number(1) == String("1") via cross-type comparison.
        assert_eq!(
            result.step_results[1].status,
            StepStatus::Completed,
            "condition `workstream_count == '1'` should match after trimming"
        );
    }

    /// Adapter that fails after the timeout value it receives on agent steps,
    /// simulating a timeout error from the real adapter.
    struct TimeoutFailAdapter;
    impl Adapter for TimeoutFailAdapter {
        fn execute_agent_step(
            &self,
            _prompt: &str,
            _agent_name: Option<&str>,
            _system_prompt: Option<&str>,
            _mode: Option<&str>,
            _working_dir: &str,
            _model: Option<&str>,
            timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            if let Some(secs) = timeout {
                anyhow::bail!("Agent step timed out after {}s", secs);
            }
            Ok("ok".to_string())
        }
        fn execute_bash_step(
            &self,
            command: &str,
            _working_dir: &str,
            _timeout: Option<u64>,
            _extra_env: &std::collections::HashMap<String, String>,
        ) -> Result<String, anyhow::Error> {
            Ok(format!("Bash output for: {}", command))
        }
        fn is_available(&self) -> bool {
            true
        }
        fn name(&self) -> &str {
            "timeout-fail-mock"
        }
    }

    /// Verify that the timeout field from a recipe agent step propagates to
    /// the adapter and that a timeout failure is reported correctly.
    #[test]
    fn test_agent_step_timeout_propagated_and_reported() {
        let yaml = r#"
name: "test-agent-timeout"
steps:
  - id: "timed-agent"
    prompt: "do something"
    timeout: 300
"#;
        let parser = RecipeParser::new();
        let recipe = parser.parse(yaml).unwrap();
        let runner = RecipeRunner::new(TimeoutFailAdapter);
        let result = runner.execute(&recipe, None);
        assert!(
            !result.success,
            "adapter timeout error should cause step failure"
        );
        assert_eq!(result.step_results[0].status, StepStatus::Failed);
        assert!(
            result.step_results[0].error.contains("timed out"),
            "error should mention timeout: {}",
            result.step_results[0].error
        );
    }

    /// C2-RD-10: timeout:0 edge case — verify step still executes and completes
    /// normally. A zero timeout is passed to the adapter as `Some(0)` and the
    /// adapter decides what to do with it (mock adapter ignores timeout).
    #[test]
    fn test_timeout_zero_executes() {
        let yaml = r#"
name: "test-timeout-zero"
steps:
  - id: "zero-timeout"
    command: "echo hello"
    timeout: 0
    output: "result"
"#;
        let parser = RecipeParser::new();
        let recipe = parser.parse(yaml).unwrap();
        let runner = RecipeRunner::new(MockAdapter);
        let result = runner.execute(&recipe, None);
        assert!(result.success, "timeout:0 step should still succeed");
        assert_eq!(result.step_results.len(), 1);
        assert_eq!(result.step_results[0].status, StepStatus::Completed);
        // Verify the output was stored in context
        assert!(result.context.contains_key("result"));
    }
}
