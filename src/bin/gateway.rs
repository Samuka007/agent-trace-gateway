//! agent-trace-gateway entrypoint.
//!
//! Configuration is FILE-ONLY (v0.4.0 contract): `--config <path>` supplies
//! a complete TOML file; every `ATG_*` environment variable is retired and
//! silently ignored. Config errors (unreadable file, syntax, unknown keys,
//! semantic violations) print one stderr line and exit 2:
//! `agent-trace-gateway: config error: <detail> (file: <path>)`
//!
//! Forms:
//! - `gateway [-u|--upgrade] [-d|--daemon] --config <path>` — run the gateway
//!   (flags in any order). `--upgrade` takes over the listener from a running
//!   instance through the pingora upgrade protocol. `--daemon` forks into the
//!   background before any thread exists, keeps stdio attached, and leaves
//!   writing the PID to `server.pid_file` to the library. `--daemon` requires
//!   a non-empty `server.pid_file`; `--upgrade` requires both
//!   `server.upgrade_sock` and `server.pid_file` to be non-empty. Violations
//!   print one stderr line and exit 2.
//! - `gateway config check <path>` — validate the file offline (pre-flight
//!   for deploys): prints path + sha256 + the effective values (salt
//!   redacted) as JSON, exit 0; any config error exits 2 with the standard
//!   one-line stderr form
//! - `gateway key-fp --config <path> <api-key>` — recompute the trace
//!   fingerprint of an API key with EXACTLY the runtime code path (same
//!   config salt — paste the 16 hex chars into a Langfuse client_key_fp
//!   filter to correlate keys without ever exposing them)
fn main() -> std::process::ExitCode {
    const USAGE: &str = concat!(
        "usage: gateway [-u|--upgrade] [-d|--daemon] --config <path> — run the gateway\n",
        "       agent-trace-gateway config check <path>\n",
        "       agent-trace-gateway key-fp --config <path> <api-key>"
    );
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("config") {
        // config check <path>: parse + validate without serving. The deploy
        // pre-flight — same code path the gateway would take, so a file that
        // passes here cannot fail a restart.
        if args.get(2).map(String::as_str) != Some("check") || args.len() != 4 {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
        let path = std::path::PathBuf::from(arg(&args, 3, USAGE));
        let loaded =
            agent_trace_gateway::config::load(&path).unwrap_or_else(|err| config_fatal(&err));
        let view = serde_json::json!({
            "path": loaded.path.display().to_string(),
            "sha256": hex::encode(loaded.sha256),
            "len": loaded.len,
            "effective": agent_trace_gateway::config::redacted_json(&loaded.config),
        });
        match serde_json::to_string_pretty(&view) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("agent-trace-gateway: config check: {e}");
                std::process::exit(2);
            }
        }
        return std::process::ExitCode::SUCCESS;
    }
    if args.get(1).map(String::as_str) == Some("key-fp") {
        // key-fp --config <path> <api-key>
        if args.get(2).map(String::as_str) != Some("--config") || args.len() != 5 {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
        let path = std::path::PathBuf::from(arg(&args, 3, USAGE));
        let key = arg(&args, 4, USAGE);
        let loaded =
            agent_trace_gateway::config::load(&path).unwrap_or_else(|err| config_fatal(&err));
        println!(
            "{}",
            agent_trace_gateway::gateway_app::api_key_fp(key, loaded.config.api_key.salt())
        );
        return std::process::ExitCode::SUCCESS;
    }
    let mut args = args.iter().map(String::as_str).skip(1);
    let mut path = None;
    let mut upgrade = false;
    let mut daemon = false;
    while let Some(flag) = args.next() {
        match flag {
            "--config" => path = args.next(),
            "-u" | "--upgrade" => upgrade = true,
            "-d" | "--daemon" => daemon = true,
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
        }
    }
    let Some(path) = path else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    // Daemonization changes the working directory (the daemonize crate
    // defaults to /tmp), so a relative --config would break the in-place
    // SIGHUP reload after the fork. `std::path::absolute` normalizes without
    // resolving symlinks operators may swap (do NOT canonicalize).
    let path = match std::path::absolute(path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("agent-trace-gateway: config path: {e}");
            std::process::exit(2);
        }
    };
    let loaded = agent_trace_gateway::config::load(&path).unwrap_or_else(|err| config_fatal(&err));
    let server = &loaded.config.server;
    if daemon && server.pid_file.is_empty() {
        eprintln!("agent-trace-gateway: --daemon requires server.pid_file in the config");
        std::process::exit(2);
    }
    if upgrade && (server.upgrade_sock.is_empty() || server.pid_file.is_empty()) {
        eprintln!(
            "agent-trace-gateway: --upgrade requires server.upgrade_sock and server.pid_file in the config"
        );
        std::process::exit(2);
    }

    if daemon {
        // Fork here, before any thread or runtime starts: the exporter thread
        // and SIGHUP service would not survive a fork inside the library.
        // The library writes the PID file for both foreground and daemon runs.
        if let Err(e) = daemonize::Daemonize::new()
            .umask(0o007)
            .stdout(daemonize::Stdio::keep())
            .stderr(daemonize::Stdio::keep())
            .start()
        {
            eprintln!("agent-trace-gateway: daemonize failed: {e}");
            std::process::exit(1);
        }
    }

    let store = agent_trace_gateway::config_store::ConfigStore::new(loaded);
    agent_trace_gateway::gateway_app::run(
        store,
        agent_trace_gateway::gateway_app::RunOptions { upgrade },
    )
}

/// Checked argv access (the panic-hardening gate forbids indexing in bins):
/// the caller has already validated the shape; a missing slot is a usage
/// error, not a panic.
fn arg<'a>(args: &'a [String], index: usize, usage: &str) -> &'a str {
    match args.get(index) {
        Some(value) => value.as_str(),
        None => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    }
}

/// The one-line fatal form for every config error (v0.4.0 contract, 1.1):
/// `agent-trace-gateway: config error: <detail> (file: <path>)`, exit 2.
fn config_fatal(err: &agent_trace_gateway::config::ConfigError) -> ! {
    let path = err.path();
    let file = if path.as_os_str().is_empty() {
        "<unknown>"
    } else {
        &path.display().to_string()
    };
    eprintln!("agent-trace-gateway: config error: {err} (file: {file})");
    std::process::exit(2);
}
