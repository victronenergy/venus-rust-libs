//! Venus OS services on D-Bus, through the item API (com.victronenergy.BusItem) that
//! velib_python and aiovelib implement: one object per value, GetItems on the root, and the
//! ItemsChanged signal. See <https://github.com/victronenergy/venus/wiki/dbus-api>.
//!
//! The API is async and runs on zbus's runtime: its own (feature `async-io`, the default) or
//! tokio's (feature `tokio`, with `default-features = false`). Timers use async-io either way.
//! The feature `blocking-api` adds [`blocking`], the same API for synchronous callers.
#[cfg(feature = "blocking-api")]
pub mod blocking;
pub mod client;
pub mod evcharger;
pub mod s2;
pub mod service;
pub mod settings;
mod value;

pub use client::Client;
pub use service::{Batch, IntoValue, Service};
pub use value::{ItemDict, Items, number, values};

pub const BUS_ITEM: &str = "com.victronenergy.BusItem";

/// How long a call waits for its reply, as zbus waits for ever: a service that is stuck, such
/// as one blocked in its main loop, would otherwise hang its caller.
pub const METHOD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The system bus, with calls that time out after [`METHOD_TIMEOUT`]. A connection serves one
/// service.
pub async fn system() -> zbus::Result<zbus::Connection> {
    zbus::connection::Builder::system()?.method_timeout(METHOD_TIMEOUT).build().await
}
