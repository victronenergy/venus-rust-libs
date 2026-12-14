//! Follows a service on D-Bus and writes its items: GetItems once, then its ItemsChanged or
//! PropertiesChanged signals. Also follows which services with a prefix are there.

use crate::{BUS_ITEM, Items, number, values};
use futures_lite::StreamExt;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::fdo::DBusProxy;
use zbus::message::Type;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, MatchRule, Message, MessageStream, Task, match_rule};

/// The names on the bus that start with `prefix`, sorted.
pub async fn services(conn: &Connection, prefix: &str) -> zbus::Result<Vec<String>> {
    let names: Vec<String> = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    let mut names: Vec<String> = names.into_iter().filter(|n| n.starts_with(prefix)).collect();
    names.sort();
    Ok(names)
}

/// NameOwnerChanged, for the caller to limit to some names.
fn name_owner_changed<'m>() -> zbus::Result<match_rule::Builder<'m>> {
    MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")
}

/// The name, old and new owner of a NameOwnerChanged signal; an owner is empty where there is
/// none.
fn owners(msg: &Message) -> Option<(String, String, String)> {
    msg.body().deserialize().ok()
}

/// A service that came on the bus or left it, with the unique name of its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Added { name: String, owner: String },
    Removed { name: String, owner: String },
}

/// Follows the services whose names start with a prefix, as velib_python's DbusMonitor and
/// aiovelib's Monitor do: an Added for each on the bus, then each change. Read it or
/// drop it: zbus stops reading the bus once its queue is full.
pub struct Services {
    prefix: String,
    signals: MessageStream,
    /// The owner of each service there
    owners: HashMap<String, String>,
    queue: VecDeque<Change>,
}

impl Services {
    pub async fn new(conn: &Connection, prefix: &str) -> zbus::Result<Self> {
        // The namespace keeps out the unique names, one for each connection. It matches whole
        // elements only, so the prefix's last element is left to starts_with.
        let namespace = prefix.rsplit_once('.').map_or(prefix, |(ns, _)| ns);
        let rule = name_owner_changed()?.arg0ns(namespace)?.build();
        let signals = MessageStream::for_match_rule(rule, conn, None).await?;
        let dbus = DBusProxy::new(conn).await?;
        let mut owners = HashMap::new();
        let mut queue = VecDeque::new();
        for name in services(conn, prefix).await? {
            match dbus.get_name_owner(name.as_str().try_into()?).await {
                Ok(owner) => queue.extend(apply(&mut owners, name, "", owner.as_str())),
                // Gone since ListNames
                Err(zbus::fdo::Error::NameHasNoOwner(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Self {
            prefix: prefix.to_string(),
            signals,
            owners,
            queue,
        })
    }

    /// The next change; None once the connection is closed.
    pub async fn next(&mut self) -> Option<Change> {
        while self.queue.is_empty() {
            let msg = self.signals.next().await?;
            let Some((name, old, new)) = msg.ok().as_ref().and_then(owners) else {
                continue;
            };
            if name.starts_with(&self.prefix) {
                let changes = apply(&mut self.owners, name, &old, &new);
                self.queue.extend(changes);
            }
        }
        self.queue.pop_front()
    }
}

/// Takes a new owner of `name` into `owners`; the changes it makes. None where `owners` holds
/// another old owner, as for the signals that came during ListNames.
fn apply(owners: &mut HashMap<String, String>, name: String, old: &str, new: &str) -> Vec<Change> {
    if owners.get(&name).map_or("", String::as_str) != old {
        return Vec::new();
    }
    let mut changes = Vec::new();
    if !old.is_empty() {
        owners.remove(&name);
        changes.push(Change::Removed {
            name: name.clone(),
            owner: old.into(),
        });
    }
    if !new.is_empty() {
        owners.insert(name.clone(), new.into());
        changes.push(Change::Added { name, owner: new.into() });
    }
    changes
}

/// The values a signal changes. velib_python sends ItemsChanged for the changes made in a
/// `with service:` block, and PropertiesChanged on the item's path for any other change, as
/// localsettings does for every change.
fn changed(msg: &Message) -> Option<Items> {
    let header = msg.header();
    let dict = match header.member()?.as_str() {
        "ItemsChanged" => msg.body().deserialize().ok()?,
        "PropertiesChanged" => HashMap::from([(header.path()?.to_string(), msg.body().deserialize().ok()?)]),
        _ => return None,
    };
    Some(values(dict))
}

/// The service's items as the client knows them. Never locked during a D-Bus call: the task
/// that follows the signals takes it, and zbus stops reading the bus, also the call's reply,
/// once that task's queue is full.
#[derive(Default)]
struct Cache {
    /// The service is on the bus: GetItems only then
    on_bus: bool,
    /// None until GetItems, and again after the service's owner changes
    items: Option<Items>,
    /// The changes that came while GetItems ran, to take after its reply. Applied in order
    /// they leave each item at its last value, also where the reply had it already.
    pending: Option<Vec<Items>>,
}

impl Cache {
    fn change(&mut self, changed: Items) {
        if let Some(items) = &mut self.items {
            items.extend(changed);
        } else if let Some(pending) = &mut self.pending {
            pending.push(changed);
        }
    }

    /// Takes GetItems' reply, and the changes since it was asked for; None where the owner
    /// changed meanwhile, so the reply may be the old owner's.
    fn fetched(&mut self, mut items: Items) -> Option<&Items> {
        for changed in self.pending.take()? {
            items.extend(changed);
        }
        Some(self.items.insert(items))
    }
}

pub struct Client {
    conn: Connection,
    service: String,
    cache: Arc<Mutex<Cache>>,
    /// Held during GetItems, so that only one runs.
    fetching: async_lock::Mutex<()>,
    /// Follow the service until the client is dropped.
    _tasks: [Task<()>; 2],
}

impl Client {
    /// Follows the service's changes, and forgets its items when its owner changes so that the
    /// next read fetches them again. Reads fail without a call while the service is not on the
    /// bus.
    pub async fn new(conn: &Connection, service: &str) -> zbus::Result<Self> {
        let changes = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(service)?
            .interface(BUS_ITEM)?
            .build();
        let owner = name_owner_changed()?.add_arg(service)?.build();
        let mut changes = MessageStream::for_match_rule(changes, conn, None).await?;
        let mut owner = MessageStream::for_match_rule(owner, conn, None).await?;
        // After the match: a change during this call still comes on `owner`
        let on_bus = DBusProxy::new(conn).await?.name_has_owner(service.try_into()?).await?;
        let cache = Arc::new(Mutex::new(Cache {
            on_bus,
            ..Cache::default()
        }));
        let follow_changes = {
            let cache = cache.clone();
            async move {
                while let Some(msg) = changes.next().await {
                    if let Some(changed) = msg.ok().as_ref().and_then(changed) {
                        cache.lock().unwrap().change(changed);
                    }
                }
            }
        };
        let follow_owner = {
            let cache = cache.clone();
            async move {
                while let Some(msg) = owner.next().await {
                    if let Some((_, _, new)) = msg.ok().as_ref().and_then(owners) {
                        let on_bus = !new.is_empty();
                        *cache.lock().unwrap() = Cache {
                            on_bus,
                            ..Cache::default()
                        };
                    }
                }
            }
        };
        Ok(Self {
            conn: conn.clone(),
            service: service.to_string(),
            cache,
            fetching: async_lock::Mutex::new(()),
            _tasks: [
                conn.executor().spawn(follow_changes, "velib changes"),
                conn.executor().spawn(follow_owner, "velib owner"),
            ],
        })
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn service(&self) -> &str {
        &self.service
    }

    /// Runs `f` on the items, fetching them with GetItems first where needed.
    pub async fn with_items<T>(&self, f: impl FnOnce(&Items) -> T) -> zbus::Result<T> {
        if let Some(items) = &self.cache.lock().unwrap().items {
            return Ok(f(items));
        }
        let _fetching = self.fetching.lock().await;
        {
            let mut cache = self.cache.lock().unwrap();
            if let Some(items) = &cache.items {
                return Ok(f(items));
            }
            if !cache.on_bus {
                return Err(zbus::Error::Failure("not on D-Bus".into()));
            }
            cache.pending = Some(Vec::new());
        }
        let reply = self
            .conn
            .call_method(Some(self.service.as_str()), "/", Some(BUS_ITEM), "GetItems", &())
            .await;
        let items = reply.and_then(|reply| reply.body().deserialize().map(values));
        let mut cache = self.cache.lock().unwrap();
        match items {
            Ok(items) => cache
                .fetched(items)
                .map(f)
                .ok_or_else(|| zbus::Error::Failure("the owner changed during GetItems".into())),
            Err(e) => {
                cache.pending = None;
                Err(e)
            }
        }
    }

    /// The item's value; None where it is absent. An invalid item is an empty array.
    pub async fn value(&self, path: &str) -> zbus::Result<Option<OwnedValue>> {
        self.with_items(|items| items.get(path).and_then(|v| v.try_clone().ok())).await
    }

    /// Takes a value the service reported otherwise, such as in a method reply, ahead of its
    /// signal.
    pub(crate) fn remember(&self, path: &str, value: OwnedValue) {
        let changed = Items::from([(path.to_string(), value)]);
        self.cache.lock().unwrap().change(changed);
    }

    /// The item as a whole number; None where it is invalid.
    pub async fn get_i32(&self, path: &str) -> zbus::Result<Option<i32>> {
        self.with_items(|items| items.get(path).and_then(|v| number(v)).map(|v| v as i32))
            .await
    }

    /// Writes an item; the SetValue result (0: taken).
    pub async fn set_raw<'a>(&self, path: &str, value: impl Into<Value<'a>>) -> zbus::Result<i32> {
        let reply = self
            .conn
            .call_method(Some(self.service.as_str()), path, Some(BUS_ITEM), "SetValue", &(value.into(),))
            .await?;
        reply.body().deserialize()
    }

    /// Writes an item and waits until it reads back the value.
    pub async fn set(&self, path: &str, value: i32) -> zbus::Result<()> {
        let result = self.set_raw(path, value).await?;
        // dbus-mqtt-integrations returns 1 and writes the EVCS afterwards: wait for the value.
        if result == 0 || self.wait(path, value).await? {
            return Ok(());
        }
        Err(zbus::Error::Failure(format!(
            "SetValue {path} {value} returned {result}, and the value didn't follow in 5 s"
        )))
    }

    /// Waits up to 5 s until the item reads `value`; false when it doesn't.
    pub async fn wait(&self, path: &str, value: i32) -> zbus::Result<bool> {
        for _ in 0..10 {
            async_io::Timer::after(Duration::from_millis(500)).await;
            if self.get_i32(path).await? == Some(value) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(v: Value) -> HashMap<String, OwnedValue> {
        HashMap::from([("Value".to_string(), v.try_into().unwrap())])
    }

    fn items_changed(path: &str, v: i32) -> Message {
        let dict = HashMap::from([(path.to_string(), item(Value::I32(v)))]);
        Message::signal("/", BUS_ITEM, "ItemsChanged").unwrap().build(&(dict,)).unwrap()
    }

    fn properties_changed(path: &str, v: i32) -> Message {
        Message::signal(path, BUS_ITEM, "PropertiesChanged")
            .unwrap()
            .build(&(item(Value::I32(v)),))
            .unwrap()
    }

    fn get(items: &Items, path: &str) -> Option<f64> {
        items.get(path).and_then(|v| number(v))
    }

    #[test]
    fn reports_each_service_once() {
        let mut owners = HashMap::new();
        let mut apply = |old, new| apply(&mut owners, "a".into(), old, new);
        let added = |owner: &str| Change::Added {
            name: "a".into(),
            owner: owner.into(),
        };
        let removed = |owner: &str| Change::Removed {
            name: "a".into(),
            owner: owner.into(),
        };
        assert_eq!(apply("", ":1.1"), [added(":1.1")], "from ListNames");
        assert_eq!(apply("", ":1.1"), [], "its signal, during ListNames");
        assert_eq!(apply(":1.1", ":1.2"), [removed(":1.1"), added(":1.2")], "replaced");
        assert_eq!(apply(":1.1", ""), [], "not the owner");
        assert_eq!(apply(":1.2", ""), [removed(":1.2")]);
        assert_eq!(apply(":1.2", ""), [], "gone already");
    }

    #[test]
    fn values_from_signals() {
        let mut items = Items::new();
        for msg in [
            items_changed("/Status", 1),
            properties_changed("/Status", 2),
            properties_changed("/Ac/Power", 690),
            items_changed("/Ac/Power", 1380),
        ] {
            items.extend(changed(&msg).unwrap());
        }
        assert_eq!(get(&items, "/Status"), Some(2.0), "PropertiesChanged after ItemsChanged");
        assert_eq!(get(&items, "/Ac/Power"), Some(1380.0), "ItemsChanged after PropertiesChanged");
    }

    #[test]
    fn takes_the_changes_during_get_items_after_its_reply() {
        let mut cache = Cache::default();
        let one = |path: &str, v: i32| changed(&items_changed(path, v)).unwrap();
        cache.change(one("/Status", 1));
        assert!(cache.items.is_none(), "no items yet, nothing pending: forgotten");
        cache.pending = Some(Vec::new());
        cache.change(one("/Status", 2));
        cache.change(one("/Status", 3));
        let reply = Items::from([
            ("/Status".to_string(), OwnedValue::from(2)),
            ("/Ac/Power".to_string(), OwnedValue::from(100)),
        ]);
        let items = cache.fetched(reply).unwrap();
        assert_eq!(get(items, "/Status"), Some(3.0), "the last change wins over the reply");
        assert_eq!(get(items, "/Ac/Power"), Some(100.0));
        cache.change(one("/Status", 4));
        assert_eq!(get(cache.items.as_ref().unwrap(), "/Status"), Some(4.0));
        let mut reset = Cache::default();
        assert!(
            reset.fetched(Items::new()).is_none(),
            "the owner changed during GetItems: not taken"
        );
    }
}
