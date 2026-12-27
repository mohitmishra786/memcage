//! Seatbelt policy text generation.
//!
//! In a Seatbelt policy the last matching rule decides. Policies are therefore
//! written from general to specific: deny everything, grant what every program
//! needs, deny the home directory, grant the listed trees, and finally deny the
//! places that hold credentials, which no other rule can override.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use memcage_core::{MemcageError, NetworkMode, Result, SandboxProfile, SandboxSpec, SandboxTier};

use crate::paths::{redirect_private, resolve};

/// Directories below the home directory that hold credentials.
const SENSITIVE: [&str; 4] = [".ssh", ".aws", ".gnupg", "Library/Keychains"];

/// Trees that programs and toolchains are installed in. Readable, never
/// writable.
const SYSTEM_TREES: [&str; 13] = [
    "/usr",
    "/bin",
    "/sbin",
    "/opt",
    "/System",
    "/Library",
    "/Applications",
    "/private/etc",
    "/private/var/db/dyld",
    "/private/var/db/timezone",
    "/private/var/db/xcode_select_link",
    "/private/var/select",
    "/dev/fd",
];

/// Permissions without which common command-line programs fail to start.
const BASELINE: &str = r#"(version 1)
(deny default)
(allow process-exec)
(allow process-fork)
(allow process-info* (target same-sandbox))
(allow signal (target same-sandbox))
(allow sysctl-read)
(allow ipc-posix-sem)
(allow ipc-posix-shm-read-data (ipc-posix-name "apple.shm.notification_center"))
(allow file-read-metadata (literal "/var") (literal "/tmp") (literal "/etc") (literal "/private"))
(allow file-read* (literal "/"))
(allow file-read* file-write* file-ioctl
    (literal "/dev/null")
    (literal "/dev/zero")
    (literal "/dev/tty")
    (literal "/dev/dtracehelper")
    (literal "/dev/ptmx")
    (regex #"^/dev/ttys[0-9]+$"))
(allow file-read* (literal "/dev/random") (literal "/dev/urandom") (literal "/dev/autofs_nowait"))
(allow pseudo-tty)
(allow mach-lookup
    (global-name "com.apple.bsd.dirhelper")
    (global-name "com.apple.cfprefsd.agent")
    (global-name "com.apple.cfprefsd.daemon")
    (global-name "com.apple.logd")
    (global-name "com.apple.system.logger")
    (global-name "com.apple.system.notification_center")
    (global-name "com.apple.system.opendirectoryd.libinfo")
    (global-name "com.apple.system.opendirectoryd.membership"))
"#;

/// Additional permissions of the `build` profile: file-change notifications.
const BUILD: &str = r#"(allow mach-lookup (global-name "com.apple.FSEvents"))
"#;

/// Additional permissions of the `gui-tier4` profile: the window server, fonts,
/// the pasteboard, audio, and the GPU.
const GUI: &str = r#"(allow mach-register)
(allow ipc-posix-shm)
(allow user-preference-read)
(allow iokit-open)
(allow mach-lookup
    (global-name "com.apple.CARenderServer")
    (global-name "com.apple.CoreDisplay.master")
    (global-name "com.apple.CoreServices.coreservicesd")
    (global-name "com.apple.FontObjectsServer")
    (global-name "com.apple.audio.audiohald")
    (global-name "com.apple.coreservices.launchservicesd")
    (global-name "com.apple.distributed_notifications@Uv3")
    (global-name "com.apple.dock.server")
    (global-name "com.apple.fonts")
    (global-name "com.apple.inputmethodkit.launchagent")
    (global-name "com.apple.lsd.mapdb")
    (global-name "com.apple.lsd.modifydb")
    (global-name "com.apple.pasteboard.1")
    (global-name "com.apple.tccd")
    (global-name "com.apple.tsm.uiserver")
    (global-name "com.apple.window_proxies")
    (global-name "com.apple.windowserver.active")
    (global-name "com.apple.windowmanager.server"))
"#;

/// Traffic within this machine.
///
/// The only hosts that a policy can name are `*` and `localhost`, and as a local
/// address `localhost` stands for every address of the machine. The kernel
/// checks a TCP listener when it starts to listen, not when it accepts, so a
/// listener on `0.0.0.0` is reachable from the network. Rules on the remote
/// address do not help: they are ignored or prevent listening altogether.
/// Outgoing connections and datagrams in both directions are checked against
/// the remote address and stay on this machine.
const LOCALHOST: &str = r#"(allow network-bind (local ip "localhost:*"))
(allow network-inbound (local ip "localhost:*"))
(allow network-outbound (remote ip "localhost:*"))
"#;

/// Full network access, with name resolution and certificate checks.
const NETWORK: &str = r#"(allow network*)
(allow system-socket)
(allow file-read* (literal "/private/var/run/resolv.conf"))
(allow mach-lookup
    (global-name "com.apple.SystemConfiguration.DNSConfiguration")
    (global-name "com.apple.SystemConfiguration.configd")
    (global-name "com.apple.networkd")
    (global-name "com.apple.nsurlsessiond")
    (global-name "com.apple.ocspd")
    (global-name "com.apple.trustd")
    (global-name "com.apple.trustd.agent"))
"#;

/// Choices that apply to a whole policy, beyond the paths in a [`SandboxSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyOptions {
    /// Built-in set of permissions to start from.
    pub profile: SandboxProfile,
    /// Network access.
    pub network: NetworkMode,
    /// Home directory. Only the parts of it that the spec lists are accessible.
    pub home: Option<PathBuf>,
    /// Trees that stay inaccessible even when a listed tree contains them.
    pub denied_paths: Vec<PathBuf>,
}

impl PolicyOptions {
    /// Options of `profile` with its default network access and no home.
    #[must_use]
    pub const fn new(profile: SandboxProfile) -> Self {
        Self {
            profile,
            network: profile.default_network(),
            home: None,
            denied_paths: Vec::new(),
        }
    }

    /// Sets the home directory, resolves symlinks, and protects the
    /// directories in it that hold credentials.
    ///
    /// # Errors
    ///
    /// Returns an error when `home` cannot be resolved.
    pub fn with_home(mut self, home: &Path) -> Result<Self> {
        let home = resolve(home)?;
        for name in SENSITIVE {
            // A credential directory may be a symlink. Rules must name its
            // target, and `compile_with` adds the plain location.
            if let Ok(target) = home.join(name).canonicalize() {
                self.denied_paths.push(redirect_private(&target));
            }
        }
        self.home = Some(home);
        Ok(self)
    }

    /// Every tree that stays inaccessible whatever else is granted: the listed
    /// ones, and the directories in the home directory that hold credentials.
    #[must_use]
    pub fn always_denied(&self) -> BTreeSet<PathBuf> {
        let home = self.home.as_deref().map(redirect_private);
        let credentials = home
            .iter()
            .flat_map(|home| SENSITIVE.map(|name| home.join(name)));
        let listed = self.denied_paths.iter().map(|path| redirect_private(path));
        listed.chain(credentials).collect()
    }
}

/// Compiles `spec` with the `workspace` profile and no network access.
///
/// # Errors
///
/// See [`compile_with`].
pub fn compile(spec: &SandboxSpec) -> Result<String> {
    compile_with(spec, &PolicyOptions::new(SandboxProfile::Workspace))
}

/// Compiles `spec` to a deny-by-default Seatbelt policy.
///
/// The paths listed in `spec` are granted on top of the profile. When two of
/// them are nested, the inner one decides. Seatbelt matches resolved paths, so
/// callers should pass paths through [`resolve`] first; only `/var`, `/tmp`,
/// and `/etc` are redirected here.
///
/// # Errors
///
/// Returns [`MemcageError::InvalidSpec`] when `spec` targets another tier,
/// grants a protected path, or contains a path that is relative, not UTF-8, or
/// has `..` components or control characters.
pub fn compile_with(spec: &SandboxSpec, options: &PolicyOptions) -> Result<String> {
    if spec.tier != SandboxTier::NativeSeatbelt {
        return Err(MemcageError::InvalidSpec(
            "Seatbelt policies require the NativeSeatbelt tier".to_owned(),
        ));
    }

    let mut policy = String::from(BASELINE);
    for tree in SYSTEM_TREES {
        allow_read(&mut policy, Path::new(tree))?;
    }
    match options.profile {
        SandboxProfile::Workspace => {}
        SandboxProfile::Build => policy.push_str(BUILD),
        SandboxProfile::GuiTier4 => policy.push_str(GUI),
        other => {
            return Err(MemcageError::InvalidSpec(format!(
                "profile {other} has no Seatbelt policy"
            )));
        }
    }
    match options.network {
        NetworkMode::Deny => {}
        NetworkMode::Localhost => policy.push_str(LOCALHOST),
        NetworkMode::Allow => policy.push_str(NETWORK),
        other => {
            return Err(MemcageError::InvalidSpec(format!(
                "network mode {other} has no Seatbelt policy"
            )));
        }
    }

    let denied = options.always_denied();
    if let Some(home) = &options.home {
        deny(&mut policy, &redirect_private(home))?;
    }

    let mut grants = granted_paths(spec, options.profile);
    // The inner path of a nested pair has more components, so it comes later.
    grants.sort_by_key(|(path, writable)| (path.components().count(), *writable));
    for (path, writable) in &grants {
        if let Some(secret) = denied.iter().find(|secret| path.starts_with(secret)) {
            return Err(MemcageError::InvalidSpec(format!(
                "path {} is inside {}, which is always denied",
                path.display(),
                secret.display()
            )));
        }
        allow_read(&mut policy, path)?;
        let rule = if *writable { "allow" } else { "deny" };
        push_rule(&mut policy, rule, "file-write*", "subpath", path)?;
    }
    // Resolving a path reads the attributes of every directory above it.
    let ancestors: BTreeSet<_> = grants
        .iter()
        .flat_map(|(path, _)| path.ancestors().skip(1))
        .collect();
    for ancestor in ancestors {
        push_rule(
            &mut policy,
            "allow",
            "file-read-metadata",
            "literal",
            ancestor,
        )?;
    }
    for path in &denied {
        deny(&mut policy, path)?;
    }
    Ok(policy)
}

fn granted_paths(spec: &SandboxSpec, profile: SandboxProfile) -> Vec<(PathBuf, bool)> {
    let read_only = spec.read_only_paths.iter().map(|path| (path, false));
    let read_write = spec.read_write_paths.iter().map(|path| (path, true));
    let mut grants: Vec<_> = read_only
        .chain(read_write)
        .map(|(path, writable)| (redirect_private(path), writable))
        .collect();
    // Graphical applications get a private directory from the caller instead,
    // because other programs leave files and sockets in the shared one.
    if profile != SandboxProfile::GuiTier4 {
        grants.push(("/private/tmp".into(), true));
    }
    grants
}

fn allow_read(policy: &mut String, tree: &Path) -> Result<()> {
    push_rule(
        policy,
        "allow",
        "file-read* file-map-executable",
        "subpath",
        tree,
    )
}

fn deny(policy: &mut String, tree: &Path) -> Result<()> {
    push_rule(
        policy,
        "deny",
        "file-read* file-write* file-map-executable",
        "subpath",
        tree,
    )
}

fn push_rule(
    policy: &mut String,
    action: &str,
    operations: &str,
    filter: &str,
    path: &Path,
) -> Result<()> {
    let path = quote(path)?;
    policy.push_str(&format!("({action} {operations} ({filter} {path}))\n"));
    Ok(())
}

/// Renders `path` as a policy string literal, escaping quotes and backslashes.
fn quote(path: &Path) -> Result<String> {
    let invalid =
        |reason: &str| MemcageError::InvalidSpec(format!("path {}: {reason}", path.display()));

    if !path.has_root() {
        return Err(invalid("must be absolute"));
    }
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(invalid("must not contain `..`"));
    }
    let text = path.to_str().ok_or_else(|| invalid("must be UTF-8"))?;
    if text.chars().any(char::is_control) {
        return Err(invalid("must not contain control characters"));
    }
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use memcage_core::MemoryBudget;

    fn spec(read_only: &[&str], read_write: &[&str]) -> SandboxSpec {
        SandboxSpec {
            tier: SandboxTier::NativeSeatbelt,
            command: "/usr/bin/true".to_owned(),
            args: Vec::new(),
            workdir: "/work".into(),
            read_only_paths: read_only.iter().map(Into::into).collect(),
            read_write_paths: read_write.iter().map(Into::into).collect(),
            budget: MemoryBudget {
                soft_limit_mb: 512,
                hard_limit_mb: 1024,
                idle_ttl_secs: 60,
            },
        }
    }

    fn at_home(profile: SandboxProfile) -> PolicyOptions {
        PolicyOptions {
            home: Some("/Users/me".into()),
            ..PolicyOptions::new(profile)
        }
    }

    /// Decides a file operation like the kernel: the last matching rule wins.
    fn allows(policy: &str, operation: &str, path: &str) -> bool {
        let mut allowed = false;
        for line in policy.lines() {
            let Some((head, rest)) = line.split_once(" (subpath \"") else {
                continue;
            };
            let tree = rest.strip_suffix("\"))").unwrap();
            let mut words = head.trim_start_matches('(').split(' ');
            let action = words.next().unwrap();
            if words.any(|word| word == operation) && Path::new(path).starts_with(tree) {
                allowed = action == "allow";
            }
        }
        allowed
    }

    fn reads(policy: &str, path: &str) -> bool {
        allows(policy, "file-read*", path)
    }

    fn writes(policy: &str, path: &str) -> bool {
        allows(policy, "file-write*", path)
    }

    #[test]
    fn starts_by_denying_everything() {
        let policy = compile(&spec(&[], &[])).unwrap();
        assert!(policy.starts_with("(version 1)\n(deny default)\n"));
        assert!(!policy.contains("(allow default)"));
        assert!(!reads(&policy, "/work") && !writes(&policy, "/work"));
    }

    #[test]
    fn grants_listed_paths_and_system_reads() {
        let policy = compile(&spec(&["/data"], &["/work"])).unwrap();
        assert!(reads(&policy, "/data/a") && !writes(&policy, "/data/a"));
        assert!(reads(&policy, "/work/a") && writes(&policy, "/work/a"));
        assert!(reads(&policy, "/usr/lib/a") && !writes(&policy, "/usr/lib/a"));
        assert!(writes(&policy, "/private/tmp/a"));
        assert!(!reads(&policy, "/workshop"));
    }

    #[test]
    fn denies_the_home_directory_except_listed_parts() {
        for &profile in SandboxProfile::ALL {
            let spec = spec(&["/Users/me/.toolchain"], &["/Users/me/src/app"]);
            let policy = compile_with(&spec, &at_home(profile)).unwrap();
            assert!(!reads(&policy, "/Users/me/notes.txt"));
            assert!(!writes(&policy, "/Users/me/notes.txt"));
            assert!(reads(&policy, "/Users/me/.toolchain/bin"));
            assert!(!writes(&policy, "/Users/me/.toolchain/bin"));
            assert!(writes(&policy, "/Users/me/src/app/main.rs"));
            // Needed to resolve the path of the working directory.
            assert!(policy.contains("(allow file-read-metadata (literal \"/Users/me/src\"))"));
        }
    }

    #[test]
    fn credentials_stay_denied_when_a_parent_is_granted() {
        let options = PolicyOptions {
            denied_paths: vec!["/Users/me/dotfiles/keys".into()],
            ..at_home(SandboxProfile::Build)
        };
        let policy = compile_with(&spec(&["/"], &["/Users/me"]), &options).unwrap();
        assert!(writes(&policy, "/Users/me/notes.txt"));
        for secret in [
            ".ssh/id_ed25519",
            ".aws/credentials",
            ".gnupg/secring.gpg",
            "Library/Keychains/login.keychain-db",
            "dotfiles/keys/id",
        ] {
            let path = format!("/Users/me/{secret}");
            assert!(!reads(&policy, &path) && !writes(&policy, &path), "{path}");
        }
    }

    #[test]
    fn granting_a_credential_directory_is_an_error() {
        for path in ["/Users/me/.ssh", "/Users/me/.aws/cli"] {
            for spec in [spec(&[path], &[]), spec(&[], &[path])] {
                let result = compile_with(&spec, &at_home(SandboxProfile::Workspace));
                assert!(
                    matches!(result, Err(MemcageError::InvalidSpec(_))),
                    "{path}"
                );
            }
        }
    }

    #[test]
    fn the_inner_path_of_a_nested_pair_decides() {
        let spec = spec(&["/work/vendor"], &["/work/vendor/patches", "/work"]);
        let policy = compile(&spec).unwrap();
        assert!(writes(&policy, "/work/a"));
        assert!(reads(&policy, "/work/vendor/a") && !writes(&policy, "/work/vendor/a"));
        assert!(writes(&policy, "/work/vendor/patches/a"));
    }

    #[test]
    fn redirected_directories_are_rewritten() {
        let policy = compile(&spec(&["/etc/ssl"], &["/var/folders/x", "/tmp/y"])).unwrap();
        for path in [
            "/private/etc/ssl",
            "/private/var/folders/x",
            "/private/tmp/y",
        ] {
            assert!(policy.contains(&format!("(subpath \"{path}\")")), "{path}");
        }
        assert!(!policy.contains("(subpath \"/var"));
    }

    #[test]
    fn network_modes() {
        let policy = |profile, network| {
            let options = PolicyOptions {
                network,
                ..PolicyOptions::new(profile)
            };
            compile_with(&spec(&[], &[]), &options).unwrap()
        };
        for &profile in SandboxProfile::ALL {
            assert!(!policy(profile, NetworkMode::Deny).contains("network"));
            let localhost = policy(profile, NetworkMode::Localhost);
            assert!(localhost.contains("network-outbound (remote ip \"localhost:*\")"));
            assert!(!localhost.contains("(allow network*)"));
            assert!(policy(profile, NetworkMode::Allow).contains("(allow network*)"));
        }
    }

    #[test]
    fn graphical_applications_do_not_share_the_temporary_directory() {
        let options = PolicyOptions::new(SandboxProfile::GuiTier4);
        let policy = compile_with(&spec(&[], &["/state/tmp"]), &options).unwrap();
        assert!(!reads(&policy, "/private/tmp/a"));
        assert!(writes(&policy, "/state/tmp/a"));
        assert!(policy.contains("com.apple.windowserver.active"));
    }

    #[test]
    fn a_symlinked_credential_directory_is_denied_at_its_target() {
        let directory = tempfile::tempdir().unwrap();
        let home = resolve(directory.path()).unwrap();
        std::fs::create_dir_all(home.join("dotfiles/ssh")).unwrap();
        std::os::unix::fs::symlink("dotfiles/ssh", home.join(".ssh")).unwrap();
        let options = PolicyOptions::new(SandboxProfile::Workspace)
            .with_home(directory.path())
            .unwrap();
        let grant = home.to_str().unwrap();
        let policy = compile_with(&spec(&[], &[grant]), &options).unwrap();
        assert!(writes(&policy, &format!("{grant}/dotfiles/a")));
        assert!(!reads(&policy, &format!("{grant}/dotfiles/ssh/id")));
    }

    #[test]
    fn escapes_paths_that_try_to_break_out() {
        let policy = compile(&spec(&[r#"/a"))(allow default)\"#], &[])).unwrap();
        assert!(policy.contains(r#"(subpath "/a\"))(allow default)\\"))"#));
    }

    #[test]
    fn rejects_relative_parent_and_control_character_paths() {
        for bad in ["work", "/a\nb", "/a/../b"] {
            assert!(matches!(
                compile(&spec(&[], &[bad])),
                Err(MemcageError::InvalidSpec(_))
            ));
        }
    }

    #[test]
    fn rejects_other_tiers() {
        let mut spec = spec(&[], &[]);
        spec.tier = SandboxTier::MicroVm;
        assert!(matches!(compile(&spec), Err(MemcageError::InvalidSpec(_))));
    }

    #[test]
    fn parentheses_are_balanced() {
        for &profile in SandboxProfile::ALL {
            for &network in NetworkMode::ALL {
                let options = PolicyOptions {
                    network,
                    ..at_home(profile)
                };
                let policy = compile_with(&spec(&["/data"], &["/work"]), &options).unwrap();
                let count = |wanted| policy.chars().filter(|&c| c == wanted).count();
                assert_eq!(count('('), count(')'));
            }
        }
    }
}
