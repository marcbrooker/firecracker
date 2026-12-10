//! Messages between the guest's Shell and the host's policy server.
//!
//! Every message from the guest is one doorbell call, and the host answers
//! each with one reply:
//!
//! | guest sends | host replies |
//! |---|---|
//! | [`ToHost::Ready`], with the previous request's result | [`ToGuest::Request`], the next command (sent after the host has reset the VM) |
//! | [`ToHost::Decide`], one effect | [`ToGuest::Verdict`] |
//! | [`ToHost::Outcome`], how an admitted effect ended | [`ToGuest::Ack`] |
//!
//! JSON, because these are small and the prototype measures the VM, not the
//! encoding; a page holds 4088 bytes of message.

use box_shell::{EffectAttempt, EffectOutcome, EffectResult, FsOperation, FsPairOperation};
use serde::{Deserialize, Serialize};

/// Bytes of message one doorbell page holds.
pub const MAX_MESSAGE: usize = 4096 - 8;

/// A message from the guest.
#[derive(Debug, Serialize, Deserialize)]
pub enum ToHost {
    /// Waiting for a request; `result` is the last one's.
    Ready { result: Option<RunResult> },
    /// Decide one effect.
    Decide { id: u64, attempt: Attempt },
    /// How the admitted effect `id` ended.
    Outcome { id: u64, outcome: Outcome },
}

/// A message from the host.
#[derive(Debug, Serialize, Deserialize)]
pub enum ToGuest {
    /// Run `command` in the Shell.
    Request { seq: u64, command: String },
    /// The decision on one effect: `Ok(())` admits it, `Err` refuses it
    /// with the message the Shell reports.
    Verdict(Result<Option<String>, String>),
    /// An outcome was recorded.
    Ack,
}

/// What one request did.
#[derive(Debug, Serialize, Deserialize)]
pub struct RunResult {
    pub seq: u64,
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    /// Guest-side time to run the command, microseconds.
    pub run_us: u64,
    /// Doorbell calls the run made (decisions and outcomes).
    pub calls: u32,
}

/// An owned [`EffectAttempt`].
#[derive(Debug, Serialize, Deserialize)]
pub enum Attempt {
    ShellRun {
        command: String,
        program: String,
        args: Vec<String>,
        literal: Vec<bool>,
        cwd: String,
    },
    ShellSpawn {
        command: String,
        program: String,
        program_path: String,
        args: Vec<String>,
        literal: Vec<bool>,
        cwd: String,
    },
    Filesystem {
        path: String,
        operation: FsOp,
    },
    FilesystemPair {
        from: String,
        to: String,
        operation: FsPairOp,
    },
}

/// An owned [`FsOperation`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum FsOp {
    ReadContent,
    WriteContent { create: bool, truncate: bool },
    ReadMetadata { follow_symlinks: bool },
    Enumerate,
    Exec,
    Locate,
    RemoveFile,
    RemoveDir,
    CreateDir,
    SetPermissions { mode: u32 },
    SetTimes,
    ChangeDir,
    ReadLink,
}

/// An owned [`FsPairOperation`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum FsPairOp {
    Rename {
        destination_exists: bool,
        destination_is_dir: bool,
    },
    Symlink,
}

/// An owned [`EffectOutcome`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Outcome {
    ShellCommand {
        reported_status: i32,
    },
    Completed,
    DescriptorIssued,
    /// `io::ErrorKind`, by its `Debug` name.
    Failed(u8),
    Indeterminate,
}

impl Attempt {
    /// Copy `effect`; `None` for a kind this prototype does not carry.
    pub fn from_effect(effect: &EffectAttempt<'_>) -> Option<Self> {
        Some(match effect {
            EffectAttempt::ShellRun {
                command,
                program,
                args,
                literal,
                cwd,
            } => Attempt::ShellRun {
                command: command.to_string(),
                program: program.to_string(),
                args: args.to_vec(),
                literal: literal.to_vec(),
                cwd: cwd.to_string(),
            },
            EffectAttempt::ShellSpawn {
                command,
                program,
                program_path,
                args,
                literal,
                cwd,
            } => Attempt::ShellSpawn {
                command: command.to_string(),
                program: program.to_string(),
                program_path: program_path.to_string(),
                args: args.to_vec(),
                literal: literal.to_vec(),
                cwd: cwd.to_string(),
            },
            EffectAttempt::Filesystem { path, operation } => Attempt::Filesystem {
                path: path.to_string(),
                operation: FsOp::from_op(*operation)?,
            },
            EffectAttempt::FilesystemPair {
                from,
                to,
                operation,
            } => Attempt::FilesystemPair {
                from: from.to_string(),
                to: to.to_string(),
                operation: match operation {
                    FsPairOperation::Rename {
                        destination_exists,
                        destination_is_dir,
                    } => FsPairOp::Rename {
                        destination_exists: *destination_exists,
                        destination_is_dir: *destination_is_dir,
                    },
                    FsPairOperation::Symlink => FsPairOp::Symlink,
                    _ => return None,
                },
            },
            _ => return None,
        })
    }

    /// The [`EffectAttempt`] this describes.
    pub fn as_effect(&self) -> EffectAttempt<'_> {
        match self {
            Attempt::ShellRun {
                command,
                program,
                args,
                literal,
                cwd,
            } => EffectAttempt::ShellRun {
                command,
                program,
                args,
                literal,
                cwd,
            },
            Attempt::ShellSpawn {
                command,
                program,
                program_path,
                args,
                literal,
                cwd,
            } => EffectAttempt::ShellSpawn {
                command,
                program,
                program_path,
                args,
                literal,
                cwd,
            },
            Attempt::Filesystem { path, operation } => EffectAttempt::Filesystem {
                path,
                operation: operation.to_op(),
            },
            Attempt::FilesystemPair {
                from,
                to,
                operation,
            } => EffectAttempt::FilesystemPair {
                from,
                to,
                operation: match *operation {
                    FsPairOp::Rename {
                        destination_exists,
                        destination_is_dir,
                    } => FsPairOperation::Rename {
                        destination_exists,
                        destination_is_dir,
                    },
                    FsPairOp::Symlink => FsPairOperation::Symlink,
                },
            },
        }
    }
}

impl FsOp {
    fn from_op(op: FsOperation) -> Option<Self> {
        Some(match op {
            FsOperation::ReadContent => FsOp::ReadContent,
            FsOperation::WriteContent { create, truncate } => {
                FsOp::WriteContent { create, truncate }
            }
            FsOperation::ReadMetadata { follow_symlinks } => FsOp::ReadMetadata { follow_symlinks },
            FsOperation::Enumerate => FsOp::Enumerate,
            FsOperation::Exec => FsOp::Exec,
            FsOperation::Locate => FsOp::Locate,
            FsOperation::RemoveFile => FsOp::RemoveFile,
            FsOperation::RemoveDir => FsOp::RemoveDir,
            FsOperation::CreateDir => FsOp::CreateDir,
            FsOperation::SetPermissions { mode } => FsOp::SetPermissions { mode },
            FsOperation::SetTimes => FsOp::SetTimes,
            FsOperation::ChangeDir => FsOp::ChangeDir,
            FsOperation::ReadLink => FsOp::ReadLink,
            _ => return None,
        })
    }

    fn to_op(self) -> FsOperation {
        match self {
            FsOp::ReadContent => FsOperation::ReadContent,
            FsOp::WriteContent { create, truncate } => {
                FsOperation::WriteContent { create, truncate }
            }
            FsOp::ReadMetadata { follow_symlinks } => FsOperation::ReadMetadata { follow_symlinks },
            FsOp::Enumerate => FsOperation::Enumerate,
            FsOp::Exec => FsOperation::Exec,
            FsOp::Locate => FsOperation::Locate,
            FsOp::RemoveFile => FsOperation::RemoveFile,
            FsOp::RemoveDir => FsOperation::RemoveDir,
            FsOp::CreateDir => FsOperation::CreateDir,
            FsOp::SetPermissions { mode } => FsOperation::SetPermissions { mode },
            FsOp::SetTimes => FsOperation::SetTimes,
            FsOp::ChangeDir => FsOperation::ChangeDir,
            FsOp::ReadLink => FsOperation::ReadLink,
        }
    }
}

const KINDS: [std::io::ErrorKind; 8] = [
    std::io::ErrorKind::Other,
    std::io::ErrorKind::NotFound,
    std::io::ErrorKind::PermissionDenied,
    std::io::ErrorKind::AlreadyExists,
    std::io::ErrorKind::InvalidInput,
    std::io::ErrorKind::IsADirectory,
    std::io::ErrorKind::NotADirectory,
    std::io::ErrorKind::DirectoryNotEmpty,
];

impl Outcome {
    pub fn from_outcome(outcome: EffectOutcome) -> Self {
        match outcome {
            EffectOutcome::ShellCommand { reported_status } => {
                Outcome::ShellCommand { reported_status }
            }
            EffectOutcome::Kernel(EffectResult::Completed) => Outcome::Completed,
            EffectOutcome::Kernel(EffectResult::DescriptorIssued) => Outcome::DescriptorIssued,
            EffectOutcome::Kernel(EffectResult::Failed(kind)) => {
                Outcome::Failed(KINDS.iter().position(|k| *k == kind).unwrap_or(0) as u8)
            }
            _ => Outcome::Indeterminate,
        }
    }

    pub fn to_outcome(self) -> EffectOutcome {
        match self {
            Outcome::ShellCommand { reported_status } => {
                EffectOutcome::ShellCommand { reported_status }
            }
            Outcome::Completed => EffectOutcome::Kernel(EffectResult::Completed),
            Outcome::DescriptorIssued => EffectOutcome::Kernel(EffectResult::DescriptorIssued),
            Outcome::Failed(i) => EffectOutcome::Kernel(EffectResult::Failed(
                KINDS
                    .get(i as usize)
                    .copied()
                    .unwrap_or(std::io::ErrorKind::Other),
            )),
            Outcome::Indeterminate => EffectOutcome::Kernel(EffectResult::Indeterminate),
        }
    }
}
