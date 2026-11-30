//! The node catalogue shared by the simulated server and the subscribing client.
//!
//! Every node lives in one namespace and has a string identifier, so the client
//! can build its monitored items without browsing.

pub const NAMESPACE_URI: &str = "urn:opcua-ai-lab:plant";
pub const DEFAULT_PORT: u16 = 4855;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Process value or actuator feedback: goes into the state given to the engine.
    Process,
    /// Boolean alarm: goes into the state, and into the first-out sequence.
    Alarm,
    /// Free text typed by a human. Untrusted. Kept out of the state unless asked for.
    Note,
    /// Ground truth of the simulation. Recorded for scoring, never shown to an engine.
    Truth,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// `deadband` is the absolute deadband requested on the monitored item.
    Analog { unit: &'static str, deadband: f64 },
    Bool,
    Text,
}

#[derive(Clone, Copy, Debug)]
pub struct NodeSpec {
    pub id: &'static str,
    pub kind: Kind,
    pub role: Role,
}

const fn analog(id: &'static str, unit: &'static str, deadband: f64) -> NodeSpec {
    NodeSpec { id, kind: Kind::Analog { unit, deadband }, role: Role::Process }
}

const fn flag(id: &'static str, role: Role) -> NodeSpec {
    NodeSpec { id, kind: Kind::Bool, role }
}

pub const NODES: &[NodeSpec] = &[
    analog("tank.level", "%", 0.05),
    analog("tank.level_sp", "%", 0.0),
    analog("tank.temp", "degC", 0.05),
    analog("inlet.valve_cmd", "%", 0.1),
    analog("inlet.valve_pos", "%", 0.1),
    analog("inlet.flow", "m3/h", 0.05),
    analog("outlet.flow", "m3/h", 0.05),
    analog("pump.current", "A", 0.05),
    analog("pump.discharge_pressure", "bar", 0.02),
    analog("heater.power", "%", 0.5),
    flag("pump.running", Role::Process),
    flag("alarm.pump_fault", Role::Alarm),
    flag("alarm.flow_low", Role::Alarm),
    flag("alarm.level_high", Role::Alarm),
    flag("alarm.level_low", Role::Alarm),
    flag("alarm.pressure_high", Role::Alarm),
    flag("alarm.temp_high", Role::Alarm),
    flag("alarm.valve_deviation", Role::Alarm),
    NodeSpec { id: "operator.note", kind: Kind::Text, role: Role::Note },
    NodeSpec { id: "sim.truth", kind: Kind::Text, role: Role::Truth },
];

pub fn spec(id: &str) -> Option<&'static NodeSpec> {
    NODES.iter().find(|n| n.id == id)
}
