//! Construction of the GPUI [`Application`], including whether AccessKit runs.

use gpui::{Application, AssetSource};

/// Build this process's [`Application`] on the native platform.
///
/// AccessKit is off on Macs with a Touch Bar, where closing a window would
/// otherwise abort the process. AppKit's Touch Bar finder observes the window's
/// content view through KVO, which swaps the view's class;
/// `accesskit_macos::SubclassingAdapter` swaps it too and, when the window
/// closes, restores the class it first saw. That discards the KVO registration,
/// so AppKit throws `NSRangeException` when it removes its observer.
///
/// Remove the exception once `gpui-pre` ships the fix proposed in
/// <https://github.com/zed-industries/zed/pull/65186>.
pub(crate) fn new_application(assets: impl AssetSource) -> Application {
    let platform = gpui_kit::platform::current_platform(false);
    let app = if closing_a_window_aborts_with_accesskit() {
        Application::new_inaccessible(platform)
    } else {
        Application::with_platform(platform)
    };
    app.with_assets(assets)
}

#[cfg(target_os = "macos")]
fn closing_a_window_aborts_with_accesskit() -> bool {
    // An unreadable model keeps accessibility: most Macs have no Touch Bar.
    hardware_model().is_some_and(|model| has_touch_bar(&model))
}

#[cfg(not(target_os = "macos"))]
fn closing_a_window_aborts_with_accesskit() -> bool {
    false
}

/// Whether a `hw.model` identifier names a Mac with a Touch Bar. The list is
/// closed: Apple sold the last one, the 13-inch M2 `MacBook` Pro, until 2023.
#[cfg(target_os = "macos")]
fn has_touch_bar(model: &str) -> bool {
    matches!(
        model,
        "MacBookPro13,2"
            | "MacBookPro13,3"
            | "MacBookPro14,2"
            | "MacBookPro14,3"
            | "MacBookPro15,1"
            | "MacBookPro15,2"
            | "MacBookPro15,3"
            | "MacBookPro15,4"
            | "MacBookPro16,1"
            | "MacBookPro16,2"
            | "MacBookPro16,3"
            | "MacBookPro16,4"
            | "MacBookPro17,1"
            | "Mac14,7"
    )
}

/// The `hw.model` sysctl, e.g. `MacBookPro17,1`.
#[cfg(target_os = "macos")]
#[expect(unsafe_code, reason = "one out-pointer read: sysctlbyname")]
fn hardware_model() -> Option<String> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: the name is a NUL-terminated literal; `buf` and `len` describe a
    // live writable buffer, which the kernel fills up to `len` before storing
    // the byte count back into `len`. Nothing is written (null new value, 0).
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.model".as_ptr(),
            buf.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let model = std::ffi::CStr::from_bytes_until_nul(buf.get(..len)?).ok()?;
    model.to_str().ok().map(str::to_owned)
}

#[cfg(test)]
#[cfg(target_os = "macos")]
mod tests {
    use super::*;

    #[test]
    fn neighbouring_models_without_a_touch_bar_keep_accessibility() {
        // The function-key 13-inch models of 2016 and 2017, then the 14- and
        // 16-inch models that dropped the Touch Bar, then other Mac14 machines.
        for model in [
            "MacBookPro13,1",
            "MacBookPro14,1",
            "MacBookPro18,1",
            "MacBookPro18,3",
            "Mac14,2",
            "Mac14,5",
            "Mac14,70",
            "",
        ] {
            assert!(!has_touch_bar(model), "{model:?}");
        }
    }

    #[test]
    fn first_and_last_touch_bar_models_are_recognised() {
        for model in ["MacBookPro13,2", "MacBookPro17,1", "Mac14,7"] {
            assert!(has_touch_bar(model), "{model:?}");
        }
    }

    #[test]
    fn this_macs_model_is_readable_and_unpadded() {
        let model = hardware_model().expect("hw.model is always present");
        assert!(
            model.contains("Mac") || model.contains("Virtual"),
            "{model:?}"
        );
        assert!(!model.contains('\0'), "{model:?}");
    }
}
