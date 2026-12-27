use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::MemcageError;

/// Implements `as_str`, `Display`, and `FromStr` from one table of names.
macro_rules! named_values {
    ($type:ident, $what:literal, $($variant:ident => $name:literal),+ $(,)?) => {
        impl $type {
            /// Every value, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// Name used on the command line and in stored settings.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name),+
                }
            }
        }

        impl fmt::Display for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.pad(self.as_str())
            }
        }

        impl FromStr for $type {
            type Err = MemcageError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                match text {
                    $($name => Ok(Self::$variant),)+
                    _ => Err(MemcageError::InvalidOption(format!(
                        "unknown {} {text:?}, expected one of: {}",
                        $what,
                        [$($name),+].join(", ")
                    ))),
                }
            }
        }
    };
}

/// Network access granted to a sandboxed command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum NetworkMode {
    /// No network access.
    Deny,
    /// Connections and datagrams within this machine only.
    ///
    /// macOS cannot restrict where a TCP server listens: one that chooses
    /// `0.0.0.0` instead of `127.0.0.1` accepts connections from other machines.
    /// Use [`NetworkMode::Deny`] when that matters.
    Localhost,
    /// Unrestricted network access.
    Allow,
}

named_values!(NetworkMode, "network mode",
    Deny => "deny",
    Localhost => "localhost",
    Allow => "allow",
);

/// Built-in set of Tier 0 permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SandboxProfile {
    /// Command-line tools working on one directory tree.
    Workspace,
    /// Builds and tests that talk to themselves over loopback.
    Build,
    /// Graphical applications with a private profile directory.
    GuiTier4,
}

named_values!(SandboxProfile, "sandbox profile",
    Workspace => "workspace",
    Build => "build",
    GuiTier4 => "gui-tier4",
);

impl SandboxProfile {
    /// Network access granted when the caller does not choose one.
    #[must_use]
    pub const fn default_network(self) -> NetworkMode {
        match self {
            Self::Workspace => NetworkMode::Deny,
            Self::Build | Self::GuiTier4 => NetworkMode::Localhost,
        }
    }
}

/// Response to a process group that reaches its hard limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub enum HardLimitAction {
    /// Terminate the process group.
    #[default]
    Terminate,
    /// Suspend the process group with `SIGSTOP`.
    Stop,
}

named_values!(HardLimitAction, "hard-limit action",
    Terminate => "terminate",
    Stop => "stop",
);

/// Response to critical system-wide memory pressure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CriticalPressureAction {
    /// Only notify the [`WatchdogCallback`](crate::WatchdogCallback).
    #[default]
    Notify,
    /// Suspend the process group with `SIGSTOP`.
    Stop,
    /// Terminate the process group.
    Kill,
}

named_values!(CriticalPressureAction, "critical-pressure action",
    Notify => "notify",
    Stop => "stop",
    Kill => "kill",
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for value in SandboxProfile::ALL {
            assert_eq!(value.as_str().parse::<SandboxProfile>().unwrap(), *value);
        }
        for value in NetworkMode::ALL {
            assert_eq!(value.as_str().parse::<NetworkMode>().unwrap(), *value);
        }
        for value in HardLimitAction::ALL {
            assert_eq!(value.as_str().parse::<HardLimitAction>().unwrap(), *value);
        }
        for value in CriticalPressureAction::ALL {
            let parsed: CriticalPressureAction = value.as_str().parse().unwrap();
            assert_eq!(parsed, *value);
        }
    }

    #[test]
    fn unknown_names_list_the_choices() {
        let error = "open".parse::<NetworkMode>().unwrap_err().to_string();
        assert!(error.contains("deny, localhost, allow"), "{error}");
    }

    #[test]
    fn only_the_workspace_profile_denies_loopback() {
        assert_eq!(
            SandboxProfile::Workspace.default_network(),
            NetworkMode::Deny
        );
        assert_eq!(
            SandboxProfile::Build.default_network(),
            NetworkMode::Localhost
        );
        assert_eq!(
            SandboxProfile::GuiTier4.default_network(),
            NetworkMode::Localhost
        );
    }
}
