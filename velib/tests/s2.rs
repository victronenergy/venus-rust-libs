//! velib's S2 transport on a private bus, with a CEM that calls it as Opportunity Loads does.
mod common;

use common::{Bus, eventually, eventually_for};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;
use velib::blocking::{S2Rm, Service};
use velib::s2::{Event, Reason, S2};
use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};

const RM: &str = "com.victronenergy.evcharger.test";
const PATH: &str = "/S2/0/Rm";

struct Cem {
    conn: Connection,
    signals: MessageIterator,
}

impl Cem {
    fn new(bus: &Bus) -> Self {
        let conn = bus.connect();
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(S2)
            .unwrap()
            .build();
        let signals = MessageIterator::for_match_rule(rule, &conn, None).unwrap();
        Cem { conn, signals }
    }

    fn call<R>(&self, method: &str, args: &(impl zbus::export::serde::Serialize + zbus::zvariant::DynamicType)) -> R
    where
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        let reply = self.conn.call_method(Some(RM), PATH, Some(S2), method, args).unwrap();
        reply.body().deserialize().unwrap()
    }

    /// The next signal: its name, client id and text.
    fn signal(&mut self) -> (String, String, String) {
        let msg = self.signals.next().unwrap().unwrap();
        let name = msg.header().member().unwrap().to_string();
        let (client_id, text): (String, String) = msg.body().deserialize().unwrap();
        (name, client_id, text)
    }
}

fn rm(bus: &Bus) -> (Service, S2Rm, Receiver<Event>) {
    let s = Service::new(&bus.connect(), RM).unwrap();
    let (tx, events) = channel();
    let rm = S2Rm::new(&s, PATH, move |e| tx.send(e).unwrap()).unwrap();
    s.register().unwrap();
    (s, rm, events)
}

fn text(s: &str) -> Option<zbus::zvariant::OwnedValue> {
    Some(zbus::zvariant::Str::from(s).into())
}

fn event(events: &Receiver<Event>) -> Event {
    events.recv_timeout(Duration::from_secs(5)).unwrap()
}

#[test]
#[ignore = "needs dbus-daemon"]
fn passes_messages_both_ways() {
    let bus = Bus::start();
    let (s, rm, events) = rm(&bus);
    let mut cem = Cem::new(&bus);
    assert_eq!(s.get(PATH), text("Ready"));
    assert!(cem.call::<bool>("Discover", &()));
    assert!(cem.call::<bool>("Connect", &("ol", 30)));
    assert_eq!(event(&events), Event::Connected("ol".into()));
    assert!(eventually(|| s.get(PATH) == text("CEM: ol")));
    cem.call::<()>("Message", &("ol", "{\"a\":1}"));
    assert_eq!(event(&events), Event::Message("{\"a\":1}".into()));
    rm.send("{\"b\":2}").unwrap();
    assert_eq!(cem.signal(), ("Message".into(), "ol".into(), "{\"b\":2}".into()));
    assert!(cem.call::<bool>("KeepAlive", &("ol",)));
    cem.call::<()>("Disconnect", &("ol",));
    assert_eq!(event(&events), Event::Disconnected(Reason::Left));
    assert_eq!(rm.client_id(), None);
    assert!(eventually(|| s.get(PATH) == text("Ready")));
}

#[test]
#[ignore = "needs dbus-daemon"]
fn takes_one_cem_at_a_time() {
    let bus = Bus::start();
    let (_s, rm, events) = rm(&bus);
    let mut cem = Cem::new(&bus);
    assert!(cem.call::<bool>("Connect", &("ol", 30)));
    event(&events);
    assert!(!cem.call::<bool>("Connect", &("dess", 30)));
    cem.call::<()>("Message", &("dess", "{}"));
    assert_eq!(cem.signal(), ("Disconnect".into(), "dess".into(), "Not connected".into()));
    assert!(!cem.call::<bool>("KeepAlive", &("dess",)));
    assert_eq!(rm.client_id().as_deref(), Some("ol"));
    // The same CEM again: a new session
    assert!(cem.call::<bool>("Connect", &("ol", 30)));
    let again = Event::Disconnected(Reason::ConnectedAgain);
    assert_eq!(event(&events), again);
    assert_eq!(event(&events), Event::Connected("ol".into()));
}

#[test]
#[ignore = "needs dbus-daemon"]
fn drops_a_cem_that_misses_its_keep_alive() {
    let bus = Bus::start();
    let (_s, rm, events) = rm(&bus);
    let mut cem = Cem::new(&bus);
    assert!(cem.call::<bool>("Connect", &("ol", 1)));
    event(&events);
    std::thread::sleep(Duration::from_millis(800));
    assert!(cem.call::<bool>("KeepAlive", &("ol",)), "in time");
    let missed = Event::Disconnected(Reason::KeepAliveMissed);
    assert_eq!(event(&events), missed);
    assert_eq!(cem.signal(), ("Disconnect".into(), "ol".into(), "KeepAlive missed".into()));
    assert!(eventually_for(3, || rm.client_id().is_none()));
}

#[test]
#[ignore = "needs dbus-daemon"]
fn ends_a_session_for_another_cem() {
    let bus = Bus::start();
    let (s, rm, events) = rm(&bus);
    let mut cem = Cem::new(&bus);
    rm.end("Offline").unwrap();
    assert!(cem.call::<bool>("Connect", &("ol", 30)));
    assert_eq!(event(&events), Event::Connected("ol".into()), "nothing to end before");
    rm.end("Offline").unwrap();
    assert_eq!(event(&events), Event::Disconnected(Reason::Ended));
    assert_eq!(cem.signal(), ("Disconnect".into(), "ol".into(), "Offline".into()));
    assert_eq!(rm.client_id(), None);
    assert_eq!(s.get(PATH), text("Ready"));
    assert!(cem.call::<bool>("Connect", &("dess", 30)));
    assert_eq!(event(&events), Event::Connected("dess".into()));
}

#[test]
#[ignore = "needs dbus-daemon"]
fn an_old_keep_alive_watch_leaves_a_new_session() {
    let bus = Bus::start();
    let (_s, rm, events) = rm(&bus);
    let cem = Cem::new(&bus);
    assert!(cem.call::<bool>("Connect", &("ol", 1)));
    event(&events);
    assert!(cem.call::<bool>("Connect", &("ol", 30)));
    let again = Event::Disconnected(Reason::ConnectedAgain);
    assert_eq!(event(&events), again);
    assert_eq!(event(&events), Event::Connected("ol".into()));
    std::thread::sleep(Duration::from_secs(4));
    assert!(events.try_recv().is_err(), "no other event");
    assert_eq!(rm.client_id().as_deref(), Some("ol"));
}
