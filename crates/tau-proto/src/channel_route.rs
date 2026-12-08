//! Resource identities and human-facing selectors for opt-in bridge routing.
//!
//! A locator names a resource for discovery. Only a bridge can bind it to an
//! authenticated installation and native scope. Neither value grants access.

mod assignment;
mod fact;
mod handoff;
mod locator;
mod outbound;
mod reconcile;
mod request;
pub use request::*;
mod rpc;
mod scope;
pub use assignment::{RouteAssignment, RouteMember, RoutePurpose, SessionChannelRouteChanged};
pub use fact::*;
pub use handoff::*;
pub use locator::{RouteLocator, RouteSegment};
pub use outbound::*;
pub use reconcile::*;
pub use rpc::*;
pub use scope::{NativeScope, RouteLifetime, ScopedResource};

#[cfg(test)]
mod tests;
