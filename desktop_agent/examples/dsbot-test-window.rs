//! 测试用：只开一个窗口，关掉就退出。不是在自己的文件夹里运行就不开。
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    {
        use std::env::{current_dir, current_exe};
        use windows_sys::{Win32::UI::WindowsAndMessaging::MessageBoxW, w};
        if current_dir().ok().as_deref() != current_exe().unwrap().parent() {
            return;
        }
        let (text, title) = (w!("测试用的窗口，马上会自己关掉"), w!("dsbot"));
        // SAFETY: 两段字都以 0 结尾，一直都在。没有上级窗口。
        unsafe { MessageBoxW(std::ptr::null_mut(), text, title, 0) };
    }
}
