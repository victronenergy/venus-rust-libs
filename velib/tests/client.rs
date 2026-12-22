//! velib's client, through the blocking front end, against a dummy evcharger made with aiovelib on a private bus.
mod common;

use common::{Bus, eventually};
use velib::blocking::{Client, Services, services};
use velib::client::Change;

const CHARGER: &str = "com.victronenergy.evcharger.test";

fn power(c: &Client) -> Option<i32> {
    c.get_i32("/Ac/Power").unwrap()
}

#[test]
#[ignore = "needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next"]
fn follows_the_items() {
    let bus = Bus::start();
    let mut charger = bus.python("evcharger.py", &[CHARGER]);
    let c = Client::new(&bus.connect(), CHARGER).unwrap();
    assert_eq!(power(&c), Some(1380), "GetItems");
    assert_eq!(c.get_i32("/Ac/Energy/Forward").unwrap(), None, "an invalid item");
    charger.send(r#"{"/Status": 2, "/Ac/Power": 7000.0}"#);
    assert!(eventually(|| power(&c) == Some(7000)), "ItemsChanged");
    assert_eq!(c.get_i32("/Status").unwrap(), Some(2), "the whole batch");
}

#[test]
#[ignore = "needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next"]
fn fetches_the_items_again_after_a_restart() {
    let bus = Bus::start();
    let mut charger = bus.python("evcharger.py", &[CHARGER]);
    let c = Client::new(&bus.connect(), CHARGER).unwrap();
    charger.send(r#"{"/Ac/Power": 7000.0}"#);
    assert!(eventually(|| power(&c) == Some(7000)));
    drop(charger);
    let _charger = bus.python("evcharger.py", &[CHARGER]);
    assert!(eventually(|| c.get_i32("/Ac/Power").ok().flatten() == Some(1380)));
}

#[test]
#[ignore = "needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next"]
fn fails_reads_while_the_service_is_away() {
    let bus = Bus::start();
    let c = Client::new(&bus.connect(), CHARGER).unwrap();
    let read = || c.get_i32("/Ac/Power");
    let away = || read().is_err_and(|e| e.to_string().contains("not on D-Bus"));
    assert!(away(), "not there yet: no call");
    let charger = bus.python("evcharger.py", &[CHARGER]);
    assert!(eventually(|| read().ok().flatten() == Some(1380)), "there");
    drop(charger);
    assert!(eventually(away), "gone");
    let _charger = bus.python("evcharger.py", &[CHARGER]);
    assert!(eventually(|| read().ok().flatten() == Some(1380)), "back");
}

#[test]
#[ignore = "needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next"]
fn set_waits_for_the_value() {
    let bus = Bus::start();
    let _charger = bus.python("evcharger.py", &[CHARGER]);
    let c = Client::new(&bus.connect(), CHARGER).unwrap();
    c.set("/SetCurrent", 10).unwrap();
    assert_eq!(c.get_i32("/SetCurrent").unwrap(), Some(10));
    assert!(c.set("/SetCurrent", 32).is_err(), "refused");
    assert_eq!(c.set_raw("/CustomName", "Carport").unwrap(), 0);
    c.set("/StartStop", 1).expect("SetValue returns 1, the value follows");
}

#[test]
#[ignore = "needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next"]
fn a_stuck_service_doesnt_hang_the_caller() {
    let bus = Bus::start();
    let charger = bus.python("evcharger.py", &[CHARGER]);
    let c = Client::new(&bus.connect(), CHARGER).unwrap();
    charger.freeze();
    let start = std::time::Instant::now();
    assert!(c.set_raw("/SetCurrent", 10).is_err());
    assert!(start.elapsed() < velib::METHOD_TIMEOUT * 2, "{:?}", start.elapsed());
}

#[test]
#[ignore = "needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next"]
fn lists_services_by_prefix() {
    let bus = Bus::start();
    let _b = bus.python("evcharger.py", &["com.victronenergy.evcharger.b"]);
    let _a = bus.python("evcharger.py", &["com.victronenergy.evcharger.a"]);
    let _grid = bus.python("evcharger.py", &["com.victronenergy.grid.c"]);
    let names = services(&bus.connect(), "com.victronenergy.evcharger.").unwrap();
    assert_eq!(names, ["com.victronenergy.evcharger.a", "com.victronenergy.evcharger.b"]);
}

#[test]
#[ignore = "needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next"]
fn follows_services_by_prefix() {
    let bus = Bus::start();
    let a1 = bus.python("evcharger.py", &["com.victronenergy.evcharger.a1"]);
    let mut changes = Services::new(&bus.connect(), "com.victronenergy.evcharger.a").unwrap();
    let Some(Change::Added { name, owner }) = changes.next() else {
        panic!()
    };
    assert_eq!(name, "com.victronenergy.evcharger.a1", "on the bus before");
    assert!(owner.starts_with(':'), "a unique name: {owner}");
    let _b = bus.python("evcharger.py", &["com.victronenergy.evcharger.b"]);
    let _a2 = bus.python("evcharger.py", &["com.victronenergy.evcharger.a2"]);
    assert!(
        matches!(changes.next(), Some(Change::Added { name, .. }) if name.ends_with(".a2")),
        "not b"
    );
    drop(a1);
    assert_eq!(
        changes.next(),
        Some(Change::Removed {
            name: "com.victronenergy.evcharger.a1".into(),
            owner
        })
    );
}
