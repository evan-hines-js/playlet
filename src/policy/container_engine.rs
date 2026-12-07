//! The private container engine of a Docker-enabled runner.
//!
//! The runner's VM driver starts one engine per job and shares its socket
//! and temp directory with the workload. A profile opts in with
//! `container_engine: docker`. Playlet then owns the environment and the
//! filesystem access the engine needs, so a profile cannot select the engine
//! with a partial or conflicting configuration.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Settings;

/// A container engine the runner's VM driver starts beside each job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContainerEngine {
    /// Docker 27 under gVisor, from the operator's engine bundle.
    Docker,
}

/// The job workspace, shared with the engine.
const WORKSPACE: &str = "/sandbox";
/// The directory holding the engine's Docker socket.
const SOCKET_DIR: &str = "/run/playlet-engine/socket";
/// The temp directory the engine and workload share, for runner tools.
const TEMP_DIR: &str = "/run/playlet-engine/tmp";

/// The engine's Docker socket, in `SOCKET_DIR`.
const DOCKER_HOST: &str = "unix:///run/playlet-engine/socket/docker.sock";

const SHARED: [&str; 3] = [WORKSPACE, SOCKET_DIR, TEMP_DIR];
const ENVIRONMENT: [(&str, &str); 2] = [("DOCKER_HOST", DOCKER_HOST), ("RUNNER_TEMP", TEMP_DIR)];

/// Give a sandbox that uses the engine its environment and read-write access
/// to every shared directory. Profiles may restate these values but not
/// contradict them, and may not narrow a shared directory to read-only.
/// Applying it again leaves the settings unchanged.
pub(super) fn provision(settings: &mut Settings) -> Result<()> {
    match settings.container_engine {
        None => return Ok(()),
        Some(ContainerEngine::Docker) => {}
    }
    for (name, value) in ENVIRONMENT {
        let current = settings
            .environment
            .entry(name.to_owned())
            .or_insert_with(|| value.to_owned());
        ensure!(
            current == value,
            "the container engine sets {name}; remove it from the profile environment"
        );
    }
    let policy = settings
        .policy
        .as_object_mut()
        .context("the container engine needs an OpenShell policy object")?;
    let filesystem = policy
        .entry("filesystem_policy")
        .or_insert_with(|| Value::Object(Default::default()))
        .as_object_mut()
        .context("filesystem_policy must be an object")?;
    if let Some(read_only) = filesystem.get("read_only") {
        for entry in paths(read_only, "read_only")? {
            if let Some(shared) = SHARED
                .iter()
                .find(|shared| Path::new(entry).starts_with(shared))
            {
                bail!("the container engine shares {shared} read-write; remove read-only {entry}");
            }
        }
    }
    let read_write = filesystem
        .entry("read_write")
        .or_insert_with(|| Value::Array(Vec::new()));
    paths(read_write, "read_write")?;
    let read_write = read_write
        .as_array_mut()
        .context("filesystem_policy.read_write must be a list of paths")?;
    for shared in SHARED {
        if !read_write.iter().any(|entry| entry == shared) {
            read_write.push(shared.into());
        }
    }
    Ok(())
}

fn paths<'a>(list: &'a Value, field: &str) -> Result<Vec<&'a str>> {
    list.as_array()
        .and_then(|entries| entries.iter().map(Value::as_str).collect())
        .with_context(|| format!("filesystem_policy.{field} must be a list of paths"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn engine(policy: Value) -> Settings {
        Settings {
            container_engine: Some(ContainerEngine::Docker),
            policy,
            ..Default::default()
        }
    }

    fn read_write(settings: &Settings) -> &Value {
        &settings.policy["filesystem_policy"]["read_write"]
    }

    #[test]
    fn profiles_name_the_engine_and_omit_it_when_unused() {
        let settings: Settings =
            serde_json::from_value(json!({"container_engine": "docker"})).unwrap();
        assert_eq!(settings.container_engine, Some(ContainerEngine::Docker));
        for invalid in [json!(true), json!("podman"), json!(null)] {
            let parsed = serde_json::from_value::<Settings>(json!({"container_engine": invalid}));
            assert!(
                invalid.is_null() == parsed.is_ok(),
                "{invalid} parsed as {parsed:?}"
            );
        }
        let unused = serde_json::to_value(Settings::default()).unwrap();
        assert!(unused.get("container_engine").is_none(), "{unused}");
    }

    #[test]
    fn the_socket_is_inside_the_shared_socket_directory() {
        let socket = DOCKER_HOST.strip_prefix("unix://").unwrap();
        assert_eq!(Path::new(socket).parent(), Some(Path::new(SOCKET_DIR)));
    }

    #[test]
    fn profiles_without_the_engine_are_unchanged() {
        let mut settings = Settings {
            policy: json!({"filesystem_policy": {"read_only": ["/sandbox"]}}),
            ..Default::default()
        };
        let before = serde_json::to_value(&settings).unwrap();
        provision(&mut settings).unwrap();
        assert_eq!(serde_json::to_value(&settings).unwrap(), before);
    }

    #[test]
    fn the_engine_adds_its_environment_and_shared_directories() {
        let mut settings = engine(json!({"filesystem_policy": {"read_write": ["/work"]}}));
        provision(&mut settings).unwrap();
        assert_eq!(
            settings.environment,
            ENVIRONMENT
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        );
        assert_eq!(
            read_write(&settings),
            &json!(["/work", WORKSPACE, SOCKET_DIR, TEMP_DIR])
        );
    }

    #[test]
    fn the_engine_creates_a_missing_filesystem_policy() {
        let mut settings = engine(json!({}));
        provision(&mut settings).unwrap();
        assert_eq!(read_write(&settings), &json!(SHARED));
    }

    #[test]
    fn provisioning_is_idempotent_and_keeps_restated_values() {
        let mut settings = engine(json!({"filesystem_policy": {"read_write": [TEMP_DIR]}}));
        settings
            .environment
            .insert("DOCKER_HOST".into(), ENVIRONMENT[0].1.into());
        provision(&mut settings).unwrap();
        let once = serde_json::to_value(&settings).unwrap();
        provision(&mut settings).unwrap();
        assert_eq!(serde_json::to_value(&settings).unwrap(), once);
        assert_eq!(
            read_write(&settings),
            &json!([TEMP_DIR, WORKSPACE, SOCKET_DIR])
        );
    }

    #[test]
    fn profiles_cannot_redirect_the_engine_environment() {
        for (name, _) in ENVIRONMENT {
            let mut settings = engine(json!({}));
            settings.environment.insert(name.into(), "elsewhere".into());
            let error = provision(&mut settings).unwrap_err().to_string();
            assert!(error.contains(name), "{error}");
        }
    }

    #[test]
    fn profiles_cannot_narrow_a_shared_directory() {
        for entry in ["/sandbox", "/sandbox/sealed", "/run/playlet-engine/socket"] {
            let mut settings = engine(json!({"filesystem_policy": {"read_only": ["/usr", entry]}}));
            let error = provision(&mut settings).unwrap_err().to_string();
            assert!(error.contains(entry), "{error}");
        }
        // A sibling that merely shares a prefix is not under a shared path.
        let mut settings = engine(json!({"filesystem_policy": {"read_only": ["/sandboxes"]}}));
        provision(&mut settings).unwrap();
    }

    #[test]
    fn malformed_policies_are_rejected() {
        for policy in [
            json!(null),
            json!({"filesystem_policy": []}),
            json!({"filesystem_policy": {"read_write": "/sandbox"}}),
            json!({"filesystem_policy": {"read_write": [1]}}),
            json!({"filesystem_policy": {"read_only": {"path": "/x"}}}),
        ] {
            assert!(provision(&mut engine(policy.clone())).is_err(), "{policy}");
        }
    }
}
