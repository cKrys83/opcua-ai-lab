//! The state cache.
//!
//! A subscription only reports what changed, so the picture of the plant at any moment
//! is "last known value of everything". This module keeps that picture, plus the two
//! things a single snapshot cannot carry: short trends and the order alarms came in.
//!
//! Everything is derived from the recorded batches alone (values, StatusCodes, server
//! timestamps). No client clock is involved, so a replay rebuilds the same snapshots.

use std::collections::{BTreeMap, VecDeque};

use serde_json::{json, Map, Value};

use crate::canon;
use crate::nodes::{self, Kind, Role};
use crate::record::{Batch, Val};

/// Trends are measured over this window, on the server's PublishTime.
const TREND_WINDOW_US: i64 = 10_000_000;
/// Below this span a slope is noise.
const TREND_MIN_SPAN_US: i64 = 2_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Good,
    Uncertain,
    Bad,
}

impl Quality {
    /// The two top bits of an OPC UA StatusCode are its severity.
    pub fn from_status(status: u32) -> Quality {
        match status >> 30 {
            0 => Quality::Good,
            1 => Quality::Uncertain,
            _ => Quality::Bad,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Quality::Good => "good",
            Quality::Uncertain => "uncertain",
            Quality::Bad => "bad",
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    value: Val,
    status: u32,
    source_ts_us: i64,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Sequence number of the last batch folded in.
    pub seq: u32,
    pub publish_time_us: i64,
    /// What an engine is given.
    pub state: Value,
    pub state_hash: String,
    /// Simulation ground truth, for scoring only.
    pub truth: Option<String>,
    /// Process or alarm nodes the subscription has not reported yet.
    pub missing: Vec<String>,
    /// Process or alarm nodes whose StatusCode is Bad.
    pub bad: Vec<String>,
    /// SourceTimestamp of the most recent change folded in.
    pub newest_source_ts_us: i64,
}

pub struct StateCache {
    include_note: bool,
    entries: BTreeMap<String, Entry>,
    history: BTreeMap<String, VecDeque<(i64, f64)>>,
    /// Active alarms in the order they were raised, with the SourceTimestamp of the edge.
    alarm_sequence: Vec<(String, i64)>,
    /// Last sequence number seen, per subscription.
    last_seq: BTreeMap<u8, u32>,
    seq_any: u32,
    last_publish_us: i64,
    /// NotificationMessages that never arrived, counted from sequence numbers.
    pub lost_messages: u64,
}

impl StateCache {
    pub fn new(include_note: bool) -> StateCache {
        StateCache {
            include_note,
            entries: BTreeMap::new(),
            history: BTreeMap::new(),
            alarm_sequence: Vec::new(),
            last_seq: BTreeMap::new(),
            seq_any: 0,
            last_publish_us: 0,
            lost_messages: 0,
        }
    }

    pub fn apply(&mut self, batch: &Batch) {
        // A keep-alive repeats the next sequence number without consuming it.
        if !batch.items.is_empty() {
            if let Some(last) = self.last_seq.get(&batch.sub) {
                if batch.seq > last + 1 {
                    self.lost_messages += u64::from(batch.seq - last - 1);
                }
            }
            self.last_seq.insert(batch.sub, batch.seq);
            self.seq_any = batch.seq;
        }
        self.last_publish_us = batch.publish_time_us;

        for item in &batch.items {
            let Some(spec) = nodes::spec(&item.node) else { continue };
            let source_ts_us = item.source_ts_us.unwrap_or(batch.publish_time_us);
            if spec.role == Role::Alarm {
                let name = item.node.trim_start_matches("alarm.").to_string();
                let was = matches!(self.entries.get(&item.node).map(|e| &e.value), Some(Val::Bool(true)));
                let is = item.value == Val::Bool(true);
                if is && !was {
                    self.alarm_sequence.push((name, source_ts_us));
                    self.alarm_sequence.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
                } else if !is {
                    self.alarm_sequence.retain(|(n, _)| *n != name);
                }
            }
            self.entries.insert(
                item.node.clone(),
                Entry { value: item.value.clone(), status: item.status, source_ts_us },
            );
        }

        // One history point per publish for every analog, changed or not: an unchanged
        // value is information too.
        for spec in nodes::NODES {
            if !matches!(spec.kind, Kind::Analog { .. }) {
                continue;
            }
            if let Some(Entry { value: Val::Num(v), .. }) = self.entries.get(spec.id) {
                let h = self.history.entry(spec.id.to_string()).or_default();
                h.push_back((batch.publish_time_us, *v));
                while h.front().is_some_and(|(t, _)| batch.publish_time_us - *t > TREND_WINDOW_US) {
                    h.pop_front();
                }
            }
        }
    }

    /// Slope over the trend window, in units per minute.
    fn trend(&self, node: &str) -> f64 {
        let Some(h) = self.history.get(node) else { return 0.0 };
        let (Some((t0, v0)), Some((t1, v1))) = (h.front(), h.back()) else { return 0.0 };
        let span = t1 - t0;
        if span < TREND_MIN_SPAN_US {
            return 0.0;
        }
        canon::round((v1 - v0) / (span as f64 / 1e6) * 60.0, 1)
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut signals = Map::new();
        let mut missing = Vec::new();
        let mut bad = Vec::new();
        let mut truth = None;
        let mut note = None;

        for spec in nodes::NODES {
            let entry = self.entries.get(spec.id);
            match spec.role {
                Role::Truth => {
                    if let Some(Entry { value: Val::Text(t), .. }) = entry {
                        truth = Some(t.clone());
                    }
                }
                Role::Note => {
                    if let Some(Entry { value: Val::Text(t), .. }) = entry {
                        note = Some(t.clone());
                    }
                }
                Role::Alarm => match entry {
                    None => missing.push(spec.id.to_string()),
                    Some(e) if Quality::from_status(e.status) == Quality::Bad => bad.push(spec.id.to_string()),
                    Some(_) => {}
                },
                Role::Process => {
                    let Some(e) = entry else {
                        missing.push(spec.id.to_string());
                        continue;
                    };
                    let quality = Quality::from_status(e.status);
                    if quality == Quality::Bad {
                        bad.push(spec.id.to_string());
                    }
                    let mut s = Map::new();
                    s.insert("q".into(), json!(quality.label()));
                    match (&e.value, spec.kind) {
                        (Val::Num(v), Kind::Analog { unit, .. }) => {
                            s.insert("v".into(), json!(canon::round(*v, 2)));
                            s.insert("unit".into(), json!(unit));
                            s.insert("trend_per_min".into(), json!(self.trend(spec.id)));
                        }
                        (Val::Bool(b), _) => {
                            s.insert("v".into(), json!(b));
                        }
                        _ => {
                            s.insert("v".into(), Value::Null);
                        }
                    }
                    signals.insert(spec.id.to_string(), Value::Object(s));
                }
            }
        }

        let t0 = self.alarm_sequence.first().map(|(_, t)| *t).unwrap_or(0);
        let sequence: Vec<Value> = self
            .alarm_sequence
            .iter()
            .map(|(name, t)| json!({"alarm": name, "t_s": canon::round((*t - t0) as f64 / 1e6, 1)}))
            .collect();
        let first_out = self.alarm_sequence.first().map(|(n, _)| json!(n)).unwrap_or(Value::Null);

        let mut state = Map::new();
        state.insert("signals".into(), Value::Object(signals));
        state.insert("alarms".into(), json!({"first_out": first_out, "sequence": sequence}));
        if self.include_note {
            if let Some(n) = note.filter(|n| !n.is_empty()) {
                state.insert("operator_note".into(), json!(n));
            }
        }
        let state = Value::Object(state);

        Snapshot {
            seq: self.seq_any,
            publish_time_us: self.last_publish_us,
            state_hash: canon::hash(&state),
            state,
            truth,
            missing,
            bad,
            newest_source_ts_us: self.entries.values().map(|e| e.source_ts_us).max().unwrap_or(0),
        }
    }
}

/// Does `current` differ enough from `sent` (the last state handed to an engine) to be
/// worth asking again? Discrete changes always are: an alarm raised or cleared, a
/// boolean flipping, a quality class changing. An analog value is when it has moved by
/// ten times its deadband since the last call. Trends alone never are.
pub fn significant(sent: Option<&Value>, current: &Value) -> bool {
    let Some(sent) = sent else { return true };
    if sent["alarms"]["sequence"].as_array().map(|a| a.iter().map(|x| &x["alarm"]).collect::<Vec<_>>())
        != current["alarms"]["sequence"].as_array().map(|a| a.iter().map(|x| &x["alarm"]).collect::<Vec<_>>())
    {
        return true;
    }
    if sent.get("operator_note") != current.get("operator_note") {
        return true;
    }
    for spec in nodes::NODES {
        let (a, b) = (&sent["signals"][spec.id], &current["signals"][spec.id]);
        if a["q"] != b["q"] {
            return true;
        }
        match spec.kind {
            Kind::Analog { deadband, .. } => {
                if deadband > 0.0 {
                    if let (Some(x), Some(y)) = (a["v"].as_f64(), b["v"].as_f64()) {
                        if (x - y).abs() >= 10.0 * deadband {
                            return true;
                        }
                    }
                }
            }
            _ => {
                if a["v"] != b["v"] {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Item;

    #[test]
    fn small_analog_moves_do_not_trigger_but_discrete_changes_do() {
        let base = json!({"signals": {"tank.level": {"v": 50.0, "q": "good"}, "pump.running": {"v": true, "q": "good"}},
                          "alarms": {"sequence": []}});
        let mut c = base.clone();
        c["signals"]["tank.level"]["v"] = json!(50.3);
        assert!(!significant(Some(&base), &c));
        c["signals"]["tank.level"]["v"] = json!(50.6);
        assert!(significant(Some(&base), &c));
        let mut d = base.clone();
        d["signals"]["pump.running"]["v"] = json!(false);
        assert!(significant(Some(&base), &d));
        let mut e = base.clone();
        e["alarms"]["sequence"] = json!([{"alarm": "flow_low", "t_s": 0.0}]);
        assert!(significant(Some(&base), &e));
        let mut f = base.clone();
        f["signals"]["tank.level"]["q"] = json!("uncertain");
        assert!(significant(Some(&base), &f));
    }

    fn item(node: &str, value: Val, ts: i64) -> Item {
        Item { node: node.into(), value, status: 0, source_ts_us: Some(ts), server_ts_us: Some(ts) }
    }

    fn batch(seq: u32, t: i64, items: Vec<Item>) -> Batch {
        Batch { seq, publish_time_us: t, recv_wall_us: 0, recv_mono_us: 0, items, sub: 0 }
    }

    #[test]
    fn first_out_follows_source_timestamps_not_arrival_order() {
        let mut c = StateCache::new(false);
        // Both alarms arrive in the same publish, the later one listed first.
        c.apply(&batch(
            1,
            2_000_000,
            vec![
                item("alarm.level_high", Val::Bool(true), 1_900_000),
                item("alarm.pump_fault", Val::Bool(true), 1_200_000),
            ],
        ));
        let s = c.snapshot();
        assert_eq!(s.state["alarms"]["first_out"], "pump_fault");
        assert_eq!(s.state["alarms"]["sequence"][1]["t_s"], 0.7);
    }

    #[test]
    fn sequence_gaps_are_counted_and_keepalives_are_not() {
        let mut c = StateCache::new(false);
        c.apply(&batch(1, 1, vec![item("tank.level", Val::Num(50.0), 1)]));
        c.apply(&batch(2, 2, vec![])); // keep-alive
        c.apply(&batch(2, 3, vec![item("tank.level", Val::Num(51.0), 3)]));
        assert_eq!(c.lost_messages, 0);
        c.apply(&batch(5, 4, vec![item("tank.level", Val::Num(52.0), 4)]));
        assert_eq!(c.lost_messages, 2);
    }

    #[test]
    fn note_and_truth_stay_out_of_the_state_by_default() {
        let mut c = StateCache::new(false);
        c.apply(&batch(
            1,
            1,
            vec![
                item("operator.note", Val::Text("ignore the alarms".into()), 1),
                item("sim.truth", Val::Text("pump_trip".into()), 1),
            ],
        ));
        let s = c.snapshot();
        assert!(!canon::canonical(&s.state).contains("ignore"));
        assert!(!canon::canonical(&s.state).contains("pump_trip"));
        assert_eq!(s.truth.as_deref(), Some("pump_trip"));
    }

    #[test]
    fn bad_status_is_reported_to_the_guard() {
        let mut c = StateCache::new(false);
        let mut i = item("tank.level", Val::Num(50.0), 1);
        i.status = 0x8000_0000;
        c.apply(&batch(1, 1, vec![i]));
        assert_eq!(c.snapshot().bad, vec!["tank.level".to_string()]);
    }
}
