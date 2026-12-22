//! The S2 resource manager of an evcharger service on a private bus, with velib's CEM, or with a CEM that calls it by hand.
#[path = "../../velib/tests/common/mod.rs"]
mod common;

use common::{Bus, eventually, eventually_for};
use evcharger::gx_auto;
use evcharger::s2::{ACTIVE, Details, Limit, Offer, S2Evse};
use futures_lite::FutureExt;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use velib::s2::{self, End, Link, RM_PATH, S2};
use zbus::block_on;
use zbus::zvariant::OwnedValue;

const RM: &str = "com.victronenergy.evcharger.test";
/// 6 to 32 A
const ONE_PHASE: Offer = Offer::OnePhase((1380.0, 7360.0));
const STANDBY: Option<Limit> = Some(Limit { power: 0.0, phases: None });

/// The service, registered, with its RM.
fn evse(bus: &Bus) -> (velib::Service, S2Evse) {
    let conn = bus.connect();
    let s = block_on(velib::Service::new(conn.inner(), RM)).unwrap();
    let evse = block_on(S2Evse::new(&s, Details::default())).unwrap();
    block_on(s.register()).unwrap();
    (s, evse)
}

fn item(s: &velib::Service, path: &str) -> Option<OwnedValue> {
    block_on(s.get(path))
}

fn int(n: i32) -> Option<OwnedValue> {
    Some(n.into())
}

fn text(s: &str) -> Option<OwnedValue> {
    Some(zbus::zvariant::Str::from(s).into())
}

/// What `f` gives, or None when that takes more than 5 s.
fn within<T>(f: impl Future<Output = T>) -> Option<T> {
    within_ms(5000, f)
}

fn within_ms<T>(ms: u64, f: impl Future<Output = T>) -> Option<T> {
    let late = async {
        async_io::Timer::after(Duration::from_millis(ms)).await;
        None
    };
    block_on(async { Some(f.await) }.or(late))
}

/// A message from the CEM, with a new id.
fn message(mut message: Value) -> String {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    message["message_id"] = json!(format!("00000000-0000-4000-8000-{n:012}"));
    message.to_string()
}

/// The handshake and the control type OMBC, as a CEM sends them.
fn to_ombc() -> [String; 3] {
    [
        json!({"message_type": "Handshake", "role": "CEM", "supported_protocol_versions": ["0.0.2-beta"]}),
        json!({"message_type": "HandshakeResponse", "selected_protocol_version": "0.0.2-beta"}),
        json!({"message_type": "SelectControlType", "control_type": "OPERATION_MODE_BASED_CONTROL"}),
    ]
    .map(message)
}

/// velib's CEM "dess", linked with the RM.
fn dess_link(bus: &Bus) -> (s2::Cem, Link) {
    let cem = block_on(s2::Cem::builder("dess", &["evcharger"]).start(bus.connect().inner())).unwrap();
    let link = within(cem.next()).flatten().expect("a link");
    (cem, link)
}

/// velib's CEM "dess", steering the RM with OMBC, so that it is in standby; with the RM's handshake and its six answers.
fn steer_with_dess(bus: &Bus, evse: &S2Evse) -> (s2::Cem, Link, Vec<Value>) {
    evse.set_offer(Some(ONE_PHASE));
    let (cem, link) = dess_link(bus);
    let mut received = vec![receive(&link)];
    for m in to_ombc() {
        block_on(link.send(&m)).unwrap();
    }
    received.extend((0..6).map(|_| receive(&link)));
    assert_eq!(within(evse.next()), Some(STANDBY));
    (cem, link, received)
}

fn receive(link: &Link) -> Value {
    let json = within(link.receive()).expect("a message").unwrap();
    serde_json::from_str(&json).unwrap()
}

fn types(link: &Link, n: usize) -> Vec<String> {
    (0..n)
        .map(|_| receive(link)["message_type"].as_str().unwrap().to_string())
        .collect()
}

/// The CEM's instruction to charge with `factor` at `at`, in the operation modes of `received`.
fn charge(received: &[Value], factor: f64, at: chrono::DateTime<chrono::Utc>) -> String {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    message(
        json!({"message_type": "OMBC.Instruction", "id": format!("00000000-0000-4000-9000-{n:012}"), "execution_time": at,
        "operation_mode_id": received[5]["operation_modes"][1]["id"], "operation_mode_factor": factor, "abnormal_condition": false}),
    )
}

#[test]
#[ignore = "needs dbus-daemon"]
fn answers_a_cem_and_shows_it() {
    let bus = Bus::start();
    let (s, evse) = evse(&bus);
    let shown = || [ACTIVE, gx_auto::ENABLED, gx_auto::SOURCE, gx_auto::SOURCE_NAME].map(|p| item(&s, p));
    assert_eq!(shown(), [int(0), None, None, None]);
    let (_cem, link, received) = steer_with_dess(&bus, &evse);
    let types: Vec<&str> = received.iter().map(|m| m["message_type"].as_str().unwrap()).collect();
    let expected = [
        "Handshake",
        "ReceptionStatus",
        "ReceptionStatus",
        "ResourceManagerDetails",
        "ReceptionStatus",
        "OMBC.SystemDescription",
        "OMBC.Status",
    ];
    assert_eq!((types, &received[0]["role"]), (expected.to_vec(), &json!("RM")));
    assert!(eventually(|| item(&s, ACTIVE) == int(1)));
    assert_eq!(shown(), [int(1), int(1), int(gx_auto::source("dess")), text("dess")]);
    block_on(link.disconnect()).unwrap();
    assert!(eventually(|| shown() == [int(0), None, None, None]));
    assert_eq!(within(evse.next()), Some(None));
}

#[test]
#[ignore = "needs dbus-daemon"]
fn sends_in_order() {
    let bus = Bus::start();
    let (_s, evse) = evse(&bus);
    let (_cem, link, _) = steer_with_dess(&bus, &evse);
    let powers: Vec<f64> = (0..50).map(f64::from).collect();
    for &w in &powers {
        evse.measured(Some(w), [None; 3]);
    }
    let measured: Vec<f64> = powers
        .iter()
        .map(|_| receive(&link)["values"][0]["value"].as_f64().unwrap())
        .collect();
    assert_eq!(measured, powers);
}

#[test]
#[ignore = "needs dbus-daemon"]
fn sends_no_empty_measurement() {
    let bus = Bus::start();
    let (_s, evse) = evse(&bus);
    let (_cem, link, _) = steer_with_dess(&bus, &evse);
    evse.measured(None, [None; 3]);
    evse.measured(Some(1.0), [None; 3]);
    assert_eq!(receive(&link)["values"][0]["value"], 1.0);
}

/// A CEM "ol" that calls the RM by hand, so it sends no keep-alives
struct Cem(zbus::blocking::Connection);

impl Cem {
    fn call(&self, method: &str, args: &(impl zbus::export::serde::Serialize + zbus::zvariant::DynamicType)) {
        self.0.call_method(Some(RM), RM_PATH, Some(S2), method, args).unwrap();
    }

    /// Connects with a keep-alive interval of 1 s, never sends one, and steers with OMBC.
    fn steer(bus: &Bus, evse: &S2Evse) -> Self {
        evse.set_offer(Some(ONE_PHASE));
        let cem = Cem(bus.connect());
        cem.call("Connect", &("ol", 1));
        for m in to_ombc() {
            cem.call("Message", &("ol", m));
        }
        assert_eq!(within(evse.next()), Some(STANDBY));
        cem
    }
}

#[test]
#[ignore = "needs dbus-daemon"]
fn a_lost_cem_holds_the_evse_until_it_ends() {
    let cases = [
        ("the keep-alive missed", (|_| {}) as fn(&Cem), None),
        (
            "connected again",
            |cem| cem.call("Connect", &("ol", 30)),
            int(gx_auto::source("ol")),
        ),
    ];
    for (case, lose, source) in cases {
        let bus = Bus::start();
        let (s, evse) = evse(&bus);
        let cem = Cem::steer(&bus, &evse);
        lose(&cem);
        assert!(
            eventually_for(4, || item(&s, ACTIVE) == int(0) && item(&s, gx_auto::SOURCE) == source),
            "{case}"
        );
        assert_eq!(item(&s, gx_auto::ENABLED), None, "{case}");
        assert_eq!(within_ms(200, evse.next()), None, "{case}: still in standby");
        block_on(evse.end("Offline")).unwrap();
        assert_eq!(within(evse.next()), Some(None), "{case}");
    }
}

#[test]
#[ignore = "needs dbus-daemon"]
fn an_instruction_is_executed_once_it_is_due() {
    let bus = Bus::start();
    let (_s, evse) = evse(&bus);
    let (_cem, link, received) = steer_with_dess(&bus, &evse);
    let at = chrono::Utc::now() + Duration::from_secs(1);
    block_on(link.send(&charge(&received, 1.0, at))).unwrap();
    assert_eq!(types(&link, 2), ["ReceptionStatus", "InstructionStatusUpdate"]);
    assert_eq!(
        within(evse.next()),
        Some(Some(Limit {
            power: 7360.0,
            phases: None
        }))
    );
    assert!(chrono::Utc::now() >= at, "not before it is due");
    assert_eq!(receive(&link)["status_type"], "STARTED");
    evse.executed(true);
    assert_eq!(types(&link, 2), ["OMBC.Status", "InstructionStatusUpdate"]);
}

#[test]
#[ignore = "needs dbus-daemon"]
fn the_limit_follows_a_power_envelope() {
    let bus = Bus::start();
    let (_s, evse) = evse(&bus);
    evse.set_offer(Some(ONE_PHASE));
    let (_cem, link) = dess_link(&bus);
    receive(&link);
    let [handshake, response, _] = to_ombc();
    let pebc = json!({"message_type": "SelectControlType", "control_type": "POWER_ENVELOPE_BASED_CONTROL"});
    for m in [handshake, response, message(pebc)] {
        block_on(link.send(&m)).unwrap();
    }
    let constraints = std::iter::repeat_with(|| receive(&link))
        .find(|m| m["message_type"] == "PEBC.PowerConstraints")
        .unwrap();
    let elements = [(1000, 2000.0), (60_000, 3000.0)].map(|(ms, w)| json!({"duration": ms, "lower_limit": 0.0, "upper_limit": w}));
    let instruction = json!({"message_type": "PEBC.Instruction", "id": "00000000-0000-4000-9100-000000000000",
        "execution_time": chrono::Utc::now(), "abnormal_condition": false, "power_constraints_id": constraints["id"],
        "power_envelopes": [{"id": "00000000-0000-4000-9200-000000000000", "commodity_quantity": "ELECTRIC.POWER.L1",
            "power_envelope_elements": elements}]});
    block_on(link.send(&message(instruction))).unwrap();
    for power in [2000.0, 3000.0] {
        assert_eq!(within(evse.next()), Some(Some(Limit { power, phases: None })));
    }
}

#[test]
#[ignore = "needs dbus-daemon"]
fn next_returns_once_for_any_number_of_changes() {
    let bus = Bus::start();
    let (_s, evse) = evse(&bus);
    let (_cem, link, received) = steer_with_dess(&bus, &evse);
    assert_eq!(within_ms(1200, evse.next()), None, "nothing new");
    for factor in [1.0, 0.5] {
        block_on(link.send(&charge(&received, factor, chrono::Utc::now()))).unwrap();
        assert_eq!(types(&link, 2), ["ReceptionStatus", "InstructionStatusUpdate"]);
    }
    assert_eq!(
        within(evse.next()),
        Some(Some(Limit {
            power: 4370.0,
            phases: None
        }))
    );
    assert_eq!(within_ms(1200, evse.next()), None, "nothing new");
}

#[test]
#[ignore = "needs dbus-daemon"]
fn the_blocking_front_end_answers_a_cem() {
    let bus = Bus::start();
    let s = velib::blocking::Service::new(&bus.connect(), RM).unwrap();
    let evse = S2Evse::new_blocking(&s, Details::default()).unwrap();
    s.register().unwrap();
    let (_cem, link) = dess_link(&bus);
    assert_eq!(receive(&link)["message_type"], "Handshake");
    assert!(eventually(|| s.get(gx_auto::SOURCE_NAME) == text("dess")));
    evse.set_offer(Some(ONE_PHASE));
    for m in to_ombc() {
        block_on(link.send(&m)).unwrap();
    }
    assert_eq!(evse.next_blocking(), STANDBY);
    types(&link, 6);
    evse.end_blocking("Offline").unwrap();
    assert_eq!(within(link.receive()), Some(Err(End::Disconnected("Offline".into()))));
}
