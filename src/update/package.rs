//! 便携版就地升级。沿用采集端的发布身份，单独固定墨流公钥，不把下载文件自带的公钥当作信任来源。
use super::{
    VERSION,
    github::{MAX_PACKAGE, Update},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey},
};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{self, Command},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, WAIT_OBJECT_0},
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE, ReplaceFileW,
    },
    System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    },
};

// v0.4.0 正式包中 SEC1 未压缩 P-256 公钥的 SHA-256，已与原发布密钥核对。
const PUBLISHER: &str = "BEBEC6F2633CB1C01A5A487B83B8E17DD75F3AF7DC5F71163DEA71CA29793604";
const RELEASE: &[u8] = b"Moliu.Release.v1";

fn verify(bytes: &[u8], version: &str) -> Result<()> {
    // 尾部布局与 collector/src/package.rs 一致。签名还覆盖紧挨采集摘要的版本标记，
    // 因此即使拿到旧版的有效签名，也不能靠改 GitHub 标签使其成为新版。
    let (signed, signature) = bytes.split_at(bytes.len().saturating_sub(64));
    let fields = signed.strip_suffix(RELEASE).context("缺少墨流发布签名")?;
    ensure!(fields.len() > 65 + 32, "发布签名不完整");
    let (body, key) = fields.split_at(fields.len() - 65);
    ensure!(
        format!("{:X}", Sha256::digest(key)) == PUBLISHER,
        "非墨流正式发布密钥"
    );
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key)
        .verify(signed, signature)
        .map_err(|_| anyhow!("墨流发布签名无效"))?;
    let marker = format!("\0Moliu.Update.v1\0windows-x64\0v{version}\0");
    ensure!(
        body[..body.len() - 32].ends_with(marker.as_bytes()),
        "程序版本或平台与发行信息不符"
    );
    Ok(())
}

fn locked(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && (1..=MAX_PACKAGE).contains(&meta.len()),
        "程序文件无效"
    );
    Ok(file)
}

fn host(path: &Path) -> Result<File> {
    let mut file = locked(path)?;
    let mut bytes = Vec::with_capacity(file.metadata()?.len() as usize);
    file.read_to_end(&mut bytes)?;
    verify(&bytes, VERSION)?;
    Ok(file)
}

pub(super) fn official() -> bool {
    env::current_exe().is_ok_and(|path| host(&path).is_ok())
}

fn require_standard_user() -> Result<()> {
    unsafe {
        let mut token = null_mut();
        ensure!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) != 0,
            "无法读取进程权限"
        );
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        CloseHandle(token);
        ensure!(
            ok != 0 && elevation.TokenIsElevated == 0,
            "请使用普通用户权限运行墨流后更新"
        );
    }
    Ok(())
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn replace(target: &Path, source: &Path, backup: Option<&Path>) -> io::Result<()> {
    let backup = backup.map(wide);
    let ok = unsafe {
        ReplaceFileW(
            wide(target).as_ptr(),
            wide(source).as_ptr(),
            backup.as_ref().map_or(null(), |p| p.as_ptr()),
            0,
            null(),
            null(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) struct Package {
    target: PathBuf,
    part: PathBuf,
    backup: PathBuf,
    digest: [u8; 32],
    _directory: File,
    locks: Option<(File, File)>,
}

impl Drop for Package {
    fn drop(&mut self) {
        // 只清理由本次 create_new 独占创建、还没交给系统替换的暂存文件。
        if self.locks.take().is_some() {
            let _ = fs::remove_file(&self.part);
        }
    }
}

impl Package {
    pub fn download(
        update: &Update,
        cancel: &AtomicBool,
        progress: impl FnMut(u8),
    ) -> Result<Self> {
        require_standard_user()?;
        let bytes = update.download(cancel, progress)?;
        ensure!(!cancel.load(Ordering::Acquire), "已取消");
        verify(&bytes, &update.version)?;
        let digest = Sha256::digest(&bytes);
        if let Some(expected) = &update.digest {
            ensure!(
                *expected == format!("sha256:{digest:x}"),
                "下载摘要与 GitHub 不符"
            );
        }
        // 慢请求取消后可能还在等待网络返回。只在即将暂存时锁定并复验当前程序，
        // 避免旧下载继续占用原 EXE，阻塞立即重试的替换操作。
        ensure!(!cancel.load(Ordering::Acquire), "已取消");
        let target = env::current_exe()?;
        let original = host(&target).context("当前程序未通过墨流正式版校验")?;
        ensure!(!cancel.load(Ordering::Acquire), "已取消");
        Self::stage(target, original, &bytes, digest.into())
    }

    fn stage(target: PathBuf, original: File, bytes: &[u8], digest: [u8; 32]) -> Result<Self> {
        let dir = target.parent().context("无法定位程序目录")?;
        let directory = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dir)?;
        ensure!(
            directory.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "请在实际程序目录中更新"
        );
        let mut nonce = [0; 8];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow!("无法创建暂存文件名"))?;
        let id = u64::from_le_bytes(nonce);
        let part = dir.join(format!(".moliu-{id:016x}.part"));
        let backup = dir.join(format!("Moliu-v{VERSION}-{id:016x}.bak"));
        let output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&part)
            .context("程序目录不可写，请将墨流放到可写目录")?;
        let mut package = Self {
            target,
            part,
            backup,
            digest,
            _directory: directory,
            locks: Some((original, output)),
        };
        let file = &mut package.locks.as_mut().unwrap().1;
        file.write_all(bytes)
            .context("写入更新失败，请检查剩余空间")?;
        file.sync_all().context("无法保存更新文件")?;
        Ok(package)
    }

    fn apply(mut self, start: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        ensure!(!self.backup.try_exists()?, "备份文件已存在");
        // ReplaceFileW 需要独占访问新版文件。在调用前释放锁，替换后锁定实际启动路径并复核内容。
        drop(self.locks.take());
        if let Err(error) = replace(&self.target, &self.part, Some(&self.backup)) {
            let _ = fs::remove_file(&self.part);
            // Windows 的部分失败状态会把原文件移到备份位置，却未能把新版移到目标位置。
            if !self.target.try_exists()? && self.backup.try_exists()? {
                fs::rename(&self.backup, &self.target)
                    .context("请从程序目录的 .bak 文件恢复原版")?;
            }
            return Err(error).context("替换失败，请检查文件占用和目录权限");
        }
        let launch = || -> Result<()> {
            let mut file = locked(&self.target)?;
            let mut hash = Sha256::new();
            io::copy(&mut file, &mut hash)?;
            ensure!(
                hash.finalize().as_slice() == self.digest,
                "替换后的程序内容已变化"
            );
            start(&self.target)
        };
        if let Err(error) = launch() {
            replace(&self.target, &self.backup, None)
                .context("未能回退，请从程序目录的 .bak 文件恢复原版")?;
            bail!("已恢复原版，{error}");
        }
        Ok(())
    }

    pub fn restart(self) -> Result<()> {
        self.apply(|target| {
            Command::new(target)
                .arg("--after-update")
                .arg(process::id().to_string())
                .current_dir(target.parent().unwrap())
                .spawn()
                .context("无法启动新版程序")?;
            Ok(())
        })
    }
}

// 新进程等旧进程正常停止采集、关闭数据库并释放单实例锁，避免被当作重复启动。
pub fn wait_for_previous(pid: u32) -> Result<()> {
    ensure!(pid != 0 && pid != process::id(), "更新进程无效");
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            ensure!(
                GetLastError() == ERROR_INVALID_PARAMETER,
                "无法确认旧版已退出"
            );
            return Ok(());
        }
        let status = WaitForSingleObject(process, 30_000);
        CloseHandle(process);
        ensure!(status == WAIT_OBJECT_0, "旧版尚未退出，请稍后重新打开墨流");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let mut id = [0; 8];
        SystemRandom::new().fill(&mut id).unwrap();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("墨流 更新测试-{:016x}", u64::from_le_bytes(id)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn portable_replacement_is_exclusive_and_reversible() -> Result<()> {
        let dir = scratch();
        let target = dir.join("Moliu.exe");
        fs::write(&target, b"old")?;
        let other = dir.join("other.part");
        fs::write(&other, b"untouched")?;
        let stage = |content: &[u8]| {
            Package::stage(
                target.clone(),
                locked(&target)?,
                content,
                Sha256::digest(b"new").into(),
            )
        };
        let package = stage(b"new")?;
        let part = package.part.clone();
        assert!(fs::write(&part, b"bad").is_err());
        assert!(fs::write(&target, b"bad").is_err());
        drop(package);
        assert!(!part.exists());

        // 文件占用、待启动内容变化和 CreateProcess 失败时，原入口必须保留原版。
        let lock = locked(&target)?;
        assert!(stage(b"new")?.apply(|_| panic!("目标被占用")).is_err());
        drop(lock);
        assert_eq!(fs::read(&target)?, b"old");
        assert!(stage(b"changed")?.apply(|_| panic!("摘要不符")).is_err());
        assert_eq!(fs::read(&target)?, b"old");
        assert!(stage(b"new")?.apply(|_| bail!("模拟启动失败")).is_err());
        assert_eq!(fs::read(&target)?, b"old");

        let package = stage(b"new")?;
        let backup = package.backup.clone();
        package.apply(|path| {
            assert_eq!(fs::read(path)?, b"new");
            assert!(fs::write(path, b"bad").is_err());
            Ok(())
        })?;
        assert_eq!(fs::read(&backup)?, b"old");
        assert_eq!(fs::read(&other)?, b"untouched");
        for file in [target, backup, other] {
            fs::remove_file(file)?;
        }
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn rejects_unsigned_and_incomplete_packages() {
        assert!(verify(b"unsigned", VERSION).is_err());
        let mut data = RELEASE.to_vec();
        data.extend([0; 64]);
        assert!(verify(&data, VERSION).is_err());
        assert!(wait_for_previous(process::id()).is_err());
    }

    #[test]
    #[ignore = "使用本地签名包，在独立目录演练替换和只读启动，不访问真实配置或采集"]
    fn signed_package() -> Result<()> {
        let exe = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/dist/Moliu.exe");
        let mut data = fs::read(&exe)?;
        verify(&data, VERSION)?;
        assert!(verify(&data, &format!("{VERSION}.1")).is_err());
        data[0] ^= 1;
        assert!(verify(&data, VERSION).is_err());
        data[0] ^= 1;
        let key_offset = data.len() - 64 - RELEASE.len() - 65;
        data[key_offset] ^= 1;
        assert!(verify(&data, VERSION).is_err());
        data[key_offset] ^= 1;
        let dir = scratch();
        let target = dir.join("Moliu.exe");
        fs::copy(&exe, &target)?;
        let package = Package::stage(
            target.clone(),
            host(&target)?,
            &data,
            Sha256::digest(&data).into(),
        )?;
        let backup = package.backup.clone();
        package.apply(|path| {
            let child = Command::new(path)
                .arg("--collector-info")
                .current_dir(&dir)
                .stdout(process::Stdio::piped())
                .spawn()?;
            wait_for_previous(child.id())?;
            let out = child.wait_with_output()?;
            ensure!(
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout).contains("signed=true"),
                "替换后正式版签名回读失败"
            );
            Ok(())
        })?;
        assert_eq!(fs::read(&backup)?, data);
        fs::remove_file(target)?;
        fs::remove_file(backup)?;
        fs::remove_dir(dir)?;
        Ok(())
    }
}
