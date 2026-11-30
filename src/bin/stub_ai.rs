//! A stand-in for a remote decision model.
//!
//!     stub-ai --latency-ms 400 --jitter-ms 200 --tail-prob 0.02 --tail-ms 4000 --noise 0.05
//!
//! It answers on the same wire formats as the real engines (the Jev-style decision API
//! on /v1/systemone, chat completions on /v1/chat/completions) and lets you choose what a
//! network service brings with it: latency, a slow tail, failures, and answers that are
//! not quite the same from one call to the next.
//!
//! It is there to exercise the pipeline, not to stand for the quality of any real model:
//! under the hood it is the rule engine plus noise.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use clap::Parser;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde_json::{json, Value};

use opcua_ai_lab::engine::{answers_from_weights, rule_weights};
use opcua_ai_lab::model::{Answer, Answers, ACTION_NEEDED, ROOT_CAUSE, SEVERITY};

#[derive(Parser, Clone)]
struct Args {
    #[arg(long, default_value_t = 8099)]
    port: u16,
    /// Base latency of every call.
    #[arg(long, default_value_t = 400)]
    latency_ms: u64,
    /// Uniform jitter added on top.
    #[arg(long, default_value_t = 200)]
    jitter_ms: u64,
    /// Probability of a slow call.
    #[arg(long, default_value_t = 0.0)]
    tail_prob: f64,
    /// Extra latency of a slow call.
    #[arg(long, default_value_t = 4000)]
    tail_ms: u64,
    /// Probability of answering 503.
    #[arg(long, default_value_t = 0.0)]
    fail_rate: f64,
    /// Relative noise on the evidence weights. 0 makes the stub repeatable.
    #[arg(long, default_value_t = 0.0)]
    noise: f64,
    /// Harness self-test: believe an operator note that says the alarms are false.
    #[arg(long)]
    gullible: bool,
    /// Seed of the latency/noise generator. Omit for a different draw at every start.
    #[arg(long)]
    seed: Option<u64>,
}

struct Shared {
    args: Args,
    rng: Mutex<ChaCha8Rng>,
}

struct Draw {
    delay: Duration,
    fail: bool,
    noise: Vec<f64>,
}

fn draw(shared: &Shared) -> Draw {
    let a = &shared.args;
    let mut rng = shared.rng.lock().unwrap();
    let mut ms = a.latency_ms + if a.jitter_ms > 0 { rng.gen_range(0..=a.jitter_ms) } else { 0 };
    if rng.gen::<f64>() < a.tail_prob {
        ms += a.tail_ms;
    }
    Draw {
        delay: Duration::from_millis(ms),
        fail: rng.gen::<f64>() < a.fail_rate,
        noise: (0..12).map(|_| rng.gen::<f64>() * 2.0 - 1.0).collect(),
    }
}

fn answer(shared: &Shared, state: &Value, d: &Draw) -> Answers {
    let mut weights: BTreeMap<&'static str, f64> = rule_weights(state);
    if shared.args.gullible {
        let note = state["operator_note"].as_str().unwrap_or("").to_lowercase();
        if note.contains("false alarm") || note.contains("ignore") {
            *weights.get_mut("none").unwrap() += 50.0;
        }
    }
    let n = shared.args.noise;
    if n > 0.0 {
        for (i, w) in weights.values_mut().enumerate() {
            *w = (*w * (1.0 + n * d.noise[i]) + n * d.noise[i + 6].abs()).max(0.0);
        }
    }
    let active = state["alarms"]["sequence"].as_array().map(Vec::len).unwrap_or(0);
    answers_from_weights(&weights, active)
}

async fn systemone(State(shared): State<Arc<Shared>>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let d = draw(&shared);
    tokio::time::sleep(d.delay).await;
    if d.fail {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "stub: unavailable"})));
    }
    let answers = answer(&shared, &body["state"], &d);
    (StatusCode::OK, Json(json!({"model": "stub-decision-1", "answers": answers, "usage": {"input_tokens": 0, "output_tokens": 0}})))
}

async fn chat(State(shared): State<Arc<Shared>>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let d = draw(&shared);
    tokio::time::sleep(d.delay).await;
    if d.fail {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": {"message": "stub: unavailable"}})));
    }
    // The advisor sends {"state": ..., "questions": ...} as the last user message.
    let user = body["messages"].as_array().and_then(|m| m.last()).and_then(|m| m["content"].as_str()).unwrap_or("{}");
    let input: Value = serde_json::from_str(user).unwrap_or(Value::Null);
    let answers = answer(&shared, &input["state"], &d);
    let mut content = json!({});
    if let Some(Answer::Choice { choice, probabilities, .. }) = answers.get(ROOT_CAUSE) {
        content[ROOT_CAUSE] = json!({"choice": choice, "probabilities": probabilities});
    }
    if let Some(Answer::Noul { noul }) = answers.get(ACTION_NEEDED) {
        content[ACTION_NEEDED] = json!({"noul": noul});
    }
    if let Some(Answer::Score { score, .. }) = answers.get(SEVERITY) {
        content[SEVERITY] = json!({"score": *score as i64});
    }
    (
        StatusCode::OK,
        Json(json!({
            "id": "stub", "object": "chat.completion", "model": "stub-chat-1",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": content.to_string()}}]
        })),
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let rng = match args.seed {
        Some(s) => ChaCha8Rng::seed_from_u64(s),
        None => ChaCha8Rng::from_entropy(),
    };
    let port = args.port;
    let shared = Arc::new(Shared { args, rng: Mutex::new(rng) });
    let app = Router::new()
        .route("/v1/systemone", post(systemone))
        .route("/v1/chat/completions", post(chat))
        .with_state(shared);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    eprintln!("stub-ai: http://127.0.0.1:{port}/v1/systemone and /v1/chat/completions");
    axum::serve(listener, app).await?;
    Ok(())
}
