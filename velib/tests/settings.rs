//! velib's settings against localsettings on a private bus.
mod common;

use common::{Bus, eventually};
use velib::blocking::Settings;
use velib::settings::Setting;
use zbus::zvariant::OwnedValue;

fn int(v: OwnedValue) -> i32 {
    i32::try_from(v).unwrap()
}

#[test]
#[ignore = "needs dbus-daemon, and localsettings in $LOCALSETTINGS"]
fn adds_settings_and_keeps_their_values() {
    let bus = Bus::start();
    let _localsettings = bus.localsettings();
    let settings = Settings::new(&bus.connect()).unwrap();
    let position = "/Settings/Devices/test/Position";
    assert!(settings.get(position).unwrap().is_none());
    let added = settings
        .add(&[
            Setting::new(position, 0).range(0, 2),
            Setting::new("/Settings/Devices/test/CustomName", ""),
        ])
        .unwrap();
    assert_eq!(int(added[0].try_clone().unwrap()), 0);
    assert_eq!(settings.get(position).unwrap().map(int), Some(0), "known without GetItems");
    settings.set(position, 1).unwrap();
    assert!(settings.set(position, 3).is_err(), "out of range");
    assert!(
        eventually(|| settings.get(position).unwrap().map(int) == Some(1)),
        "PropertiesChanged"
    );
    let again = settings.add(&[Setting::new(position, 0).range(0, 2)]).unwrap();
    assert_eq!(int(again[0].try_clone().unwrap()), 1, "an existing setting keeps its value");
}

#[test]
#[ignore = "needs dbus-daemon, and localsettings in $LOCALSETTINGS"]
fn hands_out_device_instances() {
    let bus = Bus::start();
    let _localsettings = bus.localsettings();
    let settings = Settings::new(&bus.connect()).unwrap();
    assert_eq!(settings.device_instance("a", "evcharger", 40).unwrap(), 40);
    assert_eq!(settings.device_instance("b", "evcharger", 40).unwrap(), 41, "40 is taken");
    assert_eq!(settings.device_instance("a", "evcharger", 40).unwrap(), 40, "kept");
    let path = "/Settings/Devices/a/ClassAndVrmInstance";
    settings.set(path, "evcharger:45").unwrap();
    assert!(eventually(|| settings.current_instance("a").unwrap() == 45), "changed by the user");
}

#[test]
#[ignore = "needs dbus-daemon, and localsettings in $LOCALSETTINGS"]
fn reads_and_removes_a_group() {
    let bus = Bus::start();
    let _localsettings = bus.localsettings();
    let settings = Settings::new(&bus.connect()).unwrap();
    let (a, b) = ("/Settings/Test/Devices/a/Enabled", "/Settings/Test/Devices/b/Enabled");
    settings.add(&[Setting::new(a, 1), Setting::new(b, 0)]).unwrap();
    let group = settings.group("/Settings/Test/Devices").unwrap();
    let mut group: Vec<_> = group.into_iter().map(|(p, v)| (p, int(v))).collect();
    group.sort();
    assert_eq!(group, [("a/Enabled".to_string(), 1), ("b/Enabled".to_string(), 0)]);
    settings.remove(&[a]).unwrap();
    assert!(eventually(|| settings.get(a).unwrap().is_none()), "gone");
    assert_eq!(settings.group("/Settings/Test/Devices/a").unwrap().len(), 0);
    assert!(settings.remove(&[a]).is_err(), "removed already");
}
