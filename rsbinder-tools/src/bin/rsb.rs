// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! `rsb` — ask the running service manager what it knows.
//!
//! The Linux counterpart of Android's `service` and `dumpsys -l`: what is
//! registered, who registered it, what is declared but not started, and
//! what a service says about itself when asked to dump. `wait` holds a
//! script until a name is registered.
//!
//! `topic` (feature `topic`) looks at a topic of `rsbinder-topic` from
//! outside its publisher: its status, the rate of its records, the records
//! themselves (`rsbinder_tools::topic_cmd`).
//!
//! `rsb hub ARGS` and `rsb device ARGS` run this package's `rsb_hub` and
//! `rsb_device` in place of this process, so one command name reaches all
//! three; the two programs are installed under their own names as well.
//!
//! Every question goes over binder, as an ordinary client, so `rsb_hub`'s
//! policy applies to `rsb` exactly as it does to anything else —
//! running it does not grant a view a normal caller would not have. Where
//! the policy withholds an answer, the tool says so rather than reporting
//! an empty result (see [`report`]); the one deliberate exception is
//! [`check`](cmd_check), because a denied lookup is *designed* to be
//! indistinguishable from "not registered".
//!
//! Composing `service call`'s ability to assemble an arbitrary parcel by
//! hand is out of scope: without an AIDL description at the other end there
//! is nothing to name the arguments, and every question an operator
//! actually arrives with ("what is up? who owns it? why is my client
//! blocked?") is answered above.

use std::io::Write;
use std::process::ExitCode;

use rsbinder::{hub, ExceptionCode, ProcessState, SIBinder, Status, DEFAULT_BINDERFS_PATH};

/// Exit codes, so a script can branch on the answer without parsing text.
mod exit {
    /// The question was answered, and the answer is yes.
    pub const OK: u8 = 0;
    /// Answered no; `test`-style so `rsb check foo || start-foo` reads right.
    pub const NO: u8 = 1;
    /// Unanswerable: no hub to ask, or its policy denied the request.
    pub const ERR: u8 = 2;
}

/// rsb_hub's message says why and for which uid, which only it knows; the hint says where to grant.
fn report(what: &str, status: &Status) -> ExitCode {
    eprintln!("rsb: {what} failed: {status}");
    if status.exception_code() == ExceptionCode::Security {
        eprintln!(
            "  If the hub's policy is the reason, grant it in the hub's \
             configuration (`rsb_hub --config <DIR>`, default \
             /etc/rsbinder/hub.d) or run as a user the policy allows."
        );
    }
    ExitCode::from(exit::ERR)
}

/// `--priority` values as `listServices` bitmasks; `all` is the default, as in `service list`.
fn dump_priority(spec: &str) -> Option<i32> {
    Some(match spec {
        "all" => hub::DUMP_FLAG_PRIORITY_ALL,
        "default" => hub::DUMP_FLAG_PRIORITY_DEFAULT,
        "critical" => hub::DUMP_FLAG_PRIORITY_CRITICAL,
        "high" => hub::DUMP_FLAG_PRIORITY_HIGH,
        "normal" => hub::DUMP_FLAG_PRIORITY_NORMAL,
        "proto" => hub::DUMP_FLAG_PROTO,
        _ => return None,
    })
}

fn cmd_list(priority: i32) -> ExitCode {
    match hub::try_list_services(priority) {
        Ok(names) => {
            for name in &names {
                println!("{name}");
            }
            ExitCode::from(exit::OK)
        }
        Err(status) => report("listServices", &status),
    }
}

/// `checkService`, not `getService`: a missed `getService` starts a declared service.
fn cmd_check(name: &str) -> ExitCode {
    match hub::check_service(name) {
        Some(binder) => {
            println!("{name}: registered{}", descriptor_suffix(&binder));
            ExitCode::from(exit::OK)
        }
        None => {
            println!("{name}: not registered");
            ExitCode::from(exit::NO)
        }
    }
}

/// No delay a script shows, and five transactions a second to the hub.
const WAIT_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// Polls, so the command needs no thread pool for a callback; `start` looks up with `getService`.
fn cmd_wait(name: &str, timeout: Option<std::time::Duration>, start: bool) -> ExitCode {
    let began = std::time::Instant::now();
    for poll in 0u64.. {
        // Once a second: `isDeclared` reports a denial or a gone hub, which a lookup hides.
        if poll % 5 == 0 {
            if let Err(status) = hub::try_is_declared(name) {
                return report("isDeclared", &status);
            }
        }
        let found = if start {
            match hub::try_get_service(name) {
                Ok(found) => found,
                Err(status) => return report("getService", &status),
            }
        } else {
            hub::check_service(name)
        };
        if let Some(binder) = found {
            println!("{name}: registered{}", descriptor_suffix(&binder));
            return ExitCode::from(exit::OK);
        }
        let left = timeout.map(|timeout| timeout.saturating_sub(began.elapsed()));
        if left.is_some_and(|left| left.is_zero()) {
            break;
        }
        std::thread::sleep(left.map_or(WAIT_POLL, |left| left.min(WAIT_POLL)));
    }
    println!("{name}: not registered");
    ExitCode::from(exit::NO)
}

/// Empty only for a binder whose interface descriptor is empty.
fn descriptor_suffix(binder: &SIBinder) -> String {
    let descriptor = binder.descriptor();
    if descriptor.is_empty() {
        String::new()
    } else {
        format!(" ({descriptor})")
    }
}

fn cmd_info() -> ExitCode {
    match hub::try_get_service_debug_info() {
        Ok(infos) => {
            let width = infos.iter().map(|i| i.name.len()).max().unwrap_or(0);
            for info in &infos {
                println!("{:width$}  pid={}", info.name, info.debugPid);
            }
            ExitCode::from(exit::OK)
        }
        Err(status) => report("getServiceDebugInfo", &status),
    }
}

fn cmd_declared(name: &str) -> ExitCode {
    match hub::try_is_declared(name) {
        Ok(true) => {
            println!("{name}: declared");
            ExitCode::from(exit::OK)
        }
        Ok(false) => {
            println!("{name}: not declared");
            ExitCode::from(exit::NO)
        }
        Err(status) => report("isDeclared", &status),
    }
}

/// AOSP `servicemanager`'s message when the identity asked about lacks the permission.
const AOSP_ACCESS_DENIED: &str = "SELinux denied.";

/// `access`'s exit status: only the message tells a denied identity from a refused question.
fn access_exit(answer: &Result<bool, Status>) -> u8 {
    let denied = [
        rsbinder_tools::config::CHECK_ACCESS_DENIED,
        AOSP_ACCESS_DENIED,
    ];
    match answer {
        Ok(true) => exit::OK,
        Ok(false) => exit::NO,
        Err(status)
            if status.exception_code() == ExceptionCode::Security
                && status.message().is_some_and(|m| denied.contains(&m)) =>
        {
            exit::NO
        }
        Err(_) => exit::ERR,
    }
}

/// What `access` was asked, for its answer line: the uid unsigned, the name as given.
fn access_asked(
    subject: &hub::CallerContext,
    permission: hub::ServicePermission,
    name: &str,
) -> String {
    let uid = u32::from_ne_bytes(subject.uid.to_ne_bytes());
    let word = format!("{permission:?}").to_lowercase();
    format!("uid {uid} {word} {name}")
}

/// `checkServiceAccess`: may `subject`, another process, exercise `permission` on `name`?
fn cmd_access(
    subject: &hub::CallerContext,
    permission: hub::ServicePermission,
    name: &str,
) -> ExitCode {
    let answer = hub::try_check_service_access(subject, name, permission);
    let code = access_exit(&answer);
    let asked = access_asked(subject, permission, name);
    match (&answer, code) {
        (_, exit::OK) => println!("{asked}: allowed"),
        (_, exit::NO) => println!("{asked}: denied"),
        (Err(status), _) if status.exception_code() == ExceptionCode::Security => {
            // Not `report`: the hub's policy on this caller is one reason of several.
            eprintln!("rsb: the question was refused: {status}");
            eprintln!(
                "  The service manager answers only a caller that holds the permission \
                 itself, and one with SELinux requires --sid."
            );
        }
        (Err(status), _) => {
            eprintln!("rsb: checkServiceAccess failed: {status}");
            if status.transaction_error() == rsbinder::StatusCode::UnknownTransaction {
                eprintln!("  This service manager does not have the method.");
            }
        }
        (Ok(_), _) => {}
    }
    ExitCode::from(code)
}

/// `access`'s identity and permission, as clap parsed them.
fn access_args(m: &clap::ArgMatches) -> (hub::CallerContext, hub::ServicePermission) {
    let uid = *m.get_one::<u32>("uid").expect("uid is required");
    let subject = hub::CallerContext {
        sidName: m
            .get_one::<String>("sid")
            .expect("sid has a default")
            .clone(),
        debugPid: *m.get_one::<i32>("pid").expect("pid has a default"),
        // AIDL's `int`: the same 32 bits, which the service manager reads back as a uid.
        uid: i32::from_ne_bytes(uid.to_ne_bytes()),
    };
    let permission = match m
        .get_one::<String>("permission")
        .expect("permission is required")
        .as_str()
    {
        "add" => hub::ServicePermission::Add,
        "find" => hub::ServicePermission::Find,
        _ => hub::ServicePermission::List,
    };
    (subject, permission)
}

fn cmd_instances(iface: &str) -> ExitCode {
    match hub::try_get_declared_instances(iface) {
        Ok(instances) if instances.is_empty() => {
            println!("{iface}: no declared instances");
            ExitCode::from(exit::NO)
        }
        Ok(instances) => {
            for instance in &instances {
                println!("{iface}/{instance}");
            }
            ExitCode::from(exit::OK)
        }
        Err(status) => report("getDeclaredInstances", &status),
    }
}

fn cmd_connection(name: &str) -> ExitCode {
    match hub::try_get_connection_info(name) {
        Ok(Some(info)) => {
            println!("{name}: {}:{}", info.ipAddress, info.port);
            ExitCode::from(exit::OK)
        }
        Ok(None) => {
            println!("{name}: no declared connection info");
            ExitCode::from(exit::NO)
        }
        Err(status) => report("getConnectionInfo", &status),
    }
}

/// The names under `prefix` of the topic registry `rsb_hub` serves with its `topic` feature.
#[cfg(feature = "topic")]
fn cmd_topics(prefix: &str) -> ExitCode {
    let resolver = match rsbinder_topic::registry::RegistryResolver::find() {
        Ok(resolver) => resolver,
        Err(status) => {
            eprintln!(
                "rsb: no topic registry: {status} (rsb_hub serves one with its `topic` \
                 feature, to callers its policy lets find it)"
            );
            return ExitCode::from(exit::ERR);
        }
    };
    print_topics(resolver.list(prefix))
}

#[cfg(feature = "topic")]
fn print_topics(
    listed: rsbinder::BinderResult<Vec<rsbinder_topic::registry::TopicListing>>,
) -> ExitCode {
    match listed {
        Ok(mut topics) => {
            topics.sort_by(|a, b| a.name.cmp(&b.name));
            let width = topics
                .iter()
                .map(|t| t.name.len())
                .max()
                .unwrap_or(0)
                .max(4);
            println!(
                "{:width$}  {:>6}  {:>8}  {:>9}  WATCHERS",
                "NAME", "UID", "PID", "AGE"
            );
            for topic in &topics {
                let age = format!("{:.1}s", topic.age.as_secs_f64());
                println!(
                    "{:width$}  {:>6}  {:>8}  {:>9}  {}",
                    topic.name, topic.uid, topic.pid, age, topic.watchers
                );
            }
            ExitCode::from(exit::OK)
        }
        Err(status) => {
            let code = report("ITopicRegistry.list", &status);
            if status.exception_code() == ExceptionCode::Security {
                eprintln!("  Listing topic names is `[global] topics`.");
            }
            code
        }
    }
}

/// What `reader` gives until end-of-file, and whether that came before `deadline`.
fn read_dump(reader: std::os::fd::OwnedFd, deadline: std::time::Instant) -> (Vec<u8>, bool) {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    use std::io::Read;
    let mut reader = std::fs::File::from(reader);
    let mut text = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return (text, false);
        }
        let mut fds = [PollFd::new(&reader, PollFlags::IN)];
        match poll(&mut fds, Timespec::try_from(left).ok().as_ref()) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => {}
            Err(e) => {
                eprintln!("rsb: waiting for the dump failed: {e}");
                return (text, false);
            }
        }
        match reader.read(&mut chunk) {
            Ok(0) => return (text, true),
            Ok(n) => text.extend_from_slice(chunk.get(..n).unwrap_or_default()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                eprintln!("rsb: reading the dump failed: {e}");
                return (text, false);
            }
        }
    }
}

/// `dumpsys <service>`: the service writes to a pipe only this process reads, as `dumpsys` has it.
fn cmd_dump(name: &str, args: &[String], timeout: std::time::Duration) -> ExitCode {
    let Some(binder) = hub::check_service(name) else {
        eprintln!("rsb: {name}: not registered (or not visible to this caller)");
        return ExitCode::from(exit::NO);
    };
    // A kernel proxy, or the RPC proxy of a service the hub reaches through an accessor.
    if binder.as_remote().is_none() {
        // Only a binder local to this process lacks a proxy; `rsb` registers none.
        eprintln!("rsb: {name}: not a remote binder, nothing to dump");
        return ExitCode::from(exit::ERR);
    }
    let (reader, writer) = match rustix::pipe::pipe() {
        Ok(pipe) => pipe,
        Err(e) => {
            eprintln!("rsb: cannot make the pipe the dump is read from: {e}");
            return ExitCode::from(exit::ERR);
        }
    };
    let deadline = std::time::Instant::now() + timeout;
    let (sent, answered) = std::sync::mpsc::channel();
    let passed = args.to_vec();
    // A kernel binder call has no deadline: one to a stopped service waits for ever.
    let asking = std::thread::Builder::new()
        .name("rsb-dump".into())
        .spawn(move || {
            // The parcel closes `writer` as the call returns, so end-of-file is the service's.
            let reply = match binder.as_remote() {
                Some(proxy) => proxy.dump(writer, &passed),
                None => Err(rsbinder::StatusCode::BadType),
            };
            let _ = sent.send(reply);
        });
    if asking.is_err() {
        eprintln!("rsb: cannot start the thread that asks");
        return ExitCode::from(exit::ERR);
    }
    // Read whole before any goes to stdout: a pager the user has not paged would stall the service.
    let (text, ended) = read_dump(reader, deadline);
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    let reply = ended.then(|| answered.recv_timeout(left).ok()).flatten();
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = stdout.write_all(&text).and_then(|()| stdout.flush()) {
        // `rsb dump NAME | head -1`: the reader has what it wanted.
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            eprintln!("rsb: writing the dump to stdout failed: {e}");
            return ExitCode::from(exit::ERR);
        }
    }
    match reply {
        // The asking thread may be left waiting; the process ends with it.
        None => {
            eprintln!("rsb: dump of {name} timed out after {timeout:?}");
            ExitCode::from(exit::ERR)
        }
        Some(Ok(())) => ExitCode::from(exit::OK),
        Some(Err(code)) => {
            eprintln!("rsb: dump of {name} failed: {code:?}");
            if code == rsbinder::StatusCode::PermissionDenied {
                eprintln!(
                    "  The service refused the dump. For rsb_hub itself this is the \
                     `list` permission; see `rsb_hub --help`."
                );
            }
            if code == rsbinder::StatusCode::WouldBlock {
                eprintln!(
                    "  The service is still writing an earlier dump. rsb_hub writes one at a \
                     time, and its log names the caller whose dump it is."
                );
            }
            if code == rsbinder::StatusCode::FdsNotAllowed {
                eprintln!(
                    "  The service is reached over an RPC session that carries no file \
                     descriptors (an accessor's session, as in AOSP), so it cannot be sent \
                     the output to write to."
                );
            }
            ExitCode::from(exit::ERR)
        }
    }
}

/// What `cmd` exits with when the failure is its own, as `ssh` does; 0..=254 are the handler's.
const CMD_FAILED: u8 = 255;

/// The exit status for what [`rsbinder::shell::run`] returned, with the line stderr gets.
fn cmd_exit(name: &str, outcome: rsbinder::Result<i32>) -> (u8, Option<String>) {
    use rsbinder::StatusCode;

    let said = match outcome {
        Ok(code) => match u8::try_from(code) {
            Ok(code) if code != CMD_FAILED => return (code, None),
            // -1 is also what a handler that panicked, or ended with no result, is answered with.
            _ if code == -1 => format!(
                "{name} returned status -1 (PermissionDenied, or its handler ended without a result)"
            ),
            _ if code < 0 => {
                let status = StatusCode::from(code);
                format!("{name} returned status {code} ({status:?})")
            }
            _ => format!("{name} returned status {code}, which is outside 0..=254"),
        },
        Err(StatusCode::DeadObject) => format!("{name} died"),
        Err(StatusCode::PermissionDenied) => format!(
            "{name} refused the command: a service runs one for root and for its own uid \
             (on Android, root and shell)"
        ),
        Err(StatusCode::FdsNotAllowed) => format!(
            "{name} is reached over an RPC session that carries no file descriptors, \
             so it cannot be given stdin, stdout and stderr"
        ),
        Err(status) => format!("calling {name} failed: {status:?}"),
    };
    (CMD_FAILED, Some(said))
}

/// A line for stderr whose write may fail: `eprintln!` panics on a closed pipe or a full device.
fn say(line: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// The one way out of a parsed `cmd`: the status is `code` whatever becomes of the line.
fn cmd_end((code, said): (u8, Option<String>)) -> ! {
    if let Some(said) = said {
        say(format_args!("rsb: {said}"));
    }
    std::process::exit(i32::from(code))
}

/// What `run` answers, or 255 when it panicked: a panic would exit 101, a handler's status.
fn cmd_guarded(run: impl FnOnce() -> (u8, Option<String>)) -> (u8, Option<String>) {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_else(|payload| {
        // The hook has written the message; a payload's drop is code that could panic again.
        std::mem::forget(payload);
        (CMD_FAILED, None)
    })
}

/// A parsed `cmd`, from opening the device to the handler's status.
fn cmd_run(matches: &clap::ArgMatches, m: &clap::ArgMatches) -> (u8, Option<String>) {
    rsbinder_tools::logging::init_command();
    if let Err(said) = connect(matches) {
        return (CMD_FAILED, Some(said));
    }
    let (name, args) = cmd_line(m);
    cmd_cmd(&name, &args, m.get_flag("allow-open"))
}

fn cmd_cmd(name: &str, args: &[String], allow_open: bool) -> (u8, Option<String>) {
    use rsbinder::shell::{FileOpener, OpenRefusal, Stdio};

    let Some(binder) = hub::check_service(name) else {
        let said = format!("{name}: not registered (or not visible to this caller)");
        return (CMD_FAILED, Some(said));
    };
    let opener = if allow_open {
        FileOpener::any_uid()
    } else {
        FileOpener::same_uid()
    };
    let service = name.to_owned();
    let opener = opener.on_refusal(move |path, why| {
        say(format_args!("rsb: {service} asked to open {path:?}: {why}"));
        if matches!(why, OpenRefusal::OtherUid(_)) {
            say(format_args!(
                "  The file would be opened with this user's access. \
                 `rsb cmd --allow-open` opens it."
            ));
        }
    });
    // The service reads and writes the three directly: a command may be interactive.
    let outcome = rsbinder::shell::run(&binder, args, Stdio::inherit(), Some(&opener));
    cmd_exit(name, outcome)
}

/// `cmd`'s service name and the arguments the service is passed.
fn cmd_line(m: &clap::ArgMatches) -> (String, Vec<String>) {
    // Lossy, not refused: a service's argument need not be UTF-8, and AOSP `cmd` converts it too.
    let mut line = m
        .get_many::<std::ffi::OsString>("line")
        .expect("line is a required argument")
        .map(|word| word.to_string_lossy().into_owned());
    let name = line.next().expect("line takes one value or more");
    (name, line.collect())
}

/// Separate from `main` so a test can run clap's `debug_assert` on it.
fn cli() -> clap::Command {
    let cli = commands();
    #[cfg(feature = "broker")]
    let cli = cli.arg(
        clap::Arg::new("socket")
            .long("socket")
            .value_name("PATH")
            .num_args(0..=1)
            .require_equals(true)
            .default_missing_value(rsbinder::DEFAULT_BROKER_PATH)
            .conflicts_with("device")
            .global(true)
            .help(
                "Experimental. Reach the service manager through the user-space broker \
                 on this socket (rsb_hub --socket) instead of a binder device. \
                 Without PATH: /var/run/rsbinder/broker",
            ),
    );
    cli
}

/// The command line every build has.
fn commands() -> clap::Command {
    let name_arg = |help: &'static str| {
        clap::Arg::new("name")
            .value_name("NAME")
            .help(help)
            .required(true)
            .index(1)
    };

    clap::Command::new("rsb")
        .version(env!("CARGO_PKG_VERSION"))
        .author(env!("CARGO_PKG_AUTHORS"))
        .about("Inspect the services registered with the binder service manager")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg(
            clap::Arg::new("device")
                .short('d')
                .long("device")
                .value_name("NAME")
                .global(true)
                .help("Name of the binder device to use (e.g. 'binder', 'mybinder')")
                .default_value("binder"),
        )
        .subcommand(
            clap::Command::new("list")
                .about("List the names of the registered services")
                .arg(
                    clap::Arg::new("priority")
                        .short('p')
                        .long("priority")
                        .value_name("CLASS")
                        .default_value("all")
                        .help(
                            "Only list services registered with this dump-priority \
                             class: all, default, critical, high, normal, proto",
                        ),
                ),
        )
        .subcommand(
            clap::Command::new("check")
                .about("Report whether a service is registered (exit 1 if it is not)")
                .arg(name_arg("Service name to look up")),
        )
        .subcommand(
            clap::Command::new("wait")
                .about(
                    "Wait until a service is registered (exit 1 if --timeout passes first, \
                     2 if the hub denies `find` on the name or cannot be reached)",
                )
                .arg(name_arg("Service name to wait for"))
                .arg(
                    clap::Arg::new("timeout")
                        .long("timeout")
                        .value_name("SECS")
                        .value_parser(clap::value_parser!(f64))
                        .help("Give up after this many seconds (default: wait without end)"),
                )
                .arg(
                    clap::Arg::new("start")
                        .long("start")
                        .action(clap::ArgAction::SetTrue)
                        .help(
                            "Look the name up with getService, which starts a declared \
                             service that is not registered. Without it nothing is started",
                        ),
                ),
        )
        .subcommand(
            clap::Command::new("info").about("List the registered services with their owning pid"),
        )
        .subcommand(
            clap::Command::new("declared")
                .about("Report whether a service is declared in the hub's configuration")
                .arg(name_arg("Instance name, e.g. com.example.IFoo/default")),
        )
        .subcommand(
            clap::Command::new("instances")
                .about("List the declared instances of an interface")
                .arg(name_arg("Interface name, e.g. com.example.IFoo").value_name("INTERFACE")),
        )
        .subcommand(
            clap::Command::new("connection")
                .about("Print the connection info declared for a service, if any")
                .arg(name_arg("Instance name, e.g. com.example.IFoo/default")),
        )
        .subcommand(
            clap::Command::new("access")
                .about("Ask whether another uid may add, find or list (exit 1 if it may not)")
                .long_about(
                    "Ask the service manager whether the process of UID may exercise a \
                     permission on a service name (AOSP checkServiceAccess).\n\n\
                     Exit status: 0 it may, 1 it may not, 2 the question got no answer: the \
                     service manager answers only a caller that itself holds the permission \
                     on the name, one on a host with SELinux requires --sid, and one older \
                     than android-16.0.0_r3 does not have the method.\n\n\
                     rsb_hub judges the uid against its policy; Android's servicemanager \
                     judges --sid. Neither judges --pid. For `list` the name is required and \
                     not judged.",
                )
                .arg(
                    clap::Arg::new("sid")
                        .long("sid")
                        .value_name("CONTEXT")
                        .default_value("")
                        .help("The SELinux context of the process asked about"),
                )
                .arg(
                    clap::Arg::new("pid")
                        .long("pid")
                        .value_name("PID")
                        .default_value("0")
                        .value_parser(clap::value_parser!(i32))
                        .help("Its pid, for the service manager's log only"),
                )
                .arg(
                    clap::Arg::new("uid")
                        .value_name("UID")
                        .required(true)
                        .index(1)
                        .value_parser(clap::value_parser!(u32))
                        .help("The uid of the process asked about"),
                )
                .arg(
                    clap::Arg::new("permission")
                        .value_name("PERMISSION")
                        .required(true)
                        .index(2)
                        .value_parser(["add", "find", "list"])
                        .help("The permission"),
                )
                .arg(
                    clap::Arg::new("name")
                        .value_name("NAME")
                        .required(true)
                        .index(3)
                        .help("The service name"),
                ),
        )
        .subcommand(
            clap::Command::new("dump")
                .about("Ask a service to dump its state to stdout")
                .arg(name_arg("Service name to dump"))
                .arg(
                    clap::Arg::new("timeout")
                        .long("timeout")
                        .value_name("SECS")
                        .default_value("10")
                        .value_parser(clap::value_parser!(f64))
                        .help(
                            "Exit 2, after printing what arrived, if the dump has not ended \
                             by then; a `--timeout` for the service itself goes after `--`",
                        ),
                )
                .arg(
                    clap::Arg::new("args")
                        .value_name("ARGS")
                        .index(2)
                        .num_args(0..)
                        .allow_hyphen_values(true)
                        .help("Arguments passed through to the service's dump handler"),
                ),
        )
        .subcommand(
            clap::Command::new("cmd")
                .about("Run a shell command of a service (Android's `cmd`)")
                .long_about(
                    "Run a shell command of a service, as Android's `cmd` does: the service \
                     interprets ARGS in its own process, reading this terminal's stdin and \
                     writing its stdout and stderr.\n\n\
                     Exit status: the service's own, 0 to 254. 255 when the command could \
                     not be run or did not end with such a status (the service is not \
                     registered, refused the caller, has no shell command, or died); stderr \
                     then says which. The other commands' 1 is not used here, and 2 only \
                     for a command line rsb itself refuses (no NAME, an unknown \
                     option before `cmd`), which a service returning 2 also exits with. \
                     After `cmd`, a word that is not an option `cmd` takes is NAME even \
                     when it starts with `-`, a mistyped option included.\n\n\
                     There is no timeout: a service that does not answer is left with \
                     Ctrl-C, or by running this under timeout(1).",
                )
                .arg(
                    clap::Arg::new("allow-open")
                        .long("allow-open")
                        .action(clap::ArgAction::SetTrue)
                        .help(
                            "Open the files the service asks for even when it runs as \
                             another uid. They are opened with this user's access: as root, \
                             the service reads, creates and truncates what root can",
                        ),
                )
                .arg(
                    clap::Arg::new("line")
                        .value_name("NAME [ARGS]...")
                        .required(true)
                        .index(1)
                        .num_args(1..)
                        .value_parser(clap::value_parser!(std::ffi::OsString))
                        .trailing_var_arg(true)
                        .allow_hyphen_values(true)
                        .help(
                            "The service, then its arguments. Everything after NAME is the \
                             service's, options of rsb included",
                        ),
                ),
        )
        .after_help(
            "Examples:\n    \
            What is registered right now?\n    \
            $ rsb list\n\n    \
            Who owns each of them?\n    \
            $ rsb info\n\n    \
            Is a service up yet? (exit status 0 = yes, 1 = no)\n    \
            $ rsb check com.example.IFoo/default\n\n    \
            Is it even installed? (`declared` answers before anything registers)\n    \
            $ rsb declared com.example.IFoo/default\n    \
            $ rsb instances com.example.IFoo\n\n    \
            May another uid look it up? (exit status 0 = yes, 1 = no)\n    \
            $ rsb access 1000 find com.example.IFoo/default\n\n    \
            What does rsb_hub itself see?\n    \
            $ rsb dump manager\n    \
            $ rsb dump manager com.example    # narrow it by substring\n\n    \
            Exit status: 0 the answer is yes, 1 the answer is no, 2 the question \n    \
            could not be answered (no service manager, or its policy denied it).\n    \
            `cmd` exits with the service's own status instead: see `rsb cmd --help`.",
        )
        .subcommand(other_program(
            "hub",
            "Run the service manager: `rsb hub ARGS` is `rsb_hub ARGS`",
        ))
        .subcommand(other_program(
            "device",
            "Create a binder device: `rsb device ARGS` is `rsb_device ARGS`",
        ))
        // Also without the feature, hidden: a usage error would exit 2 with nothing said of why.
        .subcommand(
            list_command("topics")
                .about(
                    "List the topic names of rsb_hub's topic registry: name uid pid age watchers \
                     (as `topic list`)",
                )
                .hide(!cfg!(feature = "topic")),
        )
        .subcommand(
            clap::Command::new("topic")
                .about("Look at a topic from outside its publisher")
                .hide(!cfg!(feature = "topic"))
                .subcommand_required(true)
                .subcommand(list_command("list").about(
                    "List the topic names of rsb_hub's topic registry: name uid pid age watchers",
                ))
                .subcommand(
                    named_topic("stat")
                        .about("Print the topic's status: one line, then one per subscriber")
                        .arg(
                            clap::Arg::new("timeout")
                                .long("timeout")
                                .value_name("SECS")
                                .default_value("2")
                                .value_parser(clap::value_parser!(f64))
                                .help("Exit 2 if the publisher has not answered by then"),
                        ),
                )
                .subcommand(counted(named_topic("hz").about(
                    "Each second, the records received, their intervals and those lost",
                )))
                .subcommand(counted(
                    named_topic("echo").about("Print each record's length and bytes"),
                ))
                .subcommand(counted(
                    named_topic("record")
                        .about(
                            "Write each record to FILE (format: the book's \"Inspecting a topic\")",
                        )
                        .arg(
                            clap::Arg::new("file")
                                .value_name("FILE")
                                .index(2)
                                .required(true)
                                .help("The file to write"),
                        ),
                )),
        )
}

/// A word of `PROGRAMS`, for the list `--help` prints; `main` runs the program before clap parses.
fn other_program(name: &'static str, about: &'static str) -> clap::Command {
    clap::Command::new(name)
        .about(about)
        .disable_help_flag(true)
        .arg(
            clap::Arg::new("args")
                .value_name("ARGS")
                .num_args(0..)
                .trailing_var_arg(true)
                .allow_hyphen_values(true)
                .help("Passed to the program as they are; `--help` prints its own"),
        )
}

/// `topics` and `topic list`.
fn list_command(name: &'static str) -> clap::Command {
    clap::Command::new(name).arg(
        clap::Arg::new("prefix")
            .value_name("PREFIX")
            .index(1)
            .default_value("")
            .help("Only list the names that start with this"),
    )
}

/// A topic command that takes a topic's name and where to look it up.
fn named_topic(name: &'static str) -> clap::Command {
    clap::Command::new(name)
        .arg(
            clap::Arg::new("name")
                .value_name("NAME")
                .help("The topic's name: in rsb_hub's topic registry unless an option says")
                .required(true)
                .index(1),
        )
        .arg(
            clap::Arg::new("service")
                .long("service")
                .action(clap::ArgAction::SetTrue)
                .help("NAME is a service manager name, not a topic registry one"),
        )
}

/// A topic command that receives, up to `--count` records.
fn counted(command: clap::Command) -> clap::Command {
    command.arg(
        clap::Arg::new("count")
            .long("count")
            .value_name("N")
            .value_parser(clap::value_parser!(u64))
            .help("Stop after N records; without it, run until the topic ends"),
    )
}

/// What a `topic` subcommand names: its topic, and where to look it up.
#[cfg(feature = "topic")]
fn topic_source(m: &clap::ArgMatches) -> rsbinder_tools::topic_cmd::Source {
    use rsbinder_tools::topic_cmd::Source;
    if m.get_flag("service") {
        Source::Service
    } else {
        Source::Registry
    }
}

/// `topic stat|hz|echo|record`, once the binder device is open.
#[cfg(feature = "topic")]
fn cmd_topic(command: &str, m: &clap::ArgMatches) -> ExitCode {
    use rsbinder_tools::topic_cmd::{self, Watch};
    let name = m
        .get_one::<String>("name")
        .expect("name is a required argument");
    let source = topic_source(m);
    let count = || m.get_one::<u64>("count").copied();
    let code = match command {
        "stat" => {
            let secs = *m
                .get_one::<f64>("timeout")
                .expect("timeout has a default value");
            let Ok(timeout) = std::time::Duration::try_from_secs_f64(secs) else {
                eprintln!("rsb: --timeout {secs} is not a duration");
                return ExitCode::from(exit::ERR);
            };
            topic_cmd::stat(name, &source, timeout)
        }
        "hz" => topic_cmd::watch(name, &source, &Watch::Hz, count()),
        "echo" => topic_cmd::watch(name, &source, &Watch::Echo, count()),
        "record" => {
            let file = m
                .get_one::<String>("file")
                .expect("file is a required argument");
            topic_cmd::watch(name, &source, &Watch::Record(file.into()), count())
        }
        _ => exit::ERR,
    };
    ExitCode::from(code)
}

/// Opens the binder device or the broker's socket and finds the hub; `Err` is stderr's line.
fn connect(matches: &clap::ArgMatches) -> Result<(), String> {
    let device = matches
        .get_one::<String>("device")
        .expect("device has a default value");
    let path = format!("{DEFAULT_BINDERFS_PATH}/{device}");
    #[cfg(feature = "broker")]
    let (path, what) = match matches.get_one::<String>("socket") {
        Some(socket) => (socket.clone(), "connect to the broker on"),
        None => (path, "open the binder device"),
    };
    #[cfg(not(feature = "broker"))]
    let what = "open the binder device";
    // 0 threads: none the kernel asks for; `cmd` and a topic subscription start the one they need.
    ProcessState::init(&path, 0).map_err(|e| format!("cannot {what} {path}: {e:?}"))?;
    // `check_service` maps a missing hub to None, which would read as exit 1, not 2.
    hub::default().map_err(|e| format!("no service manager on {path}: {e}"))?;
    Ok(())
}

/// `rsb hub` and `rsb device`: the word, and the program of this package it stands for.
const PROGRAMS: [(&str, &str); 2] = [("hub", "rsb_hub"), ("device", "rsb_device")];

/// The program `rsb WORD ARGS...` runs, when WORD is the first argument.
fn program_for(first: Option<&std::ffi::OsStr>) -> Option<&'static str> {
    let word = first?.to_str()?;
    PROGRAMS
        .iter()
        .find(|(name, _)| *name == word)
        .map(|(_, program)| *program)
}

/// Where `program` is run from: beside this executable if it is there, else by `PATH`.
fn program_path(program: &str, this: Option<std::path::PathBuf>) -> std::path::PathBuf {
    // A symlink to this executable is not where the package is installed.
    this.map(|exe| exe.canonicalize().unwrap_or(exe))
        .and_then(|exe| Some(exe.parent()?.join(program)))
        .filter(|beside| beside.exists())
        .unwrap_or_else(|| program.into())
}

/// Replaces this process with `program`: the pid, the signals and the exit status are its own.
fn run_program(program: &str, args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let path = program_path(program, std::env::current_exe().ok());
    let error = std::process::Command::new(&path).args(args).exec();
    eprintln!("rsb: cannot run {}: {error}", path.display());
    ExitCode::from(exit::ERR)
}

fn main() -> ExitCode {
    // Before clap: the words after `hub` or `device` are the other program's, `--help` included.
    let mut args = std::env::args_os().skip(1);
    if let Some(program) = program_for(args.next().as_deref()) {
        return run_program(program, args);
    }

    let matches = cli().get_matches();

    if let Some(word) = matches
        .subcommand_name()
        .filter(|word| program_for(Some(word.as_ref())).is_some())
    {
        eprintln!("rsb: `{word}` comes first, its options after it: rsb {word} [OPTIONS]");
        return ExitCode::from(exit::ERR);
    }

    // A parsed `cmd` ends in `cmd_end` alone: 1 and 2 are the service's own status from here on.
    if let Some(("cmd", m)) = matches.subcommand() {
        cmd_end(cmd_guarded(|| cmd_run(&matches, m)));
    }

    rsbinder_tools::logging::init_command();

    #[cfg(not(feature = "topic"))]
    if let Some(command @ ("topics" | "topic")) = matches.subcommand_name() {
        eprintln!("rsb: built without the `topic` feature, so it has no `{command}`");
        return ExitCode::from(exit::ERR);
    }

    // `topic list` is `topics`; the other topic commands are `(command, matches)`.
    let (listing, topic) = match matches.subcommand() {
        Some(("topics", m)) => (Some(m), None),
        Some(("topic", m)) => match m.subcommand() {
            Some(("list", m)) => (Some(m), None),
            Some((command, m)) => (None, Some((command, m))),
            None => (None, None),
        },
        _ => (None, None),
    };

    if let Err(said) = connect(&matches) {
        eprintln!("rsb: {said}");
        return ExitCode::from(exit::ERR);
    }

    fn name_of(m: &clap::ArgMatches) -> &str {
        m.get_one::<String>("name")
            .expect("name is a required argument")
    }

    #[cfg(feature = "topic")]
    if let Some(m) = listing {
        return cmd_topics(
            m.get_one::<String>("prefix")
                .expect("prefix has a default value"),
        );
    }
    #[cfg(feature = "topic")]
    if let Some((command, m)) = topic {
        return cmd_topic(command, m);
    }
    #[cfg(not(feature = "topic"))]
    let _ = (listing, topic);

    match matches.subcommand() {
        Some(("list", m)) => {
            let spec = m
                .get_one::<String>("priority")
                .expect("priority has a default value");
            match dump_priority(spec) {
                Some(priority) => cmd_list(priority),
                None => {
                    eprintln!(
                        "rsb: unknown priority class {spec:?} (expected one of: \
                         all, default, critical, high, normal, proto)"
                    );
                    ExitCode::from(exit::ERR)
                }
            }
        }
        Some(("check", m)) => cmd_check(name_of(m)),
        Some(("wait", m)) => {
            let timeout = match m.get_one::<f64>("timeout") {
                None => None,
                Some(secs) => match std::time::Duration::try_from_secs_f64(*secs) {
                    Ok(timeout) => Some(timeout),
                    Err(_) => {
                        eprintln!("rsb: --timeout takes seconds, 0 or more; got {secs}");
                        return ExitCode::from(exit::ERR);
                    }
                },
            };
            cmd_wait(name_of(m), timeout, m.get_flag("start"))
        }
        Some(("info", _)) => cmd_info(),
        Some(("declared", m)) => cmd_declared(name_of(m)),
        Some(("instances", m)) => cmd_instances(name_of(m)),
        Some(("connection", m)) => cmd_connection(name_of(m)),
        Some(("access", m)) => {
            let (subject, permission) = access_args(m);
            cmd_access(&subject, permission, name_of(m))
        }
        Some(("dump", m)) => {
            let args: Vec<String> = m
                .get_many::<String>("args")
                .map(|v| v.cloned().collect())
                .unwrap_or_default();
            let secs = *m
                .get_one::<f64>("timeout")
                .expect("timeout has a default value");
            // Zero is refused too, as `dumpsys -t 0` is: no dump ends in no time.
            let timeout = match std::time::Duration::try_from_secs_f64(secs) {
                Ok(timeout) if !timeout.is_zero() => timeout,
                _ => {
                    eprintln!("rsb: --timeout takes seconds, more than 0; got {secs}");
                    return ExitCode::from(exit::ERR);
                }
            };
            cmd_dump(name_of(m), &args, timeout)
        }
        // Unreachable: `subcommand_required` rejects this before we get here; `cmd` ended above.
        _ => ExitCode::from(exit::ERR),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    /// clap validates a subcommand only when it is invoked, so check all of them here.
    #[test]
    fn the_command_line_surface_is_well_formed() {
        cli().debug_assert();
    }

    /// What `dump` parsed: its timeout in seconds and the arguments the service is passed.
    fn dump_line(line: &[&str]) -> (f64, Vec<String>) {
        let matches = cli().try_get_matches_from(line).expect("parses");
        let (_, m) = matches.subcommand().expect("a subcommand");
        let args = m.get_many::<String>("args").map(|v| v.cloned().collect());
        let timeout = *m.get_one::<f64>("timeout").expect("a default");
        (timeout, args.unwrap_or_default())
    }

    /// `--timeout` is this command's wherever it stands; after `--` it is the service's.
    #[test]
    fn dump_keeps_its_timeout_apart_from_the_arguments_of_the_service() {
        let (timeout, args) = dump_line(&["rsb", "dump", "--timeout", "3", "manager"]);
        assert_eq!((timeout, args.len()), (3.0, 0));
        let (timeout, args) = dump_line(&["rsb", "dump", "manager", "--timeout", "3"]);
        assert_eq!((timeout, args.len()), (3.0, 0));
        let line = ["rsb", "dump", "manager", "--", "--timeout", "3"];
        let (timeout, args) = dump_line(&line);
        assert_eq!(
            (timeout, args),
            (10.0, vec!["--timeout".into(), "3".into()])
        );
        let (timeout, args) = dump_line(&["rsb", "dump", "manager", "-a", "x"]);
        assert_eq!((timeout, args), (10.0, vec!["-a".into(), "x".into()]));
    }

    /// Plan 24 AC-24.12: after NAME nothing is `rsb`'s, its own options included.
    #[test]
    fn cmd_passes_everything_after_the_name_to_the_service() {
        let parse = |line: &[&str]| {
            let matches = cli().try_get_matches_from(line).expect("parses");
            let (_, m) = matches.subcommand().expect("a subcommand");
            let (name, args) = cmd_line(m);
            (m.get_flag("allow-open"), name, args)
        };
        let words = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse(&["rsb", "cmd", "svc"]), (false, "svc".into(), vec![]));
        let line = ["rsb", "cmd", "--allow-open", "svc", "-a", "--", "x"];
        assert_eq!(
            parse(&line),
            (true, "svc".into(), words(&["-a", "--", "x"]))
        );
        let theirs = [
            "--allow-open",
            "--help",
            "-V",
            "--device",
            "d",
            "--timeout=1",
        ];
        let line = [&["rsb", "cmd", "svc"][..], &theirs[..]].concat();
        assert_eq!(parse(&line), (false, "svc".into(), words(&theirs)));
        assert!(cli().try_get_matches_from(["rsb", "cmd"]).is_err());
    }

    /// AOSP `cmd` passes an argument that is not UTF-8 on; so does this, converted.
    #[cfg(unix)]
    #[test]
    fn cmd_takes_an_argument_that_is_not_utf8() {
        use std::os::unix::ffi::OsStringExt;

        let mut line: Vec<OsString> = ["rsb", "cmd", "svc"].map(Into::into).into();
        line.push(OsString::from_vec(vec![b'a', 0xff]));
        let matches = cli().try_get_matches_from(line).expect("parses");
        let (_, m) = matches.subcommand().expect("a subcommand");
        assert_eq!(cmd_line(m), ("svc".into(), vec!["a\u{fffd}".to_owned()]));
    }

    /// Plan 24 D7: 0..=254 are the handler's; everything else is 255 and a line on stderr.
    #[test]
    fn cmd_exits_with_the_handlers_status_or_255() {
        use rsbinder::StatusCode;

        for code in [0, 1, 2, 254] {
            assert_eq!(cmd_exit("svc", Ok(code)), (code as u8, None));
        }
        let failed = |outcome| {
            let (code, said) = cmd_exit("svc", outcome);
            assert_eq!(code, CMD_FAILED);
            said.expect("a failure says why")
        };
        assert_eq!(
            failed(Ok(-38)),
            "svc returned status -38 (InvalidOperation)"
        );
        assert_eq!(
            failed(Ok(-1)),
            "svc returned status -1 (PermissionDenied, or its handler ended without a result)"
        );
        assert_eq!(
            failed(Ok(255)),
            "svc returned status 255, which is outside 0..=254"
        );
        assert!(failed(Ok(256)).contains("256"));
        assert_eq!(failed(Err(StatusCode::DeadObject)), "svc died");
        assert!(failed(Err(StatusCode::PermissionDenied)).contains("refused the command"));
        assert!(failed(Err(StatusCode::BadValue)).contains("BadValue"));
    }

    /// A panic on the way would exit 101, which a handler can return; `cmd` exits 255 for it.
    #[test]
    fn a_panic_inside_cmd_is_its_own_failure() {
        assert_eq!(cmd_guarded(|| (3, None)), (3, None));
        assert_eq!(cmd_guarded(|| panic!("inside cmd")), (CMD_FAILED, None));
    }

    /// The reader's timeout ends a dump whose writer keeps the pipe open and writes no more.
    #[test]
    fn a_dump_that_does_not_end_is_read_until_the_deadline() {
        use std::time::{Duration, Instant};
        let (reader, writer) = rustix::pipe::pipe().expect("pipe");
        rustix::io::write(&writer, b"part").expect("write");
        let (text, ended) = read_dump(reader, Instant::now() + Duration::from_millis(100));
        assert_eq!((text.as_slice(), ended), (&b"part"[..], false));

        let (reader, writer) = rustix::pipe::pipe().expect("pipe");
        rustix::io::write(&writer, b"whole").expect("write");
        drop(writer);
        let (text, ended) = read_dump(reader, Instant::now() + Duration::from_secs(10));
        assert_eq!((text.as_slice(), ended), (&b"whole"[..], true));
    }

    #[test]
    fn priority_classes_map_to_their_bitmasks() {
        assert_eq!(dump_priority("all"), Some(hub::DUMP_FLAG_PRIORITY_ALL));
        assert_eq!(
            dump_priority("critical"),
            Some(hub::DUMP_FLAG_PRIORITY_CRITICAL)
        );
        assert_eq!(dump_priority("proto"), Some(hub::DUMP_FLAG_PROTO));
        assert_eq!(dump_priority("nonsense"), None);
        // Case-sensitive, so a future flag cannot silently collide with `Default`.
        assert_eq!(dump_priority("All"), None);
    }

    /// Exit 1 is the answer "it may not"; a refused question is exit 2, though both are `EX_SECURITY`.
    #[test]
    fn access_exits_1_only_for_the_identity_asked_about() {
        let security = |message: &str| -> Result<bool, Status> {
            Err((ExceptionCode::Security, message).into())
        };
        assert_eq!(access_exit(&Ok(true)), exit::OK);
        assert_eq!(access_exit(&Ok(false)), exit::NO);
        // rsb_hub's words, then AOSP servicemanager's.
        assert_eq!(access_exit(&security("policy denied")), exit::NO);
        assert_eq!(access_exit(&security("SELinux denied.")), exit::NO);
        for refused in [
            "Caller is not allowed to delegate this check to servicemanager.",
            "Call to checkServiceAccess has incomplete arguments.",
            "policy denied find on \"x\"",
            "",
        ] {
            assert_eq!(access_exit(&security(refused)), exit::ERR, "{refused}");
        }
        let other: Result<bool, Status> = Err(ExceptionCode::Security.into());
        assert_eq!(access_exit(&other), exit::ERR);
        let unknown: Result<bool, Status> = Err(rsbinder::StatusCode::UnknownTransaction.into());
        assert_eq!(access_exit(&unknown), exit::ERR);
        let illegal: Result<bool, Status> =
            Err((ExceptionCode::IllegalArgument, "policy denied").into());
        assert_eq!(access_exit(&illegal), exit::ERR);
    }

    #[test]
    fn access_takes_a_uid_a_permission_and_a_name() {
        let line = [
            "rsb",
            "access",
            "--sid",
            "u:r:x:s0",
            "--pid",
            "7",
            "4294967295",
            "list",
            "n",
        ];
        let matches = cli().try_get_matches_from(line).expect("parses");
        let (_, m) = matches.subcommand().expect("a subcommand");
        let (subject, permission) = access_args(m);
        assert_eq!(
            (subject.sidName.as_str(), subject.debugPid, subject.uid),
            ("u:r:x:s0", 7, -1)
        );
        assert_eq!(permission, hub::ServicePermission::List);
        // The answer line: the uid as typed, and only the permission lowercased.
        assert_eq!(
            access_asked(&subject, permission, "com.example.IFoo/default"),
            "uid 4294967295 list com.example.IFoo/default"
        );
        let matches = cli()
            .try_get_matches_from(["rsb", "access", "1000", "find", "n"])
            .expect("parses");
        let (_, m) = matches.subcommand().expect("a subcommand");
        let (subject, permission) = access_args(m);
        assert_eq!(
            (subject.sidName.as_str(), subject.debugPid, subject.uid),
            ("", 0, 1000)
        );
        assert_eq!(permission, hub::ServicePermission::Find);
        for line in [
            &["rsb", "access", "1000", "read", "n"][..],
            &["rsb", "access", "-1", "find", "n"],
            &["rsb", "access", "1000", "find"],
        ] {
            assert!(cli().try_get_matches_from(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn hub_and_device_name_the_other_programs_as_the_first_word_only() {
        let first = |word: &str| program_for(Some(word.as_ref()));
        assert_eq!(first("hub"), Some("rsb_hub"));
        assert_eq!(first("device"), Some("rsb_device"));
        assert_eq!(first("list"), None);
        assert_eq!(first("--device"), None);
        assert_eq!(program_for(None), None);
        // Each word is in `--help`, and takes any words after it, options included.
        for (word, _) in PROGRAMS {
            let line = ["rsb", word, "--help", "-d", "x"];
            let matches = cli().try_get_matches_from(line).expect("parses");
            assert_eq!(matches.subcommand_name(), Some(word));
        }
    }

    #[test]
    fn a_program_runs_from_beside_this_one_when_it_is_there() {
        let dir = std::env::temp_dir().join(format!("rsb-beside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let this = dir.join("rsb");
        assert_eq!(
            program_path("rsb_hub", Some(this.clone())),
            std::path::PathBuf::from("rsb_hub"),
            "not beside: left to PATH"
        );
        std::fs::write(dir.join("rsb_hub"), b"").expect("write");
        assert_eq!(program_path("rsb_hub", Some(this)), dir.join("rsb_hub"));
        // Run through a symlink elsewhere: beside the executable, not beside the link.
        std::fs::write(dir.join("rsb"), b"").expect("write");
        let links = dir.join("links");
        std::fs::create_dir_all(&links).expect("mkdir");
        std::os::unix::fs::symlink(dir.join("rsb"), links.join("rsb")).expect("symlink");
        assert_eq!(
            program_path("rsb_hub", Some(links.join("rsb"))),
            dir.canonicalize().expect("canonical").join("rsb_hub")
        );
        assert_eq!(
            program_path("rsb_hub", None),
            std::path::PathBuf::from("rsb_hub")
        );
        std::fs::remove_dir_all(&dir).expect("rmdir");
    }

    /// `--help` documents these values, so they are an interface.
    #[test]
    fn exit_codes_are_yes_no_error() {
        assert_eq!((exit::OK, exit::NO, exit::ERR), (0, 1, 2));
    }
}
