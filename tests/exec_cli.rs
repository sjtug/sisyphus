#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

fn sisyphus_bin() -> &'static str {
    env!("CARGO_BIN_EXE_sisyphus")
}

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write script");
    let mut perms = fs::metadata(&path).expect("stat script").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).expect("chmod script");
    path
}

fn write_config(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, content).expect("write config");
    path
}

fn parse_kv_lines(stdout: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.to_owned(), v.to_owned());
        }
    }
    map
}

#[test]
fn bare_sisyphus_shows_help_and_cli_rejects_bad_invocations() {
    let bare = Command::new(sisyphus_bin()).output().unwrap();
    let stderr = String::from_utf8_lossy(&bare.stderr);
    assert!(
        stderr.contains("Usage: sisyphus"),
        "bare sisyphus should print usage help, got: {stderr}"
    );

    let tmp = TempDir::new().unwrap();
    let cfg = write_config(
        tmp.path(),
        "config.kdl",
        r#"repo "demo" { sync script="/bin/true" interval="1min" }"#,
    );

    // Neither --instance nor literal repo
    let neither = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(!neither.status.success());

    // Both --instance and literal repo
    let both = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .args(["--instance", "demo", "demo"])
        .output()
        .unwrap();
    assert!(!both.status.success());

    // `sisyphus serve` without `-c <config>` fails cleanly
    let serve = Command::new(sisyphus_bin()).arg("serve").output().unwrap();
    assert!(!serve.status.success());

    // `sisyphus config check` succeeds
    let check = Command::new(sisyphus_bin())
        .args(["config", "check", "-c"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(String::from_utf8_lossy(&check.stdout).contains("OK: 1 repos"));
}

#[test]
fn exec_preserves_pid_exit_codes_literal_argv_and_sisyphus_only_env() {
    let tmp = TempDir::new().unwrap();
    let pid_script = write_executable(tmp.path(), "print-pid.sh", "#!/bin/sh\necho $$\n");
    let exit42_script = write_executable(tmp.path(), "exit-42.sh", "#!/bin/sh\nexit 42\n");
    let dump_script = write_executable(
        tmp.path(),
        "dump.sh",
        "#!/bin/sh\nprintf 'ARGC=%s\\n' \"$#\"\ni=0\nfor a in \"$@\"; do i=$((i+1)); printf 'ARG%d=%s\\n' \"$i\" \"$a\"; done\nenv | grep -E '^(SISYPHUS_|LUG_|KEEP_ME)' | sort\n",
    );

    let templates = write_config(
        tmp.path(),
        "templates.kdl",
        &format!(
            r#"
defaults {{
    sync interval="1min"
}}
template "dump" {{
    param "tag"
    sync script="{dump}" path="/srv/mirror/{{name}}" {{
        args "--tag" "{{tag}}" "--glob" "*/debug/*" "" "$UNEXPANDED"
        env use_proxy=#true ignore_vanish=#false
    }}
}}
"#,
            dump = dump_script.display(),
        ),
    );
    let site = write_config(
        tmp.path(),
        "site.kdl",
        &format!(
            r#"
repo "pid-check" {{ sync script="{pid}" }}
repo "fail-42" {{ sync script="{exit42}" }}
(dump)repo "a/_b" tag="v1"
repo "paused" {{ sync enabled=#false script="{pid}" }}
"#,
            pid = pid_script.display(),
            exit42 = exit42_script.display(),
        ),
    );

    // Same PID via execve
    let child = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&templates)
        .args(["-c"])
        .arg(&site)
        .arg("pid-check")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let expected_pid = child.id().to_string();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected_pid);

    // Exact exit code 42
    let fail = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&templates)
        .args(["-c"])
        .arg(&site)
        .arg("fail-42")
        .output()
        .unwrap();
    assert_eq!(fail.status.code(), Some(42));

    // Exact literal argv + SISYPHUS_* only + LUG_* stripped + false -> "0"
    let dump = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&templates)
        .args(["-c"])
        .arg(&site)
        .args(["--instance", "a_s__b"])
        .env("KEEP_ME", "yes")
        .env("LUG_stale", "must_die")
        .env("SISYPHUS_stale", "must_die")
        .output()
        .unwrap();
    assert!(
        dump.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dump.stderr)
    );
    let kv = parse_kv_lines(&String::from_utf8_lossy(&dump.stdout));
    assert_eq!(kv.get("ARGC").map(String::as_str), Some("6"));
    assert_eq!(kv.get("ARG1").map(String::as_str), Some("--tag"));
    assert_eq!(kv.get("ARG2").map(String::as_str), Some("v1"));
    assert_eq!(kv.get("ARG3").map(String::as_str), Some("--glob"));
    assert_eq!(kv.get("ARG4").map(String::as_str), Some("*/debug/*"));
    assert_eq!(kv.get("ARG5").map(String::as_str), Some(""));
    assert_eq!(kv.get("ARG6").map(String::as_str), Some("$UNEXPANDED"));
    assert_eq!(kv.get("KEEP_ME").map(String::as_str), Some("yes"));
    assert_eq!(kv.get("SISYPHUS_name").map(String::as_str), Some("a/_b"));
    assert_eq!(kv.get("SISYPHUS_use_proxy").map(String::as_str), Some("1"));
    assert_eq!(
        kv.get("SISYPHUS_ignore_vanish").map(String::as_str),
        Some("0")
    );
    assert!(!kv.keys().any(|k| k.starts_with("LUG_")));
    assert!(!kv.contains_key("SISYPHUS_stale"));

    // Dry-run prints resolved JSON without running script
    let dry = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&templates)
        .args(["-c"])
        .arg(&site)
        .args(["--dry-run", "a/_b"])
        .output()
        .unwrap();
    assert!(dry.status.success());
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["repo"], "a/_b");
    assert_eq!(dry_json["args"][1], "v1");

    // Paused repo rejected without --allow-disabled, allowed with it
    let paused_err = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&templates)
        .args(["-c"])
        .arg(&site)
        .arg("paused")
        .output()
        .unwrap();
    assert!(!paused_err.status.success());

    let paused_ok = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&templates)
        .args(["-c"])
        .arg(&site)
        .args(["--allow-disabled", "paused"])
        .output()
        .unwrap();
    assert!(paused_ok.status.success());
}

#[test]
fn exec_preserves_non_utf8_inherited_env_while_stripping_prefixed_keys() {
    let tmp = TempDir::new().unwrap();
    let print_raw = write_executable(
        tmp.path(),
        "print-raw.sh",
        "#!/bin/sh\nprintf '%s' \"$RAW_NON_UTF8\"\n",
    );
    let cfg = write_config(
        tmp.path(),
        "config.kdl",
        &format!(
            r#"repo "raw-env" {{ sync script="{}" interval="1min" }}"#,
            print_raw.display()
        ),
    );
    let raw_bytes = b"prefix\xffsuffix".to_vec();
    let out = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .arg("raw-env")
        .env("RAW_NON_UTF8", OsString::from_vec(raw_bytes.clone()))
        .env(OsString::from_vec(b"SISYPHUS_raw\xff".to_vec()), "strip")
        .env(OsString::from_vec(b"LUG_raw\xff".to_vec()), "strip")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, raw_bytes);
}
