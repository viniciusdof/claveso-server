//! Built-in connectors shipped with Claveso.

pub mod fake;
pub mod listenbrainz;
pub mod lrclib;

#[cfg(test)]
mod testing;

use std::sync::Arc;

use claveso_connector::Connector;

/// Production built-ins, in registration order; tests add their own doubles.
#[must_use]
pub fn builtins() -> Vec<Arc<dyn Connector>> {
    vec![
        Arc::new(listenbrainz::ListenBrainzConnector::new()),
        Arc::new(lrclib::LrclibConnector::new()),
    ]
}
