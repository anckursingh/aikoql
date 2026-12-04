#!/usr/bin/env python3
"""Fetch pinned benchmark archives into a cache outside the repo, and unpack them safely.

    python3 benchmarks/scripts/ontology_fetch.py spider     # into $AIKOQL_BENCH_CACHE or ~/.cache/aikoql-bench

An archive lands only if its sha256 matches the pin; a cut-off or mismatched download leaves nothing behind. An
archive member that would land outside the target, or is a symlink, refuses the whole archive. The datasets are
CC BY-SA 4.0: the repo keeps aggregate scores and hashes, never the data or per-case results naming its tables.
"""
import hashlib, os, pathlib, re, shutil, stat, sys, urllib.request, zipfile

# Spider: the Yale release on Google Drive (its hash also matches an independent mirror). BIRD dev: the official
# bucket, an outer zip holding dev_databases.zip. Both CC BY-SA 4.0.
DATASETS = {
    "spider": {
        "url": "https://drive.usercontent.google.com/download?id=1403EGqzIDoHMdQF4c9Bkyl7dZLZ5Wt6J&export=download&confirm=t",
        "sha256": "00636695dabed6b5f4b8328a16b13e069a2f16591d5efcce57660669c85b121b",
        "licence": "CC BY-SA 4.0 (Yu et al., 2018)",
        "databases": "spider_data/database",
    },
    "bird_dev": {
        "url": "https://bird-bench.oss-cn-beijing.aliyuncs.com/dev.zip",
        "sha256": "cdd6d19faeb45a23970b98d3ef6c40a87987c95459c2cf12076897a60cf5a630",
        "licence": "CC BY-SA 4.0 (Li et al., 2023)",
        "inner": "dev_20240627/dev_databases.zip",
        "databases": "dev_databases",
    },
}
SHA256 = re.compile(r"^[0-9a-f]{64}$")
CHUNK = 1 << 20


class FetchError(Exception):
    pass


def cache_dir():
    return pathlib.Path(os.environ.get("AIKOQL_BENCH_CACHE") or pathlib.Path.home() / ".cache" / "aikoql-bench")


def _hash(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(CHUNK), b""):
            h.update(b)
    return h.hexdigest()


def _copy(r, f, h):
    for b in iter(lambda: r.read(CHUNK), b""):
        f.write(b)
        h.update(b)


def fetch(url, sha256, dest):
    dest = pathlib.Path(dest)
    if not isinstance(sha256, str) or not SHA256.match(sha256):
        raise FetchError(f"the pinned sha256 for {dest.name} is not 64 lowercase hex digits")
    if not url.startswith(("https://", "file://")):
        raise FetchError(f"{dest.name}: only https:// (or a local file://) is fetched")
    if dest.exists():
        got = _hash(dest)
        if got != sha256:
            raise FetchError(f"cached {dest} has sha256 {got}, pinned {sha256}: delete it to fetch again")
        return dest
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.parent / f".{dest.name}.part-{os.getpid()}"
    try:
        h = hashlib.sha256()
        with urllib.request.urlopen(url, timeout=60) as r, open(tmp, "wb") as f:
            _copy(r, f, h)
        if h.hexdigest() != sha256:
            raise FetchError(f"{dest.name}: downloaded sha256 {h.hexdigest()}, pinned {sha256}")
        os.replace(tmp, dest)
    finally:
        tmp.unlink(missing_ok=True)
    return dest


def _unsafe(info):
    name = info.filename.replace("\\", "/")
    if stat.S_ISLNK(info.external_attr >> 16):
        return "is a symlink"
    if name.startswith("/") or re.match(r"^[A-Za-z]:", name) or ".." in name.split("/"):
        return "would land outside the target"
    return None


def extract(archive, out):
    out = pathlib.Path(out)
    if out.exists():
        return out
    with zipfile.ZipFile(archive) as z:
        for info in z.infolist():
            why = _unsafe(info)
            if why:
                raise FetchError(f"{pathlib.Path(archive).name}: member {info.filename!r} {why}")
        tmp = out.parent / f".{out.name}.tmp-{os.getpid()}"
        try:
            z.extractall(tmp)
            os.replace(tmp, out)
        finally:
            shutil.rmtree(tmp, ignore_errors=True)
    return out


def databases(name):
    """The folder holding <id>/<id>.sqlite once `name` is fetched."""
    d = DATASETS[name]
    return cache_dir() / (f"{name}_inner" if d.get("inner") else name) / d["databases"]


def main(argv):
    if len(argv) != 1 or argv[0] not in DATASETS:
        print(f"usage: ontology_fetch.py {{{'|'.join(DATASETS)}}}", file=sys.stderr)
        return 2
    d = DATASETS[argv[0]]
    try:
        archive = fetch(d["url"], d["sha256"], cache_dir() / f"{argv[0]}.zip")
        out = extract(archive, cache_dir() / argv[0])
        if d.get("inner"):
            extract(out / d["inner"], cache_dir() / f"{argv[0]}_inner")
        print(databases(argv[0]))
    except (FetchError, OSError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
