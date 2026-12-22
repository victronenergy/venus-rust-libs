//! The S2 resource manager (RM) of an evcharger service: velib's S2 transport with s2-evse's [`ResourceManager`], so that a service
//! tells only what its EVSE can do and does. See <https://github.com/victronenergy/venus/wiki/Venus-OS-D%E2%80%90Bus-S2-Interface>.
pub use s2_evse::{Details, Goal, Offer, Storage};

use crate::gx_auto;
use async_channel::{Receiver, Sender};
use async_io::Timer;
use chrono::{DateTime, Utc};
use futures_lite::FutureExt;
use s2_evse::ResourceManager;
use s2_evse::s2energy::common::Message;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use velib::s2::{Event, RM_PATH, Reason, Rm};
use velib::{Batch, Service};

/// Whether a CEM steers the EVSE: 0 or 1.
pub const ACTIVE: &str = "/S2/0/Active";

/// What the CEM lets the EVSE take
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limit {
    /// In W
    pub power: f64,
    /// The phases to charge on, where the CEM chooses them
    pub phases: Option<u8>,
}

/// The RM at [`RM_PATH`] of a service. It answers the CEM itself, and shows on the service whether the CEM steers ([`ACTIVE`],
/// [`gx_auto::ENABLED`]) and which CEM is connected ([`gx_auto::SOURCE`], [`gx_auto::SOURCE_NAME`]). Messages go out in order on a task
/// of the service's connection, so that no caller waits for D-Bus; the task also executes the CEM's timed instructions. Dropping it stops
/// nothing: the RM serves for the life of the connection.
pub struct S2Evse {
    state: Arc<Mutex<State>>,
    transport: Arc<Rm>,
    changed: Receiver<()>,
}

struct State {
    /// The service's name, for the log
    name: String,
    rm: ResourceManager,
    /// The connected CEM's client id
    cem: Option<String>,
    /// Counts the CEMs that connected, so that a later one gets at most one message of an earlier one
    session: u64,
    /// What next() returned last
    returned: Option<Limit>,
    jobs: Sender<Job>,
    changed: Sender<()>,
}

/// What the task does on D-Bus
enum Job {
    Send(u64, String),
    Show(Shown),
    Tick,
}

/// Who steers, as the service shows it
#[derive(Default)]
struct Shown {
    steering: bool,
    cem: Option<String>,
}

impl Shown {
    fn set(&self, b: &mut Batch) {
        b.set(ACTIVE, self.steering as i32);
        b.set(gx_auto::ENABLED, self.steering.then_some(1));
        b.set(gx_auto::SOURCE, self.cem.as_deref().map(gx_auto::source));
        b.set(gx_auto::SOURCE_NAME, self.cem.as_deref());
    }
}

impl S2Evse {
    /// Serves the RM on `service`. `details` is what the CEM is told about the EVSE.
    pub async fn new(service: &Service, details: Details) -> zbus::Result<Self> {
        service.update(|b| Shown::default().set(b)).await?;
        let (jobs, queued) = async_channel::unbounded();
        // Holds one change at most: next() looks once for any number of them.
        let (changes, changed) = async_channel::bounded(1);
        let state = Arc::new(Mutex::new(State {
            name: service.name().to_string(),
            rm: ResourceManager::new(details),
            cem: None,
            session: 0,
            returned: None,
            jobs,
            changed: changes,
        }));
        let events = state.clone();
        let transport = Arc::new(Rm::new(service, RM_PATH, move |event| events.lock().unwrap().on_event(event)).await?);
        let task = do_jobs(queued, state.clone(), transport.clone(), service.clone());
        service.conn().executor().spawn(task, "evcharger S2").detach();
        Ok(S2Evse { state, transport, changed })
    }

    /// Sets what the CEM can steer, None while it can't, such as while the user controls the EVSE.
    pub fn set_offer(&self, offer: Option<Offer>) {
        self.with_rm(|rm, now| rm.set_offer(offer, now));
    }

    /// See [`ResourceManager::set_storage`].
    pub fn set_storage(&self, storage: Storage) {
        self.with_rm(|rm, now| rm.set_storage(storage, now));
    }

    /// The EVSE's power in W, positive for charging: per phase where the meter has it, else the total, as on a DC EVSE. Without a value
    /// it does nothing.
    pub fn measured(&self, total: Option<f64>, phases: [Option<f64>; 3]) {
        let values = s2_evse::power_values(total, phases);
        if !values.is_empty() {
            self.with_rm(|rm, now| rm.measured(values, now));
        }
    }

    /// Whether the EVSE took the limit; see [`ResourceManager::executed`].
    pub fn executed(&self, ok: bool) {
        self.with_rm(|rm, now| rm.executed(ok, now));
    }

    /// See [`ResourceManager::set_details`].
    pub fn set_details(&self, details: Details) {
        self.with_rm(|rm, _| rm.set_details(details));
    }

    /// Waits for the CEM's limit to differ from the one returned last, and returns it: None while no CEM steers, 0 W while the EVSE is
    /// held after a lost CEM, until [`end`](Self::end). The first call waits for a first limit. Several changes between two calls give
    /// one return, with the latest. For one caller: a change wakes only one.
    pub async fn next(&self) -> Option<Limit> {
        loop {
            {
                let mut state = self.state.lock().unwrap();
                let limit = state.limit();
                if std::mem::replace(&mut state.returned, limit) != limit {
                    return limit;
                }
            }
            let _ = self.changed.recv().await;
        }
    }

    /// Frees the EVSE of the CEM, also of a lost one, and ends the CEM's session with `reason`; for a service that leaves the bus, before
    /// it does.
    pub async fn end(&self, reason: &str) -> zbus::Result<()> {
        self.with_rm(|rm, _| {
            rm.disconnect();
            Vec::new()
        });
        self.transport.end(reason).await
    }

    /// Runs `f` on the RM, and queues the messages it makes.
    fn with_rm(&self, f: impl FnOnce(&mut ResourceManager, DateTime<Utc>) -> Vec<Message>) {
        let mut state = self.state.lock().unwrap();
        let out = f(&mut state.rm, Utc::now());
        state.queue(out);
    }
}

/// For callers of velib's blocking API
#[cfg(feature = "blocking-api")]
impl S2Evse {
    /// See [`new`](Self::new).
    pub fn new_blocking(service: &velib::blocking::Service, details: Details) -> zbus::Result<Self> {
        zbus::block_on(Self::new(service.inner(), details))
    }

    /// See [`next`](Self::next).
    pub fn next_blocking(&self) -> Option<Limit> {
        zbus::block_on(self.next())
    }

    /// See [`end`](Self::end).
    pub fn end_blocking(&self, reason: &str) -> zbus::Result<()> {
        zbus::block_on(self.end(reason))
    }
}

impl State {
    /// Hands an event of the CEM's connection to the RM.
    fn on_event(&mut self, event: Event) {
        let out = match event {
            Event::Connected(cem) => {
                self.cem = Some(cem);
                self.session += 1;
                self.rm.connect()
            }
            Event::Message(json) => match s2_evse::parse(&json) {
                Ok(message) => self.rm.receive(message, Utc::now()),
                Err(answer) => vec![answer],
            },
            Event::Disconnected(reason) => {
                self.cem = None;
                // Name each reason, so that a new one fails to compile and doesn't count as a lost CEM
                match reason {
                    Reason::Left | Reason::Ended => self.rm.disconnect(),
                    Reason::KeepAliveMissed | Reason::ConnectedAgain => {
                        self.rm.lose();
                        if self.rm.held() {
                            log::warn!(
                                "{}: S2 CEM lost ({reason:?}): standby until a CEM steers or the offer ends",
                                self.name
                            );
                        }
                    }
                }
                self.show();
                Vec::new()
            }
        };
        self.queue(out);
    }

    fn limit(&self) -> Option<Limit> {
        let power = self.rm.limit(Utc::now())?;
        Some(Limit {
            power,
            phases: self.rm.phases(),
        })
    }

    /// Queues the messages, then what the service shows after them, and wakes next(). Only a message or the CEM's connection changes who
    /// steers.
    fn queue(&mut self, out: Vec<Message>) {
        for m in &out {
            let _ = self.jobs.try_send(Job::Send(self.session, s2_evse::to_json(m)));
        }
        if !out.is_empty() {
            self.show();
        }
        let _ = self.changed.try_send(());
    }

    fn show(&self) {
        let shown = Shown {
            steering: self.rm.steering(),
            cem: self.cem.clone(),
        };
        let _ = self.jobs.try_send(Job::Show(shown));
    }
}

/// Does the jobs, one after another, and drops the messages of an ended session but one on its way. Ticks the RM every second.
async fn do_jobs(jobs: Receiver<Job>, state: Arc<Mutex<State>>, transport: Arc<Rm>, service: Service) {
    let mut ticks = Timer::interval(Duration::from_secs(1));
    let tick = async |ticks: &mut Timer| {
        ticks.await;
        Ok(Job::Tick)
    };
    while let Ok(job) = jobs.recv().or(tick(&mut ticks)).await {
        let result = match job {
            Job::Send(session, _) if session != state.lock().unwrap().session => Ok(()),
            Job::Send(_, json) => transport.send(&json).await,
            Job::Show(shown) => service.update(|b| shown.set(b)).await,
            Job::Tick => {
                let mut state = state.lock().unwrap();
                // Also without messages: the limit can change with time alone, as in a power envelope.
                let out = state.rm.tick(Utc::now());
                state.queue(out);
                Ok(())
            }
        };
        if let Err(e) = result {
            log::error!("{}: S2: {e}", service.name());
        }
    }
}
