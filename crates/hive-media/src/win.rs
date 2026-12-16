use anyhow::Result;
use windows::Win32::Media::MediaFoundation::{
    MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

static MF_INIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub struct ComGuard {
    uninit: bool,
}

impl ComGuard {
    pub fn init() -> Self {
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            uninit: result.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninit {
            unsafe { CoUninitialize() };
        }
    }
}

pub struct MfGuard;

impl MfGuard {
    pub fn startup() -> Result<Self> {
        let _lock = MF_INIT_LOCK.lock().unwrap();
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)? };
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        let _lock = MF_INIT_LOCK.lock().unwrap();
        unsafe {
            let _ = MFShutdown();
        }
    }
}
