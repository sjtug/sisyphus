from __future__ import annotations

import json
from pathlib import Path
import pytest

import sisyphus_schema

REPO_ROOT = Path(__file__).resolve().parents[3]
FIXTURES_DIR = REPO_ROOT / "tests" / "fixtures" / "config"
EXAMPLE_CONFIG = REPO_ROOT / "crates" / "sisyphus-schema" / "config.example.kdl"


def test_valid_overlay_matches_expected_contract() -> None:
    cfg = sisyphus_schema.load_config(str(FIXTURES_DIR / "valid-overlay.kdl"))
    expected = json.loads((FIXTURES_DIR / "valid-overlay.expected.json").read_text())
    assert cfg["repos"] == expected["repos"]


def test_loads_config_matches_load_config() -> None:
    text = (FIXTURES_DIR / "valid-overlay.kdl").read_text()
    assert sisyphus_schema.loads_config(text) == sisyphus_schema.load_config(
        str(FIXTURES_DIR / "valid-overlay.kdl")
    )


def test_load_configs_layers_multiple_kdl_files(tmp_path: Path) -> None:
    runtime = tmp_path / "runtime.kdl"
    runtime.write_text('log-level warn\nscheduler poll-interval="5s" concurrent-limit=12\n')
    templates = tmp_path / "templates.kdl"
    templates.write_text(
        'defaults { sync max-attempts=4 retry-interval="30s" }\n'
        'template "rsync" {\n'
        '    param "source"\n'
        '    param "interval" default="6h"\n'
        '    sync script="/bin/rsync" source="{source}" interval="{interval}" path="/srv/mirror/{name}"\n'
        '}\n'
    )
    site = tmp_path / "site.kdl"
    site.write_text('(rsync)repo "debian" source="rsync://deb.example/debian/"\n')

    cfg = sisyphus_schema.load_configs([str(runtime), str(templates), str(site)])
    assert cfg["log_level"] == "warn"
    assert cfg["scheduler"]["concurrent_limit"] == 12
    assert len(cfg["repos"]) == 1
    repo = cfg["repos"][0]
    assert repo["name"] == "debian"
    assert repo["sync"]["type"] == "command"
    assert repo["sync"]["path"] == "/srv/mirror/debian"
    assert repo["sync"]["max_attempts"] == 4


def test_example_config_loads() -> None:
    cfg = sisyphus_schema.load_config(str(EXAMPLE_CONFIG))
    names = [r["name"] for r in cfg["repos"]]
    assert names == ["example/rsync", "example/redir"]


@pytest.mark.parametrize("fixture", sorted(FIXTURES_DIR.glob("invalid*.kdl")))
def test_invalid_fixtures_raise_config_error(fixture: Path) -> None:
    with pytest.raises(sisyphus_schema.ConfigError):
        sisyphus_schema.load_config(str(fixture))


def test_missing_file_raises_os_error(tmp_path: Path) -> None:
    with pytest.raises(OSError):
        sisyphus_schema.load_config(str(tmp_path / "does-not-exist.kdl"))
