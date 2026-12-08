use std::ffi::{c_void, OsStr};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_INSUFFICIENT_BUFFER, GENERIC_ALL, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_OBJECT_TYPE,
};
use windows_sys::Win32::Security::{
    GetAce, GetSecurityDescriptorControl, GetTokenInformation, TokenUser, ACCESS_ALLOWED_ACE,
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
    SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(crate) fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = value.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Embedded NUL"));
    }
    units.push(0);
    Ok(units)
}

/// Takes ownership of a newly returned Win32 handle on success.
pub(crate) unsafe fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller transfers a live handle and both failure sentinels were checked.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(crate) fn current_user_sid() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: token receives an owned handle on success.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { owned(token)? };
    let mut bytes = 0;
    // SAFETY: a zero-length query reports the required size.
    unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut bytes) };
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
        return Err(err);
    }
    let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: storage is aligned for TOKEN_USER and spans at least bytes bytes.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful query initialized a TOKEN_USER with a SID in storage.
    unsafe { sid_string((*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: the pointer was allocated by a Win32 API using LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

unsafe fn sid_string(sid: PSID) -> io::Result<String> {
    let mut string = null_mut();
    // SAFETY: the caller supplies a live SID and the API returns a terminated string.
    if unsafe { ConvertSidToStringSidW(sid, &mut string) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _allocation = LocalAllocation(string.cast());
    let len = (0..)
        .take_while(|&index| unsafe { *string.add(index) } != 0)
        .count();
    Ok(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(string, len)
    }))
}

pub(crate) struct PrivateAcl {
    descriptor: LocalAllocation,
}

impl PrivateAcl {
    pub(crate) fn new(sid: &str) -> io::Result<Self> {
        // An elevated token can default to the Administrators group as owner.
        Self::from_sddl(&format!("O:{sid}D:P(A;;GA;;;{sid})"))
    }

    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let sddl = wide(OsStr::new(sddl))?;
        let mut descriptor = null_mut();
        // SAFETY: sddl is terminated and descriptor receives a LocalAlloc pointer.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            descriptor: LocalAllocation(descriptor),
        })
    }

    /// The returned attributes borrow the descriptor for the duration of create.
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: 0,
        }
    }
}

pub(crate) fn verify_private(
    handle: &impl AsRawHandle,
    object: SE_OBJECT_TYPE,
    sid: &str,
) -> io::Result<()> {
    let (mut owner, mut dacl, mut descriptor) = (null_mut(), null_mut(), null_mut());
    // SAFETY: the live handle and output pointers are valid. Owner and DACL borrow descriptor.
    let result = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            object,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result as i32));
    }
    let _descriptor = LocalAllocation(descriptor);
    let (mut control, mut revision) = (0, 0);
    let mut ace = null_mut();
    let denied = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Core requires a private ACL owned by its user",
        )
    };
    // SAFETY: descriptor stays alive for all reads of its owner, ACL, and ACE.
    unsafe {
        if owner.is_null()
            || dacl.is_null()
            || (*dacl).AceCount != 1
            || GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) == 0
            || control & SE_DACL_PROTECTED == 0
            || GetAce(dacl, 0, &mut ace) == 0
        {
            return Err(denied());
        }
        let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
        if u32::from((*ace).Header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || (*ace).Header.AceFlags != 0
            || !matches!((*ace).Mask, GENERIC_ALL | FILE_ALL_ACCESS)
            || sid_string(owner)? != sid
            || sid_string((&raw mut (*ace).SidStart).cast())? != sid
        {
            return Err(denied());
        }
    }
    Ok(())
}
