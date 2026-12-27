//! Host cache directories, and the environment that points tools at them.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use memcage_core::{MemcageError, Result};

/// Directory below the root that holds one lock file per cache entry.
const LOCKS: &str = ".locks";

/// Kind of cached data. Each kind has its own directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheKind {
    /// Cargo build output, one directory per workspace.
    ///
    /// Cargo locks a target directory while it builds, so workspaces that shared
    /// one would wait for each other.
    CargoTarget,
    /// Compiler output shared by all workspaces, used if `sccache` is set up.
    Sccache,
    /// uv package cache.
    Uv,
    /// pnpm content-addressable store.
    Pnpm,
    /// Application bundles that tools download, one directory per bundle.
    AppBundles,
}

impl CacheKind {
    /// Every kind.
    pub const ALL: [Self; 5] = [
        Self::CargoTarget,
        Self::Sccache,
        Self::Uv,
        Self::Pnpm,
        Self::AppBundles,
    ];

    /// Name of the directory of this kind below the cache root.
    #[must_use]
    pub const fn directory(self) -> &'static str {
        match self {
            Self::CargoTarget => "cargo-target",
            Self::Sccache => "sccache",
            Self::Uv => "uv",
            Self::Pnpm => "pnpm",
            Self::AppBundles => "app-bundles",
        }
    }

    /// Environment variables that make the owning tool use the cache.
    #[must_use]
    pub const fn variables(self) -> &'static [&'static str] {
        match self {
            Self::CargoTarget => &["CARGO_TARGET_DIR"],
            Self::Sccache => &["SCCACHE_DIR"],
            Self::Uv => &["UV_CACHE_DIR"],
            // pnpm reads the first since version 11 and the second before that.
            // The third is a convention of scripts and container images.
            Self::Pnpm => &[
                "PNPM_CONFIG_STORE_DIR",
                "npm_config_store_dir",
                "PNPM_STORE_DIR",
            ],
            Self::AppBundles => &[],
        }
    }

    /// Reports whether every subdirectory can be evicted on its own.
    ///
    /// The other caches have an internal structure that only their tool may
    /// change, so they are evicted as a whole.
    #[must_use]
    pub const fn is_divisible(self) -> bool {
        matches!(self, Self::CargoTarget | Self::AppBundles)
    }
}

/// Mapping of a host cache directory into a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheMount {
    /// Tool that owns the cache.
    pub kind: CacheKind,
    /// Cache directory on the host.
    pub host_path: PathBuf,
    /// Location of the cache inside the sandbox.
    pub sandbox_path: PathBuf,
}

impl CacheMount {
    /// Environment variables that point the owning tool at `sandbox_path`.
    pub fn environment(&self) -> impl Iterator<Item = (&'static str, &Path)> {
        let path = self.sandbox_path.as_path();
        self.kind.variables().iter().map(move |&name| (name, path))
    }
}

/// Root directory of all shared caches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheRoot {
    root: PathBuf,
}

impl CacheRoot {
    /// Creates the root directory if needed and resolves symlinks in its path.
    ///
    /// # Errors
    ///
    /// Returns an error when `root` is relative or cannot be created.
    pub fn open(root: &Path) -> Result<Self> {
        if !root.is_absolute() {
            return Err(MemcageError::InvalidOption(format!(
                "cache directory {} must be absolute",
                root.display()
            )));
        }
        private_dir(root)?;
        let root = root.canonicalize()?;
        private_dir(&root.join(LOCKS))?;
        Ok(Self { root })
    }

    /// `$MEMCAGE_CACHE_DIR`, or `~/.cache/memcage`.
    ///
    /// # Errors
    ///
    /// Returns an error when neither variable holds an absolute path.
    pub fn default_path() -> Result<PathBuf> {
        let from_env = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        from_env("MEMCAGE_CACHE_DIR")
            .or_else(|| Some(from_env("HOME")?.join(".cache/memcage")))
            .ok_or_else(|| {
                MemcageError::InvalidOption(
                    "HOME or MEMCAGE_CACHE_DIR must be an absolute path".to_owned(),
                )
            })
    }

    /// Location of the root.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// Prepares the caches for a command that works on `workspace`, and marks
    /// them as in use until the returned value is dropped.
    ///
    /// Commands that run in a virtual machine pass a `guest_root`, which is
    /// where the caches appear in the guest. They get a target directory of
    /// their own, because Cargo would otherwise rebuild everything each time the
    /// host and the guest take turns.
    ///
    /// Waits while a sweep evicts one of them, which takes no longer than a
    /// rename.
    ///
    /// # Errors
    ///
    /// Returns an error when a directory or lock file cannot be created.
    pub fn acquire(&self, workspace: &Path, guest_root: Option<&Path>) -> Result<CacheLease> {
        let mut mounts = Vec::with_capacity(CacheKind::ALL.len());
        let mut locks = Vec::with_capacity(CacheKind::ALL.len());
        for kind in CacheKind::ALL {
            let mut entry = PathBuf::from(kind.directory());
            // Which application bundles a command uses is unknown, so all of
            // them share one lock, like the caches that are evicted as a whole.
            if kind == CacheKind::CargoTarget {
                let mut key = workspace_key(workspace);
                if guest_root.is_some() {
                    key.push_str("-guest");
                }
                entry.push(key);
            }
            let lock = self.lock_file(&entry)?;
            lock.lock_shared()?;
            locks.push(lock);
            let host_path = self.root.join(entry);
            private_dir(&host_path)?;
            mounts.push(CacheMount {
                kind,
                sandbox_path: guest_root
                    .map_or_else(|| host_path.clone(), |root| root.join(kind.directory())),
                host_path,
            });
        }
        Ok(CacheLease {
            mounts,
            _locks: locks,
        })
    }

    /// Takes the exclusive lock of `entry`, a path relative to the root.
    /// Returns `None` when a command is using the entry.
    pub(crate) fn try_lock(&self, entry: &Path) -> Result<Option<File>> {
        let lock = self.lock_file(entry)?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(lock)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// Waits for other sweeps to end and keeps new ones waiting until the
    /// returned value is dropped.
    pub(crate) fn lock_sweep(&self) -> Result<File> {
        let lock = self.lock_file(Path::new("sweep"))?;
        lock.lock()?;
        Ok(lock)
    }

    /// Opens the lock file of `entry`. Lock files are empty and stay in place,
    /// because deleting one that another process opened would split the lock.
    fn lock_file(&self, entry: &Path) -> Result<File> {
        let mut name = OsString::new();
        for part in entry {
            if !name.is_empty() {
                name.push("+");
            }
            name.push(part);
        }
        Ok(OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.root.join(LOCKS).join(name))?)
    }
}

/// Caches in use by a running command.
///
/// Holds a shared lock on each, which the kernel releases when the process ends
/// for any reason. A sweep skips locked entries.
#[derive(Debug)]
pub struct CacheLease {
    mounts: Vec<CacheMount>,
    _locks: Vec<File>,
}

impl CacheLease {
    /// The prepared caches. Without a guest, both of their paths are the same.
    #[must_use]
    pub fn mounts(&self) -> &[CacheMount] {
        &self.mounts
    }
}

/// Directory name for the build output of `workspace`: its own name, to be
/// recognisable, and a hash of its path, to be unique.
#[must_use]
pub fn workspace_key(workspace: &Path) -> String {
    let name: String = workspace
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(40)
        .collect();
    // FNV-1a. The hashes of the standard library may change between versions.
    let hash = workspace
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{name}-{hash:016x}")
}

fn private_dir(path: &Path) -> Result<()> {
    Ok(fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_keys_are_stable_distinct_and_safe() {
        assert_eq!(workspace_key(Path::new("/a")), "a-07d66707b49cd92d");
        let (x, y) = (Path::new("/x/app"), Path::new("/y/app"));
        assert_ne!(workspace_key(x), workspace_key(y));
        for path in ["/", "/a b/..", "/x/日本", "/x/.hidden", "/x/a+b"] {
            let key = workspace_key(Path::new(path));
            let safe = |c: char| c.is_ascii_alphanumeric() || c == '-';
            assert!(key.chars().all(safe), "{key}");
        }
    }

    #[test]
    fn tools_are_pointed_at_the_shared_caches() {
        let directory = tempfile::tempdir().unwrap();
        let root = CacheRoot::open(&directory.path().join("cache")).unwrap();
        let lease = root.acquire(Path::new("/x/app"), None).unwrap();
        let environment: Vec<_> = lease
            .mounts()
            .iter()
            .flat_map(CacheMount::environment)
            .map(|(name, path)| (name, path.strip_prefix(root.path()).unwrap().to_owned()))
            .collect();
        let target = Path::new("cargo-target").join(workspace_key(Path::new("/x/app")));
        let expected = [
            ("CARGO_TARGET_DIR", target.to_str().unwrap()),
            ("SCCACHE_DIR", "sccache"),
            ("UV_CACHE_DIR", "uv"),
            ("PNPM_CONFIG_STORE_DIR", "pnpm"),
            ("npm_config_store_dir", "pnpm"),
            ("PNPM_STORE_DIR", "pnpm"),
        ];
        assert_eq!(environment, expected.map(|(n, p)| (n, PathBuf::from(p))));
        assert!(lease.mounts().iter().all(|mount| mount.host_path.is_dir()));
    }

    #[test]
    fn guests_get_other_paths_and_their_own_target_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = CacheRoot::open(directory.path()).unwrap();
        let host = root.acquire(Path::new("/app"), None).unwrap();
        let guest_root = Some(Path::new("/caches"));
        let guest = root.acquire(Path::new("/app"), guest_root).unwrap();
        for (host, guest) in host.mounts().iter().zip(guest.mounts()) {
            assert_eq!(host.host_path, host.sandbox_path);
            let expected = Path::new("/caches").join(guest.kind.directory());
            assert_eq!(guest.sandbox_path, expected);
            let shared = host.kind != CacheKind::CargoTarget;
            assert_eq!(host.host_path == guest.host_path, shared);
        }
    }

    #[test]
    fn a_relative_root_is_rejected() {
        assert!(matches!(
            CacheRoot::open(Path::new("cache")),
            Err(MemcageError::InvalidOption(_))
        ));
    }

    #[test]
    fn entries_are_locked_while_in_use() {
        let directory = tempfile::tempdir().unwrap();
        let root = CacheRoot::open(directory.path()).unwrap();
        let entry = Path::new("cargo-target").join(workspace_key(Path::new("/app")));
        let is_free = |entry: &Path| root.try_lock(entry).unwrap().is_some();
        let first = root.acquire(Path::new("/app"), None).unwrap();
        let second = root.acquire(Path::new("/app"), None).unwrap();
        drop(first);
        for used in [&entry, Path::new("uv"), Path::new("app-bundles")] {
            assert!(!is_free(used), "{}", used.display());
        }
        assert!(is_free(Path::new("cargo-target/other")));
        drop(second);
        assert!(is_free(&entry));
    }
}
