//! Power Envelope Based Control: the CEM sets an upper limit on the EVSE's power over time: 0 W,
//! which pauses charging, or from the least charging power to the most. The lower limit is 0 W,
//! as the EVSE can't promise to draw power: that is up to the car.

use crate::{Offer, quantity};
use chrono::{DateTime, TimeDelta, Utc};
use s2energy::common::{CommodityQuantity, Id, InstructionStatus, NumberRange};
use s2energy::pebc::{
    AllowedLimitRange, Instruction, PowerConstraints, PowerEnvelopeConsequenceType, PowerEnvelopeElement, PowerEnvelopeLimitType,
};

pub(crate) struct Pebc {
    constraints: Id,
    /// The power over all phases
    quantity: CommodityQuantity,
    /// The least and the most charging power in W
    range: (f64, f64),
    /// The instruction whose envelope runs
    running: Option<Instruction>,
    /// Accepted instructions that wait for their execution time
    scheduled: Vec<Instruction>,
}

impl Pebc {
    pub fn new() -> Self {
        Pebc {
            constraints: Id::generate(),
            quantity: CommodityQuantity::ElectricPowerL1,
            range: (0.0, 0.0),
            running: None,
            scheduled: Vec::new(),
        }
    }

    /// Takes the power on offer, on three phases where the EVSE switches phases, as the EVSE
    /// then picks the phases itself; whether the constraints changed.
    pub fn offer(&mut self, offer: Offer) -> bool {
        let (phases, range) = *offer.modes().last().unwrap();
        let quantity = quantity(phases);
        let changed = range != self.range || quantity != self.quantity;
        if changed {
            (self.range, self.quantity) = (range, quantity);
            self.constraints = Id::generate();
        }
        changed
    }

    /// Drops the envelopes, as the control starts or ends.
    pub fn clear(&mut self) {
        self.running = None;
        self.scheduled.clear();
    }

    pub fn constraints(&self, now: DateTime<Utc>) -> PowerConstraints {
        let quantity = self.quantity;
        let range = |limit_type, (start, end)| AllowedLimitRange {
            abnormal_condition_only: false,
            commodity_quantity: quantity,
            limit_type,
            range_boundary: NumberRange {
                start_of_range: start,
                end_of_range: end,
            },
        };
        PowerConstraints {
            allowed_limit_ranges: vec![
                range(PowerEnvelopeLimitType::UpperLimit, (0.0, 0.0)),
                range(PowerEnvelopeLimitType::UpperLimit, self.range),
                range(PowerEnvelopeLimitType::LowerLimit, (0.0, 0.0)),
            ],
            consequence_type: PowerEnvelopeConsequenceType::Defer,
            id: self.constraints.clone(),
            message_id: Id::generate(),
            valid_from: now,
            valid_until: None,
        }
    }

    /// The upper limit in W of the envelope that runs, at most the most on offer; None outside
    /// one.
    pub fn limit(&self, now: DateTime<Utc>) -> Option<f64> {
        let e = element(self.running.as_ref()?, now)?;
        Some(e.upper_limit.min(self.range.1))
    }

    /// Runs the instruction's envelope from now, or keeps it for its execution time; the ids and
    /// statuses to report. Rejected unless it holds one envelope, for the current constraints and
    /// within them.
    pub fn instruct(&mut self, mut instruction: Instruction, now: DateTime<Utc>) -> Vec<(Id, InstructionStatus)> {
        let (min, max) = self.range;
        let fits = |e: &PowerEnvelopeElement| e.lower_limit <= 0.0 && (e.upper_limit == 0.0 || (min..=max).contains(&e.upper_limit));
        let valid = instruction.power_constraints_id == self.constraints
            && matches!(&instruction.power_envelopes[..], [envelope]
                if envelope.commodity_quantity == self.quantity
                    && envelope.power_envelope_elements.iter().all(fits))
            && !self.scheduled.iter().any(|s| s.id == instruction.id);
        let id = instruction.id.clone();
        if !valid {
            return vec![(id, InstructionStatus::Rejected)];
        }
        if instruction.execution_time > now {
            self.scheduled.push(instruction);
            return vec![(id, InstructionStatus::Accepted)];
        }
        instruction.execution_time = now;
        let replaced = self.running.replace(instruction);
        let replaced = replaced.map(|i| (i.id, InstructionStatus::Succeeded));
        replaced.into_iter().chain([(id, InstructionStatus::Started)]).collect()
    }

    /// Starts the scheduled envelopes that are due, the last one winning, and ends the running
    /// one where it is over; the ids and statuses to report.
    pub fn due(&mut self, now: DateTime<Utc>) -> Vec<(Id, InstructionStatus)> {
        let (mut due, waiting): (Vec<_>, _) = std::mem::take(&mut self.scheduled)
            .into_iter()
            .partition(|i| i.execution_time <= now);
        self.scheduled = waiting;
        due.sort_by_key(|i| i.execution_time);
        let mut out = Vec::new();
        if let Some(next) = due.pop() {
            let replaced = self.running.replace(next).into_iter().chain(due);
            out.extend(replaced.map(|i| (i.id, InstructionStatus::Succeeded)));
            let started = self.running.as_ref().unwrap().id.clone();
            out.push((started, InstructionStatus::Started));
        }
        let ended = self.running.take_if(|i| element(i, now).is_none());
        out.extend(ended.map(|i| (i.id, InstructionStatus::Succeeded)));
        out
    }

    /// Drops an instruction, also its running envelope; false where none has the id.
    pub fn revoke(&mut self, id: &Id) -> bool {
        let before = self.scheduled.len();
        self.scheduled.retain(|i| &i.id != id);
        let running = self.running.take_if(|i| &i.id == id);
        running.is_some() || self.scheduled.len() < before
    }
}

/// The envelope's element at `now`; None after its end.
fn element(i: &Instruction, now: DateTime<Utc>) -> Option<&PowerEnvelopeElement> {
    let mut end = i.execution_time;
    i.power_envelopes[0].power_envelope_elements.iter().find(|e| {
        end += TimeDelta::milliseconds(*e.duration as i64);
        now < end
    })
}
