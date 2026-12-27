//! Checks that the macOS kernel enforces compiled policies.
#![cfg(target_os = "macos")]

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use memcage_core::{MemoryBudget, NetworkMode, SandboxProfile, SandboxSpec, SandboxTier};
use memcage_seatbelt::ffi::confine_on_exec;
use memcage_seatbelt::paths::resolve;
use memcage_seatbelt::policy::{PolicyOptions, compile_with};

/// A home directory with a credential, a private note, and a worktree.
struct Home {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = resolve(directory.path()).unwrap();
        for name in [".ssh", "work", "tools"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::write(root.join(".ssh/id"), "secret").unwrap();
        fs::write(root.join("note"), "private").unwrap();
        fs::write(root.join("work/input"), "public").unwrap();
        fs::write(root.join("tools/tool"), "tool").unwrap();
        Self {
            _directory: directory,
            root,
        }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).to_str().unwrap().to_owned()
    }

    fn options(&self, profile: SandboxProfile) -> PolicyOptions {
        PolicyOptions::new(profile).with_home(&self.root).unwrap()
    }

    fn run(&self, options: &PolicyOptions, writable: &Path, command: &[&str]) -> Output {
        let spec = SandboxSpec {
            tier: SandboxTier::NativeSeatbelt,
            command: command[0].to_owned(),
            args: Vec::new(),
            workdir: self.root.join("work"),
            read_only_paths: vec![self.root.join("tools")],
            read_write_paths: vec![writable.to_owned()],
            budget: MemoryBudget::with_hard_limit(1024, 60),
        };
        let policy = compile_with(&spec, options).unwrap();
        let mut child = Command::new(command[0]);
        child.args(&command[1..]).current_dir(&spec.workdir);
        // The test harness has several threads. macOS makes its allocator and
        // loader usable in a forked child, which is enough for a test.
        // SAFETY: see above.
        unsafe { confine_on_exec(&mut child, &policy) }.unwrap();
        child.output().unwrap()
    }

    fn succeeds(&self, profile: SandboxProfile, command: &[&str]) -> bool {
        let output = self.run(&self.options(profile), &self.root.join("work"), command);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() || stderr.contains("not permitted"),
            "{command:?} failed for another reason: {:?} {stderr}",
            output.status,
        );
        output.status.success()
    }
}

#[test]
fn the_worktree_is_writable_in_every_profile() {
    for &profile in SandboxProfile::ALL {
        let home = Home::new();
        let output = home.path("work/output");
        assert!(home.succeeds(profile, &["/bin/cp", &home.path("work/input"), &output]));
        assert_eq!(fs::read_to_string(output).unwrap(), "public");
    }
}

#[test]
fn the_rest_of_the_home_directory_is_denied_in_every_profile() {
    let home = Home::new();
    for &profile in SandboxProfile::ALL {
        for name in [".ssh/id", "note"] {
            assert!(!home.succeeds(profile, &["/bin/cat", &home.path(name)]));
        }
        for name in [".ssh/new", "new"] {
            assert!(!home.succeeds(profile, &["/usr/bin/touch", &home.path(name)]));
            assert!(!home.root.join(name).exists());
        }
        assert!(!home.succeeds(profile, &["/bin/ls", &home.path("")]));
    }
}

#[test]
fn read_only_paths_cannot_be_written() {
    let home = Home::new();
    let tool = home.path("tools/tool");
    assert!(home.succeeds(SandboxProfile::Workspace, &["/bin/cat", &tool]));
    assert!(!home.succeeds(SandboxProfile::Workspace, &["/bin/rm", &tool]));
    assert!(Path::new(&tool).exists());
}

#[test]
fn credentials_stay_denied_when_the_whole_home_is_writable() {
    let home = Home::new();
    let options = home.options(SandboxProfile::Workspace);
    let run = |command: &[&str]| home.run(&options, &home.root, command).status.success();
    assert!(run(&["/bin/cat", &home.path("note")]));
    assert!(!run(&["/bin/cat", &home.path(".ssh/id")]));
    // Neither a symlink nor a rename gets around the rule.
    assert!(run(&[
        "/bin/ln",
        "-s",
        &home.path(".ssh/id"),
        &home.path("link")
    ]));
    assert!(!run(&["/bin/cat", &home.path("link")]));
    assert!(!run(&["/bin/mv", &home.path(".ssh"), &home.path("moved")]));
}

#[test]
fn children_inherit_the_policy() {
    let home = Home::new();
    let script = format!("/bin/sh -c '/bin/cat {}'", home.path("note"));
    assert!(!home.succeeds(SandboxProfile::Build, &["/bin/sh", "-c", &script]));
    let script = "/bin/sh -c 'echo ok > nested' && test \"$(pwd -P)\" = \"$PWD\"";
    assert!(home.succeeds(SandboxProfile::Build, &["/bin/sh", "-c", script]));
    assert_eq!(
        fs::read_to_string(home.path("work/nested")).unwrap(),
        "ok\n"
    );
}

#[test]
fn the_shared_temporary_directory_follows_the_profile() {
    let home = Home::new();
    let file = tempfile::Builder::new().tempfile_in("/tmp").unwrap();
    // Written with its symlinked name, which the policy has to redirect.
    let path = file.path().to_str().unwrap();
    assert!(path.starts_with("/tmp/"));
    assert!(home.succeeds(SandboxProfile::Workspace, &["/usr/bin/touch", path]));
    assert!(!home.succeeds(SandboxProfile::GuiTier4, &["/bin/cat", path]));
}

#[test]
fn network_modes_are_enforced() {
    let home = Home::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let connects = |network, host: &str| {
        let options = PolicyOptions {
            network,
            ..home.options(SandboxProfile::Build)
        };
        let command = ["/usr/bin/nc", "-z", "-G", "2", host, &port];
        home.run(&options, &home.root.join("work"), &command).status
    };
    assert!(!connects(NetworkMode::Deny, "127.0.0.1").success());
    assert!(connects(NetworkMode::Localhost, "127.0.0.1").success());
    assert!(connects(NetworkMode::Allow, "127.0.0.1").success());

    // A datagram needs no answer, so the exit status shows only the policy.
    let sends = |network| {
        let options = PolicyOptions {
            network,
            ..home.options(SandboxProfile::Build)
        };
        let script = "use IO::Socket::INET; my $s = IO::Socket::INET->new(Proto => 'udp', \
            PeerAddr => '192.0.2.1', PeerPort => 9) or die \"connect: $!\"; \
            defined $s->send('x') or $!{EHOSTUNREACH} or $!{ENETUNREACH} or die \"send: $!\"";
        let command = ["/usr/bin/perl", "-e", script];
        home.run(&options, &home.root.join("work"), &command).status
    };
    assert!(!sends(NetworkMode::Localhost).success());
    assert!(sends(NetworkMode::Allow).success());
}

#[test]
fn servers_can_listen_only_when_allowed() {
    let home = Home::new();
    let listens = |network, address: &str| {
        let options = PolicyOptions {
            network,
            ..home.options(SandboxProfile::Build)
        };
        let script = "use IO::Socket::INET; IO::Socket::INET->new(Listen => 1, \
            LocalAddr => $ARGV[0]) or die \"listen: $!\"";
        let command = ["/usr/bin/perl", "-e", script, address];
        home.run(&options, &home.root.join("work"), &command)
            .status
            .success()
    };
    for address in ["127.0.0.1", "0.0.0.0"] {
        assert!(!listens(NetworkMode::Deny, address), "{address}");
        assert!(listens(NetworkMode::Allow, address), "{address}");
    }
    assert!(listens(NetworkMode::Localhost, "127.0.0.1"));
    // A documented gap: Seatbelt has no rule that permits the line above and
    // forbids this one. If this ever fails, the documentation can be relaxed.
    assert!(listens(NetworkMode::Localhost, "0.0.0.0"));
}

#[test]
fn a_malformed_policy_stops_the_command() {
    let mut child = Command::new("/usr/bin/true");
    // SAFETY: see `Home::run`.
    unsafe { confine_on_exec(&mut child, "(version 1) (allow") }.unwrap();
    assert!(child.output().is_err());
}
