//! Run finite tasks in policy-governed OpenShell sandboxes.
mod image_command;
pub use image_command::{CommandSpec, ImageCommand, PinnedImage};
pub mod protocol;
pub use protocol::CheckpointArchive;
mod task;
pub use task::{Outputs, Report};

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

#[cfg(feature = "executor")]
pub use sandbox::ServiceSession;

/// Work a host performs within the lifetime of a borrowed service session.
#[cfg(feature = "executor")]
pub type SessionWork<'a, T> =
    std::pin::Pin<Box<dyn Future<Output = Result<T, RunError>> + Send + 'a>>;
