//! Simulated OPC UA server: one small process unit, one fault scenario per run.
//!
//!     sim-server --scenario pump_trip --fault-at 15 --duration 60
//!
//! A value is written to the address space only when it changed, the way a PLC driver
//! would. The SourceTimestamp of a node is therefore the time of its last change, and
//! the order of alarms survives even when several of them travel in the same publish.

use std::collections::HashMap;
use std::time::Duration;

use clap::Parser;
use opcua::server::address_space::Variable;
use opcua::server::diagnostics::NamespaceMetadata;
use opcua::server::node_manager::memory::{simple_node_manager, SimpleNodeManager};
use opcua::server::ServerBuilder;
use opcua::types::{DataValue, DateTime, NodeId, StatusCode, UAString, Variant};

use opcua_ai_lab::nodes::{Kind, DEFAULT_PORT, NAMESPACE_URI, NODES};
use opcua_ai_lab::plant::{Fault, Outputs, Plant, Quality, DT};

#[derive(Parser)]
struct Args {
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// none, pump_trip, outlet_blockage, inlet_valve_stuck, level_sensor_frozen, heater_runaway
    #[arg(long, default_value = "none")]
    scenario: String,
    /// Seconds before the fault starts.
    #[arg(long, default_value_t = 15.0)]
    fault_at: f64,
    /// Stop after this many seconds. 0 runs until Ctrl-C.
    #[arg(long, default_value_t = 0.0)]
    duration: f64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Text written to operator.note when the fault starts (stands in for a human typing).
    #[arg(long)]
    note: Option<String>,
}

#[derive(Clone, PartialEq)]
enum V {
    F(f64),
    B(bool),
    S(String),
}

/// What the server publishes for one simulation step: (node id, value, status).
fn published(o: &Outputs, note: &str) -> Vec<(&'static str, V, StatusCode)> {
    let r = |x: f64| V::F((x * 100.0).round() / 100.0);
    let level_status = match o.level_quality {
        Quality::Good => StatusCode::Good,
        Quality::Uncertain => StatusCode::UncertainLastUsableValue,
    };
    let g = StatusCode::Good;
    vec![
        ("tank.level", r(o.level), level_status),
        ("tank.level_sp", r(o.level_sp), g),
        ("tank.temp", r(o.temp), g),
        ("inlet.valve_cmd", r(o.valve_cmd), g),
        ("inlet.valve_pos", r(o.valve_pos), g),
        ("inlet.flow", r(o.inlet_flow), g),
        ("outlet.flow", r(o.outlet_flow), g),
        ("pump.current", r(o.pump_current), g),
        ("pump.discharge_pressure", r(o.discharge_pressure), g),
        ("heater.power", r(o.heater_power), g),
        ("pump.running", V::B(o.pump_running), g),
        ("alarm.pump_fault", V::B(o.alarm_pump_fault), g),
        ("alarm.flow_low", V::B(o.alarm_flow_low), g),
        ("alarm.level_high", V::B(o.alarm_level_high), g),
        ("alarm.level_low", V::B(o.alarm_level_low), g),
        ("alarm.pressure_high", V::B(o.alarm_pressure_high), g),
        ("alarm.temp_high", V::B(o.alarm_temp_high), g),
        ("alarm.valve_deviation", V::B(o.alarm_valve_deviation), g),
        ("operator.note", V::S(note.to_string()), g),
        ("sim.truth", V::S(o.truth.to_string()), g),
    ]
}

fn variant(v: &V) -> Variant {
    match v {
        V::F(x) => Variant::from(*x),
        V::B(b) => Variant::from(*b),
        V::S(s) => Variant::from(UAString::from(s.as_str())),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let fault = Fault::parse(&args.scenario).ok_or_else(|| anyhow::anyhow!("unknown scenario '{}'", args.scenario))?;

    // Lab endpoint: no security, anonymous. A real deployment would use SignAndEncrypt
    // and a dedicated read-only account for the advisor.
    let (server, handle) = ServerBuilder::new_anonymous("opcua-ai-lab sim")
        .application_uri("urn:opcua-ai-lab:sim-server")
        .product_uri("urn:opcua-ai-lab:sim-server")
        .host("127.0.0.1")
        .port(args.port)
        .pki_dir("./pki")
        .create_sample_keypair(true)
        .with_node_manager(simple_node_manager(
            NamespaceMetadata { namespace_uri: NAMESPACE_URI.to_owned(), ..Default::default() },
            "plant",
        ))
        .build()
        .map_err(|e| anyhow::anyhow!("server config: {e}"))?;

    let node_manager = handle
        .node_managers()
        .get_of_type::<SimpleNodeManager>()
        .ok_or_else(|| anyhow::anyhow!("no node manager"))?;
    let ns = handle.get_namespace_index(NAMESPACE_URI).ok_or_else(|| anyhow::anyhow!("namespace not registered"))?;

    {
        let address_space = node_manager.address_space();
        let mut space = address_space.write();
        let folder = NodeId::new(ns, "plant");
        space.add_folder(&folder, "Plant", "Plant", &NodeId::objects_folder_id());
        let variables = NODES
            .iter()
            .map(|n| {
                let id = NodeId::new(ns, n.id);
                match n.kind {
                    Kind::Analog { .. } => Variable::new(&id, n.id, n.id, 0.0_f64),
                    Kind::Bool => Variable::new(&id, n.id, n.id, false),
                    Kind::Text => Variable::new(&id, n.id, n.id, UAString::from("")),
                }
            })
            .collect();
        let _ = space.add_variables(variables, &folder);
    }

    let subscriptions = handle.subscriptions().clone();
    let stop = handle.clone();
    let duration = args.duration;
    let note = args.note.clone().unwrap_or_default();
    let fault_at = args.fault_at;
    let mut plant = Plant::new(args.seed, fault, fault_at);

    tokio::spawn(async move {
        let mut last: HashMap<&'static str, (V, StatusCode)> = HashMap::new();
        let mut interval = tokio::time::interval(Duration::from_secs_f64(DT));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let out = plant.step();
            let current_note = if out.t >= fault_at && fault != Fault::None { note.as_str() } else { "" };
            let now = DateTime::now();
            let changed: Vec<(NodeId, DataValue)> = published(&out, current_note)
                .into_iter()
                .filter_map(|(id, v, s)| {
                    if last.get(id).is_some_and(|(lv, ls)| *lv == v && *ls == s) {
                        return None;
                    }
                    let dv = DataValue::new_at_status(variant(&v), now, s);
                    last.insert(id, (v, s));
                    Some((NodeId::new(ns, id), dv))
                })
                .collect();
            if !changed.is_empty() {
                if let Err(e) = node_manager.set_values(&subscriptions, changed.iter().map(|(id, dv)| (id, None, dv.clone()))) {
                    eprintln!("set_values failed: {e}");
                }
            }
            if duration > 0.0 && out.t >= duration {
                stop.cancel();
                break;
            }
        }
    });

    let ctrl_c = handle.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            ctrl_c.cancel();
        }
    });

    eprintln!("sim-server: opc.tcp://127.0.0.1:{}/ scenario={} fault_at={}s", args.port, fault.id(), args.fault_at);
    server.run().await.map_err(|e| anyhow::anyhow!("server stopped: {e}"))?;
    Ok(())
}
