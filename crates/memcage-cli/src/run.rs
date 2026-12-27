//! `memcage run` and `memcage cap`.

use std::path::{Path, PathBuf};
use std::process::Command;

use memcage_cache::mount::{CacheLease, CacheMount, CacheRoot};
use memcage_core::{MemcageError, NetworkMode, Result, SandboxProfile, SandboxSpec, SandboxTier};
use memcage_lease::process_group::new_lease_id;
use memcage_lease::store::{LeaseStore, Scratch, SqliteStore, StateDir};
use memcage_microvm::backend::{HOST_OVERHEAD_MB, MicroVmBackend, MsbBackend, VmMount, VmSpec};
use memcage_microvm::workspace::{CloneMethod, clone_workspace};
use memcage_seatbelt::paths::{redirect_private, resolve};
use memcage_seatbelt::policy::{PolicyOptions, compile_with};

use crate::args::{CapArgs, RunArgs};
use crate::limits::{self, Limits};
use crate::units::{format_age, format_bytes, format_mb};
use crate::{EXIT_NOT_EXECUTABLE, EXIT_NOT_FOUND, job, print};

/// Where the shared caches appear in a virtual machine.
const GUEST_CACHES: &str = "/var/cache/memcage";

/// Runs a command in a sandbox.
pub fn run(args: RunArgs) -> Result<u8> {
    let (state, mut store) = job::prepare()?;
    let mut limits = limits::resolve(&args.limits, &args.actions, None, &store)?;
    let place = Place::find(args.workspace.as_deref())?;
    let lease_id = new_lease_id()?;
    let scratch = state.create_scratch(&lease_id)?;
    let caches = CacheRoot::open(&CacheRoot::default_path()?)?;
    let guest_root = args.vm.sandbox.then_some(Path::new(GUEST_CACHES));
    // Held until the command has ended, which keeps a sweep away from it.
    let caches = caches.acquire(&place.workspace, guest_root)?;
    let place = if args.clone {
        // The copies would be outside the directories that are always denied.
        refuse_credentials("cloning", [place.workspace.as_path()])?;
        place.cloned_to(&scratch)?
    } else {
        place
    };

    let tier = if args.vm.sandbox {
        SandboxTier::MicroVm
    } else {
        SandboxTier::NativeSeatbelt
    };
    let resolved = |paths: &[PathBuf]| -> Result<Vec<PathBuf>> {
        paths
            .iter()
            .map(|path| resolve(&std::path::absolute(path)?))
            .collect()
    };
    let mut spec = SandboxSpec {
        tier,
        command: args.command[0].clone(),
        args: args.command[1..].to_vec(),
        workdir: place.workdir,
        read_only_paths: resolved(&args.allow_read)?,
        read_write_paths: resolved(&args.allow_write)?,
        budget: limits.budget,
    };
    spec.read_write_paths.push(place.workspace);

    let (command, policy) = if args.vm.sandbox {
        limits.budget.hard_limit_mb += HOST_OVERHEAD_MB;
        limits.budget.soft_limit_mb += HOST_OVERHEAD_MB;
        limits.budget.validate(limits.machine)?;
        (virtual_machine(&args, &spec, &caches)?, None)
    } else {
        match native(&args, &mut spec, &state, &scratch, &caches)? {
            Ok((command, policy)) => (command, Some(policy)),
            Err(refusal) => return Ok(refusal.report()),
        }
    };
    let policy = policy.as_deref();
    job::supervise(
        &mut store,
        lease_id,
        &command,
        policy,
        &args.command,
        &limits,
    )
}

/// Runs a command with limits only, changes a lease, or saves defaults.
pub fn cap(args: CapArgs) -> Result<u8> {
    if let Some(lease_id) = &args.lease {
        let mut store = open_store()?;
        let budget = store
            .budget(lease_id)?
            .ok_or_else(|| MemcageError::LeaseNotFound(lease_id.clone()))?;
        let budget = limits::change(budget, &args.limits)?;
        store.set_budget(lease_id, &budget)?;
        return Ok(0);
    }
    if args.command.is_empty() {
        let mut store = open_store()?;
        let limits = limits::save_defaults(
            &args.limits,
            &args.actions,
            args.profile,
            args.cache_max_bytes,
            &mut store,
        )?;
        print(&describe_defaults(&limits, &store)?)?;
        return Ok(0);
    }
    let (_, mut store) = job::prepare()?;
    let limits = limits::resolve(&args.limits, &args.actions, args.profile, &store)?;
    let name = &args.command[0];
    let program = match find_program(name, &std::env::current_dir()?) {
        Ok(program) => program,
        Err(refusal) => return Ok(refusal.report()),
    };
    let mut command = Command::new(program);
    command.args(&args.command[1..]);
    job::supervise(
        &mut store,
        new_lease_id()?,
        &command,
        None,
        &args.command,
        &limits,
    )
}

fn open_store() -> Result<SqliteStore> {
    StateDir::open(StateDir::default_path()?)?.store()
}

fn describe_defaults(limits: &Limits, store: &SqliteStore) -> Result<String> {
    let budget = limits.budget;
    let idle = match budget.idle_ttl_secs {
        0 => "never".to_owned(),
        seconds => format_age(seconds),
    };
    let cache = limits::saved_cache_cap(store)?.unwrap_or(memcage_cache::lru::DEFAULT_CAP_BYTES);
    Ok(format!(
        "machine memory        {}\n\
         hard limit            {}\n\
         soft limit            {}\n\
         idle TTL              {idle}\n\
         grace period          {} ms\n\
         on hard limit         {}\n\
         on critical pressure  {}\n\
         shared caches         {}\n",
        format_mb(limits.machine.total_mb()),
        format_mb(budget.hard_limit_mb),
        format_mb(budget.soft_limit_mb),
        limits.grace.as_millis(),
        limits.engine.on_hard_limit,
        limits.engine.on_critical_pressure,
        format_bytes(cache),
    ))
}

/// Directory tree a command works on, and the directory it starts in.
struct Place {
    workspace: PathBuf,
    workdir: PathBuf,
}

impl Place {
    fn find(workspace: Option<&Path>) -> Result<Self> {
        let current = std::env::current_dir()?.canonicalize()?;
        let workspace = match workspace {
            Some(workspace) => workspace.canonicalize().map_err(|error| {
                MemcageError::InvalidSpec(format!("workspace {}: {error}", workspace.display()))
            })?,
            None => current.clone(),
        };
        if !workspace.is_dir() {
            return Err(MemcageError::InvalidSpec(format!(
                "workspace {} is not a directory",
                workspace.display()
            )));
        }
        let workdir = if current.starts_with(&workspace) {
            current
        } else {
            workspace.clone()
        };
        Ok(Self { workspace, workdir })
    }

    /// Moves to a clone of the workspace, which ends with `scratch`.
    fn cloned_to(self, scratch: &Scratch) -> Result<Self> {
        let clone = scratch.path().join("workspace");
        if clone_workspace(&self.workspace, &clone)? == CloneMethod::Copied {
            eprintln!(
                "memcage: copied the workspace, because its volume cannot share space with {}",
                scratch.path().display()
            );
        }
        let inside = self.workdir.strip_prefix(&self.workspace);
        let workdir = match inside {
            Ok(inside) if !inside.as_os_str().is_empty() => clone.join(inside),
            _ => clone.clone(),
        };
        Ok(Self {
            workspace: clone,
            workdir,
        })
    }
}

/// Why a command cannot run, with the exit status that a shell would use.
#[derive(Debug, PartialEq, Eq)]
struct Refusal {
    code: u8,
    reason: String,
}

impl Refusal {
    fn not_found(name: &str) -> Self {
        Self {
            code: EXIT_NOT_FOUND,
            reason: format!("{name}: command not found"),
        }
    }

    fn not_executable(path: &Path) -> Self {
        Self {
            code: EXIT_NOT_EXECUTABLE,
            reason: format!("{}: not an executable file", path.display()),
        }
    }

    fn report(&self) -> u8 {
        eprintln!("memcage: {}", self.reason);
        self.code
    }
}

/// Builds the command that runs `spec` natively, and its Seatbelt policy.
fn native(
    args: &RunArgs,
    spec: &mut SandboxSpec,
    state: &StateDir,
    scratch: &Scratch,
    caches: &CacheLease,
) -> Result<std::result::Result<(Command, String), Refusal>> {
    let mut options = PolicyOptions::new(args.profile);
    if let Some(network) = args.net {
        options.network = network;
    }
    if let Some(home) = home() {
        options = options.with_home(&home)?;
    }
    // A command that can write here could make later sweeps kill the wrong
    // processes. The files are below the home directory, which may be granted.
    let database = resolve(&state.path().join("leases.db"))?;
    for suffix in ["", "-wal", "-shm"] {
        let mut file = database.clone().into_os_string();
        file.push(suffix);
        options.denied_paths.push(file.into());
    }

    let mut environment = Vec::new();
    for mount in caches.mounts() {
        spec.read_write_paths.push(mount.host_path.clone());
    }
    if args.profile == SandboxProfile::GuiTier4 {
        let temporary = resolve(&scratch.subdirectory("tmp")?)?;
        let profile = resolve(&scratch.subdirectory("profile")?)?;
        environment.push(("TMPDIR", temporary.clone()));
        environment.push(("MEMCAGE_PROFILE_DIR", profile.clone()));
        spec.read_write_paths.extend([temporary, profile]);
    } else if let Some(temporary) = absolute_variable("TMPDIR") {
        spec.read_write_paths.push(resolve(&temporary)?);
    }

    let program = match find_program(&spec.command, &spec.workdir) {
        Ok(program) => program,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if let Some(reason) = unreadable(&program, spec, &options) {
        return Ok(Err(Refusal {
            code: EXIT_NOT_EXECUTABLE,
            reason,
        }));
    }

    let policy = compile_with(spec, &options)?;
    let mut command = Command::new(program);
    command
        .args(&spec.args)
        .current_dir(&spec.workdir)
        .envs(environment);
    for (name, path) in caches.mounts().iter().flat_map(CacheMount::environment) {
        // An explicit choice of the user precedes the shared caches.
        if std::env::var_os(name).is_none() {
            command.env(name, path);
        }
    }
    Ok(Ok((command, policy)))
}

/// Explains why the sandbox would not let `program` start, if it is hidden with
/// the rest of the home directory. Toolchains are often installed there.
fn unreadable(program: &Path, spec: &SandboxSpec, options: &PolicyOptions) -> Option<String> {
    let home = options.home.as_ref()?;
    let target = program.canonicalize().ok()?;
    let granted = |path: &Path| {
        let mut grants = spec.read_only_paths.iter().chain(&spec.read_write_paths);
        grants.any(|grant| path.starts_with(grant))
    };
    (target.starts_with(home) && !granted(&target)).then(|| {
        format!(
            "{} is in the home directory, which the sandbox hides; \
             pass --allow-read for the directories this tool needs",
            target.display()
        )
    })
}

/// Builds the command that runs `spec` in a virtual machine.
fn virtual_machine(args: &RunArgs, spec: &SandboxSpec, caches: &CacheLease) -> Result<Command> {
    let backend = MsbBackend::locate()?;
    let image = args.vm.image.clone().unwrap_or_default();
    let mut vm = VmSpec::new(spec, image)?;
    vm.network = args.net.unwrap_or(NetworkMode::Deny);
    vm.initial_memory_mb = args.vm.initial_mem;
    vm.cpus = args.vm.cpus;
    for mount in caches.mounts() {
        vm.mounts.push(VmMount {
            host_path: mount.host_path.clone(),
            guest_path: mount.sandbox_path.clone(),
            writable: true,
        });
        for (name, path) in mount.environment() {
            let path = path.to_string_lossy().into_owned();
            vm.env.push((name.to_owned(), path));
        }
    }
    // A machine sees a shared directory as a whole, so parts of it cannot be
    // hidden.
    let shared = vm.mounts.iter().map(|mount| mount.host_path.as_path());
    refuse_credentials("sharing", shared)?;
    backend.command(&vm)
}

/// Rejects `paths` that contain credentials or are part of them. `action` is what
/// would expose them.
fn refuse_credentials<'a>(action: &str, paths: impl IntoIterator<Item = &'a Path>) -> Result<()> {
    let Some(home) = home() else { return Ok(()) };
    let denied = PolicyOptions::new(SandboxProfile::Workspace)
        .with_home(&home)?
        .always_denied();
    for path in paths {
        let path = redirect_private(path);
        if let Some(secret) = denied
            .iter()
            .find(|secret| secret.starts_with(&path) || path.starts_with(secret))
        {
            return Err(MemcageError::InvalidSpec(format!(
                "{action} {} would expose {}",
                path.display(),
                secret.display()
            )));
        }
    }
    Ok(())
}

fn home() -> Option<PathBuf> {
    absolute_variable("HOME")
}

fn absolute_variable(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Finds a program like a shell does: a name with a slash is a path, other names
/// are looked up in `$PATH`.
fn find_program(name: &str, workdir: &Path) -> std::result::Result<PathBuf, Refusal> {
    use std::os::unix::fs::PermissionsExt;

    let is_executable = |path: &PathBuf| {
        path.metadata()
            .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        let path = workdir.join(name);
        return if is_executable(&path) {
            Ok(path)
        } else if path.exists() {
            Err(Refusal::not_executable(&path))
        } else {
            Err(Refusal::not_found(name))
        };
    }
    let mut refusal = Refusal::not_found(name);
    if !name.is_empty() {
        let directories = std::env::var_os("PATH").unwrap_or_default();
        for directory in std::env::split_paths(&directories) {
            let path = workdir.join(directory).join(name);
            if is_executable(&path) {
                return Ok(path);
            }
            // A later directory may have one that can run.
            if path.is_file() {
                refusal = Refusal::not_executable(&path);
            }
        }
    }
    Err(refusal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_found_like_in_a_shell() {
        let root = Path::new("/");
        let shell = find_program("sh", root).unwrap();
        assert!(shell.is_absolute() && shell.ends_with("sh"));
        assert_eq!(find_program("bin/sh", root).unwrap(), Path::new("/bin/sh"));
        for (name, code) in [
            ("no-such-program", EXIT_NOT_FOUND),
            ("./sh", EXIT_NOT_FOUND),
            ("", EXIT_NOT_FOUND),
            ("/bin", EXIT_NOT_EXECUTABLE),
            ("/etc/passwd", EXIT_NOT_EXECUTABLE),
        ] {
            assert_eq!(find_program(name, root).unwrap_err().code, code, "{name}");
        }
    }
}
