import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("rust_advisories", Path(__file__).with_name("check_rust_advisories.py"))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class AdvisoryPolicyTests(unittest.TestCase):
    def test_reviews_never_cover_another_version_lock_or_advisory(self):
        policy = {"reviews": [{"package": "example", "version": "1.0.0", "locks": ["Cargo.lock"], "advisories": ["TEST-1"], "reason": "Exact reachability review"}]}
        self.assertTrue(module.reviewed(policy, "example", "1.0.0", {"Cargo.lock"}, "TEST-1"))
        for name, version, locks, advisory in [
            ("other", "1.0.0", {"Cargo.lock"}, "TEST-1"),
            ("example", "1.0.1", {"Cargo.lock"}, "TEST-1"),
            ("example", "1.0.0", {"Cargo.lock", "apps/shadowless-app/Cargo.lock"}, "TEST-1"),
            ("example", "1.0.0", {"Cargo.lock"}, "TEST-2"),
        ]:
            self.assertFalse(module.reviewed(policy, name, version, locks, advisory))

    def test_a_security_finding_cannot_be_hidden_by_a_maintenance_record(self):
        maintenance = {"package": {"name": "example"}, "database_specific": {"informational": "unmaintained"}}
        security = {"package": {"name": "example"}, "database_specific": {"informational": None}}
        self.assertTrue(module.informational({"affected": [maintenance]}, "example"))
        self.assertFalse(module.informational({"affected": [maintenance, security]}, "example"))
        self.assertFalse(module.informational({"affected": [maintenance]}, "other"))

    def test_live_locks_and_model_review_are_complete(self):
        root = Path(__file__).resolve().parents[2]
        calls = []
        def fake(endpoint, payload=None):
            calls.append(endpoint)
            self.assertEqual(endpoint, "querybatch")
            return {"results": [{} for _ in payload["queries"]]}
        self.assertFalse(module.check(root, fake))
        self.assertGreater(len(calls), 1)

    def test_network_failure_does_not_produce_a_clean_result(self):
        def failed(*args):
            raise OSError("synthetic network failure")
        with self.assertRaisesRegex(OSError, "synthetic network failure"):
            module.check(Path(__file__).resolve().parents[2], failed)


if __name__ == "__main__":
    unittest.main()
