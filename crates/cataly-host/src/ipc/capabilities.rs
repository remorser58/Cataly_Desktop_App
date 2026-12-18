//! `cataly-host capabilities`: one compact JSON line describing this build for
//! frontends that cannot link `cataly-protocol`. Static facts only: no path,
//! environment variable, network, engine or OMP is examined. A supported role
//! is neither ready nor granted; the `connect` opening still decides.
//!
//! The bare command emits schema 1 (new fields require a new schema number):
//!
//! ```text
//! {"schema":1,"protocol":2,
//!  "limits":{"request":32768,"reply":196608,"text":131072,
//!            "review_files":16,"turn_limit":4},
//!  "roles":[{"argument":"files","wire":"Files","supported":true,
//!            "args":[],"optional":[],"hints":false,"standby":false},…]}
//! ```
//!
//! `protocol` is the frame version both sides require; `request`/`reply` bound
//! one encoded frame, excluding its 4-byte length prefix. Each role launches as
//! `cataly-host connect <argument> <args…> [<optional>…]` with absolute paths
//! and an anonymous stream socket on stdin; its opening names `wire`.
//! `hints` roles take a hint socket on stdout; `standby` roles accept an
//! optional standby socket on stderr. On macOS `macos-probe` adds Engine,
//! Sessions and Workspace for status diagnostics without cancellation receipts.
//!
//! `capabilities --schema 2` adds the opening frame and viewport byte ceilings,
//! the window and session ceilings, and each role's `diagnostic_policy`.
//! A policy name describes the build, not proof of isolation or permission.
//! Unavailable diagnostic roles and roles without a diagnostic policy report null.
use cataly_protocol::{
    HostRole, MAX_REPLY, MAX_REQUEST, MAX_REVIEW_FILES, MAX_TEXT, MAX_WINDOWS, OPENING_LIMIT,
    SESSION_CAPACITY, TURN_LIMIT, TURN_PAGE, VERSION,
};
use serde::Serialize;
use std::io::{self, Write};
use std::process::ExitCode;

#[derive(Serialize)]
struct Limits {
    request: usize,
    reply: usize,
    text: usize,
    review_files: usize,
    turn_limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    opening: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    viewport: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    windows: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_capacity: Option<usize>,
}

#[derive(Serialize)]
struct Role {
    argument: &'static str,
    wire: HostRole,
    supported: bool,
    args: &'static [&'static str],
    optional: &'static [&'static str],
    hints: bool,
    standby: bool,
    // Omit in schema 1; serialize an absent policy as null in schema 2.
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic_policy: Option<Option<&'static str>>,
}

#[derive(Serialize)]
struct Discovery {
    schema: u32,
    protocol: u16,
    limits: Limits,
    roles: [Role; 7],
}

fn diagnostic_policy(wire: HostRole, supported: bool) -> Option<&'static str> {
    if !supported {
        return None;
    }
    match wire {
        HostRole::Workspace if cfg!(target_os = "linux") => {
            Some(if cfg!(feature = "linux-bundled-omp") {
                "landlock-seccomp-bundled"
            } else {
                "landlock-seccomp"
            })
        }
        HostRole::Engine | HostRole::Sessions if cfg!(target_os = "linux") => Some("seccomp"),
        HostRole::Engine | HostRole::Sessions | HostRole::Workspace => {
            Some(if cfg!(feature = "macos-bundled-omp") {
                "seatbelt-bundled"
            } else {
                "seatbelt"
            })
        }
        HostRole::Files | HostRole::Recovery | HostRole::Local | HostRole::LocalHistory => None,
    }
}

// Exhaustive: a new role fails to compile here until it is described.
fn role(wire: HostRole, extended: bool) -> Role {
    const NONE: &[&str] = &[];
    const ENGINE: &[&str] = &["engine"];
    const RECORDS: &[&str] = &["records"];
    const RECEIPT: &[&str] = &["receipt"];
    const LOCAL: &[&str] = &["guard", "engine", "port", "model", "records"];
    let (args, optional, standby) = match wire {
        HostRole::Files => (NONE, NONE, false),
        HostRole::Recovery => (RECORDS, NONE, false),
        HostRole::Engine if cfg!(target_os = "linux") => (ENGINE, RECEIPT, false),
        HostRole::Engine | HostRole::Sessions | HostRole::Workspace => (ENGINE, NONE, false),
        HostRole::Local | HostRole::LocalHistory => (LOCAL, NONE, cfg!(target_os = "linux")),
    };
    let supported = wire.supported_here();
    Role {
        argument: wire.argument(),
        wire,
        supported,
        args,
        optional,
        hints: wire.uses_hints(),
        standby,
        diagnostic_policy: extended.then(|| diagnostic_policy(wire, supported)),
    }
}

fn discovery(extended: bool) -> Discovery {
    Discovery {
        schema: if extended { 2 } else { 1 },
        protocol: VERSION,
        limits: Limits {
            request: MAX_REQUEST,
            reply: MAX_REPLY,
            text: MAX_TEXT,
            review_files: MAX_REVIEW_FILES,
            turn_limit: TURN_LIMIT,
            opening: extended.then_some(OPENING_LIMIT),
            viewport: extended.then_some(TURN_PAGE),
            windows: extended.then_some(MAX_WINDOWS),
            session_capacity: extended.then(|| {
                if HostRole::Sessions.supported_here() {
                    SESSION_CAPACITY
                } else {
                    0
                }
            }),
        },
        roles: [
            HostRole::Files,
            HostRole::Recovery,
            HostRole::Engine,
            HostRole::Sessions,
            HostRole::Workspace,
            HostRole::Local,
            HostRole::LocalHistory,
        ]
        .map(|wire| role(wire, extended)),
    }
}

pub(crate) fn cli(extended: bool) -> ExitCode {
    let mut line = match serde_json::to_vec(&discovery(extended)) {
        Ok(line) => line,
        Err(_) => return ExitCode::from(2),
    };
    line.push(b'\n');
    let mut out = io::stdout().lock();
    match out.write_all(&line).and_then(|()| out.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(2),
    }
}
