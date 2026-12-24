// SPDX-License-Identifier: GPL-3.0-or-later
//! Platform hooks. Only the Linux/Qt backend needs help to adopt the
//! workbench charcoal palette; other backends keep their native appearance.

use crate::theme::Theme;
use winio::primitive::Size;

/// Small RGBA PNG used for the runtime application icon on Linux/macOS.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/omniprog-256.png");

/// Semantic accent kinds applied to native push buttons.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonStyle {
    Default,
    Primary,
    Neutral,
    Subdued,
    Danger,
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{ButtonStyle, Size, Theme};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use winio::handle::{AsWidget, AsWindow};

    unsafe extern "C" {
        fn omniprog_qt_apply_theme(dark: bool);
        fn omniprog_qt_system_dark() -> bool;
        fn omniprog_qt_set_min_size(window: *mut c_void, width: i32, height: i32);
        fn omniprog_qt_style_button(widget: *mut c_void, kind: i32);
        fn omniprog_qt_style_checkbox(widget: *mut c_void, compact: bool);
        fn omniprog_qt_set_window_icon(window: *mut c_void, data: *const u8, len: i32);
        fn omniprog_qt_set_always_on_top(window: *mut c_void, on: bool);
        fn omniprog_qt_cursor_pos(x: *mut f64, y: *mut f64) -> bool;
        fn omniprog_qt_left_button_down() -> bool;
        fn omniprog_qt_focus_widget(widget: *mut c_void);
        fn omniprog_qt_focus_and_select(widget: *mut c_void);
        fn omniprog_qt_text_input_focused() -> bool;
        fn omniprog_qt_watch_enter(widget: *mut c_void, callback: extern "C" fn());
    }

    static SEARCH_ENTER: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_search_enter() {
        SEARCH_ENTER.store(true, Ordering::Release);
    }

    /// Observe Enter/Return on the search field while keeping native text
    /// editing and IME behaviour. Winio's Edit wrapper only surfaces text
    /// changes, so the platform shim forwards the key here.
    pub fn install_search_enter<W: AsWidget>(widget: &W) {
        let ptr = widget.as_widget().as_qt::<c_void>();
        if !ptr.is_null() {
            // Safety: pointer comes from a live native edit owned by winio.
            unsafe { omniprog_qt_watch_enter(ptr, on_search_enter) }
        }
    }

    pub fn take_search_enter() -> bool {
        SEARCH_ENTER.swap(false, Ordering::AcqRel)
    }

    pub fn detect_system_theme() -> Theme {
        // Safety: called after the Qt application object exists.
        if unsafe { omniprog_qt_system_dark() } {
            Theme::Dark
        } else {
            Theme::Light
        }
    }

    pub fn apply_theme(theme: Theme) {
        // Safety: called after the Qt application object exists.
        unsafe { omniprog_qt_apply_theme(theme == Theme::Dark) }
    }

    pub fn style_button<W: AsWidget>(widget: &W, style: ButtonStyle) {
        let kind = match style {
            ButtonStyle::Default => return,
            ButtonStyle::Primary => 1,
            ButtonStyle::Neutral => 2,
            ButtonStyle::Subdued => 3,
            ButtonStyle::Danger => 4,
        };
        let ptr = widget.as_widget().as_qt::<c_void>();
        if !ptr.is_null() {
            // Safety: pointer comes from a live native button owned by winio.
            unsafe { omniprog_qt_style_button(ptr, kind) }
        }
    }

    /// Winio's CheckBox wrapper has no font API; compact left-panel options get
    /// a smaller label font through the Qt shim while retaining the native
    /// checkbox palette, disabled state, tooltip and hit-testing.
    pub fn style_checkbox<W: AsWidget>(widget: &W, compact: bool) {
        let ptr = widget.as_widget().as_qt::<c_void>();
        if !ptr.is_null() {
            // Safety: pointer comes from a live native checkbox owned by winio.
            unsafe { omniprog_qt_style_checkbox(ptr, compact) }
        }
    }

    /// Set the top-level window's minimum outer size through Qt so the window
    /// manager prevents shrinking below the workbench's supported layout.
    pub fn set_min_window_size<W: AsWindow>(window: &W, min_size: Size) {
        let ptr = window.as_window().as_qt::<c_void>();
        if !ptr.is_null() {
            // Safety: pointer comes from a live native window owned by winio.
            unsafe {
                omniprog_qt_set_min_size(
                    ptr,
                    min_size.width.round() as i32,
                    min_size.height.round() as i32,
                );
            }
        }
    }

    pub fn apply_window_icon<W: AsWindow>(window: &W) {
        let ptr = window.as_window().as_qt::<c_void>();
        if !ptr.is_null() {
            // Safety: pointer comes from a live native window owned by winio,
            // and APP_ICON_PNG is static data valid for the call duration.
            unsafe {
                omniprog_qt_set_window_icon(
                    ptr,
                    super::APP_ICON_PNG.as_ptr(),
                    super::APP_ICON_PNG.len() as i32,
                )
            }
        }
    }

    pub fn set_always_on_top<W: AsWindow>(window: &W, on: bool) {
        let ptr = window.as_window().as_qt::<c_void>();
        if !ptr.is_null() {
            // Safety: pointer comes from a live native window owned by winio.
            unsafe { omniprog_qt_set_always_on_top(ptr, on) }
        }
    }

    /// Global cursor position in window DIPs for polling drag selection while
    /// the pointer is outside the canvas (legacy `cursor_window_dip`).
    pub fn cursor_position<W: AsWindow>(_window: &W) -> Option<(f64, f64)> {
        let mut x = 0.0;
        let mut y = 0.0;
        // Safety: called after the Qt application object exists.
        if unsafe { omniprog_qt_cursor_pos(&mut x, &mut y) } {
            Some((x, y))
        } else {
            None
        }
    }

    pub fn left_button_down() -> Option<bool> {
        // Safety: called after the Qt application object exists.
        Some(unsafe { omniprog_qt_left_button_down() })
    }

    pub fn focus_widget<W: AsWidget>(widget: &W) -> bool {
        let ptr = widget.as_widget().as_qt::<c_void>();
        if ptr.is_null() {
            return false;
        }
        // Safety: pointer comes from a live native widget owned by winio.
        unsafe { omniprog_qt_focus_widget(ptr) }
        true
    }

    pub fn focus_and_select<W: AsWidget>(widget: &W) -> bool {
        let ptr = widget.as_widget().as_qt::<c_void>();
        if ptr.is_null() {
            return false;
        }
        // Safety: pointer comes from a live native widget owned by winio.
        unsafe { omniprog_qt_focus_and_select(ptr) }
        true
    }

    pub fn text_input_focused() -> bool {
        // Safety: called after the Qt application object exists.
        unsafe { omniprog_qt_text_input_focused() }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::{ButtonStyle, Size, Theme};
    use winio::handle::{AsWidget, AsWindow};

    pub fn detect_system_theme() -> Theme {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            use winio::primitive::ColorTheme;
            use winio::ui::ColorThemeExt;
            match ColorTheme::current() {
                Ok(ColorTheme::Light) => Theme::Light,
                _ => Theme::Dark,
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Theme::Dark
        }
    }

    pub fn apply_theme(_theme: Theme) {}

    pub fn style_button<W: AsWidget>(_widget: &W, _style: ButtonStyle) {}

    #[cfg(target_os = "windows")]
    pub fn style_checkbox<W: AsWidget>(widget: &W, compact: bool) {
        use windows_core::Interface;
        use winui3::Microsoft::UI::Xaml::Controls as MUXC;
        let element = widget.as_widget();
        let Ok(checkbox) = element.as_winui().cast::<MUXC::CheckBox>() else {
            return;
        };
        let _ = checkbox.SetFontSize(if compact { 11.0 } else { 14.0 });
    }

    #[cfg(target_os = "macos")]
    pub fn style_checkbox<W: AsWidget>(widget: &W, compact: bool) {
        use std::ffi::c_void;
        unsafe extern "C" {
            fn omniprog_appkit_style_checkbox(view: *mut c_void, compact: bool);
        }
        let handle = widget.as_widget();
        let view = handle.as_app_kit();
        let ptr = objc2::rc::Retained::as_ptr(view) as *mut c_void;
        if !ptr.is_null() {
            // Safety: pointer comes from a live native NSView owned by winio.
            unsafe { omniprog_appkit_style_checkbox(ptr, compact) }
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn style_checkbox<W: AsWidget>(_widget: &W, _compact: bool) {}

    pub fn set_min_window_size<W: AsWindow>(_window: &W, _min_size: Size) {}

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn apply_window_icon<W: AsWindow>(_window: &W) {}

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn set_always_on_top<W: AsWindow>(_window: &W, _on: bool) {}

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn cursor_position<W: AsWindow>(_window: &W) -> Option<(f64, f64)> {
        None
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn left_button_down() -> Option<bool> {
        None
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn focus_widget<W: AsWidget>(_widget: &W) -> bool {
        false
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn text_input_focused() -> bool {
        false
    }
}

#[cfg(target_os = "windows")]
mod win_window {
    use windows_core::Interface;
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, HWND_NOTOPMOST, HWND_TOPMOST, ICON_BIG, ICON_SMALL,
        IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, LoadImageW, SM_CXICON, SM_CXSMICON, SM_CYICON,
        SM_CYSMICON, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetWindowPos,
        WM_SETICON,
    };
    use winio::handle::{AsWidget, AsWindow};
    use winui3::Microsoft::UI::Xaml::{FocusState, IWindowNative, UIElement};

    const APP_ICON_RESOURCE_ID: u32 = 1;

    pub fn apply_window_icon<W: AsWindow>(window: &W) {
        let handle = window.as_window();
        let win = handle.as_winui();
        let Ok(native) = win.cast::<IWindowNative>() else {
            return;
        };
        let Ok(hwnd) = (unsafe { native.WindowHandle() }) else {
            return;
        };
        // Safety: hwnd is the live top-level window; the module resource ID is
        // compiled into this executable (see build.rs), and LR_SHARED lets
        // Windows manage the returned HICON handles.
        unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            if module.is_null() {
                return;
            }
            let name: *const u16 = std::ptr::without_provenance(APP_ICON_RESOURCE_ID as usize);
            let big = LoadImageW(
                module,
                name,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXICON),
                GetSystemMetrics(SM_CYICON),
                LR_DEFAULTCOLOR | LR_SHARED,
            );
            if !big.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big as isize);
            }
            let small = LoadImageW(
                module,
                name,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR | LR_SHARED,
            );
            if !small.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
            }
        }
    }

    pub fn set_always_on_top<W: AsWindow>(window: &W, on: bool) {
        let handle = window.as_window();
        let win = handle.as_winui();
        let Ok(native) = win.cast::<IWindowNative>() else {
            return;
        };
        let Ok(hwnd) = (unsafe { native.WindowHandle() }) else {
            return;
        };
        let insert_after = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
        // Safety: hwnd comes from the live WinUI window owned by winio.
        unsafe {
            SetWindowPos(
                hwnd,
                insert_after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub fn cursor_position<W: AsWindow>(window: &W) -> Option<(f64, f64)> {
        let handle = window.as_window();
        let win = handle.as_winui();
        let native = win.cast::<IWindowNative>().ok()?;
        let hwnd = unsafe { native.WindowHandle().ok()? };
        let mut point = POINT { x: 0, y: 0 };
        // Safety: point is a valid output buffer for GetCursorPos.
        if unsafe { GetCursorPos(&mut point) } == 0 {
            return None;
        }
        // Safety: hwnd comes from the live WinUI window owned by winio.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let scale = if dpi == 0 { 1.0 } else { f64::from(dpi) / 96.0 };
        Some((f64::from(point.x) / scale, f64::from(point.y) / scale))
    }

    pub fn left_button_down() -> Option<bool> {
        // Safety: GetAsyncKeyState has no pointer preconditions.
        Some((unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON)) } as u16 & 0x8000) != 0)
    }

    pub fn focus_widget<W: AsWidget>(widget: &W) -> bool {
        let element = widget.as_widget();
        let Ok(ui) = element.as_winui().cast::<UIElement>() else {
            return false;
        };
        ui.Focus(FocusState::Programmatic).unwrap_or(false)
    }

    pub fn focus_and_select<W: AsWidget>(widget: &W) -> bool {
        focus_widget(widget)
    }

    pub fn text_input_focused() -> bool {
        false
    }
}

#[cfg(target_os = "macos")]
mod mac_window {
    use std::ffi::c_void;
    use winio::handle::{AsWidget, AsWindow};

    unsafe extern "C" {
        fn omniprog_appkit_set_window_icon(window: *mut c_void, data: *const u8, len: i32);
        fn omniprog_appkit_set_always_on_top(window: *mut c_void, on: bool);
        fn omniprog_appkit_cursor_pos(x: *mut f64, y: *mut f64) -> bool;
        fn omniprog_appkit_left_button_down() -> bool;
        fn omniprog_appkit_focus_view(view: *mut c_void) -> bool;
    }

    pub fn apply_window_icon<W: AsWindow>(window: &W) {
        let handle = window.as_window();
        let ns_window = handle.as_app_kit();
        let ptr = objc2::rc::Retained::as_ptr(ns_window) as *mut c_void;
        if !ptr.is_null() {
            // Safety: pointer comes from a live native NSWindow owned by winio,
            // and APP_ICON_PNG is static data valid for the call duration.
            unsafe {
                omniprog_appkit_set_window_icon(
                    ptr,
                    super::APP_ICON_PNG.as_ptr(),
                    super::APP_ICON_PNG.len() as i32,
                )
            }
        }
    }

    pub fn set_always_on_top<W: AsWindow>(window: &W, on: bool) {
        let handle = window.as_window();
        let ns_window = handle.as_app_kit();
        let ptr = objc2::rc::Retained::as_ptr(ns_window) as *mut c_void;
        if !ptr.is_null() {
            // Safety: pointer comes from a live native NSWindow owned by winio.
            unsafe { omniprog_appkit_set_always_on_top(ptr, on) }
        }
    }

    pub fn cursor_position<W: AsWindow>(_window: &W) -> Option<(f64, f64)> {
        let mut x = 0.0;
        let mut y = 0.0;
        // Safety: AppKit coordinates have no extra preconditions here.
        if unsafe { omniprog_appkit_cursor_pos(&mut x, &mut y) } {
            // AppKit's screen y axis points up; normalize to y-down like the
            // canvas pointer coordinates used by the drag mapping.
            Some((x, -y))
        } else {
            None
        }
    }

    pub fn left_button_down() -> Option<bool> {
        // Safety: NSEvent class method has no extra preconditions.
        Some(unsafe { omniprog_appkit_left_button_down() })
    }

    pub fn focus_widget<W: AsWidget>(widget: &W) -> bool {
        let handle = widget.as_widget();
        let view = handle.as_app_kit();
        let ptr = objc2::rc::Retained::as_ptr(view) as *mut c_void;
        if ptr.is_null() {
            return false;
        }
        // Safety: pointer comes from a live native NSView owned by winio.
        unsafe { omniprog_appkit_focus_view(ptr) }
    }

    pub fn focus_and_select<W: AsWidget>(widget: &W) -> bool {
        focus_widget(widget)
    }

    pub fn text_input_focused() -> bool {
        false
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub use imp::text_input_focused;
pub use imp::{
    apply_theme, detect_system_theme, set_min_window_size, style_button, style_checkbox,
};
#[cfg(target_os = "linux")]
pub use imp::{apply_window_icon, set_always_on_top};
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub use imp::{apply_window_icon, set_always_on_top};
#[cfg(target_os = "linux")]
pub use imp::{cursor_position, focus_and_select, focus_widget, left_button_down};
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub use imp::{cursor_position, focus_and_select, focus_widget, left_button_down};
#[cfg(target_os = "macos")]
pub use mac_window::text_input_focused;
#[cfg(target_os = "macos")]
pub use mac_window::{
    apply_window_icon, cursor_position, focus_and_select, focus_widget, left_button_down,
    set_always_on_top,
};
#[cfg(target_os = "windows")]
pub use win_window::text_input_focused;
#[cfg(target_os = "windows")]
pub use win_window::{
    apply_window_icon, cursor_position, focus_and_select, focus_widget, left_button_down,
    set_always_on_top,
};

fn theme_override() -> Option<Theme> {
    match std::env::var("OMNIPROG_THEME") {
        Ok(value) if value.eq_ignore_ascii_case("dark") => Some(Theme::Dark),
        Ok(value) if value.eq_ignore_ascii_case("light") => Some(Theme::Light),
        _ => None,
    }
}

/// Detect the operating system's appearance and apply the matching native
/// Qt palette on Linux, returning the theme for the painted workbench surface.
/// `OMNIPROG_THEME=dark|light` is an explicit diagnostic override; by default
/// the desktop colour scheme is followed.
pub fn init_theme() -> Theme {
    let theme = theme_override().unwrap_or_else(detect_system_theme);
    apply_theme(theme);
    theme
}

/// Re-read the OS appearance after a native theme-change notification.
pub fn refresh_theme() -> Theme {
    let theme = theme_override().unwrap_or_else(detect_system_theme);
    apply_theme(theme);
    theme
}

#[cfg(target_os = "linux")]
pub use imp::{install_search_enter, take_search_enter};

#[cfg(target_os = "windows")]
mod win_search {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_core::Interface;
    use winio::handle::AsWidget;
    use winui3::Microsoft::UI::Xaml::Controls as MUXC;

    static SEARCH_ENTER: AtomicBool = AtomicBool::new(false);

    /// Observe Enter/Return on the search field through the native WinUI
    /// TextBox key event; Winio's Edit wrapper only surfaces text changes.
    pub fn install_search_enter<W: AsWidget>(widget: &W) {
        let element = widget.as_widget();
        let Ok(text_box) = element.as_winui().cast::<MUXC::TextBox>() else {
            return;
        };
        if let Ok(revoker) = text_box.KeyDown(|_, args| {
            let args = args.ok()?;
            // VirtualKey::Enter == 13. Mark handled so no default action fires.
            if args.Key()?.0 == 13 {
                SEARCH_ENTER.store(true, Ordering::Release);
                args.SetHandled(true)?;
            }
            Ok(())
        }) {
            // Keep the handler registered for the lifetime of the edit box;
            // Winio uses the same forget pattern for widget events.
            revoker.forget();
        }
    }

    pub fn take_search_enter() -> bool {
        SEARCH_ENTER.swap(false, Ordering::AcqRel)
    }
}

#[cfg(target_os = "windows")]
pub use win_search::{install_search_enter, take_search_enter};

#[cfg(target_os = "macos")]
mod mac_search {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use winio::handle::AsWidget;

    unsafe extern "C" {
        fn omniprog_appkit_watch_enter(view: *mut c_void, callback: extern "C" fn());
    }

    static SEARCH_ENTER: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_search_enter() {
        SEARCH_ENTER.store(true, Ordering::Release);
    }

    /// Observe Enter/Return in the NSTextField field editor (skipping IME
    /// composition) through the AppKit local event monitor.
    pub fn install_search_enter<W: AsWidget>(widget: &W) {
        let handle = widget.as_widget();
        let view = handle.as_app_kit();
        let ptr = objc2::rc::Retained::as_ptr(view) as *mut c_void;
        if !ptr.is_null() {
            // Safety: pointer comes from a live native view owned by winio.
            unsafe { omniprog_appkit_watch_enter(ptr, on_search_enter) }
        }
    }

    pub fn take_search_enter() -> bool {
        SEARCH_ENTER.swap(false, Ordering::AcqRel)
    }
}

#[cfg(target_os = "macos")]
pub use mac_search::{install_search_enter, take_search_enter};

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
mod no_search {
    use winio::handle::AsWidget;

    pub fn install_search_enter<W: AsWidget>(_widget: &W) {}

    pub fn take_search_enter() -> bool {
        false
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub use no_search::{install_search_enter, take_search_enter};
