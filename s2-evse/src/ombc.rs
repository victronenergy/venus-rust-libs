//! Operation Mode Based Control: a standby mode, and a charging mode per phase count: on one phase, on three, or both for an AC EVSE that
//! switches phases. Each charging mode has a power range, in which the instruction's factor picks the power. The transitions and timers are
//! those of the EV Charging Station in dbus-mqtt-integrations, but every mode leads to every other.

use crate::{IDLE, Offer, quantity};
use chrono::{DateTime, TimeDelta, Utc};
use s2energy::common::{Duration, Id, InstructionStatus, PowerRange, Timer, Transition};
use s2energy::ombc::{Instruction, OperationMode, Status, SystemDescription};
use std::collections::HashMap;

const STANDBY: &str = "Standby";
const ONE_PHASE: &str = "1 phase";
const THREE_PHASES: &str = "3 phases";
/// A pause before charging again
const ON: &str = "On hysteresis";
/// The least time to charge
const OFF: &str = "Off hysteresis";
/// The least time in a charging mode before standby
const STEP: &str = "Step hysteresis";
/// The least time on three phases before one
const TO_ONE: &str = "Phase switch hysteresis 3->1";
/// The least time on one phase before three
const TO_THREE: &str = "Phase switch hysteresis 1->3";
/// In s
const TIMERS: [(&str, u64); 5] = [(ON, 30), (OFF, 300), (STEP, 15), (TO_ONE, 15), (TO_THREE, 25)];

pub(crate) struct Ombc {
    /// By label, so that a mode or timer keeps its id in a new system description
    ids: HashMap<&'static str, Id>,
    /// The charging modes: their phases, and their power range in W over all phases
    modes: Vec<(u8, (f64, f64))>,
    /// The phases of the charging mode; None in standby
    mode: Option<u8>,
    /// Where the power lies in the charging mode's range: 0 at its start, 1 at its end
    factor: f64,
    /// The mode and factor that the EVSE took last, which the status reports
    taken: (Option<u8>, f64),
    /// Accepted instructions that wait for their execution time
    scheduled: Vec<Instruction>,
    /// Executed instructions whose limit the EVSE hasn't taken yet
    executing: Vec<Id>,
    /// The timers that changes of mode started, with their end
    timers: Vec<(Id, DateTime<Utc>)>,
}

impl Ombc {
    pub fn new() -> Self {
        let labels = TIMERS.iter().map(|(label, _)| *label);
        let labels = labels.chain([STANDBY, ONE_PHASE, THREE_PHASES]);
        Ombc {
            ids: labels.map(|l| (l, Id::generate())).collect(),
            modes: Vec::new(),
            mode: None,
            factor: 1.0,
            taken: (None, 1.0),
            scheduled: Vec::new(),
            executing: Vec::new(),
            timers: Vec::new(),
        }
    }

    /// Makes the charging modes for the offer, and keeps the mode and the power as near as they allow, also those the EVSE took. The
    /// scheduled instructions for a mode that is gone are dropped; their ids.
    pub fn offer(&mut self, offer: Offer) -> Vec<Id> {
        let powers = [(self.mode, self.factor), self.taken].map(|run| (run, self.power_of(run)));
        self.modes = offer.modes();
        [(self.mode, self.factor), self.taken] = powers.map(|(run, power)| self.refit(run, power));
        let (kept, dropped) = std::mem::take(&mut self.scheduled)
            .into_iter()
            .partition(|i| self.mode_of(&i.operation_mode_id).is_some());
        self.scheduled = kept;
        dropped.into_iter().map(|i: Instruction| i.id).collect()
    }

    /// Starts in the mode that runs `power` on `phases`, so that a charging car isn't stopped first; in standby below half the least
    /// charging power, and at a meter's idle reading.
    pub fn activate(&mut self, power: f64, phases: Option<u8>) {
        self.clear();
        self.timers.clear();
        let least = (self.modes.iter()).map(|(_, (start, _))| *start).fold(f64::INFINITY, f64::min);
        let mode = self.nearest(power, phases).filter(|_| power > (least / 2.0).max(IDLE));
        self.run(mode, power);
        self.taken = (self.mode, self.factor);
    }

    /// Drops the scheduled and the executing instructions, as the control ends.
    pub fn clear(&mut self) {
        self.scheduled.clear();
        self.executing.clear();
    }

    pub fn power(&self) -> f64 {
        self.power_of((self.mode, self.factor))
    }

    fn power_of(&self, (mode, factor): (Option<u8>, f64)) -> f64 {
        self.range(mode).map_or(0.0, |(start, end)| start + factor * (end - start))
    }

    /// The phases of the charging mode; None in standby and where the offer has one mode
    pub fn phases(&self) -> Option<u8> {
        self.mode.filter(|_| self.modes.len() > 1)
    }

    /// The most power on offer, in W
    pub fn max_power(&self) -> f64 {
        self.modes.iter().map(|(_, (_, end))| *end).fold(0.0, f64::max)
    }

    /// The timers that run, with their end
    pub fn running(&self, now: DateTime<Utc>) -> impl Iterator<Item = &(Id, DateTime<Utc>)> {
        self.timers.iter().filter(move |(_, end)| *end > now)
    }

    pub fn description(&self, now: DateTime<Utc>) -> SystemDescription {
        let mode = |phases: Option<u8>, (start, end): (f64, f64)| OperationMode {
            abnormal_condition_only: false,
            diagnostic_label: Some(label(phases).into()),
            id: self.ids[label(phases)].clone(),
            power_ranges: vec![PowerRange {
                // Standby, without phases of its own, takes those of the mode with the most phases
                commodity_quantity: quantity(phases.unwrap_or(self.modes.last().map_or(1, |m| m.0))),
                start_of_range: start,
                end_of_range: end,
            }],
            running_costs: None,
        };
        let ids = |labels: &[&str]| labels.iter().map(|l| self.ids[l].clone()).collect();
        let transition = |(from, to): (Option<u8>, Option<u8>)| {
            let (start, blocking) = timers(from, to);
            Transition {
                abnormal_condition_only: false,
                blocking_timers: ids(blocking),
                from: self.ids[label(from)].clone(),
                id: Id::generate(),
                start_timers: ids(start),
                to: self.ids[label(to)].clone(),
                transition_costs: None,
                transition_duration: None,
            }
        };
        let all = std::iter::once(None).chain(self.modes.iter().map(|(phases, _)| Some(*phases)));
        let pairs = all.clone().flat_map(|from| all.clone().map(move |to| (from, to)));
        SystemDescription {
            message_id: Id::generate(),
            operation_modes: std::iter::once(mode(None, (0.0, 0.0)))
                .chain(self.modes.iter().map(|&(phases, range)| mode(Some(phases), range)))
                .collect(),
            timers: TIMERS
                .iter()
                .map(|(label, s)| Timer {
                    diagnostic_label: Some(label.to_string()),
                    duration: Duration(s * 1000),
                    id: self.ids[label].clone(),
                })
                .collect(),
            transitions: pairs.filter(|(from, to)| from != to).map(transition).collect(),
            valid_from: now,
        }
    }

    pub fn status(&self) -> Status {
        let (mode, factor) = self.taken;
        Status {
            active_operation_mode_id: self.ids[label(mode)].clone(),
            message_id: Id::generate(),
            operation_mode_factor: factor,
            previous_operation_mode_id: None,
            transition_timestamp: None,
        }
    }

    /// Executes the instruction, or keeps it for its execution time. Rejected where its mode is unknown or its factor outside 0 to 1.
    pub fn instruct(&mut self, instruction: Instruction, now: DateTime<Utc>) -> InstructionStatus {
        let Some(mode) = self.mode_of(&instruction.operation_mode_id) else {
            return InstructionStatus::Rejected;
        };
        if !(0.0..=1.0).contains(&instruction.operation_mode_factor) {
            return InstructionStatus::Rejected;
        }
        if self.scheduled.iter().any(|s| s.id == instruction.id) {
            return InstructionStatus::Rejected;
        }
        if instruction.execution_time > now {
            self.scheduled.push(instruction);
            return InstructionStatus::Accepted;
        }
        self.go(mode, instruction.operation_mode_factor, now);
        self.executing.push(instruction.id);
        InstructionStatus::Started
    }

    /// Executes the scheduled instructions that are due; their ids and outcomes.
    pub fn due(&mut self, now: DateTime<Utc>) -> Vec<(Id, InstructionStatus)> {
        let (mut due, waiting): (Vec<_>, _) = std::mem::take(&mut self.scheduled)
            .into_iter()
            .partition(|i| i.execution_time <= now);
        self.scheduled = waiting;
        due.sort_by_key(|i| i.execution_time);
        due.into_iter()
            .map(|i| {
                let mode = self.mode_of(&i.operation_mode_id).expect("dropped once gone");
                self.go(mode, i.operation_mode_factor, now);
                self.executing.push(i.id.clone());
                (i.id, InstructionStatus::Started)
            })
            .collect()
    }

    /// Ends the executing instructions, as the EVSE took the limit of the mode that runs (`ok`) or couldn't; their ids, and whether the
    /// status changed.
    pub fn executed(&mut self, ok: bool) -> (Vec<Id>, bool) {
        let running = (self.mode, self.factor);
        let changed = ok && std::mem::replace(&mut self.taken, running) != running;
        (std::mem::take(&mut self.executing), changed)
    }

    /// Drops a scheduled instruction; false where none has the id.
    pub fn revoke(&mut self, id: &Id) -> bool {
        let before = self.scheduled.len();
        self.scheduled.retain(|i| &i.id != id);
        self.scheduled.len() < before
    }

    /// The power range of a charging mode; None in standby
    fn range(&self, mode: Option<u8>) -> Option<(f64, f64)> {
        let mode = mode?;
        self.modes.iter().find(|(phases, _)| *phases == mode).map(|(_, range)| *range)
    }

    /// The charging mode on `phases` where there is one, so that the phases don't switch without the CEM; else the one nearest to `power`,
    /// on the most phases where both reach it.
    fn nearest(&self, power: f64, phases: Option<u8>) -> Option<u8> {
        let distance = |(_, (start, end)): &&(u8, (f64, f64))| (power.max(*start).min(*end) - power).abs();
        let on_phases = self.modes.iter().find(|(p, _)| Some(*p) == phases);
        let nearest = || (self.modes.iter().rev()).min_by(|a, b| distance(a).total_cmp(&distance(b)));
        on_phases.or_else(nearest).map(|(p, _)| *p)
    }

    /// Runs `mode` at the factor for `power`.
    fn run(&mut self, mode: Option<u8>, power: f64) {
        self.mode = mode;
        self.factor = self.range(mode).map_or(1.0, |range| factor(power, range));
    }

    /// The charging mode nearest to `power`, on the phases of `mode` where it can, and the factor for it; standby stays.
    fn refit(&self, (mode, factor): (Option<u8>, f64), power: f64) -> (Option<u8>, f64) {
        if mode.is_none() {
            return (mode, factor);
        }
        let mode = self.nearest(power, mode);
        (mode, self.range(mode).map_or(1.0, |range| self::factor(power, range)))
    }

    /// Runs `mode` at `factor`, and starts the timers of the transition there.
    fn go(&mut self, mode: Option<u8>, factor: f64, now: DateTime<Utc>) {
        self.factor = factor;
        if mode == self.mode {
            return;
        }
        let (start, _) = timers(self.mode, mode);
        let end = |label: &&str| {
            let (_, s) = TIMERS.iter().find(|(l, _)| l == label).unwrap();
            (self.ids[label].clone(), now + TimeDelta::seconds(*s as i64))
        };
        let started: Vec<_> = start.iter().map(end).collect();
        let restarted = |id: &Id| started.iter().any(|(s, _)| s == id);
        self.timers.retain(|(id, end)| *end > now && !restarted(id));
        self.timers.extend(started);
        self.mode = mode;
    }

    /// The mode with the id: Some(None) for standby; None for an unknown mode.
    fn mode_of(&self, id: &Id) -> Option<Option<u8>> {
        let modes = std::iter::once(None).chain(self.modes.iter().map(|(phases, _)| Some(*phases)));
        modes.into_iter().find(|&mode| &self.ids[label(mode)] == id)
    }
}

/// Where `power` lies in the range: 0 at its start, 1 at its end
fn factor(power: f64, (start, end): (f64, f64)) -> f64 {
    if end > start {
        ((power - start) / (end - start)).clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn label(mode: Option<u8>) -> &'static str {
    match mode {
        None => STANDBY,
        Some(1) => ONE_PHASE,
        Some(_) => THREE_PHASES,
    }
}

/// The timers a transition starts, and those that block it, as the EV Charging Station has them.
fn timers(from: Option<u8>, to: Option<u8>) -> (&'static [&'static str], &'static [&'static str]) {
    match (from, to) {
        (None, _) => (&[OFF, STEP], &[ON]),
        (_, None) => (&[ON], &[OFF, STEP]),
        (_, Some(3)) => (&[TO_ONE, STEP], &[TO_THREE]),
        _ => (&[TO_THREE, STEP], &[TO_ONE]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use s2energy::common::CommodityQuantity::{ElectricPower3PhaseSymmetric, ElectricPowerL1};

    /// 6 to 16 A on one phase or three, at 230 V
    const SWITCHING: Offer = Offer::OneOrThreePhases((4140.0, 11040.0));

    fn labelled(ombc: &Ombc, id: &Id) -> &'static str {
        ombc.ids.iter().find(|(_, i)| *i == id).unwrap().0
    }

    #[test]
    fn modes_have_one_range_each() {
        let one = (ElectricPowerL1, 1380.0, 3680.0);
        let three = (ElectricPower3PhaseSymmetric, 4140.0, 11040.0);
        for (offer, modes) in [
            (Offer::OnePhase((1380.0, 3680.0)), vec![(ONE_PHASE, one)]),
            (Offer::ThreePhases((4140.0, 11040.0)), vec![(THREE_PHASES, three)]),
            (SWITCHING, vec![(ONE_PHASE, one), (THREE_PHASES, three)]),
            (
                Offer::ThreePhases((1.0, 50000.0)),
                vec![(THREE_PHASES, (ElectricPower3PhaseSymmetric, 1.0, 50000.0))],
            ),
        ] {
            let mut ombc = Ombc::new();
            ombc.offer(offer);
            let d = ombc.description(Utc::now());
            let ranges: Vec<_> = (d.operation_modes.iter())
                .map(|m| {
                    let [r] = &m.power_ranges[..] else { panic!("one range") };
                    let range = (r.commodity_quantity, r.start_of_range, r.end_of_range);
                    (labelled(&ombc, &m.id), range)
                })
                .collect();
            let standby = (STANDBY, (modes.last().unwrap().1.0, 0.0, 0.0));
            let expected: Vec<_> = std::iter::once(standby).chain(modes).collect();
            assert_eq!(ranges, expected, "{offer:?}");
        }
    }

    #[test]
    fn the_factor_picks_the_power_in_the_range() {
        let mut ombc = Ombc::new();
        ombc.offer(Offer::ThreePhases((1.0, 11001.0)));
        for (mode, factor, power) in [
            (Some(3), 0.0, 1.0),
            (Some(3), 0.5, 5501.0),
            (Some(3), 1.0, 11001.0),
            (None, 1.0, 0.0),
        ] {
            ombc.go(mode, factor, Utc::now());
            assert_eq!(ombc.power(), power, "{mode:?} {factor}");
            assert!(ombc.executed(true).1, "{mode:?} {factor}");
            assert_eq!(ombc.status().operation_mode_factor, factor);
        }
    }

    /// The part taken from the EV Charging Station by hand
    #[test]
    fn transitions_and_timers_are_those_of_the_ev_charging_station() {
        let mut ombc = Ombc::new();
        ombc.offer(SWITCHING);
        let d = ombc.description(Utc::now());
        let labels = |ids: &[Id]| ids.iter().map(|id| labelled(&ombc, id)).collect::<Vec<_>>();
        let mut table: Vec<String> = (d.transitions.iter())
            .map(|t| {
                let (from, to) = (labelled(&ombc, &t.from), labelled(&ombc, &t.to));
                let (start, blocking) = (labels(&t.start_timers), labels(&t.blocking_timers));
                format!("{from} -> {to}: start {}; blocked by {}", start.join(", "), blocking.join(", "))
            })
            .collect();
        table.sort();
        assert_eq!(
            table,
            [
                "1 phase -> 3 phases: start Phase switch hysteresis 3->1, Step hysteresis; blocked by Phase switch hysteresis 1->3",
                "1 phase -> Standby: start On hysteresis; blocked by Off hysteresis, Step hysteresis",
                "3 phases -> 1 phase: start Phase switch hysteresis 1->3, Step hysteresis; blocked by Phase switch hysteresis 3->1",
                "3 phases -> Standby: start On hysteresis; blocked by Off hysteresis, Step hysteresis",
                "Standby -> 1 phase: start Off hysteresis, Step hysteresis; blocked by On hysteresis",
                "Standby -> 3 phases: start Off hysteresis, Step hysteresis; blocked by On hysteresis",
            ]
        );
        let timers: Vec<_> = (d.timers.iter()).map(|t| (labelled(&ombc, &t.id), *t.duration)).collect();
        assert_eq!(
            timers,
            [(ON, 30_000), (OFF, 300_000), (STEP, 15_000), (TO_ONE, 15_000), (TO_THREE, 25_000)]
        );
    }

    #[test]
    fn takes_over_on_the_phases_that_carry_the_power_where_both_modes_reach_it() {
        const SWITCHING_32A: Offer = Offer::OneOrThreePhases((4140.0, 22080.0));
        const DC: Offer = Offer::ThreePhases((1.0, 50000.0));
        for (offer, power, phases, mode, factor) in [
            (SWITCHING_32A, 5000.0, Some(3), Some(3), (5000.0 - 4140.0) / 17940.0),
            (SWITCHING_32A, 5000.0, Some(1), Some(1), (5000.0 - 1380.0) / 5980.0),
            (SWITCHING_32A, 4000.0, Some(3), Some(3), 0.0),
            (SWITCHING_32A, 7680.0, Some(1), Some(1), 1.0),
            (SWITCHING_32A, 2000.0, None, Some(1), (2000.0 - 1380.0) / 5980.0),
            (SWITCHING_32A, 5000.0, None, Some(3), (5000.0 - 4140.0) / 17940.0),
            (SWITCHING_32A, 700.0, Some(1), Some(1), 0.0),
            (SWITCHING_32A, 100.0, Some(1), None, 1.0),
            (DC, 20.0, None, None, 1.0),
            (DC, 150.0, None, Some(3), 149.0 / 49999.0),
        ] {
            let mut ombc = Ombc::new();
            ombc.offer(offer);
            ombc.activate(power, phases);
            assert_eq!((ombc.mode, ombc.factor), (mode, factor), "{power} W");
        }
    }

    #[test]
    fn a_new_offer_keeps_the_mode_and_the_power() {
        let mut ombc = Ombc::new();
        ombc.offer(Offer::OneOrThreePhases((4140.0, 22080.0)));
        ombc.activate(5000.0, Some(1));
        ombc.offer(Offer::OneOrThreePhases((4140.0, 16560.0)));
        assert_eq!(ombc.mode, Some(1), "no phase switch without the CEM");
        assert!((ombc.power() - 5000.0).abs() < 1e-9);
        ombc.activate(1500.0, Some(1));
        ombc.offer(Offer::ThreePhases((4140.0, 16560.0)));
        assert_eq!((ombc.mode, ombc.factor), (Some(3), 0.0), "the mode gone, no stop");
    }

    #[test]
    fn a_phase_switch_keeps_the_least_time_to_charge() {
        let mut ombc = Ombc::new();
        ombc.offer(SWITCHING);
        let t0 = Utc::now();
        let running = |ombc: &Ombc, t| ombc.running(t).map(|(id, _)| labelled(ombc, id)).collect::<Vec<_>>();
        ombc.go(Some(3), 1.0, t0);
        let t = t0 + TimeDelta::seconds(10);
        ombc.go(Some(1), 1.0, t);
        assert_eq!(running(&ombc, t), [OFF, TO_THREE, STEP], "Off still runs");
        let step = ombc.timers.iter().find(|(id, _)| labelled(&ombc, id) == STEP);
        assert_eq!(step.unwrap().1, t + TimeDelta::seconds(15), "Step started again");
        assert_eq!(ombc.phases(), Some(1));
    }
}
