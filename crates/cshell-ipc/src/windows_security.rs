//! Audited Windows security boundary for per-user IPC objects.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::OnceLock;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetFileSecurityW,
    GetKernelObjectSecurity, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
    GetSecurityDescriptorOwner, GetTokenInformation, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_ATTRIBUTES, SetFileSecurityW, TOKEN_ELEVATION, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER,
    TokenElevation, TokenOwner, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const SECURITY_INFORMATION: u32 = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
const SET_SECURITY_INFORMATION: u32 =
    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const OBJECT_INHERIT_ACE: u8 = 0x01;
const CONTAINER_INHERIT_ACE: u8 = 0x02;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_EXECUTE: u32 = 0x2000_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const FILE_GENERIC_READ: u32 = 0x0012_0089;
const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
const FILE_GENERIC_EXECUTE: u32 = 0x0012_00A0;
const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const LOCAL_SYSTEM_SID: &str = "S-1-5-18";
const BUILTIN_ADMINISTRATORS_SID: &str = "S-1-5-32-544";

/// Immutable process-wide cached self-relative Windows security descriptor.
struct CachedSecurityDescriptor(PSECURITY_DESCRIPTOR);

// SAFETY: A self-relative Windows security descriptor produced by
// `ConvertStringSecurityDescriptorToSecurityDescriptorW` is never mutated
// after creation and lives for the process lifetime inside a `OnceLock`.
unsafe impl Send for CachedSecurityDescriptor {}
// SAFETY: Read-only Win32 security inspection and kernel-object creation APIs
// read the immutable self-relative buffer without mutating it.
unsafe impl Sync for CachedSecurityDescriptor {}

static NON_INHERITABLE_DESCRIPTOR: OnceLock<CachedSecurityDescriptor> = OnceLock::new();
static INHERITABLE_DESCRIPTOR: OnceLock<CachedSecurityDescriptor> = OnceLock::new();
static ELEVATED_ADMIN_DEFAULT_OWNER: OnceLock<bool> = OnceLock::new();

fn cached_current_user_pointer(inheritable: bool) -> io::Result<PSECURITY_DESCRIPTOR> {
    let slot = if inheritable {
        &INHERITABLE_DESCRIPTOR
    } else {
        &NON_INHERITABLE_DESCRIPTOR
    };
    if let Some(cached) = slot.get() {
        return Ok(cached.0);
    }
    let sid = current_user_sid_string()?;
    let inheritance = if inheritable { "OICI" } else { "" };
    let sddl = if sid.eq_ignore_ascii_case(LOCAL_SYSTEM_SID) {
        format!("O:{sid}D:P(A;{inheritance};GA;;;SY)")
    } else {
        format!("O:{sid}D:P(A;{inheritance};GA;;;{sid})(A;{inheritance};GA;;;SY)")
    };
    let fresh = descriptor_from_sddl(&sddl)?;
    let ptr = fresh.pointer;
    match slot.set(CachedSecurityDescriptor(ptr)) {
        Ok(()) => {
            // Ownership transferred to the process-lifetime `OnceLock`.
            std::mem::forget(fresh);
            Ok(ptr)
        }
        Err(_) => slot
            .get()
            .map(|cached| cached.0)
            .ok_or_else(|| io::Error::other("security descriptor cache was not initialized")),
    }
}

/// Self-relative descriptor allocated by `LocalAlloc` inside the SDDL converter
/// (or borrowed from the process-wide immutable cache).
pub(crate) struct PrivateSecurityDescriptor {
    pointer: PSECURITY_DESCRIPTOR,
    owned: bool,
}

impl PrivateSecurityDescriptor {
    pub(crate) fn current_user(inheritable: bool) -> io::Result<Self> {
        Ok(Self {
            pointer: cached_current_user_pointer(inheritable)?,
            owned: false,
        })
    }

    pub(crate) fn security_attributes(&mut self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
            lpSecurityDescriptor: self.pointer,
            bInheritHandle: 0,
        }
    }

    pub(crate) fn create_named_pipe(
        &mut self,
        options: &ServerOptions,
        name: &str,
    ) -> io::Result<NamedPipeServer> {
        let mut attributes = self.security_attributes();
        // SAFETY: the security descriptor and attributes remain alive for the call;
        // Windows copies the descriptor while creating the kernel object.
        unsafe {
            options.create_with_security_attributes_raw(
                name,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            )
        }
    }
}

impl Drop for PrivateSecurityDescriptor {
    fn drop(&mut self) {
        if self.owned && !self.pointer.is_null() {
            // SAFETY: `pointer` came from the SDDL converter and is released once.
            unsafe {
                LocalFree(self.pointer);
            }
        }
    }
}

pub(crate) fn create_private_dir_exclusive(path: &Path) -> io::Result<()> {
    let mut descriptor = PrivateSecurityDescriptor::current_user(true)?;
    let wide = wide_path(path);
    let attributes = descriptor.security_attributes();
    // SAFETY: `wide` is NUL-terminated and `attributes` points to a valid
    // self-relative descriptor that outlives the Win32 call.
    if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut current: Option<&Path> = Some(path);
    while let Some(candidate) = current {
        if candidate.as_os_str().is_empty() {
            break;
        }
        match std::fs::symlink_metadata(candidate) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(PathBuf::from(candidate));
                current = candidate.parent();
            }
            Err(error) => return Err(error),
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let mut descriptor = PrivateSecurityDescriptor::current_user(true)?;
    for dir in missing.into_iter().rev() {
        let wide = wide_path(&dir);
        let attributes = descriptor.security_attributes();
        // SAFETY: `wide` is NUL-terminated and `attributes` points to a valid
        // self-relative descriptor that outlives the Win32 call.
        let created = unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) };
        if created == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
                return Err(error);
            }
        }
    }
    Ok(())
}

pub(crate) fn create_private_file(path: &Path, create_new: bool, read: bool) -> io::Result<File> {
    let mut descriptor = PrivateSecurityDescriptor::current_user(false)?;
    let attributes = descriptor.security_attributes();
    let wide = wide_path(path);
    let desired_access = GENERIC_WRITE | if read { GENERIC_READ } else { 0 };
    let share_mode = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let disposition = if create_new { CREATE_NEW } else { OPEN_ALWAYS };
    let flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT;
    // SAFETY: `wide` is NUL-terminated and `attributes` points to a valid
    // self-relative descriptor that outlives the Win32 call.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            share_mode,
            &attributes,
            disposition,
            flags,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `handle` is a newly opened, valid Windows file handle uniquely owned here.
    let file = unsafe { File::from_raw_handle(handle as _) };
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
        return Err(insecure("refusing non-regular or reparse-point IPC file"));
    }
    Ok(file)
}

pub(crate) fn replace_file_atomic(from: &Path, to: &Path) -> io::Result<()> {
    let from_wide = wide_path(from);
    let to_wide = wide_path(to);
    // SAFETY: both paths are valid NUL-terminated UTF-16 buffers.
    if unsafe {
        MoveFileExW(
            from_wide.as_ptr(),
            to_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn secure_path(path: &Path, inheritable: bool) -> io::Result<()> {
    let expected = PrivateSecurityDescriptor::current_user(inheritable)?;
    let path = wide_path(path);
    // Avoid redundant `SetFileSecurityW` NTFS metadata writes on every poll
    // only when the live ACL already satisfies owner, protected DACL,
    // normalized full-control rights, and exact inheritance scope.
    if validate_path_descriptor_exact(&path, &expected, inheritable).is_ok() {
        return Ok(());
    }
    let actual = read_path_descriptor(&path)?;
    let actual_parts = descriptor_parts(actual.as_ptr().cast_mut().cast())?;
    let expected_parts = descriptor_parts(expected.pointer)?;
    // SAFETY: descriptor parsing validated both owner SID pointers.
    let set_info = if unsafe { EqualSid(actual_parts.owner, expected_parts.owner) } != 0 {
        SET_SECURITY_INFORMATION
    } else if can_migrate_elevated_admin_owner(&actual_parts, &expected_parts)? {
        // Under an elevated Administrator token (`TokenIsElevated != 0` and
        // `TokenOwner == BUILTIN\Administrators`), legacy or externally created
        // private user directories (such as `%TEMP%` subdirs) inherit owner
        // `BUILTIN\Administrators` while keeping a DACL private to the user,
        // SYSTEM, and Administrators. Re-bind ownership only when BOTH the
        // elevated-admin token check AND the private-DACL check succeed.
        OWNER_SECURITY_INFORMATION | SET_SECURITY_INFORMATION
    } else {
        return Err(insecure(
            "security descriptor owner is not the current user",
        ));
    };
    // SAFETY: both pointers are valid and NUL-terminated/the descriptor outlives the call.
    if unsafe { SetFileSecurityW(path.as_ptr(), set_info, expected.pointer) } == 0 {
        return Err(io::Error::last_os_error());
    }
    validate_path_descriptor_exact(&path, &expected, inheritable)
}

pub(crate) fn validate_path(path: &Path, inheritable: bool) -> io::Result<()> {
    let expected = PrivateSecurityDescriptor::current_user(inheritable)?;
    validate_path_descriptor(&wide_path(path), &expected)
}

pub(crate) fn validate_named_pipe(server: &NamedPipeServer) -> io::Result<()> {
    let handle = server.as_raw_handle().cast::<c_void>();
    let expected = PrivateSecurityDescriptor::current_user(false)?;
    let actual = read_kernel_descriptor(handle)?;
    validate_descriptor(actual.as_ptr().cast_mut().cast(), expected.pointer)
}

fn descriptor_from_sddl(sddl: &str) -> io::Result<PrivateSecurityDescriptor> {
    let encoded: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut pointer = null_mut();
    // SAFETY: `encoded` is NUL-terminated and `pointer` is a valid out parameter.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            encoded.as_ptr(),
            SDDL_REVISION_1,
            &mut pointer,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(PrivateSecurityDescriptor {
        pointer,
        owned: true,
    })
}

fn current_user_sid_string() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: the pseudo process handle is valid and `token` is an out parameter.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle(token);

    let mut bytes_needed = 0_u32;
    // SAFETY: this is the documented sizing call; a null buffer with length zero is valid.
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut bytes_needed);
    }
    if bytes_needed == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut storage = aligned_storage(bytes_needed)?;
    // SAFETY: `storage` is aligned and contains at least `bytes_needed` writable bytes.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            storage.as_mut_ptr().cast(),
            bytes_needed,
            &mut bytes_needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful `TokenUser` query initializes a `TOKEN_USER` at the buffer start.
    let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
    sid_to_string(user.User.Sid)
}

fn current_token_owner_sid_string() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: the pseudo process handle is valid and `token` is an out parameter.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle(token);

    let mut bytes_needed = 0_u32;
    // SAFETY: this is the documented sizing call; a null buffer with length zero is valid.
    unsafe {
        GetTokenInformation(token.0, TokenOwner, null_mut(), 0, &mut bytes_needed);
    }
    if bytes_needed == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut storage = aligned_storage(bytes_needed)?;
    // SAFETY: `storage` is aligned and contains at least `bytes_needed` writable bytes.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenOwner,
            storage.as_mut_ptr().cast(),
            bytes_needed,
            &mut bytes_needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful `TokenOwner` query initializes a `TOKEN_OWNER` at the buffer start.
    let owner = unsafe { &*storage.as_ptr().cast::<TOKEN_OWNER>() };
    sid_to_string(owner.Owner)
}

fn current_token_is_elevated() -> io::Result<bool> {
    let mut token = null_mut();
    // SAFETY: the pseudo process handle is valid and `token` is an out parameter.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle(token);

    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned = 0_u32;
    // SAFETY: `elevation` is a properly sized and aligned `TOKEN_ELEVATION` output buffer.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            u32::try_from(size_of::<TOKEN_ELEVATION>()).unwrap_or(u32::MAX),
            &mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(elevation.TokenIsElevated != 0)
}

fn current_token_has_elevated_admin_default_owner() -> io::Result<bool> {
    if let Some(&cached) = ELEVATED_ADMIN_DEFAULT_OWNER.get() {
        return Ok(cached);
    }
    let elevated = current_token_is_elevated()?;
    let user_sid = current_user_sid_string()?;
    let owner_sid = current_token_owner_sid_string()?;
    let eligible = elevated
        && owner_sid.eq_ignore_ascii_case(BUILTIN_ADMINISTRATORS_SID)
        && !user_sid.eq_ignore_ascii_case(BUILTIN_ADMINISTRATORS_SID);
    let _ = ELEVATED_ADMIN_DEFAULT_OWNER.set(eligible);
    Ok(ELEVATED_ADMIN_DEFAULT_OWNER
        .get()
        .copied()
        .unwrap_or(eligible))
}

fn evaluate_elevated_admin_migration(
    is_elevated_admin_default_owner: bool,
    token_user_sid: &str,
    actual_owner_sid: &str,
    ace_sids: &[String],
) -> bool {
    if !is_elevated_admin_default_owner
        || !actual_owner_sid.eq_ignore_ascii_case(BUILTIN_ADMINISTRATORS_SID)
        || ace_sids.is_empty()
    {
        return false;
    }
    let mut grants_current_user = false;
    for sid in ace_sids {
        if sid.eq_ignore_ascii_case(token_user_sid) {
            grants_current_user = true;
        } else if !sid.eq_ignore_ascii_case(LOCAL_SYSTEM_SID)
            && !sid.eq_ignore_ascii_case(BUILTIN_ADMINISTRATORS_SID)
        {
            // Refuse to take ownership of any directory/file accessible to shared groups or other users.
            return false;
        }
    }
    grants_current_user
}

fn can_migrate_elevated_admin_owner(
    actual: &DescriptorParts,
    expected: &DescriptorParts,
) -> io::Result<bool> {
    if !current_token_has_elevated_admin_default_owner()? || actual.dacl.is_null() {
        return Ok(false);
    }
    let actual_owner_sid = sid_to_string(actual.owner)?;
    if !actual_owner_sid.eq_ignore_ascii_case(BUILTIN_ADMINISTRATORS_SID) {
        return Ok(false);
    }
    let token_user_sid = sid_to_string(expected.owner)?;
    let Ok(aces) = allowed_aces(actual.dacl) else {
        return Ok(false);
    };
    let mut ace_sids = Vec::with_capacity(aces.len());
    for ace in aces {
        ace_sids.push(sid_to_string(ace.sid)?);
    }
    Ok(evaluate_elevated_admin_migration(
        true,
        &token_user_sid,
        &actual_owner_sid,
        &ace_sids,
    ))
}

fn sid_to_string(sid: PSID) -> io::Result<String> {
    let mut encoded = null_mut();
    // SAFETY: `sid` comes from a successful token query and `encoded` is an out parameter.
    if unsafe { ConvertSidToStringSidW(sid, &mut encoded) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let encoded = LocalWideString(encoded);
    let mut length = 0_usize;
    // A Windows SID string is much shorter; the bound also protects malformed FFI output.
    while length <= 256 {
        // SAFETY: the converter returns a NUL-terminated allocation.
        if unsafe { *encoded.0.add(length) } == 0 {
            // SAFETY: all elements through `length` were checked inside the allocation.
            let units = unsafe { std::slice::from_raw_parts(encoded.0, length) };
            return String::from_utf16(units)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid user SID"));
        }
        length += 1;
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "user SID string exceeds the safety bound",
    ))
}

fn validate_path_descriptor(path: &[u16], expected: &PrivateSecurityDescriptor) -> io::Result<()> {
    let actual = read_path_descriptor(path)?;
    validate_descriptor(actual.as_ptr().cast_mut().cast(), expected.pointer)
}

fn validate_path_descriptor_exact(
    path: &[u16],
    expected: &PrivateSecurityDescriptor,
    inheritable: bool,
) -> io::Result<()> {
    let actual = read_path_descriptor(path)?;
    validate_descriptor_exact(
        actual.as_ptr().cast_mut().cast(),
        expected.pointer,
        inheritable,
    )
}

fn read_path_descriptor(path: &[u16]) -> io::Result<Vec<usize>> {
    let mut bytes_needed = 0_u32;
    // SAFETY: this is the documented sizing call with a valid path and null output buffer.
    unsafe {
        GetFileSecurityW(
            path.as_ptr(),
            SECURITY_INFORMATION,
            null_mut(),
            0,
            &mut bytes_needed,
        );
    }
    let mut storage = descriptor_storage(bytes_needed)?;
    // SAFETY: `storage` is aligned and large enough for the reported descriptor size.
    if unsafe {
        GetFileSecurityW(
            path.as_ptr(),
            SECURITY_INFORMATION,
            storage.as_mut_ptr().cast(),
            bytes_needed,
            &mut bytes_needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(storage)
}

fn read_kernel_descriptor(handle: HANDLE) -> io::Result<Vec<usize>> {
    let mut bytes_needed = 0_u32;
    // SAFETY: this is the documented sizing call for a live kernel handle.
    unsafe {
        GetKernelObjectSecurity(
            handle,
            SECURITY_INFORMATION,
            null_mut(),
            0,
            &mut bytes_needed,
        );
    }
    let mut storage = descriptor_storage(bytes_needed)?;
    // SAFETY: `storage` is aligned and large enough for the reported descriptor size.
    if unsafe {
        GetKernelObjectSecurity(
            handle,
            SECURITY_INFORMATION,
            storage.as_mut_ptr().cast(),
            bytes_needed,
            &mut bytes_needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(storage)
}

fn descriptor_storage(bytes_needed: u32) -> io::Result<Vec<usize>> {
    if bytes_needed == 0 {
        return Err(io::Error::last_os_error());
    }
    aligned_storage(bytes_needed)
}

fn aligned_storage(bytes_needed: u32) -> io::Result<Vec<usize>> {
    let bytes = usize::try_from(bytes_needed)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "security buffer is too large"))?;
    let words = bytes.div_ceil(size_of::<usize>());
    Ok(vec![0_usize; words])
}

struct AllowedAceEntry {
    sid: PSID,
    flags: u8,
    mask: u32,
}

fn normalize_file_access_mask(mask: u32) -> u32 {
    let mut effective = mask & !(GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL);
    if mask & GENERIC_ALL != 0 {
        effective |= FILE_ALL_ACCESS;
    }
    if mask & GENERIC_READ != 0 {
        effective |= FILE_GENERIC_READ;
    }
    if mask & GENERIC_WRITE != 0 {
        effective |= FILE_GENERIC_WRITE;
    }
    if mask & GENERIC_EXECUTE != 0 {
        effective |= FILE_GENERIC_EXECUTE;
    }
    effective
}

fn validate_descriptor(
    actual: PSECURITY_DESCRIPTOR,
    expected: PSECURITY_DESCRIPTOR,
) -> io::Result<()> {
    validate_descriptor_with_scope(actual, expected, None)
}

fn validate_descriptor_exact(
    actual: PSECURITY_DESCRIPTOR,
    expected: PSECURITY_DESCRIPTOR,
    inheritable: bool,
) -> io::Result<()> {
    validate_descriptor_with_scope(actual, expected, Some(inheritable))
}

fn validate_descriptor_with_scope(
    actual: PSECURITY_DESCRIPTOR,
    expected: PSECURITY_DESCRIPTOR,
    exact_file_inheritable: Option<bool>,
) -> io::Result<()> {
    let actual_parts = descriptor_parts(actual)?;
    let expected_parts = descriptor_parts(expected)?;
    // SAFETY: descriptor parsing validated both owner SID pointers.
    if unsafe { EqualSid(actual_parts.owner, expected_parts.owner) } == 0 {
        return Err(insecure(
            "security descriptor owner is not the current user",
        ));
    }
    if actual_parts.dacl.is_null() || expected_parts.dacl.is_null() {
        return Err(insecure("security descriptor has a null DACL"));
    }
    validate_allowed_principals(
        actual_parts.dacl,
        expected_parts.dacl,
        expected_parts.owner,
        exact_file_inheritable,
    )?;
    if actual_parts.control & SE_DACL_PROTECTED == 0 {
        return Err(insecure("security descriptor DACL permits inheritance"));
    }
    Ok(())
}

fn validate_allowed_principals(
    actual: *mut ACL,
    expected: *mut ACL,
    user: PSID,
    exact_file_inheritable: Option<bool>,
) -> io::Result<()> {
    let expected_aces = allowed_aces(expected)?;
    let system = expected_aces
        .iter()
        .map(|ace| ace.sid)
        // SAFETY: both SIDs belong to the live expected descriptor.
        .find(|sid| unsafe { EqualSid(*sid, user) } == 0);
    let expected_count = if system.is_some() { 2 } else { 1 };
    let actual_aces = allowed_aces(actual)?;
    if actual_aces.len() != expected_count {
        return Err(insecure(
            "security descriptor DACL has an unexpected principal count",
        ));
    }
    let expected_flags = exact_file_inheritable.map(|inheritable| {
        if inheritable {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        }
    });
    let mut has_user = false;
    let mut has_system = system.is_none();
    for ace in actual_aces {
        if let Some(required_flags) = expected_flags {
            if ace.flags != required_flags {
                return Err(insecure(
                    "security descriptor ACE inheritance scope does not match policy",
                ));
            }
            if normalize_file_access_mask(ace.mask) != FILE_ALL_ACCESS {
                return Err(insecure(
                    "security descriptor ACE access mask does not grant full control",
                ));
            }
        }
        // SAFETY: all SIDs belong to the live actual/expected descriptors.
        if unsafe { EqualSid(ace.sid, user) } != 0 {
            has_user = true;
        // SAFETY: all SIDs belong to the live actual/expected descriptors.
        } else if system.is_some_and(|system_sid| unsafe { EqualSid(ace.sid, system_sid) } != 0) {
            has_system = true;
        } else {
            return Err(insecure(
                "security descriptor DACL grants access outside the current user and SYSTEM",
            ));
        }
    }
    if !has_user || !has_system {
        return Err(insecure(
            "security descriptor DACL must grant the current user and SYSTEM",
        ));
    }
    Ok(())
}

fn allowed_aces(acl: *mut ACL) -> io::Result<Vec<AllowedAceEntry>> {
    // SAFETY: `acl` came from a parsed security descriptor and is non-null.
    let count = unsafe { (*acl).AceCount };
    let mut aces = Vec::with_capacity(usize::from(count));
    for index in 0..u32::from(count) {
        let mut ace = null_mut();
        // SAFETY: `index` is within `AceCount` and `ace` is a valid out parameter.
        if unsafe { GetAce(acl, index, &mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: every ACE begins with `ACE_HEADER`; only the allowed layout is cast below.
        if unsafe { (*allowed).Header.AceType } != ACCESS_ALLOWED_ACE_TYPE {
            return Err(insecure(
                "security descriptor DACL contains a non-allow ACE",
            ));
        }
        // SAFETY: for an ACCESS_ALLOWED_ACE, `Header.AceFlags`, `Mask`, and `SidStart` are valid.
        let flags = unsafe { (*allowed).Header.AceFlags };
        let mask = unsafe { (*allowed).Mask };
        let sid = unsafe { std::ptr::addr_of_mut!((*allowed).SidStart).cast::<c_void>() };
        aces.push(AllowedAceEntry { sid, flags, mask });
    }
    Ok(aces)
}

fn descriptor_parts(descriptor: PSECURITY_DESCRIPTOR) -> io::Result<DescriptorParts> {
    let mut owner = null_mut();
    let mut owner_defaulted = 0;
    // SAFETY: the caller supplies a live security descriptor and valid out parameters.
    if unsafe { GetSecurityDescriptorOwner(descriptor, &mut owner, &mut owner_defaulted) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut dacl_present = 0;
    let mut dacl = null_mut();
    let mut dacl_defaulted = 0;
    // SAFETY: the caller supplies a live security descriptor and valid out parameters.
    if unsafe {
        GetSecurityDescriptorDacl(
            descriptor,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: the caller supplies a live security descriptor and valid out parameters.
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if owner.is_null() || dacl_present == 0 {
        return Err(insecure("security descriptor lacks an owner or DACL"));
    }
    Ok(DescriptorParts {
        owner,
        dacl,
        control,
    })
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn insecure(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

struct DescriptorParts {
    owner: PSID,
    dacl: *mut ACL,
    control: u16,
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this wrapper uniquely owns the handle returned by `OpenProcessToken`.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct LocalWideString(*mut u16);

impl Drop for LocalWideString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the string came from `ConvertSidToStringSidW` and is released once.
            unsafe {
                LocalFree(self.0.cast::<c_void>());
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{
        PrivateSecurityDescriptor, current_user_sid_string, descriptor_from_sddl,
        validate_descriptor, validate_descriptor_exact,
    };

    #[test]
    fn private_descriptor_accepts_only_current_user_and_system() {
        let descriptor = PrivateSecurityDescriptor::current_user(false).unwrap();
        validate_descriptor(descriptor.pointer, descriptor.pointer).unwrap();
        validate_descriptor_exact(descriptor.pointer, descriptor.pointer, false).unwrap();

        let dir_descriptor = PrivateSecurityDescriptor::current_user(true).unwrap();
        validate_descriptor(dir_descriptor.pointer, dir_descriptor.pointer).unwrap();
        validate_descriptor_exact(dir_descriptor.pointer, dir_descriptor.pointer, true).unwrap();
    }

    #[test]
    fn descriptor_with_everyone_access_is_rejected() {
        let sid = current_user_sid_string().unwrap();
        let expected = PrivateSecurityDescriptor::current_user(false).unwrap();
        let actual = descriptor_from_sddl(&format!(
            "O:{sid}D:P(A;;GA;;;{sid})(A;;GA;;;SY)(A;;GR;;;WD)"
        ))
        .unwrap();
        let error = validate_descriptor(actual.pointer, expected.pointer).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn exact_path_validation_accepts_normalized_file_all_access_and_rejects_mismatched_scope_or_rights()
     {
        let sid = current_user_sid_string().unwrap();
        let expected_file = PrivateSecurityDescriptor::current_user(false).unwrap();
        let expected_dir = PrivateSecurityDescriptor::current_user(true).unwrap();

        // NTFS-normalized FILE_ALL_ACCESS (FA) satisfies exact validation for both files and directories.
        let normalized_file =
            descriptor_from_sddl(&format!("O:{sid}D:P(A;;FA;;;{sid})(A;;FA;;;SY)")).unwrap();
        validate_descriptor_exact(normalized_file.pointer, expected_file.pointer, false).unwrap();

        let normalized_dir =
            descriptor_from_sddl(&format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)"))
                .unwrap();
        validate_descriptor_exact(normalized_dir.pointer, expected_dir.pointer, true).unwrap();

        // Directory without OICI inheritance must NOT skip SetFileSecurityW.
        assert_eq!(
            validate_descriptor_exact(normalized_file.pointer, expected_dir.pointer, true)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        // Directory with partial inheritance (OI only, NP, or IO inherit-only) must be rejected.
        for bad_flags in ["OI", "CI", "OICINP", "OICIIO"] {
            let bad_dir = descriptor_from_sddl(&format!(
                "O:{sid}D:P(A;{bad_flags};FA;;;{sid})(A;{bad_flags};FA;;;SY)"
            ))
            .unwrap();
            assert_eq!(
                validate_descriptor_exact(bad_dir.pointer, expected_dir.pointer, true)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::PermissionDenied,
                "flags={bad_flags}"
            );
        }
        // File carrying directory inheritance flags must be corrected.
        assert_eq!(
            validate_descriptor_exact(normalized_dir.pointer, expected_file.pointer, false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        // Read-only mask passes principal-only check but MUST fail exact full-control precheck.
        let read_only_file =
            descriptor_from_sddl(&format!("O:{sid}D:P(A;;GR;;;{sid})(A;;FA;;;SY)")).unwrap();
        validate_descriptor(read_only_file.pointer, expected_file.pointer).unwrap();
        assert_eq!(
            validate_descriptor_exact(read_only_file.pointer, expected_file.pointer, false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let read_only_dir =
            descriptor_from_sddl(&format!("O:{sid}D:P(A;OICI;GR;;;{sid})(A;OICI;FA;;;SY)"))
                .unwrap();
        assert_eq!(
            validate_descriptor_exact(read_only_dir.pointer, expected_dir.pointer, true)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn secure_path_repairs_noncompliant_ntfs_acl_and_revalidates_real_kernel_readback() {
        use super::{
            OWNER_SECURITY_INFORMATION, SET_SECURITY_INFORMATION, SetFileSecurityW, secure_path,
            validate_path, validate_path_descriptor_exact, wide_path,
        };

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("runtime-dir");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("discovery.json");
        std::fs::write(&file, b"ok").unwrap();

        let sid = current_user_sid_string().unwrap();
        let expected_dir = PrivateSecurityDescriptor::current_user(true).unwrap();
        let expected_file = PrivateSecurityDescriptor::current_user(false).unwrap();

        // 1) Directory owned by current user with protected DACL but missing OICI inheritance.
        let dir_without_oici =
            descriptor_from_sddl(&format!("O:{sid}D:P(A;;FA;;;{sid})(A;;FA;;;SY)")).unwrap();
        let dir_wide = wide_path(&dir);
        // SAFETY: valid NUL-terminated path and live SDDL descriptor.
        assert_ne!(
            unsafe {
                SetFileSecurityW(
                    dir_wide.as_ptr(),
                    OWNER_SECURITY_INFORMATION | SET_SECURITY_INFORMATION,
                    dir_without_oici.pointer,
                )
            },
            0
        );
        validate_path(&dir, true).unwrap();
        assert_eq!(
            validate_path_descriptor_exact(&dir_wide, &expected_dir, true)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        secure_path(&dir, true).unwrap();
        validate_path_descriptor_exact(&dir_wide, &expected_dir, true).unwrap();
        // Second call hits the compliant fast path cleanly.
        secure_path(&dir, true).unwrap();

        // 2) File owned by current user with protected DACL but only read-only (GR) for user.
        let file_read_only =
            descriptor_from_sddl(&format!("O:{sid}D:P(A;;GR;;;{sid})(A;;FA;;;SY)")).unwrap();
        let file_wide = wide_path(&file);
        // SAFETY: valid NUL-terminated path and live SDDL descriptor; owner retains implicit WRITE_DAC.
        assert_ne!(
            unsafe {
                SetFileSecurityW(
                    file_wide.as_ptr(),
                    OWNER_SECURITY_INFORMATION | SET_SECURITY_INFORMATION,
                    file_read_only.pointer,
                )
            },
            0
        );
        validate_path(&file, false).unwrap();
        assert_eq!(
            validate_path_descriptor_exact(&file_wide, &expected_file, false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        secure_path(&file, false).unwrap();
        validate_path_descriptor_exact(&file_wide, &expected_file, false).unwrap();
        secure_path(&file, false).unwrap();
        std::fs::write(&file, b"updated").unwrap();
    }

    #[test]
    fn secure_path_secures_freshly_created_directory_and_file_under_current_token() {
        use super::{
            BUILTIN_ADMINISTRATORS_SID, OWNER_SECURITY_INFORMATION, SET_SECURITY_INFORMATION,
            SetFileSecurityW, create_private_dir_all, create_private_file,
            current_token_has_elevated_admin_default_owner, current_user_sid_string,
            descriptor_from_sddl, secure_path, validate_path, wide_path,
        };

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("fresh-runtime");
        create_private_dir_all(&dir).unwrap();
        secure_path(&dir, true).unwrap();
        validate_path(&dir, true).unwrap();

        let file = dir.join("fresh-discovery.bin");
        drop(create_private_file(&file, true, false).unwrap());
        secure_path(&file, false).unwrap();
        validate_path(&file, false).unwrap();

        // Also verify legacy migration of an existing user-private directory owned by
        // BUILTIN\Administrators (without any shared-group ACEs) under an elevated admin token.
        if current_token_has_elevated_admin_default_owner().unwrap() {
            let user = current_user_sid_string().unwrap();
            let legacy = temp.path().join("legacy-private-dir");
            std::fs::create_dir(&legacy).unwrap();
            let legacy_wide = wide_path(&legacy);
            let legacy_desc = descriptor_from_sddl(&format!(
                "O:{BUILTIN_ADMINISTRATORS_SID}D:P(A;OICI;GA;;;{user})(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)"
            ))
            .unwrap();
            assert_ne!(
                unsafe {
                    SetFileSecurityW(
                        legacy_wide.as_ptr(),
                        OWNER_SECURITY_INFORMATION | SET_SECURITY_INFORMATION,
                        legacy_desc.pointer,
                    )
                },
                0
            );
            secure_path(&legacy, true).unwrap();
            validate_path(&legacy, true).unwrap();
        }
    }

    #[test]
    fn local_system_single_ace_descriptor_validates_cleanly() {
        let expected = descriptor_from_sddl("O:SYD:P(A;;GA;;;SY)").unwrap();
        let actual = descriptor_from_sddl("O:SYD:P(A;;FA;;;SY)").unwrap();
        validate_descriptor(actual.pointer, expected.pointer).unwrap();
        validate_descriptor_exact(actual.pointer, expected.pointer, false).unwrap();
    }

    #[test]
    fn create_private_dir_all_and_file_set_current_user_owner_atomically() {
        use super::{
            PrivateSecurityDescriptor, create_private_dir_all, create_private_file,
            validate_path_descriptor_exact, wide_path,
        };
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("private-root").join("nested");
        create_private_dir_all(&nested).unwrap();
        let expected_dir = PrivateSecurityDescriptor::current_user(true).unwrap();
        validate_path_descriptor_exact(&wide_path(&nested), &expected_dir, true).unwrap();

        let file_path = nested.join("atomic.bin");
        let mut file = create_private_file(&file_path, true, false).unwrap();
        file.write_all(b"secret").unwrap();
        drop(file);
        let expected_file = PrivateSecurityDescriptor::current_user(false).unwrap();
        validate_path_descriptor_exact(&wide_path(&file_path), &expected_file, false).unwrap();
    }

    #[test]
    fn elevated_admin_migration_predicate_rejects_shared_groups_and_non_elevated_tokens() {
        use super::{
            BUILTIN_ADMINISTRATORS_SID, LOCAL_SYSTEM_SID, evaluate_elevated_admin_migration,
        };

        let user = "S-1-5-21-1000-2000-3000-1001";
        let private_aces = vec![
            user.to_owned(),
            LOCAL_SYSTEM_SID.to_owned(),
            BUILTIN_ADMINISTRATORS_SID.to_owned(),
        ];
        // Valid: elevated admin token + Administrators owner + private user/SYSTEM/Admins DACL.
        assert!(evaluate_elevated_admin_migration(
            true,
            user,
            BUILTIN_ADMINISTRATORS_SID,
            &private_aces
        ));
        // Rejected: non-elevated token.
        assert!(!evaluate_elevated_admin_migration(
            false,
            user,
            BUILTIN_ADMINISTRATORS_SID,
            &private_aces
        ));
        // Rejected: custom/shared group owner instead of BUILTIN\Administrators.
        assert!(!evaluate_elevated_admin_migration(
            true,
            user,
            "S-1-5-32-545",
            &private_aces
        ));
        // Rejected: DACL includes shared group (Users / Everyone / another user).
        let mut shared_group_aces = private_aces.clone();
        shared_group_aces.push("S-1-5-32-545".to_owned());
        assert!(!evaluate_elevated_admin_migration(
            true,
            user,
            BUILTIN_ADMINISTRATORS_SID,
            &shared_group_aces
        ));
        let mut everyone_aces = private_aces;
        everyone_aces.push("S-1-1-0".to_owned());
        assert!(!evaluate_elevated_admin_migration(
            true,
            user,
            BUILTIN_ADMINISTRATORS_SID,
            &everyone_aces
        ));
        // Rejected: admin-only directory lacking an explicit current-user ACE.
        assert!(!evaluate_elevated_admin_migration(
            true,
            user,
            BUILTIN_ADMINISTRATORS_SID,
            &[
                LOCAL_SYSTEM_SID.to_owned(),
                BUILTIN_ADMINISTRATORS_SID.to_owned(),
            ]
        ));
    }

    #[test]
    fn secure_path_rejects_existing_shared_group_directory_without_modifying_owner_or_dacl() {
        use super::{
            BUILTIN_ADMINISTRATORS_SID, OWNER_SECURITY_INFORMATION, SET_SECURITY_INFORMATION,
            SetFileSecurityW, current_token_has_elevated_admin_default_owner,
            current_user_sid_string, descriptor_from_sddl, descriptor_parts, read_path_descriptor,
            secure_path, sid_to_string, wide_path,
        };

        if !current_token_has_elevated_admin_default_owner().unwrap() {
            return;
        }
        let user = current_user_sid_string().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared-group-dir");
        std::fs::create_dir(&shared).unwrap();
        let shared_wide = wide_path(&shared);
        let shared_desc = descriptor_from_sddl(&format!(
            "O:{BUILTIN_ADMINISTRATORS_SID}D:P(A;OICI;GA;;;{user})(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GRGX;;;BU)"
        ))
        .unwrap();
        assert_ne!(
            unsafe {
                SetFileSecurityW(
                    shared_wide.as_ptr(),
                    OWNER_SECURITY_INFORMATION | SET_SECURITY_INFORMATION,
                    shared_desc.pointer,
                )
            },
            0
        );

        let error = secure_path(&shared, true).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);

        // Verify neither owner nor shared-group DACL was mutated.
        let after = read_path_descriptor(&shared_wide).unwrap();
        let after_parts = descriptor_parts(after.as_ptr().cast_mut().cast()).unwrap();
        assert_eq!(
            sid_to_string(after_parts.owner).unwrap(),
            BUILTIN_ADMINISTRATORS_SID
        );
    }
}
