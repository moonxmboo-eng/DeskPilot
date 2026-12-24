"""Unit tests for tools.voice_manifest (offline, tiny temp fixtures only)."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import tempfile
import unittest

from tools.voice_manifest import verify_model


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _git_blob_sha1(data: bytes) -> str:
    header = f"blob {len(data)}\0".encode("ascii")
    return hashlib.sha1(header + data).hexdigest()


class ManifestTests(unittest.TestCase):
    def _make_1_7b_fixture(self, root: Path, *, include_shard2: bool = True, weight_map_override=None):
        model_dir = root / "models" / "Qwen3-ASR-1.7B"
        model_dir.mkdir(parents=True, exist_ok=True)
        shard1 = b"tiny-shard-1-fixture"
        shard2 = b"tiny-shard-2-fixture"
        index_obj = {
            "weight_map": weight_map_override
            if weight_map_override is not None
            else {
                "layer.0.weight": "model-00001-of-00002.safetensors",
                "layer.1.weight": "model-00002-of-00002.safetensors",
            }
        }
        index_bytes = json.dumps(index_obj).encode("utf-8")
        cfg_bytes = json.dumps({"model_type": "qwen3_asr"}).encode("utf-8")

        files = {
            "config.json": cfg_bytes,
            "model-00001-of-00002.safetensors": shard1,
            "model-00002-of-00002.safetensors": shard2,
            "model.safetensors.index.json": index_bytes,
        }
        for name, data in files.items():
            if name == "model-00002-of-00002.safetensors" and not include_shard2:
                continue
            (model_dir / name).write_bytes(data)

        manifest = {
            "qwen-1.7b": {
                "rel_dir": "models/Qwen3-ASR-1.7B",
                "revision": "test-rev",
                "expected_shards": [
                    "model-00001-of-00002.safetensors",
                    "model-00002-of-00002.safetensors",
                ],
                "index_file": "model.safetensors.index.json",
                "files": {
                    name: {"size": len(data), "sha256": _sha256(data)}
                    for name, data in files.items()
                },
            }
        }
        return model_dir, manifest

    def test_missing_second_shard(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, manifest = self._make_1_7b_fixture(root, include_shard2=False)
            errors = verify_model(root, "qwen-1.7b", manifest_override=manifest)
            self.assertTrue(errors, "expected error for missing second shard")
            self.assertTrue(
                any("model-00002-of-00002.safetensors" in e for e in errors),
                f"missing exact shard filename in errors: {errors}",
            )

    def test_wrong_config_same_filename(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            model_dir, manifest = self._make_1_7b_fixture(root)
            (model_dir / "config.json").write_bytes(json.dumps({"model_type": "wrong"}).encode("utf-8"))
            errors = verify_model(root, "qwen-1.7b", manifest_override=manifest)
            self.assertTrue(any("config.json" in e for e in errors), f"expected config.json error: {errors}")

    def test_lfs_pointer(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            model_dir, manifest = self._make_1_7b_fixture(root)
            lfs = (
                b"version https://git-lfs.github.com/spec/v1\n"
                b"oid sha256:0000000000000000000000000000000000000000000000000000000000000000\n"
                b"size 1234\n"
            )
            (model_dir / "model-00001-of-00002.safetensors").write_bytes(lfs)
            errors = verify_model(root, "qwen-1.7b", manifest_override=manifest)
            self.assertTrue(any("LFS" in e or "lfs" in e.lower() for e in errors), f"expected LFS error: {errors}")

    def test_html_json_and_duplicate_suffix(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            model_dir, manifest = self._make_1_7b_fixture(root)
            (model_dir / "config.json").write_bytes(b"<!DOCTYPE html><html><body>404</body></html>")
            (model_dir / "config (1).json").write_bytes(b"{}")
            errors = verify_model(root, "qwen-1.7b", manifest_override=manifest)
            self.assertTrue(any("HTML" in e or "html" in e.lower() for e in errors), f"expected HTML error: {errors}")
            self.assertTrue(any("config (1).json" in e for e in errors), f"expected duplicate suffix error: {errors}")

    def test_weight_map_rejects_traversal(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, manifest = self._make_1_7b_fixture(
                root,
                weight_map_override={
                    "layer.0.weight": "../escape.safetensors",
                    "layer.1.weight": "model-00002-of-00002.safetensors",
                },
            )
            errors = verify_model(root, "qwen-1.7b", manifest_override=manifest)
            self.assertTrue(any("weight_map" in e for e in errors), f"expected weight_map error: {errors}")

    def test_valid_fixture_and_cache(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, manifest = self._make_1_7b_fixture(root)
            cache = root / "cache.json"
            self.assertEqual(
                verify_model(root, "qwen-1.7b", manifest_override=manifest, use_cache=True, cache_path=cache),
                [],
            )
            self.assertTrue(cache.is_file())
            # Cached second pass still succeeds
            self.assertEqual(
                verify_model(root, "qwen-1.7b", manifest_override=manifest, use_cache=True, cache_path=cache),
                [],
            )

    def test_silero_git_blob_check(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            vad_dir = root / "models" / "vad"
            vad_dir.mkdir(parents=True)
            data = b"tiny-vad"
            (vad_dir / "silero_vad.onnx").write_bytes(data)
            manifest = {
                "silero-vad": {
                    "rel_dir": "models/vad",
                    "revision": "v5.0",
                    "files": {
                        "silero_vad.onnx": {
                            "size": len(data),
                            "sha256": _sha256(data),
                            "git_blob_sha1": _git_blob_sha1(data),
                        }
                    },
                }
            }
            self.assertEqual(verify_model(root, "silero-vad", manifest_override=manifest), [])
            manifest["silero-vad"]["files"]["silero_vad.onnx"]["git_blob_sha1"] = "0" * 40
            errors = verify_model(root, "silero-vad", manifest_override=manifest)
            self.assertTrue(any("git blob" in e.lower() for e in errors), f"expected git blob error: {errors}")


if __name__ == "__main__":
    unittest.main()
