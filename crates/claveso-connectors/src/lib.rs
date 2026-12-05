//! Built-in connectors shipped with Claveso.

pub mod fake;

use std::sync::Arc;

use claveso_connector::Connector;

/// Production built-ins, in registration order; tests add their own doubles.
#[must_use]
pub fn builtins() -> Vec<Arc<dyn Connector>> {
    Vec::new()
}
