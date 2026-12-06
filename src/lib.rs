//! Run finite tasks in policy-governed OpenShell sandboxes.
mod image_command;
pub use image_command::ImageCommand;
mod task;
pub use task::{Outputs, Report};

#[cfg(feature = "executor")]
mod attempt;
#[cfg(feature = "executor")]
pub use attempt::{Attempt, SandboxId};
#[cfg(feature = "executor")]
pub mod constraints;
#[cfg(feature = "executor")]
mod executor;
#[cfg(feature = "executor")]
mod image;
#[cfg(feature = "executor")]
pub mod policy;
#[cfg(feature = "executor")]
mod sandbox;
#[cfg(feature = "executor")]
pub use executor::{ExecutionError, ExecutionOutput, Executor, Workspace};
