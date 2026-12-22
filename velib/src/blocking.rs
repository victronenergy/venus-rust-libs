//! The blocking front end: the async API, run to completion on the calling thread.

use crate::settings::Setting;
use crate::{Batch, IntoValue};
use std::sync::Arc;
use zbus::block_on;
use zbus::zvariant::{OwnedValue, Value};

/// The system bus, with calls that time out after [`crate::METHOD_TIMEOUT`].
pub fn system() -> zbus::Result<zbus::blocking::Connection> {
    zbus::blocking::connection::Builder::system()?
        .method_timeout(crate::METHOD_TIMEOUT)
        .build()
}

pub fn services(conn: &zbus::blocking::Connection, prefix: &str) -> zbus::Result<Vec<String>> {
    block_on(crate::client::services(conn.inner(), prefix))
}

/// See [`crate::client::Services`].
pub struct Services(crate::client::Services);

impl Services {
    pub fn new(conn: &zbus::blocking::Connection, prefix: &str) -> zbus::Result<Self> {
        block_on(crate::client::Services::new(conn.inner(), prefix)).map(Services)
    }
}

/// Waits for each change.
impl Iterator for Services {
    type Item = crate::client::Change;

    fn next(&mut self) -> Option<Self::Item> {
        block_on(self.0.next())
    }
}

/// See [`crate::Client`].
pub struct Client(crate::Client);

impl Client {
    pub fn new(conn: &zbus::blocking::Connection, service: &str) -> zbus::Result<Self> {
        block_on(crate::Client::new(conn.inner(), service)).map(Client)
    }

    pub fn service(&self) -> &str {
        self.0.service()
    }

    pub fn value(&self, path: &str) -> zbus::Result<Option<OwnedValue>> {
        block_on(self.0.value(path))
    }

    pub fn with_items<T>(&self, f: impl FnOnce(&crate::Items) -> T) -> zbus::Result<T> {
        block_on(self.0.with_items(f))
    }

    pub fn get_i32(&self, path: &str) -> zbus::Result<Option<i32>> {
        block_on(self.0.get_i32(path))
    }

    pub fn set_raw<'a>(&self, path: &str, value: impl Into<Value<'a>>) -> zbus::Result<i32> {
        block_on(self.0.set_raw(path, value))
    }

    pub fn set(&self, path: &str, value: i32) -> zbus::Result<()> {
        block_on(self.0.set(path, value))
    }

    pub fn wait(&self, path: &str, value: i32) -> zbus::Result<bool> {
        block_on(self.0.wait(path, value))
    }
}

/// See [`crate::Service`].
pub struct Service(crate::Service);

impl Service {
    pub fn new(conn: &zbus::blocking::Connection, name: &str) -> zbus::Result<Self> {
        block_on(crate::Service::new(conn.inner(), name)).map(Service)
    }

    /// The async service, for what a crate adds to it, such as an S2 resource manager.
    pub fn inner(&self) -> &crate::Service {
        &self.0
    }

    pub fn register(&self) -> zbus::Result<()> {
        block_on(self.0.register())
    }

    pub fn release(&self) -> zbus::Result<()> {
        block_on(self.0.release())
    }

    pub fn get(&self, path: &str) -> Option<OwnedValue> {
        block_on(self.0.get(path))
    }

    pub fn set(&self, path: &str, value: impl IntoValue) -> zbus::Result<()> {
        block_on(self.0.set(path, value))
    }

    /// `on_set` runs on a thread of its own, so it may call D-Bus on the same connection.
    pub fn add_writable(
        &self,
        path: &str,
        value: impl IntoValue,
        on_set: impl Fn(Option<OwnedValue>) -> bool + Send + Sync + 'static,
    ) -> zbus::Result<()> {
        let on_set = Arc::new(on_set);
        let on_set = move |value| {
            let on_set = on_set.clone();
            blocking::unblock(move || on_set(value))
        };
        block_on(self.0.add_writable(path, value, on_set))
    }

    pub fn update(&self, f: impl FnOnce(&mut Batch)) -> zbus::Result<()> {
        block_on(self.0.update(f))
    }
}

/// See [`crate::settings::Settings`].
pub struct Settings(crate::settings::Settings);

impl Settings {
    pub fn new(conn: &zbus::blocking::Connection) -> zbus::Result<Self> {
        block_on(crate::settings::Settings::new(conn.inner())).map(Settings)
    }

    pub fn add(&self, settings: &[Setting]) -> zbus::Result<Vec<OwnedValue>> {
        block_on(self.0.add(settings))
    }

    pub fn get(&self, path: &str) -> zbus::Result<Option<OwnedValue>> {
        block_on(self.0.get(path))
    }

    pub fn group(&self, path: &str) -> zbus::Result<std::collections::HashMap<String, OwnedValue>> {
        block_on(self.0.group(path))
    }

    pub fn remove(&self, paths: &[&str]) -> zbus::Result<()> {
        block_on(self.0.remove(paths))
    }

    pub fn set<'a>(&self, path: &str, value: impl Into<Value<'a>>) -> zbus::Result<()> {
        block_on(self.0.set(path, value))
    }

    pub fn device_instance(&self, ident: &str, class: &str, preferred: i32) -> zbus::Result<i32> {
        block_on(self.0.device_instance(ident, class, preferred))
    }

    pub fn current_instance(&self, ident: &str) -> zbus::Result<i32> {
        block_on(self.0.current_instance(ident))
    }
}

/// See [`crate::s2::Rm`].
pub struct S2Rm(crate::s2::Rm);

impl S2Rm {
    pub fn new(service: &Service, path: &str, on_event: impl Fn(crate::s2::Event) + Send + Sync + 'static) -> zbus::Result<Self> {
        block_on(crate::s2::Rm::new(&service.0, path, on_event)).map(S2Rm)
    }

    pub fn client_id(&self) -> Option<String> {
        self.0.client_id()
    }

    pub fn send(&self, message: &str) -> zbus::Result<()> {
        block_on(self.0.send(message))
    }

    pub fn end(&self, reason: &str) -> zbus::Result<()> {
        block_on(self.0.end(reason))
    }
}
