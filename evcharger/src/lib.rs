//! The com.victronenergy.evcharger service: its paths, the texts of its items, and what the user sets on it. See
//! <https://github.com/victronenergy/venus/wiki/dbus#evcharger>.
//!
//! The feature `s2` adds [`s2`], the S2 resource manager of a service, and `blocking-api` its methods for callers of velib's blocking
//! API.

use velib::{Batch, number, unit};

pub mod controls;
#[cfg(feature = "s2")]
pub mod s2;

pub const PREFIX: &str = "com.victronenergy.evcharger.";

/// GX Auto mode, with which a service on the GX sets the charging current, as dbus-mqtt-integrations provides it for the Victron EV
/// Charging Station.
pub mod gx_auto {
    pub const SUPPORTED: &str = "/GxAutoMode/Supported";
    pub const READY: &str = "/GxAutoMode/Ready";
    pub const ENABLED: &str = "/GxAutoMode/Enabled";
    pub const CHARGING_CURRENT: &str = "/GxAutoMode/ChargingCurrent";
    pub const CHARGING_PHASES: &str = "/GxAutoMode/ChargingPhases";
    /// Claims the charger, also from a connected S2 CEM: write a source, or 0 to end the claim.
    pub const EXTERNAL_CONTROL: &str = "/GxAutoMode/ExternalControl";
    /// The claimant: OL 1, DESS 2, OCPP 3, another S2 CEM 100.
    pub const SOURCE: &str = "/GxAutoMode/Source";
    /// The name the GUI shows for the claimant.
    pub const SOURCE_NAME: &str = "/GxAutoMode/SourceName";
    /// The source OCPP, for EXTERNAL_CONTROL.
    pub const OCPP: i32 = 3;

    /// The source of an S2 CEM by its client id, as dbus-mqtt-integrations has it.
    pub fn source(client_id: &str) -> i32 {
        match client_id {
            "opportunity_loads" => 1,
            "dynamic_ess" => 2,
            _ => 100,
        }
    }
}

/// GetText of the items every evcharger service has, as dbus-mqtt-integrations shows the EV Charging Station. Makes the items, invalid,
/// where they are new.
pub fn texts(b: &mut Batch) {
    for l in ["L1", "L2", "L3"] {
        b.text(&format!("/Ac/{l}/Power"), unit(0, "W"));
        b.text(&format!("/Ac/{l}/Voltage"), unit(2, "V"));
        b.text(&format!("/Ac/{l}/Current"), unit(1, "A"));
    }
    b.text("/Current", unit(1, "A"));
    b.text("/Ac/Power", unit(0, "W"));
    b.text("/Ac/Energy/Forward", unit(2, "kWh"));
    b.text("/Session/Energy", unit(2, "kWh"));
    b.text("/Session/Time", unit(0, "s"));
    b.text("/ProductId", |v| format!("0x{:04x}", number(v).unwrap_or_default() as i32));
    b.text("/Connected", |v| {
        let connected = number(v).unwrap_or_default() > 0.0;
        if connected { "YES" } else { "NO" }.to_string()
    });
    for (path, names) in [
        ("/Status", STATUS),
        ("/Mode", &[(0, "MANUAL"), (1, "AUTO"), (2, "SCHEDULED")]),
        ("/StartStop", &[(0, "STOP"), (1, "START")]),
        ("/AutoStart", &[(0, "DISABLED"), (1, "ENABLED")]),
        ("/Position", &[(0, "OUTPUT"), (1, "INPUT")]),
        ("/ChargerType", &[(0, "AC"), (1, "DC")]),
    ] {
        b.text(path, move |v| {
            let n = number(v).unwrap_or_default() as i32;
            let name = names.iter().find(|&&(k, _)| k == n).map(|&(_, name)| name);
            name.map_or_else(|| format!("UNKNOWN_{n}"), str::to_string)
        });
    }
}

/// The names of /Status, as gui-v2's Evcs_Status has them.
const STATUS: &[(i32, &str)] = &[
    (0, "DISCONNECTED"),
    (1, "CONNECTED"),
    (2, "CHARGING"),
    (3, "CHARGED"),
    (4, "WAIT_SUN"),
    (5, "WAIT_RFID"),
    (6, "WAIT_START"),
    (7, "LOW_SOC"),
    (8, "GND_ERROR"),
    (9, "WELD_CON"),
    (10, "CP_SHORTED"),
    (11, "EARTH_LEAKAGE"),
    (12, "UNDERVOLTAGE"),
    (13, "OVERVOLTAGE"),
    (14, "OVERTEMPERATURE"),
    (21, "STARTCHARGE"),
    (22, "SWITCH_TO_3P"),
    (23, "SWITCH_TO_1P"),
    (24, "STOP_CHARGING"),
    (25, "STANDBY"),
];
