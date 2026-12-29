#!/usr/bin/env python3
"""Measure publishing, signing, and fetching a repository of many small files.

The generated repository has distinct files with the size distribution of a
real distribution: half are under 8 KiB and a few are megabytes. Each build
publishes it, deploys it to a web root, and fetches it back over HTTPS from
`mirror-server`, which adds the latency and bandwidth of a remote mirror.

    cargo build --release --bin cps --example mirror-server
    python3 tests/benchmark-mirror.py --cps old/cps --cps target/release/cps

With --repository, each build instead works on a copy of an existing
repository, signed with throwaway TUF keys. It must hold every object its
catalog reaches, and --work should be on the same Btrfs or XFS filesystem, so
that the copies share its blocks:

    python3 tests/benchmark-mirror.py --repository repo --publisher NAME \\
        --install system/base --work ~/.cache/cps-bench

Each step reports wall and CPU seconds, peak RSS, and storage I/O. Run it on
the filesystem to measure with --work or TMPDIR: tmpfs hides the cost of
flushing. The page cache is dropped for the repository before the first
deployment and its verification, which read all of it.
"""

import argparse
import json
import math
import os
from pathlib import Path
import random
import shutil
import subprocess
import tempfile
import time

PUBLISHER = "bench"
MEDIAN = 8 * 1024
SPREAD = 2.0
LARGEST = 16 * 1024 * 1024


def package(proto, number, files, version, rng):
    """Write the files of one package and return its manifest."""
    name = f"pkg-{number:05}"
    directory = proto / "usr/share/bench" / name
    directory.mkdir(parents=True, exist_ok=True)
    lines = ['schema-version 1 kind="package-manifest"\n',
             f'package "bench/{name}" publisher="{PUBLISHER}" version="{version}.0.0-0" '
             f'summary="Benchmark package {number}" {{\n']
    for index in range(files):
        size = min(LARGEST, int(rng.lognormvariate(math.log(MEDIAN), SPREAD)))
        # Hexadecimal digits compress to half their size, like program text.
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


def main():
    project = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--cps", type=Path, action="append",
                        help="binary to measure; repeat to compare builds")
    parser.add_argument("--packages", type=int, default=100)
    parser.add_argument("--files", type=int, default=100, help="files per package")
    parser.add_argument("--latency-ms", type=int, default=30)
    parser.add_argument("--mbit", type=int, default=500, help="mirror bandwidth, 0 for no limit")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--work", type=Path, help="keep the generated files in this new directory")
    parser.add_argument("--repository", type=Path,
                        help="measure a copy of this repository instead of generating one")
    parser.add_argument("--publisher", help="publisher of --repository")
    parser.add_argument("--install", action="append", metavar="PACKAGE",
                        help="package of --repository to plan and fetch; repeatable")
    options = parser.parse_args()
    if options.repository:
        if not options.publisher or not options.install:
            parser.error("--repository needs --publisher and --install")
        options.repository = options.repository.resolve(strict=True)
    builds = [path.resolve(strict=True)
              for path in options.cps or [project / "target/release/cps"]]
    server = (project / "target/release/examples/mirror-server").resolve(strict=True)

    if options.work:
        options.work.mkdir(parents=True)
        work = options.work.resolve()
    else:
        work = Path(tempfile.mkdtemp(prefix="cps-mirror-"))
    try:
        source = work / "source"
        source.mkdir()
        certificate(source)
        manifests = update = None
        if not options.repository:
            rng = random.Random(options.seed)
            manifests = [package(source / "proto", number, options.files, 1, rng)
                         for number in range(options.packages)]
            update = package(source / "proto-2", 0, options.files, 2, rng)
        os.sync()
        results = []
        for index, cps in enumerate(builds):
            directory = work / f"build-{index}"
            directory.mkdir()
            steps = measure(cps, server, directory, source, manifests, update, options)
            results.append({"binary": str(cps), "steps": steps})
            if not options.work:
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
        print(json.dumps({
            **measured,
            "latency_ms": options.latency_ms,
            "mbit": options.mbit,
            "results": results,
        }, indent=2))
    finally:
        if not options.work:
            shutil.rmtree(work)


def measure(cps, server, work, source, manifests, update, options):
    steps = {}

    def run(label, *args):
        started = time.perf_counter()
        process = subprocess.Popen([cps, *args], cwd=work, stdout=subprocess.DEVNULL)
        _, status, usage = os.wait4(process.pid, 0)
        wall = time.perf_counter() - started
        process.returncode = os.waitstatus_to_exitcode(status)
        if process.returncode:
            raise subprocess.CalledProcessError(process.returncode, process.args)
        if label:
            steps[label] = {
                "wall_seconds": round(wall, 3),
                "cpu_seconds": round(usage.ru_utime + usage.ru_stime, 3),
                "peak_rss_mib": usage.ru_maxrss >> 10,
                "read_mib": usage.ru_inblock >> 11,
                "written_mib": usage.ru_oublock >> 11,
            }
        # Do not charge a step for flushing what an earlier one wrote.
        os.sync()

    existing = options.repository
    run(None, "repo", "init", "--publisher", options.publisher if existing else PUBLISHER,
        "-o", "publisher")
    repo = "repository" if existing else "publisher/repo"
    trust = ("--trust-root", f"{repo}/trust/1.json")
    publish = ("publish", "manifests", "--repo", repo,
               "--key", "publisher/keys/catalog.der", "--proto")
    sign = ("--workspace", "publisher", "--repo", repo, *trust, "-o", "web")
    deploy = ("repo", "deploy", *sign)
    (work / "web").mkdir()
    if existing:
        subprocess.run(["cp", "-a", "--reflink=auto", existing, work / repo], check=True)
        # The copy has not been deployed anywhere.
        for record in (work / repo).glob(".tuf-*.json"):
            record.unlink()
        os.sync()
    else:
        run("publish", *publish, source / "proto", *manifests)
    evict(work / repo)
    run("deploy_first", *deploy)
    run("deploy_unchanged", *deploy)
    if not existing:
        run("publish_one_package", *publish, source / "proto-2", update)
        run("deploy_one_package", *deploy)
    run("refresh", "repo", "refresh", *sign)
    evict(work / repo)
    run("verify_repository", "repo", "verify", "--repo", repo, *trust)
    # Two replicas of a local tree: the second finds everything in place.
    replicate = ("repo", "replicate", "--tuf-root", "publisher/tuf-root.json",
                 "-o", "replica", work / "web")
    run("replicate_first", *replicate)
    run("replicate_unchanged", *replicate)

    mirror = subprocess.Popen(
        [server, work / "web", source / "server.pem", source / "server.key",
         str(options.latency_ms), str(options.mbit)], stdout=subprocess.PIPE, text=True)
    try:
        url = f"https://localhost:{mirror.stdout.readline().strip()}/"
        sync = ("repo", "sync", "--tuf-root", "publisher/tuf-root.json", *trust,
                "--url", url, "--ca-cert", source / "ca.pem", "--repo")
        run("sync_index_first", *sync, "cache", "--index-only")
        run("sync_index_unchanged", *sync, "cache", "--index-only")
        if not existing:
            run("sync_payloads", *sync, "full")
            run("sync_payloads_unchanged", *sync, "full")
        run(None, "image", "create", "--root", "image", "--repo", "cache", *trust)
        names = options.install or [f"bench/pkg-{number:05}"
                                    for number in range(options.packages)]
        run("plan_install", "install", "--root", "image", "-n",
            "--save-plan", "plan.json", *names)
        run("fetch_install", "fetch", "--root", "image", "plan.json")
        # Real packages have owners and modes that only root can apply.
        if not existing or os.geteuid() == 0:
            run("apply_install", "apply", "--root", "image", "plan.json")
            run("verify_image", "verify", "--root", "image", "--pristine")
    finally:
        mirror.kill()
        mirror.wait()
    return steps


if __name__ == "__main__":
    main()
