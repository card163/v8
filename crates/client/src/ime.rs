//! 密码框获得焦点时，把输入法临时切到英文（ASCII）输入源，离开后恢复。
//! winit 在 macOS 上忽略 `ImePurpose::Password`，所以这里直接调用系统接口；
//! 其他平台暂不处理。

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;
    use std::sync::Mutex;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn TISCopyCurrentKeyboardInputSource() -> *const c_void;
        fn TISCopyCurrentASCIICapableKeyboardInputSource() -> *const c_void;
        fn TISSelectInputSource(source: *const c_void) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
        fn CFEqual(a: *const c_void, b: *const c_void) -> u8;
    }

    /// 切换前的输入源（持有一次引用），`None` 表示当前没有被我们切换过
    struct Saved(*const c_void);
    unsafe impl Send for Saved {}
    static SAVED: Mutex<Option<Saved>> = Mutex::new(None);

    pub fn set(active: bool) {
        let mut saved = SAVED.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            if active && saved.is_none() {
                let ascii = TISCopyCurrentASCIICapableKeyboardInputSource();
                let current = TISCopyCurrentKeyboardInputSource();
                if ascii.is_null() || current.is_null() {
                    for p in [ascii, current] {
                        if !p.is_null() {
                            CFRelease(p);
                        }
                    }
                    return;
                }
                if CFEqual(ascii, current) != 0 {
                    // 已经是英文，无需切换，也无需恢复
                    CFRelease(ascii);
                    CFRelease(current);
                    return;
                }
                TISSelectInputSource(ascii);
                CFRelease(ascii);
                *saved = Some(Saved(current));
            } else if !active {
                if let Some(Saved(prev)) = saved.take() {
                    TISSelectInputSource(prev);
                    CFRelease(prev);
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn set(_active: bool) {}
}

fn key() -> eframe::egui::Id {
    eframe::egui::Id::NULL.with("password_focus_frame")
}

/// 密码框每帧在持有焦点时调用
pub fn password_focused(ctx: &eframe::egui::Context) {
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|d| d.insert_temp(key(), frame));
}

/// 每帧末尾调用：本帧有密码框持有焦点则切英文，否则恢复
pub fn sync(ctx: &eframe::egui::Context) {
    let frame = ctx.cumulative_frame_nr();
    let active = ctx.data(|d| d.get_temp::<u64>(key())) == Some(frame);
    imp::set(active);
}
