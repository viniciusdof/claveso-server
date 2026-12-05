//! Built-in connectors shipped with Claveso.

pub mod fake;

use std::sync::Arc;

use claveso_connector::Connector;

/// Every compiled-in connector, in registration order.
#[must_use]
pub fn builtins() -> Vec<Arc<dyn Connector>> {
    vec![Arc::new(fake::FakeConnector::new())]
}
