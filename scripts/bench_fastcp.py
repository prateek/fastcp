#!/usr/bin/env python3

from __future__ import annotations

import argparse
import os
import random
import shutil
import statistics
import subprocess
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True)
class Result:
    label: str
    seconds: list[float]


def main() -> None:
    parser = argparse.ArgumentParser(description="Benchmark fastcp on local filesystem.")
    parser.add_argument(
        "--case",
        choices=("file", "tree"),
        default="file",
        help="Benchmark a single file or a directory tree (default: file).",
    )
    parser.add_argument(
        "--fastcp",
        default=None,
        help="Path to fastcp binary (default: build ./target/release/fastcp).",
    )
    parser.add_argument("--size", default="512MiB", help="Source file size (default: 512MiB).")
    parser.add_argument(
        "--tree-total",
        default="5GiB",
        help="Total data size for --case tree (default: 5GiB).",
    )
    parser.add_argument(
        "--tree-large-files",
        type=int,
        default=4,
        help="Number of large files for --case tree (default: 4).",
    )
    parser.add_argument(
        "--tree-large-size",
        default="1GiB",
        help="Size of each large file for --case tree (default: 1GiB).",
    )
    parser.add_argument(
        "--tree-small-files",
        type=int,
        default=20000,
        help="Number of small files for --case tree (default: 20000).",
    )
    parser.add_argument(
        "--tree-small-min",
        default="1KiB",
        help="Minimum small file size for --case tree (default: 1KiB).",
    )
    parser.add_argument(
        "--tree-small-max",
        default="256KiB",
        help="Maximum small file size for --case tree (default: 256KiB).",
    )
    parser.add_argument("--runs", type=int, default=5, help="Benchmark runs per mode (default: 5).")
    parser.add_argument("--workers", type=int, default=None, help="Pass -j N to fastcp.")
    parser.add_argument("--buffer", default=None, help="Pass -b SIZE to fastcp (e.g. 4MiB).")
    parser.add_argument(
        "--mode",
        choices=("clone", "copy", "both"),
        default="both",
        help="Benchmark clone path, copy path, or both (default: both).",
    )
    parser.add_argument(
        "--baseline",
        choices=("none", "cp"),
        default="cp",
        help="Optional baseline command to benchmark (default: cp).",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parents[1]

    if args.fastcp is None:
        fastcp = repo_root / "target" / "release" / "fastcp"
        ensure_fastcp_built(repo_root, fastcp)
    else:
        fastcp = Path(args.fastcp).resolve()

    size_bytes = parse_bytes(args.size)
    runs = args.runs
    if runs <= 0:
        raise SystemExit("--runs must be > 0")

    extra_fastcp_args: list[str] = []
    if args.workers is not None:
        extra_fastcp_args.extend(["-j", str(args.workers)])
    if args.buffer is not None:
        extra_fastcp_args.extend(["-b", args.buffer])

    with tempfile.TemporaryDirectory() as td:
        td_path = Path(td)

        if args.case == "file":
            src = td_path / "src.bin"
            write_zeros_file(src, size_bytes)
            copy_args = [str(src), str(td_path / "dst.bin")]
            baseline_cmd = ["cp", *copy_args]
            label_context = f"File size: {human_bytes(size_bytes)}"
            bytes_copied = size_bytes
        else:
            tree_total = parse_bytes(args.tree_total)
            if tree_total <= 0:
                raise SystemExit("--tree-total must be > 0")
            large_files = args.tree_large_files
            if large_files < 0:
                raise SystemExit("--tree-large-files must be >= 0")
            large_size = parse_bytes(args.tree_large_size)
            if large_size <= 0:
                raise SystemExit("--tree-large-size must be > 0")
            small_files = args.tree_small_files
            if small_files <= 0:
                raise SystemExit("--tree-small-files must be > 0")
            small_min = parse_bytes(args.tree_small_min)
            small_max = parse_bytes(args.tree_small_max)
            if small_min <= 0 or small_max <= 0 or small_min > small_max:
                raise SystemExit("--tree-small-min/--tree-small-max must be > 0 and min <= max")

            src = td_path / "src_tree"
            build_tree(
                root=src,
                total_bytes=tree_total,
                large_files=large_files,
                large_size=large_size,
                small_files=small_files,
                small_min=small_min,
                small_max=small_max,
            )
            copy_args = ["-r", str(src), str(td_path / "dst_tree")]
            baseline_cmd = ["cp", "-R", str(src), str(td_path / "dst_tree")]
            label_context = (
                f"Tree total: {human_bytes(tree_total)} "
                f"(large: {large_files}x{human_bytes(large_size)}, small: {small_files})"
            )
            bytes_copied = tree_total

        results: list[Result] = []

        if args.mode in ("clone", "both"):
            results.append(
                bench_cmd(
                    label="fastcp (clone)",
                    cmd=[str(fastcp), *extra_fastcp_args, *copy_args],
                    runs=runs,
                    env={},
                )
            )

        if args.mode in ("copy", "both"):
            results.append(
                bench_cmd(
                    label="fastcp (copy, FASTCP_DISABLE_CLONE=1)",
                    cmd=[str(fastcp), *extra_fastcp_args, *copy_args],
                    runs=runs,
                    env={"FASTCP_DISABLE_CLONE": "1"},
                )
            )

        if args.baseline == "cp":
            results.append(
                bench_cmd(
                    label="cp" if args.case == "file" else "cp -R",
                    cmd=baseline_cmd,
                    runs=runs,
                    env={},
                )
            )

        print(label_context)
        for r in results:
            median_s = statistics.median(r.seconds)
            throughput = (bytes_copied / median_s) / (1024 * 1024)
            p90_s = statistics.quantiles(r.seconds, n=10)[8] if len(r.seconds) >= 2 else r.seconds[0]
            print(f"- {r.label}: median {median_s:.4f}s ({throughput:.1f} MiB/s), p90 {p90_s:.4f}s")


def ensure_fastcp_built(repo_root: Path, fastcp: Path) -> None:
    if fastcp.exists():
        return
    subprocess.run(["cargo", "build", "--release"], cwd=repo_root, check=True)


def bench_cmd(*, label: str, cmd: list[str], runs: int, env: dict[str, str]) -> Result:
    times: list[float] = []
    for _ in range(runs):
        dst = Path(cmd[-1])
        if dst.exists():
            if dst.is_dir():
                shutil.rmtree(dst)
            else:
                dst.unlink()
        start = time.perf_counter()
        subprocess.run(
            cmd,
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env={**os.environ, **env},
        )
        times.append(time.perf_counter() - start)
    return Result(label=label, seconds=times)


def write_zeros_file(path: Path, size_bytes: int) -> None:
    block = b"\0" * (1024 * 1024)
    remaining = size_bytes
    with open(path, "wb", buffering=0) as f:
        while remaining > 0:
            n = min(len(block), remaining)
            f.write(block[:n])
            remaining -= n


def build_tree(
    *,
    root: Path,
    total_bytes: int,
    large_files: int,
    large_size: int,
    small_files: int,
    small_min: int,
    small_max: int,
) -> None:
    root.mkdir(parents=True, exist_ok=True)

    rng = random.Random(0)
    dirs: list[Path] = []
    for _ in range(250):
        depth = rng.choices([1, 2, 3, 4, 5], weights=[10, 15, 15, 10, 5], k=1)[0]
        parts = [f"d{rng.randrange(100):02d}" for _ in range(depth)]
        p = root.joinpath(*parts)
        p.mkdir(parents=True, exist_ok=True)
        dirs.append(p)

    remaining = total_bytes

    for i in range(large_files):
        if remaining <= 0:
            break
        size = min(large_size, remaining)
        d = dirs[i % len(dirs)]
        write_zeros_file(d / f"large_{i:02d}.bin", size)
        remaining -= size

    for i in range(small_files):
        if remaining <= 0:
            break
        size = rng.randint(small_min, small_max)
        if size > remaining:
            size = remaining
        d = dirs[rng.randrange(len(dirs))]
        file = d / f"small_{i:06d}.bin"
        with open(file, "wb", buffering=0) as f:
            f.write(b"\0" * size)
        remaining -= size

    if remaining > 0:
        d = dirs[rng.randrange(len(dirs))]
        write_zeros_file(d / "tail.bin", remaining)


def parse_bytes(input_str: str) -> int:
    value = input_str.strip()
    if value == "":
        raise ValueError("size cannot be empty")

    upper = value.upper()
    multiplier = 1
    suffixes: list[tuple[str, int]] = [
        ("KIB", 1024),
        ("KB", 1024),
        ("K", 1024),
        ("MIB", 1024 * 1024),
        ("MB", 1024 * 1024),
        ("M", 1024 * 1024),
        ("GIB", 1024 * 1024 * 1024),
        ("GB", 1024 * 1024 * 1024),
        ("G", 1024 * 1024 * 1024),
    ]
    for suffix, mul in suffixes:
        if upper.endswith(suffix):
            multiplier = mul
            upper = upper.removesuffix(suffix).strip()
            break

    if upper == "":
        raise ValueError("size missing number")

    n = int(upper, 10)
    if n <= 0:
        raise ValueError("size must be positive")
    return n * multiplier


def human_bytes(n: int) -> str:
    units = ["B", "KiB", "MiB", "GiB", "TiB"]
    size = float(n)
    for unit in units:
        if size < 1024 or unit == units[-1]:
            if unit == "B":
                return f"{int(size)} {unit}"
            return f"{size:.1f} {unit}"
        size /= 1024
    return f"{n} B"


if __name__ == "__main__":
    main()
