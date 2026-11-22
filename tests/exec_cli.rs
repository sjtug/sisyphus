#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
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
fn cli_rejects_ambiguous_or_missing_identity_and_missing_serve_config() {
    let tmp = TempDir::new().unwrap();
    let cfg = write_config(
        tmp.path(),
        "config.toml",
        r#"
[[repos]]
name = "demo"
[repos.sync]
type = "shell_script"
interval = 60
script = "/bin/true"
"#,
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
}

#[test]
fn exec_preserves_pid_and_exit_codes() {
    let tmp = TempDir::new().unwrap();
    let pid_script = write_executable(tmp.path(), "print-pid.sh", "#!/bin/sh\necho $$\n");
    let exit42_script = write_executable(tmp.path(), "exit-42.sh", "#!/bin/sh\nexit 42\n");

    let cfg = write_config(
        tmp.path(),
        "config.toml",
        &format!(
            r#"
[defaults.sync]
type = "shell_script"
interval = 60

[[repos]]
name = "pid-check"
[repos.sync]
script = "{pid}"

[[repos]]
name = "fail-42"
[repos.sync]
script = "{exit42}"
"#,
            pid = pid_script.display(),
            exit42 = exit42_script.display(),
        ),
    );

    // Spawn sisyphus exec and confirm the exec'd script reports the exact same PID.
    let child = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .arg("pid-check")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let spawned_pid = child.id();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reported_pid: u32 = String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .expect("script should print numeric PID");
    assert_eq!(reported_pid, spawned_pid);

    // Exact non-zero exit code 42.
    let out42 = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .arg("fail-42")
        .output()
        .unwrap();
    assert_eq!(out42.status.code(), Some(42));
}

#[test]
fn exec_resolves_encoded_vs_literal_collision_without_fallback() {
    let tmp = TempDir::new().unwrap();
    let echo_name = write_executable(
        tmp.path(),
        "echo-name.sh",
        "#!/bin/sh\nprintf '%s' \"$SISYPHUS_name\"\n",
    );

    let cfg = write_config(
        tmp.path(),
        "collision.toml",
        &format!(
            r#"
[defaults.sync]
type = "shell_script"
interval = 60

[[repos]]
name = "a/b"
[repos.sync]
script = "{script}"

[[repos]]
name = "a_sb"
[repos.sync]
script = "{script}"
"#,
            script = echo_name.display()
        ),
    );

    // --instance a_sb decodes to "a/b"
    let out = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .args(["--instance", "a_sb"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "a/b");

    // literal a_sb selects "a_sb"
    let out = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .arg("a_sb")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "a_sb");

    // --instance a__sb decodes to "a_sb"
    let out = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .args(["--instance", "a__sb"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "a_sb");

    // No fallback from literal -> decode when only "a/b" exists
    let only_slash_cfg = write_config(
        tmp.path(),
        "only-slash.toml",
        &format!(
            r#"
[[repos]]
name = "a/b"
[repos.sync]
type = "shell_script"
interval = 60
script = "{script}"
"#,
            script = echo_name.display()
        ),
    );
    let out = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&only_slash_cfg)
        .arg("a_sb")
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn exec_exports_bounded_env_strips_inherited_sync_vars_and_expands_script_safely() {
    let tmp = TempDir::new().unwrap();
    let dump_script = write_executable(
        tmp.path(),
        "dump.sh",
        r#"#!/bin/sh
echo "ARGC=$#"
i=1
for arg in "$@"; do
    echo "ARG$i=$arg"
    i=$((i + 1))
done
echo "NORMAL_KEEP=${NORMAL_KEEP:-<unset>}"
echo "SISYPHUS_STALE=${SISYPHUS_stale:-<unset>}"
echo "SISYPHUS_FALSE_FLAG=${SISYPHUS_false_flag:-<unset>}"
echo "SISYPHUS_SERVE_MODE=${SISYPHUS_mode:-<unset>}"
echo "SISYPHUS_SERVE_BUCKET=${SISYPHUS_s3_bucket:-<unset>}"
echo "SISYPHUS_MIRRORZ_URL=${SISYPHUS_url:-<unset>}"
echo "SISYPHUS_NAME=${SISYPHUS_name:-<unset>}"
echo "SISYPHUS_SOURCE=${SISYPHUS_source:-<unset>}"
echo "SISYPHUS_PATH=${SISYPHUS_path:-<unset>}"
echo "SISYPHUS_TRUE_FLAG=${SISYPHUS_true_flag:-<unset>}"
echo "SISYPHUS_COUNT=${SISYPHUS_count:-<unset>}"
echo "SISYPHUS_TARGET=${SISYPHUS_target:-<unset>}"
echo "SISYPHUS_CONFIG_JSON=${SISYPHUS_config_json:-<unset>}"
echo "LUG_STALE=${LUG_stale:-<unset>}"
echo "LUG_FALSE_FLAG=${LUG_false_flag:-<unset>}"
echo "LUG_SERVE_MODE=${LUG_mode:-<unset>}"
echo "LUG_SERVE_BUCKET=${LUG_s3_bucket:-<unset>}"
echo "LUG_MIRRORZ_URL=${LUG_url:-<unset>}"
echo "LUG_NAME=${LUG_name:-<unset>}"
echo "LUG_SOURCE=${LUG_source:-<unset>}"
echo "LUG_PATH=${LUG_path:-<unset>}"
echo "LUG_TRUE_FLAG=${LUG_true_flag:-<unset>}"
echo "LUG_COUNT=${LUG_count:-<unset>}"
echo "LUG_TARGET=${LUG_target:-<unset>}"
echo "LUG_CONFIG_JSON=${LUG_config_json:-<unset>}"
"#,
    );

    let cfg = write_config(
        tmp.path(),
        "env.toml",
        &format!(
            r#"
[defaults.sync]
type = "shell_script"
interval = 60
[defaults.sync.env]
true_flag = true
false_flag = true

[[repos]]
name = "a/_b"
[repos.sync]
script = '''{script} "$EXPAND_ME" '$EXPAND_ME' ";not-a-cmd"'''
source = "rsync://example.org/ab/"
path = "/srv/ab"
[repos.sync.env]
false_flag = false
count = 7
target = "git@example.org:ab.git"
[repos.serve]
mode = "redir"
target = "https://redir.example.org/ab"
s3_bucket = "secret-bucket"
no_redir_http = true
[repos.mirrorz]
url = "https://mirrorz.example.org/ab"
"#,
            script = dump_script.display()
        ),
    );

    let out = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .args(["--instance", "a_s__b"])
        .env("NORMAL_KEEP", "kept-value")
        .env("EXPAND_ME", "two words")
        .env("SISYPHUS_stale", "leaked")
        .env("SISYPHUS_false_flag", "1")
        .env("SISYPHUS_mode", "leaked-serve-mode")
        .env("LUG_stale", "leaked")
        .env("LUG_false_flag", "1")
        .env("LUG_mode", "leaked-serve-mode")
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let kv = parse_kv_lines(&String::from_utf8(out.stdout).unwrap());
    assert_eq!(kv.get("ARGC").map(String::as_str), Some("3"));
    assert_eq!(kv.get("ARG1").map(String::as_str), Some("two words"));
    assert_eq!(kv.get("ARG2").map(String::as_str), Some("$EXPAND_ME"));
    assert_eq!(kv.get("ARG3").map(String::as_str), Some(";not-a-cmd"));
    assert_eq!(
        kv.get("NORMAL_KEEP").map(String::as_str),
        Some("kept-value")
    );
    for prefix in ["SISYPHUS", "LUG"] {
        assert_eq!(
            kv.get(&format!("{prefix}_STALE")).map(String::as_str),
            Some("<unset>")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_FALSE_FLAG")).map(String::as_str),
            Some("<unset>")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_SERVE_MODE")).map(String::as_str),
            Some("<unset>")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_SERVE_BUCKET"))
                .map(String::as_str),
            Some("<unset>")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_MIRRORZ_URL")).map(String::as_str),
            Some("<unset>")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_NAME")).map(String::as_str),
            Some("a/_b")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_SOURCE")).map(String::as_str),
            Some("rsync://example.org/ab/")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_PATH")).map(String::as_str),
            Some("/srv/ab")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_TRUE_FLAG")).map(String::as_str),
            Some("1")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_COUNT")).map(String::as_str),
            Some("7")
        );
        assert_eq!(
            kv.get(&format!("{prefix}_TARGET")).map(String::as_str),
            Some("git@example.org:ab.git")
        );

        let parsed_json: serde_json::Value =
            serde_json::from_str(kv.get(&format!("{prefix}_CONFIG_JSON")).unwrap()).unwrap();
        assert_eq!(
            parsed_json,
            serde_json::json!({
                "name": "a/_b",
                "source": "rsync://example.org/ab/",
                "path": "/srv/ab",
                "true_flag": true,
                "false_flag": false,
                "count": 7,
                "target": "git@example.org:ab.git",
            })
        );
    }
}

#[test]
fn exec_rejects_disabled_and_external_repos() {
    let tmp = TempDir::new().unwrap();
    let ok_script = write_executable(tmp.path(), "ok.sh", "#!/bin/sh\necho ran\n");

    let cfg = write_config(
        tmp.path(),
        "disabled-external.toml",
        &format!(
            r#"
[[repos]]
name = "off"
disabled = true
[repos.sync]
type = "shell_script"
interval = 60
script = "{script}"

[[repos]]
name = "ext"
[repos.sync]
type = "external"
"#,
            script = ok_script.display()
        ),
    );

    let disabled = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .arg("off")
        .output()
        .unwrap();
    assert!(!disabled.status.success());

    let disabled_override = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .args(["--allow-disabled", "off"])
        .output()
        .unwrap();
    assert!(disabled_override.status.success());
    assert_eq!(
        String::from_utf8(disabled_override.stdout).unwrap().trim(),
        "ran"
    );

    let external = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .arg("ext")
        .output()
        .unwrap();
    assert!(!external.status.success());

    let external_override = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .args(["--allow-disabled", "ext"])
        .output()
        .unwrap();
    assert!(!external_override.status.success());
}

#[test]
fn exec_applies_rlimit_as_and_never_raises_hard_limit() {
    let tmp = TempDir::new().unwrap();
    let rlimit_script = write_executable(
        tmp.path(),
        "check-rlimit.sh",
        "#!/bin/sh\necho \"SOFT=$(ulimit -S -v)\"\necho \"HARD=$(ulimit -H -v)\"\n",
    );

    let cfg = write_config(
        tmp.path(),
        "rlimit.toml",
        &format!(
            r#"
[defaults.sync]
type = "shell_script"
interval = 60

[[repos]]
name = "bounded"
[repos.sync]
script = "{script}"
rlimit_mem = "512MiB"

[[repos]]
name = "higher-than-hard"
[repos.sync]
script = "{script}"
rlimit_mem = "1GiB"
"#,
            script = rlimit_script.display()
        ),
    );

    // 1. Standard case: soft limit becomes 512MiB (524288 KiB), or lower if parent hard limit is tighter.
    let out = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .arg("bounded")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let kv = parse_kv_lines(&String::from_utf8(out.stdout).unwrap());
    let soft_kib: u64 = kv
        .get("SOFT")
        .expect("SOFT line")
        .parse()
        .expect("SOFT should be numeric KiB");
    assert!(
        soft_kib <= 512 * 1024,
        "expected soft RLIMIT_AS <= 512MiB (524288 KiB), got {soft_kib} KiB"
    );

    // 2. Clamping case: lower the child's hard RLIMIT_AS to 640MiB before execing `sisyphus`,
    //    then request 1GiB in TOML. `sisyphus exec` must clamp soft limit to 640MiB and succeed.
    let hard_cap_bytes: libc::rlim_t = 640 * 1024 * 1024;
    let mut cmd = Command::new(sisyphus_bin());
    cmd.args(["exec", "-c"]).arg(&cfg).arg("higher-than-hard");
    // SAFETY: `getrlimit`/`setrlimit` are async-signal-safe POSIX syscalls.
    unsafe {
        cmd.pre_exec(move || {
            let mut cur = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_AS, &mut cur) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let new_max = if cur.rlim_max == libc::RLIM_INFINITY || cur.rlim_max > hard_cap_bytes {
                hard_cap_bytes
            } else {
                cur.rlim_max
            };
            let new_cur = if cur.rlim_cur == libc::RLIM_INFINITY || cur.rlim_cur > new_max {
                new_max
            } else {
                cur.rlim_cur
            };
            let lim = libc::rlimit {
                rlim_cur: new_cur,
                rlim_max: new_max,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let clamped = cmd.output().unwrap();
    assert!(
        clamped.status.success(),
        "clamped rlimit should succeed; stderr: {}",
        String::from_utf8_lossy(&clamped.stderr)
    );
    let clamped_kv = parse_kv_lines(&String::from_utf8(clamped.stdout).unwrap());
    let clamped_soft_kib: u64 = clamped_kv.get("SOFT").unwrap().parse().unwrap();
    let clamped_hard_kib: u64 = clamped_kv.get("HARD").unwrap().parse().unwrap();
    assert_eq!(clamped_soft_kib, clamped_hard_kib);
    assert!(clamped_hard_kib <= 640 * 1024);
}

#[test]
fn exec_preserves_unrelated_non_utf8_env_without_panicking() {
    let tmp = TempDir::new().unwrap();
    let print_raw = write_executable(
        tmp.path(),
        "print-raw.sh",
        "#!/bin/sh\nprintf '%s' \"$RAW_NON_UTF8\"\n",
    );

    let cfg = write_config(
        tmp.path(),
        "non-utf8.toml",
        &format!(
            r#"
[defaults.sync]
type = "shell_script"
interval = 60

[[repos]]
name = "raw-env"
[repos.sync]
script = "{script}"

[[repos]]
name = "expand-raw"
[repos.sync]
script = "{script} $RAW_NON_UTF8"
"#,
            script = print_raw.display()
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

    // Expanding a non-UTF-8 variable in sync.script fails cleanly with an explicit error.
    let bad = Command::new(sisyphus_bin())
        .args(["exec", "-c"])
        .arg(&cfg)
        .arg("expand-raw")
        .env("RAW_NON_UTF8", OsString::from_vec(raw_bytes))
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("non-UTF-8"),
        "expected non-UTF-8 error, got: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
}
