use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;

use anyhow::{Context, Result};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_PIPE_BUSY, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::core::PWSTR;

use super::Connection;

pub(super) struct Listener {
    name: String,
    descriptor: SecurityDescriptor,
    /// The instance that the next client will connect to.
    next: Option<NamedPipeServer>,
}

/// Create the pipe, restricted to the current user and to local clients.
pub(super) fn bind(_data_dir: &Path) -> Result<(Listener, String)> {
    let name = format!(r"\\.\pipe\bubblepaw-host-{}", uuid::Uuid::new_v4().simple());
    let descriptor = SecurityDescriptor::current_user()?;
    let first = create_instance(&name, &descriptor, true)
        .with_context(|| format!("create named pipe {name}"))?;
    let endpoint = name.clone();
    Ok((
        Listener {
            name,
            descriptor,
            next: Some(first),
        },
        endpoint,
    ))
}

impl Listener {
    pub(super) async fn accept(&mut self) -> Result<Connection> {
        // Keep the pending instance owned by the listener across the await:
        // the host selects accept alongside primary/client completion.
        if self.next.is_none() {
            self.next = Some(create_instance(&self.name, &self.descriptor, false)?);
        }
        self.next
            .as_ref()
            .expect("pending pipe")
            .connect()
            .await
            .context("accept client")?;
        let next = create_instance(&self.name, &self.descriptor, false)?;
        let current = self.next.replace(next).expect("connected pipe");
        Ok(Box::new(current))
    }
}

/// Open the pipe that `host.json` names, then refuse it unless the process
/// serving it runs as the current user. The data directory may be writable by
/// other local users, so the pipe name alone is not trusted with the request.
pub(super) async fn connect(endpoint: &str) -> io::Result<Connection> {
    let client = ClientOptions::new().open(endpoint)?;
    verify_server_user(client.as_raw_handle())?;
    Ok(Box::new(client))
}

fn verify_server_user(pipe: HANDLE) -> io::Result<()> {
    let refuse = |detail: String| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to attach: the host pipe is not served by the current user ({detail}); host.json may point at another user's pipe"
            ),
        )
    };
    let mut pid = 0u32;
    // SAFETY: `pipe` is the open client handle; `pid` receives the server's id.
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) } == 0 {
        return Err(refuse(format!(
            "server process unknown: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: OpenProcess has no pointer arguments; a null result is checked.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(refuse(format!(
            "server process {pid} cannot be inspected: {}",
            io::Error::last_os_error()
        )));
    }
    let process = OwnedHandle(process);
    let server = process_user_sid(process.0)
        .map_err(|error| refuse(format!("server process {pid} user unknown: {error}")))?;
    if server != current_user_sid()? {
        return Err(refuse(format!("server process {pid} runs as {server}")));
    }
    Ok(())
}

/// A missing pipe (NotFound) or one with all instances busy is retried.
pub(super) fn is_retryable(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
}

fn create_instance(
    name: &str,
    descriptor: &SecurityDescriptor,
    first: bool,
) -> io::Result<NamedPipeServer> {
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true);
    // SAFETY: `attributes` and the descriptor it points to live across the call,
    // and CreateNamedPipe copies the descriptor.
    unsafe {
        options.create_with_security_attributes_raw(
            name,
            (&mut attributes as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
        )
    }
}

/// A self-relative security descriptor whose only ACE allows the current user.
struct SecurityDescriptor(*mut c_void);

// SAFETY: the descriptor is an immutable LocalAlloc buffer, read-only after
// creation and freed once by `Drop`, so sharing it across threads is sound.
unsafe impl Send for SecurityDescriptor {}
// SAFETY: as above; nothing mutates the buffer after creation.
unsafe impl Sync for SecurityDescriptor {}

impl SecurityDescriptor {
    fn current_user() -> io::Result<Self> {
        let sid = current_user_sid()?;
        // "D:P" is a protected DACL, so nothing is inherited from the parent.
        let sddl = to_wide(&format!("D:P(A;;GA;;;{sid})"));
        let mut descriptor: *mut c_void = null_mut();
        // SAFETY: `sddl` is NUL-terminated; on success `descriptor` holds a
        // LocalAlloc buffer that `Drop` releases.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW,
        // which documents LocalFree as the release call.
        unsafe { LocalFree(self.0) };
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess or OpenProcessToken and is
        // closed only here.
        unsafe { CloseHandle(self.0) };
    }
}

/// The current process user's SID in string form, such as `S-1-5-21-...`.
fn current_user_sid() -> io::Result<String> {
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
    process_user_sid(unsafe { GetCurrentProcess() })
}

/// The user SID of the process behind `process`, in string form.
fn process_user_sid(process: HANDLE) -> io::Result<String> {
    let mut raw: HANDLE = null_mut();
    // SAFETY: `process` is a valid process handle; `raw` receives a handle the guard closes.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle(raw);

    let mut needed = 0u32;
    // SAFETY: a null buffer with zero length only asks for the required size.
    unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed) };
    // A u64 buffer keeps the TOKEN_USER contents aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: the buffer is at least `needed` bytes long.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetTokenInformation wrote a TOKEN_USER at the start of the buffer.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };

    let mut sid_text: PWSTR = null_mut();
    // SAFETY: `user.User.Sid` points into `buffer`, which is still alive.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: on success `sid_text` is a NUL-terminated wide string.
    let text = unsafe {
        let len = (0..)
            .take_while(|&offset| *sid_text.add(offset) != 0)
            .count();
        String::from_utf16_lossy(std::slice::from_raw_parts(sid_text, len))
    };
    // SAFETY: ConvertSidToStringSidW allocates with LocalAlloc.
    unsafe { LocalFree(sid_text.cast()) };
    Ok(text)
}

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
