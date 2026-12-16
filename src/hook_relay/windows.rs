use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;

use sha2::{Digest, Sha256};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL_SIZE_INFORMATION, AclSizeInformation, CopySid,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetLengthSid,
    GetSecurityDescriptorDacl, GetTokenInformation, IsValidSid, IsWellKnownSid,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, DELETE, FILE_APPEND_DATA,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA,
    GetFileInformationByHandle, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL, ReOpenFile, WRITE_DAC,
    WRITE_OWNER,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::{Address, unavailable};

pub(super) type ServerStream = NamedPipeServer;

struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: this allocation came from the security conversion APIs' LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

struct Sid(Vec<u32>);

impl Sid {
    fn as_psid(&self) -> PSID {
        self.0.as_ptr().cast_mut().cast()
    }
}

fn user_sid(process: HANDLE) -> io::Result<Sid> {
    // SAFETY: handles are live and all output pointers reference initialized writable storage.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return Err(unavailable());
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut bytes = 0;
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut bytes,
        );
        if bytes < size_of::<TOKEN_USER>() as u32 || bytes > 64 * 1024 {
            return Err(unavailable());
        }
        let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        ) == 0
        {
            return Err(unavailable());
        }
        let sid = (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        if sid.is_null() || IsValidSid(sid) == 0 {
            return Err(unavailable());
        }
        let len = GetLengthSid(sid);
        if len == 0 || len > 1024 {
            return Err(unavailable());
        }
        let mut out = vec![0u32; (len as usize).div_ceil(4)];
        if CopySid(len, out.as_mut_ptr().cast(), sid) == 0 {
            return Err(unavailable());
        }
        Ok(Sid(out))
    }
}

fn sid_string(sid: PSID) -> io::Result<String> {
    // SAFETY: `sid` is a valid SID; `Local` releases the converted buffer.
    unsafe {
        let mut text = ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return Err(unavailable());
        }
        let allocation = Local(text.cast());
        let mut length = 0;
        while *text.add(length) != 0 {
            length += 1;
        }
        let result =
            String::from_utf16(std::slice::from_raw_parts(text, length)).map_err(|_| unavailable());
        drop(allocation);
        result
    }
}

fn current_user_sid() -> io::Result<Sid> {
    // SAFETY: GetCurrentProcess returns the current process's pseudo-handle.
    user_sid(unsafe { GetCurrentProcess() })
}

fn user(process: HANDLE) -> io::Result<String> {
    sid_string(user_sid(process)?.as_psid())
}

fn current_user() -> io::Result<String> {
    sid_string(current_user_sid()?.as_psid())
}

fn owner_only_sd(owner: &str, inherit: bool) -> io::Result<Local> {
    let ace = if inherit {
        "(A;OICI;GA;;;"
    } else {
        "(A;;GA;;;"
    };
    let descriptor: Vec<u16> = format!("D:P{ace}{owner})\0").encode_utf16().collect();
    let mut security = ptr::null_mut();
    // SAFETY: the NUL-terminated SDDL lives across conversion; `Local` frees `security`.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor.as_ptr(),
            SDDL_REVISION_1,
            &mut security,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(unavailable());
    }
    Ok(Local(security))
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "interior NUL in path",
        ));
    }
    wide.push(0);
    Ok(wide)
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let owner = current_user()?;
    let sd = owner_only_sd(&owner, true)?;
    let wide = wide_path(path)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    // SAFETY: `wide` is NUL-terminated and `sd` outlives `CreateDirectoryW`.
    if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
        return Ok(());
    }
    Err(error)
}

pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_private_dir_all(parent)?;
    }
    create_private_dir(path)
}

pub fn open_private_file(path: &Path, create: bool) -> io::Result<File> {
    let wide = wide_path(path)?;
    let sd = if create {
        Some(owner_only_sd(&current_user()?, false)?)
    } else {
        None
    };
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.as_ref().map_or(ptr::null_mut(), |sd| sd.0),
        bInheritHandle: 0,
    };
    let access = if create {
        GENERIC_READ | GENERIC_WRITE
    } else {
        GENERIC_READ
    };
    let disposition = if create { OPEN_ALWAYS } else { OPEN_EXISTING };
    // SAFETY: `wide` is NUL-terminated; `FILE_FLAG_OPEN_REPARSE_POINT` avoids following links.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            if create {
                &mut attributes
            } else {
                ptr::null_mut()
            },
            disposition,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CreateFileW` returned a fresh owned file handle.
    let file = unsafe { File::from_raw_handle(handle.cast()) };
    if !verify_handle(file.as_raw_handle().cast(), false, false)? {
        return Err(io::Error::other("file is not private"));
    }
    Ok(file)
}

pub fn protect_private_file(file: &File) -> io::Result<()> {
    let sd = owner_only_sd(&current_user()?, false)?;
    let (mut present, mut defaulted, mut dacl) = (0, 0, ptr::null_mut());
    // SAFETY: `sd.0` is a valid security descriptor owned by `sd`.
    if unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) } == 0
        || present == 0
        || dacl.is_null()
    {
        return Err(unavailable());
    }
    // SAFETY: `file` is live; `ReOpenFile` opens a `WRITE_DAC` handle on the same file object.
    let reopened = unsafe {
        ReOpenFile(
            file.as_raw_handle().cast(),
            WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if reopened == INVALID_HANDLE_VALUE || reopened.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `reopened` is an owned kernel handle; `dacl` lives inside `sd`.
    let reopened = unsafe { OwnedHandle::from_raw_handle(reopened.cast()) };
    let status = unsafe {
        SetSecurityInfo(
            reopened.as_raw_handle().cast(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

pub fn verify_private_path(path: &Path, directory: bool) -> bool {
    verify_path(path, directory, false).unwrap_or(false)
}

pub fn verify_shared_dir_path(path: &Path) -> bool {
    verify_path(path, true, true).unwrap_or(false)
}

fn verify_path(path: &Path, directory: bool, shared_dir: bool) -> io::Result<bool> {
    let wide = wide_path(path)?;
    // SAFETY: `wide` is NUL-terminated; opens the entry itself without following reparse points.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            READ_CONTROL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `handle` is a fresh owned kernel handle.
    let owned = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };
    verify_handle(owned.as_raw_handle().cast(), directory, shared_dir)
}

fn is_trusted_sid(sid: PSID, current: &Sid) -> bool {
    // SAFETY: caller passes a validated `PSID` and live current-user `Sid`.
    unsafe {
        EqualSid(sid, current.as_psid()) != 0
            || IsWellKnownSid(sid, WinLocalSystemSid) != 0
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
    }
}

fn verify_handle(handle: HANDLE, directory: bool, shared_dir: bool) -> io::Result<bool> {
    const WRITE_RIGHTS: u32 = GENERIC_ALL
        | GENERIC_WRITE
        | WRITE_DAC
        | WRITE_OWNER
        | DELETE
        | FILE_WRITE_DATA
        | FILE_APPEND_DATA
        | FILE_WRITE_EA
        | FILE_WRITE_ATTRIBUTES
        | FILE_DELETE_CHILD;

    let current = current_user_sid()?;
    // SAFETY: `handle` is live and `info` is valid zeroed output storage.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Ok(false);
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Ok(false);
    }
    let (mut owner_sid, mut dacl, mut sd) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
    // SAFETY: `handle` is live; `Local` frees `sd`.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner_sid,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut sd,
        )
    };
    if status != 0 {
        return Ok(false);
    }
    let _sd = Local(sd);
    if owner_sid.is_null()
        || dacl.is_null()
        || unsafe { IsValidSid(owner_sid) } == 0
        || !is_trusted_sid(owner_sid, &current)
    {
        return Ok(false);
    }
    let mut acl_info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` points inside `sd`.
    if unsafe {
        GetAclInformation(
            dacl,
            (&raw mut acl_info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Ok(false);
    }
    for index in 0..acl_info.AceCount {
        let mut ace_ptr = ptr::null_mut();
        // SAFETY: `index < acl_info.AceCount`.
        if unsafe { GetAce(dacl, index, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            return Ok(false);
        }
        // SAFETY: `GetAce` yields a valid `ACE_HEADER` within `dacl`.
        let header = unsafe { *ace_ptr.cast::<ACE_HEADER>() };
        if u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE {
            continue;
        }
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || (header.AceSize as usize) < size_of::<ACCESS_ALLOWED_ACE>()
        {
            return Ok(false);
        }
        // SAFETY: `AceType` and `AceSize` were checked above.
        let ace = unsafe { &*ace_ptr.cast::<ACCESS_ALLOWED_ACE>() };
        let ace_sid = (&raw const ace.SidStart).cast::<c_void>().cast_mut();
        // SAFETY: `ace_sid` points inside the ACE buffer.
        if unsafe { IsValidSid(ace_sid) } == 0 {
            return Ok(false);
        }
        let sid_end = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart)
            + unsafe { GetLengthSid(ace_sid) } as usize;
        if sid_end > header.AceSize as usize {
            return Ok(false);
        }
        let trusted = is_trusted_sid(ace_sid, &current);
        if !trusted && (!shared_dir || ace.Mask & WRITE_RIGHTS != 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn name(address: &Address, user: &str) -> String {
    let key = Sha256::digest(format!("{}\0{user}", address.key));
    format!(r"\\.\pipe\agentscm-hook-{}", crate::store::hex_encode(&key))
}

pub(super) async fn connect(address: &Address) -> io::Result<NamedPipeClient> {
    let owner = current_user()?;
    let stream = ClientOptions::new().open(name(address, &owner))?;
    // SAFETY: the pipe handle is live; OpenProcess returns a new owned query-only handle.
    unsafe {
        let mut process_id = 0;
        if GetNamedPipeServerProcessId(stream.as_raw_handle(), &mut process_id) == 0 {
            return Err(unavailable());
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id);
        if process.is_null() {
            return Err(unavailable());
        }
        let process = OwnedHandle::from_raw_handle(process);
        if user(process.as_raw_handle())? != owner {
            return Err(unavailable());
        }
    }
    Ok(stream)
}

fn pipe(name: &str, owner: &str, first: bool) -> io::Result<NamedPipeServer> {
    let allocation = owner_only_sd(owner, false)?;
    // SAFETY: `allocation.0` lives through pipe creation; only this user's SID gets access.
    unsafe {
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: allocation.0,
            bInheritHandle: 0,
        };
        let result = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                name,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            );
        drop(allocation);
        result
    }
}

pub(super) struct Listener {
    pipe: NamedPipeServer,
    name: String,
    owner: String,
}

impl Listener {
    pub(super) fn bind(address: &Address) -> io::Result<Option<Self>> {
        let owner = current_user()?;
        let name = name(address, &owner);
        match pipe(&name, &owner, true) {
            Ok(pipe) => Ok(Some(Self { pipe, name, owner })),
            Err(error) if error.raw_os_error() == Some(5) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn accept(&mut self) -> io::Result<ServerStream> {
        self.pipe.connect().await?;
        let next = pipe(&self.name, &self.owner, false)?;
        Ok(std::mem::replace(&mut self.pipe, next))
    }
}
