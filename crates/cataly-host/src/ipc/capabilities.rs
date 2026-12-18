//! `cataly-host capabilities`: one compact JSON line describing this build for
//! frontends that cannot link `cataly-protocol`. Static facts only: no path,
//! environment variable, network, engine or OMP is examined. A supported role
//! is neither ready nor granted; the `connect` opening still decides.
//!
//! Schema 1 (fields are only ever added under a new schema number):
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
//! optional standby socket on stderr. On macOS Engine is check-only: it exists
//! only with `macos-probe` and never takes a cancellation receipt.
use cataly_protocol::{
    HostRole, MAX_REPLY, MAX_REQUEST, MAX_REVIEW_FILES, MAX_TEXT, TURN_LIMIT, VERSION,
};
use serde::Serialize;
use std::io::{self, Write};
use std::process::ExitCode;

const SCHEMA: u32 = 1;

#[derive(Serialize)]
struct Limits {
    request: usize,
    reply: usize,
    text: usize,
    review_files: usize,
    turn_limit: usize,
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
}

#[derive(Serialize)]
struct Discovery {
    schema: u32,
    protocol: u16,
    limits: Limits,
    roles: [Role; 7],
}

// Exhaustive: a new role fails to compile here until it is described.
fn role(wire: HostRole) -> Role {
    const NONE: &[&str] = &[];
    const ENGINE: &[&str] = &["engine"];
    const RECORDS: &[&str] = &["records"];
    const RECEIPT: &[&str] = &["receipt"];
    const LOCAL: &[&str] = &["guard", "engine", "port", "model", "records"];
    let (args, optional, hints, standby) = match wire {
        HostRole::Files => (NONE, NONE, false, false),
        HostRole::Recovery => (RECORDS, NONE, false, false),
        // Only Linux records and replays a cancellation receipt.
        HostRole::Engine if cfg!(target_os = "linux") => (ENGINE, RECEIPT, false, false),
        HostRole::Engine => (ENGINE, NONE, false, false),
        HostRole::Sessions | HostRole::Workspace => (ENGINE, NONE, true, false),
        HostRole::Local | HostRole::LocalHistory => (LOCAL, NONE, true, true),
    };
    Role {
        argument: wire.argument(),
        wire,
        supported: wire.supported_here(),
        args,
        optional,
        hints,
        standby,
    }
}

fn discovery() -> Discovery {
    Discovery {
        schema: SCHEMA,
        protocol: VERSION,
        limits: Limits {
            request: MAX_REQUEST,
            reply: MAX_REPLY,
            text: MAX_TEXT,
            review_files: MAX_REVIEW_FILES,
            turn_limit: TURN_LIMIT,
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
        .map(role),
    }
}

pub(crate) fn cli() -> ExitCode {
    let mut line = match serde_json::to_vec(&discovery()) {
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
