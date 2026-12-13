use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sisyphus::config::Config;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config")
}

fn compare(path: &str, expected: &Value, actual: &Value, mismatches: &mut Vec<String>) {
    match (expected, actual) {
        (Value::Object(exp), Value::Object(act)) => {
            for (k, ev) in exp {
                match act.get(k) {
                    Some(av) => compare(&format!("{path}.{k}"), ev, av, mismatches),
                    None => mismatches.push(format!("{path}.{k}: missing key (expected {ev})")),
                }
            }
        }
        (Value::Array(exp), Value::Array(act)) => {
            if exp.len() != act.len() {
                mismatches.push(format!("{path}: len {} != {}", exp.len(), act.len()));
            }
            for (i, (ev, av)) in exp.iter().zip(act.iter()).enumerate() {
                compare(&format!("{path}[{i}]"), ev, av, mismatches);
            }
        }
        (Value::Number(e), Value::Number(a))
            if (e.is_i64() || e.is_u64()) == (a.is_i64() || a.is_u64()) && e == a => {}
        _ if expected == actual && !expected.is_number() => {}
        _ => mismatches.push(format!("{path}: expected {expected}, got {actual}")),
    }
}

#[test]
fn valid_overlay_matches_expected() {
    let dir = fixtures_dir();
    let raw_kdl = fs::read_to_string(dir.join("valid-overlay.kdl")).expect("read valid fixture");
    let raw_expected =
        fs::read_to_string(dir.join("valid-overlay.expected.json")).expect("read expected JSON");

    let config = Config::from_kdl_str(&raw_kdl).expect("valid-overlay.kdl should parse");
    let expected: Value = serde_json::from_str(&raw_expected).expect("parse expected JSON");
    let expected_repos = expected.get("repos").expect("missing top-level `repos`");
    let actual_repos = serde_json::to_value(&config.repos).expect("serialize config.repos");

    let mut mismatches = Vec::new();
    compare("$.repos", expected_repos, &actual_repos, &mut mismatches);
    assert!(
        mismatches.is_empty(),
        "valid-overlay.kdl mismatches:\n  - {}",
        mismatches.join("\n  - ")
    );
}

#[test]
fn invalid_fixtures_are_rejected() {
    let mut paths: Vec<PathBuf> = fs::read_dir(fixtures_dir())
        .expect("read fixtures dir")
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("invalid") && n.ends_with(".kdl"))
        })
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no invalid*.kdl fixtures found");

    for path in paths {
        let raw = fs::read_to_string(&path).expect("read invalid fixture");
        assert!(
            Config::from_kdl_str(&raw).is_err(),
            "{} should be rejected",
            path.display()
        );
    }
}

#[test]
fn template_args_use_merged_fields_even_with_same_named_params() {
    let cfg = Config::from_kdl_str(
        r#"
template "copy" {
    param "source"
    param "path"
    sync script="/bin/true" interval="1h" source="{source}" path="{path}" {
        args "{source}" "{path}"
        append-args "{source}:{path}"
    }
}
(copy)repo "demo" source="original" path="/old" {
    sync source="override" path="/new/{name}"
}
"#,
    )
    .unwrap();
    let sync = &cfg.find_repo("demo").unwrap().sync;
    assert_eq!(sync.args, ["override", "/new/demo", "override:/new/demo"]);
}

#[test]
fn template_args_unescape_once_without_expanding_inserted_values() {
    let cfg = Config::from_kdl_str(
        r#"
template "copy" {
    param "source"
    param "path"
    param "label"
    sync script="/bin/true" interval="1h" source="upstream:{source}" path="/srv/{path}" {
        args "{{source}}" "{{{path}}}" "{label}"
        append-args "{source}" "{{path}}"
    }
}
(copy)repo "demo" source="{path}" path="{name}" label="{source}:{{path}}"
"#,
    )
    .unwrap();
    let sync = &cfg.find_repo("demo").unwrap().sync;
    assert_eq!(sync.source.as_deref(), Some("upstream:{path}"));
    assert_eq!(sync.path.as_deref(), Some("/srv/{name}"));
    assert_eq!(
        sync.args,
        [
            "{source}",
            "{/srv/{name}}",
            "{source}:{{path}}",
            "upstream:{path}",
            "{path}"
        ]
    );
}

#[test]
fn template_args_cannot_fall_back_to_param_after_source_is_cleared() {
    let err = Config::from_kdl_str(
        r#"
template "copy" {
    param "source"
    sync script="/bin/true" interval="1h" source="{source}" {
        append-args "{source}"
    }
}
(copy)repo "demo" source="original" { sync source=#null }
"#,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("references '{source}' but `sync.source` is not set"),
        "{err}"
    );
}

#[test]
fn unused_template_reports_placeholder_errors() {
    for (arg, expected) in [
        ("{", "unterminated '{' placeholder"),
        ("}", "unmatched '}'"),
        ("{a{b}", "nested '{' inside placeholder"),
        ("{}", "empty placeholder '{}' is not allowed"),
        ("{other}", "unknown placeholder '{other}'"),
    ] {
        let kdl = format!(r#"template "unused" {{ sync {{ args "{arg}" }} }}"#);
        let err = Config::from_kdl_str(&kdl).unwrap_err();
        assert!(err.to_string().contains(expected), "{arg:?}: {err}");
    }
}

#[test]
fn example_config_parses_cleanly() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/sisyphus-schema/config.example.kdl");
    let raw = fs::read_to_string(&path).expect("read crates/sisyphus-schema/config.example.kdl");
    let cfg = Config::from_kdl_str(&raw).expect("config.example.kdl should parse");
    assert_eq!(cfg.scheduler.poll_interval.to_string(), "10s");
    assert_eq!(cfg.metrics.listen, vec![":8081"]);
    assert_eq!(cfg.api.public.listen, vec!["172.31.0.1:7001"]);
    assert_eq!(
        cfg.api.admin.unix_socket.as_deref(),
        Some(Path::new("/run/sisyphus/sisyphus.sock"))
    );
    assert_eq!(cfg.executor.systemd.record_missing_grace.to_string(), "30s");
    let rsync_repo = cfg.find_repo("example/rsync").expect("example/rsync repo");
    assert_eq!(
        rsync_repo.sync.interval.as_ref().map(ToString::to_string),
        Some("1h".to_owned())
    );
    assert_eq!(
        rsync_repo.sync.retry_interval.map(|t| t.to_string()),
        Some("1min".to_owned())
    );
    assert_eq!(
        rsync_repo.sync.args,
        vec!["--delay-updates", "--exclude", "*/debug/*"]
    );
}
