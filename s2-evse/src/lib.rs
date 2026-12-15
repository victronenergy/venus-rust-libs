//! An S2 resource manager (RM) for an EVSE, without I/O: S2 messages go in, and the messages to send and the power limit for the EVSE come
//! out. A transport, such as WebSocket or Venus OS D-Bus, carries the messages; the caller applies the limit on the EVSE, and tells the RM
//! whether the EVSE took it.
//!
//! It offers Operation Mode Based Control (OMBC): a standby mode, and charging modes whose power the CEM picks in a range; Power Envelope
//! Based Control (PEBC): an upper limit on its power over time; and Fill Rate Based Control (FRBC), while the car tells its goal: the same
//! modes, with the car's battery as a storage.
//!
//! The types are those of the official `s2energy` crate. See <https://docs.s2standard.org>. The RM does the handshake and the reception
//! statuses itself, as the D-Bus transport passes all messages through; on s2energy's `S2Connection`, which does them too, it would need an
//! entry after the handshake.
pub use s2energy;

mod frbc;
mod ombc;
mod pebc;

use chrono::{DateTime, Utc};
use s2energy::common::{
    Commodity, CommodityQuantity, ControlType, Duration, EnergyManagementRole, Handshake, Id, InstructionStatus, InstructionStatusUpdate,
    Message, PowerMeasurement, PowerValue, ReceptionStatus, ReceptionStatusValues, ResourceManagerDetails, Role, RoleType,
};

/// The power in W that a meter's idle reading stays below
const IDLE: f64 = 100.0;

/// What the CEM can steer: the charging power in W over all phases, from the least to the most.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Offer {
    OnePhase((f64, f64)),
    ThreePhases((f64, f64)),
    /// An AC EVSE that switches phases: the power on three phases; on one it is a third of that.
    OneOrThreePhases((f64, f64)),
}

impl Offer {
    /// The phases the EVSE charges on, each with its power range
    fn modes(self) -> Vec<(u8, (f64, f64))> {
        match self {
            Offer::OnePhase(power) => vec![(1, power)],
            Offer::ThreePhases(power) => vec![(3, power)],
            Offer::OneOrThreePhases((min, max)) => {
                vec![(1, (min / 3.0, max / 3.0)), (3, (min, max))]
            }
        }
    }
}

/// The quantity for the power over all phases, on one phase or three
fn quantity(phases: u8) -> CommodityQuantity {
    match phases {
        1 => CommodityQuantity::ElectricPowerL1,
        _ => CommodityQuantity::ElectricPower3PhaseSymmetric,
    }
}

/// The car's battery for FRBC: the energy charged in the session in kWh and, where the car tells, its state of charge in %, capacity in kWh
/// and goal.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Storage {
    pub charged: f64,
    pub soc: Option<f64>,
    pub capacity: Option<f64>,
    pub goal: Option<Goal>,
}

/// The energy the car still needs by its departure, in kWh.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Goal {
    pub needed: f64,
    pub departure: DateTime<Utc>,
}

/// What the RM tells the CEM about the EVSE.
#[derive(Clone, Debug, Default)]
pub struct Details {
    pub name: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub serial_number: Option<String>,
    pub firmware_version: Option<String>,
}

pub struct ResourceManager {
    details: Details,
    resource_id: Id,
    /// None: OMBC isn't offered, such as while the user controls the EVSE
    offer: Option<Offer>,
    /// The last power measured, in W
    power: f64,
    /// The phases that carry it, of L1 to L3 those at IDLE or more; None where the meter has no phases, or none carries power
    measured_phases: Option<u8>,
    /// OMBC's, and the mode machine of FRBC's actuator
    ombc: ombc::Ombc,
    pebc: pebc::Pebc,
    frbc: frbc::Frbc,
    /// The CEM's, from connect to disconnect
    session: Option<Session>,
    /// The connection was lost while the CEM steered: the EVSE stays in standby until a CEM steers again or OMBC is withdrawn, rather than
    /// charging at full power.
    orphaned: bool,
}

#[derive(Default)]
struct Session {
    /// The handshake is done, and the CEM knows the control types on offer.
    details_sent: bool,
    control: Option<ControlType>,
}

impl ResourceManager {
    pub fn new(details: Details) -> Self {
        ResourceManager {
            details,
            resource_id: Id::generate(),
            offer: None,
            power: 0.0,
            measured_phases: None,
            ombc: ombc::Ombc::new(),
            pebc: pebc::Pebc::new(),
            frbc: frbc::Frbc::new(),
            session: None,
            orphaned: false,
        }
    }

    /// Tells the RM what the EVSE is, such as once it is known; a CEM gets the details again.
    pub fn set_details(&mut self, details: Details) -> Vec<Message> {
        self.details = details;
        let sent = self.session.as_ref().is_some_and(|s| s.details_sent);
        sent.then(|| self.details()).into_iter().collect()
    }

    /// A CEM connected: the RM's handshake.
    pub fn connect(&mut self) -> Vec<Message> {
        self.session = Some(Session::default());
        vec![Message::Handshake(Handshake {
            message_id: Id::generate(),
            role: EnergyManagementRole::Rm,
            supported_protocol_versions: vec![s2energy::s2_schema_version().to_string()],
        })]
    }

    /// The CEM disconnected, which frees the EVSE of it.
    pub fn disconnect(&mut self) {
        self.orphaned = false;
        self.end();
    }

    /// The connection to the CEM was lost, such as by a missed keep-alive.
    pub fn lose(&mut self) {
        self.orphaned |= self.steering();
        self.end();
    }

    /// Whether the limit is held at 0 W, as the connection was lost while the CEM steered
    pub fn held(&self) -> bool {
        self.orphaned
    }

    fn end(&mut self) {
        self.ombc.clear();
        self.pebc.clear();
        self.session = None;
    }

    /// The power limit in W while the CEM steers the EVSE, or 0 while held; None where no CEM steers, or outside a power envelope.
    pub fn limit(&self, now: DateTime<Utc>) -> Option<f64> {
        match self.control() {
            _ if self.modes_active() => Some(self.ombc.power()),
            Some(ControlType::PowerEnvelopeBasedControl) => self.pebc.limit(now),
            _ => self.orphaned.then_some(0.0),
        }
    }

    /// The phases of the charging mode the CEM steers in, where it can choose them, as on an AC EVSE that switches phases; None otherwise.
    pub fn phases(&self) -> Option<u8> {
        self.ombc.phases().filter(|_| self.modes_active())
    }

    /// Whether a CEM steers the EVSE, with OMBC, PEBC or FRBC
    pub fn steering(&self) -> bool {
        self.modes_active() || self.pebc_active()
    }

    fn control(&self) -> Option<&ControlType> {
        self.session.as_ref().and_then(|s| s.control.as_ref())
    }

    /// Whether the CEM steers with the modes, by OMBC or FRBC
    fn modes_active(&self) -> bool {
        matches!(
            self.control(),
            Some(ControlType::OperationModeBasedControl | ControlType::FillRateBasedControl)
        )
    }

    fn frbc_active(&self) -> bool {
        self.control() == Some(&ControlType::FillRateBasedControl)
    }

    fn pebc_active(&self) -> bool {
        self.control() == Some(&ControlType::PowerEnvelopeBasedControl)
    }

    /// Sets what the CEM can steer; None stops offering OMBC and PEBC. The CEM learns the change.
    pub fn set_offer(&mut self, offer: Option<Offer>, now: DateTime<Utc>) -> Vec<Message> {
        if offer == self.offer {
            return Vec::new();
        }
        let types = self.control_types();
        self.offer = offer;
        self.orphaned &= offer.is_some();
        let aborted = offer.map(|o| self.ombc.offer(o)).unwrap_or_default();
        let constraints_changed = offer.is_some_and(|o| self.pebc.offer(o));
        let mut out: Vec<Message> = (aborted.into_iter())
            .map(|id| instruction_status(id, InstructionStatus::Aborted, now))
            .collect();
        if !self.session.as_ref().is_some_and(|s| s.details_sent) {
            return out;
        }
        out.extend(self.retype(types, now));
        if self.modes_active() || constraints_changed {
            out.extend(self.description(now));
        }
        out
    }

    /// The EVSE's power in W, positive for charging, by commodity quantity; sent to the CEM once it selected a control type.
    pub fn measured(&mut self, values: Vec<PowerValue>, now: DateTime<Utc>) -> Vec<Message> {
        self.power = values.iter().map(|v| v.value).sum();
        let per_phase = |v: &&PowerValue| v.commodity_quantity != CommodityQuantity::ElectricPower3PhaseSymmetric && v.value >= IDLE;
        self.measured_phases = match values.iter().filter(per_phase).count() {
            0 => None,
            1 => Some(1),
            _ => Some(3),
        };
        if self.session.as_ref().is_none_or(|s| s.control.is_none()) {
            return Vec::new();
        }
        vec![Message::PowerMeasurement(PowerMeasurement {
            measurement_timestamp: now,
            message_id: Id::generate(),
            values,
        })]
    }

    /// The EVSE took the limit (`ok`), or couldn't, such as when it refused it or is offline: SUCCEEDED or ABORTED for the OMBC and FRBC
    /// instructions executed since the last call, so that the CEM doesn't rely on a limit the EVSE doesn't apply. The limit that went out is
    /// the latest, so it settles them all. The CEMs on a GX go by the OMBC or FRBC status alone, so it changes only once the EVSE took the
    /// limit.
    pub fn executed(&mut self, ok: bool, now: DateTime<Utc>) -> Vec<Message> {
        let status = if ok {
            InstructionStatus::Succeeded
        } else {
            InstructionStatus::Aborted
        };
        let (executed, changed) = self.ombc.executed(ok);
        let mut out = if changed && self.modes_active() {
            self.mode_status(now)
        } else {
            Vec::new()
        };
        out.extend(executed.into_iter().map(|id| instruction_status(id, status, now)));
        out
    }

    /// Executes the scheduled instructions that are due; call it every second or so.
    pub fn tick(&mut self, now: DateTime<Utc>) -> Vec<Message> {
        if self.pebc_active() {
            let done = self.pebc.due(now);
            let status = |(id, status)| instruction_status(id, status, now);
            return done.into_iter().map(status).collect();
        }
        if !self.modes_active() {
            return Vec::new();
        }
        let done = self.ombc.due(now);
        done.into_iter().map(|(id, status)| instruction_status(id, status, now)).collect()
    }

    /// Tells the RM about the car's battery; the CEM learns when FRBC comes or goes with the car's goal, and of a change while it steers
    /// with FRBC.
    pub fn set_storage(&mut self, storage: Storage, now: DateTime<Utc>) -> Vec<Message> {
        let types = self.control_types();
        let changed = self.frbc.store(storage, now);
        let mut out = Vec::new();
        if self.session.as_ref().is_some_and(|s| s.details_sent) {
            out.extend(self.retype(types, now));
        }
        if !self.frbc_active() {
            return out;
        }
        if changed {
            out.extend(self.description(now));
        } else {
            out.extend(self.frbc.changed_status().map(Message::FrbcStorageStatus));
        }
        out
    }

    /// The details again where the control types on offer changed from `types`; the control ends where its type is no longer on offer.
    fn retype(&mut self, types: Vec<ControlType>, now: DateTime<Utc>) -> Vec<Message> {
        let offered = self.control_types();
        if offered == types {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.control().is_some_and(|c| !offered.contains(c)) {
            self.session.as_mut().unwrap().control = None;
            out = self.executed(false, now);
            self.ombc.clear();
            self.pebc.clear();
        }
        out.push(self.details());
        out
    }

    /// A message from the CEM: the reception status for it first, then any answers.
    pub fn receive(&mut self, message: Message, now: DateTime<Utc>) -> Vec<Message> {
        let Some(subject) = message.id() else {
            return Vec::new(); // A reception status, which needs nothing
        };
        if self.session.is_none() {
            return Vec::new();
        }
        let mut answers = Vec::new();
        let status = self.handle(message, now, &mut answers);
        let (status, diagnostic_label) = match status {
            Ok(()) => (ReceptionStatusValues::Ok, None),
            Err((status, label)) => (status, Some(label.to_string())),
        };
        let reception = Message::ReceptionStatus(ReceptionStatus {
            diagnostic_label,
            status,
            subject_message_id: subject,
        });
        std::iter::once(reception).chain(answers).collect()
    }

    fn handle(
        &mut self,
        message: Message,
        now: DateTime<Utc>,
        answers: &mut Vec<Message>,
    ) -> Result<(), (ReceptionStatusValues, &'static str)> {
        let invalid = |label| Err((ReceptionStatusValues::InvalidContent, label));
        match message {
            Message::Handshake(_) => Ok(()),
            Message::HandshakeResponse(response) => {
                if response.selected_protocol_version != s2energy::s2_schema_version().to_string() {
                    return invalid("unsupported S2 version");
                }
                self.session.as_mut().unwrap().details_sent = true;
                answers.push(self.details());
                Ok(())
            }
            Message::SelectControlType(select) => {
                if !self.control_types().contains(&select.control_type) {
                    return invalid("control type not on offer");
                }
                answers.extend(self.executed(false, now));
                match select.control_type {
                    ControlType::OperationModeBasedControl | ControlType::FillRateBasedControl => {
                        self.ombc.activate(self.power, self.measured_phases)
                    }
                    ControlType::PowerEnvelopeBasedControl => self.pebc.clear(),
                    _ => {}
                }
                self.session.as_mut().unwrap().control = Some(select.control_type);
                if self.steering() {
                    self.orphaned = false;
                    answers.extend(self.description(now));
                }
                Ok(())
            }
            Message::OmbcInstruction(instruction) => {
                if self.control() != Some(&ControlType::OperationModeBasedControl) {
                    return invalid("OMBC is not active");
                }
                self.instruct_modes(instruction, now, answers);
                Ok(())
            }
            Message::FrbcInstruction(instruction) => {
                if !self.frbc_active() {
                    return invalid("FRBC is not active");
                }
                let Some(instruction) = self.frbc.for_modes(instruction) else {
                    return invalid("unknown actuator");
                };
                self.instruct_modes(instruction, now, answers);
                Ok(())
            }
            Message::PebcInstruction(instruction) => {
                if !self.pebc_active() {
                    return invalid("PEBC is not active");
                }
                let statuses = self.pebc.instruct(instruction, now);
                answers.extend(statuses.into_iter().map(|(id, s)| instruction_status(id, s, now)));
                Ok(())
            }
            Message::RevokeObject(revoke) => {
                let id = &revoke.object_id;
                if self.ombc.revoke(id) || self.pebc.revoke(id) {
                    let revoked = InstructionStatus::Revoked;
                    answers.push(instruction_status(revoke.object_id, revoked, now));
                }
                Ok(())
            }
            _ => invalid("message not supported"),
        }
    }

    fn instruct_modes(&mut self, instruction: s2energy::ombc::Instruction, now: DateTime<Utc>, answers: &mut Vec<Message>) {
        let id = instruction.id.clone();
        let status = self.ombc.instruct(instruction, now);
        answers.push(instruction_status(id, status, now));
    }

    /// The mode that runs: OMBC's status, or FRBC's actuator status and the timers that run.
    fn mode_status(&self, now: DateTime<Utc>) -> Vec<Message> {
        let status = self.ombc.status();
        if !self.frbc_active() {
            return vec![Message::OmbcStatus(status)];
        }
        let timers = self.ombc.running(now).map(|t| self.frbc.timer_status(t));
        std::iter::once(Message::FrbcActuatorStatus(self.frbc.status(status)))
            .chain(timers.map(Message::FrbcTimerStatus))
            .collect()
    }

    /// NOT_CONTROLABLE, and OMBC, PEBC and FRBC where they are on offer; FRBC only while the car tells its goal.
    fn control_types(&self) -> Vec<ControlType> {
        let steered = [
            ControlType::OperationModeBasedControl,
            ControlType::PowerEnvelopeBasedControl,
            ControlType::FillRateBasedControl,
        ];
        let offered = |c: &ControlType| self.offer.is_some() && (*c != ControlType::FillRateBasedControl || self.frbc.has_goal());
        let steered = steered.into_iter().filter(offered);
        std::iter::once(ControlType::NotControlable).chain(steered).collect()
    }

    fn details(&self) -> Message {
        let d = self.details.clone();
        Message::ResourceManagerDetails(ResourceManagerDetails {
            available_control_types: self.control_types(),
            currency: None,
            firmware_version: d.firmware_version,
            instruction_processing_delay: Duration(1000),
            manufacturer: d.manufacturer,
            message_id: Id::generate(),
            model: d.model,
            name: d.name,
            provides_forecast: false,
            provides_power_measurement_types: vec![
                CommodityQuantity::ElectricPowerL1,
                CommodityQuantity::ElectricPowerL2,
                CommodityQuantity::ElectricPowerL3,
                CommodityQuantity::ElectricPower3PhaseSymmetric,
            ],
            resource_id: self.resource_id.clone(),
            roles: vec![Role {
                commodity: Commodity::Electricity,
                role: RoleType::EnergyConsumer,
            }],
            serial_number: d.serial_number,
        })
    }

    /// What the CEM steers in: OMBC's system description and status, PEBC's constraints, or FRBC's system description, statuses and the
    /// car's goal.
    fn description(&mut self, now: DateTime<Utc>) -> Vec<Message> {
        match self.control() {
            Some(ControlType::OperationModeBasedControl) => vec![
                Message::OmbcSystemDescription(self.ombc.description(now)),
                Message::OmbcStatus(self.ombc.status()),
            ],
            Some(ControlType::PowerEnvelopeBasedControl) => {
                vec![Message::PebcPowerConstraints(self.pebc.constraints(now))]
            }
            Some(ControlType::FillRateBasedControl) => {
                let modes = self.ombc.description(now);
                let mut out = vec![Message::FrbcSystemDescription(self.frbc.description(modes))];
                out.extend(self.mode_status(now));
                out.push(Message::FrbcStorageStatus(self.frbc.storage_status()));
                let targets = self.frbc.targets(now, self.ombc.max_power());
                out.extend(targets.into_iter().map(Message::FrbcFillLevelTargetProfile));
                out
            }
            _ => Vec::new(),
        }
    }
}

/// The EVSE's power for [`ResourceManager::measured`]: per phase where the meter has it, else the total, as on a DC EVSE; none without
/// either.
pub fn power_values(total: Option<f64>, phases: [Option<f64>; 3]) -> Vec<PowerValue> {
    use CommodityQuantity::*;
    let value = |(commodity_quantity, value): (CommodityQuantity, Option<f64>)| {
        Some(PowerValue {
            commodity_quantity,
            value: value?,
        })
    };
    let per_phase = [ElectricPowerL1, ElectricPowerL2, ElectricPowerL3].into_iter().zip(phases);
    let per_phase: Vec<PowerValue> = per_phase.filter_map(value).collect();
    if !per_phase.is_empty() {
        return per_phase;
    }
    value((ElectricPower3PhaseSymmetric, total)).into_iter().collect()
}

fn instruction_status(id: Id, status: InstructionStatus, now: DateTime<Utc>) -> Message {
    Message::InstructionStatusUpdate(InstructionStatusUpdate {
        instruction_id: id,
        message_id: Id::generate(),
        status_type: status,
        timestamp: now,
    })
}

/// A message in S2's JSON; for JSON that isn't one, the reception status to answer it with.
#[allow(clippy::result_large_err, reason = "Ok is as large: both are a Message")]
pub fn parse(json: &str) -> Result<Message, Message> {
    serde_json::from_str(json).map_err(|e| {
        let subject = serde_json::from_str::<serde_json::Value>(json)
            .ok()
            .and_then(|v| v.get("message_id")?.as_str()?.parse().ok());
        let (status, subject) = match subject {
            Some(id) => (ReceptionStatusValues::InvalidMessage, id),
            None => (ReceptionStatusValues::InvalidData, Id(Default::default())),
        };
        Message::ReceptionStatus(ReceptionStatus {
            diagnostic_label: Some(e.to_string()),
            status,
            subject_message_id: subject,
        })
    })
}

pub fn to_json(message: &Message) -> String {
    serde_json::to_string(message).expect("S2 messages serialize")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn power_is_per_phase_where_the_meter_has_it() {
        use CommodityQuantity::*;
        let quantities = |values: Vec<PowerValue>| -> Vec<(CommodityQuantity, f64)> {
            values.into_iter().map(|v| (v.commodity_quantity, v.value)).collect()
        };
        let per_phase = power_values(Some(7000.0), [Some(3500.0), Some(3500.0), None]);
        assert_eq!(quantities(per_phase), [(ElectricPowerL1, 3500.0), (ElectricPowerL2, 3500.0)]);
        let total = power_values(Some(7000.0), [None; 3]);
        assert_eq!(quantities(total), [(ElectricPower3PhaseSymmetric, 7000.0)]);
        assert!(power_values(None, [None; 3]).is_empty());
    }

    /// 6 to 32 A
    const ONE_PHASE: Offer = Offer::OnePhase((1380.0, 7360.0));

    fn now() -> DateTime<Utc> {
        "2026-12-13T01:00:00Z".parse().unwrap()
    }

    fn cem(message: Value) -> Message {
        let mut message = message;
        message["message_id"] = json!(Id::generate().to_string());
        serde_json::from_value(message).unwrap()
    }

    fn types(out: &[Message]) -> Vec<String> {
        let json = |m| serde_json::to_value(m).unwrap()["message_type"].clone();
        out.iter().map(|m| json(m).as_str().unwrap().to_string()).collect()
    }

    /// Through the handshake to `control`; the system description, where OMBC.
    fn connected(control: &str, power: f64) -> (ResourceManager, Option<s2energy::ombc::SystemDescription>) {
        connected_with(ONE_PHASE, control, power)
    }

    fn connected_with(offer: Offer, control: &str, power: f64) -> (ResourceManager, Option<s2energy::ombc::SystemDescription>) {
        let mut rm = ResourceManager::new(Details::default());
        rm.set_offer(Some(offer), now());
        let power = PowerValue {
            commodity_quantity: CommodityQuantity::ElectricPower3PhaseSymmetric,
            value: power,
        };
        assert!(rm.measured(vec![power], now()).is_empty(), "no control type yet");
        assert_eq!(types(&rm.connect()), ["Handshake"]);
        let handshake = json!({"message_type": "Handshake", "role": "CEM",
            "supported_protocol_versions": ["0.0.2-beta"]});
        assert_eq!(types(&rm.receive(cem(handshake), now())), ["ReceptionStatus"]);
        let response = json!({"message_type": "HandshakeResponse",
            "selected_protocol_version": "0.0.2-beta"});
        let out = rm.receive(cem(response), now());
        assert_eq!(types(&out), ["ReceptionStatus", "ResourceManagerDetails"]);
        let select = json!({"message_type": "SelectControlType", "control_type": control});
        let out = rm.receive(cem(select), now());
        let description = out.iter().find_map(|m| match m {
            Message::OmbcSystemDescription(d) => Some(d.clone()),
            _ => None,
        });
        (rm, description)
    }

    fn instruction(mode: &Id, factor: f64, at: DateTime<Utc>) -> (Id, Message) {
        let id = Id::generate();
        let message = cem(json!({"message_type": "OMBC.Instruction", "id": id.to_string(),
            "execution_time": at, "operation_mode_id": mode.to_string(),
            "operation_mode_factor": factor, "abnormal_condition": false}));
        (id, message)
    }

    fn status_of(out: &[Message]) -> Vec<InstructionStatus> {
        let status = |m: &Message| match m {
            Message::InstructionStatusUpdate(u) => Some(u.status_type),
            _ => None,
        };
        out.iter().filter_map(status).collect()
    }

    #[test]
    fn details_known_later_go_again() {
        let mut rm = ResourceManager::new(Details::default());
        let acme = || Details {
            manufacturer: Some("ACME".into()),
            ..Details::default()
        };
        assert!(rm.set_details(acme()).is_empty(), "no CEM yet");
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let out = rm.set_details(acme());
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(types(&out), ["ResourceManagerDetails"]);
        assert_eq!(json["manufacturer"], "ACME");
    }

    #[test]
    fn ombc_starts_in_standby_and_charges() {
        let (mut rm, description) = connected("OPERATION_MODE_BASED_CONTROL", 0.0);
        let modes = description.unwrap().operation_modes;
        let (standby, charging) = (&modes[0].id, &modes[1].id);
        assert_eq!(rm.limit(now()), Some(0.0));
        let (_, message) = instruction(charging, 0.0, now());
        let out = rm.receive(message, now());
        assert_eq!(types(&out), ["ReceptionStatus", "InstructionStatusUpdate"]);
        assert_eq!(status_of(&out), [InstructionStatus::Started]);
        assert_eq!(rm.limit(now()), Some(1380.0), "6 A");
        let out = rm.executed(true, now());
        assert_eq!(
            types(&out),
            ["OMBC.Status", "InstructionStatusUpdate"],
            "the status once the EVSE took it"
        );
        assert!(matches!(&out[0], Message::OmbcStatus(s) if &s.active_operation_mode_id == charging));
        rm.receive(instruction(charging, 1.0, now()).1, now());
        assert_eq!(rm.limit(now()), Some(7360.0), "32 A");
        assert_eq!(
            types(&rm.executed(false, now())),
            ["InstructionStatusUpdate"],
            "no status where it didn't"
        );
        assert_eq!(types(&rm.executed(true, now())), ["OMBC.Status"], "where it took it later");
        let out = rm.receive(instruction(charging, 1.5, now()).1, now());
        assert_eq!(status_of(&out), [InstructionStatus::Rejected]);
        rm.receive(instruction(standby, 1.0, now()).1, now());
        assert_eq!(rm.limit(now()), Some(0.0));
    }

    #[test]
    fn ombc_takes_over_a_charging_car_at_its_power() {
        let (rm, _) = connected("OPERATION_MODE_BASED_CONTROL", 4370.0);
        assert_eq!(rm.limit(now()), Some(4370.0));
    }

    #[test]
    fn a_cem_switches_phases() {
        let switching = Offer::OneOrThreePhases((4140.0, 22080.0));
        let (mut rm, description) = connected_with(switching, "OPERATION_MODE_BASED_CONTROL", 10900.0);
        let modes = description.unwrap().operation_modes;
        let labels: Vec<_> = modes.iter().map(|m| m.diagnostic_label.as_deref()).collect();
        assert_eq!(labels, [Some("Standby"), Some("1 phase"), Some("3 phases")]);
        assert!((rm.limit(now()).unwrap() - 10900.0).abs() < 1e-9, "the car's power");
        assert_eq!(rm.phases(), Some(3));
        rm.receive(instruction(&modes[1].id, 0.5, now()).1, now());
        assert_eq!((rm.limit(now()), rm.phases()), (Some(4370.0), Some(1)), "19 A");
        rm.receive(instruction(&modes[0].id, 1.0, now()).1, now());
        assert_eq!((rm.limit(now()), rm.phases()), (Some(0.0), None));
    }

    #[test]
    fn no_limit_without_ombc() {
        let (mut rm, description) = connected("NOT_CONTROLABLE", 0.0);
        assert!(description.is_none());
        assert_eq!(rm.limit(now()), None);
        let power = PowerValue {
            commodity_quantity: CommodityQuantity::ElectricPowerL1,
            value: 1000.0,
        };
        assert_eq!(types(&rm.measured(vec![power], now())), ["PowerMeasurement"]);
    }

    #[test]
    fn rejects_unknown_modes() {
        let (mut rm, _) = connected("OPERATION_MODE_BASED_CONTROL", 0.0);
        let out = rm.receive(instruction(&Id::generate(), 1.0, now()).1, now());
        assert_eq!(status_of(&out), [InstructionStatus::Rejected]);
        assert_eq!(rm.limit(now()), Some(0.0));
    }

    #[test]
    fn executes_a_scheduled_instruction_when_it_is_due() {
        let (mut rm, description) = connected("OPERATION_MODE_BASED_CONTROL", 0.0);
        let charging = description.unwrap().operation_modes[1].id.clone();
        let later = now() + chrono::Duration::seconds(10);
        let (id, message) = instruction(&charging, 0.0, later);
        assert_eq!(status_of(&rm.receive(message, now())), [InstructionStatus::Accepted]);
        assert!(rm.tick(now()).is_empty());
        assert_eq!(rm.limit(now()), Some(0.0));
        let out = rm.tick(later);
        assert_eq!(types(&out), ["InstructionStatusUpdate"], "no status before the EVSE took it");
        assert_eq!(status_of(&out), [InstructionStatus::Started]);
        assert!(matches!(&out[0], Message::InstructionStatusUpdate(u) if u.instruction_id == id));
        assert_eq!(rm.limit(now()), Some(1380.0));
        let out = rm.executed(true, later);
        assert_eq!(types(&out), ["OMBC.Status", "InstructionStatusUpdate"]);
        assert_eq!(status_of(&out), [InstructionStatus::Succeeded]);
    }

    /// OMBC with two instructions executing, as before the EVSE answers
    fn executing() -> ResourceManager {
        let (mut rm, description) = connected("OPERATION_MODE_BASED_CONTROL", 0.0);
        let charging = &description.unwrap().operation_modes[1].id;
        for factor in [0.0, 1.0] {
            rm.receive(instruction(charging, factor, now()).1, now());
        }
        rm
    }

    /// The EVSE's answer settles the instructions executed before it, and the end of the control aborts them, so that none stays STARTED.
    #[test]
    fn executed_instructions_settle_once() {
        use InstructionStatus::{Aborted, Succeeded};
        fn select_pebc(rm: &mut ResourceManager) -> Vec<Message> {
            let select = json!({"message_type": "SelectControlType",
                "control_type": "POWER_ENVELOPE_BASED_CONTROL"});
            rm.receive(cem(select), now())
        }
        type Settle = fn(&mut ResourceManager) -> Vec<Message>;
        let cases: [(&str, Settle, _); 4] = [
            ("taken", |rm| rm.executed(true, now()), [Succeeded, Succeeded]),
            ("not taken", |rm| rm.executed(false, now()), [Aborted, Aborted]),
            ("OMBC withdrawn", |rm| rm.set_offer(None, now()), [Aborted, Aborted]),
            ("PEBC selected", select_pebc, [Aborted, Aborted]),
        ];
        for (case, settle, statuses) in cases {
            let mut rm = executing();
            assert_eq!(status_of(&settle(&mut rm)), statuses, "{case}");
            assert!(status_of(&rm.executed(true, now())).is_empty(), "{case}: settled once");
        }
        for end in [ResourceManager::disconnect, ResourceManager::lose] {
            let mut rm = executing();
            end(&mut rm);
            assert!(rm.executed(true, now()).is_empty(), "no CEM to tell");
        }
    }

    #[test]
    fn revokes_a_scheduled_instruction() {
        let (mut rm, description) = connected("OPERATION_MODE_BASED_CONTROL", 0.0);
        let charging = description.unwrap().operation_modes[1].id.clone();
        let later = now() + chrono::Duration::seconds(10);
        let (id, message) = instruction(&charging, 1.0, later);
        rm.receive(message, now());
        let revoke = cem(json!({"message_type": "RevokeObject", "object_id": id.to_string(),
            "object_type": "OMBC.Instruction"}));
        assert_eq!(status_of(&rm.receive(revoke, now())), [InstructionStatus::Revoked]);
        assert!(rm.tick(later).is_empty());
        assert_eq!(rm.limit(now()), Some(0.0));
    }

    #[test]
    fn a_new_offer_keeps_the_modes() {
        let (mut rm, description) = connected("OPERATION_MODE_BASED_CONTROL", 0.0);
        let charging = description.unwrap().operation_modes[1].id.clone();
        rm.receive(instruction(&charging, 0.0, now()).1, now());
        let offer = Offer::OnePhase((1380.0, 3680.0));
        let out = rm.set_offer(Some(offer), now());
        assert_eq!(types(&out), ["OMBC.SystemDescription", "OMBC.Status"]);
        let Message::OmbcSystemDescription(d) = &out[0] else {
            unreachable!()
        };
        assert_eq!(d.operation_modes[1].id, charging);
        assert_eq!(rm.limit(now()), Some(1380.0));
        rm.executed(false, now());
        let out = rm.set_offer(Some(Offer::OnePhase((1380.0, 7360.0))), now());
        assert!(
            matches!(&out[1], Message::OmbcStatus(s) if s.active_operation_mode_id != charging),
            "standby, as the EVSE refused"
        );
    }

    #[test]
    fn a_new_offer_aborts_instructions_for_modes_gone_and_keeps_the_power() {
        let switching = Offer::OneOrThreePhases((4140.0, 22080.0));
        let (mut rm, description) = connected_with(switching, "OPERATION_MODE_BASED_CONTROL", 4370.0);
        let one_phase = &description.unwrap().operation_modes[1];
        let later = now() + chrono::Duration::seconds(10);
        let (id, message) = instruction(&one_phase.id, 1.0, later);
        rm.receive(message, now());
        let out = rm.set_offer(Some(Offer::ThreePhases((4140.0, 11040.0))), now());
        assert!(matches!(&out[0], Message::InstructionStatusUpdate(u)
            if u.instruction_id == id && u.status_type == InstructionStatus::Aborted));
        assert_eq!(types(&out[1..]), ["OMBC.SystemDescription", "OMBC.Status"]);
        assert!((rm.limit(now()).unwrap() - 4370.0).abs() < 1e-9);
        assert!(rm.tick(later).is_empty());
    }

    #[test]
    fn ombc_is_offered_again_after_a_withdrawal() {
        let (mut rm, _) = connected("OPERATION_MODE_BASED_CONTROL", 0.0);
        rm.set_offer(None, now());
        let out = rm.set_offer(Some(ONE_PHASE), now());
        let Message::ResourceManagerDetails(d) = &out[0] else {
            unreachable!()
        };
        assert!(d.available_control_types.contains(&ControlType::OperationModeBasedControl));
        let select = json!({"message_type": "SelectControlType",
            "control_type": "OPERATION_MODE_BASED_CONTROL"});
        let out = rm.receive(cem(select), now());
        assert_eq!(types(&out), ["ReceptionStatus", "OMBC.SystemDescription", "OMBC.Status"]);
        assert_eq!(rm.limit(now()), Some(0.0));
    }

    #[test]
    fn withdrawing_ombc_ends_the_control() {
        let (mut rm, _) = connected("OPERATION_MODE_BASED_CONTROL", 0.0);
        let out = rm.set_offer(None, now());
        let Message::ResourceManagerDetails(d) = &out[0] else {
            unreachable!()
        };
        assert_eq!(d.available_control_types, [ControlType::NotControlable]);
        assert_eq!(rm.limit(now()), None);
        assert!(!rm.steering());
    }

    #[test]
    fn a_cem_that_leaves_frees_the_evse() {
        let (mut rm, _) = connected("OPERATION_MODE_BASED_CONTROL", 4370.0);
        rm.disconnect();
        assert_eq!(rm.limit(now()), None);
    }

    #[test]
    fn a_lost_cem_leaves_the_evse_in_standby_until_ombc_is_withdrawn() {
        let (mut rm, _) = connected("OPERATION_MODE_BASED_CONTROL", 4370.0);
        rm.lose();
        assert!(rm.held());
        assert_eq!(rm.limit(now()), Some(0.0));
        rm.set_offer(None, now());
        assert_eq!(rm.limit(now()), None);
    }

    /// Selects PEBC; the power constraints.
    fn pebc(rm: &mut ResourceManager) -> s2energy::pebc::PowerConstraints {
        let select = json!({"message_type": "SelectControlType",
            "control_type": "POWER_ENVELOPE_BASED_CONTROL"});
        let out = rm.receive(cem(select), now());
        match &out[..] {
            [Message::ReceptionStatus(_), Message::PebcPowerConstraints(c)] => c.clone(),
            _ => panic!("{:?}", types(&out)),
        }
    }

    /// An instruction for ONE_PHASE with an envelope of 60 s elements, by upper limit; its id.
    fn envelope(constraints: &Id, uppers: &[f64], at: DateTime<Utc>) -> (Id, Message) {
        let elements: Vec<Value> = (uppers.iter())
            .map(|u| json!({"duration": 60_000, "lower_limit": 0.0, "upper_limit": u}))
            .collect();
        let id = Id::generate();
        let message = cem(json!({"message_type": "PEBC.Instruction", "id": id.to_string(),
            "execution_time": at, "abnormal_condition": false,
            "power_constraints_id": constraints.to_string(),
            "power_envelopes": [{"id": Id::generate().to_string(),
                "commodity_quantity": "ELECTRIC.POWER.L1",
                "power_envelope_elements": elements}]}));
        (id, message)
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        now() + chrono::Duration::seconds(seconds)
    }

    #[test]
    fn pebc_limits_the_power_by_the_envelope() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let c = pebc(&mut rm);
        let ranges: Vec<_> = (c.allowed_limit_ranges.iter())
            .map(|r| (r.range_boundary.start_of_range, r.range_boundary.end_of_range))
            .collect();
        assert_eq!(ranges, [(0.0, 0.0), (1380.0, 7360.0), (0.0, 0.0)], "upper, upper, lower");
        assert!(rm.steering());
        assert_eq!(rm.limit(now()), None, "no envelope yet");
        let (id, message) = envelope(&c.id, &[2000.0, 0.0], now());
        assert_eq!(status_of(&rm.receive(message, now())), [InstructionStatus::Started]);
        assert_eq!(rm.limit(at(30)), Some(2000.0));
        assert_eq!(rm.limit(at(90)), Some(0.0));
        let out = rm.tick(at(130));
        assert!(matches!(&out[..], [Message::InstructionStatusUpdate(u)]
            if u.instruction_id == id && u.status_type == InstructionStatus::Succeeded));
        assert_eq!(rm.limit(at(130)), None, "after the envelope");
    }

    #[test]
    fn pebc_starts_an_envelope_of_the_past_now() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let c = pebc(&mut rm);
        rm.receive(envelope(&c.id, &[2000.0], at(-3600)).1, now());
        assert_eq!(rm.limit(at(30)), Some(2000.0));
    }

    #[test]
    fn pebc_rejects_envelopes_out_of_its_constraints() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let c = pebc(&mut rm);
        for uppers in [[8000.0], [1000.0]] {
            let out = rm.receive(envelope(&c.id, &uppers, now()).1, now());
            assert_eq!(status_of(&out), [InstructionStatus::Rejected], "{uppers:?}");
        }
        let out = rm.receive(envelope(&Id::generate(), &[2000.0], now()).1, now());
        assert_eq!(status_of(&out), [InstructionStatus::Rejected], "other constraints");
    }

    #[test]
    fn new_pebc_constraints_clamp_the_running_envelope() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let c = pebc(&mut rm);
        rm.receive(envelope(&c.id, &[7000.0], now()).1, now());
        let offer = Offer::OnePhase((1380.0, 3680.0));
        let out = rm.set_offer(Some(offer), now());
        let [Message::PebcPowerConstraints(new)] = &out[..] else {
            panic!("{:?}", types(&out))
        };
        assert_ne!(new.id, c.id);
        assert_eq!(rm.limit(now()), Some(3680.0));
        let out = rm.receive(envelope(&c.id, &[2000.0], now()).1, now());
        assert_eq!(status_of(&out), [InstructionStatus::Rejected], "old constraints");
    }

    #[test]
    fn pebc_revokes_the_running_envelope() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let c = pebc(&mut rm);
        let (id, message) = envelope(&c.id, &[2000.0], now());
        rm.receive(message, now());
        let revoke = cem(json!({"message_type": "RevokeObject", "object_id": id.to_string(),
            "object_type": "PEBC.Instruction"}));
        assert_eq!(status_of(&rm.receive(revoke, now())), [InstructionStatus::Revoked]);
        assert_eq!(rm.limit(now()), None);
    }

    #[test]
    fn pebc_runs_a_scheduled_envelope_when_it_is_due() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let c = pebc(&mut rm);
        let out = rm.receive(envelope(&c.id, &[2000.0], at(10)).1, now());
        assert_eq!(status_of(&out), [InstructionStatus::Accepted]);
        assert_eq!(rm.limit(now()), None);
        assert_eq!(status_of(&rm.tick(at(10))), [InstructionStatus::Started]);
        assert_eq!(rm.limit(at(10)), Some(2000.0));
        rm.lose();
        assert_eq!(rm.limit(at(10)), Some(0.0), "held");
    }

    #[test]
    fn pebc_reports_the_envelope_it_replaces() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let c = pebc(&mut rm);
        rm.receive(envelope(&c.id, &[2000.0], now()).1, now());
        let out = rm.receive(envelope(&c.id, &[3000.0], now()).1, now());
        let succeeded = InstructionStatus::Succeeded;
        assert_eq!(status_of(&out), [succeeded, InstructionStatus::Started]);
        assert_eq!(rm.limit(now()), Some(3000.0));
    }

    const BATTERY: Storage = Storage {
        charged: 2.0,
        soc: None,
        capacity: Some(60.0),
        goal: None,
    };

    /// BATTERY with the car still needing `needed` kWh by `departure`
    fn goal(needed: f64, departure: DateTime<Utc>) -> Storage {
        Storage {
            goal: Some(Goal { needed, departure }),
            ..BATTERY
        }
    }

    /// Selects FRBC for BATTERY with 10 kWh needed in 2 h; its messages.
    fn frbc(rm: &mut ResourceManager) -> Vec<Message> {
        let out = rm.set_storage(goal(10.0, at(7200)), now());
        assert_eq!(types(&out), ["ResourceManagerDetails"], "FRBC on offer");
        let select = json!({"message_type": "SelectControlType",
            "control_type": "FILL_RATE_BASED_CONTROL"});
        rm.receive(cem(select), now())
    }

    fn frbc_instruction(actuator: &Id, mode: &Id, factor: f64, at: DateTime<Utc>) -> Message {
        cem(json!({"message_type": "FRBC.Instruction", "id": Id::generate().to_string(),
            "actuator_id": actuator.to_string(), "operation_mode": mode.to_string(),
            "operation_mode_factor": factor, "execution_time": at, "abnormal_condition": false}))
    }

    fn targets(out: &[Message]) -> Vec<Vec<(u64, f64)>> {
        let ranges = |t: &s2energy::frbc::FillLevelTargetProfile| {
            (t.elements.iter())
                .map(|e| (e.duration.0 / 60_000, e.fill_level_range.start_of_range))
                .collect()
        };
        let target = |m: &Message| match m {
            Message::FrbcFillLevelTargetProfile(t) => Some(ranges(t)),
            _ => None,
        };
        out.iter().filter_map(target).collect()
    }

    #[test]
    fn frbc_steers_with_the_modes_and_a_storage() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let out = frbc(&mut rm);
        let [
            _,
            Message::FrbcSystemDescription(d),
            Message::FrbcActuatorStatus(_),
            Message::FrbcStorageStatus(s),
            Message::FrbcFillLevelTargetProfile(_),
        ] = &out[..]
        else {
            panic!("{:?}", types(&out))
        };
        assert_eq!(s.present_fill_level, 2.0);
        assert_eq!(d.storage.fill_level_range.end_of_range, 60.0, "the capacity");
        assert_eq!(targets(&out), [[(120, 0.0), (15, 12.0)]]);
        let actuator = &d.actuators[0];
        assert_eq!(actuator.operation_modes.len(), 2, "standby, charging");
        let charging = &actuator.operation_modes[1];
        let rate = &charging.elements[0].fill_rate;
        assert_eq!((rate.start_of_range, rate.end_of_range), (1380.0 / 3.6e6, 7360.0 / 3.6e6));
        let out = rm.receive(frbc_instruction(&actuator.id, &charging.id, 0.0, now()), now());
        assert_eq!(status_of(&out), [InstructionStatus::Started]);
        let out = rm.executed(true, now());
        assert_eq!(
            types(&out)[..3],
            ["FRBC.ActuatorStatus", "FRBC.TimerStatus", "FRBC.TimerStatus"],
            "Off and Step hysteresis"
        );
        let Message::FrbcActuatorStatus(a) = &out[0] else { unreachable!() };
        assert_eq!(a.active_operation_mode_id, charging.id);
        assert_eq!(rm.limit(now()), Some(1380.0));
        assert!(rm.steering());
    }

    #[test]
    fn frbc_follows_a_plan_in_15_minute_steps() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let out = frbc(&mut rm);
        let Message::FrbcSystemDescription(d) = &out[1] else {
            unreachable!()
        };
        let actuator = &d.actuators[0];
        let n = actuator.operation_modes.len();
        assert_eq!(actuator.transitions.len(), n * (n - 1), "every mode to every other");
        let mode = |i: usize| &actuator.operation_modes[i].id;
        let plan = [(0, 1, 1.0), (900, 1, 0.0), (1800, 0, 1.0)]; // 32 A, 6 A, Standby
        for (t, m, factor) in plan {
            let out = rm.receive(frbc_instruction(&actuator.id, mode(m), factor, at(t)), now());
            let accepted = if t == 0 {
                InstructionStatus::Started
            } else {
                InstructionStatus::Accepted
            };
            assert_eq!(status_of(&out), [accepted]);
        }
        assert_eq!(rm.limit(now()), Some(7360.0));
        assert_eq!(status_of(&rm.tick(at(900))), [InstructionStatus::Started]);
        assert_eq!(rm.limit(at(900)), Some(1380.0));
        assert_eq!(status_of(&rm.tick(at(1800))), [InstructionStatus::Started]);
        assert_eq!(rm.limit(at(1800)), Some(0.0));
    }

    #[test]
    fn frbc_is_offered_only_while_the_car_tells_its_goal() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let offered = |out: &[Message]| match out {
            [Message::ResourceManagerDetails(d)] => d.available_control_types.contains(&ControlType::FillRateBasedControl),
            _ => panic!("{:?}", types(out)),
        };
        assert!(rm.set_storage(BATTERY, now()).is_empty());
        assert!(offered(&rm.set_storage(goal(10.0, at(7200)), now())));
        assert!(!offered(&rm.set_storage(BATTERY, now())));
        frbc(&mut rm);
        assert!(rm.steering());
        let out = rm.set_storage(goal(10.0, at(7200)), at(7200));
        assert!(!offered(&out), "the departure passed");
        assert!(!rm.steering());
    }

    #[test]
    fn frbc_withdraws_the_rest_of_an_earlier_goal() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        frbc(&mut rm);
        let out = rm.set_storage(goal(5.0, at(3600)), now());
        assert_eq!(
            targets(&out),
            [vec![(135, 0.0)], vec![(60, 0.0), (15, 7.0)]],
            "free over the 2 h 15 min of the last goal, then the new one"
        );
        let out = rm.set_storage(goal(10.0, at(7200)), now());
        assert_eq!(targets(&out), [[(120, 0.0), (15, 12.0)]], "a later one covers it");
    }

    #[test]
    fn frbc_asks_no_more_than_the_most_power_reaches() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        rm.set_storage(goal(50.0, at(3600)), now());
        let select = json!({"message_type": "SelectControlType",
            "control_type": "FILL_RATE_BASED_CONTROL"});
        let out = rm.receive(cem(select), now());
        let [target] = &targets(&out)[..] else {
            panic!("{:?}", types(&out))
        };
        assert_eq!(target[1].0, 15);
        let reach = 2.0 + 7.36 * 0.75; // all but the last 15 minutes
        assert!((target[1].1 - reach).abs() < 1e-9, "{target:?}");
    }

    #[test]
    fn frbc_rejects_another_actuator() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        let out = frbc(&mut rm);
        let Message::FrbcSystemDescription(d) = &out[1] else {
            unreachable!()
        };
        let mode = &d.actuators[0].operation_modes[1].id;
        let out = rm.receive(frbc_instruction(&Id::generate(), mode, 1.0, now()), now());
        let Message::ReceptionStatus(r) = &out[0] else { unreachable!() };
        assert_eq!(r.status, ReceptionStatusValues::InvalidContent);
        assert_eq!(rm.limit(now()), Some(0.0));
    }

    #[test]
    fn frbc_tells_the_fill_level_by_tenths() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        frbc(&mut rm);
        let charged = |charged, needed| Storage {
            charged,
            ..goal(needed, at(7200))
        };
        assert!(rm.set_storage(charged(2.05, 9.95), now()).is_empty());
        let out = rm.set_storage(charged(2.15, 9.85), now());
        let [Message::FrbcStorageStatus(s)] = &out[..] else {
            panic!("{:?}", types(&out))
        };
        assert_eq!(s.present_fill_level, 2.15);
    }

    #[test]
    fn frbc_fills_the_battery_where_the_car_tells_its_state_of_charge() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        frbc(&mut rm);
        let soc = Storage {
            soc: Some(50.0),
            ..goal(10.0, at(7200))
        };
        let out = rm.set_storage(soc, now());
        let [Message::FrbcSystemDescription(d), .., Message::FrbcStorageStatus(s), _] = &out[..] else {
            panic!("{:?}", types(&out))
        };
        assert_eq!(d.storage.fill_level_range.end_of_range, 60.0, "the capacity");
        assert_eq!(s.present_fill_level, 30.0);
        assert_eq!(targets(&out), [[(120, 0.0), (15, 40.0)]]);
    }

    #[test]
    fn frbc_keeps_the_goal_as_the_car_charges() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        frbc(&mut rm);
        let charged = |charged, needed| Storage {
            charged,
            ..goal(needed, at(7200))
        };
        let out = rm.set_storage(charged(5.0, 10.0), now());
        assert_eq!(types(&out), ["FRBC.StorageStatus"], "the goal stays at 12 kWh");
        let out = rm.set_storage(charged(5.0, 7.0), now());
        assert!(out.is_empty(), "told again: still 12 kWh");
        let out = rm.set_storage(charged(5.0, 10.0), now());
        assert_eq!(targets(&out), [[(120, 0.0), (15, 15.0)]], "told anew: 15 kWh");
    }

    #[test]
    fn a_departure_now_or_far_off_is_none() {
        for (case, departure) in [("now", now()), ("in 30 days", at(30 * 24 * 3600))] {
            let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
            assert!(rm.set_storage(goal(10.0, departure), now()).is_empty(), "{case}");
            assert!(rm.set_storage(goal(10.0, departure), at(1)).is_empty(), "{case}");
        }
    }

    /// S2's ranges are half-open: a target at the top of the range holds no fill level.
    #[test]
    fn frbc_targets_stay_below_the_top_of_the_range() {
        let cases = [
            ("full by soc", Some(95.0), Some(60.0), 10.0, 60.0, 59.0),
            ("no capacity", None, None, 150.0, 153.0, 152.0),
        ];
        for (case, soc, capacity, needed, end, start) in cases {
            let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
            let storage = Storage {
                soc,
                capacity,
                ..goal(needed, at(48 * 3600))
            };
            rm.set_storage(storage, now());
            let select = json!({"message_type": "SelectControlType",
                "control_type": "FILL_RATE_BASED_CONTROL"});
            let out = rm.receive(cem(select), now());
            let Message::FrbcSystemDescription(d) = &out[1] else {
                panic!("{case}: {:?}", types(&out))
            };
            assert_eq!(d.storage.fill_level_range.end_of_range, end, "{case}");
            assert_eq!(targets(&out)[0][1].1, start, "{case}");
        }
    }

    #[test]
    fn frbc_tells_a_new_goal_but_not_the_cars_estimates() {
        let (mut rm, _) = connected("NOT_CONTROLABLE", 0.0);
        frbc(&mut rm);
        assert!(rm.set_storage(goal(10.5, at(7200)), now()).is_empty());
        let out = rm.set_storage(goal(11.0, at(7200)), now());
        assert_eq!(targets(&out), [[(120, 0.0), (15, 13.0)]]);
    }

    #[test]
    fn refuses_another_s2_version() {
        let mut rm = ResourceManager::new(Details::default());
        rm.connect();
        let response = json!({"message_type": "HandshakeResponse",
            "selected_protocol_version": "1.0.0"});
        let out = rm.receive(cem(response), now());
        let Message::ReceptionStatus(r) = &out[0] else { unreachable!() };
        assert_eq!(r.status, ReceptionStatusValues::InvalidContent);
        assert_eq!(out.len(), 1, "no details");
    }

    #[test]
    fn answers_json_that_is_no_message() {
        for (json, expected) in [
            ("{", ReceptionStatusValues::InvalidData),
            (
                r#"{"message_type": "Nonsense", "message_id": "8cc5ea8c-4cba-4a8c-9a1e-2fc6b40a9f3e"}"#,
                ReceptionStatusValues::InvalidMessage,
            ),
        ] {
            let Err(Message::ReceptionStatus(r)) = parse(json) else {
                panic!("{json}")
            };
            assert_eq!(r.status, expected, "{json}");
        }
    }
}
