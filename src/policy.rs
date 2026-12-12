//! Central admission runs against the fully specified OpenShell launch configuration.
use crate::{UnixSeconds, WorkspaceExport};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

mod container_engine;
mod isolation;
pub use isolation::Isolation;

/// Where the host stages the bundled guest launcher in a registered image.
pub(crate) const GUEST_LAUNCHER: &str = "/playlet-task";
const MAX_SERVICE_NAME: usize = 128;
const ROOTFS_ARCHIVE_EXTENSIONS: [&str; 3] = [".tar", ".tar.gz", ".tgz"];

pub type Labels = BTreeMap<String, String>;
pub type Checks = BTreeMap<String, Value>;

/// Operator configuration validated before it can be used to admit work.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(try_from = "Specification")]
pub struct Governance(Specification);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Specification {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    reserved_labels: BTreeSet<String>,
    pub workers: BTreeMap<String, Profile>,
    pub policies: BTreeMap<String, Requirement>,
    pub exceptions: Vec<Exception>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    pub labels: Labels,
    pub sandbox: Sandbox,
    #[serde(default)]
    pub additional: Checks,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct Sandbox {
    pub tasks: BTreeMap<String, Entrypoint>,
    pub source: Option<ImageSource>,
    #[serde(flatten)]
    settings: Settings,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    pub policy: Value,
    pub provision_timeout_seconds: Option<NonZeroU32>,
    pub create_retry: Option<CreateRetry>,
    pub providers: Vec<String>,
    pub environment: Labels,
    pub annotations: Labels,
    pub cpu: Option<String>,
    pub memory: Option<String>,
    pub gpu: Option<NonZeroU32>,
    pub driver_config: Option<Value>,
    pub approval_mode: Option<ApprovalMode>,
    /// What separates the workload from its host: the gateway's compute
    /// driver provides it, and Playlet refuses a gateway that provides another.
    pub isolation: Isolation,
    /// The runner's private container engine the workload uses. Playlet
    /// supplies the environment and filesystem access it needs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_engine: Option<container_engine::ContainerEngine>,
}

/// How OpenShell retries a sandbox create that the gateway cannot yet place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CreateRetry {
    Disabled,
    TimeoutSeconds(NonZeroU32),
}

/// Who approves the sandbox's requests for access outside its policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ApprovalMode {
    Manual,
    Auto,
}

impl ApprovalMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

/// The profile owns argv. Workflow input is delivered exclusively on stdin.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entrypoint {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub output: OutputFormat,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OutputFormat {
    #[default]
    Text,
    Report,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ImageSource {
    RegisteredImage,
    #[serde(untagged)]
    Direct(DirectSource),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DirectSource {
    Image(crate::PinnedImage),
    Template(String),
    RootfsArchive(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Requirement {
    pub selector: Labels,
    pub requires: Checks,
}

impl Requirement {
    fn selects(&self, labels: &Labels) -> bool {
        self.selector.iter().all(|(k, v)| labels.get(k) == Some(v))
    }
}

pub(crate) fn extend_checks<V: PartialEq>(
    base: &mut BTreeMap<String, V>,
    additions: BTreeMap<String, V>,
) -> Result<()> {
    for (key, value) in additions {
        ensure!(
            base.get(&key).is_none_or(|existing| existing == &value),
            "conflicting restriction for {key}"
        );
        base.insert(key, value);
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Exception {
    pub worker: String,
    pub policy: String,
    // Bind the approval to the exact requirement that was reviewed.
    pub approved_requirement: Requirement,
    pub reason: String,
    pub expires_at: UnixSeconds,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Enforced,
    Excepted,
}

/// Evidence of a successful admission. Only the policy evaluator constructs it.
#[derive(Serialize)]
pub struct Admission {
    #[serde(flatten)]
    receipt: Receipt,
    #[serde(skip)]
    labels: Labels,
    #[serde(skip)]
    programs: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
struct Receipt {
    profile: String,
    isolation: Isolation,
    decisions: BTreeMap<String, Disposition>,
    expires_at: Option<UnixSeconds>,
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.receipt.fmt(f)
    }
}

struct Evaluated {
    receipt: Receipt,
    labels: Labels,
    sandbox: Sandbox,
}

impl Admission {
    pub fn profile(&self) -> &str {
        &self.receipt.profile
    }

    pub fn expires_at(&self) -> Option<UnixSeconds> {
        self.receipt.expires_at
    }

    /// The boundary the admitted profile runs in.
    pub fn isolation(&self) -> Isolation {
        self.receipt.isolation
    }

    pub fn disposition(&self, policy: &str) -> Option<Disposition> {
        self.receipt.decisions.get(policy).copied()
    }

    pub fn labels(&self) -> &Labels {
        &self.labels
    }

    /// Admitted service names and executable paths for trusted discovery clients.
    pub fn programs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.programs
            .iter()
            .map(|(name, program)| (name.as_str(), program.as_str()))
    }
}

impl Evaluated {
    fn into_launch(mut self, service: &str, export: Option<WorkspaceExport>) -> Result<Launch> {
        let entry = self
            .sandbox
            .tasks
            .remove(service)
            .context("worker profile does not allow that service")?;
        let source = match (self.sandbox.source, export) {
            (Some(ImageSource::Direct(DirectSource::Image(image))), Some(export)) => {
                ensure!(
                    self.sandbox
                        .settings
                        .policy
                        .pointer("/filesystem_policy/read_only")
                        .is_some_and(Value::is_array),
                    "registered image service requires an operator read-only filesystem policy"
                );
                LaunchSource::Registered { image, export }
            }
            (Some(ImageSource::Direct(source)), None) => LaunchSource::Direct(source),
            _ => anyhow::bail!("service requires a bound sandbox source"),
        };
        Ok(Launch {
            labels: self.labels,
            settings: self.sandbox.settings,
            expires_at: self.receipt.expires_at,
            source,
            entry,
        })
    }
}

pub(crate) enum LaunchSource {
    Registered {
        image: crate::PinnedImage,
        export: WorkspaceExport,
    },
    Direct(DirectSource),
}

/// A trusted image registration bound to a profile's registered image slot.
#[derive(Clone, Copy)]
pub(crate) struct Registration<'a> {
    pub image: &'a crate::PinnedImage,
    pub export: WorkspaceExport,
}

pub(crate) struct Launch {
    pub expires_at: Option<UnixSeconds>,
    pub labels: Labels,
    pub settings: Settings,
    pub source: LaunchSource,
    pub entry: Entrypoint,
}

fn valid_metadata_key(key: &str) -> bool {
    !key.is_empty() && key.trim() == key && !key.contains(['=', '\0', '\n', '\r'])
}

fn validate_checks(checks: &Checks) -> Result<()> {
    let shape = serde_json::to_value(Sandbox::default())?;
    for pointer in checks.keys() {
        let root = pointer.strip_prefix('/').and_then(|p| p.split('/').next());
        ensure!(
            root.is_some_and(|r| shape.get(r).is_some()),
            "unknown sandbox field in {pointer}"
        );
    }
    Ok(())
}

fn enforce(checks: &Checks, spec: &Value, name: &str) -> Result<()> {
    for (field, expected) in checks {
        ensure!(
            spec.pointer(field) == Some(expected),
            "{name} requires a different value for {field}"
        );
    }
    Ok(())
}

fn inherit_sections(spec: &mut Value, checks: &Checks) {
    // A centrally assigned native policy section can be inherited.
    // Existing sections are checked as a whole, including empty allowlists.
    for (pointer, value) in checks {
        if let Some(section) = pointer.strip_prefix("/policy/")
            && !section.is_empty()
            && !section.contains(['/', '~'])
            && let Some(policy) = spec["policy"].as_object_mut()
        {
            policy
                .entry(section.to_owned())
                .or_insert_with(|| value.clone());
        }
    }
}

impl Sandbox {
    fn validate(&self) -> Result<()> {
        openshell_policy_schema::parse_policy_bytes(&serde_json::to_vec(&self.settings.policy)?)
            .map_err(|e| anyhow::anyhow!("OpenShell policy: {e:#}"))?;
        ensure!(
            self.source.is_some() || self.tasks.is_empty(),
            "select a sandbox source before enabling workloads"
        );
        if let Some(ImageSource::Direct(DirectSource::Template(name))) = &self.source {
            ensure!(
                !name.trim().is_empty() && !name.contains(['\0', '\n', '\r']),
                "invalid sandbox template name"
            );
        }
        for (name, value) in &self.settings.environment {
            ensure!(
                !name.contains(['\n', '\r', '\0']),
                "OpenShell environment variable names must be single-line text"
            );
            ensure!(
                !value.contains(['\n', '\r', '\0']),
                "OpenShell environment variable {name} must be single-line text. Use compact JSON for configuration."
            );
        }
        for (name, entry) in &self.tasks {
            ensure!(
                !name.is_empty()
                    && name.len() <= MAX_SERVICE_NAME
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
                "invalid task service name"
            );
            ensure!(
                entry.program.starts_with('/')
                    && !entry.program.contains('\0')
                    && entry.args.iter().all(|arg| !arg.contains('\0')),
                "task {name} needs an absolute executable and valid argv"
            );
        }
        if matches!(self.source, Some(ImageSource::RegisteredImage)) {
            ensure!(
                self.tasks
                    .values()
                    .all(|entry| entry.program == GUEST_LAUNCHER && entry.args.is_empty()),
                "registered image services require the bundled launcher"
            );
        }
        isolation::admits(self.settings.isolation, &self.source, &self.settings)?;
        if let Some(ImageSource::Direct(DirectSource::RootfsArchive(name))) = &self.source {
            ensure!(
                !name.starts_with('.')
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    && ROOTFS_ARCHIVE_EXTENSIONS
                        .iter()
                        .any(|ext| name.ends_with(ext)),
                "select a rootfs archive from the worker image directory"
            );
        }
        ensure!(
            self.settings
                .driver_config
                .as_ref()
                .is_none_or(Value::is_object),
            "driver configuration must be a driver-keyed object"
        );
        Ok(())
    }
}

impl Specification {
    fn validate(&self) -> Result<()> {
        for (name, rule) in &self.policies {
            ensure!(
                !name.trim().is_empty() && !rule.requires.is_empty(),
                "policy requires a name and at least one check"
            );
            ensure!(
                rule.selector.keys().all(|key| valid_metadata_key(key)),
                "invalid policy selector key"
            );
            validate_checks(&rule.requires)?;
        }
        for (id, agent) in &self.workers {
            ensure!(!id.trim().is_empty(), "worker identity required");
            agent.sandbox.validate()?;
            for key in agent
                .labels
                .keys()
                .chain(agent.sandbox.settings.environment.keys())
                .chain(agent.sandbox.settings.annotations.keys())
            {
                ensure!(valid_metadata_key(key), "invalid metadata key");
            }
            validate_checks(&agent.additional)?;
        }
        for waiver in &self.exceptions {
            ensure!(
                self.workers.contains_key(&waiver.worker)
                    && self.policies.contains_key(&waiver.policy)
                    && !waiver.reason.trim().is_empty()
                    && waiver.expires_at > UnixSeconds::new(0),
                "exception requires a known worker, policy, reason and expiry"
            );
        }
        Ok(())
    }
}

impl TryFrom<Specification> for Governance {
    type Error = anyhow::Error;

    fn try_from(mut spec: Specification) -> Result<Self> {
        // Expand profile options first, so validation and every policy
        // decision see the configuration that will be launched.
        for worker in spec.workers.values_mut() {
            container_engine::provision(&mut worker.sandbox.settings)?;
        }
        spec.validate()?;
        Ok(Self(spec))
    }
}

impl Governance {
    /// Deliver only this worker's profile and the policies that apply to its labels.
    pub fn for_worker(&self, id: &str) -> Result<Self> {
        let worker = self.0.workers.get(id).context("unknown worker")?;
        let policies: BTreeMap<_, _> = self
            .0
            .policies
            .iter()
            .filter(|(_, rule)| rule.selects(&worker.labels))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let exceptions = self
            .0
            .exceptions
            .iter()
            .filter(|e| e.worker == id && policies.contains_key(&e.policy))
            .cloned()
            .collect();
        let reserved_labels = self
            .0
            .reserved_labels
            .iter()
            .cloned()
            .chain(
                self.0
                    .policies
                    .values()
                    .flat_map(|p| p.selector.keys().cloned()),
            )
            .collect();
        Specification {
            reserved_labels,
            workers: BTreeMap::from([(id.to_owned(), worker.clone())]),
            policies,
            exceptions,
        }
        .try_into()
    }

    pub fn with_additional(&self, id: &str, checks: Checks) -> Result<Self> {
        let mut spec = self.0.clone();
        let worker = spec.workers.get_mut(id).context("unknown worker")?;
        extend_checks(&mut worker.additional, checks)?;
        spec.try_into()
    }

    pub(crate) fn launch(
        &self,
        profile: &str,
        service: &str,
        constraints: &crate::constraints::Constraints,
        registration: Option<Registration<'_>>,
    ) -> Result<Launch> {
        let admission = self.evaluate(
            profile,
            UnixSeconds::now()?,
            registration.map(|r| r.image),
            constraints,
        )?;
        let mut launch = admission.into_launch(service, registration.map(|r| r.export))?;
        for (key, value) in &constraints.labels {
            ensure!(
                valid_metadata_key(key) && !value.contains(['\0', '\n', '\r']),
                "invalid invocation label"
            );
            if launch.labels.get(key) == Some(value) {
                continue;
            }
            ensure!(
                !launch.labels.contains_key(key)
                    && !self.0.reserved_labels.contains(key)
                    && !self
                        .0
                        .policies
                        .values()
                        .any(|p| p.selector.contains_key(key)),
                "invocation cannot set operator label {key}"
            );
            launch.labels.insert(key.clone(), value.clone());
        }
        Ok(launch)
    }

    pub(crate) fn has_worker(&self, id: &str) -> bool {
        self.0.workers.contains_key(id)
    }

    pub(crate) fn policy_preview(&self, id: &str) -> Result<Value> {
        let evaluated = self.evaluate(id, UnixSeconds::now()?, None, &Default::default())?;
        let rules: Vec<_> = evaluated
            .receipt
            .decisions
            .iter()
            .map(|(name, disposition)| {
                let rule = &self.0.policies[name];
                serde_json::json!({"name": name, "selector": rule.selector,
                "fields": rule.requires.keys().collect::<Vec<_>>(),
                "disposition": disposition})
            })
            .collect();
        Ok(
            serde_json::json!({"profile": id, "labels": evaluated.labels,
            "isolation": evaluated.sandbox.settings.isolation,
            "rules": rules, "policy": evaluated.sandbox.settings.policy}),
        )
    }

    pub fn admit(&self, id: &str) -> Result<Admission> {
        self.admit_at(id, UnixSeconds::now()?)
    }

    pub fn admit_at(&self, id: &str, now: UnixSeconds) -> Result<Admission> {
        let evaluated = self.evaluate(id, now, None, &Default::default())?;
        Ok(Admission {
            receipt: evaluated.receipt,
            labels: evaluated.labels,
            programs: evaluated
                .sandbox
                .tasks
                .into_iter()
                .map(|(name, entry)| (name, entry.program))
                .collect(),
        })
    }

    fn evaluate(
        &self,
        id: &str,
        now: UnixSeconds,
        image: Option<&crate::PinnedImage>,
        constraints: &crate::constraints::Constraints,
    ) -> Result<Evaluated> {
        let agent = self
            .0
            .workers
            .get(id)
            .context("worker has no centrally assigned profile")?;
        let mut sandbox = agent.sandbox.clone();
        if let Some(image) = image {
            ensure!(
                matches!(sandbox.source, Some(ImageSource::RegisteredImage)),
                "profile does not accept registered images"
            );
            sandbox.source = Some(ImageSource::Direct(DirectSource::Image(image.clone())));
        }
        let mut spec = serde_json::to_value(sandbox)?;
        // These native settings can only remove capabilities. Other local checks
        // are admission predicates and cannot mutate the launch configuration.
        for (pointer, value) in &agent.additional {
            let restrictive = match pointer.as_str() {
                "/providers" => value.as_array().is_some_and(Vec::is_empty),
                "/policy/network_policies" => {
                    value.as_object().is_some_and(serde_json::Map::is_empty)
                }
                "/approval_mode" => value.as_str() == Some(ApprovalMode::Manual.as_str()),
                _ => false,
            };
            if restrictive && let Some(field) = spec.pointer_mut(pointer) {
                *field = value.clone();
            }
        }
        let mut decisions = BTreeMap::new();
        let mut expires_at: Option<UnixSeconds> = None;
        for (name, rule) in &self.0.policies {
            if !rule.selects(&agent.labels) {
                continue;
            }
            if let Some(end) = self
                .0
                .exceptions
                .iter()
                .filter(|e| {
                    e.worker == id
                        && e.policy == *name
                        && e.approved_requirement == *rule
                        && now < e.expires_at
                })
                .map(|e| e.expires_at)
                .max()
            {
                expires_at = Some(expires_at.map_or(end, |earlier| earlier.min(end)));
                decisions.insert(name.clone(), Disposition::Excepted);
            } else {
                inherit_sections(&mut spec, &rule.requires);
                decisions.insert(name.clone(), Disposition::Enforced);
            }
        }
        constraints.apply(&mut spec["policy"])?;
        for (name, decision) in &decisions {
            if *decision == Disposition::Enforced {
                enforce(&self.0.policies[name].requires, &spec, name)?;
            }
        }
        enforce(&agent.additional, &spec, "worker policy")?;
        let sandbox: Sandbox = serde_json::from_value(spec)?;
        sandbox.validate()?;
        Ok(Evaluated {
            receipt: Receipt {
                profile: id.to_owned(),
                isolation: sandbox.settings.isolation,
                decisions,
                expires_at,
            },
            labels: agent.labels.clone(),
            sandbox,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config() -> Specification {
        serde_json::from_value(json!({
            "workers":{"a":{"labels":{"env":"prod"},"sandbox":{"policy":{"version":1}}}},
            "policies":{"protected":{"selector":{"env":"prod"},"requires":{"/policy/network_policies":{}}}},
            "exceptions":[]
        })).unwrap()
    }

    fn admit(spec: &Specification, id: &str, now: i64) -> Result<Evaluated> {
        Governance::try_from(spec.clone())?.evaluate(
            id,
            UnixSeconds::new(now),
            None,
            &Default::default(),
        )
    }

    #[test]
    fn policies_govern_the_launched_container_engine_configuration() {
        let mut spec = config();
        let worker = spec.workers.get_mut("a").unwrap();
        worker.sandbox.settings.container_engine = Some(container_engine::ContainerEngine::Docker);
        worker.sandbox.settings.policy["network_policies"] = json!({});
        let shared = json!([
            "/sandbox",
            "/run/playlet-engine/socket",
            "/run/playlet-engine/tmp"
        ]);
        let rule = &mut spec.policies.get_mut("protected").unwrap().requires;
        rule.insert(
            "/policy/filesystem_policy/read_write".into(),
            shared.clone(),
        );
        rule.insert(
            "/environment/DOCKER_HOST".into(),
            json!("unix:///run/playlet-engine/socket/docker.sock"),
        );
        let admitted = admit(&spec, "a", 0).unwrap();
        assert_eq!(
            admitted.sandbox.settings.policy["filesystem_policy"]["read_write"],
            shared
        );
        // The delivered per-worker configuration round-trips unchanged.
        let governance = Governance::try_from(spec.clone()).unwrap();
        let reparsed: Governance =
            serde_json::from_value(serde_json::to_value(&governance).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&reparsed).unwrap(),
            serde_json::to_value(&governance).unwrap()
        );
        // A rule can still forbid the engine's access outright.
        spec.policies
            .get_mut("protected")
            .unwrap()
            .requires
            .insert("/policy/filesystem_policy/read_write".into(), json!([]));
        assert!(admit(&spec, "a", 0).is_err());
    }

    fn network(mask: u8) -> Value {
        let mut rules = serde_json::Map::new();
        for (bit, name) in [(1, "one"), (2, "two")] {
            if bit & mask != 0 {
                rules.insert(name.into(), json!({}));
            }
        }
        Value::Object(rules)
    }

    fn check_network_pair(policy: &Governance, allowed: u8, first: u8, second: u8) {
        let policies = [first, second].map(|mask| {
            (
                format!("mask-{mask}"),
                json!({"version":1,"network_policies":network(mask)}),
            )
        });
        let constraints = crate::constraints::Constraints {
            policies: policies.into(),
            ..Default::default()
        };
        let intersection = allowed & first & second;
        for now in [9, 10] {
            let expected =
                (first | second) & !allowed == 0 && (now < 10 || intersection == allowed);
            let admission = policy.evaluate("a", UnixSeconds::new(now), None, &constraints);
            assert_eq!(
                admission.is_ok(),
                expected,
                "allowed={allowed} first={first} second={second} now={now}"
            );
            if let Ok(admission) = admission {
                assert_eq!(
                    admission.sandbox.settings.policy["network_policies"],
                    network(intersection)
                );
                assert_eq!(
                    admission.receipt.expires_at,
                    (now < 10).then_some(UnixSeconds::new(10))
                );
            }
        }
    }

    fn check_network_pairs(policy: &Governance, allowed: u8) {
        for first in 0..4 {
            for second in 0..4 {
                check_network_pair(policy, allowed, first, second);
            }
        }
    }

    #[test]
    fn admission_simulates_every_pair_of_network_restrictions_and_waiver_expiry() {
        for allowed in 0..4 {
            let mut spec = config();
            let sandbox = &mut spec.workers.get_mut("a").unwrap().sandbox;
            sandbox.settings.policy["network_policies"] = network(allowed);
            // The assigned rule requires the worker's exact original network.
            let rule = spec.policies.get_mut("protected").unwrap();
            rule.requires
                .insert("/policy/network_policies".into(), network(allowed));
            spec.exceptions.push(Exception {
                worker: "a".into(),
                policy: "protected".into(),
                approved_requirement: rule.clone(),
                reason: "reviewed".into(),
                expires_at: UnixSeconds::new(10),
            });
            let full = Governance::try_from(spec).unwrap();
            let scoped = full.for_worker("a").unwrap();
            check_network_pairs(&full, allowed);
            check_network_pairs(&scoped, allowed);
        }
    }

    #[test]
    fn additional_worker_checks_accumulate_and_conflicts_refuse_composition() {
        let mut spec = config();
        spec.workers
            .get_mut("a")
            .unwrap()
            .sandbox
            .settings
            .providers
            .push("forge".into());
        let base = Governance::try_from(spec).unwrap();
        let restricted = base
            .with_additional("a", Checks::from([("/providers".into(), json!([]))]))
            .unwrap();
        let scoped = restricted
            .for_worker("a")
            .unwrap()
            .with_additional("a", Checks::new())
            .unwrap();
        assert!(
            scoped
                .evaluate("a", UnixSeconds::new(1), None, &Default::default())
                .unwrap()
                .sandbox
                .settings
                .providers
                .is_empty()
        );
        assert!(
            scoped
                .with_additional("a", Checks::from([("/providers".into(), json!(["forge"]))]))
                .is_err()
        );
        assert_eq!(
            base.evaluate("a", UnixSeconds::new(1), None, &Default::default())
                .unwrap()
                .sandbox
                .settings
                .providers,
            ["forge"]
        );
    }

    #[test]
    fn registered_slot_requires_operator_filesystem_settings_and_the_guest_launcher() {
        let mut profile = serde_json::to_value(config()).unwrap();
        let sandbox = &mut profile["workers"]["a"]["sandbox"];
        sandbox["source"] = json!("registered_image");
        sandbox["tasks"] = json!({"run":{"program":"/playlet-task"}});
        let image = crate::PinnedImage::try_from(format!("app@sha256:{}", "a".repeat(64))).unwrap();
        let launch = |profile: Value| {
            serde_json::from_value::<Governance>(profile)
                .unwrap()
                .launch(
                    "a",
                    "run",
                    &Default::default(),
                    Some(Registration {
                        image: &image,
                        export: WorkspaceExport::Discard,
                    }),
                )
        };
        assert!(launch(profile.clone()).is_err());
        profile["policies"]["protected"]["requires"]["/policy/filesystem_policy"] =
            json!({"read_only":["/playlet-task"]});
        assert!(launch(profile.clone()).is_ok());
        profile["workers"]["a"]["sandbox"]["tasks"]["run"]["program"] = json!("/other");
        assert!(serde_json::from_value::<Governance>(profile).is_err());
    }

    #[test]
    fn fixed_images_and_command_registrations_admit_the_same_references() {
        let digest = "a".repeat(64);
        for (name, valid) in [
            ("registry:5000/team/app", true),
            ("registry:invalid/team/app", false),
            ("team//app", false),
            ("team/app:", false),
            ("app", true),
        ] {
            let reference = format!("{name}@sha256:{digest}");
            let mut profile = serde_json::to_value(config()).unwrap();
            profile["workers"]["a"]["sandbox"]["source"] = json!({"image":reference});
            let command =
                json!({"handle":"version","program":"runner","workdir":"/app","image":reference});
            assert_eq!(
                serde_json::from_value::<Governance>(profile).is_ok(),
                valid,
                "{name}"
            );
            assert_eq!(
                serde_json::from_value::<crate::ImageCommand>(command).is_ok(),
                valid,
                "{name}"
            );
        }
    }

    #[test]
    fn launch_settings_are_typed_so_meaningless_values_do_not_parse() {
        let base = serde_json::to_value(config()).unwrap();
        let sandbox = |field: &str, value: Value| {
            let mut spec = base.clone();
            spec["workers"]["a"]["sandbox"][field] = value;
            serde_json::from_value::<Governance>(spec)
        };
        for (field, value) in [
            ("gpu", json!(0)),
            ("create_retry", json!(0)),
            ("create_retry", json!({"timeout_seconds": 0})),
            ("create_retry", json!("forever")),
            ("approval_mode", json!("maybe")),
            ("container_engine", json!(true)),
        ] {
            assert!(sandbox(field, value.clone()).is_err(), "{field}={value}");
        }
        let settings = |field: &str, value: Value| {
            let Governance(spec) = sandbox(field, value).unwrap();
            spec.workers["a"].sandbox.settings.clone()
        };
        assert_eq!(
            settings("create_retry", json!("disabled")).create_retry,
            Some(CreateRetry::Disabled)
        );
        assert_eq!(
            settings("create_retry", json!({"timeout_seconds": 30})).create_retry,
            Some(CreateRetry::TimeoutSeconds(NonZeroU32::new(30).unwrap()))
        );
        assert_eq!(
            settings("approval_mode", json!("auto")).approval_mode,
            Some(ApprovalMode::Auto)
        );
        assert_eq!(settings("gpu", json!(2)).gpu, NonZeroU32::new(2));
        // The name a policy check compares with is the wire name.
        for mode in [ApprovalMode::Manual, ApprovalMode::Auto] {
            assert_eq!(serde_json::to_value(mode).unwrap(), mode.as_str());
        }
    }

    #[test]
    fn invalid_configuration_cannot_become_governance() {
        let base = serde_json::to_value(config()).unwrap();
        for (pointer, field, value) in [
            ("/workers/a/sandbox", "network_policy", json!({})),
            ("/workers/a/labels", "bad=key", json!("ok")),
            ("/policies/protected", "requires", json!({})),
        ] {
            let mut spec = base.clone();
            spec.pointer_mut(pointer).unwrap()[field] = value;
            assert!(
                serde_json::from_value::<Governance>(spec).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn required_section_is_inherited_and_cannot_be_overridden() {
        let mut g = config();
        assert_eq!(
            admit(&g, "a", 0).unwrap().sandbox.settings.policy["network_policies"],
            json!({})
        );
        assert!(admit(&g, "unknown", 0).is_err());
        g.workers.get_mut("a").unwrap().sandbox.settings.policy["network_policies"] =
            json!({"forge":{}});
        assert!(admit(&g, "a", 0).is_err());
    }

    #[test]
    fn environment_validation_names_the_key_without_disclosing_the_value() {
        let mut g = config();
        for suffix in ["\n", "\r", "\0"] {
            g.workers
                .get_mut("a")
                .unwrap()
                .sandbox
                .settings
                .environment
                .insert("CONFIG".into(), format!("private{suffix}"));
            let message = g.validate().unwrap_err().to_string();
            assert!(message.contains("CONFIG") && !message.contains("private"));
            assert!(admit(&g, "a", 0).is_err());
        }
    }

    #[test]
    fn global_and_label_requirements_apply_together_before_launch() {
        let mut spec = config();
        let mut dev = spec.workers["a"].clone();
        dev.labels.insert("env".into(), "dev".into());
        spec.workers.insert("b".into(), dev);
        spec.policies.insert(
            "baseline".into(),
            serde_json::from_value(json!({
                "selector":{}, "requires":{"/providers":[]}
            }))
            .unwrap(),
        );
        let prod = admit(&spec, "a", 0).unwrap();
        let dev = admit(&spec, "b", 0).unwrap();
        assert_eq!(
            prod.receipt.decisions.get("baseline").copied(),
            Some(Disposition::Enforced)
        );
        assert_eq!(
            dev.receipt.decisions.get("baseline").copied(),
            Some(Disposition::Enforced)
        );
        assert_eq!(
            prod.receipt.decisions.get("protected").copied(),
            Some(Disposition::Enforced)
        );
        assert_eq!(dev.receipt.decisions.get("protected").copied(), None);
        spec.policies
            .get_mut("protected")
            .unwrap()
            .requires
            .insert("/providers".into(), json!(["forge"]));
        assert!(admit(&spec, "a", 0).is_err());
        assert!(admit(&spec, "b", 0).is_ok());
    }

    #[test]
    fn native_schema_checks_profile_and_inherited_settings() {
        let mut g = config();
        g.policies
            .get_mut("protected")
            .unwrap()
            .requires
            .insert("/policy/filesystem_policy".into(), json!({"read_only": 3}));
        assert!(admit(&g, "a", 0).is_err());
        g.workers.get_mut("a").unwrap().sandbox.settings.policy["filesystem_policy"] =
            json!({"read_only": 3});
        assert!(g.validate().is_err());
    }

    #[test]
    fn exception_is_bound_to_agent_policy_contents_and_expiry() {
        let mut g = config();
        g.workers.get_mut("a").unwrap().sandbox.settings.policy["network_policies"] =
            json!({"forge":{}});
        g.workers.insert("b".into(), g.workers["a"].clone());
        g.exceptions.push(Exception {
            worker: "a".into(),
            policy: "protected".into(),
            approved_requirement: g.policies["protected"].clone(),
            expires_at: UnixSeconds::new(10),
            reason: "migration".into(),
        });
        assert_eq!(
            admit(&g, "a", 9)
                .unwrap()
                .receipt
                .decisions
                .get("protected")
                .copied(),
            Some(Disposition::Excepted)
        );
        assert_eq!(
            admit(&g, "a", 9).unwrap().receipt.expires_at,
            Some(UnixSeconds::new(10))
        );
        assert!(admit(&g, "b", 9).is_err());
        assert!(admit(&g, "a", 10).is_err());
        g.policies
            .get_mut("protected")
            .unwrap()
            .requires
            .insert("/providers".into(), json!([]));
        assert!(admit(&g, "a", 9).is_err());
    }

    #[test]
    fn local_checks_can_remove_access_and_cannot_grant_access() {
        let mut g = config();
        let agent = g.workers.get_mut("a").unwrap();
        agent.sandbox.settings.providers = vec!["forge".into()];
        agent.additional.insert("/providers".into(), json!([]));
        assert!(
            admit(&g, "a", 1)
                .unwrap()
                .sandbox
                .settings
                .providers
                .is_empty()
        );
        g.workers
            .get_mut("a")
            .unwrap()
            .additional
            .insert("/policy/network_policies".into(), json!({"external":{}}));
        assert!(admit(&g, "a", 1).is_err());
    }

    #[test]
    fn a_policy_decides_where_container_isolation_runs() {
        let mut spec = config();
        let rule = spec.policies.get_mut("protected").unwrap();
        rule.requires = [("/isolation".into(), json!("vm"))].into();
        // A profile that names no isolation runs in a VM, which the rule admits.
        let admitted = admit(&spec, "a", 1).unwrap();
        assert_eq!(admitted.sandbox.settings.isolation, Isolation::Vm);
        assert_eq!(admitted.receipt.isolation, Isolation::Vm);
        let sandbox = &mut spec.workers.get_mut("a").unwrap().sandbox;
        sandbox.settings.isolation = Isolation::Container;
        let refused = admit(&spec, "a", 1).err().unwrap();
        assert!(refused.to_string().contains("/isolation"), "{refused}");
        // A worker the rule does not select may run in a container.
        spec.workers.get_mut("a").unwrap().labels = [("env".into(), "dev".into())].into();
        assert_eq!(
            admit(&spec, "a", 1).unwrap().receipt.isolation,
            Isolation::Container
        );
        // A rule may require container isolation as well, and a reviewed
        // exception waives a vm requirement until it expires.
        let mut spec = config();
        spec.workers
            .get_mut("a")
            .unwrap()
            .sandbox
            .settings
            .isolation = Isolation::Container;
        let rule = spec.policies.get_mut("protected").unwrap();
        rule.requires = [("/isolation".into(), json!("vm"))].into();
        let approved_requirement = rule.clone();
        spec.exceptions.push(Exception {
            worker: "a".into(),
            policy: "protected".into(),
            approved_requirement,
            reason: "no KVM in this pool yet".into(),
            expires_at: UnixSeconds::new(10),
        });
        assert!(admit(&spec, "a", 9).is_ok());
        assert!(admit(&spec, "a", 10).is_err());
    }

    #[test]
    fn container_isolation_refuses_what_only_a_vm_can_launch() {
        let base = serde_json::to_value(config()).unwrap();
        for (field, value) in [
            ("source", json!({"rootfs_archive": "agent-rootfs.tar.gz"})),
            ("container_engine", json!("docker")),
        ] {
            for (isolation, valid) in [("vm", true), ("container", false)] {
                let mut spec = base.clone();
                let sandbox = spec.pointer_mut("/workers/a/sandbox").unwrap();
                sandbox[field] = value.clone();
                sandbox["isolation"] = json!(isolation);
                assert_eq!(
                    serde_json::from_value::<Governance>(spec).is_ok(),
                    valid,
                    "{field} in {isolation}"
                );
            }
        }
        // The wire names are the ones a policy compares with.
        for isolation in [Isolation::Vm, Isolation::Container] {
            assert_eq!(serde_json::to_value(isolation).unwrap(), isolation.as_str());
        }
        let mut spec = base;
        spec["workers"]["a"]["sandbox"]["isolation"] = json!("process");
        assert!(serde_json::from_value::<Governance>(spec).is_err());
    }
}
