# fastcp

`fastcp` is a fast `cp`-like utility optimized for local copies.

Credit: the original idea came from Fabian Ponce (https://github.com/FabianPonce).

## How it works

- **macOS**: tries `clonefile(2)` (copy-on-write) first, then `fcopyfile(3)`, then a read/write fallback.
- **Linux**: tries reflink via `ioctl(FICLONE)` first, then `copy_file_range(2)`, then a read/write fallback.

## Install

### Homebrew (recommended)

```sh
brew tap prateek/fastcp https://github.com/prateek/fastcp
brew install --HEAD fastcp

# Once releases are set up, you can install without --HEAD.
# (Update Formula/fastcp.rb with the release sha256.)
```

### Cargo

```sh
cargo install --path .
```

## Usage

```sh
fastcp [options] <source>... <dest>
```

Options:

- `-r`, `-R`: copy directories recursively
- `-j N`: number of parallel workers
- `-b SIZE`: buffer size per worker (e.g. `4MiB`)
- `-p`: preserve mode and timestamps
- `-L`: follow symlinks (copy targets)
- `-v`: verbose output
- `-n`: dry run (show actions)
- `-version`, `--version`: print version
- `-h`, `-help`, `--help`: help

Environment variables:

- `FASTCP_DISABLE_CLONE=1` (or `FASTCP_NO_CLONE=1`): disable the CoW fast-path (macOS clonefile / Linux reflink).
- `FASTCP_DISABLE_FCOPYFILE=1` (or `FASTCP_NO_FCOPYFILE=1`): disable macOS `fcopyfile(3)`.

## Benchmarks

Results will vary by filesystem, storage, and cache state. The numbers below were run on **macOS 15.7.3 (arm64)** on **2026-01-15**.

### File (512MiB, 5 runs)

- `fastcp` (clone): median 0.0220s (23232.6 MiB/s), p90 0.0270s
- `fastcp` (copy, `FASTCP_DISABLE_CLONE=1`): median 0.1085s (4720.1 MiB/s), p90 0.1420s
- `cp`: median 0.1267s (4040.4 MiB/s), p90 0.1282s

### Tree (5GiB total: 4x1GiB + 20,000 small files, 1 run, `-j 32`)

- `fastcp` (clone): 1.4272s (3587.5 MiB/s)
- `fastcp` (copy, `FASTCP_DISABLE_CLONE=1`): 1.3915s (3679.6 MiB/s)
- `cp -R`: 5.5154s (928.3 MiB/s)

To reproduce:

```sh
python scripts/bench_fastcp.py --case file --size 512MiB --runs 5 --mode both --baseline cp
python scripts/bench_fastcp.py --case tree --tree-total 5GiB --runs 1 --mode both --baseline cp --workers 32
```

## Tests

```sh
cargo test
```

## License

MIT (see `LICENSE`).
