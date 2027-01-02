/// Adapter trait and implementations for recipe step execution.
///
///
pub mod cli_subprocess;
mod codex_exec;
mod env_spill;
#[cfg(test)]
mod test_log;
pub(crate) use codex_exec::{CleanupFailure, Interruption};

use crate::adapters::env_spill::{MAX_ARG_STRLEN, env_pair_bytes};
use crate::models::StepContextMode;
use std::collections::HashMap;
use std::fmt;

/// The launcher's wait for a spent allowance, in seconds. `0` makes the limit
/// come back as a failure, so that the next stand-in can take the step.
pub const USAGE_LIMIT_WAIT_ENV: &str = "AMPLIHACK_USAGE_LIMIT_WAIT";

/// The programs on which the launcher may run a step again when the step's own
/// cannot run it. The runner sets [`OVERFLOW_OFF`] for a step that names its
/// program or its stand-ins, so that only the recipe decides who takes the step
/// and the step's record names the program that ran.
pub const OVERFLOW_ENV: &str = "AMPLIHACK_OVERFLOW_HARNESSES";

/// The value of [`OVERFLOW_ENV`] that keeps a step on its program.
pub const OVERFLOW_OFF: &str = "off";

/// A rate limit that outlasted the short retries, and how the last try ended.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct PersistentRateLimit(pub String, pub Ending, pub Option<TurnedAway>);

/// How the process of a step ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Ending {
    Exited(i32),
    Signalled,
    /// The runner's limit ended it.
    TimedOut,
    /// No process was started, or the adapter does not say.
    #[default]
    Unknown,
}

impl Ending {
    pub(crate) fn of(status: &std::process::ExitStatus) -> Self {
        status.code().map_or(Self::Signalled, Self::Exited)
    }
}

/// A failed agent process. Its text is the whole message, as for an untyped
/// error; the ending and the launcher's report are for the runner alone.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct AgentFailure(pub String, pub Ending, pub Option<TurnedAway>);

/// Whether a signal to stop has reached the runner while an agent step owns the
/// signals. That step reports it only when it next looks, so a step beside it in
/// a parallel group asks here.
pub(crate) fn stop_signalled() -> bool {
    #[cfg(unix)]
    return codex_exec::check_cancellation().is_err();
    #[cfg(not(unix))]
    false
}

/// How the process behind a failed step ended, from the type of the error and
/// never from its text.
pub(crate) fn ending(error: &anyhow::Error) -> Ending {
    if let Some(failure) = error.downcast_ref::<cli_subprocess::BashFailure>() {
        failure.ending
    } else if let Some(AgentFailure(_, ending, _)) = error.downcast_ref() {
        *ending
    } else if let Some(PersistentRateLimit(_, ending, _)) = error.downcast_ref() {
        *ending
    } else {
        codex_exec::exit_ending(error).unwrap_or_default()
    }
}

/// Whether a failure text holds a client's report of a spent allowance.
///
/// Only the sentence of a stop counts. A client also names a limit in a notice
/// after which it goes on, such as "Opus limit reached". A line in one of the
/// two forms at which the launcher waits for Claude Code counts whatever limit
/// it names: without stand-ins, the same step would wait there.
pub(crate) fn mentions_usage_limit(text: &str) -> bool {
    const STOPPED: &str = "you've hit your ";
    let text = text.to_lowercase().replace('\u{2019}', "'");
    text.contains("you've reached your usage limit")
        || text.match_indices(STOPPED).any(|(at, _)| {
            let rest = &text[at + STOPPED.len()..];
            [
                "limit",
                "session limit",
                "5-hour limit",
                "weekly limit",
                "usage limit",
                "opus limit",
                "sonnet limit",
                "fable limit",
            ]
            .iter()
            .any(|limit| rest.starts_with(limit))
                // Whose spend limit it is stands in between.
                || rest
                    .lines()
                    .next()
                    .is_some_and(|line| line.contains("spend limit"))
        })
        || text.lines().map(str::trim).any(|line| {
            line.strip_prefix(STOPPED)
                .is_some_and(|rest| rest.contains("limit") && rest.contains('\u{b7}'))
                || line
                    .strip_prefix("claude ai usage limit reached|")
                    .is_some_and(|reset| reset.starts_with(|c: char| c.is_ascii_digit()))
        })
}

/// Why an agent turn did not take the step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnedAway {
    pub reason: String,
    pub kind: Option<String>,
    pub reset: Option<String>,
    /// What was read: the launcher's report, or a limit sentence.
    pub read_from: &'static str,
}

impl TurnedAway {
    /// The launcher's exit status for a launch that was turned away.
    const STATUS: i32 = 83;
    const LINE: &str = "amplihack.launch.turned_away reason=";

    /// The launcher's report of a launch that it turned away.
    ///
    /// A client can end with the same status by itself, so the report is the
    /// status together with the line on standard error. The last such line
    /// counts, and a field that is not known here is passed over.
    fn reported(status: &std::process::ExitStatus, stderr: &str) -> Option<Self> {
        if status.code() != Some(Self::STATUS) {
            return None;
        }
        stderr.lines().rev().find_map(|line| {
            let mut words = line.strip_prefix(Self::LINE)?.split(char::is_whitespace);
            let reason = words.next().filter(|word| !word.is_empty())?;
            let value = |name: &str| {
                words
                    .clone()
                    .find_map(|word| word.strip_prefix(name))
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            };
            Some(Self {
                reason: reason.to_string(),
                kind: value("kind="),
                reset: value("reset="),
                read_from: "the launcher's report",
            })
        })
    }

    fn by_sentence(reason: &str) -> Self {
        Self {
            reason: reason.to_string(),
            kind: None,
            reset: None,
            read_from: "a limit sentence",
        }
    }
}

/// Why a failed agent turn leaves the step to the next entry, if it does.
///
/// The launcher's report comes first. The sentences are for a launcher that
/// reports nothing. An interruption or a failed cleanup is never a launch that
/// was turned away, whatever its text.
pub(crate) fn turned_away(error: &anyhow::Error) -> Option<TurnedAway> {
    let reported = || {
        if let Some(AgentFailure(_, _, report)) = error.downcast_ref() {
            report.clone()
        } else if let Some(PersistentRateLimit(_, _, report)) = error.downcast_ref() {
            report.clone()
        } else {
            codex_exec::launcher_report(error).cloned()
        }
    };
    if error.downcast_ref::<Interruption>().is_some()
        || error.downcast_ref::<CleanupFailure>().is_some()
    {
        None
    } else if let Some(report) = reported() {
        Some(report)
    } else if mentions_usage_limit(&format!("{error:#}")) {
        Some(TurnedAway::by_sentence("usage_limit"))
    } else if error.downcast_ref::<PersistentRateLimit>().is_some() || codex_exec::retryable(error)
    {
        Some(TurnedAway::by_sentence("rate_limit"))
    } else {
        None
    }
}

/// Names the step that an agent launch is acting for.
///
/// Set on every agent launch, with one exception: an id that cannot be placed
/// in an environment at all — one holding a control character, or one too
/// large for the kernel's per-string limit — is omitted, and the step runs
/// without it. A consumer should therefore treat this as usually present
/// rather than guaranteed.
///
/// The value is recipe-controlled text crossing into another program. A
/// consumer must treat it as untrusted: never interpolate it unquoted into a
/// shell, and never use it as an unsanitised path component — `../` is a legal
/// step id.
pub const STEP_ID_ENV: &str = "AMPLIHACK_STEP_ID";

/// Declares that the step asked to start with only its prompt and inputs.
///
/// Set only when the step declared `context_mode: minimal`, and then only to
/// [`StepContextMode::MINIMAL`]. Absence is the normal start. The runner implements no
/// part of the minimal start itself; this variable is the whole declaration.
///
/// Note the deliberate difference in names: the recipe field is `context_mode`
/// (because `context:` is already a step field, the sub-recipe input map),
/// while the launcher-facing variable keeps the contract name agreed with
/// amplihack-rs.
///
/// Presence means *less context*, never *more access*: a consumer must not
/// read it as permission to do anything it would not otherwise do.
pub const STEP_CONTEXT_ENV: &str = "AMPLIHACK_STEP_CONTEXT";

/// Carries the step's rendered `effort`, when it rendered to something.
///
/// The runner holds no effort vocabulary; the accepted words belong to the
/// harness that reads this.
pub const STEP_EFFORT_ENV: &str = "AMPLIHACK_STEP_EFFORT";

/// Every environment variable this contract owns.
///
/// Its consumer is the removal loop in
/// [`cli_subprocess::CLISubprocessAdapter::build_child_env_with`], which strips
/// all of these from the inherited environment of every child — agent and bash
/// alike — before deciding what to set. That removal is a security control: a
/// process that can set one of these variables once would otherwise silently
/// degrade every nested agent step of every recipe beneath it.
///
/// A new contract variable must be added here first, or it reopens that hole.
/// Kept a slice rather than a fixed-size array so the count never leaks into a
/// consumer's type.
pub const CONTRACT_ENV_NAMES: &[&str] = &[STEP_ID_ENV, STEP_CONTEXT_ENV, STEP_EFFORT_ENV];

/// Whether a step id can be placed in an environment as [`STEP_ID_ENV`].
///
/// Two ways it cannot: a control character, which cannot be carried safely,
/// and a `KEY=value\0` string over the kernel's per-string limit, which would
/// fail the whole `execve` with an opaque `E2BIG`. The length predicate is the
/// crate's existing one (`inherited_env_entry_too_large` applies it to
/// inherited variables at the same threshold), so there is one rule here, not
/// two. The parser caps no step id, deliberately; this is where an id too long
/// to travel costs one variable, not the run.
pub(crate) fn step_id_fits_env(id: &str) -> bool {
    !id.chars().any(char::is_control) && env_pair_bytes(STEP_ID_ENV, id) <= MAX_ARG_STRLEN
}

/// Everything an adapter needs in order to launch one agent step.
///
/// Values are resolved: `model` and `effort` have been rendered against the
/// recipe context, trimmed, and checked for a shape that can safely reach an
/// argument vector and an environment. An absent value means the launcher's
/// own default stands.
///
/// `#[non_exhaustive]` so that a later contract field is an additive change for
/// code outside this crate.
#[non_exhaustive]
pub struct AgentLaunch {
    /// The step's rendered prompt.
    pub prompt: String,
    /// The `agent:` reference, when the step named one.
    pub agent_name: Option<String>,
    /// The resolved agent definition, when one was found.
    pub system_prompt: Option<String>,
    /// The step's `mode:`.
    pub mode: Option<String>,
    /// The resolved working directory for the agent process.
    pub working_dir: String,
    /// The rendered model, travelling to the launcher as an argument.
    pub model: Option<String>,
    /// The rendered effort, travelling on the environment.
    pub effort: Option<String>,
    /// The declared context mode, when the step declared one.
    pub context_mode: Option<StepContextMode>,
    /// The id of the step this launch acts for.
    pub step_id: String,
    /// The step's timeout in seconds, when it set one.
    pub timeout: Option<u64>,
    /// The step's `env` map, as written in the recipe.
    ///
    /// An adapter adds each pair to the agent child's environment after any
    /// allow-list filter. The parser has already checked every pair with
    /// [`crate::models::check_step_env`]; empty for a step without `env`. On a
    /// turn that a stand-in can follow, the runner also sets
    /// [`USAGE_LIMIT_WAIT_ENV`] to `0` here, and for a step that names its
    /// program or its stand-ins [`OVERFLOW_ENV`] to [`OVERFLOW_OFF`].
    pub env: HashMap<String, String>,
    /// The program for this launch, when the step names or inherits one.
    /// Absent means the adapter's own program.
    pub agent_binary: Option<String>,
    /// Whether another entry takes the step when this launch is turned away. An
    /// adapter then reports a rate limit at once and does not retry it.
    pub can_hand_over: bool,
}

impl AgentLaunch {
    /// The contract variables this launch sets on its child, in a fixed order.
    ///
    /// This is the whole policy: what is set, when, and with which value. The
    /// model is deliberately absent — it reaches the launcher as a `--model`
    /// argument and a second route would be a second thing to keep in step.
    pub fn contract_env(&self) -> Vec<(&'static str, &str)> {
        let mut pairs = Vec::with_capacity(CONTRACT_ENV_NAMES.len());
        if !step_id_fits_env(&self.step_id) {
            // Omitting one variable is better than failing a valid step. The
            // log names the step and reports its length. The name is escaped,
            // because an id can carry a terminal escape sequence, and bounded,
            // because the length is exactly what can be wrong with it — an
            // unbounded identifier here would put the whole oversized id in
            // the log line that exists to report that it is oversized.
            log::debug!(
                "AgentLaunch::contract_env: omitting {STEP_ID_ENV}; step id '{}' ({} bytes) \
                 cannot be placed in an environment",
                crate::models::diagnostic_identifier(&self.step_id[..self.id_log_prefix_len()]),
                self.step_id.len()
            );
        } else {
            pairs.push((STEP_ID_ENV, self.step_id.as_str()));
        }
        if let Some(mode) = self.context_mode {
            pairs.push((STEP_CONTEXT_ENV, mode.as_str()));
        }
        // Filtered rather than assumed: the runner already treats a value that
        // rendered to nothing as absent, and this keeps the invariant true
        // where the variable is set, so `AMPLIHACK_STEP_EFFORT=` cannot reach
        // a child by way of some other caller.
        if let Some(effort) = self.effort.as_deref().filter(|e| !e.is_empty()) {
            pairs.push((STEP_EFFORT_ENV, effort));
        }
        pairs
    }

    /// Byte length of the longest prefix of `step_id` safe to put in a log
    /// line, rounded down to a character boundary.
    ///
    /// A normal id is far shorter than this and is logged whole.
    fn id_log_prefix_len(&self) -> usize {
        /// Enough to recognise any id a recipe would plausibly write.
        const MAX_LOGGED_ID_BYTES: usize = 128;

        if self.step_id.len() <= MAX_LOGGED_ID_BYTES {
            return self.step_id.len();
        }
        (0..=MAX_LOGGED_ID_BYTES)
            .rev()
            .find(|&n| self.step_id.is_char_boundary(n))
            .unwrap_or(0)
    }
}

impl fmt::Debug for AgentLaunch {
    /// Reports sizes and presence, never the values themselves.
    ///
    /// A `Debug` of a launch can reach a log line, an error chain and a CI log,
    /// and every field here that a recipe can template is fed from the recipe
    /// context — which carries earlier step output, agent output and
    /// `--context-file` values. The prompt and system prompt can hold a
    /// client's private instructions; the working directory, model and effort
    /// are rendered, so each can hold a context value that the recipe author
    /// never meant to publish.
    ///
    /// Only the step id is shown as written: it is the recipe's own label for
    /// the step, and a diagnostic that cannot say which step it is about is
    /// not worth logging.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentLaunch")
            .field("step_id", &self.step_id)
            .field("prompt_len", &self.prompt.len())
            .field("has_system_prompt", &self.system_prompt.is_some())
            .field("agent_name", &self.agent_name)
            .field("mode", &self.mode)
            .field("working_dir_len", &self.working_dir.len())
            .field("has_model", &self.model.is_some())
            .field("has_effort", &self.effort.is_some())
            .field("context_mode", &self.context_mode)
            .field("timeout", &self.timeout)
            .field("env_len", &self.env.len())
            .field("agent_binary", &self.agent_binary)
            .field("can_hand_over", &self.can_hand_over)
            .finish()
    }
}

/// Trait that all recipe execution adapters must implement.
///
/// Adapters must be `Sync` to support parallel step execution via scoped threads.
pub trait Adapter: Sync {
    /// Execute an agent step and return the output.
    ///
    /// The optional `timeout` (in seconds) kills the agent process if it exceeds
    /// the duration. Without a timeout, agent steps run until completion.
    ///
    /// `extra_env` holds the step's `env` map: `AMPLIHACK_` launch settings
    /// that the adapter adds to the agent child's environment after any
    /// allow-list filter, as written. It is empty for a step without `env`.
    ///
    /// This is the forwarding path for [`Adapter::execute_agent_launch`]'s
    /// default body, and it drops the per-step contract fields — effort, the
    /// context mode and the step id — because its signature cannot carry them.
    /// The step's `env` map is forwarded as `extra_env`.
    /// The runner calls `execute_agent_launch`; an adapter that wants the
    /// contract overrides that method instead of this one. The two collapse
    /// into one signature at the next compatibility break.
    #[allow(clippy::too_many_arguments)]
    fn execute_agent_step(
        &self,
        prompt: &str,
        agent_name: Option<&str>,
        system_prompt: Option<&str>,
        mode: Option<&str>,
        working_dir: &str,
        model: Option<&str>,
        timeout: Option<u64>,
        extra_env: &HashMap<String, String>,
    ) -> Result<String, anyhow::Error>;

    /// Execute an agent step described by a resolved [`AgentLaunch`].
    ///
    /// The default body forwards to [`Adapter::execute_agent_step`], so every
    /// adapter written before the per-step launch contract keeps compiling and
    /// behaving exactly as it did — it simply sets no contract variables.
    fn execute_agent_launch(&self, launch: &AgentLaunch) -> Result<String, anyhow::Error> {
        log::debug!("Adapter::execute_agent_launch: forwarding {launch:?}");
        anyhow::ensure!(
            launch.agent_binary.is_none(),
            "adapter '{}' cannot choose the program of a step",
            self.name()
        );
        self.execute_agent_step(
            &launch.prompt,
            launch.agent_name.as_deref(),
            launch.system_prompt.as_deref(),
            launch.mode.as_deref(),
            &launch.working_dir,
            launch.model.as_deref(),
            launch.timeout,
            &launch.env,
        )
    }

    /// Execute a bash step and return the output.
    ///
    /// The optional `timeout` (in seconds) kills the process after the given duration.
    /// `extra_env` contains `RECIPE_VAR_*` environment variables — context values
    /// injected via the process environment instead of shell text substitution.
    fn execute_bash_step(
        &self,
        command: &str,
        working_dir: &str,
        timeout: Option<u64>,
        extra_env: &std::collections::HashMap<String, String>,
    ) -> Result<String, anyhow::Error>;

    /// Check if the adapter is available.
    fn is_available(&self) -> bool;

    /// Return the adapter name.
    fn name(&self) -> &str;

    /// The program that runs an agent step which names none, for the step's
    /// record. An adapter that starts no program keeps the default.
    fn agent_binary(&self) -> Option<&str> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::test_log::LogCapture;

    /// A launch with nothing declared, for a step called `step`.
    fn launch() -> AgentLaunch {
        AgentLaunch {
            prompt: "hello".to_string(),
            agent_name: None,
            system_prompt: None,
            mode: None,
            working_dir: "/tmp".to_string(),
            model: None,
            effort: None,
            context_mode: None,
            step_id: "step".to_string(),
            timeout: None,
            env: HashMap::new(),
            agent_binary: None,
            can_hand_over: false,
        }
    }

    #[test]
    fn a_launch_declaring_nothing_names_only_the_step() {
        assert_eq!(launch().contract_env(), vec![(STEP_ID_ENV, "step")]);
    }

    #[test]
    fn each_declaration_contributes_its_own_variable_and_no_other() {
        let full = AgentLaunch {
            effort: Some("low".to_string()),
            context_mode: Some(StepContextMode::Minimal),
            ..launch()
        };
        assert_eq!(
            full.contract_env(),
            vec![
                (STEP_ID_ENV, "step"),
                (STEP_CONTEXT_ENV, StepContextMode::MINIMAL),
                (STEP_EFFORT_ENV, "low"),
            ]
        );
        // The model is deliberately absent: it reaches the launcher as an
        // argument, and a second route would be a second thing to keep in step.
        let with_model = AgentLaunch {
            model: Some("haiku".to_string()),
            ..launch()
        };
        assert_eq!(with_model.contract_env(), vec![(STEP_ID_ENV, "step")]);
    }

    #[test]
    fn an_effort_that_is_empty_sets_no_variable() {
        // `AMPLIHACK_STEP_EFFORT=` would read as a declared effort of "", which
        // is not what a step that declared nothing usable asked for.
        let empty = AgentLaunch {
            effort: Some(String::new()),
            ..launch()
        };
        assert_eq!(empty.contract_env(), vec![(STEP_ID_ENV, "step")]);
    }

    #[test]
    fn an_unusable_step_id_is_omitted_and_logged_without_the_whole_id() {
        // The omission path is also the one place in this module a slice can
        // panic, so the id is multi-byte and far past the logged prefix: the
        // prefix must land on a character boundary.
        let capture = LogCapture::start();
        let id = "é".repeat(MAX_ARG_STRLEN);
        let oversized = AgentLaunch {
            step_id: id.clone(),
            effort: Some("low".to_string()),
            ..launch()
        };
        let pairs = oversized.contract_env();
        assert_eq!(
            pairs,
            vec![(STEP_EFFORT_ENV, "low")],
            "the step runs without the variable rather than failing"
        );
        // Positively on this thread, because the recording logger captures
        // every thread's records and these tests run in parallel.
        let messages: Vec<String> = capture.this_thread().into_iter().map(|(_, m)| m).collect();
        let omission = messages
            .iter()
            .find(|m| m.contains(STEP_ID_ENV))
            .unwrap_or_else(|| panic!("the omission is logged: {messages:?}"));
        assert!(
            omission.contains(&id.len().to_string()),
            "the log reports the length, which is what is wrong with it: {omission}"
        );
        assert!(
            !omission.contains(&id),
            "the line reporting an oversized id does not carry the whole id"
        );
    }

    #[test]
    fn a_step_id_holding_a_control_character_is_omitted() {
        let capture = LogCapture::start();
        let control = AgentLaunch {
            step_id: "a\u{1b}b".to_string(),
            ..launch()
        };
        assert!(control.contract_env().is_empty());
        assert!(
            !capture.all_messages().iter().any(|m| m.contains('\u{1b}')),
            "the id is escaped for the log"
        );
    }
}
