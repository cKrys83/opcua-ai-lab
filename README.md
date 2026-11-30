# opcua-ai-lab

A test bench for one question: what does it take to put an AI model next to a PLC
without letting it anywhere near the controls?

The model sits on an **OPC UA subscription**. Once per PublishingInterval it is handed
the state the server just reported and a few **closed questions**. Its answer is an
advisory for a human. It has no way to write to the server: the client in this repo only
uses the subscription services.

```text
simulated plant ─► OPC UA server ─► subscription ─► state cache ─► guard ─► engine ─► advisory
   (seeded)        (async-opcua)     one message      last known     rules    rules / remote      │
                                     per interval     values,                 model               ▼
                                          │           trends,                              advisories.jsonl
                                          ▼           alarm order
                                     stream.jsonl  ◄── replayable, byte for byte
```

Everything on the data path is Rust. Python only reads the result files and draws.

## What "deterministic" is taken to mean

The word covers three different promises, and the bench measures them separately.

1. **Repeatable.** The same recorded state gives the same answer, today and in a year.
2. **On time.** The answer arrives before the next state does, or it is not shown.
3. **Bounded.** Whatever the model says, a fixed layer around it decides what gets through:
   closed questions, answers checked against the closed list, StatusCode and link checks
   before the model is even asked.

## Run it

```sh
cargo test
scripts/bench.sh            # about 6 minutes, no account and no API key needed
python3 analysis/analyze.py # writes out/report.md and out/figures/
```

The remote model is played by `stub_ai`, a local stand-in with adjustable latency,
failures and answer noise. It is the rule engine with a network in front of it. It tells
you how the pipeline behaves, and nothing about how good any real model is.

## Results

`results/` holds the report and figures of the runs behind the article (stand-in model,
then Jev 1.13 through OpenRouter, 29 and 30 November 2026). `scripts/bench.sh` and
`analysis/analyze.py` regenerate them under `out/`. The speed comparison is in sections 9
of `results/report.md` and in `results/figures/speed.png`.

## The three binaries

`sim_server` is an OPC UA server exposing a small process unit (tank, inlet valve, outlet
pump, heater, seven alarms). One fault per run, among `pump_trip`, `outlet_blockage`,
`inlet_valve_stuck`, `level_sensor_frozen`, `heater_runaway`. Three of them end in the
same level-high alarm, one raises no alarm at all.

`advisor live` subscribes, records every NotificationMessage, keeps the cache, applies
the guard and calls an engine. `advisor replay` rebuilds the states from a recording and
asks again, as many times as you like.

`stub_ai` serves the two wire formats the advisor can call.

## Engines

| `--engine` | What it is | Environment |
|---|---|---|
| `rules` | Fixed rules, in process. The reference and the fallback. | none |
| `jev` | The decision API of TypeSafe AI: `state` + typed `questions` in, typed answers out. | `JEV_API_KEY`, `LAB_JEV_URL`, `LAB_JEV_MODEL` |
| `openai` | Any OpenAI-compatible chat completions endpoint, held to the same typed answers by a strict JSON schema. | `OPENAI_API_KEY`, `LAB_LLM_MODEL`, `LAB_LLM_BASE_URL` |

The `jev` engine has been run against Jev 1.13 through OpenRouter, which serves the same
request and response shapes on `https://openrouter.ai/api/v1/systemone`:

```sh
JEV_API_KEY=<openrouter key> scripts/bench.sh jev_latency jev_note jev_repro   # a few cents
```

Pin a model version before any reproducibility run: a floating alias can change under you.

## The fast path

By default the advisor asks the engine once per publish, one call at a time. For speed:

```sh
advisor live --engine jev --publish-ms 1000 --fast-ms 100 \
    --trigger change --heartbeat-ms 1000 --max-inflight 4 --hedge-ms 250 --out out/run
```

- `--fast-ms` opens a second subscription for alarms and discrete states; the analog
  context stays on `--publish-ms`.
- `--trigger change` asks only when the state moved (an alarm, a boolean, a quality class,
  an analog value ten times its deadband away from the last question), and at least
  every `--heartbeat-ms`.
- `--max-inflight` allows parallel calls. An answer about an older state than the one on
  screen is dropped (`stale`).
- `--hedge-ms` sends the same request again when the first has not answered in time; the
  first answer back wins.

`scripts/bench.sh fast event` compares it with plain subscriptions at 1 s, 250 ms and
100 ms, against Jev.

## What the guard does before any model is asked

- A node the subscription has not reported yet: no advisory (`held_incomplete`).
- A process value with a Bad StatusCode: no advisory (`held_quality`). Uncertain is
  passed on, flagged, because it is evidence.
- No message for longer than the keep-alive period: the link is declared lost and
  advisories stop (`comm_lost`).
- One call at a time. While it runs, only the newest state waits (`superseded` for the
  ones it replaced).
- An answer later than the deadline is not shown (`late`, or `timeout` when the call is
  dropped at the deadline).
- An answer outside the closed list is an error, not an advisory.
- Free-text nodes are not part of the state unless `--include-note` says so.

## Limits

- The plant is a toy and the rule engine was written for it. Its scores say the bench
  works, they do not say rules beat models.
- The endpoint is unsecured and anonymous, for a lab on localhost. A real deployment
  means SignAndEncrypt, a dedicated account that can only Browse, Read and Subscribe,
  and a network path that does not let the advisor reach anything else.
- "On time" here is about a 1 s class advisory loop on a general-purpose OS. Nothing in
  this repo is hard real time, and nothing in it should be.
