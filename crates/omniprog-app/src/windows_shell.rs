// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows shell integration: taskbar progress, background flashing and
//! notification-center balloon notifications.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::size_of;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW, TBPF_NOPROGRESS, TBPF_NORMAL,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GetForegroundWindow,
    GetSystemMetrics, GetWindowThreadProcessId, IMAGE_ICON, IsIconic, LR_DEFAULTCOLOR, LR_SHARED,
    LoadImageW, SM_CXSMICON, SM_CYSMICON,
};
use windows_sys::core::{GUID, HRESULT};

const APP_ICON_RESOURCE_ID: usize = 1;
const TRAY_ICON_ID: u32 = 1;

// CLSID_TaskbarList = {56FDF344-FD6D-11D0-958A-006097C9A090}
const CLSID_TASKBAR_LIST: GUID = GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);
// IID_ITaskbarList3 = {EA1AFB91-9E28-4B86-90E9-9E9F8A5EEA84}
const IID_ITASKBAR_LIST_3: GUID = GUID::from_u128(0xea1afb91_9e28_4b86_90e9_9e9f8a5eea84);

/// ITaskbarList3 vtable prefix through SetProgressState. We only call the
/// IUnknown/ITaskbarList/ITaskbarList2/ITaskbarList3 progress methods, so the
/// remaining thumbnail/toolbar entries can be omitted.
#[repr(C)]
struct TaskbarList3Vtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    hr_init: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    add_tab: unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT,
    delete_tab: unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT,
    activate_tab: unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT,
    set_active_alt: unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT,
    mark_fullscreen_window: unsafe extern "system" fn(*mut c_void, HWND, i32) -> HRESULT,
    set_progress_value: unsafe extern "system" fn(*mut c_void, HWND, u64, u64) -> HRESULT,
    set_progress_state: unsafe extern "system" fn(*mut c_void, HWND, i32) -> HRESULT,
}

thread_local! {
    static TASKBAR: RefCell<Option<*mut c_void>> = const { RefCell::new(None) };
    static TRAY_ICON_ADDED: Cell<bool> = const { Cell::new(false) };
}

unsafe fn taskbar_vtable(ptr: *mut c_void) -> *const TaskbarList3Vtbl {
    // SAFETY: COM interface pointers always begin with a vtable pointer.
    unsafe { *(ptr as *const *const TaskbarList3Vtbl) }
}

fn with_taskbar<R>(create: bool, f: impl FnOnce(*mut c_void) -> R) -> Option<R> {
    TASKBAR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            if !create {
                return None;
            }
            // SAFETY: COM initialization is idempotent on an already
            // initialized UI thread; S_FALSE/RPC_E_CHANGED_MODE are harmless.
            unsafe {
                CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            }
            let mut ptr: *mut c_void = std::ptr::null_mut();
            // SAFETY: CLSID/IID are valid constants and ptr receives the
            // interface on success.
            let hr = unsafe {
                CoCreateInstance(
                    &CLSID_TASKBAR_LIST,
                    std::ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &IID_ITASKBAR_LIST_3,
                    &mut ptr,
                )
            };
            if hr < 0 || ptr.is_null() {
                return None;
            }
            // SAFETY: ptr is a live ITaskbarList3 interface.
            let hr = unsafe {
                let vtbl = taskbar_vtable(ptr);
                ((*vtbl).hr_init)(ptr)
            };
            if hr < 0 {
                // SAFETY: Release is the third IUnknown slot.
                unsafe {
                    let vtbl = taskbar_vtable(ptr);
                    ((*vtbl).release)(ptr);
                }
                return None;
            }
            *slot = Some(ptr);
        }
        slot.map(f)
    })
}

/// Reflect the whole-chip progress bar on this window's taskbar button.
pub fn set_taskbar_progress(hwnd: isize, completed: u64, total: u64) {
    if hwnd == 0 || total == 0 {
        return;
    }
    let completed = completed.min(total);
    let hwnd = hwnd as HWND;
    with_taskbar(true, |ptr| {
        // SAFETY: ptr is a live ITaskbarList3 interface and hwnd is the
        // application's top-level window.
        unsafe {
            let vtbl = taskbar_vtable(ptr);
            ((*vtbl).set_progress_state)(ptr, hwnd, TBPF_NORMAL);
            ((*vtbl).set_progress_value)(ptr, hwnd, completed, total);
        }
    });
}

/// Remove the taskbar progress bar (no-op when it was never created).
pub fn clear_taskbar_progress(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let hwnd = hwnd as HWND;
    with_taskbar(false, |ptr| {
        // SAFETY: ptr is a live ITaskbarList3 interface.
        unsafe {
            let vtbl = taskbar_vtable(ptr);
            ((*vtbl).set_progress_state)(ptr, hwnd, TBPF_NOPROGRESS);
        }
    });
}

/// True when this process owns the foreground window and it is not minimized.
pub fn app_is_foreground(hwnd: isize) -> bool {
    if hwnd == 0 {
        return true;
    }
    let main = hwnd as HWND;
    // SAFETY: hwnd is the live top-level window.
    unsafe {
        if IsIconic(main) != 0 {
            return false;
        }
        let foreground = GetForegroundWindow();
        if foreground.is_null() {
            return false;
        }
        let mut foreground_pid = 0u32;
        let mut main_pid = 0u32;
        GetWindowThreadProcessId(foreground, &mut foreground_pid);
        GetWindowThreadProcessId(main, &mut main_pid);
        foreground_pid != 0 && foreground_pid == main_pid
    }
}

/// Flash the taskbar button orange until the window is brought to foreground.
pub fn flash_taskbar(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let info = FLASHWINFO {
        cbSize: size_of::<FLASHWINFO>() as u32,
        hwnd: hwnd as HWND,
        dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
        uCount: 0,
        dwTimeout: 0,
    };
    // SAFETY: info is a valid FLASHWINFO pointing at the live window.
    unsafe {
        FlashWindowEx(&info);
    }
}

fn copy_wide(dst: &mut [u16], text: &str) {
    let mut written = 0usize;
    for unit in text.encode_utf16().take(dst.len().saturating_sub(1)) {
        dst[written] = unit;
        written += 1;
    }
    if written < dst.len() {
        dst[written] = 0;
    }
}

fn load_tray_icon() -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
    // SAFETY: resource ID 1 is compiled into this executable; LR_SHARED keeps
    // the returned icon owned by the system.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        if module.is_null() {
            return std::ptr::null_mut();
        }
        let name: *const u16 = std::ptr::without_provenance(APP_ICON_RESOURCE_ID);
        LoadImageW(
            module,
            name,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR | LR_SHARED,
        )
    }
}

fn add_tray_icon(hwnd: HWND) -> bool {
    let icon = load_tray_icon();
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: if icon.is_null() {
            NIF_TIP
        } else {
            NIF_ICON | NIF_TIP
        },
        hIcon: icon,
        ..Default::default()
    };
    copy_wide(&mut data.szTip, "OmniProg-rs");
    // SAFETY: data is a properly sized NOTIFYICONDATAW for this window.
    unsafe { Shell_NotifyIconW(NIM_ADD, &data) != 0 }
}

/// Best-effort notification-center notification through a tray balloon
/// (Windows 10/11 routes these to the notification center, respecting system
/// notification/Focus Assist permissions).
pub fn show_notification(hwnd: isize, title: &str, body: &str) -> bool {
    if hwnd == 0 {
        return false;
    }
    let hwnd = hwnd as HWND;
    let mut added = TRAY_ICON_ADDED.with(Cell::get);
    if !added {
        added = add_tray_icon(hwnd);
        TRAY_ICON_ADDED.with(|flag| flag.set(added));
    }
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO | NIIF_RESPECT_QUIET_TIME,
        ..Default::default()
    };
    copy_wide(&mut data.szInfoTitle, title);
    copy_wide(&mut data.szInfo, body);
    // SAFETY: data is a properly sized NOTIFYICONDATAW for this window.
    if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 } {
        return true;
    }
    // Explorer may have been restarted; re-add the icon and retry once.
    if add_tray_icon(hwnd) {
        TRAY_ICON_ADDED.with(|flag| flag.set(true));
        // SAFETY: same valid NOTIFYICONDATAW after re-adding the icon.
        return unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 };
    }
    false
}
