#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Report three-system medians and plot speedups from three serial benchmark passes."""

import argparse
import csv
import json
import math
import statistics
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path



SYSTEMS = ("kernelet", "asterinas", "linux")
RELATIVE = "test/initramfs/src/benchmark"


def sample(directory, system, workload, metric, unit, revision, partial):
    results = []
    for repetition in range(1, 4):
        folder = Path(f"pass-{repetition}") / system / workload
        path = directory / folder
        result = path / "result.json"
        if partial and not result.is_file():
            results.append((None, None, "awaiting a successful run", None))
            continue
        data = json.loads(result.read_text())
        if (data["revision"], data["workload"]) != (revision, workload):
            raise ValueError(f"{folder}: workload identity mismatch")
        if data["status"] != "passed":
            if partial:
                results.append((None, None, f"workload {data['status']}", None))
                continue
            raise ValueError(f"{folder}: workload run incomplete")
        if not (path / "serial.log").is_file():
            raise ValueError(f"{folder}: missing serial log")
        entry = data.get("metrics", {}).get(metric, {})
        value = entry.get("value")
        reason = entry.get("reason") or entry.get("error")
        if value is None:
            reason = reason or "no measurement"
        elif entry.get("unit") != unit:
            raise ValueError(f"{folder}: metric unit differs from its definition")
        elif not math.isfinite(value) or value <= 0:
            reason = "nonpositive or nonfinite measurement"
        if workload.startswith("schbench/") and metric == "p50_rps":
            if any("RPS percentiles" in line and "(0 total samples)" in line
                   for line in (path / "serial.log").read_text(errors="replace").splitlines()):
                reason = "empty schbench RPS histogram"
        results.append((folder, value, reason, data["vcpus"]))
    return results


def collect(directory, tree, partial=False):
    import yaml

    inventory = (directory / "eligible.txt").read_text().splitlines()
    revision = (directory / "revision.txt").read_text().strip()
    if not inventory or len(inventory) != len(set(inventory)):
        raise ValueError("empty or duplicate workload inventory")
    rows = []
    for name in inventory:
        src = tree / RELATIVE / name
        files = sorted(src.glob("bench_result.yaml")) or sorted((src / "bench_results").glob("*.yaml"))
        if not files:
            raise ValueError(f"{src}: missing metric definitions")
        for file in files:
            spec = yaml.safe_load(file.read_text())
            unit = spec["chart"]["unit"]
            higher = spec["alert"]["bigger_is_better"]
            row = {"workload": name, "metric": file.stem, "unit": unit, "higher_is_better": higher}
            results = {}
            cpus = set()
            for system in SYSTEMS:
                samples = sample(directory, system, name, file.stem, unit, revision, partial)
                reasons = [reason for _, _, reason, _ in samples if reason]
                cpus.update(item[3] for item in samples if item[3] is not None)
                row[system] = None if reasons else statistics.median(x[1] for x in samples)
                results[system] = samples
            if len(cpus) > 1:
                raise ValueError(f"{name}: vCPU mismatch {cpus}")
            for system in SYSTEMS[1:]:
                k, base = row["kernelet"], row[system]
                ratio = k / base if k and base else None
                row["ratio_" + system] = ratio
                row["speedup_" + system] = ratio if higher or ratio is None else 1 / ratio
            rows.append((row, results))
    return rows


def panels(rows, limit=22):
    # Keep adjacent members of each workload family together where they fit.
    grouped = {}
    for row, _ in rows:
        grouped.setdefault(row["workload"].split("/")[0], []).append(row)
    chunks = []
    for family in grouped.values():
        if chunks and len(chunks[-1]) + len(family) <= limit:
            chunks[-1].extend(family)
        else:
            chunks.extend(family[start:start + limit] for start in range(0, len(family), limit))
    return chunks


def figures(directory, rows, prefix):
    import matplotlib

    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    from matplotlib.lines import Line2D
    from matplotlib.ticker import FuncFormatter, NullFormatter

    scales = [row["speedup_" + s] for row, _ in rows for s in SYSTEMS[1:]
              if row["speedup_" + s] is not None]
    bound = max(1, math.ceil(max((abs(math.log2(x)) for x in scales), default=0)))
    markers = [("asterinas", "o", "#176b87"), ("linux", "^", "#b65220")]
    files = []
    for n, panel in enumerate(panels(rows), start=1):
        fig, ax = plt.subplots(figsize=(12, 2.2 + .37 * len(panel)))
        ax.set_xscale("log", base=2)
        ax.set_xlim(2**(-bound - .3), 2**(bound + .3))
        # Anchor the tick grid at 1× even when several powers of two separate ticks.
        step = max(1, math.ceil(bound / 5))
        edge = bound // step
        ax.set_xticks([2**(index * step) for index in range(-edge, edge + 1)])
        ax.xaxis.set_major_formatter(FuncFormatter(lambda v, _: f"{v:.3g}×"))
        ax.xaxis.set_minor_formatter(NullFormatter())
        ax.grid(axis="x", color="#d7dde0", linewidth=.6)
        ax.axvline(1, color="#303538", linewidth=1.3)
        labels = []
        for y, row in enumerate(panel):
            label = row["workload"]
            if row["metric"] != "bench_result":
                label += " · " + row["metric"]
            labels.append(label)
            if y % 2 == 0:
                ax.axhspan(y-.5, y+.5, color="#f2f5f6", zorder=-1)
            for i, (system, marker, color) in enumerate(markers):
                pos = y + (i-.5)*.42
                value = row["speedup_" + system]
                if value is None:
                    ax.text(.985, pos, "N/A", color=color, fontsize=7, ha="right",
                            va="center", transform=ax.get_yaxis_transform())
                else:
                    ax.scatter(value, pos, color=color, marker=marker, s=34, zorder=3)
        ax.set_ylim(len(panel)-.5, -.5)
        ax.set_yticks(range(len(panel)), labels, fontsize=8)
        ax.set_xlabel("Kernelet speedup over baseline (higher favors the kernelet)")
        handles = [Line2D([], [], marker=m, color=c, linestyle="", label=t)
                   for (_, m, c), t in zip(markers, ("Standalone Asterinas", "Linux"))]
        ax.legend(handles=handles, loc="lower left", bbox_to_anchor=(0,1), ncol=2, frameon=False)
        fig.tight_layout()
        output = f"{prefix}speedup-{n}.svg"
        fig.savefig(directory / output, bbox_inches="tight")
        plt.close(fig)
        files.append(output)
    return files


def display(value):
    return "N/A" if value is None else f"{value:.6g}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="comparison directory containing eligible.txt")
    parser.add_argument("--tree", type=Path, default=Path(__file__).resolve().parents[3],
                        help="checkout at the measured revision containing benchmark definitions")
    parser.add_argument("--partial", action="store_true",
                        help="write a separate progress report; medians still require three successful runs")
    args = parser.parse_args()
    directory = args.directory
    rows = collect(directory, args.tree, args.partial)
    prefix = "partial-" if args.partial else ""
    figures_list = figures(directory, rows, prefix)
    csv_name = f"{prefix}medians.csv"
    with (directory / csv_name).open("w", newline="") as output:
        writer = csv.DictWriter(output, fieldnames=list(rows[0][0]))
        writer.writeheader()
        writer.writerows(row for row, _ in rows)
    counts = Counter(row["workload"] for row, _ in rows)
    lines = ["# Asterinas kernelet benchmark comparison", ""]
    if args.partial:
        runs = {(row["workload"], system, index)
                for row, samples in rows for system in SYSTEMS
                for index, (folder, *_) in enumerate(samples[system]) if folder is not None}
        moment = datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
        lines += [f"**Progress at {moment}.** {len(runs)}/{9 * len(counts)} successful runs. "
                  "Each median requires all three samples for its system. "
                  "The sample table identifies pending runs and unavailable metrics. "
                  "[Collection log](measure.log) · [Failed attempts](failed-attempts/)", ""]
    else:
        lines += [f"**{len(counts) * 9} successful runs.** Each workload ran three times "
                  "on each of the three systems.", ""]
    lines += [f"{len(counts)} workloads and {len(rows)} metrics. "
             "The table gives medians and raw ratios. The figures invert ratios for lower-is-better metrics. "
             "See the environment and per-workload records for CPU and memory settings. "
             "Boot latency measures the guest’s uptime when the benchmark runs. "
             "Host staging and the enclosing VM’s boot are outside that interval. "
             f"[Environment](environment.json) · [Inventory](inventory.tsv) · [CSV]({csv_name})", ""]
    lines.extend(f"![Kernelet speedup, panel {i}]({name})\n" for i, name in enumerate(figures_list,1))
    lines += ["| Workload and metric | Unit | Better | Kernelet | Asterinas | Linux | K/A | K/L |",
              "|---|---|---|---:|---:|---:|---:|---:|"]
    for row, _ in rows:
        cells = [row["workload"] + (" · " + row["metric"] if row["metric"]!="bench_result" else ""),
                 row["unit"], "Higher" if row["higher_is_better"] else "Lower"]
        cells.extend(display(row[key]) for key in (*SYSTEMS,"ratio_asterinas","ratio_linux"))
        lines.append("| " + " | ".join(cells) + " |")
    lines += ["", "## Individual samples", "",
              "| Workload and metric | System | Run 1 | Run 2 | Run 3 |","|---|---|---|---|---|"]
    for row, samples in rows:
        for system in SYSTEMS:
            entries=[]
            for folder,value,reason,_ in samples[system]:
                value_text = f"N/A ({reason})" if reason else display(value)
                entries.append(f"[{value_text}]({folder}/result.json) · [log]({folder}/serial.log)"
                               if folder is not None else value_text)
            lines.append("| " + " | ".join([row["workload"]+" · "+row["metric"],system,*entries])+" |")
    (directory / f"{prefix}summary.md").write_text("\n".join(lines)+"\n")


if __name__ == "__main__":
    main()
