//! Run finite tasks in policy-governed OpenShell sandboxes.
mod task;
pub use task::{Outputs, Report};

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
pub use executor::{ExecutionError, Executor};
