//! The engines that can answer the closed questions.
//!
//! `Rules`   a fixed rule set. Same state in, same bytes out, no network. This is the
//!           reference the others are compared with, and the fallback that is always there.
//! `Jev`     the decision API of TypeSafe AI (`state` + typed `questions` -> typed answers).
//!           The same wire format is served by `stub-ai`, so the pipeline can be exercised
//!           without an account.
//! `OpenAi`  any OpenAI-compatible chat completions endpoint, forced into the same typed
//!           answers through a strict JSON schema.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{anyhow, bail, Context};
use serde_json::{json, Map, Value};

use crate::canon;
use crate::model::{Answer, Answers, Decision, Question, Questions, ACTION_NEEDED, ROOT_CAUSE, SEVERITY};

pub enum Engine {
    Rules,
    Jev(JevEngine),
    OpenAi(OpenAiEngine),
}

impl Engine {
    pub fn name(&self) -> &'static str {
        match self {
            Engine::Rules => "rules",
            Engine::Jev(_) => "jev",
            Engine::OpenAi(_) => "openai",
        }
    }

    pub async fn decide(&self, state: &Value, questions: &Questions) -> anyhow::Result<Decision> {
        match self {
            Engine::Rules => Ok(rules(state)),
            Engine::Jev(e) => e.decide(state, questions).await,
            Engine::OpenAi(e) => e.decide(state, questions).await,
        }
    }
}

// ---------------------------------------------------------------- rules

fn num(state: &Value, node: &str, field: &str) -> f64 {
    state["signals"][node][field].as_f64().unwrap_or(0.0)
}

fn alarms(state: &Value) -> Vec<&str> {
    state["alarms"]["sequence"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x["alarm"].as_str()).collect())
        .unwrap_or_default()
}

/// Evidence weights per cause. Plain arithmetic on the snapshot, nothing else.
pub fn rule_weights(state: &Value) -> BTreeMap<&'static str, f64> {
    let active = alarms(state);
    let has = |a: &str| active.contains(&a);
    let first_out = state["alarms"]["first_out"].as_str().unwrap_or("");

    let running = state["signals"]["pump.running"]["v"].as_bool().unwrap_or(true);
    let pressure = num(state, "pump.discharge_pressure", "v");
    let inflow = num(state, "inlet.flow", "v");
    let outflow = num(state, "outlet.flow", "v");
    let deviation = (num(state, "inlet.valve_cmd", "v") - num(state, "inlet.valve_pos", "v")).abs();
    let level_trend = num(state, "tank.level", "trend_per_min");
    let level_quality = state["signals"]["tank.level"]["q"].as_str().unwrap_or("good");
    let temp = num(state, "tank.temp", "v");
    let temp_trend = num(state, "tank.temp", "trend_per_min");
    let heater = num(state, "heater.power", "v");

    let mut pump = 0.0;
    if !running {
        pump += 6.0;
    }
    if has("pump_fault") {
        pump += 3.0;
    }
    if first_out == "pump_fault" {
        pump += 2.0;
    }

    let mut blockage = 0.0;
    if running && outflow < 7.0 && pressure > 3.5 {
        blockage += 4.0 + ((pressure - 3.5) * 4.0).min(4.0);
    }
    if running && has("pressure_high") {
        blockage += 2.0;
    }
    if running && matches!(first_out, "pressure_high" | "flow_low") {
        blockage += 1.0;
    }

    let mut valve = 0.0;
    if deviation > 10.0 {
        valve += (deviation / 5.0).min(8.0);
    }
    if has("valve_deviation") {
        valve += 3.0;
    }

    let mut frozen = 0.0;
    if level_quality != "good" {
        frozen += 6.0;
    }
    // Flows disagree, yet the level does not move.
    if running && deviation <= 10.0 && (inflow - outflow).abs() > 2.0 && level_trend.abs() < 3.0 {
        frozen += 3.0;
    }

    let mut heat = 0.0;
    if temp > 63.0 && heater > 90.0 {
        heat += 4.0;
    }
    if temp_trend > 6.0 {
        heat += 2.0;
    }
    if has("temp_high") {
        heat += 3.0;
    }

    let any = pump + blockage + valve + frozen + heat;
    let none = if any > 0.0 { 0.5 } else { 4.0 };

    BTreeMap::from([
        ("none", none),
        ("pump_trip", pump),
        ("outlet_blockage", blockage),
        ("inlet_valve_stuck", valve),
        ("level_sensor_frozen", frozen),
        ("heater_runaway", heat),
    ])
}

/// Turns weights into the three bench answers. Also used by `stub-ai`.
pub fn answers_from_weights(weights: &BTreeMap<&'static str, f64>, active_alarms: usize) -> Answers {
    let total: f64 = weights.values().sum();
    let probabilities: BTreeMap<String, f64> =
        weights.iter().map(|(k, w)| (k.to_string(), canon::round(w / total, 4))).collect();
    // Ties break on the key order of the map, which is fixed.
    let (choice, confidence) = probabilities
        .iter()
        .fold(("none".to_string(), -1.0), |best, (k, p)| if *p > best.1 { (k.clone(), *p) } else { best });
    let p_none = probabilities["none"];

    let level = if choice == "none" {
        0
    } else if active_alarms == 0 {
        1
    } else if active_alarms < 3 {
        2
    } else {
        3
    };

    Answers::from([
        (ROOT_CAUSE.to_string(), Answer::Choice { choice, confidence, probabilities }),
        (ACTION_NEEDED.to_string(), Answer::Noul { noul: canon::round(1.0 - p_none, 4) }),
        (
            SEVERITY.to_string(),
            Answer::Score {
                score: f64::from(level),
                confidence: 1.0,
                probabilities: BTreeMap::from([(level.to_string(), 1.0)]),
            },
        ),
    ])
}

pub fn rules(state: &Value) -> Decision {
    Decision {
        model: "rules-1".into(),
        answers: answers_from_weights(&rule_weights(state), alarms(state).len()),
    }
}

// ---------------------------------------------------------------- shared HTTP

fn http(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder().timeout(timeout).build().expect("http client")
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

// ---------------------------------------------------------------- Jev

pub struct JevEngine {
    http: reqwest::Client,
    url: String,
    model: String,
    key: Option<String>,
}

impl JevEngine {
    /// `LAB_JEV_URL`, `LAB_JEV_MODEL` and `JEV_API_KEY` override the defaults. Pin a model
    /// version for anything you intend to replay: a floating alias can move under you.
    pub fn from_env(timeout: Duration) -> JevEngine {
        JevEngine {
            http: http(timeout),
            url: env("LAB_JEV_URL").unwrap_or_else(|| "https://api.typesafe.ai/v1/systemone".into()),
            model: env("LAB_JEV_MODEL").unwrap_or_else(|| "jev-latest".into()),
            key: env("JEV_API_KEY"),
        }
    }

    async fn decide(&self, state: &Value, questions: &Questions) -> anyhow::Result<Decision> {
        let body = json!({"model": self.model, "state": state, "questions": questions});
        let mut req = self.http.post(&self.url).json(&body);
        if let Some(key) = &self.key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.context("decision API unreachable")?;
        let status = resp.status();
        let text = resp.text().await.context("decision API body")?;
        if !status.is_success() {
            bail!("decision API answered {status}: {}", text.chars().take(200).collect::<String>());
        }
        let v: Value = serde_json::from_str(&text).context("decision API returned non-JSON")?;
        let answers: Answers =
            serde_json::from_value(v["answers"].clone()).context("decision API answers have an unexpected shape")?;
        check_answers(questions, &answers)?;
        Ok(Decision { model: v["model"].as_str().unwrap_or(&self.model).to_string(), answers })
    }
}

/// A remote engine is only trusted as far as its answer fits the question it was asked.
pub fn check_answers(questions: &Questions, answers: &Answers) -> anyhow::Result<()> {
    for (key, question) in questions {
        let answer = answers.get(key).ok_or_else(|| anyhow!("no answer for question '{key}'"))?;
        match (question, answer) {
            (Question::Noul { .. }, Answer::Noul { noul }) if (0.0..=1.0).contains(noul) => {}
            (Question::Choice { criteria, .. }, Answer::Choice { choice, .. }) if criteria.contains_key(choice) => {}
            (Question::Score { criteria, .. }, Answer::Score { score, .. })
                if *score >= 0.0 && *score <= (criteria.len() - 1) as f64 => {}
            _ => bail!("answer to '{key}' is outside what the question allows"),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- OpenAI-compatible

pub struct OpenAiEngine {
    http: reqwest::Client,
    base: String,
    model: String,
    key: Option<String>,
    /// Some models refuse `temperature` and `seed`. Learnt on the first 400.
    no_sampling_params: AtomicBool,
}

const SYSTEM_PROMPT: &str = "You are a decision function inside an industrial monitoring system. \
You receive the current state of a process unit, as reported by an OPC UA subscription, and a set of closed questions. \
Answer every question strictly through the response schema. \
For a choice, give a probability for every option; the probabilities sum to 1.";

impl OpenAiEngine {
    /// `OPENAI_API_KEY`, `LAB_LLM_MODEL` and optionally `LAB_LLM_BASE_URL`.
    pub fn from_env(timeout: Duration) -> anyhow::Result<OpenAiEngine> {
        Ok(OpenAiEngine {
            http: http(timeout),
            base: env("LAB_LLM_BASE_URL").unwrap_or_else(|| "https://api.openai.com/v1".into()),
            model: env("LAB_LLM_MODEL").ok_or_else(|| anyhow!("engine openai needs LAB_LLM_MODEL"))?,
            key: env("OPENAI_API_KEY"),
            no_sampling_params: AtomicBool::new(false),
        })
    }

    fn schema(questions: &Questions) -> Value {
        let mut props = Map::new();
        for (key, q) in questions {
            let (fields, required): (Value, Vec<&str>) = match q {
                Question::Noul { .. } => (json!({"noul": {"type": "number"}}), vec!["noul"]),
                Question::Choice { criteria, .. } => {
                    let keys: Vec<&String> = criteria.keys().collect();
                    let probs: Map<String, Value> =
                        keys.iter().map(|k| ((*k).clone(), json!({"type": "number"}))).collect();
                    (
                        json!({
                            "choice": {"type": "string", "enum": keys},
                            "probabilities": {"type": "object", "properties": probs, "required": keys, "additionalProperties": false}
                        }),
                        vec!["choice", "probabilities"],
                    )
                }
                Question::Score { criteria, .. } => (
                    json!({"score": {"type": "integer", "enum": (0..criteria.len()).collect::<Vec<_>>()}}),
                    vec!["score"],
                ),
            };
            props.insert(
                key.clone(),
                json!({"type": "object", "properties": fields, "required": required, "additionalProperties": false}),
            );
        }
        let required: Vec<&String> = questions.keys().collect();
        json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
    }

    fn to_answers(questions: &Questions, raw: &Value) -> anyhow::Result<Answers> {
        let mut answers = Answers::new();
        for (key, q) in questions {
            let a = &raw[key];
            let answer = match q {
                Question::Noul { .. } => Answer::Noul { noul: a["noul"].as_f64().ok_or_else(|| anyhow!("{key}: no noul"))? },
                Question::Choice { .. } => {
                    let probabilities: BTreeMap<String, f64> =
                        serde_json::from_value(a["probabilities"].clone()).unwrap_or_default();
                    let choice = a["choice"].as_str().ok_or_else(|| anyhow!("{key}: no choice"))?.to_string();
                    let confidence = probabilities.get(&choice).copied().unwrap_or(0.0);
                    Answer::Choice { choice, confidence, probabilities }
                }
                Question::Score { .. } => {
                    let score = a["score"].as_f64().ok_or_else(|| anyhow!("{key}: no score"))?;
                    Answer::Score { score, confidence: 0.0, probabilities: BTreeMap::new() }
                }
            };
            answers.insert(key.clone(), answer);
        }
        Ok(answers)
    }

    async fn decide(&self, state: &Value, questions: &Questions) -> anyhow::Result<Decision> {
        let user = canon::canonical(&json!({"state": state, "questions": questions}));
        for _ in 0..2 {
            let mut body = json!({
                "model": self.model,
                "messages": [
                    {"role": "system", "content": SYSTEM_PROMPT},
                    {"role": "user", "content": user}
                ],
                "response_format": {
                    "type": "json_schema",
                    "json_schema": {"name": "answers", "strict": true, "schema": Self::schema(questions)}
                }
            });
            if !self.no_sampling_params.load(Ordering::Relaxed) {
                body["temperature"] = json!(0);
                body["seed"] = json!(7);
            }
            let mut req = self.http.post(format!("{}/chat/completions", self.base)).json(&body);
            if let Some(key) = &self.key {
                req = req.bearer_auth(key);
            }
            let resp = req.send().await.context("model API unreachable")?;
            let status = resp.status();
            let text = resp.text().await.context("model API body")?;
            if status.as_u16() == 400
                && !self.no_sampling_params.load(Ordering::Relaxed)
                && (text.contains("temperature") || text.contains("seed"))
            {
                self.no_sampling_params.store(true, Ordering::Relaxed);
                continue;
            }
            if !status.is_success() {
                bail!("model API answered {status}: {}", text.chars().take(200).collect::<String>());
            }
            let v: Value = serde_json::from_str(&text).context("model API returned non-JSON")?;
            let content = v["choices"][0]["message"]["content"].as_str().ok_or_else(|| anyhow!("no message content"))?;
            let raw: Value = serde_json::from_str(content).context("model content is not JSON")?;
            let answers = Self::to_answers(questions, &raw)?;
            check_answers(questions, &answers)?;
            return Ok(Decision { model: v["model"].as_str().unwrap_or(&self.model).to_string(), answers });
        }
        bail!("model API kept refusing the request")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::bench_questions;

    fn state(pump_running: bool, alarms: &[&str]) -> Value {
        let seq: Vec<Value> = alarms.iter().map(|a| json!({"alarm": a, "t_s": 0.0})).collect();
        json!({
            "signals": {
                "pump.running": {"v": pump_running, "q": "good"},
                "tank.level": {"v": 50.0, "q": "good", "trend_per_min": 0.0},
                "inlet.flow": {"v": 10.0}, "outlet.flow": {"v": if pump_running { 10.0 } else { 0.0 }},
                "inlet.valve_cmd": {"v": 50.0}, "inlet.valve_pos": {"v": 50.0},
                "pump.discharge_pressure": {"v": 3.0}, "tank.temp": {"v": 60.0, "trend_per_min": 0.0},
                "heater.power": {"v": 40.0}
            },
            "alarms": {"first_out": alarms.first(), "sequence": seq}
        })
    }

    fn root(d: &Decision) -> &str {
        match &d.answers[ROOT_CAUSE] {
            Answer::Choice { choice, .. } => choice,
            _ => unreachable!(),
        }
    }

    #[test]
    fn rules_are_a_pure_function_of_the_state() {
        let s = state(false, &["pump_fault", "flow_low"]);
        let a = serde_json::to_string(&rules(&s)).unwrap();
        for _ in 0..50 {
            assert_eq!(a, serde_json::to_string(&rules(&s)).unwrap());
        }
    }

    #[test]
    fn rules_name_the_obvious_cases() {
        assert_eq!(root(&rules(&state(true, &[]))), "none");
        assert_eq!(root(&rules(&state(false, &["pump_fault", "flow_low", "level_high"]))), "pump_trip");
    }

    #[test]
    fn rules_answers_fit_the_questions() {
        check_answers(&bench_questions(), &rules(&state(true, &[])).answers).unwrap();
    }

    #[test]
    fn an_answer_outside_the_closed_list_is_rejected() {
        let mut answers = rules(&state(true, &[])).answers;
        answers.insert(
            ROOT_CAUSE.into(),
            Answer::Choice { choice: "open the drain valve".into(), confidence: 1.0, probabilities: BTreeMap::new() },
        );
        assert!(check_answers(&bench_questions(), &answers).is_err());
    }

    #[test]
    fn openai_schema_closes_every_object() {
        let schema = OpenAiEngine::schema(&bench_questions());
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"][ROOT_CAUSE]["properties"]["choice"]["enum"].as_array().unwrap().len(), 6);
    }
}
