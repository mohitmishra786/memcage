//! Starts real commands through the launcher, with this program as the helper.
//!
//! A helper runs `main` again, which the usual test harness does not allow to
//! change. The tests therefore run from a small harness of their own.

use std::io::{self, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitCode, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{fs, thread};

use memcage_core::MemcageError;
use memcage_seatbelt::launcher::{self, LaunchError, Launcher, PendingLaunch};

/// Selects the helper like the hidden subcommand of some other program.
const SUBCOMMAND: &str = "internal-launch";

type Test = (&'static str, fn());

fn main() -> ExitCode {
    launcher::dispatch();
    let mut arguments = std::env::args_os().skip(1).peekable();
    if arguments.next_if(|first| first == SUBCOMMAND).is_some() {
        return launcher::run_helper(arguments);
    }

    let tests: &[Test] = &[
        ("many_threads_can_launch_at_once", concurrency),
        ("the_command_gets_what_was_configured", configuration),
        ("the_command_inherits_no_other_descriptor", descriptors),
        ("the_process_stays_the_same", identity),
        ("nothing_runs_before_the_start", gate),
        ("a_failure_to_execute_is_reported", execution_failures),
        ("another_program_can_be_the_helper", subcommand),
        ("other_programs_are_not_mistaken_for_a_helper", impostors),
        ("a_helper_that_hangs_is_given_up", timeout),
        ("a_launch_cannot_be_used_twice", reuse),
        ("policies_need_macos_and_are_enforced_there", policies),
    ];
    let filter = arguments
        .filter_map(|argument| argument.into_string().ok())
        .find(|argument| !argument.starts_with('-'));
    let selected = |name: &str| filter.as_deref().is_none_or(|part| name.contains(part));
    let selected: Vec<_> = tests.iter().filter(|(name, _)| selected(name)).collect();

    println!("\nrunning {} tests", selected.len());
    let mut failed = 0;
    for (name, test) in &selected {
        let passed = std::panic::catch_unwind(test).is_ok();
        println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
        failed += usize::from(!passed);
    }
    let result = if failed == 0 { "ok" } else { "FAILED" };
    let passed = selected.len() - failed;
    println!("\ntest result: {result}. {passed} passed; {failed} failed\n");
    ExitCode::from(u8::from(failed != 0))
}

fn own() -> Launcher {
    Launcher::current_exe().unwrap()
}

fn prepare(program: &str, arguments: &[&str]) -> (Command, PendingLaunch) {
    let (mut command, pending) = own().unconfined(program).unwrap();
    command.args(arguments).stdin(Stdio::null());
    (command, pending)
}

/// Starts a command and collects its output.
fn run(mut command: Command, pending: PendingLaunch) -> Output {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pending.start().unwrap();
    child.wait_with_output().unwrap()
}

fn text(output: &[u8]) -> &str {
    std::str::from_utf8(output).unwrap().trim_end()
}

fn wait(child: &mut Child) -> std::process::ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "still running");
        thread::sleep(Duration::from_millis(2));
    }
}

fn concurrency() {
    const THREADS: usize = 8;
    const LAUNCHES: usize = 25;
    let done = AtomicBool::new(false);
    let launcher = own();
    thread::scope(|scope| {
        // Keeps the allocator busy, and starts processes that live long and may
        // inherit whatever is not protected from them.
        let noise: Vec<_> = (0..3)
            .map(|_| {
                scope.spawn(|| {
                    let mut sleepers = Vec::new();
                    while !done.load(Ordering::Relaxed) {
                        std::hint::black_box(vec![0_u8; 5000]);
                        if sleepers.len() < 40 {
                            let mut sleeper = Command::new("/bin/sleep");
                            sleepers.push(sleeper.arg("60").spawn().unwrap());
                        }
                    }
                    for mut sleeper in sleepers {
                        sleeper.kill().unwrap();
                        sleeper.wait().unwrap();
                    }
                })
            })
            .collect();
        let launches: Vec<_> = (0..THREADS)
            .map(|index| {
                let launcher = &launcher;
                scope.spawn(move || {
                    for round in 0..LAUNCHES {
                        let word = format!("{index}-{round}");
                        let (mut command, pending) = launcher.unconfined("/bin/sh").unwrap();
                        command.args(["-c", "echo $0; exit 7", &word]);
                        let output = run(command, pending);
                        assert_eq!(text(&output.stdout), word);
                        assert_eq!(output.status.code(), Some(7));
                    }
                })
            })
            .collect();
        let results: Vec<_> = launches.into_iter().map(|it| it.join()).collect();
        done.store(true, Ordering::Relaxed);
        for noise in noise {
            noise.join().unwrap();
        }
        assert!(results.iter().all(Result::is_ok));
    });
}

fn configuration() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    // A relative program is found where the command starts.
    let script = "#!/bin/sh\nread line; echo \"$1|$NAME|$UNSET|$(pwd -P)|$line\"\n";
    let program = root.join("tool");
    fs::write(&program, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&program, mode).unwrap();

    let (mut command, pending) = own().unconfined("./tool").unwrap();
    command
        .arg("an argument with 'quotes'")
        .env_clear()
        .env("NAME", "value")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    pending.start().unwrap();
    child.stdin.take().unwrap().write_all(b"input\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let expected = format!("an argument with 'quotes'|value||{}|input", root.display());
    assert_eq!(text(&output.stdout), expected);
}

fn descriptors() {
    // The shell itself may open more, but not before it lists these.
    let script = "for n in 3 4 5 6 7 8 9; do if (: <&$n) 2>/dev/null; then echo $n; fi; done";
    let (command, pending) = prepare("/bin/sh", &["-c", script]);
    let output = run(command, pending);
    let direct = Command::new("/bin/sh")
        .args(["-c", script])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(text(&output.stdout), text(&direct.stdout));
}

fn identity() {
    let (mut command, pending) = prepare("/bin/sh", &["-c", "echo $$; kill -9 $$"]);
    command.process_group(0).stdout(Stdio::piped());
    let child = command.spawn().unwrap();
    let id = child.id().to_string();
    pending.start().unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(text(&output.stdout), id);
    assert_eq!(output.status.signal(), Some(9));
}

fn gate() {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("marker");
    for start in [true, false] {
        let (mut command, pending) = prepare("/usr/bin/touch", &[]);
        let mut child = command.arg(&marker).spawn().unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(child.try_wait().unwrap().is_none());
        assert!(!marker.exists());
        if start {
            pending.start().unwrap();
            assert!(wait(&mut child).success());
            fs::remove_file(&marker).unwrap();
        } else {
            // The same happens when this process ends.
            drop(pending);
            assert_eq!(wait(&mut child).code(), Some(125));
            assert!(!marker.exists());
        }
    }
}

fn execution_failures() {
    let directory = tempfile::tempdir().unwrap();
    let data = directory.path().join("data");
    fs::write(&data, "not a program").unwrap();
    for (program, kind, code) in [
        (Path::new("/no/such/program"), io::ErrorKind::NotFound, 127),
        (Path::new("no-such-program"), io::ErrorKind::NotFound, 127),
        (&data, io::ErrorKind::PermissionDenied, 126),
    ] {
        let (mut command, pending) = own().unconfined(program).unwrap();
        let child = command.stderr(Stdio::piped()).spawn().unwrap();
        let error = pending.start().unwrap_err();
        assert!(matches!(&error, LaunchError::Execute(error) if error.kind() == kind));
        assert_eq!(error.exit_code(), code);
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(i32::from(code)));
        // Reported to the caller, and to nobody else.
        assert_eq!(text(&output.stderr), "");
    }
}

fn subcommand() {
    let launcher = Launcher::program(std::env::current_exe().unwrap()).arg(SUBCOMMAND);
    let (mut command, pending) = launcher.unconfined("echo").unwrap();
    command.arg("text");
    assert_eq!(text(&run(command, pending).stdout), "text");
}

fn impostors() {
    // A program that ignores its arguments, one that rejects them, and one that
    // writes something else.
    for (program, script) in [
        ("/usr/bin/true", None),
        ("/bin/sh", Some("exit 125")),
        ("/bin/sh", Some("eval \"echo 0123456789abcdef >&$2\"")),
    ] {
        let mut launcher = Launcher::program(program);
        if let Some(script) = script {
            launcher = launcher.arg("-c").arg(script);
        }
        let (mut command, pending) = launcher.unconfined("/bin/echo").unwrap();
        let child = command
            .arg("ran")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let error = pending.start().unwrap_err();
        assert!(matches!(error, LaunchError::Incompatible), "{error:?}");
        let output = child.wait_with_output().unwrap();
        assert_eq!(text(&output.stdout), "");
    }
    let (mut command, pending) = Launcher::program("/no/helper").unconfined("true").unwrap();
    assert_eq!(command.spawn().unwrap_err().kind(), io::ErrorKind::NotFound);
    drop(pending);
}

fn timeout() {
    let launcher = Launcher::program("/bin/sh")
        .arg("-c")
        .arg("exec sleep 60")
        .timeout(Duration::from_millis(100));
    let (mut command, pending) = launcher.unconfined("true").unwrap();
    let mut child = command.spawn().unwrap();
    let start = Instant::now();
    let error = pending.start().unwrap_err();
    assert!(matches!(error, LaunchError::TimedOut), "{error:?}");
    let elapsed = start.elapsed();
    assert!((100..5000).contains(&elapsed.as_millis()), "{elapsed:?}");
    child.kill().unwrap();
    child.wait().unwrap();

    // A limit that is too long to add to the clock means none.
    let launcher = own().timeout(Duration::MAX);
    let (command, pending) = launcher.unconfined("/usr/bin/true").unwrap();
    assert!(run(command, pending).status.success());
}

fn reuse() {
    let (mut command, pending) = prepare("/usr/bin/true", &[]);
    let mut child = command.spawn().unwrap();
    pending.start().unwrap();
    assert!(wait(&mut child).success());
    command.spawn().unwrap_err();

    // Started before it was spawned.
    let (mut command, pending) = prepare("/usr/bin/true", &[]);
    assert!(matches!(pending.start(), Err(LaunchError::Incompatible)));
    command.spawn().unwrap_err();
}

#[cfg(not(target_os = "macos"))]
fn policies() {
    assert!(matches!(
        own().confined("(version 1)", "true"),
        Err(MemcageError::UnsupportedPlatform)
    ));
}

#[cfg(target_os = "macos")]
fn policies() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let (open, secret) = (root.join("open"), root.join("secret"));
    fs::write(&open, "open").unwrap();
    fs::write(&secret, "secret").unwrap();
    let mut policy = format!(
        "(version 1)\n(allow default)\n(deny file-read* (literal \"{}\"))\n",
        secret.display()
    );
    // From a thread, and with a policy that is longer than a pipe holds.
    for padding in [0, 100_000] {
        policy.push_str(&"; padding\n".repeat(padding / 10));
        for (file, readable) in [(&open, true), (&secret, false)] {
            let output = thread::scope(|scope| {
                let read = || {
                    let (mut command, pending) = own().confined(&policy, "/bin/cat").unwrap();
                    command.arg(file);
                    run(command, pending)
                };
                scope.spawn(read).join().unwrap()
            });
            let error = text(&output.stderr);
            assert_eq!(output.status.success(), readable, "{error}");
            assert_eq!(error.contains("not permitted"), !readable, "{error}");
        }
    }

    let (mut command, pending) = own().confined("(version 1) (allow", "/bin/echo").unwrap();
    let child = command.arg("ran").stdout(Stdio::piped()).spawn().unwrap();
    let error = pending.start().unwrap_err();
    assert!(matches!(&error, LaunchError::Policy(_)), "{error:?}");
    assert!(matches!(
        MemcageError::from(error),
        MemcageError::InvalidSpec(_)
    ));
    let output = child.wait_with_output().unwrap();
    assert_eq!(text(&output.stdout), "");
    assert_eq!(output.status.code(), Some(125));

    // A helper that is killed is not mistaken for a command that started.
    let (mut command, pending) = own().confined(&policy, "/usr/bin/true").unwrap();
    let mut child = command.spawn().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    pending.start().unwrap_err();
}
