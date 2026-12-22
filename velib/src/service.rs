//! Publishes a service on D-Bus: an item tree on a connection, then a well-known name.

use crate::{BUS_ITEM, ItemDict, number};
use futures_lite::future::Boxed;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use zbus::fdo::RequestNameFlags;
use zbus::message::{Builder, Flags};
use zbus::zvariant::{OwnedValue, Str, Value};
use zbus::{Connection, Message, interface};

/// A value for an item; None for invalid.
pub trait IntoValue {
    fn into_value(self) -> Option<OwnedValue>;
}

macro_rules! into_value {
    ($($t:ty),*) => {$(
        impl IntoValue for $t {
            fn into_value(self) -> Option<OwnedValue> {
                Some(OwnedValue::from(self))
            }
        }
    )*};
}
into_value!(bool, u8, i16, u16, i32, u32, i64, u64, f64, OwnedValue);

impl IntoValue for &str {
    fn into_value(self) -> Option<OwnedValue> {
        Some(Str::from(self).into())
    }
}

impl IntoValue for String {
    fn into_value(self) -> Option<OwnedValue> {
        Some(Str::from(self).into())
    }
}

impl<T: IntoValue> IntoValue for Option<T> {
    fn into_value(self) -> Option<OwnedValue> {
        self.and_then(T::into_value)
    }
}

/// Decides whether a write from D-Bus is taken.
type OnSet = Arc<dyn Fn(Option<OwnedValue>) -> Boxed<bool> + Send + Sync>;

/// Formats a valid value for GetText, such as "7.0 kW".
type Text = Arc<dyn Fn(&Value) -> String + Send + Sync>;

#[derive(Default)]
struct Item {
    value: Option<OwnedValue>,
    /// None: not writable.
    on_set: Option<OnSet>,
    /// None: the bare value.
    text: Option<Text>,
}

/// Held from a change until its ItemsChanged is sent, so that the last signal of an item has its value also when several threads change it.
type Shared = Arc<async_lock::Mutex<HashMap<String, Item>>>;

#[derive(Clone)]
pub struct Service {
    conn: Connection,
    name: String,
    items: Shared,
}

impl Service {
    /// Serves the root `/` on `conn`, which can serve only one service. Fill the items, then [`register`](Self::register) the name.
    pub async fn new(conn: &Connection, name: &str) -> zbus::Result<Self> {
        let items = Shared::default();
        let root = Root(Tree::new("/", &items));
        if !conn.object_server().at("/", root).await? {
            return Err(zbus::Error::Failure("the connection serves a service already".into()));
        }
        Ok(Self {
            conn: conn.clone(),
            name: name.to_string(),
            items,
        })
    }

    /// Requests the name; fails when another connection has it.
    pub async fn register(&self) -> zbus::Result<()> {
        let flags = RequestNameFlags::DoNotQueue.into();
        self.conn.request_name_with_flags(self.name.as_str(), flags).await.map(drop)
    }

    pub async fn release(&self) -> zbus::Result<()> {
        self.conn.release_name(self.name.as_str()).await.map(drop)
    }

    /// The item's value; None where it is invalid or doesn't exist.
    pub async fn get(&self, path: &str) -> Option<OwnedValue> {
        let items = self.items.lock().await;
        items.get(path).and_then(|item| item.value.clone())
    }

    /// Sets an item, read-only where it is new.
    pub async fn set(&self, path: &str, value: impl IntoValue) -> zbus::Result<()> {
        self.update(|batch| batch.set(path, value)).await
    }

    /// Sets a writable item. `on_set` decides whether a write from D-Bus is taken. On an existing item this replaces the value and any
    /// earlier `on_set`; its text stays.
    pub async fn add_writable<F, Fut>(&self, path: &str, value: impl IntoValue, on_set: F) -> zbus::Result<()>
    where
        F: Fn(Option<OwnedValue>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = bool> + Send + 'static,
    {
        let on_set: OnSet = Arc::new(move |value| Box::pin(on_set(value)));
        self.update(|batch| {
            batch.item(path).on_set = Some(on_set);
            batch.set(path, value);
        })
        .await
    }

    /// The connection that serves the service, for the tasks of a crate built on it.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// The service's D-Bus name, for log lines.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Makes the changes in `f`, and sends them in one ItemsChanged. `f` must not call the service.
    pub async fn update(&self, f: impl FnOnce(&mut Batch)) -> zbus::Result<()> {
        update(&self.conn, &self.items, f).await
    }
}

/// Changes to items, sent together.
pub struct Batch<'a> {
    items: &'a mut HashMap<String, Item>,
    added: Vec<String>,
    changed: HashSet<String>,
    removed: Vec<String>,
}

impl Batch<'_> {
    /// Sets an item, read-only where it is new.
    pub fn set(&mut self, path: &str, value: impl IntoValue) {
        let value = value.into_value();
        let item = self.item(path);
        if item.value != value {
            item.value = value;
            self.changed.insert(path.to_string());
        }
    }

    /// Sets the text of a valid value, such as "7.0 kW"; an invalid item's stays empty. Makes the item, invalid and read-only, where it is
    /// new. `f` must not call the service.
    pub fn text(&mut self, path: &str, f: impl Fn(&Value) -> String + Send + Sync + 'static) {
        self.item(path).text = Some(Arc::new(f));
        self.changed.insert(path.to_string());
    }

    /// Removes the item at `path`, or every item below it, as for a device that is gone. Clients see each as invalid, then no longer
    /// served.
    pub fn remove(&mut self, path: &str) {
        let tree = format!("{}/", path.trim_end_matches('/'));
        let gone: Vec<String> = self.items.keys().filter(|p| *p == path || p.starts_with(&tree)).cloned().collect();
        for p in gone {
            self.items.remove(&p);
            self.changed.remove(&p);
            match self.added.iter().position(|a| *a == p) {
                Some(i) => drop(self.added.remove(i)),
                None => self.removed.push(p),
            }
        }
    }

    /// Panics where the path is above or below an item: D-Bus serves a path as item or tree.
    fn item(&mut self, path: &str) -> &mut Item {
        if !self.items.contains_key(path) {
            let nested = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|r| r.starts_with('/'));
            if let Some(other) = self.items.keys().find(|o| nested(o, path) || nested(path, o)) {
                panic!("{path} and {other} can't both be items");
            }
            // Still served where it was removed in this batch
            match self.removed.iter().position(|r| r == path) {
                Some(i) => drop(self.removed.remove(i)),
                None => self.added.push(path.to_string()),
            }
            self.changed.insert(path.to_string());
        }
        self.items.entry(path.to_string()).or_default()
    }
}

async fn update(conn: &Connection, items: &Shared, f: impl FnOnce(&mut Batch)) -> zbus::Result<()> {
    let mut locked = items.lock().await;
    let mut batch = Batch {
        items: &mut locked,
        added: Vec::new(),
        changed: HashSet::new(),
        removed: Vec::new(),
    };
    f(&mut batch);
    let Batch {
        added, changed, removed, ..
    } = batch;
    let gone = removed.iter().map(|path| (path.clone(), value_and_text(&Item::default())));
    let changes: ItemDict = changed
        .into_iter()
        .map(|path| {
            let item = value_and_text(&locked[&path]);
            (path, item)
        })
        .chain(gone)
        .collect();
    // Removed first, as an added item may take the place of a removed tree, or the reverse
    unexport(conn, &locked, &removed).await?;
    for path in added {
        export(conn, items, &path).await?;
    }
    if changes.is_empty() {
        return Ok(());
    }
    // zbus refuses NoReplyExpected on a signal, but without it some services reply to it (aiovelib 0f44690).
    let template = Message::signal("/", BUS_ITEM, "ItemsChanged")?.build(&())?;
    let mut header = template.header();
    header.primary_mut().set_flags(Flags::NoReplyExpected.into());
    conn.send(&Builder::from(header).build(&(changes,))?).await
}

/// Serves an item, and the trees above it.
async fn export(conn: &Connection, items: &Shared, path: &str) -> zbus::Result<()> {
    let server = conn.object_server();
    let leaf = Leaf {
        path: path.to_string(),
        items: items.clone(),
    };
    if !server.at(path, leaf).await? {
        return Err(zbus::Error::Failure(format!("{path} is a tree already")));
    }
    for (i, _) in path.match_indices('/').skip(1) {
        server.at(&path[..i], Tree::new(&path[..i], items)).await?;
    }
    Ok(())
}

/// Stops serving removed items, and the trees above them that hold no other item.
async fn unexport(conn: &Connection, items: &HashMap<String, Item>, removed: &[String]) -> zbus::Result<()> {
    let server = conn.object_server();
    let mut trees = BTreeSet::new();
    for path in removed {
        server.remove::<Leaf, _>(path.as_str()).await?;
        trees.extend(path.match_indices('/').skip(1).map(|(i, _)| &path[..i]));
    }
    // The deepest first, as a tree's node goes only once nothing is below it
    for tree in trees.into_iter().rev() {
        let prefix = format!("{tree}/");
        if !items.keys().any(|p| p.starts_with(&prefix)) {
            server.remove::<Tree, _>(tree).await?;
        }
    }
    Ok(())
}

/// A number `value` in the type of the number `like`, as a client may write one in a type of
/// its own, such as a Double for an Int32; None where that type can't hold it. Anything else as
/// it is.
fn in_type_of(like: &Value, value: OwnedValue) -> Option<OwnedValue> {
    let (Some(_), Some(n)) = (number(like), number(&value)) else {
        return Some(value);
    };
    let whole = (n.fract() == 0.0 && n.abs() < 2f64.powi(63)).then_some(n as i64);
    let value = match like {
        Value::F64(_) => Value::F64(n),
        Value::U8(_) => Value::U8(whole?.try_into().ok()?),
        Value::I16(_) => Value::I16(whole?.try_into().ok()?),
        Value::U16(_) => Value::U16(whole?.try_into().ok()?),
        Value::I32(_) => Value::I32(whole?.try_into().ok()?),
        Value::U32(_) => Value::U32(whole?.try_into().ok()?),
        Value::I64(_) => Value::I64(whole?),
        Value::U64(_) => Value::U64(whole?.try_into().ok()?),
        _ => return Some(value),
    };
    value.try_into().ok()
}

/// An empty array of i32 for invalid, as velib_python sends it.
fn wire(item: &Item) -> OwnedValue {
    let invalid = || Value::from(Vec::<i32>::new()).try_into().unwrap();
    item.value.clone().unwrap_or_else(invalid)
}

/// The item's text; empty for invalid. Without a text function the bare value: 7000 where velib_python would give "7000.0".
fn text(item: &Item) -> String {
    match (item.value.as_deref(), &item.text) {
        (None, _) => String::new(),
        (Some(v), Some(f)) => f(v),
        (Some(Value::Str(s)), None) => s.to_string(),
        (Some(v), None) => number(v).map_or_else(|| v.to_string(), |n| n.to_string()),
    }
}

fn value_and_text(item: &Item) -> HashMap<String, OwnedValue> {
    HashMap::from([
        ("Value".to_string(), wire(item)),
        ("Text".to_string(), Str::from(text(item)).into()),
    ])
}

struct Leaf {
    path: String,
    items: Shared,
}

/// A call may wait for the items while its item is removed: it then finds an invalid one, not writable.
#[interface(name = "com.victronenergy.BusItem")]
impl Leaf {
    async fn get_value(&self) -> OwnedValue {
        wire(self.items.lock().await.get(&self.path).unwrap_or(&Item::default()))
    }

    async fn get_text(&self) -> String {
        text(self.items.lock().await.get(&self.path).unwrap_or(&Item::default()))
    }

    /// 0: taken, 1: not writable, 2: refused, as in velib_python. A number goes in the type of
    /// the item's number, which its readers expect.
    async fn set_value(&self, #[zbus(connection)] conn: &Connection, value: OwnedValue) -> zbus::fdo::Result<i32> {
        let value = match &*value {
            Value::Array(a) if a.is_empty() => None,
            _ => Some(value),
        };
        let (on_set, value) = {
            let items = self.items.lock().await;
            let Some(item) = items.get(&self.path) else {
                return Ok(1);
            };
            let value = match (value, item.value.as_deref()) {
                (Some(value), Some(like)) => match in_type_of(like, value) {
                    Some(value) => Some(value),
                    None => return Ok(2),
                },
                (value, _) => value,
            };
            let on_set = match &item.on_set {
                None => return Ok(1),
                Some(_) if item.value == value => return Ok(0),
                Some(on_set) => on_set.clone(),
            };
            (on_set, value)
        };
        if !on_set(value.clone()).await {
            return Ok(2);
        }
        update(conn, &self.items, |batch| {
            if batch.items.contains_key(&self.path) {
                batch.set(&self.path, value)
            }
        })
        .await?;
        Ok(0)
    }
}

/// The items below a path, by path relative to it.
struct Tree {
    prefix: String,
    items: Shared,
}

impl Tree {
    fn new(path: &str, items: &Shared) -> Self {
        Self {
            prefix: format!("{}/", path.trim_end_matches('/')),
            items: items.clone(),
        }
    }

    async fn below<T>(&self, f: impl Fn(&Item) -> T) -> HashMap<String, T> {
        let items = self.items.lock().await;
        items
            .iter()
            .filter_map(|(path, item)| {
                let relative = path.strip_prefix(&self.prefix)?;
                Some((relative.to_string(), f(item)))
            })
            .collect()
    }
}

#[interface(name = "com.victronenergy.BusItem")]
impl Tree {
    async fn get_value(&self) -> OwnedValue {
        self.below(wire).await.into()
    }

    async fn get_text(&self) -> OwnedValue {
        self.below(text).await.into()
    }
}

struct Root(Tree);

#[interface(name = "com.victronenergy.BusItem")]
impl Root {
    async fn get_value(&self) -> OwnedValue {
        self.0.get_value().await
    }

    async fn get_text(&self) -> OwnedValue {
        self.0.get_text().await
    }

    async fn get_items(&self) -> ItemDict {
        let items = self.0.items.lock().await;
        items.iter().map(|(path, item)| (path.clone(), value_and_text(item))).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_number_in_the_items_type() {
        let owned = |v: Value| OwnedValue::try_from(v).unwrap();
        for (like, value, expected) in [
            (Value::I32(0), Value::F64(1.0), Some(Value::I32(1))),
            (Value::I32(0), Value::U8(1), Some(Value::I32(1))),
            (Value::I32(0), Value::U64(1), Some(Value::I32(1))),
            (Value::I32(0), Value::F64(0.5), None),
            (Value::I32(0), Value::F64(f64::NAN), None),
            (Value::I32(0), Value::I64(1 << 40), None),
            (Value::U8(0), Value::I32(-1), None),
            (Value::F64(0.0), Value::I32(2), Some(Value::F64(2.0))),
            (Value::U64(0), Value::F64(1e19), None),
            (Value::I32(0), Value::from("1"), Some(Value::from("1"))),
            (Value::from("a"), Value::I32(1), Some(Value::I32(1))),
        ] {
            let what = format!("{value:?} for {like:?}");
            assert_eq!(in_type_of(&like, owned(value)), expected.map(owned), "{what}");
        }
    }

    fn add(items: &mut HashMap<String, Item>, path: &str) {
        let mut batch = Batch {
            items,
            added: Vec::new(),
            changed: HashSet::new(),
            removed: Vec::new(),
        };
        batch.set(path, 1);
    }

    #[test]
    #[should_panic(expected = "can't both be items")]
    fn refuses_an_item_below_an_item() {
        let mut items = HashMap::new();
        add(&mut items, "/A");
        add(&mut items, "/A/B");
    }

    #[test]
    fn removes_what_it_added_in_the_same_batch_without_serving_it() {
        let mut items = HashMap::new();
        add(&mut items, "/Devices/a/Name");
        let mut batch = Batch {
            items: &mut items,
            added: Vec::new(),
            changed: HashSet::new(),
            removed: Vec::new(),
        };
        batch.set("/Devices/b/Name", 1);
        batch.remove("/Devices");
        assert_eq!(batch.removed, ["/Devices/a/Name"], "b was never served");
        assert!(batch.added.is_empty() && batch.changed.is_empty());
        batch.set("/Devices/a/Name", 2);
        assert!(batch.removed.is_empty() && batch.added.is_empty(), "still served");
        assert!(batch.changed.contains("/Devices/a/Name"));
    }

    #[test]
    fn takes_items_that_share_a_prefix() {
        let mut items = HashMap::new();
        add(&mut items, "/Ac/Power");
        add(&mut items, "/Ac/PowerLimit");
        assert_eq!(items.len(), 2);
    }
}
