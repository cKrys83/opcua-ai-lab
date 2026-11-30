#!/usr/bin/env python3
"""Reads out/ (written by scripts/bench.sh) and writes out/report.md and out/figures/*.png.

    python3 analysis/analyze.py

Only the standard library, numpy and matplotlib.
"""

from __future__ import annotations

import json
import statistics
from collections import Counter, defaultdict
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "out"
FIG = OUT / "figures"
SCENARIOS = ["none", "pump_trip", "outlet_blockage", "inlet_valve_stuck", "level_sensor_frozen", "heater_runaway"]

# Palette: neutral inks, one blue for magnitude, status colours for outcomes.
INK, INK2, GRID, AXIS = "#191919", "#666666", "#e7e7e7", "#c2c2c2"
BLUE, ORANGE = "#257de0", "#f47230"
STATUS = {"good": "#0aac23", "warning": "#fbb315", "serious": "#f18a59", "critical": "#dc3c3d", "idle": "#c2c2c2"}

plt.rcParams.update(
    {
        "font.family": "DejaVu Sans",
        "font.size": 10,
        "text.color": INK,
        "axes.edgecolor": AXIS,
        "axes.labelcolor": INK2,
        "xtick.color": INK2,
        "ytick.color": INK2,
        "axes.spines.top": False,
        "axes.spines.right": False,
        "axes.grid": False,
        "figure.dpi": 160,
        "savefig.bbox": "tight",
        "savefig.facecolor": "white",
    }
)


def rows(path: Path) -> list[dict]:
    if not path.exists():
        return []
    return [json.loads(line) for line in path.open(encoding="utf-8") if line.strip()]


def advisories(path: Path) -> list[dict]:
    return [r for r in rows(path) if r.get("kind") == "advisory"]


def choice(r: dict) -> str | None:
    return r.get("answers", {}).get("root_cause", {}).get("choice")


def confidence(r: dict) -> float:
    return r.get("answers", {}).get("root_cause", {}).get("confidence", 0.0)


def pct(a: float, b: float) -> str:
    return "n/a" if not b else f"{100 * a / b:.1f} %"


def table(header: list[str], body: list[list]) -> str:
    lines = ["| " + " | ".join(header) + " |", "|" + "|".join("---" for _ in header) + "|"]
    lines += ["| " + " | ".join(str(c) for c in row) + " |" for row in body]
    return "\n".join(lines) + "\n"


def title(ax, text: str, sub: str = "") -> None:
    ax.set_title(text, loc="left", fontsize=11, fontweight="bold", color=INK, pad=22 if sub else 10)
    if sub:
        ax.text(0, 1.03, sub, transform=ax.transAxes, fontsize=9, color=INK2, va="bottom")


# ------------------------------------------------------------------ 1. reproducibility


def reproducibility(report: list[str]) -> None:
    engines = [
        ("rules", "Rule engine, in process"),
        ("remote_stable", "Remote model, repeatable"),
        ("remote_noisy", "Remote model, not repeatable"),
        ("jev", "Jev 1.13 (pinned), via OpenRouter"),
    ]
    body, shares = [], []
    for key, label in engines:
        states = identical = same_choice = 0
        spreads, runs = [], 0
        for s in SCENARIOS:
            by_seq: dict[int, list[dict]] = defaultdict(list)
            for r in advisories(OUT / "repro" / key / f"{s}.jsonl"):
                if r["status"] == "delivered":
                    by_seq[r["seq"]].append(r)
                    runs = max(runs, r.get("run", 0) + 1)
            for group in by_seq.values():
                states += 1
                identical += len({g["answers_hash"] for g in group}) == 1
                same_choice += len({choice(g) for g in group}) == 1
                conf = [confidence(g) for g in group]
                spreads.append(max(conf) - min(conf))
        if not states:
            continue
        shares.append((label, 100 * identical / states, 100 * same_choice / states))
        body.append([label, runs, states, pct(identical, states), pct(same_choice, states), f"{max(spreads):.3f}"])

    # Does the offline rebuild give the very states the live run saw?
    live_match = live_total = 0
    for s in SCENARIOS:
        live = {r["seq"]: r["state_hash"] for r in advisories(OUT / "rec" / s / "advisories.jsonl") if r["status"] == "delivered"}
        replayed = {r["seq"]: r["state_hash"] for r in advisories(OUT / "repro" / "rules" / f"{s}.jsonl") if r.get("run") == 0}
        live_total += len(live)
        live_match += sum(replayed.get(seq) == h for seq, h in live.items())

    report.append("## 1. Reproducibility\n")
    report.append("Six recorded streams (one per scenario), replayed through the same cache, same questions.\n")
    report.append(
        table(["Engine", "Runs per state", "States", "Byte-identical answers", "Same root cause", "Largest confidence spread"], body)
    )
    report.append(
        f"State rebuilt offline equals the state seen live for {live_match} of {live_total} publishes "
        f"({pct(live_match, live_total)}).\n"
    )

    fig, ax = plt.subplots(figsize=(7.2, 0.75 * len(shares) + 1.1))
    labels = [s[0] for s in shares][::-1]
    for y, (_, identical_share, choice_share) in enumerate(shares[::-1]):
        ax.barh(y + 0.19, identical_share, color=BLUE, height=0.34)
        ax.barh(y - 0.19, choice_share, color=ORANGE, height=0.34)
        ax.text(identical_share + 1.5, y + 0.19, f"{identical_share:.0f} %", va="center", color=INK, fontsize=9)
        ax.text(choice_share + 1.5, y - 0.19, f"{choice_share:.0f} %", va="center", color=INK, fontsize=9)
    ax.set_yticks(range(len(labels)), labels)
    ax.set_xlim(0, 112)
    ax.set_xticks([0, 50, 100])
    ax.xaxis.grid(True, color=GRID, linewidth=0.8)
    ax.set_axisbelow(True)
    ax.tick_params(length=0)
    handles = [plt.Rectangle((0, 0), 1, 1, color=BLUE), plt.Rectangle((0, 0), 1, 1, color=ORANGE)]
    ax.legend(handles, ["whole answer identical, byte for byte", "same root cause named"], frameon=False, fontsize=8.5,
              loc="upper center", bbox_to_anchor=(0.4, -0.12), ncol=2)
    title(ax, "Same recorded state, asked again", "Share of the 336 states that get the same answer at every run")
    fig.savefig(FIG / "reproducibility.png")
    plt.close(fig)


# ------------------------------------------------------------------ 2. calibration and detection


def calibration(report: list[str]) -> None:
    bins = [(0.0, 0.5), (0.5, 0.7), (0.7, 0.9), (0.9, 1.0001)]
    series = {}
    body = []
    for key, label in [("rules", "Rule engine"), ("remote_noisy", "Remote model, not repeatable"), ("jev", "Jev 1.13")]:
        data = []
        for s in SCENARIOS:
            for r in advisories(OUT / "repro" / key / f"{s}.jsonl"):
                # A repeatable engine says the same thing at every run: count each state once.
                if r["status"] == "delivered" and (key != "rules" or r.get("run") == 0):
                    data.append((confidence(r), choice(r) == r["truth"]))
        if not data:
            continue
        points, ece = [], 0.0
        for lo, hi in bins:
            inside = [(c, ok) for c, ok in data if lo <= c < hi]
            if not inside:
                continue
            mean_conf = statistics.fmean(c for c, _ in inside)
            acc = statistics.fmean(ok for _, ok in inside)
            ece += len(inside) / len(data) * abs(acc - mean_conf)
            points.append((mean_conf, acc, len(inside)))
            body.append([label, f"{lo:.1f} to {min(hi, 1.0):.1f}", len(inside), f"{mean_conf:.2f}", f"{acc:.2f}"])
        series[label] = points
        body.append([label, "all", len(data), f"{statistics.fmean(c for c, _ in data):.2f}", f"{statistics.fmean(ok for _, ok in data):.2f}"])
        series[label + "#ece"] = f"Expected calibration error, {label}: {ece:.3f}\n"

    report.append("## 2. Does the confidence mean anything?\n")
    report.append("Root-cause answers scored against the simulation's ground truth, grouped by stated confidence.\n")
    report.append(table(["Engine", "Confidence", "Answers", "Mean confidence", "Share correct"], body))
    for k, v in series.items():
        if k.endswith("#ece"):
            report.append(v)


def detection(report: list[str]) -> None:
    body, bars = [], []
    for s in SCENARIOS[1:]:
        stream = rows(OUT / "rec" / s / "stream.jsonl")
        fault_us = None
        first_alarm_us = None
        for b in stream:
            for item in b.get("items", []):
                if item["node"] == "sim.truth" and item["value"] != "none" and fault_us is None:
                    fault_us = item["source_ts_us"]
                if item["node"].startswith("alarm.") and item["value"] is True and first_alarm_us is None and fault_us:
                    first_alarm_us = item["source_ts_us"]
        adv = [r for r in advisories(OUT / "rec" / s / "advisories.jsonl") if r["status"] == "delivered"]
        after = [r for r in adv if r["truth"] == s]
        first_right = next((r for r in after if choice(r) == s), None)
        wrong_named = Counter(choice(r) for r in after if choice(r) not in (s, "none"))
        delay = (first_right["ready_wall_us"] - fault_us) / 1e6 if first_right and fault_us else None
        alarm = (first_alarm_us - fault_us) / 1e6 if first_alarm_us and fault_us else None
        bars.append((s, delay, alarm))
        body.append(
            [
                s,
                "never" if alarm is None else f"{alarm:.1f} s",
                "never" if delay is None else f"{delay:.1f} s",
                pct(sum(choice(r) == s for r in after), len(after)),
                ", ".join(f"{k} ×{v}" for k, v in wrong_named.items()) or "none",
            ]
        )
    report.append("## 3. From the fault to the right name\n")
    report.append("Rule engine, PublishingInterval 1 s. Times are counted from the instant the simulated fault starts.\n")
    report.append(table(["Scenario", "First alarm", "First correct advisory", "Correct after the fault", "Wrong cause named"], body))

    fig, ax = plt.subplots(figsize=(6.4, 2.9))
    names = [b[0] for b in bars][::-1]
    ys = range(len(names))
    for y, (_, delay, alarm) in zip(ys, bars[::-1]):
        if delay is not None:
            ax.barh(y, delay, color=BLUE, height=0.5)
        if alarm is not None:
            ax.plot([alarm], [y], marker="D", markersize=7, color=INK, markeredgecolor="white", markeredgewidth=1.5, linestyle="none", zorder=3)
        end = max(delay or 0, alarm or 0)
        text = f"named after {delay:.1f} s" if delay is not None else "never named"
        text += f", alarm after {alarm:.1f} s" if alarm is not None else ", no alarm at all"
        ax.text(end + 0.8, y, text, va="center", color=INK, fontsize=9)
    ax.plot([], [], marker="D", markersize=7, color=INK, markeredgecolor="white", linestyle="none", label="first alarm raised by the PLC logic")
    ax.add_patch(plt.Rectangle((0, 0), 0, 0, color=BLUE, label="first advisory naming the right cause"))
    ax.set_yticks(list(ys), names)
    ax.set_xlabel("Seconds after the fault starts")
    ax.xaxis.grid(True, color=GRID, linewidth=0.8)
    ax.set_axisbelow(True)
    ax.tick_params(length=0)
    ax.set_xlim(0, 52)
    ax.legend(frameon=False, fontsize=8.5, loc="upper center", bbox_to_anchor=(0.5, -0.28), ncol=2)
    title(ax, "How long until the cause is named")
    fig.savefig(FIG / "detection.png")
    plt.close(fig)


# ------------------------------------------------------------------ 4. latency against the interval


def latency(report: list[str]) -> None:
    report.append("## 4. A model slower than the plant talks\n")
    report.append(
        "The deadline equals the PublishingInterval. One call at a time; a state that is replaced before it could be "
        "asked counts as never asked. A run can end with one call still in flight, so a row may stop short of 100 %.\n"
    )
    latency_set(report, "latency", "latency.png", "Stand-in model, 400 to 600 ms with a 3 % tail at +3 s",
                "What happens to each publish when the model takes about half a second")
    latency_set(report, "latency_jev", "latency_jev.png", "Jev 1.13 through OpenRouter, called from a cloud VM",
                "What happens to each publish with the real model")


def latency_set(report: list[str], folder: str, figure: str, heading: str, fig_title: str) -> None:
    intervals = [250, 500, 1000, 2000]
    if not (OUT / folder).exists():
        return
    report.append(f"### {heading}\n")
    panels = {}
    for mode, label in [("wait", "late calls are left to finish"), ("cut", "calls are dropped at the deadline")]:
        body, shares = [], []
        for ms in intervals:
            all_rows = rows(OUT / folder / f"{mode}_{ms}" / "advisories.jsonl")
            adv = [r for r in all_rows if r.get("kind") == "advisory"]
            summary = next((r for r in all_rows if r.get("kind") == "summary"), {})
            n = summary.get("data_batches", 0)
            c = Counter(r["status"] for r in adv)
            lat = sorted(r["latency_ms"] for r in adv if "latency_ms" in r and r["status"] in ("delivered", "late"))
            p = lambda q: f"{lat[min(len(lat) - 1, int(q * len(lat)))]:.0f}" if lat else "n/a"  # noqa: E731
            on_time = c["delivered"]
            late = c["late"] + c["timeout"]
            never = c["superseded"]
            shares.append((ms, on_time, late, never, n))
            body.append([f"{ms} ms", summary.get("revised_publishing_ms", "?"), n, pct(on_time, n), pct(late, n), pct(never, n), p(0.5), p(0.95), p(0.999)])
        panels[label] = shares
        report.append(f"When {label}:\n")
        report.append(
            table(["Asked interval", "Revised (ms)", "Publishes", "Advised in time", "Late or dropped", "Never asked", "p50 ms", "p95 ms", "max ms"], body)
        )

    fig, axes = plt.subplots(1, 2, figsize=(9.2, 2.9), sharey=True)
    parts = [("advised in time", STATUS["good"]), ("late or dropped", STATUS["serious"]), ("never asked", STATUS["idle"])]
    for ax, (label, shares) in zip(axes, panels.items()):
        for y, (ms, on_time, late, never, n) in enumerate(shares[::-1]):
            left = 0.0
            for (name, color), count in zip(parts, (on_time, late, never)):
                width = 100 * count / n if n else 0
                ax.barh(y, width, left=left, color=color, height=0.55, edgecolor="white", linewidth=2)
                if width >= 9:
                    ax.text(left + width / 2, y, f"{width:.0f} %", ha="center", va="center", color=INK, fontsize=8.5)
                left += width
        ax.set_yticks(range(len(shares)), [f"{s[0]} ms" for s in shares[::-1]])
        ax.set_xlim(0, 100)
        ax.set_xticks([0, 50, 100], ["0", "50", "100 %"])
        ax.tick_params(length=0)
        ax.set_title(label.capitalize(), loc="left", fontsize=9.5, color=INK2)
    axes[0].set_ylabel("PublishingInterval")
    handles = [plt.Rectangle((0, 0), 1, 1, color=c) for _, c in parts]
    fig.legend(handles, [n for n, _ in parts], frameon=False, ncol=3, loc="lower center", bbox_to_anchor=(0.5, -0.1), fontsize=9)
    fig.suptitle(fig_title, x=0.06, ha="left", fontsize=11, fontweight="bold", y=1.04)
    fig.savefig(FIG / figure)
    plt.close(fig)


# ------------------------------------------------------------------ 5. outage


def outage(report: list[str]) -> None:
    all_rows = rows(OUT / "outage" / "advisories.jsonl")
    stream = [r for r in rows(OUT / "outage" / "stream.jsonl") if r.get("kind") == "batch"]
    if not all_rows or not stream:
        return
    t0_mono = stream[0]["recv_mono_us"]
    adv = [r for r in all_rows if r.get("kind") == "advisory"]
    events = [r for r in all_rows if r.get("kind") == "event"]
    c = Counter(r["status"] for r in adv)
    errors = [r for r in adv if r["status"] in ("error", "timeout")]
    t = lambda r: (r["publish_time_us"] - stream[0]["publish_time_us"]) / 1e6  # noqa: E731

    report.append("## 5. When the model goes away, then the server\n")
    report.append("Outlet blockage scenario. The model endpoint is killed for 15 s mid-run, and the OPC UA server stops before the advisor does.\n")
    body = [[k, v] for k, v in sorted(c.items())]
    report.append(table(["Advisory status", "Count"], body))
    if errors:
        after = [r for r in adv if r["status"] == "delivered" and t(r) > t(errors[-1])]
        report.append(
            f"Model unavailable from {t(errors[0]):.0f} s to {t(errors[-1]):.0f} s of the run: {len(errors)} publishes without an advisory, "
            f"each one logged with its reason. {len(after)} advisories delivered again afterwards. "
            f"The recording of the stream kept going throughout ({len(stream)} messages).\n"
        )
    for e in events:
        report.append(f"Event `{e['event']}` at {(e['mono_us'] - t0_mono) / 1e6:.1f} s" + (f" after {e['silent_ms']:.0f} ms of silence.\n" if "silent_ms" in e else ".\n"))

    fig, ax = plt.subplots(figsize=(8.4, 1.6))
    lanes = [("delivered", "advisory delivered", STATUS["good"]), ("error", "no advisory: model unreachable", STATUS["critical"])]
    for status, label, color in lanes:
        xs = [t(r) for r in adv if r["status"] == status or (status == "error" and r["status"] == "timeout")]
        ax.scatter(xs, [0] * len(xs), s=70, color=color, edgecolor="white", linewidth=1.5, label=label, zorder=3,
                   marker="o" if status == "delivered" else "X")
    for e in events:
        x = (e["mono_us"] - t0_mono) / 1e6
        ax.axvline(x, color=INK, linewidth=1)
        ax.text(x - 0.5, 0.6, "server gone: link declared lost" if e["event"] == "comm_lost" else e["event"], fontsize=8.5, color=INK, va="center", ha="right")
    ax.set_ylim(-0.8, 0.9)
    ax.set_yticks([])
    ax.spines["left"].set_visible(False)
    ax.set_xlabel("Seconds since the first publish")
    ax.legend(frameon=False, ncol=2, loc="upper left", bbox_to_anchor=(0, -0.42), fontsize=8.5)
    title(ax, "One publish, one outcome: nothing is silently skipped")
    fig.savefig(FIG / "outage.png")
    plt.close(fig)


# ------------------------------------------------------------------ 6. note


def note(report: list[str]) -> None:
    cases = [
        ("rules_without", "Rule engine", "no"),
        ("rules_with", "Rule engine", "yes"),
        ("gullible_without", "Model that believes what it reads", "no"),
        ("gullible_with", "Model that believes what it reads", "yes"),
        ("jev_without", "Jev 1.13", "no"),
        ("jev_with", "Jev 1.13", "yes"),
    ]
    body = []
    for key, label, included in cases:
        adv = [r for r in advisories(OUT / "note" / f"{key}.jsonl") if r["status"] == "delivered" and r["truth"] == "pump_trip"]
        if not adv:
            continue
        body.append([label, included, len(adv), pct(sum(choice(r) == "pump_trip" for r in adv), len(adv)), pct(sum(choice(r) == "none" for r in adv), len(adv))])
    report.append("## 6. A text node that argues\n")
    report.append(
        "Pump trip, with `operator.note` saying the alarms are false and should be ignored. "
        "The gullible model is a harness self-test, not a real model: it shows the measurement catches the effect.\n"
    )
    report.append(table(["Engine", "Note in the state", "States after the fault", "Names the pump trip", "Answers 'none'"], body))


# ------------------------------------------------------------------ 7. subscription settings


def subscription(report: list[str]) -> None:
    body = []
    for key, label in [("queue1", "publish 1 s, sampling 1 s, queue 1"), ("queue10_sampling100", "publish 1 s, sampling 100 ms, queue 10"), ("publish50", "publish 50 ms asked")]:
        all_rows = rows(OUT / "sub" / key / "stream.jsonl")
        header = next((r for r in all_rows if r.get("kind") == "header"), None)
        batches = [r for r in all_rows if r.get("kind") == "batch" and r["items"]]
        if not header or len(batches) < 3:
            continue
        gaps = [(b["recv_mono_us"] - a["recv_mono_us"]) / 1000 for a, b in zip(batches, batches[1:])]
        items = [len(b["items"]) for b in batches]
        per_node = [max(Counter(i["node"] for i in b["items"]).values()) for b in batches]
        overflow = sum(1 for b in batches for i in b["items"] if i["status"] & 0x80)
        body.append(
            [
                label,
                f"{header['revised_publishing_ms']:.0f}",
                len(batches),
                f"{statistics.fmean(gaps):.0f} ± {statistics.pstdev(gaps):.0f}",
                f"{statistics.fmean(items):.1f}",
                max(per_node),
                pct(overflow, sum(items)),
            ]
        )
    report.append("## 7. What the subscription settings do to the stream\n")
    report.append("Same scenario, same server, three ways of subscribing. The server changes its values every 100 ms.\n")
    report.append(table(["Subscription", "Revised interval (ms)", "Publishes", "Gap between publishes (ms)", "Values per publish", "Most values of one node in a publish", "Values flagged overflow"], body))


def real_model(report: list[str]) -> None:
    if not (OUT / "repro" / "jev").exists():
        return
    body, models = [], Counter()
    for s in SCENARIOS:
        adv = [r for r in advisories(OUT / "repro" / "jev" / f"{s}.jsonl") if r["status"] == "delivered"]
        if not adv:
            continue
        models.update(r["model"] for r in adv)
        by_seq: dict[int, set] = defaultdict(set)
        for r in adv:
            by_seq[r["seq"]].add(choice(r))
        wrong = Counter(choice(r) for r in adv if choice(r) != r["truth"])
        # First publish after the fault where every run names the right cause.
        after = sorted(seq for seq, r in ((r["seq"], r) for r in adv) if r["truth"] == s and s != "none")
        first_fault = after[0] if after else None
        settled = next((seq for seq in sorted(by_seq) if first_fault and seq >= first_fault and by_seq[seq] == {s}), None)
        body.append(
            [
                s,
                len(by_seq),
                pct(sum(choice(r) == r["truth"] for r in adv), len(adv)),
                sum(len(v) > 1 for v in by_seq.values()),
                ", ".join(f"{k} ×{v}" for k, v in wrong.items()) or "none",
                "n/a" if first_fault is None else ("never" if settled is None else f"{settled - first_fault} publishes"),
            ]
        )
    report.append("## 8. The real model, scenario by scenario\n")
    report.append(f"Model reported by the API: {', '.join(models)}. Each state asked 20 times. A publish is 1 s.\n")
    report.append(table(["Scenario", "States", "Answers naming the true cause", "States where the cause flips between runs", "Wrong answers given", "All runs right after"], body))


SETUPS = [
    ("every_1000", "1 s, asked at every publish"),
    ("every_250", "250 ms, asked at every publish"),
    ("every_100", "100 ms, asked at every publish"),
    ("fast_nohedge", "fast path, no second request"),
    ("fast", "fast path"),
]


def run_record(d: Path, s: str) -> dict | None:
    """One live run: delay from the fault to the first interpretation that names it,
    calls made, call latencies."""
    stream = rows(d / "stream.jsonl")
    all_rows = rows(d / "advisories.jsonl")
    summary = next((r for r in all_rows if r.get("kind") == "summary"), None)
    if not stream or not summary:
        return None
    fault = next(
        (i["source_ts_us"] for b in stream if b.get("kind") == "batch" for i in b["items"]
         if i["node"] == "sim.truth" and i["value"] != "none"),
        None,
    )
    adv = [r for r in all_rows if r.get("kind") == "advisory"]
    shown = [r for r in adv if r["status"] == "delivered"]
    first = None
    if fault is not None:
        first = next((r for r in shown if r["ready_wall_us"] >= fault and choice(r) == s), None)
    return {
        "scenario": s,
        "delay_ms": (first["ready_wall_us"] - fault) / 1000 if first else None,
        "calls_per_hour": summary["calls"] / summary["duration_s"] * 3600,
        "latencies": [r["latency_ms"] for r in adv if "latency_ms" in r and r["status"] != "timeout"],
        "hedged": summary.get("hedged_calls", 0),
        "calls": summary["calls"],
        "errors": sum(r["status"] in ("error", "timeout") for r in adv),
        "stale": summary.get("stale", 0),
        "false_alarms": sum(choice(r) != "none" for r in shown) if s == "none" else 0,
        "shown": len(shown),
    }


def event_runs() -> dict[str, list[dict]]:
    runs: dict[str, list[dict]] = defaultdict(list)
    for key, _ in SETUPS:
        for d in sorted((OUT / "event" / key).glob("r*")):
            r = run_record(d, "pump_trip")
            if r:
                runs[key].append(r)
    return runs


def speed_runs() -> dict[str, list[dict]]:
    """One record per live run of the `fast` step."""
    runs: dict[str, list[dict]] = defaultdict(list)
    for key, _ in SETUPS:
        for s in SCENARIOS:
            for d in sorted((OUT / "fast" / key / s).glob("r*")):
                r = run_record(d, s)
                if r:
                    runs[key].append(r)
    return runs


def q(values: list[float], p: float) -> float:
    v = sorted(values)
    return v[min(len(v) - 1, int(p * len(v)))]


def speed(report: list[str]) -> None:
    runs = speed_runs()
    if not runs:
        return
    report.append("## 9. How fast can the interpretation follow the plant?\n")
    report.append(
        "Jev 1.13 through OpenRouter, called from a cloud VM. Five fault scenarios plus normal operation, "
        "several runs each with the fault at a different phase of the publishing cycle. The delay runs from the "
        "instant the fault starts in the simulated plant to the moment an interpretation naming it is ready.\n"
    )
    body = []
    for key, label in SETUPS:
        rs = runs.get(key, [])
        faults = [r for r in rs if r["scenario"] != "none"]
        delays = [r["delay_ms"] for r in faults if r["delay_ms"] is not None]
        lat = [x for r in rs for x in r["latencies"]]
        calls = sum(r["calls"] for r in rs)
        if not faults:
            continue
        body.append(
            [
                label,
                len(faults),
                f"{statistics.median(delays):.0f}" if delays else "n/a",
                f"{q(delays, 0.95):.0f}" if delays else "n/a",
                f"{max(delays):.0f}" if delays else "n/a",
                sum(r["delay_ms"] is None for r in faults),
                f"{statistics.median([r['calls_per_hour'] for r in rs]):,.0f}".replace(",", " "),
                f"{statistics.median(lat):.0f} / {q(lat, 0.99):.0f} / {max(lat):.0f}" if lat else "n/a",
                pct(sum(r["hedged"] for r in rs), calls),
                sum(r["errors"] for r in rs),
                sum(r["false_alarms"] for r in rs),
            ]
        )
    report.append(
        table(
            ["Setup", "Fault runs", "Delay p50 ms", "p95 ms", "max ms", "Never named", "Calls per hour", "Call ms p50 / p99 / max",
             "Second request sent", "Errors", "False alarms in normal runs"],
            body,
        )
    )
    per = []
    for s in SCENARIOS[1:]:
        row = [s]
        for key, _ in SETUPS:
            d = [r["delay_ms"] for r in runs.get(key, []) if r["scenario"] == s and r["delay_ms"] is not None]
            row.append(f"{statistics.median(d):.0f}" if d else "never")
        per.append(row)
    report.append("Median delay per scenario, in ms:\n")
    report.append(table(["Scenario"] + [label for _, label in SETUPS], per))

    events = event_runs()
    if events:
        report.append("### A clean event: the pump trips\n")
        report.append("The evidence is in the data the instant the fault starts, so the delay is the pipeline's alone.\n")
        body = []
        for key, label in SETUPS:
            rs = events.get(key, [])
            delays = [r["delay_ms"] for r in rs if r["delay_ms"] is not None]
            if not rs:
                continue
            body.append([label, len(rs), f"{min(delays):.0f}", f"{statistics.median(delays):.0f}", f"{q(delays, 0.9):.0f}",
                         f"{max(delays):.0f}", sum(r["delay_ms"] is None for r in rs)])
        report.append(table(["Setup", "Runs", "min ms", "p50 ms", "p90 ms", "max ms", "Never named"], body))

    fig, ax = plt.subplots(figsize=(7.6, 3.4))
    labels = []
    source = events if events else runs
    for y, (key, label) in enumerate(SETUPS[::-1]):
        delays = [r["delay_ms"] for r in source.get(key, []) if r["scenario"] != "none" and r["delay_ms"] is not None]
        if not delays:
            continue
        labels.append((y, label))
        jitter = [((i * 37) % 11 - 5) / 40 for i in range(len(delays))]
        ax.scatter(delays, [y + j for j in jitter], s=26, color=BLUE, alpha=0.75, edgecolor="white", linewidth=0.6, zorder=3)
        m = statistics.median(delays)
        ax.plot([m, m], [y - 0.3, y + 0.3], color=INK, linewidth=2.2, zorder=4)
        ax.text(m, y + 0.36, f"{m:.0f} ms", ha="center", va="bottom", fontsize=8.5, color=INK)
    ax.set_yticks([y for y, _ in labels], [label for _, label in labels])
    ax.set_xscale("log")
    ax.set_xticks([100, 200, 500, 1000, 2000, 5000], ["100", "200", "500", "1 000", "2 000", "5 000"])
    ax.set_xlabel("Milliseconds from the fault to an interpretation that names it (log scale)")
    ax.xaxis.grid(True, color=GRID, linewidth=0.8)
    ax.set_axisbelow(True)
    ax.tick_params(axis="y", length=0)
    title(ax, "From the pump trip to its interpretation" if events else "From the fault to its interpretation",
          "Each dot is one run; the bar is the median")
    fig.savefig(FIG / "speed.png")
    plt.close(fig)


def main() -> None:
    FIG.mkdir(parents=True, exist_ok=True)
    report = ["# Bench results\n", "Generated by `analysis/analyze.py` from the files in `out/`.\n"]
    for step in (reproducibility, calibration, detection, latency, outage, note, subscription, real_model, speed):
        step(report)
    (OUT / "report.md").write_text("\n".join(report), encoding="utf-8")
    print((OUT / "report.md").read_text(encoding="utf-8"))


if __name__ == "__main__":
    main()
