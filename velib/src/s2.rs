//! The S2 transport of Venus OS: the interface com.victronenergy.S2 that a resource manager (RM) serves on an item's path, through which one
//! CEM at a time connects, sends and receives messages and keeps the connection alive. The messages are S2's JSON, passed through as they are.
//! [`Rm`] is the RM end, [`Cem`] the CEM end. See <https://github.com/victronenergy/venus/wiki/Venus-OS-D%E2%80%90Bus-S2-Interface>.

use crate::client::{Change, Services, changed};
use crate::{BUS_ITEM, Items, Service};
use async_channel::{Receiver, Sender};
use async_io::Timer;
use futures_lite::{FutureExt, StreamExt};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use zbus::export::serde::Serialize;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{DynamicDeserialize, DynamicType};
use zbus::{Connection, MatchRule, MessageStream, Task, interface};

pub const S2: &str = "com.victronenergy.S2";

/// The path of an RM's interface on its service, where a CEM looks for it. [`Rm`] takes any path.
pub const RM_PATH: &str = "/S2/0/Rm";

/// What the name of every Venus OS service starts with; the service's type follows.
const PREFIX: &str = "com.victronenergy.";

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Connected(String),
    /// A message from the CEM
    Message(String),
    Disconnected(Reason),
}

/// Why a CEM's connection ended
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reason {
    /// The CEM disconnected.
    Left,
    KeepAliveMissed,
    /// The CEM connected again, which starts a new session.
    ConnectedAgain,
    /// The RM ended it, with [`Rm::end`].
    Ended,
}

type OnEvent = Arc<dyn Fn(Event) + Send + Sync>;

/// The connected CEM.
struct Connected {
    /// The session's number, so that a keep-alive watch ends only its own
    session: u64,
    client_id: String,
    last_seen: Instant,
}

#[derive(Default)]
struct State {
    sessions: u64,
    cem: Option<Connected>,
}

#[derive(Clone)]
struct Session {
    state: Arc<Mutex<State>>,
    on_event: OnEvent,
    service: Service,
    path: String,
}

/// The RM end of the transport. Its item shows "Ready", or "CEM: <client id>" while one is connected.
pub struct Rm(Session);

impl Rm {
    /// Serves the interface on `path` of `service`, which becomes an item of it. `on_event` runs on the connection's executor or in [`Rm::end`],
    /// for Connected and Disconnected with the session locked, and must not call D-Bus; hand the event on instead.
    pub async fn new(service: &Service, path: &str, on_event: impl Fn(Event) + Send + Sync + 'static) -> zbus::Result<Self> {
        let session = Session {
            state: Default::default(),
            on_event: Arc::new(on_event),
            service: service.clone(),
            path: path.to_string(),
        };
        let server = service.conn().object_server();
        if !server.at(path, Interface(session.clone())).await? {
            return Err(zbus::Error::Failure(format!("{path} serves S2 already")));
        }
        // After the interface: a CEM tries the RM as soon as it sees the item.
        service.set(path, "Ready").await?;
        Ok(Rm(session))
    }

    pub fn client_id(&self) -> Option<String> {
        let state = self.0.state.lock().unwrap();
        state.cem.as_ref().map(|c| c.client_id.clone())
    }

    /// Sends a message to the connected CEM; with none it goes nowhere.
    pub async fn send(&self, message: &str) -> zbus::Result<()> {
        let Some(client_id) = self.client_id() else {
            return Ok(());
        };
        let emitter = self.0.emitter()?;
        Interface::send_message(&emitter, &client_id, message).await
    }

    /// Ends the connected CEM's session and sends it Disconnect with `reason`, so that another CEM can connect at once; with none it
    /// does nothing. A service that leaves the bus calls it before it does, while the CEM can still match the signal to the service.
    pub async fn end(&self, reason: &str) -> zbus::Result<()> {
        let Some(cem) = self.0.end(|_| true, Reason::Ended) else {
            return Ok(());
        };
        let told = self.0.tell_disconnect(&cem.client_id, reason).await;
        self.0.show().await;
        told
    }
}

impl Session {
    fn emitter(&self) -> zbus::Result<SignalEmitter<'static>> {
        SignalEmitter::new(self.service.conn(), self.path.clone())
    }

    async fn tell_disconnect(&self, client_id: &str, reason: &str) -> zbus::Result<()> {
        Interface::send_disconnect(&self.emitter()?, client_id, reason).await
    }

    /// Shows the connected CEM on the item.
    async fn show(&self) {
        let text = match &self.state.lock().unwrap().cem {
            Some(cem) => format!("CEM: {}", cem.client_id),
            None => "Ready".into(),
        };
        if let Err(e) = self.service.set(&self.path, text).await {
            log::error!("{}: {e}", self.path);
        }
    }

    /// Ends the session where `ours` holds for it, and tells on_event before another session can start; the CEM it ended.
    fn end(&self, ours: impl FnOnce(&Connected) -> bool, reason: Reason) -> Option<Connected> {
        let mut state = self.state.lock().unwrap();
        let ended = state.cem.take_if(|c| ours(c));
        if ended.is_some() {
            (self.on_event)(Event::Disconnected(reason));
        }
        ended
    }

    /// Whether `client_id` is the connected CEM; tells it otherwise.
    async fn check(&self, client_id: &str, seen: bool) -> zbus::fdo::Result<bool> {
        let ours = {
            let mut state = self.state.lock().unwrap();
            let cem = state.cem.as_mut().filter(|c| c.client_id == client_id);
            if seen {
                cem.map(|c| c.last_seen = Instant::now()).is_some()
            } else {
                cem.is_some()
            }
        };
        if !ours {
            self.tell_disconnect(client_id, "Not connected").await?;
        }
        Ok(ours)
    }

    /// Ends the session once the CEM misses its keep-alive, checked each interval with a fifth of it as leeway, as aiovelib does.
    async fn watch(self, session: u64, client_id: String, interval: Duration) {
        let deadline = interval + Duration::from_secs(interval.as_secs().div_ceil(5));
        loop {
            async_io::Timer::after(interval).await;
            let missed = |c: &Connected| c.last_seen.elapsed() > deadline;
            let ours = |c: &Connected| c.session == session;
            if self.end(|c| ours(c) && missed(c), Reason::KeepAliveMissed).is_some() {
                let _ = self.tell_disconnect(&client_id, "KeepAlive missed").await;
                self.show().await;
            }
            if !self.state.lock().unwrap().cem.as_ref().is_some_and(ours) {
                return;
            }
        }
    }
}

struct Interface(Session);

#[interface(name = "com.victronenergy.S2")]
impl Interface {
    async fn discover(&self) -> bool {
        true
    }

    /// A CEM that connects again starts a new session; another CEM is refused.
    async fn connect(&self, client_id: String, keep_alive_interval: i32) -> zbus::fdo::Result<bool> {
        let s = &self.0;
        let session = {
            let mut state = s.state.lock().unwrap();
            if state.cem.as_ref().is_some_and(|c| c.client_id != client_id) {
                return Ok(false);
            }
            state.sessions += 1;
            let cem = Connected {
                session: state.sessions,
                client_id: client_id.clone(),
                last_seen: Instant::now(),
            };
            if state.cem.replace(cem).is_some() {
                (s.on_event)(Event::Disconnected(Reason::ConnectedAgain));
            }
            (s.on_event)(Event::Connected(client_id.clone()));
            state.sessions
        };
        s.show().await;
        let interval = Duration::from_secs(keep_alive_interval.max(1) as u64);
        let watch = s.clone().watch(session, client_id, interval);
        s.service.conn().executor().spawn(watch, "velib S2 keep-alive").detach();
        Ok(true)
    }

    async fn disconnect(&self, client_id: String) -> zbus::fdo::Result<()> {
        if self.0.end(|c| c.client_id == client_id, Reason::Left).is_some() {
            self.0.show().await;
        } else {
            self.0.tell_disconnect(&client_id, "Not connected").await?;
        }
        Ok(())
    }

    async fn message(&self, client_id: String, message: String) -> zbus::fdo::Result<()> {
        if self.0.check(&client_id, false).await? {
            (self.0.on_event)(Event::Message(message));
        }
        Ok(())
    }

    async fn keep_alive(&self, client_id: String) -> zbus::fdo::Result<bool> {
        self.0.check(&client_id, true).await
    }

    #[zbus(signal, name = "Message")]
    async fn send_message(emitter: &SignalEmitter<'_>, client_id: &str, message: &str) -> zbus::Result<()>;

    #[zbus(signal, name = "Disconnect")]
    async fn send_disconnect(emitter: &SignalEmitter<'_>, client_id: &str, reason: &str) -> zbus::Result<()>;
}

/// The CEM end of the transport: links with every RM on the bus, and again after a link ended.
pub struct Cem {
    links: Receiver<Link>,
    /// Follows the services until the CEM is closed or dropped.
    task: Task<()>,
}

/// Builds a [`Cem`].
pub struct CemBuilder {
    client_id: String,
    service_types: Vec<String>,
    keep_alive: Duration,
    retry: Duration,
}

impl Cem {
    /// A CEM that connects as `client_id` to the services of `service_types`, such as "evcharger" for com.victronenergy.evcharger and
    /// com.victronenergy.evcharger.x. It has a keep-alive each 15 s, as Opportunity Loads, and a retry each 30 s.
    pub fn builder(client_id: &str, service_types: &[&str]) -> CemBuilder {
        CemBuilder {
            client_id: client_id.to_string(),
            service_types: service_types.iter().map(|t| t.to_string()).collect(),
            keep_alive: Duration::from_secs(15),
            retry: Duration::from_secs(30),
        }
    }

    /// The next RM that took the connection; None once the CEM no longer follows the bus, as when its D-Bus connection closed.
    pub async fn next(&self) -> Option<Link> {
        self.links.recv().await.ok()
    }

    /// Stops following the bus and sends Disconnect to each RM it has a link with, so that the RM is free for another CEM at once
    /// instead of after a missed keep-alive. Returns once those calls are done. For a program that stops, such as on SIGTERM.
    pub async fn close(self) {
        self.links.close();
        let _ = self.task.await;
    }
}

impl CemBuilder {
    /// Whether the CEM looks at `service`.
    fn takes(&self, service: &str) -> bool {
        let service_type = service.strip_prefix(PREFIX).and_then(|rest| rest.split('.').next());
        let is_type = |t: &String| Some(t.as_str()) == service_type;
        self.service_types.iter().any(is_type)
    }

    /// How often the CEM tells an RM that it is there, rounded down to whole seconds, at least 1; the RM ends the connection when it misses that.
    pub fn keep_alive(mut self, interval: Duration) -> Self {
        self.keep_alive = Duration::from_secs(interval.as_secs().clamp(1, i32::MAX as u64));
        self
    }

    /// How often the CEM tries the services it has no link with, also after a link ended. After an attempt that failed, it also tries
    /// as soon as the item at [`RM_PATH`] changes, so there the retry is for the RMs that don't tell.
    pub fn retry(mut self, interval: Duration) -> Self {
        self.retry = interval;
        self
    }

    /// Connects to the RMs on the bus, the services of its types with [`RM_PATH`]: now, when a service comes on the bus, when its item
    /// at [`RM_PATH`] changes, and at each retry. The services of `conn` itself are not among them: a program is no CEM for its
    /// own RMs. `conn` needs a method timeout, as [`crate::system`] sets.
    pub async fn start(self, conn: &Connection) -> zbus::Result<Cem> {
        let mut services = Services::new(conn, PREFIX).await?;
        let own = conn.unique_name().map(|name| name.to_string());
        let (found, links) = async_channel::unbounded();
        let remote = conn.clone();
        let follow = async move {
            // A task per service: no service waits for another, and a service that leaves the bus takes its link along.
            let mut tasks = HashMap::new();
            let closed = async || {
                found.closed().await;
                None
            };
            while let Some(change) = services.next().or(closed()).await {
                match change {
                    Change::Added { name, owner } if self.takes(&name) && Some(&owner) != own.as_ref() => {
                        let service = Remote {
                            conn: remote.clone(),
                            client_id: self.client_id.clone(),
                            service: name.clone(),
                            owner,
                        };
                        let follow = service.follow(self.keep_alive, self.retry, found.clone());
                        tasks.insert(name, remote.executor().spawn(follow, "velib S2 link"));
                    }
                    Change::Added { .. } => {}
                    Change::Removed { name, .. } => drop(tasks.remove(&name)),
                }
            }
            // Closed here where the bus is gone. The services' tasks end on it, each after the Disconnect for its link.
            found.close();
            for task in tasks.into_values() {
                let _ = task.await;
            }
        };
        Ok(Cem {
            links,
            task: conn.executor().spawn(follow, "velib S2 CEM"),
        })
    }
}

/// A service as the CEM `client_id` calls it.
#[derive(Clone)]
struct Remote {
    conn: Connection,
    client_id: String,
    service: String,
    /// The service's unique name. Calls and signals go by it, so that they are never those of a later owner of the service's name.
    owner: String,
}

impl Remote {
    async fn call<R: for<'d> DynamicDeserialize<'d>>(&self, method: &str, args: &(impl Serialize + DynamicType)) -> zbus::Result<R> {
        let reply = self
            .conn
            .call_method(Some(self.owner.as_str()), RM_PATH, Some(S2), method, args)
            .await?;
        reply.body().deserialize()
    }

    /// A rule for the service's signals of `interface`.
    fn signal_rule(&self, interface: &'static str) -> zbus::Result<zbus::match_rule::Builder<'_>> {
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(self.owner.as_str())?
            .interface(interface)
    }

    /// Tells `rm_changed` when the RM's item changed. It holds one change, so that the changes during an attempt bring one more
    /// attempt, however many they were.
    async fn watch(mut signals: MessageStream, rm_changed: &Sender<()>) {
        let rm_item = |items: Items| items.contains_key(RM_PATH);
        while let Some(signal) = signals.next().await {
            if signal.ok().as_ref().and_then(changed).is_some_and(rm_item) {
                let _ = rm_changed.try_send(());
            }
        }
    }

    /// Links with the service for as long as its task runs. A next attempt comes only after the link of the one before ended, so it
    /// never connects to an RM it has a link with. It comes at the retry, or after a failed attempt at once when the RM's item
    /// changed: an RM that came after its service, or that another CEM let go.
    async fn follow(self, keep_alive: Duration, retry: Duration, found: Sender<Link>) {
        let (rm_changed, rm_changes) = async_channel::bounded(1);
        // Followed before the first attempt, so that no change after its calls is lost.
        let item_signals = match self.signal_rule(BUS_ITEM) {
            Ok(rule) => MessageStream::for_match_rule(rule.build(), &self.conn, None).await,
            Err(e) => Err(e),
        };
        // Runs all the time, also during a link: zbus stops reading the bus once the queue of a stream that nobody reads is full.
        let watch = async {
            match item_signals {
                Ok(signals) => Self::watch(signals, &rm_changed).await,
                Err(e) => log::debug!("{}: {RM_PATH} is not watched: {e}", self.service),
            }
            std::future::pending().await
        };
        let attempts = async {
            while !found.is_closed() {
                while rm_changes.try_recv().is_ok() {}
                let linked = self.link(keep_alive, &found).await;
                if let Err(e) = &linked {
                    log::debug!("{}: no S2 link: {e}", self.service);
                }
                let due = async {
                    Timer::after(retry).await;
                };
                // Not after a link: the item changed with it, and a link that the program dropped, such as one whose handshake
                // failed, would be taken again at once.
                let changed = async {
                    match linked {
                        Ok(()) => std::future::pending().await,
                        Err(_) => drop(rm_changes.recv().await),
                    }
                };
                due.or(changed).or(found.closed()).await;
            }
        };
        watch.or(attempts).await
    }

    /// Connects to the service's RM, hands the link to `found` and keeps it alive until it ends. An error where it gets no link.
    async fn link(&self, keep_alive: Duration, found: &Sender<Link>) -> zbus::Result<()> {
        if !self.call::<bool>("Discover", &()).await? {
            return Err(zbus::Error::Failure("no RM, or not ready".into()));
        }
        // The RM may still have a session of this CEM: of a Connect whose reply was late, or of this program before a restart. A
        // Connect would continue that session at an aiovelib RM, where the RM's first messages are gone.
        // The RM answers with a Disconnect signal where it has none, so the signals are followed only after it.
        self.call::<()>("Disconnect", &(&self.client_id,)).await?;
        // Followed before Connect, so that no early message is lost. The bus passes only the signals for this CEM.
        let rule = self.signal_rule(S2)?.path(RM_PATH)?.add_arg(self.client_id.as_str())?.build();
        let mut signals = MessageStream::for_match_rule(rule, &self.conn, None).await?;
        // A CEM that closed during the calls before takes no new session.
        if found.is_closed() {
            return Ok(());
        }
        if !self
            .call::<bool>("Connect", &(&self.client_id, keep_alive.as_secs() as i32))
            .await?
        {
            return Err(zbus::Error::Failure("another CEM is connected, or the RM is not ready".into()));
        }
        let (received, messages) = async_channel::unbounded();
        let (reply, disconnect_reply) = async_channel::bounded(1);
        let ending = Ending {
            service: &self.service,
            end: Default::default(),
            received,
        };
        let link = Link {
            remote: self.clone(),
            messages,
            end: ending.end.clone(),
            disconnect_reply,
        };
        log::info!("{}: S2 link up", self.service);
        // A CEM that closed meanwhile drops the link here, which ends it as any dropped link.
        let _ = found.send(link).await;
        let refused = async {
            let mut due = Timer::interval(keep_alive);
            loop {
                due.next().await;
                match self.call::<bool>("KeepAlive", &(&self.client_id,)).await {
                    Ok(true) => {}
                    Ok(false) => return End::KeepAliveRefused,
                    Err(e) => return End::Failed(e.to_string()),
                }
            }
        };
        let disconnected = async {
            while let Some(signal) = signals.next().await {
                let Ok(signal) = signal else { continue };
                let Ok((_, text)) = signal.body().deserialize::<(String, String)>() else {
                    continue;
                };
                match signal.header().member().map(|m| m.as_str()) {
                    Some("Message") => {
                        let _ = ending.received.try_send(text);
                    }
                    Some("Disconnect") => return End::Disconnected(text),
                    _ => {}
                }
            }
            End::Failed("the D-Bus connection closed".into())
        };
        // One way out for a link that the program dropped or disconnected and for a CEM that closed: the RM hears of each.
        let leaving = async {
            ending.received.closed().or(found.closed()).await;
            let disconnect = self.call::<()>("Disconnect", &(&self.client_id,)).await;
            if let Err(e) = &disconnect {
                log::debug!("{}: Disconnect: {e}", self.service);
            }
            let _ = reply.try_send(disconnect);
            End::Failed("the CEM left".into())
        };
        let end = refused.or(disconnected).or(leaving).await;
        let _ = ending.end.set(end);
        Ok(())
    }
}

/// Why a link ended. More reasons may come.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum End {
    /// The RM sent Disconnect for this CEM, with its reason.
    Disconnected(String),
    /// The RM refused a keep-alive: it no longer has this CEM, such as an RM that is no longer ready.
    KeepAliveRefused,
    /// The RM left the bus, or a call to it failed; the error's text.
    Failed(String),
}

impl std::fmt::Display for End {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            End::Disconnected(reason) => write!(f, "the RM disconnected: {reason}"),
            End::KeepAliveRefused => write!(f, "the RM refused the keep-alive"),
            End::Failed(error) => write!(f, "{error}"),
        }
    }
}

/// Ends a link when it goes: also when the service leaves the bus, as that drops the link's task.
struct Ending<'a> {
    service: &'a str,
    end: Arc<OnceLock<End>>,
    /// Closed after `end` is set, so that a link that sees it closed finds its end.
    received: Sender<String>,
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        let end = self
            .end
            .get_or_init(|| End::Failed("the RM left the bus, or the CEM stopped".into()));
        log::info!("{}: S2 link ended: {end}", self.service);
    }
}

/// A connection with one RM. Dropped, the CEM sends the RM Disconnect and links with it again at the next retry, as after any link
/// that ended.
pub struct Link {
    remote: Remote,
    /// Closed once the link ended
    messages: Receiver<String>,
    end: Arc<OnceLock<End>>,
    /// How the Disconnect went that the link's task sent once this end closed `messages`; nothing where the link ended before
    disconnect_reply: Receiver<zbus::Result<()>>,
}

impl Link {
    /// The RM's service name, such as com.victronenergy.evcharger.x
    pub fn service(&self) -> &str {
        &self.remote.service
    }

    /// Fails where the link ended already: the RM may have a new session by then, with the same client id.
    pub async fn send(&self, message: &str) -> zbus::Result<()> {
        if self.messages.is_closed() {
            return Err(zbus::Error::Failure(format!("{}: the S2 link ended", self.remote.service)));
        }
        self.remote.call("Message", &(&self.remote.client_id, message)).await
    }

    /// The next message from the RM, or why the link ended: that again at each call after it.
    pub async fn receive(&self) -> Result<String, End> {
        let ended = |_| self.end.get().expect("set before the messages close").clone();
        self.messages.recv().await.map_err(ended)
    }

    /// Ends the link, and tells the RM unless the link ended already.
    pub async fn disconnect(self) -> zbus::Result<()> {
        self.messages.close();
        self.disconnect_reply.recv().await.unwrap_or(Ok(()))
    }
}
