//! 授权由独立的采集映像和客户端身份共同决定，不能只看文件名、版本号或自报的哈希。
use anyhow::{Result, ensure};
use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::windows::fs::OpenOptionsExt,
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

const RELEASE: &[u8] = b"Moliu.Release.v1";
const APPROVAL: &[u8] = b"Moliu.ETW.v1";
const SHA256_SIZE: usize = 32;
const KEY_SIZE: usize = 65; // SEC1 未压缩 P-256 公钥
const SIGNATURE_SIZE: usize = 64; // IEEE P1363
const PIN_SIZE: usize = 1 + SHA256_SIZE;
const RECORD_SIZE: usize = PIN_SIZE + APPROVAL.len();
const MAX_CLIENT: u64 = 256 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Client {
    // 未签名开发版只认可首次确认的完整文件，不给它跨版本信任。
    Exact([u8; SHA256_SIZE]),
    Publisher([u8; SHA256_SIZE]),
}

impl Client {
    fn pin(&self) -> [u8; PIN_SIZE] {
        let (kind, digest) = match self {
            Self::Exact(digest) => (1, digest),
            Self::Publisher(digest) => (2, digest),
        };
        let mut value = [0; PIN_SIZE];
        value[0] = kind;
        value[1..].copy_from_slice(digest);
        value
    }
}

// 发布包以 Windows CNG 签名，签名覆盖主程序全部内容、配套采集映像摘要、公钥及格式标识。
// 验证通过并不表示自动信任该发布方，仍须与首次授权时固定在受保护目录中的身份相同。
fn identify(app: &[u8], core: &[u8]) -> Result<Client> {
    let (signed, sig) = app.split_at(app.len().saturating_sub(SIGNATURE_SIZE));
    let Some(fields) = signed.strip_suffix(RELEASE) else {
        return Ok(Client::Exact(Sha256::digest(app).into()));
    };
    ensure!(fields.len() > KEY_SIZE + SHA256_SIZE, "发布签名不完整");
    let (body, key) = fields.split_at(fields.len() - KEY_SIZE);
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key)
        .verify(signed, sig)
        .map_err(|_| anyhow::anyhow!("墨流发布签名无效"))?;
    ensure!(
        body.ends_with(&Sha256::digest(core)),
        "采集程序与发布包不匹配"
    );
    Ok(Client::Publisher(Sha256::digest(key).into()))
}

fn read_client(path: &Path) -> Result<Vec<u8>> {
    // 只读取本地进程映像。限制长度，校验期间拒绝共享写入或替换。
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let len = file.metadata()?.len();
    ensure!((1..=MAX_CLIENT).contains(&len), "主程序大小无效");
    let mut data = Vec::with_capacity(len as usize);
    file.read_to_end(&mut data)?;
    ensure!(data.len() as u64 == len, "主程序读取失败");
    Ok(data)
}

fn installed(core: &[u8], client: Client) -> Vec<u8> {
    // 信任记录和采集程序放在同一个文件中原子替换，避免中途失败时留下错配的授权。
    let mut image = Vec::with_capacity(core.len() + RECORD_SIZE);
    image.extend_from_slice(core);
    image.extend_from_slice(&client.pin());
    image.extend_from_slice(APPROVAL);
    image
}

pub fn expected_image(core: &[u8], app: &Path) -> Result<Vec<u8>> {
    Ok(installed(core, identify(&read_client(app)?, core)?))
}

fn verify(protected: &[u8], app: &[u8]) -> Result<()> {
    ensure!(
        protected.len() > RECORD_SIZE && protected.ends_with(APPROVAL),
        "未找到采集授权"
    );
    let (core, record) = protected.split_at(protected.len() - RECORD_SIZE);
    ensure!(
        record[..PIN_SIZE] == identify(app, core)?.pin(),
        "主程序未获授权"
    );
    Ok(())
}

pub fn verify_pair(protected: &Path, app: &Path) -> Result<()> {
    verify(&fs::read(protected)?, &read_client(app)?)
}

pub fn package_info(core: &[u8]) -> Result<String> {
    let client = identify(&read_client(&std::env::current_exe()?)?, core)?;
    let signed = matches!(client, Client::Publisher(_));
    Ok(format!(
        "core={:x} installed={:x} signed={signed}",
        Sha256::digest(core),
        Sha256::digest(installed(core, client))
    ))
}
