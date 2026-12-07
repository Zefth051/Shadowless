"""Unit tests for the reference token store model (CI-safe: no portal, no GPU)."""
import os, stat, sys, tempfile, unittest
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tokenstore as ts
A, B, C = "A" * 22, "B" * 22, "C" * 22
class T(unittest.TestCase):
    def setUp(self): self.d = tempfile.mkdtemp(); self.p = os.path.join(self.d, "s", "tok")
    def test_modes_and_roundtrip(self):
        ts.save(self.p, A); self.assertEqual(ts.load(self.p), A)
        self.assertEqual(stat.S_IMODE(os.stat(self.p).st_mode), 0o600); self.assertEqual(stat.S_IMODE(os.stat(os.path.dirname(self.p)).st_mode), 0o700)
    def test_crash_before_rename_keeps_last_good(self):
        ts.save(self.p, A); ts.save(self.p, B); tmp = ts.save(self.p, C, _crash_after_tmp=True)
        self.assertEqual(ts.load(self.p), B); self.assertEqual(stat.S_IMODE(os.stat(tmp).st_mode), 0o600)
    def test_truncated_file_recovers_from_bak(self):
        ts.save(self.p, A); ts.save(self.p, B); open(self.p, "w").write("")
        self.assertIn(ts.load(self.p), (A, B))
    def test_malformed_rejected(self):
        for bad in ("", "../../etc/passwd", "a b c d e f g h", "x" * 300, "short"): self.assertFalse(ts.valid(bad))
        with self.assertRaises(ValueError): ts.save(self.p, "../x")
    def test_adopt_from_gsr_file(self):
        g = os.path.join(self.d, "gsr"); open(g, "w").write(A + "\n"); self.assertTrue(ts.adopt_from_gsr(g, self.p)); self.assertEqual(ts.load(self.p), A)
        open(g, "w").write("garbage!"); self.assertFalse(ts.adopt_from_gsr(g, self.p)); self.assertEqual(ts.load(self.p), A)
if __name__ == "__main__": unittest.main()
