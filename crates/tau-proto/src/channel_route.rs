//! Resource identities and human-facing selectors for opt-in bridge routing.
//!
//! A locator names a resource for discovery. Only a bridge can bind it to an
//! authenticated installation and native scope. Neither value grants access.

mod locator;
mod scope;

pub use locator::{RouteLocator, RouteSegment};
pub use scope::{NativeScope, RouteLifetime, ScopedResource};

#[cfg(test)]
mod tests;
