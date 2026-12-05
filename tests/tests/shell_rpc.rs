// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Plan 24 AC-24.10: a shell command across an RPC session.
//!
//! The command's three descriptors travel in the session's fd table, and
//! its result and the files it asks for travel back as calls into the
//! caller, so the session needs `FileDescriptorTransportMode::Unix` and a
//! connection the server can call back on. The kernel half is
//! `tests/scripts/run_shell_cmd_ac.sh`.
//!
//! Separate test binary, `#![cfg(feature = "rpc")]`; each test has its own
//! socket, so they are parallel-safe.

#![cfg(feature = "rpc")]

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};

use rsbinder::cancel::{BnCancellationSignal, ICancellationSignal};
use rsbinder::rpc::{FileDescriptorTransportMode, RpcClientConfig, RpcServer, RpcSession};
use rsbinder::shell::{FileOpener, ShellCommand, Stdio};
use rsbinder::{BinderResult, Interface, Result, SIBinder, StatusCode};

/// `cat` copies stdin to stdout; `save PATH` writes stdin to a file the caller opens.
struct Shell;

impl ICancellationSignal for Shell {
    fn r#cancel(&self) -> BinderResult<()> {
        Ok(())
    }
}

impl Interface for Shell {
    fn shell_command(&self, cmd: &ShellCommand) -> Result<i32> {
        let mut input = String::new();
        cmd.stdin().read_to_string(&mut input)?;
        match cmd.args().first().map(String::as_str) {
            Some("cat") => {
                write!(cmd.stdout(), "{input}")?;
                Ok(4)
            }
            Some("save") => {
                let fd = cmd.open_file(&cmd.args()[1], "w")?;
                std::fs::File::from(fd).write_all(input.as_bytes())?;
                Ok(0)
            }
            _ => Ok(2),
        }
    }
}

struct Fixture {
    _server: Box<dyn std::any::Any>,
    _client: RpcSession,
    root: SIBinder,
    path: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn fixture(tag: &str, fds: bool, incoming: u32) -> Fixture {
    let mut path = std::env::temp_dir();
    path.push(format!("rsb_shell_{tag}_{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let server = RpcServer::setup_unix_server(&path).expect("bind");
    server.set_android13plus(2);
    if fds {
        server.set_supported_fd_modes(&[FileDescriptorTransportMode::Unix]);
    }
    server
        .set_root(BnCancellationSignal::new_binder(Shell).as_binder())
        .expect("set_root");
    let server = server.run_background().expect("run_background");

    let mut config = RpcClientConfig::unix(&path, 2).incoming_connections(incoming);
    if fds {
        config = config.fd_mode(FileDescriptorTransportMode::Unix);
    }
    let client = RpcSession::setup_client_android13plus_with_config(config).expect("connect");
    let root = client.get_root().expect("get_root");
    Fixture {
        _server: Box::new(server),
        _client: client,
        root,
        path,
    }
}

/// A stdin that holds `input`, and the read end of a pipe given as stdout and stderr.
fn pipes(input: &[u8]) -> (OwnedFd, OwnedFd, OwnedFd) {
    let (stdin, feed) = rustix::pipe::pipe().unwrap();
    std::fs::File::from(feed).write_all(input).unwrap();
    let (read, write) = rustix::pipe::pipe().unwrap();
    (stdin, write, read)
}

fn read_all(fd: OwnedFd) -> String {
    let mut text = String::new();
    std::fs::File::from(fd).read_to_string(&mut text).unwrap();
    text
}

#[test]
fn a_command_runs_and_answers_across_a_unix_session() {
    let fx = fixture("run", true, 1);
    let (stdin, out, read) = pipes(b"over rpc");
    let io = Stdio {
        stdin: stdin.as_fd(),
        stdout: out.as_fd(),
        stderr: out.as_fd(),
    };
    let code = rsbinder::shell::run(&fx.root, &["cat".to_owned()], io, None);
    assert_eq!(code, Ok(4));
    drop(out);
    assert_eq!(read_all(read), "over rpc");
}

#[test]
fn a_handler_opens_a_file_through_the_caller_across_a_unix_session() {
    let fx = fixture("open", true, 1);
    let file = std::env::temp_dir().join(format!("rsb_shell_saved_{}", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let (stdin, out, _read) = pipes(b"saved");
    let io = Stdio {
        stdin: stdin.as_fd(),
        stdout: out.as_fd(),
        stderr: out.as_fd(),
    };
    let args = ["save".to_owned(), file.to_str().unwrap().to_owned()];
    let opener = FileOpener::same_uid();
    let code = rsbinder::shell::run(&fx.root, &args, io, Some(&opener));
    assert_eq!(code, Ok(0));
    assert_eq!(std::fs::read(&file).unwrap(), b"saved");
    let _ = std::fs::remove_file(&file);
}

/// The result is a call back into the caller: a session the server cannot call back on is
/// refused before the command is sent, where it would otherwise wait without end.
#[test]
fn a_session_without_a_callback_connection_refuses_the_command() {
    let fx = fixture("nocb", true, 0);
    let (stdin, out, _read) = pipes(b"");
    let io = Stdio {
        stdin: stdin.as_fd(),
        stdout: out.as_fd(),
        stderr: out.as_fd(),
    };
    let code = rsbinder::shell::run(&fx.root, &["cat".to_owned()], io, None);
    assert_eq!(code, Err(StatusCode::InvalidOperation));
}

/// A session that carries no descriptors refuses before anything is sent.
#[test]
fn a_session_without_fds_refuses_the_command() {
    let fx = fixture("nofd", false, 1);
    let (stdin, out, _read) = pipes(b"");
    let io = Stdio {
        stdin: stdin.as_fd(),
        stdout: out.as_fd(),
        stderr: out.as_fd(),
    };
    let code = rsbinder::shell::run(&fx.root, &["cat".to_owned()], io, None);
    assert_eq!(code, Err(StatusCode::FdsNotAllowed));
}
