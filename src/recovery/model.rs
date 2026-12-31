//! Version-one durable contracts, independent of the legacy checkpoint format.
use crate::models::StepResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Persistence {
    #[serde(default)]
    pub context: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipePolicy {
    pub version: u32,
    pub persist: Persistence,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepPolicy {
    #[serde(default)]
    pub replay: Replay,
    #[serde(default)]
    pub resources: Vec<Resource>,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Replay {
    Reuse,
    #[default]
    Never,
    Rebind,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Resource {
    File { path: String },
    Repository { path: String },
    Artifact { path: String, context_key: String },
    Live { name: String },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Descriptor {
    pub schema_version: u32,
    pub run_id: String,
    pub sequence: u64,
    pub identity: String,
    pub directory: PathBuf,
    pub source: Option<Source>,
    pub reason: String,
    pub settings: String,
    pub fresh: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub run_id: String,
    pub sequence: u64,
    pub directory: PathBuf,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub invocation_path: String,
    pub step_id: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invalidation {
    #[serde(flatten)]
    pub location: Location,
    pub reason: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub mode: String,
    pub reason: String,
    pub source_run_id: Option<String>,
    pub source_sequence: Option<u64>,
    pub restart: Option<Location>,
    pub restored_steps: Vec<Location>,
    pub invalidated_steps: Vec<Invalidation>,
}
impl Report {
    pub fn fresh(reason: &str) -> Self {
        Self {
            mode: "fresh".into(),
            reason: reason.into(),
            source_run_id: None,
            source_sequence: None,
            restart: None,
            restored_steps: vec![],
            invalidated_steps: vec![],
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub kind: String,
    pub path: String,
    pub digest: String,
    pub context_key: Option<String>,
    pub blob: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub rebind: bool,
    pub definitions: BTreeMap<String, String>,
    pub location: Location,
    pub index: usize,
    pub group: Option<String>,
    pub definition: String,
    pub inputs: BTreeMap<String, Value>,
    pub permitted: bool,
    pub resources: Vec<Observation>,
    pub settings: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextChange {
    Assign { value: Value },
    Remove,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub child_resources: Vec<Observation>,
    pub child_definitions: BTreeMap<String, String>,
    pub probe: Probe,
    pub result: StepResult,
    pub delta: BTreeMap<String, ContextChange>,
    pub descendants: Vec<Location>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tree {
    pub blockages: Vec<Location>,
    pub schema_version: u32,
    pub run_id: String,
    pub sequence: u64,
    pub identity: String,
    pub revision: u64,
    pub generation: u64,
    pub outcome: Outcome,
    pub records: Vec<Record>,
    pub repositories: BTreeMap<String, String>,
    pub report: Report,
    /// The returns in force, by the invocation path of the recipe that made
    /// them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub returns: BTreeMap<String, StoredReturns>,
}
/// The returns of one recipe that a resume makes again.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredReturns {
    /// Fingerprint of the recipe that returned.
    pub definition: String,
    /// One entry for each target, in the order of the steps.
    pub returns: Vec<StoredReturn>,
}
/// The latest return to one step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredReturn {
    pub step: String,
    /// The number of the pass that the return began.
    pub pass: u64,
    /// What the return left different from the context in which the run first
    /// came to the step.
    pub changes: BTreeMap<String, Value>,
    /// The step that last wrote each name, also one whose value is unchanged.
    pub written_by: BTreeMap<String, String>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Running,
    UsageLimit,
    Success,
    Failure,
}

pub fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
pub fn fingerprint<T: Serialize>(value: &T) -> anyhow::Result<String> {
    fn canonical(value: Value) -> Value {
        match value {
            Value::Object(object) => {
                let mut entries: Vec<_> = object.into_iter().collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(key, value)| (key, canonical(value)))
                        .collect(),
                )
            }
            Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
            scalar => scalar,
        }
    }
    // Sort explicitly, including when a host enables serde_json/preserve_order.
    Ok(digest(&serde_json::to_vec(&canonical(
        serde_json::to_value(value)?,
    ))?))
}
