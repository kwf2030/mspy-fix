use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LPARAM, LRESULT, WPARAM,
        },
        System::{
            Console::{
                CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT,
                CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
            },
            Threading::{CreateMutexW, GetCurrentThreadId},
        },
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
                KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput,
                VIRTUAL_KEY, VK_CONTROL, VK_DIVIDE, VK_LWIN, VK_MENU, VK_OEM_2, VK_RWIN, VK_SHIFT,
            },
            WindowsAndMessaging::{
                CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT,
                KBDLLHOOKSTRUCT_FLAGS, LLKHF_ALTDOWN, MSG, PM_NOREMOVE, PeekMessageW,
                PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
                WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
            },
        },
    },
    core::{BOOL, Error, Result, w},
};

// 用于识别本程序通过 SendInput 注入的事件，避免递归（32/64 位通用）
const MAGIC_EXTRA_INFO: usize = 0x4D53_5059; // "MSPY"
const VK_DIVIDE_FALLBACK_SCAN: u16 = 0x35;

// 记录当前 VK_OEM_2 的按下是否已被重映射为 VK_DIVIDE，用于保证按下/弹起事件配对
static REMAPPED_SLASH_DOWN: AtomicBool = AtomicBool::new(false);
static MAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static DIVIDE_SCAN_CODE: AtomicU16 = AtomicU16::new(VK_DIVIDE_FALLBACK_SCAN);

struct MutexGuard(HANDLE);

impl Drop for MutexGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct HookGuard(HHOOK);

impl Drop for HookGuard {
    fn drop(&mut self) {
        let _ = unsafe { UnhookWindowsHookEx(self.0) };
    }
}

struct ConsoleCtrlGuard;

impl Drop for ConsoleCtrlGuard {
    fn drop(&mut self) {
        MAIN_THREAD_ID.store(0, Ordering::Release);
        let _ = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), false) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookDecision {
    PassThrough,
    RemapKeyDown,
    RemapKeyUp,
    ReleaseStaleAndPassThrough,
}

fn main() -> Result<()> {
    // 防止重复启动多个实例叠加全局键盘钩子
    let mutex_handle = unsafe { CreateMutexW(None, false, w!("Local\\mspy-fix-single-instance")) }?;
    let _mutex_guard = MutexGuard(mutex_handle);
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(());
    }

    // 缓存小键盘 '/' 的硬件扫描码
    let scan = unsafe { MapVirtualKeyW(VK_DIVIDE.0 as u32, MAPVK_VK_TO_VSC) } as u16;
    if scan != 0 {
        DIVIDE_SCAN_CODE.store(scan, Ordering::Relaxed);
    }

    // 在注册控制台信号处理器前先确保当前线程的消息队列已创建，
    // 以便 PostThreadMessageW(WM_QUIT) 始终可靠投递
    let mut msg = MSG::default();
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };

    MAIN_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    let _ctrl_guard = if unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) }.is_ok()
    {
        Some(ConsoleCtrlGuard)
    } else {
        None
    };

    // 安装低级键盘钩子（使用 RAII 保证退出时自动卸载）
    let hook =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0) }?;
    let _hook_guard = HookGuard(hook);

    // 消息循环：GetMessageW 返回 0 表示收到 WM_QUIT，返回 -1 表示发生错误
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 == 0 {
            break;
        }
        if ret.0 == -1 {
            return Err(Error::from_thread());
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    Ok(())
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {
            let tid = MAIN_THREAD_ID.load(Ordering::Acquire);
            if tid != 0 {
                let _ = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
            }
            BOOL(1)
        }
        _ => BOOL(0),
    }
}

fn is_key_down(vk: VIRTUAL_KEY) -> bool {
    // GetAsyncKeyState 返回值的最高位（i16 < 0）表示按键当前处于按下状态
    unsafe { GetAsyncKeyState(vk.0 as i32) < 0 }
}

fn has_modifier_down(flags: KBDLLHOOKSTRUCT_FLAGS) -> bool {
    (flags.0 & LLKHF_ALTDOWN.0) != 0
        || is_key_down(VK_CONTROL)
        || is_key_down(VK_SHIFT)
        || is_key_down(VK_MENU)
        || is_key_down(VK_LWIN)
        || is_key_down(VK_RWIN)
}

fn decide_hook_action(
    vk_code: u32,
    extra_info: usize,
    msg: u32,
    modifier_down: bool,
    remapped_down: bool,
) -> HookDecision {
    if extra_info == MAGIC_EXTRA_INFO || vk_code != VK_OEM_2.0 as u32 {
        return HookDecision::PassThrough;
    }

    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if !modifier_down {
                HookDecision::RemapKeyDown
            } else if remapped_down {
                // 若此前重映射的按下尚未收到弹起（如锁屏丢键或按住期间加按修饰键），
                // 先释放小键盘 '/' 以防卡键，再放行本次带修饰键的原始斜杠
                HookDecision::ReleaseStaleAndPassThrough
            } else {
                HookDecision::PassThrough
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            // 仅当对应的按下被重映射时才拦截弹起，避免松开顺序不同导致卡键
            if remapped_down {
                HookDecision::RemapKeyUp
            } else {
                HookDecision::PassThrough
            }
        }
        _ => HookDecision::PassThrough,
    }
}

fn send_numpad_divide(is_keyup: bool) -> bool {
    // 小键盘 '/' (VK_DIVIDE) 为扩展键，补充硬件扫描码与 KEYEVENTF_EXTENDEDKEY
    let mut flags: KEYBD_EVENT_FLAGS = KEYEVENTF_EXTENDEDKEY;
    if is_keyup {
        flags |= KEYEVENTF_KEYUP;
    }

    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_DIVIDE,
                wScan: DIVIDE_SCAN_CODE.load(Ordering::Relaxed),
                dwFlags: flags,
                time: 0,
                dwExtraInfo: MAGIC_EXTRA_INFO,
            },
        },
    };

    unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) == 1 }
}

unsafe extern "system" fn low_level_keyboard_proc(
    ncode: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if ncode == HC_ACTION as i32 && lparam.0 != 0 {
        let hook = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };

        // 快速路径：非目标键或本程序注入的事件直接放行，避免每次按键都查询修饰键状态
        if hook.dwExtraInfo != MAGIC_EXTRA_INFO && hook.vkCode == VK_OEM_2.0 as u32 {
            let msg = wparam.0 as u32;
            let remapped_down = REMAPPED_SLASH_DOWN.load(Ordering::Relaxed);
            let modifier_down =
                matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) && has_modifier_down(hook.flags);

            match decide_hook_action(
                hook.vkCode,
                hook.dwExtraInfo,
                msg,
                modifier_down,
                remapped_down,
            ) {
                HookDecision::RemapKeyDown => {
                    if send_numpad_divide(false) {
                        REMAPPED_SLASH_DOWN.store(true, Ordering::Relaxed);
                        return LRESULT(1);
                    }
                    // 发送失败时不拦截，避免吞键
                }
                HookDecision::RemapKeyUp => {
                    REMAPPED_SLASH_DOWN.store(false, Ordering::Relaxed);
                    if send_numpad_divide(true) {
                        return LRESULT(1);
                    }
                }
                HookDecision::ReleaseStaleAndPassThrough => {
                    REMAPPED_SLASH_DOWN.store(false, Ordering::Relaxed);
                    let _ = send_numpad_divide(true);
                }
                HookDecision::PassThrough => {}
            }
        }
    }

    unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLASH_VK: u32 = VK_OEM_2.0 as u32;
    const DIVIDE_VK: u32 = VK_DIVIDE.0 as u32;

    #[test]
    fn remaps_plain_slash_down_repeat_and_up() {
        assert_eq!(
            decide_hook_action(SLASH_VK, 0, WM_KEYDOWN, false, false),
            HookDecision::RemapKeyDown
        );
        // 长按自动重复
        assert_eq!(
            decide_hook_action(SLASH_VK, 0, WM_KEYDOWN, false, true),
            HookDecision::RemapKeyDown
        );
        assert_eq!(
            decide_hook_action(SLASH_VK, 0, WM_KEYUP, false, true),
            HookDecision::RemapKeyUp
        );
    }

    #[test]
    fn shift_slash_then_release_shift_first_does_not_stick_oem2() {
        // Shift + '/' 按下：放行
        assert_eq!(
            decide_hook_action(SLASH_VK, 0, WM_KEYDOWN, true, false),
            HookDecision::PassThrough
        );
        // 先松开 Shift，再松开 '/'：此时 modifier_down == false，但 remapped_down == false，必须放行
        assert_eq!(
            decide_hook_action(SLASH_VK, 0, WM_KEYUP, false, false),
            HookDecision::PassThrough
        );
    }

    #[test]
    fn slash_down_then_press_modifier_then_release_slash_releases_divide() {
        // 无修饰键按下 '/' -> 重映射
        assert_eq!(
            decide_hook_action(SLASH_VK, 0, WM_KEYDOWN, false, false),
            HookDecision::RemapKeyDown
        );
        // 按住期间按下 Alt/Shift 后松开 '/' -> 即使修饰键处于按下状态或变为 WM_SYSKEYUP，仍须释放 VK_DIVIDE
        assert_eq!(
            decide_hook_action(SLASH_VK, 0, WM_SYSKEYUP, true, true),
            HookDecision::RemapKeyUp
        );
    }

    #[test]
    fn recovers_from_stale_remapped_state_when_modifier_slash_pressed() {
        // 模拟锁屏丢掉 KEYUP 后，再次按下 Shift + '/'
        assert_eq!(
            decide_hook_action(SLASH_VK, 0, WM_KEYDOWN, true, true),
            HookDecision::ReleaseStaleAndPassThrough
        );
    }

    #[test]
    fn ignores_self_injected_other_keys_and_unknown_messages() {
        assert_eq!(
            decide_hook_action(SLASH_VK, MAGIC_EXTRA_INFO, WM_KEYDOWN, false, false),
            HookDecision::PassThrough
        );
        assert_eq!(
            decide_hook_action(DIVIDE_VK, 0, WM_KEYDOWN, false, false),
            HookDecision::PassThrough
        );
        // 未知消息类型绝不触发 SendInput
        assert_eq!(
            decide_hook_action(SLASH_VK, 0, 0x9999, false, false),
            HookDecision::PassThrough
        );
    }
}
