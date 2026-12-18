//! Static build discovery for frontends that cannot link `cataly-protocol`.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use cataly_protocol::{HostLaunch, MAX_REPLY, MAX_REQUEST, MAX_REVIEW_FILES, MAX_TEXT, TURN_LIMIT};
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Output};

const HOST: &str = env!("CARGO_BIN_EXE_cataly-host");

fn host(args: &[&str]) -> Output {
    Command::new(HOST)
        .env_clear()
        .current_dir("/")
        .args(args)
        .output()
        .unwrap()
}

fn discover() -> Value {
    let out = host(&["capabilities"]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let line = text.strip_suffix('\n').unwrap();
    // One compact line of static names: no path, environment or engine detail.
    assert!(!line.contains(['\n', ' ', '/']), "{line}");
    serde_json::from_str(line).unwrap()
}

fn role(
    argument: &str,
    wire: &str,
    supported: bool,
    args: &[&str],
    channels: (bool, bool),
) -> Value {
    json!({
        "argument": argument, "wire": wire, "supported": supported, "args": args,
        "optional": [], "hints": channels.0, "standby": channels.1,
    })
}

#[test]
fn discovery_reports_this_builds_roles_and_limits_without_claiming_readiness() {
    let linux = cfg!(target_os = "linux");
    let diagnostics = linux || cfg!(feature = "macos-probe");
    let local = ["guard", "engine", "port", "model", "records"];
    let mut roles = [
        role("files", "Files", true, &[], (false, false)),
        role("recovery", "Recovery", true, &["records"], (false, false)),
        role("engine", "Engine", diagnostics, &["engine"], (false, false)),
        role(
            "sessions",
            "Sessions",
            diagnostics,
            &["engine"],
            (diagnostics, false),
        ),
        role(
            "workspace",
            "Workspace",
            diagnostics,
            &["engine"],
            (diagnostics, false),
        ),
        role("local", "Local", linux, &local, (linux, linux)),
        role(
            "local-history",
            "LocalHistory",
            linux,
            &local,
            (linux, linux),
        ),
    ];
    if linux {
        roles[2]["optional"] = json!(["receipt"]);
    }
    let expected = json!({
        "schema": 1,
        "protocol": 2,
        "limits": {
            "request": MAX_REQUEST, "reply": MAX_REPLY, "text": MAX_TEXT,
            "review_files": MAX_REVIEW_FILES, "turn_limit": TURN_LIMIT,
        },
        "roles": roles,
    });
    assert_eq!(discover(), expected);
}

#[test]
fn the_launcher_refuses_every_role_and_receipt_discovery_omits() {
    let found = discover();
    let path = Path::new("/nonexistent/cataly");
    for role in found["roles"].as_array().unwrap() {
        let argument = role["argument"].as_str().unwrap();
        let local = |keep_history| HostLaunch::Local {
            guard: path,
            engine: path,
            port: "1",
            model: "m",
            records: path,
            keep_history,
            standby: false,
        };
        let launch = match argument {
            "files" => HostLaunch::Files,
            "recovery" => HostLaunch::Recovery { records: path },
            "engine" => HostLaunch::Engine {
                engine: path,
                receipt: None,
            },
            "sessions" => HostLaunch::Sessions { engine: path },
            "workspace" => HostLaunch::Workspace { engine: path },
            "local" => local(false),
            "local-history" => local(true),
            other => panic!("undocumented role {other}"),
        };
        // Supported roles would start a host, which is not a discovery check.
        let mut refused = Vec::new();
        if role["supported"] != json!(true) {
            refused.push(launch);
        }
        if argument == "engine" && role["optional"] == json!([]) {
            refused.push(HostLaunch::Engine {
                engine: path,
                receipt: Some(path),
            });
        }
        for launch in refused {
            // Refused before any executable, path or socket is examined.
            let kind = launch.spawn(Path::new(HOST)).err().map(|e| e.kind());
            assert_eq!(kind, Some(ErrorKind::Unsupported), "{argument}");
        }
    }
}

#[test]
fn discovery_accepts_no_arguments_and_is_not_a_connect_role() {
    for args in [&["capabilities", "extra"][..], &["connect", "capabilities"]] {
        let out = host(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}
