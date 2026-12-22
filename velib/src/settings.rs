//! Settings that last, kept by localsettings (com.victronenergy.settings), and the device instances it hands out.

use crate::Client;
use std::collections::HashMap;
use zbus::Connection;
use zbus::zvariant::{OwnedValue, Value};

pub const SERVICE: &str = "com.victronenergy.settings";

/// A setting to add, with its default and optionally its range.
pub struct Setting {
    path: String,
    props: HashMap<&'static str, Value<'static>>,
}

impl Setting {
    pub fn new(path: &str, default: impl Into<Value<'static>>) -> Self {
        let props = HashMap::from([("path", Value::from(path.to_string())), ("default", default.into())]);
        Setting {
            path: path.to_string(),
            props,
        }
    }

    pub fn range(mut self, min: impl Into<Value<'static>>, max: impl Into<Value<'static>>) -> Self {
        self.props.insert("min", min.into());
        self.props.insert("max", max.into());
        self
    }
}

/// The class and instance out of a ClassAndVrmInstance, such as `evcharger:40`.
pub fn class_and_instance(value: &str) -> Option<(&str, i32)> {
    let (class, instance) = value.split_once(':')?;
    Some((class, instance.parse().ok()?))
}

pub struct Settings(Client);

impl Settings {
    pub async fn new(conn: &Connection) -> zbus::Result<Self> {
        Client::new(conn, SERVICE).await.map(Settings)
    }

    /// Adds the settings that don't exist yet; their values, in order.
    pub async fn add(&self, settings: &[Setting]) -> zbus::Result<Vec<OwnedValue>> {
        let props: Vec<_> = settings.iter().map(|s| &s.props).collect();
        let reply = self
            .0
            .conn()
            .call_method(Some(SERVICE), "/", Some("com.victronenergy.Settings"), "AddSettings", &(props,))
            .await?;
        let results: Vec<HashMap<String, OwnedValue>> = reply.body().deserialize()?;
        let mut values = Vec::new();
        for (setting, mut result) in settings.iter().zip(results) {
            let error = result.get("error").and_then(|e| i32::try_from(e).ok());
            let (Some(0), Some(value)) = (error, result.remove("value")) else {
                let path = &setting.path;
                return Err(zbus::Error::Failure(format!("AddSettings {path}: error {error:?}")));
            };
            self.0.remember(&setting.path, value.try_clone()?);
            values.push(value);
        }
        Ok(values)
    }

    /// The setting's value; None if it doesn't exist.
    pub async fn get(&self, path: &str) -> zbus::Result<Option<OwnedValue>> {
        Ok(self.0.value(path).await?.filter(exists))
    }

    /// The settings below `path`, by path relative to it, as localsettings' GetValue on a group gives them.
    pub async fn group(&self, path: &str) -> zbus::Result<HashMap<String, OwnedValue>> {
        let prefix = format!("{}/", path.trim_end_matches('/'));
        self.0
            .with_items(|items| {
                let below = items.iter().filter(|(_, v)| exists(v));
                let below = below.filter_map(|(p, v)| Some((p.strip_prefix(&prefix)?.to_string(), v.try_clone().ok()?)));
                below.collect()
            })
            .await
    }

    /// Removes settings, such as those of a device the user removed.
    pub async fn remove(&self, paths: &[&str]) -> zbus::Result<()> {
        let reply = self
            .0
            .conn()
            .call_method(Some(SERVICE), "/", Some("com.victronenergy.Settings"), "RemoveSettings", &(paths,))
            .await?;
        let results: Vec<i32> = reply.body().deserialize()?;
        match paths.iter().zip(results).find(|(_, e)| *e != 0) {
            Some((path, e)) => Err(zbus::Error::Failure(format!("RemoveSettings {path}: error {e}"))),
            None => Ok(()),
        }
    }

    pub async fn set<'a>(&self, path: &str, value: impl Into<Value<'a>>) -> zbus::Result<()> {
        match self.0.set_raw(path, value).await? {
            0 => Ok(()),
            e => Err(zbus::Error::Failure(format!("SetValue {path} returned {e}"))),
        }
    }

    /// The device instance for `ident`: the one assigned before, or `preferred` if that is free in `class`, or the next free one.
    pub async fn device_instance(&self, ident: &str, class: &str, preferred: i32) -> zbus::Result<i32> {
        let path = instance_path(ident);
        let value = self.add(&[Setting::new(&path, format!("{class}:{preferred}"))]).await?;
        instance(value.first(), &path)
    }

    /// The device instance for `ident` as it is now, such as after the user changed it.
    pub async fn current_instance(&self, ident: &str) -> zbus::Result<i32> {
        let path = instance_path(ident);
        instance(self.get(&path).await?.as_ref(), &path)
    }
}

/// A setting always has a value: localsettings sends an invalid one only for a setting it removed (`SettingObject.remove`).
fn exists(value: &OwnedValue) -> bool {
    !matches!(&**value, Value::Array(a) if a.is_empty())
}

fn instance_path(ident: &str) -> String {
    format!("/Settings/Devices/{ident}/ClassAndVrmInstance")
}

fn instance(value: Option<&OwnedValue>, path: &str) -> zbus::Result<i32> {
    let text = value.and_then(|v| <&str>::try_from(v).ok());
    text.and_then(class_and_instance)
        .map(|(_, instance)| instance)
        .ok_or_else(|| zbus::Error::Failure(format!("{path}: {text:?} is no class and instance")))
}
