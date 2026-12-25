//! Platform-specific host filesystem, locking, identity, durability, process
//! containment, local IPC, and environment directory primitives.

mod env;
mod fs;
mod fs_info;
mod ipc;
mod lock;
mod path;
mod process;

pub use env::{system_bin_dir, system_data_root, user_bin_dir, user_data_root};
pub use fs::{
    atomic_replace_file, create_dir_private, is_private_permissions, open_dir_nofollow,
    open_regular_nofollow, publish_no_overwrite, read_at, set_private_dir_permissions,
    set_private_file_permissions, sync_dir,
};
pub use fs_info::{FilesystemDurability, classify_durability, filesystem_space};
pub use ipc::{
    DEFAULT_MAX_LINE_BYTES, LocalPipeClient, LocalPipeListener, LocalPipeStream, MAX_PIPE_NAME_LEN,
    PIPE_NAME_PREFIX, PIPE_PREFIX, build_pipe_name, client_exchange_line, read_line_bounded,
    server_finish_response, validate_pipe_name, write_line,
};
pub use lock::{DIAGNOSTIC_LOCK_OFFSET, FileLock, try_lock_exclusive, try_lock_shared};
pub use path::{
    file_identity, file_link_count, is_reparse_point, path_link_count, validate_host_path_syntax,
};
pub use process::{
    ChildCompletion, ChildStdio, ChildTree, ResourceLimits, SpawnSpec, process_is_dead,
    resume_process, suspend_process,
};

#[cfg(windows)]
pub use fs::{extended_io_path, is_private_service_permissions, set_service_account_permissions};
#[cfg(windows)]
pub use ipc::create_owner_private_async_sync_pipe_pair;
#[cfg(windows)]
pub use open_compute_win32_ipc::{
    PipeEofWatcher, adopt_overlapped_pipe_client, create_unregistered_overlapped_pipe_pair,
    dup_stdin_pipe_noninheritable, duplicate_handle_into_process, pipe_client_is_builtin_admin,
    pipe_client_user_sid, pipe_server_user_sid, set_exclusive_addr_use,
};
#[cfg(windows)]
pub use win_custody::{current_user_sid_string as current_user_sid, is_elevated};

#[cfg(test)]
mod p26_tests;
#[cfg(test)]
mod tests;
