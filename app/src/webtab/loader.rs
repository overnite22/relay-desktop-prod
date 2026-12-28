//! WebView2 loader. The release (MSVC) links Microsoft's static loader, so no
//! DLL is shipped next to the executable. That library cannot be linked by the
//! MinGW toolchain: the GNU build finds the installed runtime itself and calls
//! the entry point the loader would call.

use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler, ICoreWebView2EnvironmentOptions,
};
use windows::core::{Result, HSTRING};

/// Version of the installed WebView2 runtime (`None`: not installed).
#[cfg(target_env = "msvc")]
pub fn version() -> Option<String> {
    use webview2_com::Microsoft::Web::WebView2::Win32::GetAvailableCoreWebView2BrowserVersionString;
    let mut out = windows::core::PWSTR::null();
    unsafe { GetAvailableCoreWebView2BrowserVersionString(windows::core::PCWSTR::null(), &mut out) }.ok()?;
    let v = webview2_com::take_pwstr(out);
    (!v.is_empty()).then_some(v)
}

/// Starts the creation of the environment storing its data in `data`.
#[cfg(target_env = "msvc")]
pub fn create(
    data: &HSTRING,
    options: &ICoreWebView2EnvironmentOptions,
    done: &ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler,
) -> Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::CreateCoreWebView2EnvironmentWithOptions;
    unsafe { CreateCoreWebView2EnvironmentWithOptions(windows::core::PCWSTR::null(), data, options, done) }
}

#[cfg(not(target_env = "msvc"))]
pub use gnu::{create, version};

#[cfg(not(target_env = "msvc"))]
mod gnu {
    use super::*;
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use windows::core::{s, w, Interface, HRESULT, PCWSTR};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY,
    };

    /// Evergreen runtime registered by EdgeUpdate.
    const CLIENT: PCWSTR = w!(r"SOFTWARE\Microsoft\EdgeUpdate\ClientState\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}");

    /// CreateWebViewEnvironmentWithOptionsInternal(checkRunningInstance,
    /// runtimeType (0: installed), userDataFolder, options, handler).
    type CreateInternal = unsafe extern "system" fn(bool, i32, PCWSTR, *mut c_void, *mut c_void) -> HRESULT;

    fn registered(root: HKEY) -> Option<PathBuf> {
        let mut buf = [0u16; 1024];
        let mut size = std::mem::size_of_val(&buf) as u32;
        let r = unsafe {
            RegGetValueW(
                root,
                CLIENT,
                w!("EBWebView"),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6432KEY,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if r != ERROR_SUCCESS {
            return None;
        }
        let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }

    fn client_dll(dir: &Path) -> PathBuf {
        dir.join("EBWebView").join("x64").join("EmbeddedBrowserWebView.dll")
    }

    fn runtime() -> Option<PathBuf> {
        [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER]
            .into_iter()
            .filter_map(registered)
            .find(|d| client_dll(d).is_file())
    }

    pub fn version() -> Option<String> {
        Some(runtime()?.file_name()?.to_string_lossy().into_owned())
    }

    pub fn create(
        data: &HSTRING,
        options: &ICoreWebView2EnvironmentOptions,
        done: &ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler,
    ) -> Result<()> {
        let dir = runtime().ok_or_else(|| windows::core::Error::from(ERROR_FILE_NOT_FOUND))?;
        unsafe {
            let lib = LoadLibraryW(&HSTRING::from(client_dll(&dir).as_os_str()))?;
            let f = GetProcAddress(lib, s!("CreateWebViewEnvironmentWithOptionsInternal"))
                .ok_or_else(|| windows::core::Error::from(ERROR_FILE_NOT_FOUND))?;
            let f: CreateInternal = std::mem::transmute(f);
            f(true, 0, PCWSTR(data.as_ptr()), options.as_raw(), done.as_raw()).ok()
        }
    }
}
