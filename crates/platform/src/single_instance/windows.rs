//! Windows: a named pipe per user and session, open to this user only, refusing remote clients.
//!
//! The pipe name is guessable, so another user could create it first. `lock_path` is in the user's
//! private AppData and decides ownership, and an owner that cannot create the first instance runs
//! standalone. Once it has the name it never lets go: the next instance exists before a connection
//! is handed over. A client sends nothing until it has checked that the pipe belongs to its own user,
//! which only an administrator can fake, and it lets the server identify it but not act as it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    EqualSid, GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use super::sanitise;

fn session() -> String {
    let mut id = 0u32;
    // SAFETY: `id` is a valid out-pointer for the call.
    let _ = unsafe { ProcessIdToSessionId(std::process::id(), &mut id) };
    let user = std::env::var("USERNAME").unwrap_or_default();
    format!("{}-{id}", sanitise(&user))
}

fn pipe_name() -> String {
    format!(r"\\.\pipe\md-viewer-1-{}", session())
}

pub fn lock_path() -> io::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no LOCALAPPDATA"))?;
    let dir = PathBuf::from(base).join("md-viewer-1");
    fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{}.lock", session())))
}

/// The user this process runs as: a `TOKEN_USER` followed by the SID it points to.
struct CurrentUser(Vec<u64>);

impl CurrentUser {
    fn read() -> io::Result<Self> {
        let mut token = HANDLE::default();
        // SAFETY: the current process handle is always valid and `token` is a valid out-pointer.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(io::Error::from)?;
        // Room for the longest SID, in u64s so the buffer is aligned for the structure.
        let mut buffer = vec![0u64; (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(8)];
        let len = size_of_val(buffer.as_slice()) as u32;
        let mut used = 0u32;
        // SAFETY: `token` is live, and the buffer is writable for `len` bytes.
        let read = unsafe { GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), len, &mut used) };
        // SAFETY: the handle is ours and is not used after this.
        unsafe {
            let _ = CloseHandle(token);
        }
        read.map_err(io::Error::from)?;
        Ok(Self(buffer))
    }

    /// Points into `self`, so it must not outlive it.
    fn sid(&self) -> PSID {
        // SAFETY: `read` filled the buffer with a TOKEN_USER, and it is aligned for one.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    /// In the `S-1-...` form.
    fn sid_string(&self) -> io::Result<String> {
        let mut text = PWSTR::null();
        // SAFETY: the SID is valid while `self` lives and `text` is a valid out-pointer.
        unsafe { ConvertSidToStringSidW(self.sid(), &mut text) }.map_err(io::Error::from)?;
        // SAFETY: the call above set `text` to a NUL-terminated string, which is freed once, after the copy.
        let copy = unsafe {
            let copy = text.to_string();
            let _ = LocalFree(Some(HLOCAL(text.0.cast())));
            copy
        };
        copy.map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad SID text"))
    }
}

/// Refuses a pipe that another user created. Setting an owner other than oneself takes an
/// administrator's privilege, so the owner can be trusted where the name cannot.
fn check_owner(pipe: &File) -> io::Result<()> {
    let user = CurrentUser::read()?;
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is live for the call and both out-pointers are valid.
    let status = unsafe {
        GetSecurityInfo(
            HANDLE(pipe.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    // SAFETY: `owner` points into `descriptor`, which is still allocated, and `user` is live.
    let ours = !owner.is_invalid() && unsafe { EqualSid(owner, user.sid()) }.is_ok();
    // SAFETY: the descriptor came from the call above; neither it nor `owner` is used again.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
    }
    if ours {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "the pipe belongs to another user"))
    }
}

fn create_instance(name: &str, first: bool) -> io::Result<HANDLE> {
    // The owner is named because an elevated process would otherwise create the pipe as the
    // Administrators group, which `check_owner` refuses. Protected DACL: full access for the
    // owner, nobody else.
    let sddl = HSTRING::from(format!("O:{}D:P(A;;GA;;;OW)", CurrentUser::read()?.sid_string()?));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` outlives the call and `descriptor` is a valid out-pointer.
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut descriptor, None) }
    .map_err(io::Error::from)?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let name = HSTRING::from(name);
    let mode = if first { PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE } else { PIPE_ACCESS_DUPLEX };
    // SAFETY: `name` is NUL-terminated and `attrs` outlives the call.
    let handle = unsafe {
        CreateNamedPipeW(
            &name,
            mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            Some(&attrs),
        )
    };
    // SAFETY: the descriptor came from the conversion above and is not used again.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
    }
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

pub struct Listener {
    name: String,
    /// The instance the next client connects to. There is always one, so the name stays ours.
    next: std::sync::Mutex<isize>,
}

impl Listener {
    pub fn bind() -> io::Result<Self> {
        Self::bind_to(pipe_name())
    }

    fn bind_to(name: String) -> io::Result<Self> {
        let first = create_instance(&name, true)?;
        Ok(Self { name, next: std::sync::Mutex::new(first.0 as isize) })
    }

    pub fn accept(&self) -> io::Result<Conn> {
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let handle = HANDLE(*next as *mut _);
        // SAFETY: `handle` is a live pipe instance, used synchronously.
        let connected = match unsafe { ConnectNamedPipe(handle, None) } {
            Err(e) if e.code() != ERROR_PIPE_CONNECTED.to_hresult() => Err(io::Error::from(e)),
            _ => Ok(()),
        };
        // Replaced before this instance is handed over or closed, so the name is never free.
        match create_instance(&self.name, false) {
            Ok(replacement) => *next = replacement.0 as isize,
            Err(e) => {
                // Keep this instance instead. The client sees it close, and tries again.
                // SAFETY: the handle is live and stays ours.
                unsafe {
                    let _ = DisconnectNamedPipe(handle);
                }
                return Err(e);
            }
        }
        // Closes the instance if the connection failed.
        let conn = Conn::Server(handle.0 as isize);
        connected.map(|()| conn)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let next = self.next.get_mut().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the handle is ours and is not used after this.
        unsafe {
            let _ = CloseHandle(HANDLE(*next as *mut _));
        }
    }
}

pub enum Conn {
    Server(isize),
    Client(File),
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Client(f) => f.read(buf),
            Conn::Server(h) => {
                let mut n = 0u32;
                // SAFETY: the handle is live for the life of `Conn`, and the buffer is valid.
                unsafe { ReadFile(HANDLE(*h as *mut _), Some(buf), Some(&mut n), None) }.map_err(io::Error::from)?;
                Ok(n as usize)
            }
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Client(f) => f.write(buf),
            Conn::Server(h) => {
                let mut n = 0u32;
                // SAFETY: the handle is live for the life of `Conn`, and the buffer is valid.
                unsafe { WriteFile(HANDLE(*h as *mut _), Some(buf), Some(&mut n), None) }.map_err(io::Error::from)?;
                Ok(n as usize)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Client(f) => f.flush(),
            Conn::Server(_) => Ok(()),
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Conn::Server(h) = self {
            let handle = HANDLE(*h as *mut _);
            // SAFETY: the handle is ours and is not used after this.
            unsafe {
                let _ = DisconnectNamedPipe(handle);
                let _ = CloseHandle(handle);
            }
        }
    }
}

pub fn connect() -> io::Result<Conn> {
    connect_to(&pipe_name())
}

fn connect_to(name: &str) -> io::Result<Conn> {
    let pipe = OpenOptions::new().read(true).write(true).security_qos_flags(SECURITY_IDENTIFICATION.0).open(name)?;
    check_owner(&pipe)?;
    Ok(Conn::Client(pipe))
}

/// Windows only lets the foreground process hand over the foreground, and that is this launch.
pub fn allow_foreground(owner_pid: u32) {
    // SAFETY: plain value; failure only means the owner's window flashes instead of coming forward.
    unsafe {
        let _ = AllowSetForegroundWindow(owner_pid);
    }
}

pub fn path_bytes(p: &Path) -> Vec<u8> {
    p.to_string_lossy().into_owned().into_bytes()
}

pub fn path_from_bytes(b: &[u8]) -> io::Result<PathBuf> {
    std::str::from_utf8(b).map(PathBuf::from).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "path is not UTF-8"))
}

pub fn is_remote_path(p: &Path) -> bool {
    // Either slash counts, as it does for Windows: `/\\server\share` is a network path too.
    let s = p.as_os_str().to_string_lossy().replace('/', "\\");
    s.starts_with(r"\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Not the real name, as the app may be running on the machine that runs the tests.
    fn test_name(tag: &str) -> String {
        format!(r"\\.\pipe\md-viewer-test-{}-{tag}", std::process::id())
    }

    #[test]
    fn a_pipe_this_process_created_passes_the_owner_check() {
        let name = test_name("own");
        let listener = Listener::bind_to(name.clone()).unwrap();
        let client = std::thread::spawn(move || {
            let mut conn = connect_to(&name).unwrap();
            conn.write_all(b"ping").unwrap();
            let mut answer = [0u8; 4];
            conn.read_exact(&mut answer).unwrap();
            answer
        });
        let mut conn = listener.accept().unwrap();
        let mut sent = [0u8; 4];
        conn.read_exact(&mut sent).unwrap();
        assert_eq!(&sent, b"ping");
        conn.write_all(b"pong").unwrap();
        assert_eq!(&client.join().unwrap(), b"pong");
    }

    #[test]
    fn something_another_user_owns_is_refused() {
        // A system file stands in for a squatter's pipe: the check only looks at the handle's owner.
        let root = std::env::var_os("SystemRoot").unwrap();
        let file = File::open(PathBuf::from(root).join(r"System32\kernel32.dll")).unwrap();
        assert_eq!(check_owner(&file).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn the_name_stays_held_after_a_connection() {
        let name = test_name("held");
        let listener = Listener::bind_to(name.clone()).unwrap();
        for _ in 0..2 {
            let client = connect_to(&name).unwrap();
            let conn = listener.accept().unwrap();
            drop((client, conn));
            assert!(create_instance(&name, true).is_err(), "the name was free");
        }
        drop(listener);
        assert!(Listener::bind_to(name).is_ok(), "the name was not released");
    }
}
