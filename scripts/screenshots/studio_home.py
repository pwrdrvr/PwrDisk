#!/usr/bin/env python3
"""riley's invented home folder, the data behind PwrDisk's portfolio shots.

`studio_home.py HOME` fills HOME. `studio.sh` runs it on its Studio image.

Every name and size is invented; nothing is read from this computer. The
files are sparse: each has an apparent length and no allocated blocks, so a
673 GB home costs a few megabytes. Scenarios that scan it set
`apparent_size`, because the scanner otherwise weighs allocated blocks.

The folder sizes follow the README picture, in decimal GB. A fixed seed
makes every run list the same files with the same sizes; ages are counted
back from the moment the files are written, so "2 days ago" stays true.
"""

import os
import random
import sys
import time

# Decimal, as macOS and PwrDisk's default size units count.
GB = 10**9
MB = 10**6
DAY = 86_400
# Any fixed value: it decides every file size, so changing it changes
# every picture's tiles.
SEED = 20261203

# The tag Cargo writes into every target folder.
CACHEDIR_TAG = (
    "Signature: 8a477f597d28d172789f06886806bc55\n"
    "# This file is a cache directory tag created by cargo.\n"
)


def plan(seed=SEED):
    """Every file of the home, as (relative path, contents, age in days).

    `contents` is an int for a sparse file of that many bytes, or the text
    of a small real file.
    """
    rng = random.Random(seed)
    entries = []

    def text(rel, body, age_days):
        entries.append((rel, body, age_days))

    def files(rel, gb, count, pattern, ages=(20, 400), skew=0.9):
        """`count` files below `rel` adding up to exactly `gb` GB."""
        # Round, not truncate: 31 * 0.6 GB is 18.599999... in floats.
        total = round(gb * GB)
        # A long tail, like real folders: the first file is the largest.
        weights = [(1.0 / (i + 1) ** skew) * rng.uniform(0.75, 1.25)
                   for i in range(count)]
        scale = total / sum(weights)
        sizes = [max(MB, int(w * scale) // MB * MB) for w in weights]
        sizes[0] += total - sum(sizes)
        # Flooring to whole MB, with 1 MB at least, can leave the first
        # file negative when a tiny folder has many files.
        if sizes[0] <= 0 or sum(sizes) != total:
            raise ValueError(f"{rel}: {count} files cannot hold {gb} GB")
        for i, size in enumerate(sizes):
            name = pattern.format(i=i + 1)
            entries.append((f"{rel}/{name}", size, rng.uniform(*ages)))

    def git(rel, gb, ages):
        # `objects`, `refs` and `HEAD` are what make a folder a Git store.
        text(f"{rel}/HEAD", "ref: refs/heads/main\n", ages[0])
        text(f"{rel}/refs/heads/main", "0" * 40 + "\n", ages[0])
        files(f"{rel}/objects/pack", gb, 3, "pack-{i:02d}c4e9.pack", ages,
              1.6)

    def cargo(rel, ages, deps, incremental, release, build):
        """A Cargo target folder, sized in GB by subfolder.

        Only `debug/deps`, `debug/incremental` and the like are build
        output; the scanner never suggests a whole `target` folder.
        """
        text(f"{rel}/CACHEDIR.TAG", CACHEDIR_TAG, ages[1])
        files(f"{rel}/debug/deps", deps, 18, "lib{i:02d}-5f1c.rlib", ages)
        files(f"{rel}/debug/incremental", incremental, 9, "unit-{i:02d}.bin",
              ages)
        files(f"{rel}/release/deps", release, 8, "lib{i:02d}-a91e.rlib",
              ages)
        files(f"{rel}/debug/build", build, 5, "build-script-{i}.o", ages)

    # Just over two days for the newest file, so the inspector says
    # "2 days ago" for Projects and its projects.
    recent = (2.1, 30)

    # Projects, 185 GB.
    p = "Projects/atlas-engine"
    text(f"{p}/Cargo.toml", '[package]\nname = "atlas-engine"\n', 2.1)
    cargo(f"{p}/target", recent, 40, 12, 11, 1)
    git(f"{p}/.git", 3, recent)
    files(f"{p}/assets", 1, 9, "scene-{i:02d}.glb", recent)
    p = "Projects/telemetry-pipeline"
    text(f"{p}/Cargo.toml", '[package]\nname = "telemetry-pipeline"\n', 4)
    cargo(f"{p}/target", (4, 40), 12, 12, 12, 2)
    git(f"{p}/.git", 3, (4, 40))
    files(f"{p}/samples", 1, 8, "trace-{i:02d}.parquet", (4, 40))
    p = "Projects/ledger-sync"
    text(f"{p}/Cargo.toml", '[package]\nname = "ledger-sync"\n', 9)
    cargo(f"{p}/target", (9, 60), 11, 4, 5, 1)
    git(f"{p}/.git", 3, (9, 60))
    files(f"{p}/snapshots", 1, 6, "ledger-{i:02d}.sqlite", (9, 60))
    p = "Projects/storefront"
    text(f"{p}/package.json", '{"name": "storefront"}\n', 3)
    files(f"{p}/node_modules", 22, 26, "pkg-{i:02d}.tgz", (3, 50), 0.7)
    files(f"{p}/.next", 9, 10, "chunk-{i:02d}.pack", (3, 20))
    git(f"{p}/.git", 4, (3, 50))
    files(f"{p}/.turbo", 2, 7, "task-{i:02d}.tar.zst", (3, 20))
    files(f"{p}/public", 1, 8, "hero-{i:02d}.mp4", (30, 200))
    p = "Projects/design-system"
    text(f"{p}/package.json", '{"name": "design-system"}\n', 12)
    files(f"{p}/node_modules", 11, 16, "pkg-{i:02d}.tgz", (12, 90), 0.7)
    git(f"{p}/.git", 0.5, (12, 90))
    files(f"{p}/stories", 0.5, 6, "story-{i:02d}.webm", (12, 90))

    # Agent worktrees, 67 GB. Worth a look says "oldest 8 d" because the
    # oldest was last written eight days ago.
    for name, gb, age in [
        ("checkout-redesign", 31, 8.2),
        ("fix-cart-totals", 18, 3.2),
        ("search-v2", 18, 1.2),
    ]:
        w = f".codex/worktrees/{name}"
        files(f"{w}/apps", gb * 0.6, 7, "bundle-{i:02d}.tar",
              (age, age + 0.5))
        files(f"{w}/packages", gb * 0.4, 6, "layer-{i:02d}.tar",
              (age, age + 0.5))

    # A low skew keeps these tiles even, and the short names fit them.
    files("Movies/Launch film", 62, 46, "A{i:02d}.mov", (40, 300), 0.12)
    files("models/llama-3.1-70b", 40, 30, "{i:02d}.gguf", (60, 200), 0.12)
    files("models/qwen-32b", 19, 16, "{i:02d}.gguf", (30, 100), 0.12)
    for folder in "0123":
        files(f"Pictures/Photos Library.photoslibrary/originals/{folder}",
              12, 24, f"IMG_{folder}" + "{i:03d}.heic", (30, 900), 0.4)
    files("Dropbox/Clients", 21, 28, "deliverable-{i:02d}.zip", (20, 500),
          0.12)
    files("Dropbox/.stversions", 11, 22, "deliverable~{i:02d}.zip",
          (60, 500), 0.6)

    # Caches, 69 GB.
    files(".cache/huggingface/hub", 46, 14, "blob-{i:02d}.safetensors",
          (15, 200))
    files(".cache/bazel", 17, 40, "action-{i:02d}.cas", (10, 120), 0.5)
    files(".cache/pip", 6, 14, "wheel-{i:02d}.whl", (10, 300), 0.6)

    # Library, 55 GB.
    files("Library/Developer/Xcode/DerivedData", 28, 30,
          "Build-{i:02d}.noindex", (5, 90), 0.7)
    files("Library/Developer/Xcode/iOS DeviceSupport", 3, 6,
          "Symbols-{i}.dmg", (40, 300))
    files("Library/Developer/CoreSimulator", 21, 24, "runtime-{i:02d}.dmg",
          (30, 300), 0.6)
    files("Library/Application Support", 1, 12, "store-{i:02d}.db",
          (5, 300))
    files("Library/Caches", 1, 10, "cache-{i:02d}.bin", (5, 60))
    files("Library/Logs", 1, 9, "diagnostic-{i:02d}.log", (5, 60))

    files("Downloads", 27, 64, "installer-{i:02d}.dmg", (5, 700), 0.6)
    files(".rustup/toolchains", 15, 32, "rustlib-{i:02d}.rlib", (20, 400),
          0.5)
    files(".pnpm-store/v3/files", 13, 40, "{i:02x}-index.tgz", (10, 300),
          0.5)
    files("Documents/Recordings", 14, 22, "standup-{i:02d}.m4a", (10, 400),
          0.5)
    files("Documents", 2, 26, "report-{i:02d}.pdf", (10, 900), 0.6)
    files(".cargo/registry", 8, 30, "crate-{i:02d}.crate", (10, 400), 0.5)
    files(".cargo/bin", 1, 8, "tool-{i}", (10, 400))
    files(".Trash", 7, 18, "old-export-{i:02d}.zip", (3, 40), 0.6)
    files(".bun/install/cache", 4, 20, "pkg-{i:02d}.tgz", (10, 200), 0.6)
    files(".bun/bin", 1, 3, "bun-{i}", (10, 200))
    files(".claude/projects", 4, 12, "session-{i:02d}.jsonl", (1.5, 60))
    return entries


def write(home, entries, now):
    """Make `entries` below `home`, aged back from `now` in Unix seconds.

    Returns the number of files and of folders below `home`.
    """
    # Spelled one way, so each file's parent walk stops exactly at HOME
    # whether it was given with a trailing slash or relative.
    home = os.path.abspath(home)
    made = {}
    for rel, contents, age_days in entries:
        path = os.path.normpath(os.path.join(home, rel))
        # Nothing is written outside HOME, and every parent walk below
        # therefore meets HOME before the filesystem root.
        if os.path.commonpath([home, path]) != home or path == home:
            raise ValueError(f"{rel!r} is not below {home}")
        os.makedirs(os.path.dirname(path), exist_ok=True)
        if isinstance(contents, int):
            with open(path, "wb") as handle:
                handle.truncate(contents)
        else:
            with open(path, "w") as handle:
                handle.write(contents)
        made[path] = now - int(age_days * DAY)
    # A folder was last written when its newest entry was.
    folders = {}
    for path, stamp in made.items():
        os.utime(path, (stamp, stamp))
        parent = os.path.dirname(path)
        while True:
            folders[parent] = max(folders.get(parent, 0), stamp)
            if parent == home:
                break
            parent = os.path.dirname(parent)
    # Every entry exists by now, and setting a time never changes the
    # parent folder's, so the order does not matter.
    for path, stamp in folders.items():
        os.utime(path, (stamp, stamp))
    # HOME is in the table whenever there is an entry; it is not "below".
    return len(made), len(folders) - (home in folders)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(f"usage: {sys.argv[0]} HOME")
    count, dirs = write(sys.argv[1], plan(), int(time.time()))
    print(f"{count} files, {dirs} folders below {sys.argv[1]}")
