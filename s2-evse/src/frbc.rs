//! Fill Rate Based Control: the car's battery as a storage, in kWh, and one actuator with the
//! operation modes and timers of OMBC, whose mode machine executes the instructions. The fill
//! level is the battery's energy where the car tells its state of charge and capacity, else the
//! energy charged in the session.

use crate::{Goal, Storage};
use chrono::{DateTime, TimeDelta, Utc};
use s2energy::common::{Commodity, Duration, Id, NumberRange};
use s2energy::frbc::{
    ActuatorDescription, ActuatorStatus, FillLevelTargetProfile, FillLevelTargetProfileElement, Instruction, OperationMode,
    OperationModeElement, StorageDescription, StorageStatus, SystemDescription, TimerStatus,
};
use s2energy::ombc;

/// The fill level's range where the car tells neither its goal nor its capacity, in kWh
const CAPACITY: f64 = 100.0;
/// The change in fill level, in kWh, that the CEM learns of
const STEP: f64 = 0.1;
/// The change in a goal's energy, in kWh, that the CEM learns of
const GOAL_STEP: f64 = 1.0;
/// How long the target holds after the departure
const AFTER_DEPARTURE: TimeDelta = TimeDelta::minutes(15);
/// The fill level the target stays below the top of the range, in kWh: S2's ranges are
/// half-open, so a CEM finds no fill level in a target that starts at the top.
const MARGIN: f64 = 1.0;
/// The step of a CEM that plans in steps
const PLAN_STEP: TimeDelta = TimeDelta::minutes(15);
/// A departure this soon after it came is none: ISO 15118-20's DepartureTime 0, "no departure
/// time", may reach the RM as seconds from now, so as now.
const SOON: TimeDelta = TimeDelta::seconds(10);
/// A departure further off than this is none either.
const FAR: TimeDelta = TimeDelta::days(7);

pub(crate) struct Frbc {
    actuator: Id,
    storage: Storage,
    /// The goal as the car told it last
    told: Option<Goal>,
    /// The fill level the car wants by its departure; changes by GOAL_STEP at least
    goal: Option<(f64, DateTime<Utc>)>,
    /// The fill level the CEM knows
    reported: f64,
    /// The end of the last target profile sent
    target_end: Option<DateTime<Utc>>,
}

impl Frbc {
    pub fn new() -> Self {
        Frbc {
            actuator: Id::generate(),
            storage: Storage::default(),
            told: None,
            goal: None,
            reported: 0.0,
            target_end: None,
        }
    }

    /// Takes the storage's state; whether the CEM needs a new system description, as its range
    /// or goal changed. The goal is the fill level when the car tells it plus the energy it
    /// needs, as the car may tell it once, such as in ISO 15118-2's charge parameter discovery;
    /// again where the fill level changes from the energy charged to the battery's or back.
    /// It changes by GOAL_STEP at least, so that the car's estimates don't make a new one each
    /// time, and ends at the departure.
    pub fn store(&mut self, storage: Storage, now: DateTime<Utc>) -> bool {
        let range = self.range_end();
        let by_soc = |s: &Storage| s.soc.is_some() && s.capacity.is_some();
        let new_level = by_soc(&self.storage) != by_soc(&storage);
        self.storage = storage;
        let mut goal = self.goal.filter(|(_, departure)| *departure > now);
        if storage.goal != self.told || new_level {
            self.told = storage.goal;
            let departs = |g: &Goal| g.departure > now + SOON && g.departure < now + FAR;
            let told = (storage.goal.filter(departs)).map(|g| (self.fill_level() + g.needed, g.departure));
            let same = match (goal, told) {
                (Some(old), Some(new)) => old.1 == new.1 && (old.0 - new.0).abs() < GOAL_STEP,
                (old, new) => old.is_none() && new.is_none(),
            };
            if !same {
                goal = told;
            }
        }
        let changed = goal != self.goal;
        self.goal = goal;
        changed || self.range_end() != range
    }

    /// Whether the car tells a goal, without which FRBC isn't offered
    pub fn has_goal(&self) -> bool {
        self.goal.is_some()
    }

    /// The fill level for the CEM, where it changed enough to tell.
    pub fn changed_status(&mut self) -> Option<StorageStatus> {
        ((self.fill_level() - self.reported).abs() >= STEP).then(|| self.storage_status())
    }

    pub fn storage_status(&mut self) -> StorageStatus {
        self.reported = self.fill_level();
        StorageStatus {
            message_id: Id::generate(),
            present_fill_level: self.reported,
        }
    }

    /// OMBC's modes, transitions and timers as one actuator, with the storage.
    pub fn description(&self, modes: ombc::SystemDescription) -> SystemDescription {
        let fill_level_range = range(0.0, self.range_end());
        let mode = |m: ombc::OperationMode| {
            let power = &m.power_ranges[0];
            let rate = |w: f64| w / 3.6e6; // W to kWh/s
            OperationMode {
                abnormal_condition_only: false,
                diagnostic_label: m.diagnostic_label,
                elements: vec![OperationModeElement {
                    fill_level_range: fill_level_range.clone(),
                    fill_rate: range(rate(power.start_of_range), rate(power.end_of_range)),
                    power_ranges: m.power_ranges,
                    running_costs: None,
                }],
                id: m.id,
            }
        };
        SystemDescription {
            actuators: vec![ActuatorDescription {
                diagnostic_label: Some("charging current".into()),
                id: self.actuator.clone(),
                operation_modes: modes.operation_modes.into_iter().map(mode).collect(),
                supported_commodities: vec![Commodity::Electricity],
                timers: modes.timers,
                transitions: modes.transitions,
            }],
            message_id: Id::generate(),
            storage: StorageDescription {
                diagnostic_label: Some("EV battery".into()),
                fill_level_label: Some("kWh charged".into()),
                fill_level_range,
                provides_fill_level_target_profile: true,
                provides_leakage_behaviour: false,
                provides_usage_forecast: false,
            },
            valid_from: modes.valid_from,
        }
    }

    /// The car's goal: free until its departure, then at least what it needs, or what the most
    /// power on offer, in W, reaches by then, less one plan step's energy, as a CEM that plans
    /// in steps may lose the step that runs. A profile over the rest of the last one first,
    /// where that lasts longer, as the CEM keeps a target until it gets a new one for its time.
    pub fn targets(&mut self, now: DateTime<Utc>, max_power: f64) -> Vec<FillLevelTargetProfile> {
        let goal = self.goal.filter(|(_, departure)| *departure > now);
        let end = goal.map(|(_, departure)| departure + AFTER_DEPARTURE);
        let last = std::mem::replace(&mut self.target_end, end).filter(|&last| last > now);
        let profile = |elements: Vec<(TimeDelta, f64)>| FillLevelTargetProfile {
            elements: (elements.into_iter())
                .map(|(duration, start)| FillLevelTargetProfileElement {
                    duration: Duration(duration.num_milliseconds() as u64),
                    fill_level_range: range(start, self.range_end()),
                })
                .collect(),
            message_id: Id::generate(),
            start_time: now,
        };
        let withdrawn = last.filter(|&last| end.is_none_or(|end| last > end));
        let withdrawn = withdrawn.map(|last| profile(vec![(last - now, 0.0)]));
        let target = goal.map(|(level, departure)| {
            let time = (departure - now - PLAN_STEP).max(TimeDelta::zero());
            let reach = self.fill_level() + max_power / 1000.0 * hours(time);
            let level = level.min(reach).min(self.range_end() - MARGIN);
            profile(vec![(departure - now, 0.0), (AFTER_DEPARTURE, level)])
        });
        withdrawn.into_iter().chain(target).collect()
    }

    pub fn timer_status(&self, (timer, end): &(Id, DateTime<Utc>)) -> TimerStatus {
        TimerStatus {
            actuator_id: self.actuator.clone(),
            finished_at: *end,
            message_id: Id::generate(),
            timer_id: timer.clone(),
        }
    }

    pub fn status(&self, modes: ombc::Status) -> ActuatorStatus {
        ActuatorStatus {
            active_operation_mode_id: modes.active_operation_mode_id,
            actuator_id: self.actuator.clone(),
            message_id: Id::generate(),
            operation_mode_factor: modes.operation_mode_factor,
            previous_operation_mode_id: None,
            transition_timestamp: None,
        }
    }

    /// The instruction for OMBC's mode machine; None for another actuator.
    pub fn for_modes(&self, i: Instruction) -> Option<ombc::Instruction> {
        (i.actuator_id == self.actuator).then_some(ombc::Instruction {
            abnormal_condition: i.abnormal_condition,
            execution_time: i.execution_time,
            id: i.id,
            message_id: i.message_id,
            operation_mode_factor: i.operation_mode_factor,
            operation_mode_id: i.operation_mode,
        })
    }

    /// The battery's energy where the car tells its state of charge and capacity, just below
    /// the capacity at 100 %, as the range is half-open; else the energy charged in the session
    fn fill_level(&self) -> f64 {
        let Storage { soc, capacity, .. } = self.storage;
        soc.zip(capacity).map_or(self.storage.charged, |(soc, capacity)| {
            (soc / 100.0 * capacity).min(capacity - 0.001)
        })
    }

    /// The battery's capacity where the fill level is its energy; else the capacity, or
    /// CAPACITY as a last resort, but above the goal.
    fn range_end(&self) -> f64 {
        let Storage { soc, capacity, .. } = self.storage;
        match (soc, capacity) {
            (Some(_), Some(capacity)) => capacity,
            _ => {
                let goal = self.goal.map_or(0.0, |(level, _)| level + MARGIN);
                capacity.unwrap_or(CAPACITY).max(goal)
            }
        }
    }
}

fn hours(t: TimeDelta) -> f64 {
    t.num_milliseconds() as f64 / 3.6e6
}

fn range(start: f64, end: f64) -> NumberRange {
    NumberRange {
        start_of_range: start,
        end_of_range: end,
    }
}
