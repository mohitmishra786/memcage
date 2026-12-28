//! Talks to leased commands through pipes and through a pseudo-terminal.

use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use memcage_core::MemcageError;
use memcage_lease::process::{self, ProcessId};
use memcage_lease::process_group::{
    DEFAULT_GRACE, LeaderEvent, Lease, new_lease_id, shell_exit_code,
};

fn shell(script: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", script]);
    command
}

fn piped(script: &str) -> Lease {
    let mut command = shell(script);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Lease::spawn_as(new_lease_id().unwrap(), &mut command, DEFAULT_GRACE).unwrap()
}

fn wait_for_exit(lease: &Lease) {
    let start = Instant::now();
    while lease.poll_leader().unwrap() != Some(LeaderEvent::Exited) {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn every_stream_can_be_taken_once() {
    let mut lease = piped("read line; echo \"out $line\"; echo \"err $line\" >&2; exit 4");
    let mut stdio = lease.take_stdio();
    let again = lease.take_stdio();
    assert!(again.stdin.is_none() && again.stdout.is_none() && again.stderr.is_none());

    stdio.stdin.take().unwrap().write_all(b"text\n").unwrap();
    let (mut out, mut err) = (String::new(), String::new());
    stdio.stdout.unwrap().read_to_string(&mut out).unwrap();
    stdio.stderr.unwrap().read_to_string(&mut err).unwrap();
    assert_eq!((&*out, &*err), ("out text\n", "err text\n"));
    wait_for_exit(&lease);
    assert_eq!(shell_exit_code(lease.terminate().unwrap()), 4);
}

#[test]
fn streams_without_a_pipe_are_absent() {
    let mut command = shell("exit 0");
    command.stdin(Stdio::null()).stdout(Stdio::piped());
    let mut lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
    let stdio = lease.take_stdio();
    assert!(stdio.stdin.is_none() && stdio.stdout.is_some() && stdio.stderr.is_none());
}

#[test]
fn a_command_sees_the_end_of_its_input_and_can_write_more_than_a_pipe_holds() {
    const LENGTH: usize = 1 << 20;
    let mut lease = piped("exec cat");
    let mut stdio = lease.take_stdio();
    let mut input = stdio.stdin.take().unwrap();
    let writer = thread::spawn(move || input.write_all(&vec![b'x'; LENGTH]).unwrap());
    let mut output = Vec::new();
    stdio.stdout.unwrap().read_to_end(&mut output).unwrap();
    writer.join().unwrap();
    assert_eq!(output.len(), LENGTH);
    wait_for_exit(&lease);
    assert_eq!(shell_exit_code(lease.terminate().unwrap()), 0);
}

#[test]
fn output_ends_when_the_lease_is_terminated() {
    let mut lease = piped("echo ready; sleep 60 & wait");
    let mut output = lease.take_stdio().stdout.unwrap();
    let mut ready = [0; 6];
    output.read_exact(&mut ready).unwrap();
    let reader = thread::spawn(move || output.read_to_end(&mut Vec::new()).unwrap());
    lease.terminate().unwrap();
    assert_eq!(reader.join().unwrap(), 0);
}

/// Opens a pseudo-terminal: the end of the caller, and the end of the command.
fn open_terminal() -> (File, OwnedFd) {
    // `ptsname` may return the same buffer to every thread.
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock();
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY: the descriptor is valid and owned by nobody else, and the name is
    // copied before anybody can ask for another one.
    let (master, name) = unsafe {
        let master = libc::posix_openpt(flags);
        assert!(master >= 0, "{}", io::Error::last_os_error());
        let master = File::from_raw_fd(master);
        assert_eq!(libc::grantpt(master.as_raw_fd()), 0);
        assert_eq!(libc::unlockpt(master.as_raw_fd()), 0);
        let name = libc::ptsname(master.as_raw_fd());
        assert!(!name.is_null());
        (master, CStr::from_ptr(name).to_owned())
    };
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(name.to_str().unwrap())
        .unwrap();
    (master, terminal.into())
}

/// A lease on a pseudo-terminal, and everything that it prints.
struct Session {
    lease: Lease,
    master: File,
    output: std::sync::mpsc::Receiver<String>,
}

impl Session {
    fn new(command: &mut Command) -> Self {
        let (master, terminal) = open_terminal();
        let id = new_lease_id().unwrap();
        let lease = Lease::spawn_on_terminal(id, command, DEFAULT_GRACE, terminal).unwrap();
        let (sender, output) = channel();
        let mut reader = master.try_clone().unwrap();
        thread::spawn(move || {
            let mut buffer = [0; 256];
            // Linux reports `EIO` instead of the end of the file.
            while let Ok(length @ 1..) = reader.read(&mut buffer) {
                let text = String::from_utf8_lossy(&buffer[..length]).into_owned();
                if sender.send(text).is_err() {
                    break;
                }
            }
        });
        Self {
            lease,
            master,
            output,
        }
    }

    /// Reads until the output contains `text`.
    fn expect(&self, text: &str) -> String {
        let mut seen = String::new();
        while !seen.contains(text) {
            match self.output.recv_timeout(Duration::from_secs(10)) {
                Ok(more) => seen.push_str(&more),
                Err(error) => panic!("{error} before {text:?} in {seen:?}"),
            }
        }
        seen
    }
}

#[test]
fn a_command_gets_a_controlling_terminal() {
    let script = "test -t 0 && test -t 1 && test -t 2 && : < /dev/tty && echo yes; \
        read line; echo \"got $line\"; exit 6";
    // `command` stays alive, and must not keep the terminal open.
    let mut command = shell(script);
    let mut session = Session::new(&mut command);
    let handle = session.lease.handle().clone();
    assert_eq!(handle.pid, handle.pgid);
    session.expect("yes");
    // SAFETY: these calls have no memory-safety preconditions.
    unsafe {
        assert_eq!(libc::getsid(handle.pid), handle.pid);
        assert_eq!(libc::getpgid(handle.pid), handle.pgid);
    }
    session.master.write_all(b"text\n").unwrap();
    session.expect("got text");
    wait_for_exit(&session.lease);
    // The output ends with the command, not only with the lease.
    let start = Instant::now();
    while session.output.recv_timeout(Duration::from_secs(10)).is_ok() {}
    assert!(start.elapsed() < Duration::from_secs(5), "still open");
    assert_eq!(shell_exit_code(session.lease.terminate().unwrap()), 6);
}

#[test]
fn control_characters_reach_the_command() {
    let mut command =
        shell("trap 'echo interrupted; exit 9' INT; echo ready; while :; do sleep 1; done");
    let mut session = Session::new(&mut command);
    session.expect("ready");
    session.master.write_all(b"\x03").unwrap();
    session.expect("interrupted");
    wait_for_exit(&session.lease);
    assert_eq!(shell_exit_code(session.lease.terminate().unwrap()), 9);
}

#[test]
fn terminating_a_session_leaves_no_process() {
    // Job control puts the second process into a group of its own.
    let mut command = shell("set -m; sleep 60 & echo pid $! end; wait");
    let mut session = Session::new(&mut command);
    let output = session.expect("end");
    let pid = output.split("pid ").nth(1).unwrap();
    let pid = pid.split_whitespace().next().unwrap().parse().unwrap();
    let info = process::lookup(pid).unwrap();
    assert_ne!(info.pgid, session.lease.handle().pgid);
    session.lease.observe().unwrap();
    let members: Vec<ProcessId> = session.lease.members();
    assert!(members.contains(&info.id));
    session.lease.terminate().unwrap();
    assert!(!members.into_iter().any(process::is_alive));
}

#[test]
fn output_that_nobody_reads_does_not_prevent_termination() {
    let (_master, terminal) = open_terminal();
    let id = new_lease_id().unwrap();
    let mut command = shell("while :; do echo yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy; done");
    let mut lease = Lease::spawn_on_terminal(id, &mut command, DEFAULT_GRACE, terminal).unwrap();
    thread::sleep(Duration::from_millis(200));
    let start = Instant::now();
    lease.terminate().unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn unsuitable_arguments_are_rejected() {
    let (_reader, writer) = io::pipe().unwrap();
    let id = new_lease_id().unwrap();
    let result = Lease::spawn_on_terminal(id, &mut shell(""), DEFAULT_GRACE, writer.into());
    assert!(matches!(result, Err(MemcageError::InvalidOption(_))));

    let (_master, terminal) = open_terminal();
    let result =
        Lease::spawn_on_terminal("bad".to_owned(), &mut shell(""), DEFAULT_GRACE, terminal);
    assert!(matches!(result, Err(MemcageError::InvalidOption(_))));

    // The leader of a group cannot start a session.
    let (_master, terminal) = open_terminal();
    let id = new_lease_id().unwrap();
    let mut command = shell("");
    command.process_group(0);
    let result = Lease::spawn_on_terminal(id, &mut command, DEFAULT_GRACE, terminal);
    assert!(matches!(result, Err(MemcageError::Io(_))));
}
