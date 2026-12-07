//! Run finite tasks in policy-governed OpenShell sandboxes.
mod image_command;
pub use image_command::{CommandSpec, ImageCommand, PinnedImage};
pub mod protocol;
pub use protocol::CheckpointArchive;
mod task;
pub use task::{Outputs, Report};
mod units;
pub use units::{Bytes, UnixSeconds};

#[cfg(feature = "executor")]
mod attempt;
#[cfg(feature = "executor")]
pub use attempt::{Attempt, GatewayTarget, SandboxId};
#[cfg(feature = "executor")]
mod capture;
#[cfg(feature = "executor")]
pub mod constraints;
#[cfg(feature = "executor")]
mod deadline;
#[cfg(feature = "executor")]
mod executor;
#[cfg(feature = "executor")]
mod image;
#[cfg(feature = "executor")]
pub mod policy;
#[cfg(feature = "executor")]
mod sandbox;
#[cfg(feature = "executor")]
mod supervisor;
#[cfg(feature = "executor")]
pub use executor::{ExecutionError, ExecutionOutput, Executor, Invocation, RunError, Workspace};
pub use protocol::{WorkloadProgress, WorkspaceExport};

#[cfg(feature = "executor")]
pub use sandbox::ServiceSession;
