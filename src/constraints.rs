//! Restrictions applied after operator governance and image binding.
use crate::{UnixSeconds, policy::Labels};
use anyhow::{Context, Result, ensure};
use serde_json::Value;

#[derive(Clone, Default)]
pub struct Constraints {
    pub labels: Labels,
    pub expires_at: Option<UnixSeconds>,
    pub policies: Vec<(String, Value)>,
}

pub fn validate_policy(policy: &Value) -> Result<()> {
    let fields = policy
        .as_object()
        .context("Expected an OpenShell JSON object")?;
    ensure!(
        fields.get("version") == Some(&1.into()) && fields.len() > 1,
        "Include version 1 and at least one OpenShell policy section"
    );
    openshell_policy_schema::parse_policy_bytes(&serde_json::to_vec(policy)?)
        .map_err(|e| anyhow::anyhow!("OpenShell policy: {e:#}"))?;
    Ok(())
}

impl Constraints {
    pub(crate) fn combine(mut self, other: Self) -> Result<Self> {
        crate::policy::extend_checks(&mut self.labels, other.labels)?;
        self.expires_at = self.expires_at.into_iter().chain(other.expires_at).min();
        self.policies.extend(other.policies);
        Ok(self)
    }

    pub fn apply(&self, base: &mut Value) -> Result<()> {
        // Intersect complete network rules. A selected rule must already be
        // permitted by the operator, including all endpoint and binary restrictions.
        let mut narrowed = base.clone();
        for (name, policy) in &self.policies {
            validate_policy(policy)?;
            for (key, requested) in policy.as_object().unwrap() {
                enforce_section(&mut narrowed, base, name, key, requested)?;
            }
        }
        *base = narrowed;
        Ok(())
    }
}

fn enforce_section(
    base: &mut Value,
    original: &Value,
    name: &str,
    key: &str,
    requested: &Value,
) -> Result<()> {
    if key == "network_policies" {
        let allowed = requested
            .as_object()
            .context("Expected named network policies")?;
        ensure!(
            allowed.iter().all(|(k, v)| original[key].get(k) == Some(v)),
            "{name} requests network access outside the worker profile"
        );
        if let Some(current) = base[key].as_object_mut() {
            current.retain(|k, _| allowed.contains_key(k));
        } else {
            base[key] = serde_json::json!({});
        }
    } else {
        ensure!(
            original.get(key) == Some(requested),
            "{name} requires a different {key} setting"
        );
    }
    Ok(())
}
