//! velib's S2 transport on a private bus: its RM end with a CEM that calls it as Opportunity Loads does, and its CEM end with its RM end.
mod common;

use common::{Bus, eventually, eventually_for};
use futures_lite::FutureExt;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;
use velib::blocking::{S2Rm, Service};
use velib::s2::{self, End, Event, Link, Reason, S2};
use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};

const RM: &str = "com.victronenergy.evcharger.test";
const PATH: &str = "/S2/0/Rm";
/// The service type of RM
const TYPES: &[&str] = &["evcharger"];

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
    rm_on(&bus.connect(), RM)
}

fn rm_on(conn: &Connection, name: &str) -> (Service, S2Rm, Receiver<Event>) {
    let s = Service::new(conn, name).unwrap();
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

/// velib's CEM "dess" on its own connection, with a keep-alive each `keep_alive` seconds and a retry each second.
fn cem(bus: &Bus, keep_alive: u64) -> s2::Cem {
    let (keep_alive, retry) = (Duration::from_secs(keep_alive), Duration::from_secs(1));
    start(s2::Cem::builder("dess", TYPES).keep_alive(keep_alive).retry(retry), &bus.connect())
}

fn start(builder: s2::CemBuilder, conn: &Connection) -> s2::Cem {
    async_io::block_on(builder.start(conn.inner())).unwrap()
}

/// What `f` gives, or None when that takes more than `seconds`.
fn within<T>(seconds: u64, f: impl Future<Output = T>) -> Option<T> {
    let late = async {
        async_io::Timer::after(Duration::from_secs(seconds)).await;
        None
    };
    async_io::block_on(async { Some(f.await) }.or(late))
}

fn link(cem: &s2::Cem) -> Link {
    within(5, cem.next()).flatten().expect("a link")
}

/// The futures are Send, for a caller that spawns them on tokio.
#[allow(dead_code)]
fn futures_are_send(builder: s2::CemBuilder, conn: &zbus::Connection, cem: &s2::Cem, closed: s2::Cem, link: Link) {
    fn send(_: impl Send) {}
    send(builder.start(conn));
    send(cem.next());
    send(closed.close());
    send(link.send(""));
    send(link.receive());
    send(link.disconnect());
}

fn quiet(events: &Receiver<Event>, seconds: u64) -> bool {
    events.recv_timeout(Duration::from_secs(seconds)).is_err()
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_links_and_keeps_the_link() {
    let bus = Bus::start();
    let (_s, rm, events) = rm(&bus);
    let cem = cem(&bus, 1);
    let link = link(&cem);
    assert_eq!(link.service(), RM);
    assert_eq!(event(&events), Event::Connected("dess".into()));
    async_io::block_on(link.send("{\"a\":1}")).unwrap();
    assert_eq!(event(&events), Event::Message("{\"a\":1}".into()));
    rm.send("{\"b\":2}").unwrap();
    assert_eq!(within(5, link.receive()), Some(Ok("{\"b\":2}".into())));
    assert!(quiet(&events, 4), "keeps it alive, and connects once");
    async_io::block_on(link.disconnect()).unwrap();
    assert_eq!(event(&events), Event::Disconnected(Reason::Left));
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_links_with_an_rm_that_comes_after_its_service() {
    let bus = Bus::start();
    let s = Service::new(&bus.connect(), RM).unwrap();
    s.register().unwrap();
    let cem = cem(&bus, 30);
    assert!(within(2, cem.next()).is_none());
    let _rm = S2Rm::new(&s, PATH, |_| {}).unwrap();
    link(&cem);
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_links_again_after_the_rm_ended_the_link() {
    let bus = Bus::start();
    let (_s, rm, events) = rm(&bus);
    let cem = cem(&bus, 30);
    let old = link(&cem);
    event(&events);
    rm.end("Offline").unwrap();
    assert_eq!(event(&events), Event::Disconnected(Reason::Ended));
    let ended = Some(Err(End::Disconnected("Offline".into())));
    assert_eq!(within(5, old.receive()), ended);
    assert_eq!(within(5, old.receive()), ended, "again");
    let _new = link(&cem);
    assert_eq!(event(&events), Event::Connected("dess".into()));
    assert!(async_io::block_on(old.send("{}")).is_err());
    async_io::block_on(old.disconnect()).unwrap();
    assert!(quiet(&events, 1), "the old link leaves the new session");
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_links_once_another_cem_lets_go() {
    let bus = Bus::start();
    let (_s, rm, events) = rm(&bus);
    let other = Cem::new(&bus);
    assert!(other.call::<bool>("Connect", &("ol", 30)));
    event(&events);
    let cem = cem(&bus, 30);
    assert!(within(3, cem.next()).is_none());
    assert_eq!(rm.client_id().as_deref(), Some("ol"));
    other.call::<()>("Disconnect", &("ol",));
    assert_eq!(event(&events), Event::Disconnected(Reason::Left));
    link(&cem);
    assert_eq!(event(&events), Event::Connected("dess".into()));
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_ends_the_link_when_the_rm_leaves_the_bus() {
    let bus = Bus::start();
    let conn = bus.connect();
    let s = Service::new(&conn, RM).unwrap();
    let _rm = S2Rm::new(&s, PATH, |_| {}).unwrap();
    s.register().unwrap();
    let cem = cem(&bus, 30);
    let link = link(&cem);
    conn.release_name(RM).unwrap();
    assert!(matches!(within(2, link.receive()), Some(Err(End::Failed(_)))));
    assert!(within(2, cem.next()).is_none());
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_links_again_after_its_link_is_dropped() {
    let bus = Bus::start();
    let (_s, _rm, events) = rm(&bus);
    let cem = cem(&bus, 30);
    drop(link(&cem));
    event(&events);
    link(&cem);
    assert_eq!(event(&events), Event::Disconnected(Reason::Left), "ends the session it left");
    assert_eq!(event(&events), Event::Connected("dess".into()));
}

/// An RM that lost its CEM without a Disconnect signal, and that has no item to tell of a change. It tells of each Disconnect call.
struct Forgetful(Sender<()>);

#[zbus::interface(name = "com.victronenergy.S2")]
impl Forgetful {
    fn discover(&self) -> bool {
        true
    }

    fn connect(&self, _client_id: &str, _keep_alive_interval: i32) -> bool {
        true
    }

    fn disconnect(&self, _client_id: &str) {
        let _ = self.0.send(());
    }

    fn keep_alive(&self, _client_id: &str) -> bool {
        false
    }
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_ends_the_link_when_the_rm_refuses_the_keep_alive() {
    let bus = Bus::start();
    let conn = bus.connect();
    conn.object_server().at(PATH, Forgetful(channel().0)).unwrap();
    conn.request_name(RM).unwrap();
    let cem = cem(&bus, 1);
    let link = link(&cem);
    assert_eq!(within(3, link.receive()), Some(Err(End::KeepAliveRefused)));
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_disconnects_a_dropped_link() {
    let bus = Bus::start();
    let conn = bus.connect();
    let (tx, disconnects) = channel();
    conn.object_server().at(PATH, Forgetful(tx)).unwrap();
    conn.request_name(RM).unwrap();
    let cem = patient_cem(&bus);
    let link = link(&cem);
    disconnects.try_recv().expect("one before Connect");
    drop(link);
    disconnects.recv_timeout(Duration::from_secs(5)).expect("one for the dropped link");
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_links_with_its_service_types_only() {
    let bus = Bus::start();
    let (_acload, _rm, _events) = rm_on(&bus.connect(), "com.victronenergy.acload.test");
    let (_evchargers, _rm2, _events2) = rm_on(&bus.connect(), "com.victronenergy.evchargers.test");
    let cem = start(s2::Cem::builder("dess", TYPES), &bus.connect());
    assert!(within(2, cem.next()).is_none());
    let (_evcharger, _rm, _events) = rm(&bus);
    let link = link(&cem);
    assert_eq!(link.service(), RM);
    assert!(within(2, cem.next()).is_none());
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_skips_the_rms_of_its_own_connection() {
    let bus = Bus::start();
    let conn = bus.connect();
    let (_s, _rm, _events) = rm_on(&conn, RM);
    let cem = start(s2::Cem::builder("dess", TYPES), &conn);
    assert!(within(2, cem.next()).is_none());
}

/// velib's CEM "dess" on its own connection, with a retry that no test waits for.
/// A service without an RM yet
fn service(bus: &Bus, name: &str) -> Service {
    let s = Service::new(&bus.connect(), name).unwrap();
    s.register().unwrap();
    s
}

fn patient_cem(bus: &Bus) -> s2::Cem {
    start(s2::Cem::builder("dess", TYPES).retry(Duration::from_secs(300)), &bus.connect())
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_links_at_once_with_an_rm_that_comes_after_its_service() {
    let bus = Bus::start();
    let s = service(&bus, RM);
    let cem = patient_cem(&bus);
    assert!(within(2, cem.next()).is_none());
    let _rm = S2Rm::new(&s, PATH, |_| {}).unwrap();
    link(&cem);
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_links_at_once_with_an_rm_that_comes_just_after_its_service() {
    for delay in 0..10 {
        let bus = Bus::start();
        // Services without an RM, so that the CEM's task for the RM waits for its turn.
        let _others: Vec<_> = (0..20)
            .map(|k| service(&bus, &format!("com.victronenergy.evcharger.n{k}")))
            .collect();
        let cem = patient_cem(&bus);
        let s = service(&bus, RM);
        std::thread::sleep(Duration::from_millis(delay % 5));
        let _rm = S2Rm::new(&s, PATH, |_| {}).unwrap();
        assert!(within(3, cem.next()).is_some(), "after {delay} ms");
    }
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_links_at_once_when_another_cem_lets_go() {
    let bus = Bus::start();
    let (_s, _rm, _events) = rm(&bus);
    let other = Cem::new(&bus);
    assert!(other.call::<bool>("Connect", &("ol", 30)));
    let cem = patient_cem(&bus);
    assert!(within(2, cem.next()).is_none());
    other.call::<()>("Disconnect", &("ol",));
    link(&cem);
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_waits_for_the_retry_after_a_link_it_dropped() {
    let bus = Bus::start();
    let (_s, _rm, events) = rm(&bus);
    let cem = patient_cem(&bus);
    drop(link(&cem));
    event(&events);
    let later: Vec<_> = std::iter::from_fn(|| events.recv_timeout(Duration::from_secs(3)).ok()).collect();
    assert!(!later.contains(&Event::Connected("dess".into())), "{later:?}");
}

#[test]
#[ignore = "needs dbus-daemon"]
fn cem_disconnects_every_link_when_it_closes() {
    let bus = Bus::start();
    let rms = [RM, "com.victronenergy.evcharger.other"].map(|name| rm_on(&bus.connect(), name));
    let cem = patient_cem(&bus);
    let links = [link(&cem), link(&cem)];
    within(5, cem.close()).expect("closed");
    for (_s, _rm, events) in &rms {
        assert_eq!(event(events), Event::Connected("dess".into()));
        assert_eq!(event(events), Event::Disconnected(Reason::Left));
        assert!(quiet(events, 1), "links no more");
    }
    for link in links {
        assert!(matches!(within(1, link.receive()), Some(Err(End::Failed(_)))));
    }
}
