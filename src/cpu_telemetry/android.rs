use std::ffi::c_void;

use libloading::Library;

type Acquire = unsafe extern "C" fn() -> *mut c_void;
type Status = unsafe extern "C" fn(*mut c_void) -> i32;
type Release = unsafe extern "C" fn(*mut c_void);

pub(super) struct ThermalMonitor {
    manager: *mut c_void,
    status: Status,
    release: Release,
    _library: Library,
}

impl ThermalMonitor {
    pub(super) fn open() -> Option<Self> {
        // The NDK thermal API is optional so the executable also runs on Android below API 30.
        let library = unsafe { Library::new("libandroid.so") }.ok()?;
        let acquire = *unsafe { library.get::<Acquire>(b"AThermal_acquireManager\0") }.ok()?;
        let status =
            *unsafe { library.get::<Status>(b"AThermal_getCurrentThermalStatus\0") }.ok()?;
        let release = *unsafe { library.get::<Release>(b"AThermal_releaseManager\0") }.ok()?;
        let manager = unsafe { acquire() };
        (!manager.is_null()).then_some(Self {
            manager,
            status,
            release,
            _library: library,
        })
    }

    pub(super) fn status(&self) -> Option<&'static str> {
        match unsafe { (self.status)(self.manager) } {
            0 => Some("none"),
            1 => Some("light"),
            2 => Some("moderate"),
            3 => Some("severe"),
            4 => Some("critical"),
            5 => Some("emergency"),
            6 => Some("shutdown"),
            _ => None,
        }
    }
}

impl Drop for ThermalMonitor {
    fn drop(&mut self) {
        if !self.manager.is_null() {
            unsafe { (self.release)(self.manager) };
        }
    }
}
