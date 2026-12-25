"""The files listed for the public repository must be enough to compile the crate."""
import json
import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]


class PublicFilesTest(unittest.TestCase):
    def test_every_compiled_module_is_listed(self):
        listed = set(json.loads((ROOT / "public.json").read_text(encoding="utf-8"))["files"])
        self.assertIn("src/build.rs", listed)
        missing = []
        for name in sorted(f for f in listed if f.startswith("src/") and f.endswith(".rs")):
            text = (ROOT / name).read_text(encoding="utf-8")
            for match in re.finditer(r"^(#\[cfg\(internal\)\]\n)?(?:pub )?mod (\w+);", text, re.M):
                gated, module = match.groups()
                if not gated and f"src/{module}.rs" not in listed:
                    missing.append(module)
        self.assertEqual(missing, [])


if __name__ == "__main__":
    unittest.main()
