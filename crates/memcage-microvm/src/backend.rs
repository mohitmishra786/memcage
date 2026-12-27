//! Description of a virtual machine, and the programs that can run one.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use memcage_core::{MemcageError, NetworkMode, Result, SandboxSpec, SandboxTier};

/// Host memory that a machine needs in addition to the memory of its guest: the
/// hypervisor process, its device emulation, and its file-system cache.
///
/// The footprint of the hypervisor is compared with the limit of the guest plus
/// this allowance, so that a guest may use all the memory it was given.
pub const HOST_OVERHEAD_MB: u64 = 512;

/// Host directory or file that a guest can access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmMount {
    /// Location on the host.
    pub host_path: PathBuf,
    /// Location in the guest.
    pub guest_path: PathBuf,
    /// Whether the guest may change it.
    pub writable: bool,
}

/// Complete description of a command in a virtual machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmSpec {
    /// OCI image with the userland of the guest.
    pub image: String,
    /// Program to run in the guest. An entry point of the image comes first.
    pub command: String,
    /// Arguments passed to `command`.
    pub args: Vec<String>,
    /// Working directory in the guest.
    pub workdir: PathBuf,
    /// Shared directories and files.
    pub mounts: Vec<VmMount>,
    /// Environment variables set in the guest.
    pub env: Vec<(String, String)>,
    /// Network access of the guest.
    pub network: NetworkMode,
    /// Most memory the guest can ever use, in MiB.
    pub max_memory_mb: u64,
    /// Memory the guest starts with, in MiB. The full amount when unset.
    pub initial_memory_mb: Option<u64>,
    /// Number of virtual CPUs, or the default of the backend.
    pub cpus: Option<u8>,
}

impl VmSpec {
    /// Describes a machine that runs `spec` in `image`.
    ///
    /// Paths have the same location in the guest as on the host. The hard limit
    /// becomes the memory of the guest, and the guest has no network.
    ///
    /// # Errors
    ///
    /// Returns [`MemcageError::InvalidSpec`] when `spec` targets another tier.
    pub fn new(spec: &SandboxSpec, image: impl Into<String>) -> Result<Self> {
        if spec.tier != SandboxTier::MicroVm {
            return Err(MemcageError::InvalidSpec(
                "virtual machines require the MicroVm tier".to_owned(),
            ));
        }
        let mount = |path: &PathBuf, writable| VmMount {
            host_path: path.clone(),
            guest_path: path.clone(),
            writable,
        };
        let read_only = spec.read_only_paths.iter().map(|path| mount(path, false));
        let read_write = spec.read_write_paths.iter().map(|path| mount(path, true));
        Ok(Self {
            image: image.into(),
            command: spec.command.clone(),
            args: spec.args.clone(),
            workdir: spec.workdir.clone(),
            mounts: read_only.chain(read_write).collect(),
            env: Vec::new(),
            network: NetworkMode::Deny,
            max_memory_mb: spec.budget.hard_limit_mb,
            initial_memory_mb: None,
            cpus: None,
        })
    }
}

/// Program or library that can run virtual machines.
pub trait MicroVmBackend {
    /// Returns a command that runs `vm` in the foreground, and that ends with
    /// the exit status of the command in the guest.
    ///
    /// The machine must be a descendant of that command, so that terminating
    /// its process group also ends the machine.
    ///
    /// # Errors
    ///
    /// Returns an error when `vm` cannot be expressed for this backend.
    fn command(&self, vm: &VmSpec) -> Result<Command>;
}

/// Runs machines with the `msb` command of microsandbox.
///
/// `msb run` without `--detach` needs no daemon: the machine is a child of the
/// command and ends with it. Memory that the guest frees goes back to the host
/// through free-page reporting, which `libkrun` answers with `MADV_FREE`. That
/// is built into the runtime of `msb`, which has no option for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsbBackend {
    program: PathBuf,
}

impl MsbBackend {
    /// Uses the `msb` executable at `program`.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    /// Finds `msb`: `$MEMCAGE_MSB`, then `$PATH`, then the directories that
    /// its installer uses.
    ///
    /// # Errors
    ///
    /// Returns [`MemcageError::ExternalTool`] when there is no such program.
    pub fn locate() -> Result<Self> {
        Self::locate_with(|name| std::env::var_os(name))
    }

    fn locate_with(variable: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        if let Some(program) = variable("MEMCAGE_MSB") {
            // The command may start in another directory.
            let program = std::path::absolute(program)?;
            return if is_executable(&program) {
                Ok(Self { program })
            } else {
                Err(missing(&format!(
                    "MEMCAGE_MSB names {}, which is not an executable file",
                    program.display()
                )))
            };
        }
        let path = variable("PATH").unwrap_or_default();
        let home = variable("HOME").map(PathBuf::from);
        let installed = [".microsandbox/bin", ".local/bin"]
            .iter()
            .filter_map(|name| Some(home.as_ref()?.join(name)));
        std::env::split_paths(&path)
            .chain(installed)
            .map(|directory| directory.join("msb"))
            .find(|program| program.is_absolute() && is_executable(program))
            .map(Self::new)
            .ok_or_else(|| missing("not found; Tier 1 needs microsandbox to be installed"))
    }

    /// Location of the executable.
    #[must_use]
    pub fn program(&self) -> &Path {
        &self.program
    }
}

impl MicroVmBackend for MsbBackend {
    fn command(&self, vm: &VmSpec) -> Result<Command> {
        // The parser of `msb` would take such an image for an option.
        if vm.image.is_empty() || vm.image.starts_with('-') {
            return Err(invalid(format!("image name {:?}", vm.image)));
        }
        let initial = vm.initial_memory_mb.unwrap_or(vm.max_memory_mb);
        if initial == 0 || initial > vm.max_memory_mb || vm.max_memory_mb > u64::from(u32::MAX) {
            return Err(invalid(format!(
                "guest memory of {initial} to {} MiB",
                vm.max_memory_mb
            )));
        }
        let mut command = Command::new(&self.program);
        command.args(["run", "--quiet"]);
        command.args(["--memory", &format!("{initial}M")]);
        command.args(["--max-memory", &format!("{}M", vm.max_memory_mb)]);
        if let Some(cpus) = vm.cpus {
            command.args(["--cpus", &cpus.to_string()]);
        }
        command.args(["--net", network_profile(vm.network)?]);
        command.args(["--workdir", guest_path(&vm.workdir)?]);
        for mount in &vm.mounts {
            let access = if mount.writable { "rw" } else { "ro" };
            let option = if mount.host_path.is_file() {
                "--mount-file"
            } else {
                "--mount-dir"
            };
            command.args([
                option,
                &format!(
                    "{}:{}:{access}",
                    guest_path(&mount.host_path)?,
                    guest_path(&mount.guest_path)?
                ),
            ]);
        }
        for (name, value) in &vm.env {
            if name.is_empty() || name.contains('=') {
                return Err(invalid(format!("environment variable {name:?}")));
            }
            command.args(["--env", &format!("{name}={value}")]);
        }
        command.arg(&vm.image).arg("--").arg(&vm.command);
        command.args(&vm.args);
        Ok(command)
    }
}

/// A guest has its own loopback interface, which needs no permission, so only
/// unrestricted access gives it a network.
fn network_profile(network: NetworkMode) -> Result<&'static str> {
    match network {
        NetworkMode::Deny | NetworkMode::Localhost => Ok("none"),
        NetworkMode::Allow => Ok("all"),
        other => Err(invalid(format!("network mode {other}"))),
    }
}

/// Checks a path that becomes part of a `SOURCE:DEST:OPTIONS` argument, which
/// has no way to escape a colon.
fn guest_path(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|text| text.starts_with('/') && !text.contains([':', ',']))
        .ok_or_else(|| {
            invalid(format!(
                "path {}: must be absolute UTF-8 without colons and commas",
                path.display()
            ))
        })
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn invalid(what: String) -> MemcageError {
    MemcageError::InvalidSpec(what)
}

fn missing(reason: &str) -> MemcageError {
    MemcageError::ExternalTool {
        program: "msb".to_owned(),
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memcage_core::MemoryBudget;
    use std::fs;

    fn vm() -> VmSpec {
        let spec = SandboxSpec {
            tier: SandboxTier::MicroVm,
            command: "make".to_owned(),
            args: vec!["-j4".to_owned(), "--memory".to_owned()],
            workdir: "/work".into(),
            read_only_paths: vec!["/data".into()],
            read_write_paths: vec!["/work".into()],
            budget: MemoryBudget::with_hard_limit(2048, 60),
        };
        VmSpec::new(&spec, "alpine:3").unwrap()
    }

    fn arguments(vm: &VmSpec) -> Result<String> {
        let command = MsbBackend::new("/bin/msb").command(vm)?;
        let arguments: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        Ok(arguments.join(" "))
    }

    #[test]
    fn the_hard_limit_is_the_memory_of_the_guest() {
        assert_eq!(
            arguments(&vm()).unwrap(),
            "run --quiet --memory 2048M --max-memory 2048M --net none --workdir /work \
             --mount-dir /data:/data:ro --mount-dir /work:/work:rw \
             alpine:3 -- make -j4 --memory"
        );
    }

    #[test]
    fn optional_settings_are_passed_on() {
        let vm = VmSpec {
            initial_memory_mb: Some(512),
            cpus: Some(2),
            network: NetworkMode::Allow,
            env: vec![("A".to_owned(), "b c=d".to_owned())],
            mounts: Vec::new(),
            args: Vec::new(),
            ..vm()
        };
        assert_eq!(
            arguments(&vm).unwrap(),
            "run --quiet --memory 512M --max-memory 2048M --cpus 2 --net all \
             --workdir /work --env A=b c=d alpine:3 -- make"
        );
    }

    #[test]
    fn values_that_msb_would_misread_are_rejected() {
        let mount = |path: &str| VmMount {
            host_path: path.into(),
            guest_path: "/x".into(),
            writable: true,
        };
        let changes: [fn(&mut VmSpec); 7] = [
            |vm| vm.image = "--detach".to_owned(),
            |vm| vm.image = String::new(),
            |vm| vm.initial_memory_mb = Some(4096),
            |vm| vm.max_memory_mb = 0,
            |vm| vm.max_memory_mb = 1 << 40,
            |vm| vm.workdir = "relative".into(),
            |vm| vm.env = vec![("A=B".to_owned(), String::new())],
        ];
        for (index, change) in changes.iter().enumerate() {
            let mut vm = vm();
            change(&mut vm);
            assert!(arguments(&vm).is_err(), "{index}");
        }
        for path in ["/a:/etc", "/a,b", "a"] {
            let vm = VmSpec {
                mounts: vec![mount(path)],
                ..vm()
            };
            assert!(arguments(&vm).is_err(), "{path}");
        }
    }

    #[test]
    fn other_tiers_are_rejected() {
        let spec = SandboxSpec {
            tier: SandboxTier::NativeSeatbelt,
            command: "true".to_owned(),
            args: Vec::new(),
            workdir: "/".into(),
            read_only_paths: Vec::new(),
            read_write_paths: Vec::new(),
            budget: MemoryBudget::with_hard_limit(1, 0),
        };
        assert!(VmSpec::new(&spec, "alpine").is_err());
    }

    #[test]
    fn msb_is_found_in_order_of_preference() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        for name in ["path", "home/.microsandbox/bin", "own"] {
            fs::create_dir_all(root.join(name)).unwrap();
            let program = root.join(name).join("msb");
            fs::write(&program, "").unwrap();
            fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(root.join("own/plain"), "").unwrap();
        let locate = |variables: &[(&str, &str)]| {
            MsbBackend::locate_with(|name| {
                let (_, value) = variables.iter().find(|(key, _)| *key == name)?;
                Some(root.join(value).into())
            })
            .map(|backend| backend.program().strip_prefix(root).unwrap().to_owned())
        };
        let own = ("MEMCAGE_MSB", "own/msb");
        let (path, home) = (("PATH", "path"), ("HOME", "home"));
        assert_eq!(locate(&[own, path, home]).unwrap(), Path::new("own/msb"));
        assert_eq!(locate(&[path, home]).unwrap(), Path::new("path/msb"));
        let installed = Path::new("home/.microsandbox/bin/msb");
        assert_eq!(locate(&[("PATH", "own/none"), home]).unwrap(), installed);
        for missing in [&[][..], &[("MEMCAGE_MSB", "own/plain"), path]] {
            assert!(matches!(
                locate(missing),
                Err(MemcageError::ExternalTool { .. })
            ));
        }
    }

    #[test]
    fn a_relative_msb_does_not_depend_on_the_later_directory() {
        let locate = |path: &str| {
            MsbBackend::locate_with(|name| (name == "MEMCAGE_MSB").then(|| path.into()))
        };
        let error = locate("src/lib.rs").unwrap_err().to_string();
        let absolute = std::env::current_dir().unwrap().join("src/lib.rs");
        assert!(error.contains(absolute.to_str().unwrap()), "{error}");
    }
}
