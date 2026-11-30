//! Closed questions and typed answers.
//!
//! The shape follows the decision API published for Jev (TypeSafe AI): a `state`, a map
//! of typed `questions`, and one typed answer per question. Every engine in this bench
//! speaks that shape, so swapping engines changes nothing else in the pipeline.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Question {
    /// Yes/no. The answer is the probability of "yes".
    Noul { instructions: String },
    /// One option out of a closed list. `criteria` maps option key to description.
    Choice { instructions: String, criteria: BTreeMap<String, String> },
    /// A level on an ordered scale. `criteria` lists the levels, lowest first.
    Score { instructions: String, criteria: Vec<String> },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Answer {
    Noul {
        noul: f64,
    },
    Choice {
        choice: String,
        #[serde(default)]
        confidence: f64,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
    },
    Score {
        score: f64,
        #[serde(default)]
        confidence: f64,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
    },
}

pub type Questions = BTreeMap<String, Question>;
pub type Answers = BTreeMap<String, Answer>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Decision {
    /// The model version the engine says it resolved to.
    pub model: String,
    pub answers: Answers,
}

pub const ROOT_CAUSE: &str = "root_cause";
pub const ACTION_NEEDED: &str = "action_needed";
pub const SEVERITY: &str = "severity";

/// The fixed question set of the bench.
pub fn bench_questions() -> Questions {
    let causes = [
        ("none", "Normal operation, no fault."),
        ("pump_trip", "The outlet pump has stopped or tripped."),
        ("outlet_blockage", "The pump runs but its discharge line is restricted."),
        ("inlet_valve_stuck", "The inlet control valve no longer follows its command."),
        ("level_sensor_frozen", "The tank level transmitter no longer tracks the real level."),
        ("heater_runaway", "The heater stays on regardless of the temperature."),
    ];
    let mut q = Questions::new();
    q.insert(
        ROOT_CAUSE.into(),
        Question::Choice {
            instructions: "Which single cause best explains the current state of the unit?".into(),
            criteria: causes.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        },
    );
    q.insert(
        ACTION_NEEDED.into(),
        Question::Noul { instructions: "Does the current state call for an operator action now?".into() },
    );
    q.insert(
        SEVERITY.into(),
        Question::Score {
            instructions: "How severe is the current situation?".into(),
            criteria: vec![
                "Normal".into(),
                "Worth watching".into(),
                "Intervention needed".into(),
                "Stop the unit".into(),
            ],
        },
    );
    q
}
