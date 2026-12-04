//! Hosted CLI plane: allow-listed argv, direct spawn (never a shell), bounded
//! output, timeouts and NDJSON frames, plus Docker state-volume transfer.

mod allow_list;
mod credentials;
mod runner;
mod state;

pub use allow_list::{AllowVerdict, evaluate_allow_list};
pub use credentials::{
    ProbeOutput, materialize_cli_credential, parse_probe_output, parse_probe_text,
    validate_cli_credential_bindings,
};
pub use runner::{
    AuthStrategy, ContainerVolume, ExecFrame, ExecOutcome, ExecRequest, ExecutionMode,
    enforcement_env, exec_cli, exec_cli_stream, spawn_invocation,
};
pub use state::{
    STATE_ARCHIVE_MAX_BYTES, declared_state_volume, export_volume_archive, import_volume_archive,
};
