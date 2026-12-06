//! Central admission runs against the fully specified OpenShell launch configuration.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

pub type Labels = BTreeMap<String, String>;
type Checks = BTreeMap<String, Value>;

/// Operator configuration validated before it can be used to admit work.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Specification")]
pub struct Governance(Specification);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Specification {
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
    pub provision_timeout_seconds: Option<std::num::NonZeroU32>,
    pub create_retry_seconds: Option<u32>,
    pub providers: Vec<String>,
    pub environment: Labels,
    pub annotations: Labels,
    pub cpu: Option<String>,
    pub memory: Option<String>,
    pub gpu: Option<u32>,
    pub driver_config: Option<Value>,
    pub approval_mode: Option<String>,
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
pub(crate) enum ImageSource {
    RegisteredImage,
    #[serde(skip)]
    StagedImage(std::path::PathBuf),
    Image(String),
    Template(String),
    RootfsArchive(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Requirement {
    pub selector: Labels,
    pub requires: Checks,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Exception {
    pub worker: String,
    pub policy: String,
    // Bind the approval to the exact requirement that was reviewed.
    pub approved_requirement: Requirement,
    pub reason: String,
    pub expires_at: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disposition {
    Enforced,
    Excepted,
}

/// Evidence of a successful admission. Only the policy evaluator constructs it.
pub struct Admission {
    labels: Labels,
    sandbox: Sandbox,
    decisions: BTreeMap<String, Disposition>,
}

impl Admission {
    /// Service and executable names visible to workflow authors after admission.
    pub fn programs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.sandbox
            .tasks
            .iter()
            .map(|(name, entry)| (name.as_str(), entry.program.as_str()))
    }

    pub fn labels(&self) -> &Labels {
        &self.labels
    }

    pub fn disposition(&self, policy: &str) -> Option<Disposition> {
        self.decisions.get(policy).copied()
    }

    pub(crate) fn into_launch(mut self, service: &str) -> Result<Launch> {
        let entry = self
            .sandbox
            .tasks
            .remove(service)
            .context("worker profile does not allow that service")?;
        let source = self
            .sandbox
            .source
            .take()
            .context("worker profile has no sandbox source")?;
        ensure!(
            !matches!(source, ImageSource::RegisteredImage),
            "image slot has no pinned revision"
        );
        Ok(Launch {
            labels: self.labels,
            settings: self.sandbox.settings,
            source,
            entry,
        })
    }
}

pub(crate) struct Launch {
    pub labels: Labels,
    pub settings: Settings,
    pub source: ImageSource,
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
        if let Some(ImageSource::Template(name)) = &self.source {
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
                    && name.len() <= 128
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
        if let Some(ImageSource::Image(image)) = &self.source {
            ensure!(
                image
                    .rsplit_once("@sha256:")
                    .is_some_and(|(repo, digest)| !repo.is_empty()
                        && !repo.starts_with('/')
                        && !repo.starts_with('.')
                        && digest.len() == 64
                        && digest.bytes().all(|b| b.is_ascii_hexdigit())),
                "sandbox image must be pinned by digest"
            );
        }
        if let Some(ImageSource::RootfsArchive(name)) = &self.source {
            ensure!(
                !name.starts_with('.')
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    && [".tar", ".tar.gz", ".tgz"]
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
        ensure!(self.settings.gpu != Some(0), "GPU count must be positive");
        ensure!(
            self.settings
                .approval_mode
                .as_deref()
                .is_none_or(|v| matches!(v, "manual" | "auto")),
            "invalid approval mode"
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
                    && waiver.expires_at > 0,
                "exception requires a known worker, policy, reason and expiry"
            );
        }
        Ok(())
    }
}

impl TryFrom<Specification> for Governance {
    type Error = anyhow::Error;

    fn try_from(spec: Specification) -> Result<Self> {
        spec.validate()?;
        Ok(Self(spec))
    }
}

impl Governance {
    /// Resolve the operator's explicit image slot before evaluating all admission rules.
    pub(crate) fn bind_image(&mut self, profile: &str, image: &str, paths: &[&str]) -> Result<()> {
        let sandbox = &mut self
            .0
            .workers
            .get_mut(profile)
            .context("Unknown image profile")?
            .sandbox;
        ensure!(
            matches!(sandbox.source, Some(ImageSource::RegisteredImage)),
            "Profile does not accept registered images"
        );
        let (repo, digest) = image
            .split_once("@sha256:")
            .context("Expected a pinned OCI image")?;
        ensure!(
            repo.split('/')
                .all(|s| !s.is_empty() && s != "." && s != "..")
                && repo
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"./-_:".contains(&b))
                && digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid OCI repository or digest"
        );
        sandbox.source = Some(ImageSource::Image(image.into()));
        let read = sandbox
            .settings
            .policy
            .pointer_mut("/filesystem_policy/read_only")
            .and_then(Value::as_array_mut)
            .context("Image profile must declare read-only guest paths")?;
        for path in paths {
            // Permit an image's application paths while preserving OpenShell's private runtime directories.
            if !path.starts_with('/') || *path == "/" {
                continue;
            }
            let first = path[1..].split('/').next().unwrap_or_default();
            ensure!(
                !first.is_empty()
                    && !first.starts_with('.')
                    && !matches!(
                        first,
                        "proc" | "dev" | "sys" | "run" | "boot" | "root" | "staging" | "state"
                    )
                    && !path.split('/').any(|s| s == "." || s == "..")
                    && !path.starts_with("/opt/openshell")
                    && !path.starts_with("/etc/openshell"),
                "Image executable or working directory uses a reserved guest path"
            );
            if !read.iter().any(|v| v.as_str() == Some(path)) {
                read.push(Value::from(*path));
            }
        }
        sandbox.validate()
    }

    pub(crate) fn launch(&self, profile: &str, service: &str, labels: &Labels) -> Result<Launch> {
        let mut launch = self.admit(profile)?.into_launch(service)?;
        for (key, value) in labels {
            ensure!(
                valid_metadata_key(key) && !value.contains(['\0', '\n', '\r']),
                "invalid invocation label"
            );
            if launch.labels.get(key) == Some(value) {
                continue;
            }
            ensure!(
                !launch.labels.contains_key(key)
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

    /// Public assignment metadata. Launch settings can contain operator credentials.
    pub fn assignments(&self, id: &str) -> Result<Value> {
        let admission = self.admit(id)?;
        let rules: Vec<_> = admission
            .decisions
            .iter()
            .map(|(name, disposition)| {
                let rule = &self.0.policies[name];
                serde_json::json!({"name": name, "selector": rule.selector,
                "fields":rule.requires.keys().collect::<Vec<_>>(),
                "enforced": *disposition == Disposition::Enforced})
            })
            .collect();
        Ok(
            serde_json::json!({"profile":id,"labels":admission.labels,"rules":rules,"policy":admission.sandbox.settings.policy}),
        )
    }

    pub fn admit(&self, id: &str) -> Result<Admission> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_secs()
            .try_into()?;
        self.admit_at(id, now)
    }

    fn admit_at(&self, id: &str, now: i64) -> Result<Admission> {
        let agent = self
            .0
            .workers
            .get(id)
            .context("worker has no centrally assigned profile")?;
        let mut spec = serde_json::to_value(&agent.sandbox)?;
        // These native settings can only remove capabilities. Other local checks
        // are admission predicates and cannot mutate the launch configuration.
        for (pointer, value) in &agent.additional {
            let restrictive = match pointer.as_str() {
                "/providers" => value.as_array().is_some_and(Vec::is_empty),
                "/policy/network_policies" => {
                    value.as_object().is_some_and(serde_json::Map::is_empty)
                }
                "/approval_mode" => value.as_str() == Some("manual"),
                _ => false,
            };
            if restrictive && let Some(field) = spec.pointer_mut(pointer) {
                *field = value.clone();
            }
        }
        let mut decisions = BTreeMap::new();
        for (name, rule) in &self.0.policies {
            if !rule
                .selector
                .iter()
                .all(|(k, v)| agent.labels.get(k) == Some(v))
            {
                continue;
            }
            if self.0.exceptions.iter().any(|e| {
                e.worker == id
                    && e.policy == *name
                    && e.approved_requirement == *rule
                    && now < e.expires_at
            }) {
                decisions.insert(name.clone(), Disposition::Excepted);
            } else {
                inherit_sections(&mut spec, &rule.requires);
                decisions.insert(name.clone(), Disposition::Enforced);
            }
        }
        for (name, decision) in &decisions {
            if *decision == Disposition::Enforced {
                enforce(&self.0.policies[name].requires, &spec, name)?;
            }
        }
        enforce(&agent.additional, &spec, "worker policy")?;
        let sandbox: Sandbox = serde_json::from_value(spec)?;
        sandbox.validate()?;
        Ok(Admission {
            labels: agent.labels.clone(),
            sandbox,
            decisions,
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

    fn admit(spec: &Specification, id: &str, now: i64) -> Result<Admission> {
        Governance::try_from(spec.clone())?.admit_at(id, now)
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
        assert_eq!(prod.disposition("baseline"), Some(Disposition::Enforced));
        assert_eq!(dev.disposition("baseline"), Some(Disposition::Enforced));
        assert_eq!(prod.disposition("protected"), Some(Disposition::Enforced));
        assert_eq!(dev.disposition("protected"), None);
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
            expires_at: 10,
            reason: "migration".into(),
        });
        assert_eq!(
            admit(&g, "a", 9).unwrap().disposition("protected"),
            Some(Disposition::Excepted)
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
}
