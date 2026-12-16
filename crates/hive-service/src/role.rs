//! Cross-process machine role locks backed by Windows named mutexes.

use hive_session::lease::{MachineRoleError, MachineRoleLock, RoleGuard};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
    ERROR_FILE_NOT_FOUND, HANDLE, HLOCAL,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Threading::{CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};

const DEFAULT_NAMESPACE: &str = "Global\\HiveControl.Machine";

struct NamedMutex(isize);

impl Drop for NamedMutex {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as *mut core::ffi::c_void));
        }
    }
}

/// Coordinates the local Host and Agent roles between user-session Host
/// processes and the SYSTEM service/session worker.
pub struct WindowsMachineRoleLock {
    host_name: Vec<u16>,
    agent_name: Vec<u16>,
}

impl WindowsMachineRoleLock {
    pub fn new() -> Self {
        Self::with_namespace(DEFAULT_NAMESPACE)
    }

    fn with_namespace(namespace: &str) -> Self {
        Self {
            host_name: wide(&format!("{namespace}.HostRole")),
            agent_name: wide(&format!("{namespace}.AgentRole")),
        }
    }

    fn host_active(&self) -> Result<bool, MachineRoleError> {
        mutex_exists(&self.host_name)
    }

    fn agent_active(&self) -> Result<bool, MachineRoleError> {
        mutex_exists(&self.agent_name)
    }

    fn acquire_host(&self) -> Result<RoleGuard, MachineRoleError> {
        if self.agent_active()? {
            return Err(MachineRoleError::ControlledByAgent);
        }
        // Multiple Host processes on the same computer are allowed. Holding an
        // extra handle keeps the role visible until the last Host exits.
        let (handle, _) = create_mutex(&self.host_name)?;
        let guard = NamedMutex(handle.0 as isize);
        if self.agent_active()? {
            drop(guard);
            return Err(MachineRoleError::ControlledByAgent);
        }
        Ok(Box::new(guard))
    }

    fn acquire_agent(&self) -> Result<RoleGuard, MachineRoleError> {
        if self.host_active()? {
            return Err(MachineRoleError::Hosting);
        }
        let (handle, already_exists) = create_mutex(&self.agent_name)?;
        if already_exists {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(MachineRoleError::Hosting);
        }
        let guard = NamedMutex(handle.0 as isize);
        if self.host_active()? {
            drop(guard);
            return Err(MachineRoleError::Hosting);
        }
        Ok(Box::new(guard))
    }
}

impl Default for WindowsMachineRoleLock {
    fn default() -> Self {
        Self::new()
    }
}

impl MachineRoleLock for WindowsMachineRoleLock {
    fn host_active(&self) -> Result<bool, MachineRoleError> {
        Self::host_active(self)
    }

    fn agent_active(&self) -> Result<bool, MachineRoleError> {
        Self::agent_active(self)
    }

    fn acquire_host(&self) -> Result<RoleGuard, MachineRoleError> {
        Self::acquire_host(self)
    }

    fn acquire_agent(&self) -> Result<RoleGuard, MachineRoleError> {
        Self::acquire_agent(self)
    }
}

fn mutex_exists(name: &[u16]) -> Result<bool, MachineRoleError> {
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
        Ok(handle) => {
            unsafe {
                let _ = CloseHandle(handle);
            }
            Ok(true)
        }
        Err(error) if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(false),
        // A restrictive DACL from an older build still proves the role object
        // exists; fail closed rather than treating it as absent.
        Err(error) if error.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(true),
        Err(error) => Err(MachineRoleError::Backend(error.to_string())),
    }
}

fn create_mutex(name: &[u16]) -> Result<(HANDLE, bool), MachineRoleError> {
    let sddl = wide("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;AU)");
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(|error| MachineRoleError::Backend(error.to_string()))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let result = unsafe { CreateMutexW(Some(&attributes), false, PCWSTR(name.as_ptr())) };
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    unsafe {
        let _ = LocalFree(HLOCAL(descriptor.0));
    }
    let handle = result.map_err(|error| MachineRoleError::Backend(error.to_string()))?;
    Ok((handle, already_exists))
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_namespace() -> String {
        format!(
            "Global\\HiveControl.Test.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn host_and_agent_roles_are_mutually_exclusive_across_instances() {
        let namespace = unique_namespace();
        let first = WindowsMachineRoleLock::with_namespace(&namespace);
        let second = WindowsMachineRoleLock::with_namespace(&namespace);

        let host = first.acquire_host().unwrap();
        assert!(second.acquire_agent().is_err());
        drop(host);

        let agent = second.acquire_agent().unwrap();
        assert!(first.acquire_host().is_err());
        drop(agent);
        assert!(first.acquire_host().is_ok());
    }

    #[test]
    fn multiple_host_processes_can_share_the_host_role() {
        let namespace = unique_namespace();
        let first = WindowsMachineRoleLock::with_namespace(&namespace);
        let second = WindowsMachineRoleLock::with_namespace(&namespace);
        let one = first.acquire_host().unwrap();
        let two = second.acquire_host().unwrap();
        assert!(first.host_active().unwrap());
        drop(one);
        assert!(first.host_active().unwrap());
        drop(two);
        assert!(!first.host_active().unwrap());
    }
}
