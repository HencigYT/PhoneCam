//! The PhoneCam virtual camera: a Media Foundation media source that the
//! Windows Camera Frame Server loads. The DLL exports and the registration.
#![cfg(windows)]
#![cfg_attr(not(test), expect(non_snake_case))] // the DLL is PhoneCamVCam.dll

mod render;
mod source;

use phonecam_shm::{MAX_CAMERAS, camera_name, clsid};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Registry::*;
use windows::core::{
    BOOL, Error, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, Ref, Result,
};
use windows_core::implement;

/// COM objects and server locks that keep the DLL loaded.
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// Counts its owner while it exists.
struct Live;

impl Live {
    fn new() -> Self {
        LIVE.fetch_add(1, SeqCst);
        Self
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, SeqCst);
    }
}

#[implement(IClassFactory, Agile = false)]
struct Factory {
    camera: usize,
    _live: Live,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        if object.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: not null, and COM callers pass a writable pointer.
        unsafe { object.write(std::ptr::null_mut()) };
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let activator = source::activator(self.camera)?;
        // SAFETY: `object` was checked above, QueryInterface checks `iid`.
        unsafe { activator.query(iid, object).ok() }
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            LIVE.fetch_add(1, SeqCst);
        } else {
            LIVE.fetch_sub(1, SeqCst);
        }
        Ok(())
    }
}

/// # Safety
/// The pointers are null or valid, as COM passes them.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    if object.is_null() {
        return E_POINTER;
    }
    // SAFETY: not null, see above.
    unsafe { object.write(std::ptr::null_mut()) };
    // SAFETY: null or valid, see above.
    let Some(class) = (unsafe { class.as_ref() }) else {
        return E_INVALIDARG;
    };
    let Some(camera) = (0..MAX_CAMERAS).find(|&c| clsid(c) == *class) else {
        return CLASS_E_CLASSNOTAVAILABLE;
    };
    let factory: IClassFactory = Factory {
        camera,
        _live: Live::new(),
    }
    .into();
    // SAFETY: `object` was checked above, QueryInterface checks `iid`.
    unsafe { factory.query(iid, object) }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE.load(SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

fn class_key(camera: usize) -> String {
    format!("SOFTWARE\\Classes\\CLSID\\{{{:?}}}", clsid(camera))
}

fn set_string(key: &str, value: PCWSTR, data: &[u16]) -> Result<()> {
    let key = HSTRING::from(key);
    // SAFETY: `data` is readable for the number of bytes given.
    unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            value,
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            size_of_val(data) as u32,
        )
        .ok()
    }
}

/// The path of this DLL, with the final 0.
fn module_path() -> Result<Vec<u16>> {
    let mut module = HMODULE::default();
    let mut path = [0u16; MAX_PATH as usize];
    // SAFETY: with FROM_ADDRESS the "name" is an address inside the module, not read as text.
    let length = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(DllCanUnloadNow as *const () as *const u16),
            &mut module,
        )?;
        GetModuleFileNameW(Some(module), &mut path) as usize
    };
    match length {
        0 => Err(Error::from_thread()),
        // A cut off path must not be registered.
        n if n >= path.len() => Err(ERROR_INSUFFICIENT_BUFFER.into()),
        n => Ok(path[..=n].to_vec()),
    }
}

fn register() -> Result<()> {
    let path = module_path()?;
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    for camera in 0..MAX_CAMERAS {
        let key = class_key(camera);
        let server = format!("{key}\\InprocServer32");
        set_string(&key, PCWSTR::null(), &wide(&camera_name(camera)))?;
        set_string(&server, PCWSTR::null(), &path)?;
        set_string(&server, windows::core::w!("ThreadingModel"), &wide("Both"))?;
    }
    Ok(())
}

/// Machine-wide registration: the frame server service only reads HKLM.
#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    register().map_or_else(|e| e.code(), |()| S_OK)
}

#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    for camera in 0..MAX_CAMERAS {
        // SAFETY: a valid key name; a missing key is fine.
        _ = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(class_key(camera))) };
    }
    S_OK
}

#[cfg(test)]
mod tests {
    #[test]
    fn registry_keys() {
        assert_eq!(
            super::class_key(0),
            r"SOFTWARE\Classes\CLSID\{7B1E3C52-9A4D-4F6B-8E21-5C3D9F0A6B17}"
        );
        assert_eq!(
            super::class_key(7),
            r"SOFTWARE\Classes\CLSID\{7B1E3C52-9A4D-4F6B-8E21-5C3D9F0A6B1E}"
        );
    }
}
