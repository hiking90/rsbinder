// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Shell command probe (plan 24): a service whose shell handler does what
//! its first argument says, for `rsb_service cmd` and Android's `cmd` to
//! call from another process.
//!
//! ```text
//! shell_probe serve      <service-name>   # the handler below
//! shell_probe serve-none <service-name>   # no handler: the trait's default
//! shell_probe serve-mute <service-name>   # takes the transaction, sends no result, exits
//! shell_probe call <service-name> ARGS... # runs a command on any service, as `cmd` does
//! ```
//!
//! The handler's commands:
//!
//! ```text
//! echo ARGS...      each argument on a line of stdout; 0
//! exit N            N
//! fail              Err(NameNotFound)
//! cat               stdin to stdout; 0
//! err TEXT          TEXT on stderr; 0
//! whoami            "uid=<calling uid>" on stdout; 0
//! write PATH TEXT   opens PATH through the caller with "w" and writes TEXT; 0, or 3 refused
//! read PATH         opens PATH through the caller with "r", to stdout; 0, or 3 refused
//! panic             panics
//! die               exits the process inside the handler
//! bye N             N, and the process exits once the result is sent
//! ```
//!
//! `tests/scripts/run_shell_cmd_ac.sh` drives it on the local kernel, and
//! `example-hello/cpp/run_shell_cmd_stage3.sh` on a device.

use std::io::{Read, Write};

use rsbinder::cancel::{BnCancellationSignal, ICancellationSignal};
use rsbinder::shell::ShellCommand;
use rsbinder::*;

/// `bye`'s head start for the result and reply; 200 runs at 3x CPU load lost 24 at 0 ms, 0 at 1 ms.
const BYE_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// The handler; `ICancellationSignal` only gives it a generated `Bn*` to sit behind.
struct Shell;

impl ICancellationSignal for Shell {
    fn r#cancel(&self) -> BinderResult<()> {
        Ok(())
    }
}

impl Interface for Shell {
    fn shell_command(&self, cmd: &ShellCommand) -> Result<i32> {
        let args = cmd.args();
        let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or("");
        match arg(0) {
            "echo" => {
                for a in &args[1..] {
                    writeln!(cmd.stdout(), "{a}")?;
                }
                Ok(0)
            }
            "exit" => arg(1).parse().map_err(|_| StatusCode::BadValue),
            "fail" => Err(StatusCode::NameNotFound),
            "cat" => {
                std::io::copy(&mut cmd.stdin(), &mut cmd.stdout())?;
                Ok(0)
            }
            "err" => {
                writeln!(cmd.stderr(), "{}", arg(1))?;
                Ok(0)
            }
            "whoami" => {
                writeln!(cmd.stdout(), "uid={}", cmd.calling_uid())?;
                Ok(0)
            }
            "write" => match cmd.open_file(arg(1), "w") {
                Ok(fd) => {
                    std::fs::File::from(fd).write_all(arg(2).as_bytes())?;
                    Ok(0)
                }
                Err(e) => {
                    writeln!(cmd.stderr(), "open refused: {e:?}")?;
                    Ok(3)
                }
            },
            "read" => match cmd.open_file(arg(1), "r") {
                Ok(fd) => {
                    let mut text = String::new();
                    std::fs::File::from(fd).read_to_string(&mut text)?;
                    write!(cmd.stdout(), "{text}")?;
                    Ok(0)
                }
                Err(e) => {
                    writeln!(cmd.stderr(), "open refused: {e:?}")?;
                    Ok(3)
                }
            },
            "panic" => panic!("shell_probe: the handler panics, as asked"),
            "die" => std::process::exit(9),
            "bye" => {
                std::thread::spawn(|| {
                    std::thread::sleep(BYE_DELAY);
                    std::process::exit(0)
                });
                arg(1).parse().map_err(|_| StatusCode::BadValue)
            }
            other => {
                writeln!(cmd.stderr(), "shell_probe: unknown command {other:?}")?;
                Ok(2)
            }
        }
    }
}

/// No `shell_command`: answers with the default of `Interface`.
struct NoShell;

impl ICancellationSignal for NoShell {
    fn r#cancel(&self) -> BinderResult<()> {
        Ok(())
    }
}

impl Interface for NoShell {}

/// Answers the transaction itself, so no result is ever sent, and exits shortly after.
struct Mute;

impl Remotable for Mute {
    fn descriptor() -> &'static str {
        "rsbinder.test.shell.IMute"
    }

    fn on_transact(&self, code: TransactionCode, _: &mut Parcel, _: &mut Parcel) -> Result<()> {
        if code != SHELL_COMMAND_TRANSACTION {
            return Err(StatusCode::UnknownTransaction);
        }
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(200));
            std::process::exit(0)
        });
        Ok(())
    }

    fn on_dump(&self, _: &mut dyn Write, _: &[String]) -> Result<()> {
        Ok(())
    }
}

fn serve(name: &str, binder: SIBinder) -> Result<()> {
    let _server = rsbinder::serve(Uri::kernel())?.add(name, binder)?.spawn()?;
    println!("SERVING {name}");
    std::io::stdout().flush().ok();
    ProcessState::join_thread_pool()
}

/// The caller's side, for a service that is not rsbinder's: `RESULT <code>` on stderr.
fn call(name: &str, args: &[String]) -> Result<()> {
    use rsbinder::shell::{FileOpener, Stdio};

    let binder = rsbinder::Client::open(Uri::kernel())
        .and_then(|_| hub::check_service(name).ok_or(StatusCode::NameNotFound))?;
    let opener = FileOpener::any_uid();
    let code = rsbinder::shell::run(&binder, args, Stdio::inherit(), Some(&opener))?;
    eprintln!("RESULT {code}");
    Ok(())
}

fn main() {
    env_logger::init();
    let args: Vec<String> = std::env::args().collect();
    let usage = || -> ! {
        eprintln!("usage: shell_probe serve|serve-none|serve-mute <name> | call <name> ARGS...");
        std::process::exit(2)
    };
    if args.len() >= 3 && args[1] == "call" {
        if let Err(e) = call(&args[2], &args[3..]) {
            eprintln!("RESULT ERROR {e:?}");
            std::process::exit(1);
        }
        return;
    }
    if args.len() != 3 {
        usage();
    }
    let binder = match args[1].as_str() {
        "serve" => BnCancellationSignal::new_binder(Shell).as_binder(),
        "serve-none" => BnCancellationSignal::new_binder(NoShell).as_binder(),
        "serve-mute" => Interface::as_binder(&Binder::new(Mute)),
        _ => usage(),
    };
    if let Err(e) = serve(&args[2], binder) {
        eprintln!("shell_probe: {e:?}");
        std::process::exit(1);
    }
}
