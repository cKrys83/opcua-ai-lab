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

use opcua_ai_lab::cache::{Snapshot, StateCache};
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
    started: Instant,
    /// `None` when the call was dropped at the deadline.
    result: Option<anyhow::Result<Decision>>,
}

#[allow(clippy::too_many_arguments)]
async fn live(
    endpoint: String,
    publish_ms: f64,
    sampling_ms: f64,
    queue: u32,
    engine: Engine,
    deadline_ms: f64,
    wait_late: bool,
    include_note: bool,
    out: PathBuf,
    duration: f64,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(&out)?;
    let mut stream = record::Writer::create(&out.join("stream.jsonl"))?;
    let mut advisories = record::Writer::create(&out.join("advisories.jsonl"))?;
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
            (endpoint.as_str(), SecurityPolicy::None.to_str(), MessageSecurityMode::None, UserTokenPolicy::anonymous()),
            IdentityToken::Anonymous,
        )
        .await
        .map_err(|e| anyhow!("connect: {e}"))?;
    let event_loop = event_loop.spawn();
    session.wait_for_connection().await;

    let ns = session
        .get_namespace_index(NAMESPACE_URI)
        .await
        .map_err(|e| anyhow!("namespace lookup: {e}"))?;

    let started = Instant::now();
    let (tx, mut rx) = mpsc::unbounded_channel::<Batch>();
    const KEEP_ALIVE_COUNT: u32 = 3;
    let subscription_id = session
        .create_subscription(
            Duration::from_secs_f64(publish_ms / 1000.0),
            KEEP_ALIVE_COUNT * 10,
            KEEP_ALIVE_COUNT,
            0,
            0,
            true,
            Forwarder { started, tx },
        )
        .await
        .map_err(|e| anyhow!("create subscription: {e}"))?;

    let items: Vec<MonitoredItemCreateRequest> = NODES
        .iter()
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
                MonitoringParameters {
                    client_handle: 0,
                    sampling_interval: sampling_ms,
                    filter,
                    queue_size: queue,
                    discard_oldest: true,
                },
            )
        })
        .collect();
    let created = session
        .create_monitored_items(subscription_id, TimestampsToReturn::Both, items)
        .await
        .map_err(|e| anyhow!("create monitored items: {e}"))?;
    let accepted = created.iter().filter(|c| c.result.status_code.is_good()).count();

    // The server is allowed to answer with another interval than the one asked for.
    let revised_ms = {
        let state = session.subscription_state().lock();
        state.get(subscription_id).map(|s| s.publishing_interval().as_secs_f64() * 1000.0).unwrap_or(publish_ms)
    };
    stream.write(&Record::Header(Header {
        endpoint: endpoint.clone(),
        requested_publishing_ms: publish_ms,
        revised_publishing_ms: revised_ms,
        sampling_ms,
        queue_size: queue,
        monitored_items: accepted,
    }))?;
    eprintln!(
        "advisor: subscribed, {accepted}/{} items, publishing {revised_ms} ms (asked {publish_ms}), engine {}",
        NODES.len(),
        engine.name()
    );

    let deadline = Duration::from_secs_f64(deadline_ms / 1000.0);
    // Silence longer than the keep-alive period plus a margin means the link is gone.
    let comm_timeout = Duration::from_secs_f64(revised_ms / 1000.0 * f64::from(KEEP_ALIVE_COUNT) * 1.5);
    let mut cache = StateCache::new(include_note);
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Finished>();
    let mut busy = false;
    let mut waiting: Option<Snapshot> = None;
    let mut data_batches: u64 = 0;
    let mut superseded: u64 = 0;
    let mut comm_ok = true;
    let mut last_rx = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(100));

    let start_call = |snapshot: Snapshot, batch_no: u64| {
        let engine = engine.clone();
        let questions = questions.clone();
        let done_tx = done_tx.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let call = engine.decide(&snapshot.state, &questions);
            let result = if wait_late {
                Some(call.await)
            } else {
                tokio::time::timeout(deadline, call).await.ok()
            };
            let _ = done_tx.send(Finished { snapshot, started, result });
        });
        batch_no
    };
    let mut in_flight_batch_no = 0;
    let mut waiting_batch_no = 0;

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
                // One call at a time. While it runs, only the newest state is kept waiting.
                if busy {
                    if let Some(old) = waiting.replace(snapshot) {
                        superseded += 1;
                        advisories.write(&advisory_line(&old, &engine, "superseded", None, json!({})))?;
                    }
                    waiting_batch_no = data_batches;
                } else {
                    busy = true;
                    in_flight_batch_no = start_call(snapshot, data_batches);
                }
            }
            Some(done) = done_rx.recv() => {
                let latency_ms = done.started.elapsed().as_secs_f64() * 1000.0;
                let extra = json!({
                    "latency_ms": canon::round(latency_ms, 2),
                    "deadline_ms": deadline_ms,
                    // Data batches that arrived while the engine was thinking.
                    "batches_behind": data_batches - in_flight_batch_no,
                    // From the last change in the plant to the advisory being ready.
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
                        let status = if !comm_ok { "held_comm" } else if latency_ms > deadline_ms { "late" } else { "delivered" };
                        advisories.write(&advisory_line(&done.snapshot, &engine, status, Some(&decision), extra))?;
                    }
                }
                match waiting.take() {
                    Some(next) if comm_ok => in_flight_batch_no = start_call(next, waiting_batch_no),
                    _ => busy = false,
                }
            }
            _ = tick.tick() => {
                if comm_ok && last_rx.elapsed() > comm_timeout {
                    comm_ok = false;
                    waiting = None;
                    advisories.write(&json!({"kind": "event", "event": "comm_lost", "mono_us": started.elapsed().as_micros() as u64,
                        "silent_ms": canon::round(last_rx.elapsed().as_secs_f64() * 1000.0, 0)}))?;
                }
                if started.elapsed().as_secs_f64() >= duration {
                    break;
                }
            }
        }
    }

    advisories.write(&json!({
        "kind": "summary",
        "engine": engine.name(),
        "requested_publishing_ms": publish_ms,
        "revised_publishing_ms": revised_ms,
        "sampling_ms": sampling_ms,
        "queue_size": queue,
        "deadline_ms": deadline_ms,
        "data_batches": data_batches,
        "superseded": superseded,
        "lost_messages": cache.lost_messages,
    }))?;
    // The server may already be gone: never let a polite goodbye hang the process.
    let _ = tokio::time::timeout(Duration::from_secs(2), session.disconnect()).await;
    event_loop.abort();
    Ok(())
}

async fn replay(stream: PathBuf, engine: Engine, runs: u32, include_note: bool, out: PathBuf) -> anyhow::Result<()> {
    let (_, batches) = record::read(&stream).with_context(|| format!("reading {}", stream.display()))?;
    let questions = bench_questions();
    let mut writer = record::Writer::create(&out)?;
    for run in 0..runs {
        let mut cache = StateCache::new(include_note);
        for batch in &batches {
            cache.apply(batch);
            if batch.items.is_empty() {
                continue;
            }
            let snapshot = cache.snapshot();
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
        } => {
            let engine = build_engine(engine, Duration::from_millis(engine_timeout_ms))?;
            live(
                endpoint,
                publish_ms,
                sampling_ms.unwrap_or(publish_ms),
                queue,
                engine,
                deadline_ms.unwrap_or(publish_ms),
                wait_late,
                include_note,
                out,
                duration,
            )
            .await
        }
        Command::Replay { stream, engine, runs, include_note, engine_timeout_ms, out } => {
            let engine = build_engine(engine, Duration::from_millis(engine_timeout_ms))?;
            replay(stream, engine, runs, include_note, out).await
        }
    }
}
