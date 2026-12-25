//! Minimal audited Win32 FFI leaf wrappers for handle duplication, named-pipe
//! peer identity, atomic SDDL pipe creation, unregistered overlapped pipe
//! pairs, handle adoption into Tokio, and `SO_EXCLUSIVEADDRUSE`.
//!
//! This crate contains no business policy. All `unsafe` blocks are localized to
//! individual Win32 calls with explicit `SAFETY` comments.

#![deny(unsafe_code)]

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;
    use std::os::windows::io::{
        AsRawHandle, BorrowedHandle, BorrowedSocket, FromRawHandle, OwnedHandle, RawHandle,
    };
    use std::ptr::{NonNull, null, null_mut};
    use tokio::net::windows::named_pipe::{
        NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions,
    };
    use windows_sys::Win32::Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_BROKEN_PIPE, ERROR_INVALID_PARAMETER,
        ERROR_IO_PENDING, ERROR_NO_MORE_FILES, ERROR_NOT_FOUND, ERROR_OPERATION_ABORTED,
        ERROR_PIPE_CONNECTED, FALSE, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
        LocalFree, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOCKET, SOCKET_ERROR, SOL_SOCKET, WSAGetLastError, setsockopt,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        CheckTokenMembership, CreateWellKnownSid, GetTokenInformation, PSECURITY_DESCRIPTOR,
        RevertToSelf, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
        TokenUser, WinBuiltinAdministratorsSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_TYPE_PIPE,
        GetFileType, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    };
    use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, CancelSynchronousIo, GetOverlappedResult, OVERLAPPED,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId,
        ImpersonateNamedPipeClient, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetCurrentThread, GetCurrentThreadId, OpenProcess,
        OpenProcessToken, OpenThread, OpenThreadToken, PROCESS_QUERY_LIMITED_INFORMATION,
        ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME, THREAD_TERMINATE, WaitForSingleObject,
    };

    const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
    const CONNECT_WAIT_TIMEOUT_MS: u32 = 5_000;

    fn wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn owned_handle(raw: HANDLE) -> io::Result<OwnedHandle> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` was returned by a successful Win32 handle-creating call
        // and nothing else owns it; `OwnedHandle` closes it exactly once.
        #[allow(unsafe_code)]
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    struct SecurityDescriptorGuard(NonNull<c_void>);

    impl SecurityDescriptorGuard {
        fn from_sddl(sddl: &str) -> io::Result<Self> {
            let wide = wide_null(sddl);
            let mut raw: PSECURITY_DESCRIPTOR = null_mut();
            // SAFETY: `wide` is NUL-terminated for the call; `raw` receives a
            // `LocalAlloc` block freed by `Drop`.
            #[allow(unsafe_code)]
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut raw,
                    null_mut(),
                )
            };
            if ok == FALSE {
                return Err(io::Error::last_os_error());
            }
            NonNull::new(raw).map(Self).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "null security descriptor")
            })
        }

        fn as_ptr(&self) -> PSECURITY_DESCRIPTOR {
            self.0.as_ptr()
        }
    }

    impl Drop for SecurityDescriptorGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was allocated by
            // `ConvertStringSecurityDescriptorToSecurityDescriptorW` and is freed once.
            #[allow(unsafe_code)]
            unsafe {
                LocalFree(self.0.as_ptr());
            }
        }
    }

    struct RevertGuard;

    impl Drop for RevertGuard {
        fn drop(&mut self) {
            // SAFETY: constructed only after `ImpersonateNamedPipeClient` succeeded.
            // Aborts immediately if reverting fails so an impersonated thread can
            // never continue running or be returned to the async executor.
            #[allow(unsafe_code)]
            if unsafe { RevertToSelf() } == FALSE {
                std::process::abort();
            }
        }
    }

    fn sid_to_string(sid: *mut c_void) -> io::Result<String> {
        let mut raw_text: *mut u16 = null_mut();
        // SAFETY: `sid` points to a valid SID inside the caller's token buffer;
        // on success `raw_text` is a NUL-terminated `LocalAlloc` UTF-16 string.
        #[allow(unsafe_code)]
        let ok = unsafe { ConvertSidToStringSidW(sid, &mut raw_text) };
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        if raw_text.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "null SID string",
            ));
        }
        // SAFETY: `raw_text` is NUL-terminated and live until `LocalFree` below.
        #[allow(unsafe_code)]
        let result = unsafe {
            let mut len = 0usize;
            while *raw_text.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(raw_text, len);
            let value = String::from_utf16_lossy(slice);
            LocalFree(raw_text.cast());
            value
        };
        Ok(result)
    }

    fn token_user_sid(token: &OwnedHandle) -> io::Result<String> {
        let mut needed = 0u32;
        // SAFETY: null buffer with length 0 is the Win32 sizing query for `TokenUser`.
        #[allow(unsafe_code)]
        unsafe {
            GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut needed);
        }
        let words = (needed as usize).div_ceil(size_of::<u64>()).max(1);
        let mut buf = vec![0u64; words];
        // SAFETY: `buf` is aligned for `TOKEN_USER` and has at least `needed` bytes.
        #[allow(unsafe_code)]
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        if (needed as usize) < size_of::<TOKEN_USER>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated TOKEN_USER buffer",
            ));
        }
        // SAFETY: `GetTokenInformation(TokenUser)` wrote a valid `TOKEN_USER`
        // whose `User.Sid` points into `buf`.
        #[allow(unsafe_code)]
        let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        sid_to_string(sid)
    }

    fn cancel_and_reap_overlapped(handle: HANDLE, overlapped: &OVERLAPPED) {
        // SAFETY: `handle` is live and `overlapped` identifies the pending
        // `ConnectNamedPipe` call, which is reaped before returning.
        #[allow(unsafe_code)]
        unsafe {
            let _ = CancelIoEx(handle, overlapped);
            let mut transferred = 0u32;
            let _ = GetOverlappedResult(handle, overlapped, &mut transferred, 1);
        }
    }

    /// Duplicates `source` from the current process into `target_process` with
    /// `DUPLICATE_SAME_ACCESS`, returning the numeric handle value valid in
    /// `target_process`.
    pub fn duplicate_handle_into_process(
        source: BorrowedHandle<'_>,
        target_process: BorrowedHandle<'_>,
        inherit: bool,
    ) -> io::Result<u64> {
        let mut duplicated: HANDLE = null_mut();
        // SAFETY: `GetCurrentProcess()` is a valid pseudo-handle; `source` and
        // `target_process` are live borrowed handles; `duplicated` is a local out
        // pointer. The returned handle belongs to `target_process`, not this process.
        #[allow(unsafe_code)]
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                source.as_raw_handle(),
                target_process.as_raw_handle(),
                &mut duplicated,
                0,
                i32::from(inherit),
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        if duplicated.is_null() || duplicated == INVALID_HANDLE_VALUE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "DuplicateHandle returned an invalid handle value",
            ));
        }
        Ok(duplicated as usize as u64)
    }

    fn with_impersonated_client_token<T>(
        server: BorrowedHandle<'_>,
        f: impl FnOnce(&OwnedHandle) -> io::Result<T>,
    ) -> io::Result<T> {
        // SAFETY: `server` is a live named-pipe server handle.
        #[allow(unsafe_code)]
        let ok = unsafe { ImpersonateNamedPipeClient(server.as_raw_handle()) };
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        let guard = RevertGuard;
        let mut raw_token: HANDLE = null_mut();
        // SAFETY: `GetCurrentThread()` is a valid pseudo-handle; `raw_token`
        // receives an owned token handle representing the impersonated client.
        #[allow(unsafe_code)]
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut raw_token) };
        let result = if opened == FALSE {
            Err(io::Error::last_os_error())
        } else {
            owned_handle(raw_token).and_then(|token| f(&token))
        };
        drop(guard);
        result
    }

    fn token_is_builtin_admin(token: &OwnedHandle) -> io::Result<bool> {
        let mut sid_buf = [0u64; (SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<u64>())];
        let mut sid_len = (sid_buf.len() * size_of::<u64>()) as u32;
        // SAFETY: `sid_buf` is aligned for a SID and holds at least `SECURITY_MAX_SID_SIZE` bytes.
        #[allow(unsafe_code)]
        let created = unsafe {
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                null_mut(),
                sid_buf.as_mut_ptr().cast(),
                &mut sid_len,
            )
        };
        if created == FALSE {
            return Err(io::Error::last_os_error());
        }
        let mut is_member = FALSE;
        // SAFETY: `token` is an impersonation token opened with `TOKEN_QUERY`;
        // `sid_buf` contains a valid SID initialized by `CreateWellKnownSid`.
        #[allow(unsafe_code)]
        let ok = unsafe {
            CheckTokenMembership(
                token.as_raw_handle(),
                sid_buf.as_mut_ptr().cast(),
                &mut is_member,
            )
        };
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        Ok(is_member != FALSE)
    }

    /// Returns the string user SID of the client connected to named-pipe server
    /// handle `server`.
    ///
    /// Per the Win32 `ImpersonateNamedPipeClient` contract, callers **must**
    /// read at least 1 byte from the pipe before calling this function. Executes
    /// synchronously without yielding and calls `std::process::abort()` if
    /// `RevertToSelf` fails.
    pub fn pipe_client_user_sid(server: BorrowedHandle<'_>) -> io::Result<String> {
        with_impersonated_client_token(server, token_user_sid)
    }

    /// Returns whether the client connected to named-pipe server handle `server`
    /// is an active (enabled) member of `BUILTIN\Administrators` (`S-1-5-32-544`).
    ///
    /// Non-elevated administrators hold `S-1-5-32-544` as deny-only, so
    /// `CheckTokenMembership` returns `false` for both non-elevated admins and
    /// standard users. Callers **must** read at least 1 byte from the pipe
    /// before calling this function.
    pub fn pipe_client_is_builtin_admin(server: BorrowedHandle<'_>) -> io::Result<bool> {
        with_impersonated_client_token(server, token_is_builtin_admin)
    }

    /// Returns the string user SID of the process serving named-pipe client
    /// handle `client`.
    pub fn pipe_server_user_sid(client: BorrowedHandle<'_>) -> io::Result<String> {
        let mut pid = 0u32;
        // SAFETY: `client` is a live named-pipe client handle; `pid` is a local out value.
        #[allow(unsafe_code)]
        let ok = unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut pid) };
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "named pipe server reported process ID zero",
            ));
        }
        // SAFETY: plain integer arguments; handle ownership transfers to `owned_handle`.
        #[allow(unsafe_code)]
        let process =
            owned_handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
        let mut raw_token: HANDLE = null_mut();
        // SAFETY: `process` is a live process handle; `raw_token` receives an owned token.
        #[allow(unsafe_code)]
        let opened =
            unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut raw_token) };
        if opened == FALSE {
            return Err(io::Error::last_os_error());
        }
        let token = owned_handle(raw_token)?;
        token_user_sid(&token)
    }

    /// Creates a Tokio IOCP-backed `NamedPipeServer` with an atomic SDDL
    /// security descriptor applied inside `CreateNamedPipeW`.
    pub fn create_tokio_named_pipe_server_with_sddl(
        name: &str,
        sddl: &str,
        first_instance: bool,
        message_mode: bool,
        max_instances: u32,
    ) -> io::Result<NamedPipeServer> {
        let descriptor = SecurityDescriptorGuard::from_sddl(sddl)?;
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.as_ptr(),
            bInheritHandle: 0,
        };
        let mode = if message_mode {
            PipeMode::Message
        } else {
            PipeMode::Byte
        };
        // SAFETY: `attrs` and the `SecurityDescriptorGuard` it references stay
        // alive for the full synchronous duration of `CreateNamedPipeW`.
        #[allow(unsafe_code)]
        unsafe {
            ServerOptions::new()
                .pipe_mode(mode)
                .access_inbound(true)
                .access_outbound(true)
                .first_pipe_instance(first_instance)
                .reject_remote_clients(true)
                .max_instances(max_instances as usize)
                .in_buffer_size(PIPE_BUFFER_BYTES)
                .out_buffer_size(PIPE_BUFFER_BYTES)
                .create_with_security_attributes_raw(name, (&raw mut attrs).cast())
        }
    }

    fn create_connected_pipe_pair(
        name: &str,
        sddl: &str,
        client_overlapped: bool,
    ) -> io::Result<(OwnedHandle, OwnedHandle)> {
        let descriptor = SecurityDescriptorGuard::from_sddl(sddl)?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.as_ptr(),
            bInheritHandle: 0,
        };
        let wide_name = wide_null(name);
        // SAFETY: `wide_name` is NUL-terminated; `attrs` and `descriptor` stay live
        // through `CreateNamedPipeW`. Ownership transfers to `owned_handle`.
        #[allow(unsafe_code)]
        let server = owned_handle(unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                0,
                &attrs,
            )
        })?;
        // SAFETY: anonymous manual-reset unsignaled event; owned immediately.
        #[allow(unsafe_code)]
        let event = owned_handle(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        let mut overlapped = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        // SAFETY: `server` is opened with `FILE_FLAG_OVERLAPPED`; `overlapped` and
        // its event stay live until completed or canceled and reaped below.
        #[allow(unsafe_code)]
        let connected = unsafe { ConnectNamedPipe(server.as_raw_handle(), &mut overlapped) };
        let pending = if connected != FALSE {
            false
        } else {
            let err = io::Error::last_os_error();
            match err.raw_os_error().map(|code| code as u32) {
                Some(ERROR_PIPE_CONNECTED) => false,
                Some(ERROR_IO_PENDING) => true,
                _ => return Err(err),
            }
        };
        let client_flags = if client_overlapped {
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION
        } else {
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION
        };
        // SAFETY: `wide_name` is NUL-terminated; opens the client end with
        // `bInheritHandle = 0` (`lpSecurityAttributes = null()`) and
        // `SECURITY_IDENTIFICATION` so the server cannot impersonate the client
        // beyond identification.
        #[allow(unsafe_code)]
        let client_res = owned_handle(unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                client_flags,
                null_mut(),
            )
        });
        let client = match client_res {
            Ok(client) => client,
            Err(err) => {
                if pending {
                    cancel_and_reap_overlapped(server.as_raw_handle(), &overlapped);
                }
                return Err(err);
            }
        };
        if pending {
            // SAFETY: `event` is live and `overlapped` stays valid until wait
            // completes or is canceled and reaped.
            #[allow(unsafe_code)]
            let wait =
                unsafe { WaitForSingleObject(event.as_raw_handle(), CONNECT_WAIT_TIMEOUT_MS) };
            if wait != WAIT_OBJECT_0 {
                cancel_and_reap_overlapped(server.as_raw_handle(), &overlapped);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for pipe pair connection",
                ));
            }
            let mut transferred = 0u32;
            // SAFETY: the connect event is signaled; query final overlapped status.
            #[allow(unsafe_code)]
            let ok = unsafe {
                GetOverlappedResult(server.as_raw_handle(), &overlapped, &mut transferred, 0)
            };
            if ok == FALSE {
                return Err(io::Error::last_os_error());
            }
        }
        Ok((server, client))
    }

    /// Creates a connected single-instance, local-only overlapped duplex pipe
    /// pair protected by `sddl` without registering either handle on any IOCP.
    ///
    /// Both returned `OwnedHandle`s are suitable for passing to child processes
    /// via [`duplicate_handle_into_process`].
    pub fn create_unregistered_overlapped_pipe_pair(
        name: &str,
        sddl: &str,
    ) -> io::Result<(OwnedHandle, OwnedHandle)> {
        create_connected_pipe_pair(name, sddl, true)
    }

    /// Creates a connected single-instance, local-only duplex pipe pair
    /// protected by `sddl` where the parent server handle is registered with
    /// the current Tokio runtime as a [`NamedPipeServer`] and the child client
    /// handle is an uninherited synchronous [`OwnedHandle`].
    ///
    /// Must be called within a Tokio runtime context. The child handle has
    /// `bInheritHandle = 0` and is intended for explicit inheritance via
    /// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
    pub fn create_async_parent_sync_child_pipe_pair(
        name: &str,
        sddl: &str,
    ) -> io::Result<(NamedPipeServer, OwnedHandle)> {
        use std::os::windows::io::IntoRawHandle;
        let (server, client) = create_connected_pipe_pair(name, sddl, false)?;
        // SAFETY: `server` is a live connected overlapped named-pipe server
        // handle not registered on any IOCP; `into_raw_handle` transfers sole
        // ownership to Tokio's `NamedPipeServer`.
        #[allow(unsafe_code)]
        let parent = unsafe { NamedPipeServer::from_raw_handle(server.into_raw_handle())? };
        Ok((parent, client))
    }

    /// Validates that `raw_handle` is a non-zero, non-invalid pipe handle and
    /// registers it with the current Tokio runtime as a [`NamedPipeClient`].
    ///
    /// The caller transfers ownership of a valid overlapped named-pipe handle
    /// that is not already registered with an I/O completion port.
    pub fn adopt_overlapped_pipe_client(raw_handle: u64) -> io::Result<NamedPipeClient> {
        if raw_handle == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "inherited pipe handle is zero",
            ));
        }
        let raw_usize = usize::try_from(raw_handle).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "inherited pipe handle overflows pointer width",
            )
        })?;
        let handle: HANDLE = raw_usize as RawHandle;
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "inherited pipe handle is INVALID_HANDLE_VALUE",
            ));
        }
        // SAFETY: caller transferred a candidate handle; verify it is a pipe
        // before handing ownership to Tokio's IOCP driver.
        #[allow(unsafe_code)]
        let file_type = unsafe { GetFileType(handle) };
        if file_type != FILE_TYPE_PIPE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "inherited handle is not a named pipe",
            ));
        }
        // SAFETY: validated non-null, non-invalid, `FILE_TYPE_PIPE` handle; the
        // caller guarantees it is overlapped and unregistered on any IOCP.
        #[allow(unsafe_code)]
        unsafe {
            NamedPipeClient::from_raw_handle(handle)
        }
    }

    /// Sets `SO_EXCLUSIVEADDRUSE` on `socket` so another process cannot hijack
    /// the same bound port via `SO_REUSEADDR`.
    pub fn set_exclusive_addr_use(socket: BorrowedSocket<'_>) -> io::Result<()> {
        use std::os::windows::io::AsRawSocket;
        let optval: i32 = 1;
        // SAFETY: `socket` is a live socket handle; `optval` is a valid `i32`
        // buffer of `size_of::<i32>()` bytes.
        #[allow(unsafe_code)]
        let rc = unsafe {
            setsockopt(
                socket.as_raw_socket() as SOCKET,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&raw const optval).cast(),
                size_of::<i32>() as i32,
            )
        };
        if rc == SOCKET_ERROR {
            // SAFETY: `WSAGetLastError` reads the calling thread's Winsock error code.
            #[allow(unsafe_code)]
            let code = unsafe { WSAGetLastError() };
            return Err(io::Error::from_raw_os_error(code));
        }
        Ok(())
    }

    fn for_each_thread_suspend_op(pid: u32, suspend: bool) -> io::Result<()> {
        if pid == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "process ID must be non-zero",
            ));
        }
        // SAFETY: `TH32CS_SNAPTHREAD` enumerates system threads; the second
        // argument is ignored for thread snapshots. Ownership transfers to
        // `owned_handle`, which calls `CloseHandle` on every exit path.
        #[allow(unsafe_code)]
        let snapshot = owned_handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            cntUsage: 0,
            th32ThreadID: 0,
            th32OwnerProcessID: 0,
            tpBasePri: 0,
            tpDeltaPri: 0,
            dwFlags: 0,
        };
        // SAFETY: `snapshot` is a live ToolHelp snapshot handle and `entry.dwSize`
        // is initialized to `size_of::<THREADENTRY32>()`.
        #[allow(unsafe_code)]
        let mut has_entry = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) } != FALSE;
        if !has_entry {
            let err = io::Error::last_os_error();
            if err.raw_os_error().map(|code| code as u32) != Some(ERROR_NO_MORE_FILES) {
                return Err(err);
            }
        }
        let mut touched = 0usize;
        while has_entry {
            if entry.dwSize as usize >= size_of::<u32>() * 4 && entry.th32OwnerProcessID == pid {
                // SAFETY: plain integer arguments; ownership transfers to `owned_handle`
                // so the thread handle is always closed via `CloseHandle`.
                #[allow(unsafe_code)]
                let thread_res = owned_handle(unsafe {
                    OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID)
                });
                match thread_res {
                    Ok(thread) => {
                        // SAFETY: `thread` is a live handle opened with `THREAD_SUSPEND_RESUME`.
                        #[allow(unsafe_code)]
                        let count = unsafe {
                            if suspend {
                                SuspendThread(thread.as_raw_handle())
                            } else {
                                ResumeThread(thread.as_raw_handle())
                            }
                        };
                        if count == u32::MAX {
                            return Err(io::Error::last_os_error());
                        }
                        touched += 1;
                    }
                    Err(err)
                        if err.raw_os_error().map(|code| code as u32)
                            == Some(ERROR_INVALID_PARAMETER) =>
                    {
                        // Thread exited between snapshot capture and `OpenThread`.
                    }
                    Err(err) => return Err(err),
                }
            }
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            // SAFETY: `snapshot` is live and `entry.dwSize` is reset to the struct size.
            #[allow(unsafe_code)]
            let next_ok = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
            if next_ok == FALSE {
                let err = io::Error::last_os_error();
                if err.raw_os_error().map(|code| code as u32) != Some(ERROR_NO_MORE_FILES) {
                    return Err(err);
                }
                has_entry = false;
            }
        }
        if touched == 0 {
            let op = if suspend { "suspend" } else { "resume" };
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no threads found to {op} for process {pid}"),
            ));
        }
        Ok(())
    }

    /// Suspends all threads belonging to `pid` using `ToolHelp` snapshots and
    /// `SuspendThread`.
    pub fn suspend_process(pid: u32) -> io::Result<()> {
        for_each_thread_suspend_op(pid, true)
    }

    /// Resumes all threads belonging to `pid` using `ToolHelp` snapshots and
    /// `ResumeThread`.
    pub fn resume_process(pid: u32) -> io::Result<()> {
        for_each_thread_suspend_op(pid, false)
    }

    fn require_non_console_pipe_handle(raw: HANDLE) -> io::Result<()> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "standard input handle is unavailable",
            ));
        }
        // SAFETY: `raw` is a live handle queried only for file type and console mode.
        #[allow(unsafe_code)]
        let file_type = unsafe { GetFileType(raw) };
        if file_type != FILE_TYPE_PIPE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lifetime-stdin requires a pipe handle",
            ));
        }
        let mut mode: u32 = 0;
        // SAFETY: `raw` is valid and `mode` is initialized writable storage.
        #[allow(unsafe_code)]
        let is_console = unsafe { GetConsoleMode(raw, &mut mode) != FALSE };
        if is_console {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lifetime-stdin rejects console handles",
            ));
        }
        Ok(())
    }

    /// Validates that `STD_INPUT_HANDLE` is a non-console pipe and duplicates it
    /// into a non-inheritable [`OwnedHandle`].
    pub fn dup_stdin_pipe_noninheritable() -> io::Result<OwnedHandle> {
        // SAFETY: `GetStdHandle` returns a borrowed process standard handle or
        // null/`INVALID_HANDLE_VALUE`, never transferring ownership.
        #[allow(unsafe_code)]
        let stdin = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        require_non_console_pipe_handle(stdin)?;
        let mut dup: HANDLE = null_mut();
        // SAFETY: `GetCurrentProcess()` is a pseudo-handle; `stdin` was verified
        // non-null/valid above; `bInheritHandle = FALSE` prevents inheritance.
        #[allow(unsafe_code)]
        let ok = unsafe {
            let self_proc = GetCurrentProcess();
            DuplicateHandle(
                self_proc,
                stdin,
                self_proc,
                &mut dup,
                0,
                FALSE,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        owned_handle(dup)
    }

    /// Cancelable watcher that drains a pipe handle until EOF and invokes a callback.
    ///
    /// Dropping the watcher cancels the blocking `ReadFile` via `CancelSynchronousIo`
    /// and joins the watcher thread so shutdown never hangs on an open writer.
    pub struct PipeEofWatcher {
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        done: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread_handle: Option<OwnedHandle>,
        pipe_raw: usize,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl PipeEofWatcher {
        /// Starts draining `handle` on a dedicated OS thread until EOF or drop.
        pub fn spawn(
            handle: OwnedHandle,
            on_eof: impl FnOnce() + Send + 'static,
        ) -> io::Result<Self> {
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::{Arc, mpsc};

            require_non_console_pipe_handle(handle.as_raw_handle())?;
            let pipe_raw = handle.as_raw_handle() as usize;
            let cancelled = Arc::new(AtomicBool::new(false));
            let done = Arc::new(AtomicBool::new(false));
            let (tid_tx, tid_rx) = mpsc::sync_channel::<u32>(1);
            let thread_cancelled = Arc::clone(&cancelled);
            let thread_done = Arc::clone(&done);
            let join = std::thread::Builder::new()
                .name("oc-stdin-eof".into())
                .spawn(move || {
                    // SAFETY: returns the calling thread's numeric identifier.
                    #[allow(unsafe_code)]
                    let tid = unsafe { GetCurrentThreadId() };
                    let _ = tid_tx.send(tid);
                    let mut buf = [0_u8; 256];
                    let mut reached_eof = false;
                    while !thread_cancelled.load(Ordering::Acquire) {
                        let mut read_bytes: u32 = 0;
                        // SAFETY: `handle` stays owned by this thread until exit;
                        // `buf` and `read_bytes` are valid writable stack storage.
                        #[allow(unsafe_code)]
                        let ok = unsafe {
                            ReadFile(
                                handle.as_raw_handle(),
                                buf.as_mut_ptr(),
                                buf.len() as u32,
                                &mut read_bytes,
                                null_mut(),
                            )
                        };
                        if ok != FALSE {
                            if read_bytes == 0 {
                                reached_eof = true;
                                break;
                            }
                            continue;
                        }
                        let err = io::Error::last_os_error();
                        match err.raw_os_error().map(|code| code as u32) {
                            Some(ERROR_BROKEN_PIPE) => {
                                reached_eof = true;
                                break;
                            }
                            Some(ERROR_OPERATION_ABORTED) => break,
                            _ => {
                                reached_eof = true;
                                break;
                            }
                        }
                    }
                    thread_done.store(true, Ordering::Release);
                    if reached_eof && !thread_cancelled.load(Ordering::Acquire) {
                        on_eof();
                    }
                })?;
            let tid = tid_rx.recv().map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "stdin watcher exited early")
            })?;
            // SAFETY: `tid` belongs to the thread just spawned in this process.
            #[allow(unsafe_code)]
            let raw_thread = unsafe { OpenThread(THREAD_TERMINATE, FALSE, tid) };
            let thread_handle = owned_handle(raw_thread).ok();
            Ok(Self {
                cancelled,
                done,
                thread_handle,
                pipe_raw,
                join: Some(join),
            })
        }
    }

    impl Drop for PipeEofWatcher {
        fn drop(&mut self) {
            use std::sync::atomic::Ordering;

            self.cancelled.store(true, Ordering::Release);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !self.done.load(Ordering::Acquire) {
                if let Some(thread) = &self.thread_handle {
                    // SAFETY: `thread` is an owned handle to the watcher thread with
                    // `THREAD_TERMINATE` rights.
                    #[allow(unsafe_code)]
                    let ok = unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
                    if ok != FALSE {
                        break;
                    }
                    let code = io::Error::last_os_error().raw_os_error().map(|c| c as u32);
                    if code != Some(ERROR_NOT_FOUND) {
                        break;
                    }
                } else {
                    // SAFETY: handle remains owned by the watcher thread while `done` is false.
                    #[allow(unsafe_code)]
                    unsafe {
                        CancelIoEx(self.pipe_raw as HANDLE, null_mut());
                    }
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }
}

#[cfg(windows)]
pub use windows_impl::{
    PipeEofWatcher, adopt_overlapped_pipe_client, create_async_parent_sync_child_pipe_pair,
    create_tokio_named_pipe_server_with_sddl, create_unregistered_overlapped_pipe_pair,
    dup_stdin_pipe_noninheritable, duplicate_handle_into_process, pipe_client_is_builtin_admin,
    pipe_client_user_sid, pipe_server_user_sid, resume_process, set_exclusive_addr_use,
    suspend_process,
};

#[cfg(windows)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::os::windows::io::{AsHandle, AsSocket, FromRawHandle, IntoRawHandle, OwnedHandle};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpSocket;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    static NONCE: AtomicU64 = AtomicU64::new(0);

    fn test_pipe_name(tag: &str) -> String {
        format!(
            r"\\.\pipe\open-compute-win32-ipc-{tag}-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn duplicate_handle_roundtrip_into_self() {
        let name = test_pipe_name("dup");
        let (server, _client) = create_unregistered_overlapped_pipe_pair(
            &name,
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)",
        )
        .unwrap();
        // SAFETY: pseudo-handle is valid for the duration of the call.
        #[allow(unsafe_code)]
        let self_proc =
            unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(GetCurrentProcess()) };
        let raw_dup = duplicate_handle_into_process(server.as_handle(), self_proc, false).unwrap();
        assert_ne!(raw_dup, 0);
        // SAFETY: `raw_dup` was just duplicated into this process and nothing else owns it.
        #[allow(unsafe_code)]
        let _owned_dup = unsafe { OwnedHandle::from_raw_handle(raw_dup as usize as *mut _) };
    }

    #[tokio::test]
    async fn pipe_pair_adopt_and_exchange() {
        let name = test_pipe_name("pair");
        let (server_raw, client_raw) = create_unregistered_overlapped_pipe_pair(
            &name,
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)",
        )
        .unwrap();
        let server_u64 = server_raw.into_raw_handle() as usize as u64;
        let client_u64 = client_raw.into_raw_handle() as usize as u64;
        let mut server = adopt_overlapped_pipe_client(server_u64).unwrap();
        let mut client = adopt_overlapped_pipe_client(client_u64).unwrap();

        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");

        let csid = pipe_client_user_sid(server.as_handle()).unwrap();
        let ssid = pipe_server_user_sid(client.as_handle()).unwrap();
        assert!(csid.starts_with("S-1-"), "{csid}");
        assert_eq!(csid, ssid);
    }

    #[tokio::test]
    async fn async_parent_sync_child_pipe_pair_exchanges_bytes() {
        use std::io::{Read, Write};
        let name = test_pipe_name("async-sync");
        let (mut parent, child) = create_async_parent_sync_child_pipe_pair(
            &name,
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)",
        )
        .unwrap();
        let worker = std::thread::spawn(move || {
            let mut file = std::fs::File::from(child);
            file.write_all(b"hello").unwrap();
            file.flush().unwrap();
            let mut reply = [0u8; 5];
            file.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"world");
        });
        let mut buf = [0u8; 5];
        parent.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        parent.write_all(b"world").await.unwrap();
        parent.flush().await.unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn adopt_rejects_invalid_and_non_pipe_handles() {
        use std::os::windows::io::AsRawHandle;
        assert_eq!(
            adopt_overlapped_pipe_client(0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            adopt_overlapped_pipe_client(usize::MAX as u64)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let file = tempfile::tempfile().unwrap();
        let raw = file.as_raw_handle() as usize as u64;
        assert_eq!(
            adopt_overlapped_pipe_client(raw).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[tokio::test]
    async fn set_exclusive_addr_use_succeeds_before_bind() {
        let socket = TcpSocket::new_v4().unwrap();
        set_exclusive_addr_use(socket.as_socket()).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    }

    struct ChildGuard(Option<std::process::Child>);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn powershell_command() -> std::process::Command {
        if let Some(root) = std::env::var_os("SystemRoot") {
            let candidate = std::path::PathBuf::from(root)
                .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
            if candidate.is_file() {
                return std::process::Command::new(candidate);
            }
        }
        std::process::Command::new("powershell.exe")
    }

    #[test]
    fn suspend_and_resume_child_process() {
        assert_eq!(
            suspend_process(0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            resume_process(0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let child = powershell_command()
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn PowerShell sleeper");
        let pid = child.id();
        let mut guard = ChildGuard(Some(child));

        suspend_process(pid).expect("suspend child process");
        resume_process(pid).expect("resume child process");

        let mut child = guard.0.take().unwrap();
        child.kill().expect("kill child process");
        let _ = child.wait().expect("wait child process");
    }

    fn test_sync_pipe() -> (OwnedHandle, OwnedHandle) {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::Foundation::{FALSE, HANDLE};
        use windows_sys::Win32::System::Pipes::CreatePipe;

        let mut read_raw: HANDLE = null_mut();
        let mut write_raw: HANDLE = null_mut();
        // SAFETY: `read_raw` and `write_raw` are valid writable out-pointers;
        // null security attributes create non-inheritable anonymous pipe handles.
        #[allow(unsafe_code)]
        let ok = unsafe { CreatePipe(&mut read_raw, &mut write_raw, null(), 0) };
        assert_ne!(
            ok,
            FALSE,
            "CreatePipe failed: {}",
            io::Error::last_os_error()
        );
        // SAFETY: `CreatePipe` succeeded and transferred unique ownership of both handles.
        #[allow(unsafe_code)]
        unsafe {
            (
                OwnedHandle::from_raw_handle(read_raw),
                OwnedHandle::from_raw_handle(write_raw),
            )
        }
    }

    #[test]
    fn pipe_eof_watcher_detects_eof_and_cancels_cleanly() {
        use std::io::Write;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        // 1. Rejects non-pipe handles (regular file).
        let file = tempfile::tempfile().unwrap();
        let file_handle: OwnedHandle = file.into();
        let err = match PipeEofWatcher::spawn(file_handle, || {}) {
            Ok(_) => panic!("expected regular file to be rejected"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // 2. Drains bytes and fires callback on writer close.
        let (read_end, write_end) = test_sync_pipe();
        let (tx, rx) = mpsc::channel();
        let watcher = PipeEofWatcher::spawn(read_end, move || {
            let _ = tx.send(());
        })
        .unwrap();
        let mut writer = std::fs::File::from(write_end);
        writer.write_all(b"ignored-bytes").unwrap();
        writer.flush().unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());
        drop(writer);
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(watcher);

        // 3. Cancels cleanly on drop while writer stays open.
        let (read_end2, write_end2) = test_sync_pipe();
        let (tx2, rx2) = mpsc::channel();
        let watcher2 = PipeEofWatcher::spawn(read_end2, move || {
            let _ = tx2.send(());
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let started = Instant::now();
        drop(watcher2);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(rx2.try_recv().is_err());
        drop(write_end2);
    }
}
