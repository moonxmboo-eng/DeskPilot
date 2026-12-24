"""Versioned offline model integrity verifier for DeskPilot local voice stack.

Strictly read-only against model files. Never downloads, moves, overwrites,
or executes files inside model directories.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
from typing import Any

MANIFEST_VERSION = "2026-12-22-v1"
LFS_HEADER = b"version https://git-lfs.github.com/spec/v1"
DUPLICATE_SUFFIX_RE = re.compile(r"\(\d+\)(\.[^.]*)?$")
TEMP_SUFFIXES = (".crdownload", ".part", ".tmp", ".download")

MANIFEST: dict[str, dict[str, Any]] = {
    "qwen-0.6b": {
        "rel_dir": "models/Qwen3-ASR-0.6B",
        "revision": "5eb144179a02acc5e5ba31e748d22b0cf3e303b0",
        "files": {
            "chat_template.json": {
                "size": 1161,
                "sha256": "75a8cfca24f00de72d796fbfed6858fc9614ef3dabd8696684cc3bc03a9c58ff",
            },
            "config.json": {
                "size": 6193,
                "sha256": "76d3ae4601ce939830b2517f4a6cadb86cc51316c3900af6b020b051c21a478c",
            },
            "generation_config.json": {
                "size": 142,
                "sha256": "1da527824d81e07118facff437e03f2e24a23311e3bdeb2368973fe77e5f275c",
            },
            "merges.txt": {
                "size": 1671853,
                "sha256": "8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5",
            },
            "model.safetensors": {
                "size": 1876091704,
                "sha256": "79d6cbd4c98c7bbffe9db2edac07f56cd6637d0d5944b27f6c2b8353840323ea",
            },
            "preprocessor_config.json": {
                "size": 330,
                "sha256": "45e120a4eda2c20c5d7f2ea9354e63536bf35e27aa573fb7cdf78017b378770d",
            },
            "tokenizer_config.json": {
                "size": 12487,
                "sha256": "4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c",
            },
            "vocab.json": {
                "size": 2776833,
                "sha256": "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910",
            },
        },
    },
    "qwen-1.7b": {
        "rel_dir": "models/Qwen3-ASR-1.7B",
        "revision": "7278e1e70fe206f11671096ffdd38061171dd6e5",
        "index_file": "model.safetensors.index.json",
        "expected_shards": [
            "model-00001-of-00002.safetensors",
            "model-00002-of-00002.safetensors",
        ],
        "files": {
            "chat_template.json": {
                "size": 1161,
                "sha256": "75a8cfca24f00de72d796fbfed6858fc9614ef3dabd8696684cc3bc03a9c58ff",
            },
            "config.json": {
                "size": 6194,
                "sha256": "2e74a751548b8ad7d7526d29365ad8144c345d8b412b1152d25dc6698452712f",
            },
            "generation_config.json": {
                "size": 142,
                "sha256": "1da527824d81e07118facff437e03f2e24a23311e3bdeb2368973fe77e5f275c",
            },
            "merges.txt": {
                "size": 1671853,
                "sha256": "8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5",
            },
            "model-00001-of-00002.safetensors": {
                "size": 4220320824,
                "sha256": "a4cd1f1a04d90b757dc7f7dd26254e69a013b19e80efe590a83c6a3bde8608d6",
            },
            "model-00002-of-00002.safetensors": {
                "size": 478200688,
                "sha256": "6e0b9d9e09e2e0238e7ef3cc8a484ab387e91b90f1900bedf88bc92d7929ccfc",
            },
            "model.safetensors.index.json": {
                "size": 64821,
                "sha256": "f994739fe38e5210b9e3e8ce6c6307315e2ceac3cb630e7b7414d69dce520f60",
            },
            "preprocessor_config.json": {
                "size": 330,
                "sha256": "45e120a4eda2c20c5d7f2ea9354e63536bf35e27aa573fb7cdf78017b378770d",
            },
            "tokenizer_config.json": {
                "size": 12487,
                "sha256": "4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c",
            },
            "vocab.json": {
                "size": 2776833,
                "sha256": "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910",
            },
        },
    },
    "silero-vad": {
        "rel_dir": "models/vad",
        "revision": "v5.0",
        "files": {
            "silero_vad.onnx": {
                "size": 2313101,
                "sha256": "6b99cbfd39246b6706f98ec13c7c50c6b299181f2474fa05cbc8046acc274396",
                "git_blob_sha1": "d0ccd9d7fc1f98033c04b4a2b03ed0e07e842a13",
            },
        },
    },
}


def profile_model_dir(root: Path, profile: str, *, manifest_override=None) -> Path:
    table = manifest_override if manifest_override is not None else MANIFEST
    if profile not in table:
        raise ValueError(f"Unknown model profile: {profile!r}")
    return Path(root).resolve() / table[profile]["rel_dir"]


def _hash_file(path: Path, *, want_git_blob: bool = False) -> tuple[str, str | None]:
    sha256 = hashlib.sha256()
    sha1 = None
    if want_git_blob:
        size = path.stat().st_size
        sha1 = hashlib.sha1()
        sha1.update(f"blob {size}\0".encode("ascii"))
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(4 * 1024 * 1024)
            if not chunk:
                break
            sha256.update(chunk)
            if sha1 is not None:
                sha1.update(chunk)
    return sha256.hexdigest().lower(), (sha1.hexdigest().lower() if sha1 is not None else None)


def _is_within(child: Path, parent: Path) -> bool:
    try:
        child.resolve().relative_to(parent.resolve())
        return True
    except ValueError:
        return False


def _load_cache(cache_path: Path) -> dict[str, Any]:
    if not cache_path.is_file():
        return {"version": MANIFEST_VERSION, "entries": {}}
    try:
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and data.get("version") == MANIFEST_VERSION and isinstance(data.get("entries"), dict):
            return data
    except Exception:
        pass
    return {"version": MANIFEST_VERSION, "entries": {}}


def _save_cache(cache_path: Path, data: dict[str, Any]) -> None:
    try:
        cache_path.parent.mkdir(parents=True, exist_ok=True)
        tmp = cache_path.with_suffix(cache_path.suffix + ".tmp")
        tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
        os.replace(tmp, cache_path)
    except Exception:
        pass


def verify_model(
    root: Path,
    profile: str,
    *,
    manifest_override: dict[str, dict[str, Any]] | None = None,
    use_cache: bool = False,
    cache_path: Path | None = None,
) -> list[str]:
    """Verify a model profile directory strictly against pinned manifest.

    Returns a list of human-readable error strings (empty list means fully valid).
    """
    table = manifest_override if manifest_override is not None else MANIFEST
    if profile not in table:
        return [f"unknown profile: {profile!r} (allowed: {', '.join(sorted(table))})"]

    spec = table[profile]
    root_path = Path(root).resolve()
    model_dir = root_path / spec["rel_dir"]
    if not model_dir.exists() or not model_dir.is_dir():
        missing = ", ".join(sorted(spec["files"]))
        return [f"[{profile}] missing directory {model_dir} (missing files: {missing})"]

    if not _is_within(model_dir, root_path):
        return [f"[{profile}] model directory escapes root: {model_dir}"]

    errors: list[str] = []
    # Detect duplicate download suffixes like `config (1).json` or incomplete temp downloads.
    for entry in sorted(model_dir.iterdir()):
        name = entry.name
        low = name.lower()
        if entry.is_symlink() and not _is_within(entry, model_dir):
            errors.append(f"[{profile}] symlink escapes model dir: {name}")
        if DUPLICATE_SUFFIX_RE.search(name):
            errors.append(f"[{profile}] duplicate download suffix detected: {name}")
        if any(low.endswith(sfx) for sfx in TEMP_SUFFIXES):
            errors.append(f"[{profile}] incomplete download file detected: {name}")

    cache_file = cache_path or (root_path / ".voice-eval" / "manifest_cache.json")
    cache_data = _load_cache(cache_file) if use_cache else {"version": MANIFEST_VERSION, "entries": {}}
    cache_entries = cache_data["entries"]
    cache_dirty = False

    for fname, meta in sorted(spec["files"].items()):
        fpath = model_dir / fname
        if not fpath.exists() or not fpath.is_file():
            errors.append(f"[{profile}] missing file: {fname}")
            continue
        if not _is_within(fpath, model_dir):
            errors.append(f"[{profile}] file escapes model dir: {fname}")
            continue

        st = fpath.stat()
        actual_size = int(st.st_size)
        expected_size = int(meta["size"])

        # Inspect small header for Git LFS pointers or HTML web pages saved as files.
        head = b""
        try:
            with fpath.open("rb") as fh:
                head = fh.read(512)
        except OSError as exc:
            errors.append(f"[{profile}] unreadable file {fname}: {exc}")
            continue

        if head.startswith(LFS_HEADER):
            errors.append(f"[{profile}] Git LFS pointer detected instead of real file: {fname}")
            continue

        if fname.lower().endswith(".json"):
            stripped = head.lstrip().lower()
            if stripped.startswith(b"<!doctype") or stripped.startswith(b"<html"):
                errors.append(f"[{profile}] HTML error page saved as JSON: {fname}")
                continue
            try:
                json.loads(fpath.read_text(encoding="utf-8"))
            except Exception as exc:
                errors.append(f"[{profile}] invalid JSON in {fname}: {exc}")
                continue

        if actual_size != expected_size:
            errors.append(f"[{profile}] size mismatch for {fname}: got {actual_size}, expected {expected_size}")
            continue

        cache_key = f"{spec.get('revision', '')}/{spec['rel_dir']}/{fname}"
        want_blob = "git_blob_sha1" in meta
        cached = cache_entries.get(cache_key) if use_cache else None
        if (
            isinstance(cached, dict)
            and cached.get("size") == actual_size
            and cached.get("mtime_ns") == st.st_mtime_ns
            and cached.get("sha256") == meta["sha256"].lower()
            and (not want_blob or cached.get("git_blob_sha1") == meta["git_blob_sha1"].lower())
        ):
            continue

        try:
            got_sha256, got_blob = _hash_file(fpath, want_git_blob=want_blob)
        except OSError as exc:
            errors.append(f"[{profile}] failed hashing {fname}: {exc}")
            continue

        if got_sha256 != meta["sha256"].lower():
            errors.append(f"[{profile}] sha256 mismatch for {fname}: got {got_sha256}, expected {meta['sha256'].lower()}")
            continue

        if want_blob and got_blob != meta["git_blob_sha1"].lower():
            errors.append(
                f"[{profile}] git blob mismatch for {fname}: got {got_blob}, expected {meta['git_blob_sha1'].lower()}"
            )
            continue

        if use_cache:
            entry_val: dict[str, Any] = {
                "size": actual_size,
                "mtime_ns": st.st_mtime_ns,
                "sha256": got_sha256,
            }
            if want_blob and got_blob is not None:
                entry_val["git_blob_sha1"] = got_blob
            cache_entries[cache_key] = entry_val
            cache_dirty = True

    # Verify shard index weight_map for sharded models (e.g. 1.7B).
    index_name = spec.get("index_file")
    expected_shards = spec.get("expected_shards")
    if index_name and expected_shards:
        index_path = model_dir / index_name
        if index_path.is_file():
            try:
                idx_obj = json.loads(index_path.read_text(encoding="utf-8"))
                wmap = idx_obj.get("weight_map")
                if not isinstance(wmap, dict) or not wmap:
                    errors.append(f"[{profile}] weight_map missing or empty in {index_name}")
                else:
                    bad_vals = []
                    shard_set = set()
                    for tensor_name, target in wmap.items():
                        if not isinstance(target, str) or not target:
                            bad_vals.append(f"{tensor_name}={target!r}")
                            continue
                        if (
                            ".." in target
                            or "/" in target
                            or "\\" in target
                            or os.path.isabs(target)
                            or Path(target).is_absolute()
                        ):
                            bad_vals.append(f"{tensor_name}={target!r}")
                            continue
                        shard_set.add(target)
                    if bad_vals:
                        errors.append(f"[{profile}] weight_map contains invalid paths: {', '.join(bad_vals[:5])}")
                    expected_set = set(expected_shards)
                    if shard_set != expected_set:
                        errors.append(
                            f"[{profile}] weight_map shard set mismatch: got {sorted(shard_set)}, expected {sorted(expected_set)}"
                        )
            except Exception as exc:
                errors.append(f"[{profile}] failed reading weight_map from {index_name}: {exc}")

    if use_cache and cache_dirty:
        _save_cache(cache_file, cache_data)

    return errors


def all_profiles() -> list[str]:
    return list(MANIFEST.keys())
