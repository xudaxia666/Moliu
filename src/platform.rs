use crate::{Desktop, UpdatePhase, etw::wide};
use anyhow::{Result, ensure};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};
use std::{
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        Storage::FileSystem::GetDriveTypeW,
        System::{LibraryLoader::GetModuleHandleW, Threading::CreateMutexW},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::w,
};
use winreg::{RegKey, enums::*};

const CLASS: *const u16 = w!("Moliu.TrayHost.v1");
const CALLBACK: u32 = WM_APP + 2;
const RESTORE: u32 = WM_APP + 3;
static ACTION: AtomicU32 = AtomicU32::new(0);
static TASKBAR: AtomicU32 = AtomicU32::new(0);
static UPDATE_NOTICE: AtomicBool = AtomicBool::new(false);
static UPDATE_MENU: AtomicU32 = AtomicU32::new(0);
pub struct Lock(HANDLE);
impl Lock {
    pub fn acquire() -> Result<Option<Self>> {
        unsafe {
            let handle = CreateMutexW(null(), 0, w!("Local\\Moliu.Client.v1"));
            let error = GetLastError();
            ensure!(!handle.is_null(), "无法建立单实例锁");
            if error == ERROR_ALREADY_EXISTS {
                let hwnd = FindWindowW(CLASS, null());
                if !hwnd.is_null() {
                    PostMessageW(hwnd, RESTORE, 0, 0);
                }
                CloseHandle(handle);
                return Ok(None);
            }
            Ok(Some(Self(handle)))
        }
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
pub fn show(ui: &Desktop) {
    let _ = ui.show();
    ui.window().set_minimized(false);
    let prov = ui.window().window_handle();
    if let Ok(handle) = prov.window_handle()
        && let RawWindowHandle::Win32(win) = handle.as_raw()
    {
        unsafe {
            SetForegroundWindow(win.hwnd.get() as HWND);
        }
    }
}
fn put(dst: &mut [u16], text: &str) {
    let n = dst.len().saturating_sub(1);
    for (d, c) in dst.iter_mut().take(n).zip(text.encode_utf16()) {
        *d = c;
    }
}
fn data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}
fn add(hwnd: HWND) -> bool {
    let mut d = data(hwnd);
    d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    d.uCallbackMessage = CALLBACK;
    // 根据 Windows 小图标尺寸直接选取 ICO 对应帧，避免先加载默认尺寸再二次缩放。
    d.hIcon = unsafe {
        LoadImageW(
            GetModuleHandleW(null()),
            std::ptr::without_provenance::<u16>(1),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_SHARED,
        )
    };
    if d.hIcon.is_null() {
        d.hIcon = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
    }
    put(&mut d.szTip, "墨流");
    unsafe { Shell_NotifyIconW(NIM_ADD, &d) != 0 }
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == CALLBACK
        && lp as u32 == NIN_BALLOONUSERCLICK
        && UPDATE_NOTICE.swap(false, Ordering::Relaxed)
    {
        ACTION.store(4, Ordering::Relaxed);
        return 0;
    }
    if msg == RESTORE || (msg == CALLBACK && lp as u32 == WM_LBUTTONUP) {
        ACTION.store(1, Ordering::Relaxed);
        return 0;
    }
    if msg == TASKBAR.load(Ordering::Relaxed) && msg != 0 {
        add(hwnd);
        return 0;
    }
    if msg == CALLBACK && lp as u32 == WM_RBUTTONUP {
        unsafe {
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, 1, w!("打开墨流"));
            AppendMenuW(menu, MF_STRING, 2, w!("订阅用量"));
            let update = match UPDATE_MENU.load(Ordering::Relaxed) {
                1 => w!("发现新版本…"),
                2 => w!("查看更新进度…"),
                3 => w!("安装已下载的更新…"),
                _ => w!("检查更新…"),
            };
            AppendMenuW(menu, MF_STRING, 4, update);
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, 3, w!("退出"));
            let mut point = POINT::default();
            GetCursorPos(&mut point);
            SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD,
                point.x,
                point.y,
                0,
                hwnd,
                null(),
            );
            DestroyMenu(menu);
            ACTION.store(cmd as u32, Ordering::Relaxed);
        }
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
pub struct Tray {
    hwnd: HWND,
    pub ready: bool,
}
impl Tray {
    pub fn new() -> Self {
        unsafe {
            let h = GetModuleHandleW(null());
            let c = WNDCLASSW {
                hInstance: h,
                lpszClassName: CLASS,
                lpfnWndProc: Some(wndproc),
                ..Default::default()
            };
            RegisterClassW(&c);
            TASKBAR.store(
                RegisterWindowMessageW(w!("TaskbarCreated")),
                Ordering::Relaxed,
            );
            let hwnd = CreateWindowExW(
                0,
                CLASS,
                CLASS,
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                h,
                null(),
            );
            Self {
                hwnd,
                ready: !hwnd.is_null() && add(hwnd),
            }
        }
    }
    pub fn action(&self) -> u32 {
        ACTION.swap(0, Ordering::Relaxed)
    }
    pub fn update_menu(&self, phase: UpdatePhase) {
        let item = match phase {
            UpdatePhase::Available => 1,
            UpdatePhase::Checking | UpdatePhase::Downloading => 2,
            UpdatePhase::Ready => 3,
            _ => 0,
        };
        UPDATE_MENU.store(item, Ordering::Relaxed);
    }
    pub fn announce_update(&self, version: &str) {
        if !self.ready {
            return;
        }
        let mut d = data(self.hwnd);
        d.uFlags = NIF_INFO;
        d.dwInfoFlags = NIIF_INFO;
        put(&mut d.szInfoTitle, &format!("墨流 v{version} 可用"));
        put(&mut d.szInfo, "点击查看更新说明，选择方便的时间安装。");
        UPDATE_NOTICE.store(true, Ordering::Relaxed);
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &d);
        }
    }
    pub fn update(&self, tip: &str, alert: &str) {
        if !self.ready {
            return;
        }
        let mut d = data(self.hwnd);
        d.uFlags = NIF_TIP;
        put(&mut d.szTip, tip);
        if !alert.is_empty() {
            UPDATE_NOTICE.store(false, Ordering::Relaxed);
            d.uFlags |= NIF_INFO;
            d.dwInfoFlags = NIIF_INFO;
            put(&mut d.szInfoTitle, "墨流 · 用量提醒");
            put(&mut d.szInfo, alert);
        }
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &d);
        }
    }
}
pub fn open_release(url: &str) -> Result<()> {
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            w!("open"),
            wide(url).as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    ensure!(result as isize > 32, "无法打开 GitHub 发行说明");
    Ok(())
}
impl Drop for Tray {
    fn drop(&mut self) {
        if self.hwnd.is_null() {
            return;
        }
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &data(self.hwnd));
            DestroyWindow(self.hwnd);
        }
    }
}
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub fn startup() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_KEY)
        .and_then(|k| k.get_value::<String, _>("Moliu"))
        .is_ok()
}
pub fn set_startup(enable: bool) -> Result<()> {
    if startup() == enable {
        return Ok(());
    }
    // 只在用户保存时写入当前用户的单个启动项，不修改系统其他启动配置。
    let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)?;
    if enable {
        key.set_value(
            "Moliu",
            &format!("\"{}\" --tray", std::env::current_exe()?.display()),
        )?;
    } else {
        key.delete_value("Moliu")?;
    }
    Ok(())
}
pub fn fatal(message: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(message).as_ptr(),
            w!("墨流"),
            MB_OK | MB_ICONERROR,
        );
    }
}
pub fn icon(path: &str) -> Option<Image> {
    let b = path.as_bytes();
    // 进程路径来自连接信息，仅允许本地固定磁盘的可执行文件，避免访问共享路径。
    if b.len() < 4
        || !b[0].is_ascii_alphabetic()
        || &b[1..3] != b":\\"
        || !path.to_ascii_lowercase().ends_with(".exe")
        || path.contains('\0')
    {
        return None;
    }
    unsafe {
        if GetDriveTypeW(wide(&path[..3]).as_ptr()) != 3 {
            return None;
        }
        let mut inf = SHFILEINFOW::default();
        if SHGetFileInfoW(
            wide(path).as_ptr(),
            0,
            &mut inf,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        ) == 0
            || inf.hIcon.is_null()
        {
            return None;
        }
        let dc = CreateCompatibleDC(null_mut());
        let mut ptr = null_mut();
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 32,
                biHeight: -32,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
        let mut image = None;
        if !bmp.is_null() && !dc.is_null() {
            let old = SelectObject(dc, bmp);
            if DrawIconEx(dc, 0, 0, inf.hIcon, 32, 32, 0, null_mut(), DI_NORMAL) != 0 {
                GdiFlush();
                let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(32, 32);
                pixels
                    .make_mut_bytes()
                    .copy_from_slice(std::slice::from_raw_parts(ptr.cast::<u8>(), 32 * 32 * 4));
                for p in pixels.make_mut_bytes().as_chunks_mut::<4>().0 {
                    p.swap(0, 2);
                }
                image = Some(Image::from_rgba8_premultiplied(pixels));
            }
            SelectObject(dc, old);
        }
        if !bmp.is_null() {
            DeleteObject(bmp);
        }
        if !dc.is_null() {
            DeleteDC(dc);
        }
        DestroyIcon(inf.hIcon);
        image
    }
}
