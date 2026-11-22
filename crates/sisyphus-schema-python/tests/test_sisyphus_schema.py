from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from typing import Any

import sisyphus_schema

FIXTURES_DIR = Path(__file__).resolve().parents[3] / "tests" / "fixtures" / "config"


def _assert_subset(
    tc: unittest.TestCase, actual: Any, expected: Any, path: str = "$"
) -> None:
    if isinstance(expected, dict):
        tc.assertIsInstance(
            actual, dict, f"{path}: expected dict, got {type(actual).__name__}"
        )
        for key, exp_val in expected.items():
            tc.assertIn(key, actual, f"{path}: missing key {key!r}")
            _assert_subset(tc, actual[key], exp_val, f"{path}.{key}")
    elif isinstance(expected, list):
        tc.assertIsInstance(
            actual, list, f"{path}: expected list, got {type(actual).__name__}"
        )
        tc.assertEqual(len(actual), len(expected), f"{path}: length mismatch")
        for idx, (act_item, exp_item) in enumerate(zip(actual, expected, strict=True)):
            _assert_subset(tc, act_item, exp_item, f"{path}[{idx}]")
    else:
        tc.assertIs(
            type(actual),
            type(expected),
            f"{path}: type mismatch ({actual!r} vs {expected!r})",
        )
        tc.assertEqual(actual, expected, f"{path}: value mismatch")


class TestSisyphusSchemaBinding(unittest.TestCase):
    def test_exports_and_exception_hierarchy(self) -> None:
        self.assertTrue(hasattr(sisyphus_schema, "load_config"))
        self.assertTrue(hasattr(sisyphus_schema, "loads_config"))
        self.assertTrue(hasattr(sisyphus_schema, "ConfigError"))
        self.assertTrue(issubclass(sisyphus_schema.ConfigError, ValueError))

    def test_loads_and_load_valid_overlay_fixture(self) -> None:
        toml_path = FIXTURES_DIR / "valid-overlay.toml"
        expected_path = FIXTURES_DIR / "valid-overlay.expected.json"
        if not toml_path.exists():
            self.skipTest(f"shared fixture not found at {toml_path}")

        expected = json.loads(expected_path.read_text(encoding="utf-8"))
        from_path = sisyphus_schema.load_config(toml_path)
        from_str_path = sisyphus_schema.load_config(str(toml_path))
        from_text = sisyphus_schema.loads_config(toml_path.read_text(encoding="utf-8"))

        self.assertIsInstance(from_path, dict)
        self.assertEqual(from_path, from_str_path)
        self.assertEqual(from_path, from_text)

        # Verify resolved repos match shared fixture contract, including exact bool/int/float types.
        _assert_subset(tc=self, actual={"repos": from_path["repos"]}, expected=expected)

        # Verify top-level settings and declared_storage_paths are serialized directly from core Config.
        for key in (
            "interval",
            "log_level",
            "concurrent_limit",
            "exporter_address",
            "json_api",
            "executor",
            "repos",
            "declared_storage_paths",
        ):
            self.assertIn(key, from_path)

    def test_declared_storage_paths_includes_unused_presets(self) -> None:
        raw = """
[presets.sync.unused_sync]
type = "shell_script"
script = "/worker/rsync.sh"
path = "/srv/unused-sync"

[presets.serve.unused_serve]
path = "/srv/unused-serve"

[[repos]]
name = "demo"
[repos.sync]
type = "external"
[repos.serve]
mode = "default"
path = "/srv/demo"
"""
        cfg = sisyphus_schema.loads_config(raw)
        self.assertIn("declared_storage_paths", cfg)
        declared = cfg["declared_storage_paths"]
        serialized = json.dumps(declared)
        self.assertIn("/srv/unused-sync", serialized)
        self.assertIn("/srv/unused-serve", serialized)
        self.assertIn("/srv/demo", serialized)

    def test_invalid_fixtures_raise_config_error(self) -> None:
        invalid_files = sorted(FIXTURES_DIR.glob("invalid-*.toml"))
        if not invalid_files:
            self.skipTest(f"no invalid fixtures found in {FIXTURES_DIR}")

        for path in invalid_files:
            with self.subTest(fixture=path.name):
                with self.assertRaises(sisyphus_schema.ConfigError) as ctx:
                    sisyphus_schema.load_config(path)
                self.assertIsInstance(ctx.exception, ValueError)
                self.assertIn(path.name, str(ctx.exception))
                with self.assertRaises(ValueError):
                    sisyphus_schema.loads_config(path.read_text(encoding="utf-8"))

    def test_io_and_utf8_errors(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            missing = tmp / "does-not-exist.toml"
            with self.assertRaises(FileNotFoundError):
                sisyphus_schema.load_config(missing)
            with self.assertRaises(OSError):
                sisyphus_schema.load_config(tmp)

            bad_utf8 = tmp / "bad-utf8.toml"
            bad_utf8.write_bytes(b"\xff\xfe\xfd")
            with self.assertRaises(sisyphus_schema.ConfigError):
                sisyphus_schema.load_config(bad_utf8)

    def test_invalid_toml_syntax_raises_config_error(self) -> None:
        with self.assertRaises(sisyphus_schema.ConfigError):
            sisyphus_schema.loads_config("[[repos]\nname = 'broken'")

        with tempfile.TemporaryDirectory() as tmpdir:
            broken = Path(tmpdir) / "broken-syntax.toml"
            broken.write_text("[[repos]\nname = 'broken'", encoding="utf-8")
            with self.assertRaises(sisyphus_schema.ConfigError) as ctx:
                sisyphus_schema.load_config(broken)
            self.assertIsInstance(ctx.exception, ValueError)
            self.assertIn("broken-syntax.toml", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
