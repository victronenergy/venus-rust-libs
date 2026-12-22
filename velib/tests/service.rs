//! velib's service, through the blocking front end, on a private bus: read with busctl and followed with aiovelib's Monitor.
mod common;

use common::Bus;
use std::sync::Arc;
use velib::blocking::{Service, services};
use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Flags;
use zbus::zvariant::{OwnedValue, Value};

const CHARGER: &str = "com.victronenergy.evcharger.test";

fn current(v: Option<OwnedValue>) -> Option<i32> {
    v.and_then(|v| i32::try_from(v).ok())
}

/// A charger with a few items, not registered yet.
fn charger(conn: &Connection) -> Service {
    let s = Service::new(conn, CHARGER).unwrap();
    s.set("/Status", 1).unwrap();
    s.set("/Ac/Power", 1380.5).unwrap();
    s.set("/Ac/L1/Power", 460).unwrap();
    s.set("/Ac/Energy/Forward", None::<f64>).unwrap();
    s.update(|b| {
        let kw = |v: &Value| format!("{:.1} kW", velib::number(v).unwrap() / 1000.0);
        b.text("/Ac/Power", kw);
        b.text("/Ac/Energy/Forward", |_| unreachable!("invalid: no text"));
        // Before add_writable, which keeps it
        b.text("/SetCurrent", |v| format!("{} A", velib::number(v).unwrap()));
    })
    .unwrap();
    s.add_writable("/CustomName", "Garage", |_| true).unwrap();
    s.add_writable("/SetCurrent", 0, |v| current(v).is_some_and(|c| (6..=16).contains(&c)))
        .unwrap();
    s
}

fn call(bus: &Bus, path: &str, method: &str, args: &[&str]) -> String {
    let base = ["--timeout=2", "call", CHARGER, path, velib::BUS_ITEM, method];
    bus.busctl(&[&base[..], args].concat())
}

#[test]
#[ignore = "needs dbus-daemon and busctl"]
fn serves_items_trees_and_root() {
    let bus = Bus::start();
    let s = charger(&bus.connect());
    s.register().unwrap();
    let all = r#"6 "Ac/Energy/Forward" ai 0 "Ac/L1/Power" i 460 "Ac/Power" d 1380.5 "CustomName" s "Garage" "SetCurrent" i 0 "Status" i 1"#;
    let all_text =
        r#"6 "Ac/Energy/Forward" "" "Ac/L1/Power" "460" "Ac/Power" "1.4 kW" "CustomName" "Garage" "SetCurrent" "0 A" "Status" "1""#;
    for (path, method, expected) in [
        ("/Ac/Power", "GetValue", "v d 1380.5".to_string()),
        ("/Ac/Power", "GetText", r#"s "1.4 kW""#.into()),
        ("/Ac/L1/Power", "GetText", r#"s "460""#.into()),
        ("/CustomName", "GetText", r#"s "Garage""#.into()),
        ("/Ac/Energy/Forward", "GetValue", "v ai 0".into()),
        ("/Ac/Energy/Forward", "GetText", r#"s """#.into()),
        (
            "/Ac",
            "GetValue",
            r#"v a{sv} 3 "Energy/Forward" ai 0 "L1/Power" i 460 "Power" d 1380.5"#.into(),
        ),
        (
            "/Ac",
            "GetText",
            r#"v a{ss} 3 "Energy/Forward" "" "L1/Power" "460" "Power" "1.4 kW""#.into(),
        ),
        ("/Ac/L1", "GetValue", r#"v a{sv} 1 "Power" i 460"#.into()),
        ("/", "GetValue", format!("v a{{sv}} {all}")),
        ("/", "GetText", format!("v a{{ss}} {all_text}")),
    ] {
        assert_eq!(call(&bus, path, method, &[]), expected, "{method} {path}");
    }
}

#[test]
#[ignore = "needs dbus-daemon and busctl"]
fn set_value_returns_what_vedbus_returns() {
    let bus = Bus::start();
    let s = charger(&bus.connect());
    s.register().unwrap();
    for (path, value, result, text) in [
        ("/Status", ["i", "2"], "i 1", "1"),
        ("/SetCurrent", ["i", "32"], "i 2", "0 A"),
        ("/SetCurrent", ["i", "0"], "i 0", "0 A"),
        ("/SetCurrent", ["i", "10"], "i 0", "10 A"),
        ("/CustomName", ["s", "Carport"], "i 0", "Carport"),
        ("/CustomName", ["ai", "0"], "i 0", ""),
        ("/SetCurrent", ["d", "12"], "i 0", "12 A"),
        ("/SetCurrent", ["d", "12.5"], "i 2", "12 A"),
    ] {
        let set = call(&bus, path, "SetValue", &[&["v"], &value[..]].concat());
        assert_eq!(set, result, "SetValue {path} {value:?}");
        let get = call(&bus, path, "GetText", &[]);
        assert_eq!(get, format!("s \"{text}\""), "after SetValue {path} {value:?}");
    }
    assert_eq!(call(&bus, "/SetCurrent", "GetValue", &[]), "v i 12", "in the item's type");
}

#[test]
#[ignore = "needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next"]
fn aiovelib_follows_the_service() {
    let bus = Bus::start();
    let s = charger(&bus.connect());
    let monitor = bus.python("monitor.py", &[velib::evcharger::PREFIX.trim_end_matches('.')]);
    s.register().unwrap();
    assert_eq!(
        monitor.line(),
        r#"{"/Ac/Energy/Forward": null, "/Ac/L1/Power": 460, "/Ac/Power": 1380.5, "/CustomName": "Garage", "/SetCurrent": 0, "/Status": 1}"#,
        "GetItems"
    );
    s.update(|b| {
        b.set("/Ac/Power", 7000.0);
        b.set("/Status", 2);
        b.set("/CustomName", "Garage");
    })
    .unwrap();
    assert_eq!(monitor.line(), r#"{"/Ac/Power": 7000.0, "/Status": 2}"#, "one batch");
    s.set("/Ac/Power", 7000.0).unwrap();
    s.set("/Status", None::<i32>).unwrap();
    assert_eq!(monitor.line(), r#"{"/Status": null}"#, "nothing for an unchanged value");
    s.set("/Ac/Current", 30.0).unwrap();
    assert_eq!(monitor.line(), r#"{"/Ac/Current": 30.0}"#, "an item added later");
    assert_eq!(call(&bus, "/Ac/Current", "GetValue", &[]), "v d 30");
    call(&bus, "/SetCurrent", "SetValue", &["v", "i", "10"]);
    assert_eq!(monitor.line(), r#"{"/SetCurrent": 10}"#, "a write from D-Bus");
}

#[test]
#[ignore = "needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next"]
fn removes_items_and_their_trees() {
    let bus = Bus::start();
    let s = charger(&bus.connect());
    s.set("/Devices/a/Name", "A").unwrap();
    s.set("/Devices/a/Enabled", 1).unwrap();
    s.set("/Devices/b/Name", "B").unwrap();
    let monitor = bus.python("monitor.py", &[velib::evcharger::PREFIX.trim_end_matches('.')]);
    s.register().unwrap();
    monitor.line();
    s.update(|b| b.remove("/Devices/a")).unwrap();
    assert_eq!(
        monitor.line(),
        r#"{"/Devices/a/Enabled": null, "/Devices/a/Name": null}"#,
        "invalid first"
    );
    assert!(
        call(&bus, "/Devices/a/Name", "GetValue", &[]).contains("Unknown"),
        "no longer served"
    );
    assert!(call(&bus, "/Devices/a", "GetValue", &[]).contains("Unknown"), "nor its tree");
    assert_eq!(call(&bus, "/Devices", "GetValue", &[]), r#"v a{sv} 1 "b/Name" s "B""#);
    s.update(|b| b.remove("/Devices/b/Name")).unwrap();
    assert!(
        call(&bus, "/Devices", "GetValue", &[]).contains("Unknown"),
        "the tree above, once empty"
    );
    s.set("/Devices/a/Name", "A again").unwrap();
    assert_eq!(call(&bus, "/Devices/a/Name", "GetValue", &[]), r#"v s "A again""#, "served again");
    s.update(|b| {
        b.remove("/Devices/a/Name");
        b.set("/Devices/a", 1);
    })
    .unwrap();
    assert_eq!(call(&bus, "/Devices/a", "GetValue", &[]), "v i 1", "a tree that became an item");
    s.update(|b| {
        b.remove("/Devices/a");
        b.set("/Devices/a/Name", "A");
    })
    .unwrap();
    assert_eq!(call(&bus, "/Devices/a/Name", "GetValue", &[]), r#"v s "A""#, "and back");
}

#[test]
#[ignore = "needs dbus-daemon"]
fn items_changed_expects_no_reply() {
    let bus = Bus::start();
    let s = charger(&bus.connect());
    let listener = bus.connect();
    let rule = MatchRule::builder().member("ItemsChanged").unwrap().build();
    let mut signals = MessageIterator::for_match_rule(rule, &listener, None).unwrap();
    s.set("/Status", 2).unwrap();
    let msg = signals.next().unwrap().unwrap();
    assert!(msg.primary_header().flags().contains(Flags::NoReplyExpected));
}

#[test]
#[ignore = "needs dbus-daemon and busctl"]
fn registers_only_a_free_name_and_again_after_release() {
    let bus = Bus::start();
    let first = charger(&bus.connect());
    let second = charger(&bus.connect());
    first.register().unwrap();
    assert!(second.register().is_err(), "the name is taken");
    first.release().unwrap();
    second.register().unwrap();
    second.set("/Status", 2).unwrap();
    assert_eq!(call(&bus, "/Status", "GetValue", &[]), "v i 2");
}

#[test]
#[ignore = "needs dbus-daemon and busctl"]
fn a_handler_may_use_the_bus_and_the_service() {
    let bus = Bus::start();
    let conn = bus.connect();
    let s = Arc::new(charger(&conn));
    let service = s.clone();
    s.add_writable("/StartStop", 0, move |v| {
        let listed = services(&conn, CHARGER).unwrap() == [CHARGER];
        service.set("/Status", current(v)).unwrap();
        listed
    })
    .unwrap();
    s.register().unwrap();
    assert_eq!(call(&bus, "/StartStop", "SetValue", &["v", "i", "1"]), "i 0");
    assert_eq!(current(s.get("/Status")), Some(1));
}

#[test]
#[ignore = "needs dbus-daemon and busctl"]
fn an_async_handler_may_await() {
    let bus = Bus::start();
    let conn = bus.connect();
    let service = zbus::block_on(velib::Service::new(conn.inner(), CHARGER)).unwrap();
    let slow = |_| async {
        async_io::Timer::after(std::time::Duration::from_millis(300)).await;
        true
    };
    zbus::block_on(service.add_writable("/SetCurrent", 0, slow)).unwrap();
    zbus::block_on(service.register()).unwrap();
    assert_eq!(call(&bus, "/SetCurrent", "SetValue", &["v", "i", "8"]), "i 0");
    assert_eq!(current(zbus::block_on(service.get("/SetCurrent"))), Some(8));
}

#[test]
#[ignore = "needs dbus-daemon and busctl"]
#[should_panic(expected = "can't both be items")]
fn an_item_is_no_tree() {
    let bus = Bus::start();
    let s = charger(&bus.connect());
    s.set("/Ac", 1).unwrap();
}
