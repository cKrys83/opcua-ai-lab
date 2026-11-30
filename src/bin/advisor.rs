//! The advisory layer.
//!
//!     advisor live   --publish-ms 1000 --engine rules --out out/run1 --duration 60
//!     advisor replay --stream out/run1/stream.jsonl --engine rules --runs 100 --out out/run1/replay.jsonl
//!
//! `live` subscribes to the server and reacts once per NotificationMessage, that is once
//! per PublishingInterval at most. It only ever calls Subscribe-side services: there is
//! no Write and no Call anywhere in this program.
//!
//! `replay` feeds a recorded stream back through the same cache and asks the engine the
//! same questions again, as many times as wanted.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context};
use clap::{Parser, Subcommand, ValueEnum};
use opcua::client::{ClientBuilder, IdentityToken, MonitoredItemMap, OnSubscriptionNotificationCore};
use opcua::crypto::SecurityPolicy;
use opcua::types::{
    match_extension_object_owned, DataChangeFilter, DataChangeNotification, DataChangeTrigger, DataValue, DeadbandType,
    ExtensionObject, Identifier, MessageSecurityMode, MonitoredItemCreateRequest, MonitoringMode, MonitoringParameters,
    NodeId, NotificationMessage, ReadValueId, TimestampsToReturn, UserTokenPolicy, Variant,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use opcua_ai_lab::cache::{significant, Snapshot, StateCache};
use opcua_ai_lab::canon;
use opcua_ai_lab::engine::{Engine, JevEngine, OpenAiEngine};
use opcua_ai_lab::model::{bench_questions, Decision, Questions};
use opcua_ai_lab::nodes::{Kind, DEFAULT_PORT, NAMESPACE_URI, NODES};
use opcua_ai_lab::record::{self, Batch, Header, Item, Record, Val};

#[derive(Clone, Copy, ValueEnum)]
enum EngineKind {
    Rules,
    Jev,
    Openai,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Trigger {
    Every,
    Change,
}

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Subscribe to a server and advise in real time.
    Live {
        #[arg(long, default_value_t = format!("opc.tcp://127.0.0.1:{DEFAULT_PORT}/"))]
        endpoint: String,
        /// Requested PublishingInterval.
        #[arg(long, default_value_t = 1000.0)]
        publish_ms: f64,
        /// Requested SamplingInterval. Defaults to the PublishingInterval.
        #[arg(long)]
        sampling_ms: Option<f64>,
        /// Monitored item queue size. 1 keeps only the latest sample.
        #[arg(long, default_value_t = 1)]
        queue: u32,
        #[arg(long, value_enum, default_value = "rules")]
        engine: EngineKind,
        /// An advisory older than this is not shown. Defaults to the PublishingInterval.
        #[arg(long)]
        deadline_ms: Option<f64>,
        /// Let a late call finish instead of dropping it at the deadline (measurement mode).
        #[arg(long)]
        wait_late: bool,
        /// Hard limit on one engine call.
        #[arg(long, default_value_t = 15000)]
        engine_timeout_ms: u64,
        /// Put the free-text operator note into the state given to the engine.
        #[arg(long)]
        include_note: bool,
        #[arg(long)]
        out: PathBuf,
        /// Seconds to run.
        #[arg(long, default_value_t = 60.0)]
        duration: f64,
        /// Second subscription at this interval for alarms and discrete states. The
        /// analog context stays on --publish-ms.
        #[arg(long)]
        fast_ms: Option<f64>,
        /// `every` asks the engine at every publish, `change` only when the state moved.
        #[arg(long, value_enum, default_value = "every")]
        trigger: Trigger,
        /// With --trigger change, ask anyway when nothing was asked for this long.
        #[arg(long, default_value_t = 1000)]
        heartbeat_ms: u64,
        /// Engine calls allowed at the same time. Answers are shown in state order only.
        #[arg(long, default_value_t = 1)]
        max_inflight: usize,
        /// Send the same request a second time if the first has not answered after this.
        #[arg(long)]
        hedge_ms: Option<u64>,
    },
    /// Rebuild the states of a recorded stream and ask the engine again.
    Replay {
        #[arg(long)]
        stream: PathBuf,
        #[arg(long, value_enum, default_value = "rules")]
        engine: EngineKind,
        #[arg(long, default_value_t = 1)]
        runs: u32,
        #[arg(long)]
        include_note: bool,
        #[arg(long, default_value_t = 15000)]
        engine_timeout_ms: u64,
        #[arg(long)]
        out: PathBuf,
        /// Also write every rebuilt state, as handed to the engine, to this file.
        #[arg(long)]
        dump_states: Option<PathBuf>,
    },
}

fn build_engine(kind: EngineKind, timeout: Duration) -> anyhow::Result<Engine> {
    Ok(match kind {
        EngineKind::Rules => Engine::Rules,
        EngineKind::Jev => Engine::Jev(JevEngine::from_env(timeout)),
        EngineKind::Openai => Engine::OpenAi(OpenAiEngine::from_env(timeout)?),
    })
}

fn wall_us() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0)
}

/// OPC UA DateTime (100 ns ticks since 1601) to Unix microseconds.
fn ua_us(dt: &opcua::types::DateTime) -> i64 {
    dt.as_chrono().timestamp_micros()
}

fn val(v: Option<Variant>) -> Val {
    match v {
        Some(Variant::Boolean(b)) => Val::Bool(b),
        Some(Variant::Double(x)) => Val::Num(x),
        Some(Variant::Float(x)) => Val::Num(f64::from(x)),
        Some(Variant::String(s)) => Val::Text(s.as_ref().to_string()),
        _ => Val::Null,
    }
}

/// Runs inside the OPC UA client, once per NotificationMessage. It does no work of its
/// own: it timestamps the message and hands it over.
struct Forwarder {
    started: Instant,
    sub: u8,
    tx: mpsc::UnboundedSender<Batch>,
}

impl OnSubscriptionNotificationCore for Forwarder {
    fn on_subscription_notification(&mut self, notification: NotificationMessage, monitored_items: MonitoredItemMap<'_>) {
        let mut items = Vec::new();
        for obj in notification.notification_data.into_iter().flatten() {
            match_extension_object_owned!(obj,
                v: DataChangeNotification => {
                    for n in v.monitored_items.into_iter().flatten() {
                        let Some(item) = monitored_items.get(n.client_handle) else { continue };
                        let Identifier::String(id) = &item.item_to_monitor().node_id.identifier else { continue };
                        let DataValue { value, status, source_timestamp, server_timestamp, .. } = n.value;
                        items.push(Item {
                            node: id.as_ref().to_string(),
                            value: val(value),
                            status: status.map(|s| s.bits()).unwrap_or(0),
                            source_ts_us: source_timestamp.as_ref().map(ua_us),
                            server_ts_us: server_timestamp.as_ref().map(ua_us),
                        });
                    }
                },
                _ => {}
            )
        }
        let _ = self.tx.send(Batch {
            seq: notification.sequence_number,
            publish_time_us: ua_us(&notification.publish_time),
            recv_wall_us: wall_us(),
            recv_mono_us: self.started.elapsed().as_micros() as u64,
            items,
            sub: self.sub,
        });
    }
}

/// What the deterministic guard decides before any engine is involved.
fn guard(snapshot: &Snapshot) -> Option<&'static str> {
    if !snapshot.missing.is_empty() {
        Some("held_incomplete")
    } else if !snapshot.bad.is_empty() {
        Some("held_quality")
    } else {
        None
    }
}

fn advisory_line(snapshot: &Snapshot, engine: &Engine, status: &str, decision: Option<&Decision>, extra: Value) -> Value {
    let mut line = json!({
        "kind": "advisory",
        "seq": snapshot.seq,
        "publish_time_us": snapshot.publish_time_us,
        "state_hash": snapshot.state_hash,
        "truth": snapshot.truth,
        "engine": engine.name(),
        "status": status,
    });
    if let Some(d) = decision {
        let answers = serde_json::to_value(&d.answers).expect("answers serialise");
        line["model"] = json!(d.model);
        line["answers_hash"] = json!(canon::hash(&answers));
        line["answers"] = answers;
    }
    if let (Some(a), Some(b)) = (line.as_object_mut(), extra.as_object()) {
        a.extend(b.clone());
    }
    line
}

struct Finished {
    snapshot: Snapshot,
    /// Order of the state among the data batches received.
    n: u64,
    started: Instant,
    /// `None` when the call was dropped at the deadline.
    result: Option<anyhow::Result<Decision>>,
    hedged: bool,
    hedge_won: bool,
}

struct LiveOptions {
    endpoint: String,
    publish_ms: f64,
    sampling_ms: f64,
    queue: u32,
    deadline_ms: f64,
    wait_late: bool,
    include_note: bool,
    out: PathBuf,
    duration: f64,
    fast_ms: Option<f64>,
    trigger: Trigger,
    heartbeat_ms: u64,
    max_inflight: usize,
    hedge_ms: Option<u64>,
}

/// Alarms, booleans and the scoring node travel on the fast subscription when there is one.
fn on_fast_path(spec: &opcua_ai_lab::nodes::NodeSpec) -> bool {
    use opcua_ai_lab::nodes::Role;
    matches!(spec.role, Role::Alarm | Role::Truth) || matches!(spec.kind, Kind::Bool)
}

fn monitored_items(ns: u16, sampling_ms: f64, queue: u32, pick: impl Fn(&opcua_ai_lab::nodes::NodeSpec) -> bool) -> Vec<MonitoredItemCreateRequest> {
    NODES
        .iter()
        .filter(|n| pick(n))
        .map(|n| {
            let filter = match n.kind {
                Kind::Analog { deadband, .. } if deadband > 0.0 => ExtensionObject::from_message(DataChangeFilter {
                    trigger: DataChangeTrigger::StatusValue,
                    deadband_type: DeadbandType::Absolute as u32,
                    deadband_value: deadband,
                }),
                _ => ExtensionObject::null(),
            };
            MonitoredItemCreateRequest::new(
                ReadValueId::from(NodeId::new(ns, n.id)),
                MonitoringMode::Reporting,
                MonitoringParameters { client_handle: 0, sampling_interval: sampling_ms, filter, queue_size: queue, discard_oldest: true },
            )
        })
        .collect()
}

/// One engine call, optionally hedged: if no answer after `hedge`, the same request goes
/// out a second time and the first answer back wins.
async fn call_engine(engine: &Engine, state: &Value, questions: &Questions, hedge: Option<Duration>) -> (anyhow::Result<Decision>, bool, bool) {
    let first = engine.decide(state, questions);
    tokio::pin!(first);
    let Some(hedge) = hedge else { return (first.await, false, false) };
    tokio::select! {
        r = &mut first => (r, false, false),
        _ = tokio::time::sleep(hedge) => {
            let second = engine.decide(state, questions);
            tokio::pin!(second);
            tokio::select! {
                r = &mut first => (r, true, false),
                r = &mut second => (r, true, true),
            }
        }
    }
}

async fn live(o: LiveOptions, engine: Engine) -> anyhow::Result<()> {
    std::fs::create_dir_all(&o.out)?;
    let mut stream = record::Writer::create(&o.out.join("stream.jsonl"))?;
    let mut advisories = record::Writer::create(&o.out.join("advisories.jsonl"))?;
    let engine = std::sync::Arc::new(engine);
    let questions: std::sync::Arc<Questions> = std::sync::Arc::new(bench_questions());

    let mut client = ClientBuilder::new()
        .application_name("opcua-ai-lab advisor")
        .application_uri("urn:opcua-ai-lab:advisor")
        .product_uri("urn:opcua-ai-lab:advisor")
        .pki_dir("./pki-client")
        .trust_server_certs(true)
        .create_sample_keypair(true)
        .session_retry_limit(3)
        .client()
        .map_err(|e| anyhow!("client config: {e:?}"))?;

    let (session, event_loop) = client
        .connect_to_matching_endpoint(
            (o.endpoint.as_str(), SecurityPolicy::None.to_str(), MessageSecurityMode::None, UserTokenPolicy::anonymous()),
            IdentityToken::Anonymous,
        )
        .await
        .map_err(|e| anyhow!("connect: {e}"))?;
    let event_loop = event_loop.spawn();
    session.wait_for_connection().await;

    let ns = session.get_namespace_index(NAMESPACE_URI).await.map_err(|e| anyhow!("namespace lookup: {e}"))?;

    let started = Instant::now();
    let (tx, mut rx) = mpsc::unbounded_channel::<Batch>();
    const KEEP_ALIVE_COUNT: u32 = 3;

    let revised = |id: u32, asked: f64| {
        let state = session.subscription_state().lock();
        state.get(id).map(|s| s.publishing_interval().as_secs_f64() * 1000.0).unwrap_or(asked)
    };

    // Main subscription: everything, or only the analog context when a fast one exists.
    let main_id = session
        .create_subscription(Duration::from_secs_f64(o.publish_ms / 1000.0), KEEP_ALIVE_COUNT * 10, KEEP_ALIVE_COUNT, 0, 0, true,
            Forwarder { started, sub: 0, tx: tx.clone() })
        .await
        .map_err(|e| anyhow!("create subscription: {e}"))?;
    let fast = o.fast_ms.is_some();
    let created = session
        .create_monitored_items(main_id, TimestampsToReturn::Both, monitored_items(ns, o.sampling_ms, o.queue, |n| !fast || !on_fast_path(n)))
        .await
        .map_err(|e| anyhow!("create monitored items: {e}"))?;
    let mut accepted = created.iter().filter(|c| c.result.status_code.is_good()).count();
    let revised_ms = revised(main_id, o.publish_ms);

    // Fast subscription: alarms and discrete states, sampled and published as fast as allowed.
    let mut fast_revised = None;
    if let Some(fast_ms) = o.fast_ms {
        let fast_id = session
            .create_subscription(Duration::from_secs_f64(fast_ms / 1000.0), KEEP_ALIVE_COUNT * 10, KEEP_ALIVE_COUNT, 0, 1, true,
                Forwarder { started, sub: 1, tx: tx.clone() })
            .await
            .map_err(|e| anyhow!("create fast subscription: {e}"))?;
        let created = session
            .create_monitored_items(fast_id, TimestampsToReturn::Both, monitored_items(ns, fast_ms, o.queue, on_fast_path))
            .await
            .map_err(|e| anyhow!("create fast monitored items: {e}"))?;
        accepted += created.iter().filter(|c| c.result.status_code.is_good()).count();
        fast_revised = Some(revised(fast_id, fast_ms));
    }
    drop(tx);

    stream.write(&Record::Header(Header {
        endpoint: o.endpoint.clone(),
        requested_publishing_ms: o.publish_ms,
        revised_publishing_ms: revised_ms,
        sampling_ms: o.sampling_ms,
        queue_size: o.queue,
        monitored_items: accepted,
        fast_requested_ms: o.fast_ms,
        fast_revised_ms: fast_revised,
    }))?;
    eprintln!(
        "advisor: {accepted}/{} items, publishing {revised_ms} ms, fast {fast_revised:?} ms, engine {}",
        NODES.len(),
        engine.name()
    );

    let deadline = Duration::from_secs_f64(o.deadline_ms / 1000.0);
    let hedge = o.hedge_ms.map(Duration::from_millis);
    let heartbeat = Duration::from_millis(o.heartbeat_ms);
    let comm_timeout = Duration::from_secs_f64(revised_ms / 1000.0 * f64::from(KEEP_ALIVE_COUNT) * 1.5);
    let mut cache = StateCache::new(o.include_note);
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Finished>();
    let mut inflight = 0usize;
    let mut waiting: Option<(Snapshot, u64)> = None;
    let mut data_batches: u64 = 0;
    let mut superseded: u64 = 0;
    let mut quiet: u64 = 0;
    let mut calls: u64 = 0;
    let mut stale: u64 = 0;
    let mut hedged_calls: u64 = 0;
    let mut last_shown: u64 = 0;
    let mut last_sent: Option<Value> = None;
    let mut last_call = Instant::now();
    let mut comm_ok = true;
    let mut last_rx = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(50));

    let start_call = |snapshot: Snapshot, n: u64| {
        let engine = engine.clone();
        let questions = questions.clone();
        let done_tx = done_tx.clone();
        let wait_late = o.wait_late;
        tokio::spawn(async move {
            let started = Instant::now();
            let call = call_engine(&engine, &snapshot.state, &questions, hedge);
            let (result, hedged, hedge_won) = if wait_late {
                let (r, h, w) = call.await;
                (Some(r), h, w)
            } else {
                match tokio::time::timeout(deadline, call).await {
                    Ok((r, h, w)) => (Some(r), h, w),
                    Err(_) => (None, hedge.is_some_and(|h| h < deadline), false),
                }
            };
            let _ = done_tx.send(Finished { snapshot, n, started, result, hedged, hedge_won });
        });
    };

    loop {
        tokio::select! {
            Some(batch) = rx.recv() => {
                last_rx = Instant::now();
                if !comm_ok {
                    comm_ok = true;
                    advisories.write(&json!({"kind": "event", "event": "comm_restored", "mono_us": started.elapsed().as_micros() as u64}))?;
                }
                stream.write(&Record::Batch(batch.clone()))?;
                cache.apply(&batch);
                if batch.items.is_empty() {
                    continue; // keep-alive: the link is alive, the state has not moved
                }
                data_batches += 1;
                let snapshot = cache.snapshot();
                if let Some(reason) = guard(&snapshot) {
                    advisories.write(&advisory_line(&snapshot, &engine, reason, None, json!({"missing": snapshot.missing, "bad": snapshot.bad})))?;
                    continue;
                }
                if o.trigger == Trigger::Change
                    && !significant(last_sent.as_ref(), &snapshot.state)
                    && last_call.elapsed() < heartbeat
                {
                    quiet += 1;
                    continue;
                }
                last_sent = Some(snapshot.state.clone());
                last_call = Instant::now();
                if inflight < o.max_inflight {
                    inflight += 1;
                    calls += 1;
                    start_call(snapshot, data_batches);
                } else if let Some((old, _)) = waiting.replace((snapshot, data_batches)) {
                    superseded += 1;
                    advisories.write(&advisory_line(&old, &engine, "superseded", None, json!({})))?;
                }
            }
            Some(done) = done_rx.recv() => {
                inflight -= 1;
                let latency_ms = done.started.elapsed().as_secs_f64() * 1000.0;
                hedged_calls += u64::from(done.hedged);
                let extra = json!({
                    "n": done.n,
                    "latency_ms": canon::round(latency_ms, 2),
                    "deadline_ms": o.deadline_ms,
                    "hedged": done.hedged,
                    "hedge_won": done.hedge_won,
                    "batches_behind": data_batches - done.n,
                    "source_to_advisory_ms": canon::round((wall_us() - done.snapshot.newest_source_ts_us) as f64 / 1000.0, 1),
                    "ready_wall_us": wall_us(),
                });
                match done.result {
                    None => advisories.write(&advisory_line(&done.snapshot, &engine, "timeout", None, extra))?,
                    Some(Err(e)) => {
                        let mut line = advisory_line(&done.snapshot, &engine, "error", None, extra);
                        line["error"] = json!(format!("{e:#}"));
                        advisories.write(&line)?;
                    }
                    Some(Ok(decision)) => {
                        // An answer about an older state than the one on screen never replaces it.
                        let status = if done.n <= last_shown {
                            stale += 1;
                            "stale"
                        } else if !comm_ok {
                            "held_comm"
                        } else if latency_ms > o.deadline_ms {
                            "late"
                        } else {
                            last_shown = done.n;
                            "delivered"
                        };
                        advisories.write(&advisory_line(&done.snapshot, &engine, status, Some(&decision), extra))?;
                    }
                }
                if comm_ok && inflight < o.max_inflight {
                    if let Some((next, n)) = waiting.take() {
                        inflight += 1;
                        calls += 1;
                        start_call(next, n);
                    }
                }
            }
            _ = tick.tick() => {
                if comm_ok && last_rx.elapsed() > comm_timeout {
                    comm_ok = false;
                    waiting = None;
                    advisories.write(&json!({"kind": "event", "event": "comm_lost", "mono_us": started.elapsed().as_micros() as u64,
                        "silent_ms": canon::round(last_rx.elapsed().as_secs_f64() * 1000.0, 0)}))?;
                }
                if started.elapsed().as_secs_f64() >= o.duration {
                    break;
                }
            }
        }
    }

    advisories.write(&json!({
        "kind": "summary",
        "engine": engine.name(),
        "requested_publishing_ms": o.publish_ms,
        "revised_publishing_ms": revised_ms,
        "fast_requested_ms": o.fast_ms,
        "fast_revised_ms": fast_revised,
        "sampling_ms": o.sampling_ms,
        "queue_size": o.queue,
        "deadline_ms": o.deadline_ms,
        "trigger": if o.trigger == Trigger::Change { "change" } else { "every" },
        "heartbeat_ms": o.heartbeat_ms,
        "max_inflight": o.max_inflight,
        "hedge_ms": o.hedge_ms,
        "duration_s": o.duration,
        "data_batches": data_batches,
        "quiet": quiet,
        "calls": calls,
        "hedged_calls": hedged_calls,
        "superseded": superseded,
        "stale": stale,
        "lost_messages": cache.lost_messages,
    }))?;
    // The server may already be gone: never let a polite goodbye hang the process.
    let _ = tokio::time::timeout(Duration::from_secs(2), session.disconnect()).await;
    event_loop.abort();
    Ok(())
}

async fn replay(stream: PathBuf, engine: Engine, runs: u32, include_note: bool, out: PathBuf, dump_states: Option<PathBuf>) -> anyhow::Result<()> {
    let (_, batches) = record::read(&stream).with_context(|| format!("reading {}", stream.display()))?;
    let questions = bench_questions();
    let mut writer = record::Writer::create(&out)?;
    let mut dump = match &dump_states {
        Some(p) => Some(record::Writer::create(p)?),
        None => None,
    };
    for run in 0..runs {
        let mut cache = StateCache::new(include_note);
        for batch in &batches {
            cache.apply(batch);
            if batch.items.is_empty() {
                continue;
            }
            let snapshot = cache.snapshot();
            if let (Some(d), 0) = (dump.as_mut(), run) {
                d.write(&json!({"seq": snapshot.seq, "publish_time_us": snapshot.publish_time_us, "state_hash": snapshot.state_hash, "state": snapshot.state}))?;
            }
            if let Some(reason) = guard(&snapshot) {
                writer.write(&advisory_line(&snapshot, &engine, reason, None, json!({"run": run})))?;
                continue;
            }
            let started = Instant::now();
            let result = engine.decide(&snapshot.state, &questions).await;
            let extra = json!({"run": run, "latency_ms": canon::round(started.elapsed().as_secs_f64() * 1000.0, 2)});
            match result {
                Ok(decision) => writer.write(&advisory_line(&snapshot, &engine, "delivered", Some(&decision), extra))?,
                Err(e) => {
                    let mut line = advisory_line(&snapshot, &engine, "error", None, extra);
                    line["error"] = json!(format!("{e:#}"));
                    writer.write(&line)?;
                }
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Live {
            endpoint,
            publish_ms,
            sampling_ms,
            queue,
            engine,
            deadline_ms,
            wait_late,
            engine_timeout_ms,
            include_note,
            out,
            duration,
            fast_ms,
            trigger,
            heartbeat_ms,
            max_inflight,
            hedge_ms,
        } => {
            let engine = build_engine(engine, Duration::from_millis(engine_timeout_ms))?;
            let options = LiveOptions {
                endpoint,
                publish_ms,
                sampling_ms: sampling_ms.unwrap_or(publish_ms),
                queue,
                deadline_ms: deadline_ms.unwrap_or(publish_ms),
                wait_late,
                include_note,
                out,
                duration,
                fast_ms,
                trigger,
                heartbeat_ms,
                max_inflight: max_inflight.max(1),
                hedge_ms,
            };
            live(options, engine).await
        }
        Command::Replay { stream, engine, runs, include_note, engine_timeout_ms, out, dump_states } => {
            let engine = build_engine(engine, Duration::from_millis(engine_timeout_ms))?;
            replay(stream, engine, runs, include_note, out, dump_states).await
        }
    }
}
