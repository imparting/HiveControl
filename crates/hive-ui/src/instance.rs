//! Per-user-session single-instance guard for the desktop application.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE,
};
use windows::Win32::System::Threading::CreateMutexW;

use crate::tray;

const INSTANCE_MUTEX_NAME: &str = "Local\\HiveControl.UI.SingleInstance";
const ACTIVATION_RETRY: Duration = Duration::from_secs(3);

pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub enum Acquired {
    Primary(InstanceGuard),
    Secondary,
}

pub fn acquire() -> Result<Acquired> {
    acquire_named(INSTANCE_MUTEX_NAME)
}

pub fn activate_existing_with_retry() -> bool {
    let deadline = Instant::now() + ACTIVATION_RETRY;
    loop {
        if tray::activate_existing_instance() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn acquire_named(name: &str) -> Result<Acquired> {
    let name = wide(name);
    let result = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) };
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    match result {
        Ok(handle) if !already_exists => Ok(Acquired::Primary(InstanceGuard(handle))),
        Ok(handle) => {
            unsafe {
                let _ = CloseHandle(handle);
            }
            Ok(Acquired::Secondary)
        }
        Err(error) if error.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(Acquired::Secondary),
        Err(error) => Err(error).context("create HiveControl single-instance mutex"),
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_name() -> String {
        format!(
            "Local\\HiveControl.UI.Test.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn a_second_instance_is_rejected_until_the_first_exits() {
        let name = unique_name();
        let first = acquire_named(&name).unwrap();
        assert!(matches!(&first, Acquired::Primary(_)));
        assert!(matches!(acquire_named(&name).unwrap(), Acquired::Secondary));
        drop(first);
        assert!(matches!(
            acquire_named(&name).unwrap(),
            Acquired::Primary(_)
        ));
    }
}
