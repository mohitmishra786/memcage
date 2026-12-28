//! Runs the `memcage` binary with private state and cache directories.

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use memcage_core::MemoryBudget;
use memcage_lease::process::{self, ProcessId};
use memcage_lease::process_group::{DEFAULT_GRACE, Lease};
use memcage_lease::state::LeaseState;
use memcage_lease::store::{LeaseRecord, LeaseStore, StateDir};
use memcage_seatbelt::launcher::Launcher;

const MEMCAGE: &str = env!("CARGO_BIN_EXE_memcage");

/// Home directory with a worktree, and everything `memcage` stores.
struct World {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl World {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        for name in ["home/work/sub", "home/.ssh", "home/bin", "tmp"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        fs::write(root.join("home/work/input"), "original").unwrap();
        fs::write(root.join("home/.ssh/id"), "secret").unwrap();
        fs::write(root.join("home/note"), "private").unwrap();
        Self {
            _directory: directory,
            root,
        }
    }

    fn home(&self, name: &str) -> PathBuf {
        self.root.join("home").join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.program(MEMCAGE);
        command.args(args);
        command
    }

    fn program(&self, path: &str) -> Command {
        let mut command = Command::new(path);
        command
            .current_dir(self.home("work"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("MEMCAGE_STATE_DIR", self.root.join("state"))
            .env("MEMCAGE_CACHE_DIR", self.root.join("cache"))
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn state(&self) -> StateDir {
        StateDir::open(self.root.join("state")).unwrap()
    }

    /// Starts a process tree and records it as a lease of a supervisor that is
    /// gone.
    fn orphan(&self) -> Lease {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 60 & wait"]);
        let mut lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
        lease.observe().unwrap();
        let own = process::current().unwrap();
        self.state()
            .store()
            .unwrap()
            .upsert(&LeaseRecord {
                handle: lease.handle().clone(),
                state: LeaseState::Active,
                budget: MemoryBudget::with_hard_limit(100, 60),
                boot_id: process::boot_id().unwrap(),
                owner: ProcessId {
                    started: own.started + 1,
                    ..own
                },
                members: lease.members(),
                command: "sleep 60".to_owned(),
                created_at: 0,
            })
            .unwrap();
        lease
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// Checks the exit status and returns the standard output.
fn expect(output: &Output, code: i32) -> String {
    let (out, err) = (stdout(output), stderr(output));
    assert_eq!(output.status.code(), Some(code), "{out}\n{err}");
    out
}

#[test]
fn defaults_are_saved_and_shown() {
    let world = World::new();
    let save = ["cap", "--profile", "8g", "--mem", "2g", "--idle-ttl", "5m"];
    let saved = expect(&world.run(&save), 0);
    assert!(saved.contains("hard limit            2.0 GiB"), "{saved}");
    let more = ["cap", "--save-defaults", "--cache-max-bytes", "3g"];
    expect(&world.run(&more), 0);
    let shown = expect(&world.run(&["cap"]), 0);
    for line in ["8.0 GiB", "2.0 GiB", "1.6 GiB", "5m00s", "3.0 GiB"] {
        assert!(shown.contains(line), "{line}: {shown}");
    }
    let output = world.run(&["cap", "--mem", "9g"]);
    expect(&output, 125);
    assert!(stderr(&output).contains("exceeds physical memory"));
    assert_eq!(expect(&world.run(&["cap"]), 0), shown);
}

#[test]
fn the_limits_of_a_lease_can_be_changed() {
    let world = World::new();
    let lease = world.orphan();
    let id = &lease.handle().lease_id;
    expect(&world.run(&["cap", "--lease", id, "--mem", "200m"]), 0);
    let budget = world.state().store().unwrap().budget(id).unwrap();
    assert_eq!(budget, Some(MemoryBudget::with_hard_limit(200, 60)));

    let output = world.run(&["cap", "--lease", "ffffffffffff", "--mem", "200m"]);
    expect(&output, 125);
    assert!(stderr(&output).contains("no lease with ID ffffffffffff"));
}

#[test]
fn leases_are_listed_and_killed() {
    let world = World::new();
    assert_eq!(expect(&world.run(&["ps"]), 0).lines().count(), 1);
    let (first, second) = (world.orphan(), world.orphan());
    let id = &first.handle().lease_id;
    let listing = expect(&world.run(&["ps"]), 0);
    let line = listing.lines().find(|line| line.starts_with(id)).unwrap();
    assert!(line.contains("orphaned") && line.ends_with("sleep 60"));

    // One wrong ID, and nothing is killed.
    expect(&world.run(&["kill", id, "ffffffffffff"]), 125);
    assert!(process::is_alive(first.leader()));
    let killed = expect(&world.run(&["kill", id]), 0);
    assert_eq!(killed, format!("terminated {id}\n"));
    assert!(!process::is_alive(first.leader()));
    assert!(process::is_alive(second.leader()));
    expect(&world.run(&["kill", "--all"]), 0);
    assert!(!process::is_alive(second.leader()));
    assert_eq!(expect(&world.run(&["ps"]), 0).lines().count(), 1);
}

#[test]
fn a_group_without_a_recorded_process_is_not_killed() {
    let world = World::new();
    let lease = world.orphan();
    let id = &lease.handle().lease_id;
    let mut store = world.state().store().unwrap();
    let mut record = store.get(id).unwrap().unwrap();
    for member in &mut record.members {
        member.started += 1;
    }
    // With a supervisor that is gone, and with one that is running.
    for owner in [record.owner, process::current().unwrap()] {
        record.owner = owner;
        store.upsert(&record).unwrap();
        let output = world.run(&["kill", id]);
        assert_eq!(expect(&output, 1), "");
        assert!(stderr(&output).contains("may belong to another program"));
        assert!(process::is_alive(lease.leader()));
        assert_eq!(store.get(id).unwrap().as_ref(), Some(&record));
    }
}

/// Uses the binary like an installed one, from a program with several threads.
#[test]
fn other_programs_can_launch_through_the_binary() {
    let world = World::new();
    let launcher = Launcher::program(MEMCAGE).arg("__launch");
    for start in [true, false] {
        let (mut command, pending) = launcher.unconfined("/bin/sh").unwrap();
        command
            .args(["-c", "echo x > started; echo out; exit 3"])
            .current_dir(world.home("work"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        let mut lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
        let mut stdout = lease.take_stdio().stdout.unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(lease.poll_leader().unwrap(), None);
        // The lease can be recorded here, before anything runs.
        assert!(!world.home("work/started").exists());
        let leader = lease.leader();
        if start {
            pending.start().unwrap();
        } else {
            // This also happens when the supervisor is killed.
            drop(pending);
        }
        let mut output = String::new();
        stdout.read_to_string(&mut output).unwrap();
        while lease.poll_leader().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(2));
        }
        // The command keeps the identity of the helper.
        assert_eq!(lease.leader(), leader);
        let code = lease.terminate().unwrap().code();
        assert_eq!(
            (code, &*output),
            if start {
                (Some(3), "out\n")
            } else {
                (Some(125), "")
            }
        );
        assert_eq!(world.home("work/started").exists(), start);
        let _ = fs::remove_file(world.home("work/started"));
    }
}

#[test]
fn the_helper_refuses_the_arguments_of_other_versions() {
    let world = World::new();
    for arguments in [
        ["__launch", "5", "", "/bin/echo"],
        ["__launch", "v9", "5", "6"],
    ] {
        let output = world.command(&arguments).arg("ran").output().unwrap();
        assert_eq!(expect(&output, 125), "");
    }
}

#[test]
fn garbage_is_collected_after_a_dry_run() {
    let world = World::new();
    let lease = world.orphan();
    let id = &lease.handle().lease_id;
    let scratch = world.root.join("state/scratch").join(id);
    let bundle = world.root.join("cache/app-bundles/old");
    for path in [&scratch, &bundle] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("file"), vec![1; 100_000]).unwrap();
    }

    let planned = expect(&world.run(&["gc", "--dry-run", "--max-bytes", "1k"]), 0);
    for expected in [
        format!("would terminate orphaned lease {id}"),
        format!("would delete scratch directory of lease {id}"),
        format!("would evict {}", bundle.display()),
    ] {
        assert!(planned.contains(&expected), "{expected}: {planned}");
    }
    assert!(process::is_alive(lease.leader()) && scratch.exists() && bundle.exists());

    let done = expect(&world.run(&["gc", "--max-bytes", "1k"]), 0);
    assert_eq!(done.lines().count(), planned.lines().count());
    assert!(!process::is_alive(lease.leader()) && !scratch.exists() && !bundle.exists());
    assert_eq!(
        expect(&world.run(&["gc"]), 0),
        "shared caches: 0 B of 10.0 GiB\n"
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn commands_are_not_run_without_supervision() {
    let world = World::new();
    for args in [
        &["run", "--", "touch", "file"][..],
        &["run", "--sandbox", "--image", "a", "--", "touch", "file"],
        &["cap", "--mem", "100m", "--", "touch", "file"],
    ] {
        let output = world.run(args);
        expect(&output, 125);
        assert!(stderr(&output).contains("not supported on this platform"));
    }
    assert!(!world.home("work/file").exists());
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::fs::File;
    use std::io::Read;
    use std::io::Write;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::Child;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Instant;

    fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_exit(child: &mut Child) -> i32 {
        let mut code = None;
        wait_until("the program does not end", || {
            code = child.try_wait().unwrap();
            code.is_some()
        });
        code.unwrap().code().unwrap_or(-1)
    }

    impl World {
        fn shell(&self, options: &[&str], script: &str) -> Output {
            let command = ["--", "/bin/sh", "-c", script];
            self.run(&[&["run"], options, &command].concat())
        }

        /// Waits for the only lease and returns its record.
        fn lease(&self) -> LeaseRecord {
            let store = self.state().store().unwrap();
            let mut found = None;
            wait_until("no lease appears", || {
                found = store.list().unwrap().pop();
                found.is_some()
            });
            found.unwrap()
        }

        fn wait_until_clean(&self) {
            let store = self.state().store().unwrap();
            wait_until("the lease does not end", || {
                store.list().unwrap().is_empty()
            });
        }

        /// Checks that nothing is left of a lease.
        fn assert_clean(&self) {
            assert_eq!(self.state().store().unwrap().list().unwrap(), []);
            let scratch = self.root.join("state/scratch");
            assert_eq!(fs::read_dir(scratch).map_or(0, Iterator::count), 0);
        }
    }

    /// Allocates the given number of MiB, then waits for a while.
    const ALLOCATE: &str = "my $x = 'x'; $x x= ($ARGV[0] << 20); sleep $ARGV[1]";

    #[test]
    fn a_command_can_change_its_workspace_and_little_else() {
        let world = World::new();
        assert_eq!(expect(&world.shell(&[], "echo hi > out; exit 7"), 7), "");
        let written = fs::read_to_string(world.home("work/out")).unwrap();
        assert_eq!(written, "hi\n");
        for script in ["cat ~/.ssh/id", "cat ~/note", "echo x > ~/new"] {
            for profile in ["workspace", "build", "gui-tier4"] {
                let output = world.shell(&["--profile", profile], script);
                assert!(!output.status.success(), "{script}");
                assert!(stderr(&output).contains("not permitted"), "{script}");
            }
        }
        let note = world.home("note");
        let allow = ["--allow-read", note.to_str().unwrap()];
        assert_eq!(expect(&world.shell(&allow, "cat ~/note"), 0), "private");
        world.assert_clean();
    }

    #[test]
    fn a_command_cannot_change_lease_records() {
        let world = World::new();
        let root = world.root.to_str().unwrap();
        let allow = ["--allow-write", root];
        let output = world.shell(&allow, "echo x >> ../../state/leases.db");
        assert!(stderr(&output).contains("not permitted"));
        expect(&world.shell(&allow, "echo x > ../../state/other"), 0);
    }

    #[test]
    fn network_access_follows_the_profile_and_the_option() {
        let world = World::new();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = format!("/usr/bin/nc -z -G 2 127.0.0.1 {port}");
        let connects = |options: &[&str]| world.shell(options, &script).status.success();
        assert!(!connects(&[]));
        assert!(connects(&["--profile", "build"]));
        assert!(!connects(&["--profile", "build", "--net", "deny"]));
        assert!(connects(&["--net", "localhost"]));
    }

    #[test]
    fn tools_use_the_shared_caches() {
        let world = World::new();
        let script = "echo x > \"$CARGO_TARGET_DIR/file\" && echo x > \"$UV_CACHE_DIR/file\" && \
            echo \"$PNPM_CONFIG_STORE_DIR $npm_config_store_dir $PNPM_STORE_DIR $SCCACHE_DIR\"";
        let printed = expect(&world.shell(&[], script), 0);
        let cache = world.root.join("cache");
        let path = |name: &str| cache.join(name).to_str().unwrap().to_owned();
        let expected = [path("pnpm"), path("pnpm"), path("pnpm"), path("sccache")];
        assert_eq!(printed.trim(), expected.join(" "));
        assert!(cache.join("uv/file").exists());
        let mut command = world.command(&["run", "--", "/usr/bin/printenv", "UV_CACHE_DIR"]);
        let output = command.env("UV_CACHE_DIR", "/own").output().unwrap();
        assert_eq!(expect(&output, 0), "/own\n");
    }

    #[test]
    fn commands_that_cannot_start_are_explained() {
        let world = World::new();
        for start in [&["run", "--"][..], &["cap", "--"]] {
            let output = world.run(&[start, &["no-such-program"]].concat());
            expect(&output, 127);
            assert!(stderr(&output).contains("no-such-program: command not found"));
        }
        let tool = world.home("bin/tool");
        fs::write(&tool, "#!/bin/sh\necho tool\n").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let output = world.run(&["run", "--", tool.to_str().unwrap()]);
        expect(&output, 126);
        assert!(stderr(&output).contains("--allow-read"));
        let directory = world.home("bin");
        let allow = directory.to_str().unwrap();
        let output = world.run(&["run", "--allow-read", allow, "--", tool.to_str().unwrap()]);
        assert_eq!(expect(&output, 0), "tool\n");

        fs::write(&tool, "#!/no/such/interpreter\n").unwrap();
        fs::write(world.home("bin/data"), "").unwrap();
        let data = world.home("bin/data");
        for (program, code) in [(&tool, 127), (&data, 126), (&directory, 126)] {
            for start in [&["run", "--allow-read", allow, "--"][..], &["cap", "--"]] {
                let output = world.run(&[start, &[program.to_str().unwrap()]].concat());
                expect(&output, code);
            }
        }
        world.assert_clean();
    }

    #[test]
    fn a_clone_protects_the_workspace() {
        let world = World::new();
        let script = "cat input; echo changed > input; echo x > new; pwd";
        let printed = expect(&world.shell(&["--clone"], script), 0);
        assert!(printed.starts_with("original") && printed.contains("/state/scratch/"));
        let input = fs::read_to_string(world.home("work/input")).unwrap();
        assert_eq!(input, "original");
        assert!(!world.home("work/new").exists());
        world.assert_clean();
    }

    #[test]
    fn credentials_are_not_cloned() {
        let world = World::new();
        for workspace in ["", ".ssh"] {
            let workspace = world.home(workspace);
            let options = ["--clone", "--workspace", workspace.to_str().unwrap()];
            let output = world.shell(&options, "cat id .ssh/id");
            assert_eq!(expect(&output, 125), "");
            assert!(stderr(&output).contains("would expose"));
        }
        world.assert_clean();
    }

    #[test]
    fn graphical_applications_get_private_directories() {
        let world = World::new();
        let script = "echo x > \"$MEMCAGE_PROFILE_DIR/a\" && echo x > \"$TMPDIR/b\" && \
            echo \"$TMPDIR\"";
        let printed = expect(&world.shell(&["--profile", "gui-tier4"], script), 0);
        assert!(printed.contains("/state/scratch/"), "{printed}");
        world.assert_clean();
    }

    #[test]
    fn the_hard_limit_ends_a_command() {
        let world = World::new();
        let perl = ["--", "/usr/bin/perl", "-e", ALLOCATE, "400", "60"];
        for start in [
            &["cap", "--mem", "100m"][..],
            &["run", "--mem", "100m"],
            &["run", "--mem", "100m", "--profile", "build"],
        ] {
            let output = world.run(&[start, &perl].concat());
            expect(&output, 143);
            let message = stderr(&output);
            assert!(message.contains("reached the hard limit of 100.0 MiB"));
        }
        world.assert_clean();
    }

    #[test]
    fn a_suspended_command_continues_with_a_higher_limit() {
        let world = World::new();
        let mut child = world
            .command(&["cap", "--mem", "100m", "--on-hard-limit", "stop", "--"])
            .args(["/usr/bin/perl", "-e", ALLOCATE, "200", "2"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let id = world.lease().handle.lease_id;
        // The message means that the limit was reached.
        let mut messages = child.stderr.take().unwrap();
        let mut text = String::new();
        while !text.contains("hard limit") {
            let mut buffer = [0; 256];
            let length = messages.read(&mut buffer).unwrap();
            assert!(length > 0, "{text}");
            text.push_str(&String::from_utf8_lossy(&buffer[..length]));
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(child.try_wait().unwrap(), None);
        expect(&world.run(&["cap", "--lease", &id, "--mem", "2g"]), 0);
        assert_eq!(wait_for_exit(&mut child), 0);
        world.assert_clean();
    }

    #[test]
    fn a_running_lease_is_listed_and_can_be_killed() {
        let world = World::new();
        let mut child = world
            .command(&["run", "--", "sleep", "60"])
            .spawn()
            .unwrap();
        let record = world.lease();
        let listing = expect(&world.run(&["ps"]), 0);
        let line = listing.lines().nth(1).unwrap();
        assert!(line.contains("active") && line.ends_with("sleep 60"));
        assert!(line.contains("MiB") || line.contains("KiB"), "{line}");
        expect(&world.run(&["kill", &record.handle.lease_id]), 0);
        assert_eq!(wait_for_exit(&mut child), 143);
        world.assert_clean();
    }

    #[test]
    fn terminating_the_supervisor_ends_the_command() {
        let world = World::new();
        let mut child = world
            .command(&[
                "run",
                "--",
                "/bin/sh",
                "-c",
                "trap '' TERM; sleep 60 & wait",
            ])
            .spawn()
            .unwrap();
        let mut record = world.lease();
        wait_until("the background process is not recorded", || {
            record = world.lease();
            record.members.len() >= 2
        });
        // SAFETY: `kill` has no memory-safety preconditions.
        unsafe { libc::kill(child.id().cast_signed(), libc::SIGTERM) };
        assert_eq!(wait_for_exit(&mut child), 143);
        for member in record.members {
            assert!(!process::is_alive(member));
        }
        world.assert_clean();
    }

    #[test]
    fn a_crashed_supervisor_leaves_work_for_the_next_command() {
        let world = World::new();
        let mut child = world
            .command(&["run", "--clone", "--", "sleep", "60"])
            .spawn()
            .unwrap();
        let record = world.lease();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(process::is_alive(record.members[0]));
        let output = world.shell(&[], "exit 0");
        expect(&output, 0);
        assert!(stderr(&output).contains(&record.handle.lease_id));
        assert!(!process::is_alive(record.members[0]));
        let collected = expect(&world.run(&["gc"]), 0);
        assert!(collected.contains("deleted scratch directory"));
        world.assert_clean();
    }

    /// Stand-in for `msb` that records its arguments and acts like a machine.
    fn fake_msb(world: &World) -> PathBuf {
        let program = world.root.join("msb");
        let log = world.root.join("msb.log");
        let script = format!(
            "#!/bin/sh\nfor a; do printf '%s\\n' \"$a\"; done > '{}'\n\
             while [ \"$1\" != -- ]; do shift; done\nshift\n\"$@\" & wait $!\n",
            log.display()
        );
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[test]
    fn virtual_machines_get_the_limits_and_directories() {
        let world = World::new();
        let program = fake_msb(&world);
        let run = |args: &[&str]| {
            let start = ["run", "--sandbox", "--image", "alpine:3"];
            let mut command = world.command(&[&start, args].concat());
            command.env("MEMCAGE_MSB", &program).output().unwrap()
        };
        let output = run(&["--mem", "300m", "--cpus", "2", "--", "sh", "-c", "exit 9"]);
        expect(&output, 9);
        let log = fs::read_to_string(world.root.join("msb.log")).unwrap();
        let work = world.home("work").display().to_string();
        let cache = world.root.join("cache").display().to_string();
        for expected in [
            "run\n--quiet\n--memory\n300M\n--max-memory\n300M\n--cpus\n2\n--net\nnone\n".to_owned(),
            format!("--workdir\n{work}\n--mount-dir\n{work}:{work}:rw\n"),
            format!("--mount-dir\n{cache}/uv:/var/cache/memcage/uv:rw\n"),
            "--env\nUV_CACHE_DIR=/var/cache/memcage/uv\n".to_owned(),
            "\nalpine:3\n--\nsh\n-c\nexit 9\n".to_owned(),
        ] {
            assert!(log.contains(&expected), "{expected}: {log}");
        }

        let output = run(&[
            "--workspace",
            world.home("").to_str().unwrap(),
            "--",
            "true",
        ]);
        expect(&output, 125);
        assert!(stderr(&output).contains("would expose"));
        // The caches are shared, too.
        let mut command = world.command(&["run", "--sandbox", "--image", "a", "--", "true"]);
        command.env("MEMCAGE_MSB", &program);
        command.env("MEMCAGE_CACHE_DIR", world.home(".ssh/cache"));
        let output = command.output().unwrap();
        expect(&output, 125);
        assert!(stderr(&output).contains("would expose"));
        let missing = world.run(&["run", "--sandbox", "--image", "a", "--", "true"]);
        expect(&missing, 125);
        assert!(stderr(&missing).contains("msb: not found"));
        world.assert_clean();
    }

    /// Runs `memcage` in a session of its own with a new terminal.
    struct Session {
        child: Child,
        terminal: File,
        output: Receiver<String>,
        screen: String,
    }

    /// Reads until the end in another thread, so that a test need not wait forever.
    fn read_in_background(mut file: File) -> Receiver<String> {
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            let mut buffer = [0; 256];
            while let Ok(length @ 1..) = file.read(&mut buffer) {
                let text = String::from_utf8_lossy(&buffer[..length]);
                if sender.send(text.into_owned()).is_err() {
                    break;
                }
            }
        });
        receiver
    }

    impl Session {
        fn start(mut command: Command) -> Self {
            let (mut main, mut other) = (-1, -1);
            // SAFETY: the pointers are valid, and null ones are allowed. The
            // descriptors are new, and the hook only makes system calls.
            unsafe {
                let null = std::ptr::null_mut();
                let status = libc::openpty(
                    &raw mut main,
                    &raw mut other,
                    null,
                    null.cast(),
                    null.cast(),
                );
                assert_eq!(status, 0);
                libc::fcntl(main, libc::F_SETFD, libc::FD_CLOEXEC);
                let other = OwnedFd::from_raw_fd(other);
                command.stdin(other.try_clone().unwrap());
                command.stdout(other.try_clone().unwrap()).stderr(other);
                command.pre_exec(|| {
                    libc::setsid();
                    if libc::ioctl(0, libc::TIOCSCTTY.into(), 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
                let terminal = File::from_raw_fd(main);
                Self {
                    child: command.spawn().unwrap(),
                    output: read_in_background(terminal.try_clone().unwrap()),
                    terminal,
                    screen: String::new(),
                }
            }
        }

        fn wait_for_text(&mut self, text: &str) {
            while !self.screen.contains(text) {
                match self.output.recv_timeout(Duration::from_secs(20)) {
                    Ok(new) => self.screen.push_str(&new),
                    Err(error) => panic!("no {text:?} in {:?}: {error}", self.screen),
                }
            }
        }

        fn press(&mut self, keys: &str) {
            self.terminal.write_all(keys.as_bytes()).unwrap();
        }
    }

    const CTRL_C: &str = "\u{3}";
    const CTRL_Z: &str = "\u{1a}";

    #[test]
    fn an_interactive_command_reads_from_the_terminal() {
        let world = World::new();
        let script = "echo ready; read line; echo \"got <$line>\"; exit 4";
        let command = world.command(&["run", "--", "/bin/sh", "-c", script]);
        let mut session = Session::start(command);
        session.wait_for_text("ready");
        session.press("hello\n");
        session.wait_for_text("got <hello>");
        assert_eq!(wait_for_exit(&mut session.child), 4);
    }

    #[test]
    fn ctrl_c_reaches_only_the_command() {
        let world = World::new();
        let script = "trap 'echo caught; exit 5' INT; echo ready; while :; do sleep 0.05; done";
        let command = world.command(&["run", "--", "/bin/sh", "-c", script]);
        let mut session = Session::start(command);
        session.wait_for_text("ready");
        session.press(CTRL_C);
        session.wait_for_text("caught");
        assert_eq!(wait_for_exit(&mut session.child), 5);
    }

    #[test]
    fn ctrl_z_suspends_and_fg_resumes() {
        let world = World::new();
        let script = "echo ready; read line; echo \"got <$line>\"; exit 6";
        let command = world.command(&["run", "--", "/bin/sh", "-c", script]);
        let mut session = Session::start(command);
        session.wait_for_text("ready");
        session.press(CTRL_Z);
        let pid = session.child.id().cast_signed();
        wait_until("memcage is not suspended", || {
            let mut status = 0;
            let flags = libc::WUNTRACED | libc::WNOHANG;
            // SAFETY: `status` is valid for writes.
            let changed = unsafe { libc::waitpid(pid, &raw mut status, flags) };
            changed == pid && libc::WIFSTOPPED(status)
        });
        // SAFETY: `kill` has no memory-safety preconditions.
        unsafe { libc::kill(-pid, libc::SIGCONT) };
        session.press("again\n");
        session.wait_for_text("got <again>");
        assert_eq!(wait_for_exit(&mut session.child), 6);
    }

    /// Shell script with job control. Runs `command` under supervision until it is
    /// suspended, and then `rest`.
    ///
    /// `command` should start programs in the background and `wait` for them. A
    /// shell that uses `vfork` cannot be suspended while it starts one in the
    /// foreground.
    fn job_control(world: &World, command: &str, rest: &str) -> Session {
        let script = format!("{MEMCAGE} cap -- /bin/sh -c '{command}'\n{rest}");
        let mut shell = world.program("/bin/bash");
        // Version 3.2, which macOS has, ignores suspended jobs unless it is
        // interactive.
        shell.args(["--norc", "--noprofile", "-i", "-c", &script]);
        Session::start(shell)
    }

    #[test]
    fn suspending_stops_the_whole_command() {
        let world = World::new();
        // The background process ignores Ctrl-Z.
        let command = "perl -e \"\\$| = 1; \\$SIG{TSTP} = q(IGNORE); print qq(\\$\\$ ready); \
            sleep 60\" & wait";
        let mut session = job_control(&world, command, "echo suspended; read line; kill -9 %1");
        session.wait_for_text(" ready");
        session.press(CTRL_Z);
        session.wait_for_text("suspended");
        let child = session.screen.split(" ready").next().unwrap().trim();
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", child])
            .output();
        let state = stdout(&output.unwrap());
        assert!(state.trim().starts_with('T'), "{state:?}");
        session.press("\n");
        wait_for_exit(&mut session.child);
        expect(&world.run(&["gc"]), 0);
    }

    #[test]
    fn a_command_gets_the_terminal_after_bg_and_fg() {
        let world = World::new();
        let command = "sleep 1 & echo ready; wait; read line; echo \"got <$line>\"; exit 6";
        let mut session = job_control(&world, command, "bg; fg; echo \"status $?\"");
        session.wait_for_text("ready");
        session.press(CTRL_Z);
        std::thread::sleep(Duration::from_millis(1500));
        session.press("again\n");
        session.wait_for_text("got <again>");
        session.wait_for_text("status 6");
        assert_eq!(wait_for_exit(&mut session.child), 0);
    }

    #[test]
    fn a_background_command_leaves_the_terminal_to_others() {
        let world = World::new();
        let other = "bg; /bin/sh -c 'echo other; read line; echo \"other got <$line>\"'";
        let mut session = job_control(&world, "sleep 0.5 & echo ready; wait", other);
        session.wait_for_text("ready");
        session.press(CTRL_Z);
        session.wait_for_text("other");
        world.wait_until_clean();
        std::thread::sleep(Duration::from_millis(200));
        session.press("hello\n");
        session.wait_for_text("other got <hello>");
        wait_for_exit(&mut session.child);
    }
}
