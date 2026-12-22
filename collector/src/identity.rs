use crate::package;
use anyhow::{Result, ensure};
use std::{
    fs,
    os::windows::{
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree},
    Security::{Authorization::ConvertSidToStringSidW, *},
    Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW},
    System::{Com::CoTaskMemFree, RemoteDesktop::ProcessIdToSessionId, Threading::*},
    UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath},
};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn string(buf: &[u16]) -> String {
    String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())])
}
pub fn proc_path(pid: u32) -> String {
    let mut buf = [0u16; 2048];
    let mut len = buf.len() as u32;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return String::new();
        }
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok != 0 {
            return string(&buf[..len as usize]);
        }
    }
    String::new()
}
fn user_sid(pid: u32) -> Result<String> {
    // 不依赖用户名、环境变量或命令行提供的身份。UAC 换账号时不能给另一个账号留下任务。
    unsafe {
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        ensure!(!raw.is_null(), "无法确认进程身份");
        let process = OwnedHandle::from_raw_handle(raw);
        let mut raw = null_mut();
        ensure!(
            OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut raw) != 0,
            "无法读取进程令牌"
        );
        let token = OwnedHandle::from_raw_handle(raw);
        let mut data = [0usize;
            (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
        let mut size = 0;
        ensure!(
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                data.as_mut_ptr().cast(),
                size_of_val(&data) as u32,
                &mut size
            ) != 0,
            "无法确认登录用户"
        );
        let user = &*data.as_ptr().cast::<TOKEN_USER>();
        let mut text = null_mut();
        ensure!(
            ConvertSidToStringSidW(user.User.Sid, &mut text) != 0,
            "用户标识无效"
        );
        let sid = from_allocated_wide(text);
        LocalFree(text.cast());
        sid
    }
}

fn program_files() -> Result<PathBuf> {
    // 使用系统已知目录，不能把可被普通用户重写的便携版路径保存为高权限操作。
    unsafe {
        let mut path = null_mut();
        ensure!(
            SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut path) >= 0,
            "无法获取程序安装目录"
        );
        let value = from_allocated_wide(path);
        CoTaskMemFree(path.cast());
        Ok(PathBuf::from(value?))
    }
}

// 调用方只传入 Windows API 成功返回的以 NUL 结尾的缓冲区，并在复制后用对应 API 释放。
unsafe fn from_allocated_wide(text: *const u16) -> Result<String> {
    let mut len = 0;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    Ok(String::from_utf16(unsafe {
        std::slice::from_raw_parts(text, len)
    })?)
}

pub struct Installation {
    pub sid: String,
    pub collector: PathBuf,
}

impl Installation {
    pub fn current() -> Result<Self> {
        let sid = user_sid(std::process::id())?;
        let name = format!("Moliu.ETW.{sid}");
        let collector = program_files()?.join(&name).join("Collector.exe");
        Ok(Self { sid, collector })
    }

    pub fn check_user(&self, pid: u32) -> Result<()> {
        let mut own = 0;
        let mut other = 0;
        ensure!(
            unsafe {
                ProcessIdToSessionId(std::process::id(), &mut own) != 0
                    && ProcessIdToSessionId(pid, &mut other) != 0
            } && own == other
                && user_sid(pid)? == self.sid,
            "仅支持当前登录用户"
        );
        Ok(())
    }

    pub fn verify_client(&self, pid: u32) -> Result<()> {
        self.check_user(pid)?;
        self.check_directory()?;
        let path = proc_path(pid);
        // 即使签名有效也仅信任本地磁盘、同用户同会话的进程。只接受计划任务中的受保护副本。
        ensure!(
            self.is_collector(std::process::id())
                && path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && path.as_bytes().get(1..3) == Some(b":\\")
                && unsafe { GetDriveTypeW(wide(&path[..3]).as_ptr()) } == 3,
            "主程序身份不匹配"
        );
        package::verify_pair(&self.collector, Path::new(&path))
    }

    pub fn is_collector(&self, pid: u32) -> bool {
        self.collector
            .to_string_lossy()
            .eq_ignore_ascii_case(&proc_path(pid))
    }

    pub fn check_directory(&self) -> Result<()> {
        let dir = fs::symlink_metadata(self.collector.parent().unwrap())?;
        ensure!(
            dir.is_dir() && dir.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "采集目录无效"
        );
        if self.collector.try_exists()? {
            let file = fs::symlink_metadata(&self.collector)?;
            ensure!(
                file.is_file() && file.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "采集副本无效"
            );
        }
        Ok(())
    }
}
