#!/usr/bin/env python3
"""Comprehensive benchmark suite for CPS core operations.

Measures wall time, CPU time, peak RSS, storage I/O, HTTP request counts and
transferred bytes, and on-disk footprints across:

  - Publisher & mirror: publish, deploy (first / unchanged / incremental),
    refresh, verify_repository, replicate (first / unchanged), sync_index
    (first / unchanged), sync_payloads (first / unchanged)
  - Transactions: plan_install, fetch_install, apply_install, plan_upgrade,
    fetch_upgrade, apply_upgrade
  - Verification & queries: verify_full, verify_quick, verify_pristine,
    query_list, query_info, query_owns, query_contents

Run on a real filesystem (e.g., Btrfs/ext4 via --work) to include realistic
flush and metadata costs:

    cargo build --release --bin cps --example mirror-server
    python3 tests/benchmark-suite.py --cps old/cps --cps target/release/cps \\
        --work ~/.cache/cps-bench

With --repository, benchmarks a reflinked copy of an existing repository:

    python3 tests/benchmark-suite.py --cps old/cps --cps target/release/cps \\
        --repository /path/to/repo --publisher canopa \\
        --install system/canopa-base --work ~/.cache/cps-bench-canopa
"""

import argparse
import ctypes
import json
import math
import os
from pathlib import Path
import random
import shutil
import socket
import subprocess
import sys
import tempfile
import time

PUBLISHER = "bench"
MEDIAN = 8 * 1024
SPREAD = 2.0
LARGEST = 16 * 1024 * 1024

_LIBC = ctypes.CDLL(None)
_SYNCFS = getattr(_LIBC, "syncfs", None)
if _SYNCFS is not None:
    _SYNCFS.argtypes = [ctypes.c_int]
    _SYNCFS.restype = ctypes.c_int


def sync_dir_fs(path):
    """Flush only the filesystem backing `path`, avoiding stalls from other mounts."""
    if _SYNCFS is not None:
        fd = os.open(path, os.O_RDONLY)
        try:
            if _SYNCFS(fd) == 0:
                return
        finally:
            os.close(fd)
    os.sync()


def dir_stats(path):
    """Return (file_count, total_bytes) recursively under `path`."""
    count = 0
    total = 0
    if not path.exists():
        return 0, 0
    for root, _, files in os.walk(path):
        for name in files:
            try:
                st = os.lstat(os.path.join(root, name))
            except OSError:
                continue
            count += 1
            total += st.st_size
    return count, total


def package(proto, number, files, version, rng, dep_count=2):
    """Write the files of one package with realistic dependencies and return its manifest."""
    name = f"pkg-{number:05}"
    directory = proto / "usr/share/bench" / name
    directory.mkdir(parents=True, exist_ok=True)
    lines = [
        'schema-version 1 kind="package-manifest"\n',
        f'package "bench/{name}" publisher="{PUBLISHER}" version="{version}.0.0-0" '
        f'summary="Benchmark package {number}" {{\n',
    ]
    if number > 0:
        targets = sorted({int(number * rng.random() ** 2) for _ in range(dep_count)})
        for target in targets:
            lines.append(f'    require "bench/pkg-{target:05}"\n')
    for index in range(files):
        size = min(LARGEST, int(rng.lognormvariate(math.log(MEDIAN), SPREAD)))
        # Mix compressible text with low-entropy repeating blocks like real headers/scripts/bins.
        if size <= 64 * 1024:
            seed = rng.randbytes(min(size // 4 + 16, 1024)).hex()
            header = f"{name} {index} {version}\n"
            body = (seed * ((size // max(1, len(seed))) + 1))[:max(0, size - len(header))]
            content = header + body
        else:
            content = f"{name} {index} {version}\n" + rng.randbytes(size // 2).hex()
        (directory / str(index)).write_text(content)
        lines.append(f'    file "usr/share/bench/{name}/{index}" mode="0644"\n')
    lines.append("}\n")
    manifest = proto.parent / f"{name}-{version}.kdl"
    manifest.write_text("".join(lines))
    return manifest


def certificate(directory):
    """Create a private CA and a certificate for localhost."""
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=directory, check=True, capture_output=True)
    new_key = ("-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes")
    openssl("req", "-x509", *new_key, "-keyout", "ca.key", "-out", "ca.pem", "-days", "2",
            "-subj", "/CN=cps-bench")
    openssl("req", "-x509", *new_key, "-keyout", "server.key", "-out", "server.pem", "-days", "2",
            "-subj", "/CN=localhost", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-addext", "subjectAltName=DNS:localhost", "-addext", "basicConstraints=CA:FALSE")


def evict(tree):
    """Drop the page cache of a tree's files. They must be flushed already."""
    for directory, _, names in os.walk(tree):
        for name in names:
            try:
                file = os.open(os.path.join(directory, name), os.O_RDONLY | os.O_NOFOLLOW)
            except OSError:
                continue
            os.posix_fadvise(file, 0, 0, os.POSIX_FADV_DONTNEED)
            os.close(file)


def read_mirror_stats(stats_port):
    """Fetch and reset request/byte counters from mirror-server."""
    if not stats_port:
        return None
    with socket.create_connection(("127.0.0.1", stats_port), timeout=5) as sock:
        data = b""
        while True:
            chunk = sock.recv(1024)
            if not chunk:
                break
            data += chunk
    reqs, nbytes = data.decode().strip().split()
    return int(reqs), int(nbytes)


def measure(cps, server, work, source, manifests, updates, options):
    steps = {}
    footprints = {}

    def run(label, *args, stats_port=None):
        if stats_port:
            read_mirror_stats(stats_port)
        started = time.perf_counter()
        process = subprocess.Popen([cps, *args], cwd=work, stdout=subprocess.DEVNULL)
        _, status, usage = os.wait4(process.pid, 0)
        wall = time.perf_counter() - started
        process.returncode = os.waitstatus_to_exitcode(status)
        if process.returncode:
            raise subprocess.CalledProcessError(process.returncode, process.args)
        net = read_mirror_stats(stats_port) if stats_port else None
        if label:
            entry = {
                "wall_seconds": round(wall, 4),
                "cpu_seconds": round(usage.ru_utime + usage.ru_stime, 4),
                "peak_rss_mib": round(usage.ru_maxrss / 1024, 1),
                "read_mib": round(usage.ru_inblock / 2048, 2),
                "written_mib": round(usage.ru_oublock / 2048, 2),
            }
            if net is not None:
                entry["http_requests"] = net[0]
                entry["http_mib"] = round(net[1] / (1024 * 1024), 2)
            steps[label] = entry
        sync_dir_fs(work)

    existing = options.repository
    publisher = options.publisher if existing else PUBLISHER
    run(None, "repo", "init", "--publisher", publisher, "-o", "publisher")
    repo = "repository" if existing else "publisher/repo"
    trust = ("--trust-root", f"{repo}/trust/1.json")
    publish = ("publish", "manifests", "--repo", repo,
               "--key", "publisher/keys/catalog.der", "--proto")
    sign = ("--workspace", "publisher", "--repo", repo, *trust, "-o", "web")
    deploy = ("repo", "deploy", *sign)
    (work / "web").mkdir()

    if existing:
        subprocess.run(["cp", "-a", "--reflink=auto", existing, work / repo], check=True)
        for record in (work / repo).glob(".tuf-*.json"):
            record.unlink()
        sync_dir_fs(work)
    else:
        run("publish", *publish, source / "proto", *manifests)

    evict(work / repo)
    run("deploy_first", *deploy)
    run("deploy_unchanged", *deploy)

    meta_files, meta_bytes = dir_stats(work / "web/metadata")
    target_files, target_bytes = dir_stats(work / "web/targets")
    footprints["mirror_metadata_kib"] = round(meta_bytes / 1024, 1)
    footprints["mirror_metadata_files"] = meta_files
    footprints["mirror_targets_mib"] = round(target_bytes / (1024 * 1024), 2)
    footprints["mirror_target_files"] = target_files

    run("refresh", "repo", "refresh", *sign)
    evict(work / repo)
    run("verify_repository", "repo", "verify", "--repo", repo, *trust)

    replicate = ("repo", "replicate", "--tuf-root", "publisher/tuf-root.json",
                 "-o", "replica", work / "web")
    run("replicate_first", *replicate)
    run("replicate_unchanged", *replicate)

    mirror = subprocess.Popen(
        [server, "--stats", work / "web", source / "server.pem", source / "server.key",
         str(options.latency_ms), str(options.mbit)],
        stdout=subprocess.PIPE, text=True,
    )
    try:
        ports = mirror.stdout.readline().strip().split()
        port = int(ports[0])
        stats_port = int(ports[1]) if len(ports) > 1 else None
        url = f"https://localhost:{port}/"
        sync = ("repo", "sync", "--tuf-root", "publisher/tuf-root.json", *trust,
                "--url", url, "--ca-cert", source / "ca.pem", "--repo")
        run("sync_index_first", *sync, "cache", "--index-only", stats_port=stats_port)
        run("sync_index_unchanged", *sync, "cache", "--index-only", stats_port=stats_port)
        if not existing and not options.skip_full_sync:
            run("sync_payloads", *sync, "full", stats_port=stats_port)
            run("sync_payloads_unchanged", *sync, "full", stats_port=stats_port)

        run(None, "image", "create", "--root", "image", "--repo", "cache", *trust)
        names = options.install or [f"bench/pkg-{number:05}"
                                    for number in range(options.packages)]
        run("plan_install", "install", "--root", "image", "-n",
            "--save-plan", "plan.json", *names)
        run("fetch_install", "fetch", "--root", "image", "plan.json", stats_port=stats_port)
        blob_files, blob_bytes = dir_stats(work / "cache/blobs")
        pack_files, pack_bytes = dir_stats(work / "cache/packs")
        footprints["cache_payload_files"] = blob_files + pack_files
        footprints["cache_payload_mib"] = round((blob_bytes + pack_bytes) / (1024 * 1024), 2)

        can_apply = (not existing) or os.geteuid() == 0
        if can_apply:
            run("apply_install", "apply", "--root", "image", "plan.json")
            for candidate in ("image/.cps/state.sqlite", "image/usr/lib/sysimage/cps/state.sqlite"):
                db_path = work / candidate
                if db_path.exists():
                    footprints["state_sqlite_kib"] = round(db_path.stat().st_size / 1024, 1)
                    break
            run("verify_full", "verify", "--root", "image")
            run("verify_quick", "verify", "--quick", "--root", "image")
            run("verify_pristine", "verify", "--pristine", "--root", "image")

            sample_pkg = options.install[0] if options.install else "bench/pkg-00000"
            run("query_list", "list", "--root", "image")
            run("query_info", "info", "--root", "image", sample_pkg)
            run("query_contents", "contents", "--root", "image", sample_pkg)
            if not existing:
                run("query_owner", "owner", "--root", "image", "usr/share/bench/pkg-00000/0")

        # Incremental update benchmark: publish 1 updated package, redeploy, sync, upgrade.
        if not existing and updates:
            run("publish_one_package", *publish, source / "proto-2", *updates)
            run("deploy_one_package", *deploy)
            run("sync_index_update", *sync, "cache", "--index-only", stats_port=stats_port)
            run("plan_upgrade", "upgrade", "--root", "image", "-n", "--save-plan", "upgrade.json")
            run("fetch_upgrade", "fetch", "--root", "image", "upgrade.json", stats_port=stats_port)
            run("apply_upgrade", "apply", "--root", "image", "upgrade.json")
    finally:
        mirror.kill()
        mirror.wait()
    return {"steps": steps, "footprints": footprints}


def format_comparison(results):
    """Print a compact markdown comparison table to stderr when comparing 2 builds."""
    if len(results) < 2:
        return
    base = results[0]["steps"]
    new = results[-1]["steps"]
    lines = [
        "",
        "| Operation | Base wall | New wall | Wall delta | Base CPU | New CPU | CPU delta | Base RSS | New RSS | HTTP reqs (B->N) | HTTP MiB (B->N) |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for name, b in base.items():
        if name not in new:
            continue
        n = new[name]
        w_pct = (1.0 - n["wall_seconds"] / b["wall_seconds"]) * 100 if b["wall_seconds"] > 0 else 0.0
        c_pct = (1.0 - n["cpu_seconds"] / b["cpu_seconds"]) * 100 if b["cpu_seconds"] > 0 else 0.0
        reqs = f"{b.get('http_requests', '-')}->{n.get('http_requests', '-')}" if "http_requests" in b else "-"
        mib = f"{b.get('http_mib', '-')}->{n.get('http_mib', '-')}" if "http_mib" in b else "-"
        lines.append(
            f"| `{name}` | {b['wall_seconds']:.3f}s | {n['wall_seconds']:.3f}s | {w_pct:+.1f}% "
            f"| {b['cpu_seconds']:.3f}s | {n['cpu_seconds']:.3f}s | {c_pct:+.1f}% "
            f"| {b['peak_rss_mib']:.0f}M | {n['peak_rss_mib']:.0f}M | {reqs} | {mib} |"
        )
    print("\n".join(lines), file=sys.stderr)


def main():
    project = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--cps", type=Path, action="append",
                        help="binary to measure; repeat to compare builds")
    parser.add_argument("--packages", type=int, default=80)
    parser.add_argument("--files", type=int, default=100, help="files per package")
    parser.add_argument("--latency-ms", type=int, default=30)
    parser.add_argument("--mbit", type=int, default=500, help="mirror bandwidth, 0 for no limit")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--work", type=Path, help="directory for benchmark files (use real disk)")
    parser.add_argument("--keep-work", action="store_true", help="keep --work directory after exit")
    parser.add_argument("--skip-full-sync", action="store_true", help="skip full payload repo sync")
    parser.add_argument("--repository", type=Path,
                        help="measure a copy of this repository instead of generating one")
    parser.add_argument("--publisher", help="publisher of --repository")
    parser.add_argument("--install", action="append", metavar="PACKAGE",
                        help="package of --repository to plan and fetch; repeatable")
    options = parser.parse_args()
    if options.repository and (not options.publisher or not options.install):
        parser.error("--repository needs --publisher and --install")
    if options.repository:
        options.repository = options.repository.resolve(strict=True)
    builds = [path.resolve(strict=True)
              for path in options.cps or [project / "target/release/cps"]]
    server = (project / "target/release/examples/mirror-server").resolve(strict=True)

    if options.work:
        options.work.mkdir(parents=True, exist_ok=True)
        work = Path(tempfile.mkdtemp(prefix="cps-suite-", dir=options.work.resolve()))
    else:
        work = Path(tempfile.mkdtemp(prefix="cps-suite-"))
    try:
        source = work / "source"
        source.mkdir()
        certificate(source)
        manifests = updates = None
        if not options.repository:
            rng = random.Random(options.seed)
            manifests = [package(source / "proto", number, options.files, 1, rng)
                         for number in range(options.packages)]
            updates = [package(source / "proto-2", 0, options.files, 2, rng)]
        sync_dir_fs(work)
        results = []
        for index, cps in enumerate(builds):
            directory = work / f"build-{index}"
            directory.mkdir()
            data = measure(cps, server, directory, source, manifests, updates, options)
            results.append({"binary": str(cps), **data})
            if not options.keep_work:
                shutil.rmtree(directory)
        if options.repository:
            measured = {"repository": str(options.repository), "install": options.install}
        else:
            measured = {
                "packages": options.packages,
                "files": options.packages * options.files,
                "megabytes": sum(path.stat().st_size for path in (source / "proto").rglob("*")
                                 if path.is_file()) >> 20,
            }
        format_comparison(results)
        print(json.dumps({
            **measured,
            "latency_ms": options.latency_ms,
            "mbit": options.mbit,
            "results": results,
        }, indent=2))
    finally:
        if not options.keep_work:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
