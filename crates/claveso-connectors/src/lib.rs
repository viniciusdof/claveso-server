//! Built-in connectors shipped with Claveso.

pub mod deezer;
pub mod lastfm;
pub mod listenbrainz;
pub mod lrclib;
mod util;

#[cfg(test)]
mod testing;

pub use util::fold;

use std::sync::Arc;

use claveso_connector::Connector;

/// Production built-ins, in registration order; tests add their own doubles.
#[must_use]
pub fn builtins() -> Vec<Arc<dyn Connector>> {
    vec![
        Arc::new(listenbrainz::ListenBrainzConnector::new()),
        Arc::new(lrclib::LrclibConnector::new()),
        Arc::new(lastfm::LastFmConnector::new()),
        Arc::new(deezer::DeezerConnector::new()),
    ]
}
