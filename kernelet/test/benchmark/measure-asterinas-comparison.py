#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Collect three serial samples from each eligible workload on all three systems."""

import argparse
import fcntl
import hashlib
import json
import math
import os
import re
import shlex
import shutil
import subprocess
import sys
import tomllib
from datetime import datetime, timezone
from pathlib import Path



def write_json(path, value):
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(json.dumps(value, indent=2) + "\n")
    tmp.replace(path)


def kernelet_build(source, workload):
    # Older --source checkouts have no ASTER_QEMU_CPU and use their own defaults.
    return subprocess.check_output(
        ["make", "-s", "--no-print-directory", "-C", source / "kernelet",
         f"BENCHMARK={workload}",
         "--eval=print-comparison-build: ; @printf '%s\\n' '$(abspath $(BZIMAGE))' "
         "'$(IMAGE_PROFILE)' '$(KLET_QEMU_CPU)' '$(ASTER_QEMU_CPU)'",
         "print-comparison-build"],
        text=True,
    ).splitlines()


def capture_environment(source, revision, started, guest_sample):
    """Read the binaries and OSDK settings produced by the actual runs."""
    def digest(path):
        with path.open("rb") as stream:
            return hashlib.file_digest(stream, "sha256").hexdigest()

    cpu_data = subprocess.check_output(
        ["lscpu", "--json"], env={**os.environ, "LC_ALL": "C"}, text=True,
    )
    topology = {entry["field"].rstrip(":"): entry["data"] for entry in json.loads(cpu_data)["lscpu"]}
    topology_keys = ("CPU(s)", "Socket(s)", "Core(s) per socket", "Thread(s) per core", "NUMA node(s)")
    bundle_dir = source / "target/osdk/asterinas"
    bundle = tomllib.loads((bundle_dir / "bundle.toml").read_text())
    qemu = bundle["config"]["run"]["qemu"]
    args = shlex.split(qemu["args"])
    # The launcher's staged payloads are the exact images for this guest boot.
    stage = guest_sample / "stage"
    # Older --source checkouts used a fixed 4 GiB VM and at least two vCPUs.
    sample = json.loads((guest_sample / "result.json").read_text())
    bzimage, profile, base_cpu, cpu = kernelet_build(source, sample["workload"])
    linux = Path("/opt/linux_binary_cache/vmlinuz")
    return {
        "started_utc": started,
        "source_revision": revision,
        "host_kernel": subprocess.check_output(["uname", "-srvm"], text=True).strip(),
        "host_cpu": topology["Model name"],
        "host_topology": {key: topology[key] for key in topology_keys if key in topology},
        "cpu_affinity": next(line.split()[1] for line in Path("/proc/self/status").read_text().splitlines()
                             if line.startswith("Cpus_allowed_list:")),
        "host_memory_kib": next(int(line.split()[1]) for line in Path("/proc/meminfo").read_text().splitlines()
                                if line.startswith("MemTotal:")),
        "qemu": subprocess.check_output([qemu["path"], "--version"], text=True).splitlines()[0],
        "kernelet": {
            "profile": profile,
            "image_sha256": digest(stage / "asterinas.image"),
            "endovisor_module_sha256": digest(stage / "modules/endovisor.ko"),
            "enclosing_linux_bzimage_sha256": digest(Path(bzimage)),
            "enclosing_vm_memory_mib": sample.get("outer_memory_mib", 4096),
            "enclosing_vm_cpu": sample.get("outer_cpu", base_cpu + ",+invtsc"),
            "enclosing_vm_machine": sample.get("outer_machine", "QEMU default"),
            "enclosing_vm_vcpus": ("guest vCPU count" if "outer_vcpus" in sample else
                                   "2 for a single guest vCPU, otherwise the guest vCPU count"),
        },
        "asterinas": {
            "profile": bundle["config"]["run"]["build"]["profile"],
            "cpu": args[args.index("-cpu") + 1],
            "kernel_elf_sha256": digest(bundle_dir / bundle["aster_bin"]["path"]),
            "boot": bundle["config"]["run"]["boot"]["method"],
        },
        "linux": {
            "kernel": subprocess.check_output(["file", "-b", linux], text=True).strip(),
            "sha256": digest(linux),
            "cpu": cpu or "Icelake-Server,-pcid,+x2apic",
        },
        "workload_configuration": "pass-N/{kernelet,asterinas,linux}/<suite>/<job>/result.json records each guest's vcpus and memory_mib",
    }


def collect_baselines(source, output, workload, revision):
    import yaml

    bench = source / "test/initramfs/src/benchmark"
    specs = sorted((bench / workload).glob("bench_result.yaml")) or sorted(
        (bench / workload / "bench_results").glob("*.yaml")
    )
    if not specs:
        raise ValueError(f"{workload}: missing metric definitions")
    if (bench / workload / "host.sh").exists():
        raise ValueError(f"{workload}: host-client log capture requires a host backend")
    pair = output / "baselines" / workload
    pair.mkdir(parents=True, exist_ok=True)
    combined = pair / "baseline.log"
    systems = {"asterinas": "aster_result", "linux": "linux_result"}
    for system in systems:
        run = output / system / workload
        run.mkdir(parents=True, exist_ok=True)
        (run / "result.json").unlink(missing_ok=True)
    _, _, _, cpu = kernelet_build(source, workload)
    with combined.open("wb") as log:
        subprocess.run(
            ["timeout", "-k", "15", "1800", "bash", bench / "bench_linux_and_aster.sh", workload],
            env={**os.environ, "BENCHMARK_QEMU_CPU": cpu},
            stdout=log,
            stderr=subprocess.STDOUT,
            cwd=source,
            check=True,
        )
    transcript = combined.read_bytes()
    if b"Benchmark completed successfully." not in transcript:
        raise RuntimeError(f"incomplete native benchmark: {combined}")
    # The upstream runner removes its per-system output on success. Its tee
    # preserves both streams in the transcript, bracketed by these messages.
    aster_start = f"Running benchmark {workload} on Asterinas...".encode()
    linux_start = f"Running benchmark {workload} on Linux...".encode()
    aster_log, linux_log = transcript.split(aster_start, 1)[1].split(linux_start, 1)
    linux_log = linux_log.split(b"Results written to ", 1)[0]
    serial_logs = {"asterinas": aster_log, "linux": linux_log}
    result_lines = re.findall(rb"^Results written to (result_[^\r\n]+)\r?$", transcript, re.M)
    written = {line.decode() for line in result_lines}
    metrics = {system: {} for system in systems}
    configs = []
    for spec in specs:
        if spec.name == "bench_result.yaml":
            metric_path = workload
        else:
            metric_path = str(spec.relative_to(bench).with_suffix(""))
        native_result = "result_" + metric_path.replace("/", "-") + ".json"
        if native_result not in written:
            raise ValueError(f"{combined}: missing upstream metric {native_result}")
        shutil.copyfile(source / native_result, pair / native_result)
        values = json.loads((pair / native_result).read_text())
        definition = yaml.safe_load(spec.read_text())
        unit = definition["chart"]["unit"]
        configs.append(definition.get("runtime_config", {}))
        for system, key in systems.items():
            fields = [v for v in values if v["extra"] == key]
            if len(fields) != 1 or fields[0]["unit"] != unit:
                raise ValueError(f"{native_result}: invalid {system} value or unit")
            value = float(fields[0]["value"])
            if not math.isfinite(value):
                raise ValueError(f"{native_result}: non-finite {system} value")
            metrics[system][spec.stem] = {"value": value, "unit": unit}
    config = next((entry for entry in configs if entry), {})
    memory = str(config.get("mem", "8G"))
    if not re.fullmatch(r"[0-9]+[GM]", memory):
        raise ValueError(f"unsupported baseline memory size {memory}")
    for system in systems:
        run = output / system / workload
        serial = serial_logs[system]
        started = f"Running benchmark: {workload} on {system}".encode()
        if started not in serial or b"The VM is ready for the benchmark." not in serial:
            raise ValueError(f"{combined}: missing {system} workload entry record")
        (run / "serial.log").write_bytes(serial)
        write_json(run / "result.json", {
            "status": "passed",
            "workload": workload,
            "revision": revision,
            "vcpus": int(config.get("smp", 1)),
            "memory_mib": int(memory[:-1]) * (1024 if memory.endswith("G") else 1),
            **({"qemu_cpu": cpu} if cpu else {}),
            "metrics": metrics[system],
        })


def successful(directory, revision):
    result = directory / "result.json"
    if not result.is_file():
        return False
    record = json.loads(result.read_text())
    if record["revision"] != revision:
        raise ValueError(f"revision mismatch in {result}")
    return record["status"] == "passed" and (directory / "serial.log").is_file()


def archive_failure(output, evidence, error):
    # A later attempt must not overwrite the logs for an unsuccessful boot.
    timestamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    archive = output / "failed-attempts" / timestamp / evidence.relative_to(output)
    archive.parent.mkdir(parents=True, exist_ok=True)
    evidence.rename(archive)
    print(f"{error}; archived {archive}", file=sys.stderr, flush=True)


def benchmark_runner(source):
    runner = source / "kernelet/test/benchmark/run-asterinas-benchmarks.py"
    if runner.is_file():
        return runner
    # A comparison can explicitly select a checkout predating the directory move.
    return source / "kernelet/tools/run-asterinas-benchmarks.py"


def collect_workload(source, output, repetition, workload, revision):
    batch = output / f"pass-{repetition}"
    guest_runner = benchmark_runner(source)
    guest_sample = batch / "kernelet" / workload
    passed = True
    if not successful(guest_sample, revision):
        command = [sys.executable, guest_runner, batch / "kernelet", workload]
        run = subprocess.run(command, cwd=source)
        if run.returncode:
            archive_failure(output, guest_sample, f"{workload}: kernelet exit {run.returncode}")
            passed = False
    if not all(successful(batch / system / workload, revision) for system in ("asterinas", "linux")):
        print(f"pass {repetition}, {workload}: running both baselines", flush=True)
        try:
            collect_baselines(source, batch, workload, revision)
        except subprocess.CalledProcessError as error:
            archive_failure(output, batch / "baselines" / workload, error)
            passed = False
    return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument(
        "--last", metavar="WORKLOAD", action="append", default=[],
        help="schedule this workload in all three passes after the others; repeat to defer more",
    )
    parser.add_argument(
        "--source", type=Path, default=Path(__file__).resolve().parents[3],
        help="dedicated benchmark checkout (the baseline runner reinitializes its test disk)",
    )
    args = parser.parse_args()
    output, source = args.output.resolve(), args.source.resolve()
    output.mkdir(parents=True, exist_ok=True)
    started = datetime.now(timezone.utc).isoformat(timespec="seconds")
    guest_runner = benchmark_runner(source)
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=source, text=True).strip()
    with (output / ".measurement.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        inventory = subprocess.check_output([sys.executable, guest_runner, "--list", output], text=True)
        cases = [line.split("\t")[0] for line in inventory.splitlines() if line.endswith("\teligible")]
        if not cases:
            parser.error("no eligible workloads")
        if unknown := set(args.last).difference(cases):
            parser.error(f"unknown or ineligible deferred workloads: {sorted(unknown)}")
        for name, contents in {
            "revision.txt": revision + "\n", "inventory.tsv": inventory,
            "eligible.txt": "\n".join(cases) + "\n",
        }.items():
            path = output / name
            if path.exists() and path.read_text() != contents:
                parser.error(f"existing {name} differs; start a fresh comparison")
            path.write_text(contents)
        # On resume, collect the other workloads in a pass before revisiting
        # one that has already failed in that pass.
        pending = []
        rejected = output / "failed-attempts"
        for repetition in range(1, 4):
            retry = set()
            for path in rejected.glob(f"**/pass-{repetition}/kernelet/*/*/result.json"):
                retry.add(json.loads(path.read_text())["workload"])
            pending.extend((repetition, job) for job in sorted(cases, key=lambda job: job in retry))
        pending.sort(key=lambda pair: pair[1] in args.last)
        environment = output / "environment.json"
        for _ in range(2):
            failed = []
            for repetition, workload in pending:
                batch = output / f"pass-{repetition}"
                if environment.exists() and all(
                    successful(batch / system / workload, revision)
                    for system in ("kernelet", "asterinas", "linux")
                ):
                    continue
                # External builds and tests can take this same exclusive lock
                # between workloads without disturbing measurements.
                with (output / ".workload.lock").open("a") as workload_lock:
                    fcntl.flock(workload_lock, fcntl.LOCK_EX)
                    if not collect_workload(source, output, repetition, workload, revision):
                        failed.append((repetition, workload))
                        continue
                    if not environment.exists():
                        sample = output / f"pass-{repetition}" / "kernelet" / workload
                        write_json(environment, capture_environment(source, revision, started, sample))
            if not failed:
                return 0
            pending = failed
        print(f"Incomplete runs after retry: {pending}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
