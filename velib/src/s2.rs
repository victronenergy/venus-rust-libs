//! The S2 transport of Venus OS for a resource manager (RM): the interface com.victronenergy.S2 on an item's path, through which one CEM at
//! a time connects, sends and receives messages and keeps the connection alive. The messages are S2's JSON, passed through as they are. See
//! <https://github.com/victronenergy/venus/wiki/Venus-OS-D%E2%80%90Bus-S2-Interface>.

use crate::Service;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::interface;
use zbus::object_server::SignalEmitter;

pub const S2: &str = "com.victronenergy.S2";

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
struct Cem {
    /// The session's number, so that a keep-alive watch ends only its own
    session: u64,
    client_id: String,
    last_seen: Instant,
}

#[derive(Default)]
struct State {
    sessions: u64,
    cem: Option<Cem>,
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
        service.set(path, "Ready").await?;
        let server = service.conn().object_server();
        if !server.at(path, Interface(session.clone())).await? {
            return Err(zbus::Error::Failure(format!("{path} serves S2 already")));
        }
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
    fn end(&self, ours: impl FnOnce(&Cem) -> bool, reason: Reason) -> Option<Cem> {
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
            let missed = |c: &Cem| c.last_seen.elapsed() > deadline;
            let ours = |c: &Cem| c.session == session;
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
            let cem = Cem {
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
