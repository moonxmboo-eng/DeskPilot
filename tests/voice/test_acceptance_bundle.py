"""Tests for acceptance bundle completeness, Node ESM resolution, and missing-script guards."""
from __future__ import annotations

from pathlib import Path
import unittest

from tools.verify_acceptance_bundle import verify_node_esm, verify_static

HERE = Path(__file__).resolve().parent.parent.parent
ACC = HERE / "release-voice-acceptance"


class AcceptanceBundleTests(unittest.TestCase):
    def test_static_acceptance_bundle_integrity(self):
        if not ACC.is_dir():
            self.skipTest("release-voice-acceptance dir not present")
        res = verify_static(HERE, ACC)
        self.assertTrue(res["ok"], f"static bundle errors: {res['errors']}")
        self.assertGreaterEqual(res["shared_count"], 11)

    def test_node_esm_modules_resolve_and_mock_rpc(self):
        if not ACC.is_dir():
            self.skipTest("release-voice-acceptance dir not present")
        res = verify_node_esm(ACC)
        self.assertTrue(res.get("ok"), f"node ESM check failed: {res}")


if __name__ == "__main__":
    unittest.main()
