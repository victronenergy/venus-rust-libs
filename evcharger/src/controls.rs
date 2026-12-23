//! What the user sets on an evcharger service, and the limit it makes: a current in A, or on a DC EVSE a power in W.

/// /Mode
pub const MANUAL: i32 = 0;
pub const AUTO: i32 = 1;

#[derive(Clone, Debug, PartialEq)]
pub struct Controls {
    pub mode: i32,
    /// /SetCurrent in A, or /SetPower in W, for Manual
    pub setpoint: i32,
    /// /MaxCurrent in A, or /MaxPower in W, as the user set it; 0: the hardware's
    pub max: i32,
    pub start_stop: bool,
    /// /AutoStart: a car that plugs in may charge at once, as /StartStop becomes 1; else it waits until the EVSE authorizes it, such
    /// as with an RFID card, or the user starts it
    pub auto_start: bool,
}

impl Default for Controls {
    fn default() -> Self {
        Controls {
            mode: AUTO,
            setpoint: 6,
            max: 0,
            start_stop: true,
            auto_start: true,
        }
    }
}

impl Controls {
    /// The names of the controls on D-Bus and in the settings, in the order of `values`: in A, or on a DC EVSE in W.
    pub fn names(dc: bool) -> [&'static str; 5] {
        if dc {
            ["Mode", "SetPower", "MaxPower", "StartStop", "AutoStart"]
        } else {
            ["Mode", "SetCurrent", "MaxCurrent", "StartStop", "AutoStart"]
        }
    }

    pub fn values(&self) -> [i32; 5] {
        let c = self;
        let (start_stop, auto_start) = (c.start_stop as i32, c.auto_start as i32);
        [c.mode, c.setpoint, c.max, start_stop, auto_start]
    }

    pub fn from_values([mode, setpoint, max, start_stop, auto_start]: [i32; 5]) -> Self {
        Controls {
            mode,
            setpoint,
            max,
            start_stop: start_stop != 0,
            auto_start: auto_start != 0,
        }
    }

    /// /Mode: a switch to Manual stops charging until the user starts it at the setpoint; a switch to Auto with a `car` plugged in
    /// starts it with AutoStart, as a car that plugs in does, so that the system decides when it charges. Without a car, the next one
    /// starts as AutoStart allows.
    pub fn set_mode(&mut self, mode: i32, car: bool) {
        if mode != self.mode {
            match mode {
                MANUAL => self.start_stop = false,
                AUTO if car => self.car_came(),
                _ => {}
            }
        }
        self.mode = mode;
    }

    /// A car plugged in: with AutoStart, /StartStop becomes 1.
    pub fn car_came(&mut self) {
        self.start_stop |= self.auto_start;
    }

    /// The car left, which ends its session: /StartStop becomes 0, so that the next car starts only as /AutoStart allows.
    pub fn car_left(&mut self) {
        self.start_stop = false;
    }

    /// Keeps the setpoint and maximum in the hardware's range, and the setpoint at most the maximum.
    pub fn clamp(&mut self, hw_min: f64, hw_max: f64) {
        let (min, hw_max) = (hw_min.ceil() as i32, hw_max as i32);
        if self.max > 0 {
            self.max = self.max.clamp(min, hw_max.max(min));
        }
        let max = if self.max > 0 { self.max } else { hw_max };
        self.setpoint = self.setpoint.clamp(min, max.max(min));
    }
    /// /MaxCurrent or /MaxPower: the user's, at most the hardware's.
    pub fn max(&self, hw_max: Option<f64>) -> Option<f64> {
        let user = Some(self.max as f64).filter(|&a| a > 0.0);
        match (user, hw_max) {
            (Some(user), Some(hw)) => Some(user.min(hw)),
            (user, hw) => hw.or(user),
        }
    }

    /// The limit in A or W; None for none of the user's, as in Auto another controller decides.
    pub fn limit(&self, hw_max: Option<f64>) -> Option<f64> {
        let max = self.max(hw_max);
        if !self.start_stop {
            return Some(0.0);
        }
        if self.mode == MANUAL {
            let set = self.setpoint as f64;
            return Some(max.map_or(set, |max| set.min(max)));
        }
        // max is at most hw_max: no limit where it is the hardware's
        max.filter(|&max| Some(max) != hw_max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTO_ON: Controls = Controls {
        mode: AUTO,
        setpoint: 6,
        max: 0,
        start_stop: true,
        auto_start: true,
    };

    #[test]
    fn auto_leaves_it_to_another_controller() {
        assert_eq!(AUTO_ON.limit(Some(32.0)), None);
        let max = Controls { max: 40, ..AUTO_ON };
        assert_eq!(max.limit(Some(32.0)), None, "above the hardware");
        let max = Controls { max: 20, ..AUTO_ON };
        assert_eq!(max.limit(Some(32.0)), Some(20.0), "but the user's maximum");
    }

    #[test]
    fn manual_charges_with_set_current_up_to_the_maximum() {
        let manual = Controls {
            mode: MANUAL,
            setpoint: 10,
            ..AUTO_ON
        };
        assert_eq!(manual.limit(Some(32.0)), Some(10.0));
        let low = Controls { max: 8, ..manual };
        assert_eq!(low.limit(Some(32.0)), Some(8.0));
        assert_eq!(manual.limit(None), Some(10.0), "before the hardware is known");
    }

    #[test]
    fn stop_is_zero() {
        for mode in [MANUAL, AUTO] {
            let stopped = Controls {
                mode,
                start_stop: false,
                ..AUTO_ON
            };
            assert_eq!(stopped.limit(Some(32.0)), Some(0.0));
        }
    }

    #[test]
    fn auto_start_starts_each_car_and_without_it_each_car_waits() {
        let mut c = Controls {
            start_stop: false,
            ..AUTO_ON
        };
        c.car_came();
        assert!(c.start_stop, "AutoStart starts");
        c.car_left();
        assert!(!c.start_stop, "the session ends");
        c.auto_start = false;
        c.car_came();
        assert!(!c.start_stop, "without AutoStart, the next car waits");
    }

    #[test]
    fn manual_stops_charging() {
        let mut c = AUTO_ON;
        c.set_mode(MANUAL, true);
        assert!(!c.start_stop, "Manual waits for a start");
        c.start_stop = true;
        c.set_mode(MANUAL, true);
        assert!(c.start_stop, "the same mode changes nothing");
        c.set_mode(AUTO, true);
        assert!(c.start_stop, "Auto keeps a start");
    }

    #[test]
    fn auto_starts_a_car_with_auto_start() {
        let mut c = AUTO_ON;
        c.set_mode(MANUAL, true);
        c.set_mode(AUTO, true);
        assert!(c.start_stop, "AutoStart starts");
        c.start_stop = false;
        c.set_mode(AUTO, true);
        assert!(!c.start_stop, "only on a switch");
        c.set_mode(MANUAL, false);
        c.set_mode(AUTO, false);
        assert!(!c.start_stop, "without a car, the next car starts");
        c.auto_start = false;
        c.set_mode(MANUAL, true);
        c.set_mode(AUTO, true);
        assert!(!c.start_stop, "without AutoStart, Auto waits for a start");
    }

    #[test]
    fn clamps_into_the_hardware_range() {
        let mut c = Controls {
            setpoint: 20,
            max: 40,
            ..AUTO_ON
        };
        c.clamp(6.0, 32.0);
        assert_eq!((c.setpoint, c.max), (20, 32));
        c.max = 10;
        c.clamp(6.0, 32.0);
        assert_eq!(c.setpoint, 10, "at most MaxCurrent");
        c.setpoint = 2;
        c.clamp(6.0, 32.0);
        assert_eq!(c.setpoint, 6, "at least the hardware's minimum");
        let mut hw = Controls { setpoint: 40, ..AUTO_ON };
        hw.clamp(6.0, 32.0);
        assert_eq!((hw.setpoint, hw.max), (32, 0), "MaxCurrent 0 is the hardware's");
    }

    #[test]
    fn max_current_is_at_most_the_hardware() {
        let max = |user, hw| Controls { max: user, ..AUTO_ON }.max(hw);
        assert_eq!(max(0, Some(32.0)), Some(32.0));
        assert_eq!(max(16, Some(32.0)), Some(16.0));
        assert_eq!(max(40, Some(32.0)), Some(32.0));
        assert_eq!(max(16, None), Some(16.0));
        assert_eq!(max(0, None), None);
    }
}
