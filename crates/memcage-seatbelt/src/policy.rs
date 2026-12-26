//! Seatbelt policy text generation.

use std::path::Path;

use memcage_core::{MemcageError, Result, SandboxSpec, SandboxTier};

/// Compiles `spec` to a deny-by-default Seatbelt policy.
///
/// Only the paths listed in `spec` are granted. The baseline that dynamically
/// linked programs need to start (system libraries, `sysctl` reads, and so on)
/// is not emitted yet. Seatbelt matches resolved paths, so callers must pass
/// paths with symlinks already resolved.
///
/// # Errors
///
/// Returns [`MemcageError::InvalidSpec`] when `spec` targets another tier, or
/// contains a path that is relative, not UTF-8, or has control characters.
pub fn compile(spec: &SandboxSpec) -> Result<String> {
    if spec.tier != SandboxTier::NativeSeatbelt {
        return Err(MemcageError::InvalidSpec(
            "Seatbelt policies require the NativeSeatbelt tier".to_owned(),
        ));
    }

    let mut policy =
        String::from("(version 1)\n(deny default)\n(allow process-exec)\n(allow process-fork)\n");
    for path in &spec.read_only_paths {
        push_rule(&mut policy, "file-read*", path)?;
    }
    for path in &spec.read_write_paths {
        push_rule(&mut policy, "file-read* file-write*", path)?;
    }
    Ok(policy)
}

fn push_rule(policy: &mut String, operations: &str, path: &Path) -> Result<()> {
    let path = quote(path)?;
    policy.push_str(&format!("(allow {operations} (subpath {path}))\n"));
    Ok(())
}

/// Renders `path` as a policy string literal, escaping quotes and backslashes.
fn quote(path: &Path) -> Result<String> {
    let invalid =
        |reason: &str| MemcageError::InvalidSpec(format!("path {}: {reason}", path.display()));

    if !path.has_root() {
        return Err(invalid("must be absolute"));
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

    #[test]
    fn grants_only_listed_paths() {
        assert_eq!(
            compile(&spec(&["/usr/lib"], &["/work"])).unwrap(),
            "(version 1)\n\
             (deny default)\n\
             (allow process-exec)\n\
             (allow process-fork)\n\
             (allow file-read* (subpath \"/usr/lib\"))\n\
             (allow file-read* file-write* (subpath \"/work\"))\n"
        );
    }

    #[test]
    fn escapes_paths_that_try_to_break_out() {
        let policy = compile(&spec(&[r#"/a"))(allow default)\"#], &[])).unwrap();
        assert!(policy.contains(r#"(subpath "/a\"))(allow default)\\"))"#));
    }

    #[test]
    fn rejects_relative_and_control_character_paths() {
        for bad in ["work", "/a\nb"] {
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
}
