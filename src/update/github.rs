//! 只查询墨流的公开正式版。远端内容用于展示和定位，不决定可执行文件的信任身份。
use super::VERSION;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use std::{
    io::Read,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use url::Url;

const LATEST: &str = "https://api.github.com/repos/xudaxia666/Moliu/releases/latest";
pub(super) const REPO: &str = env!("CARGO_PKG_REPOSITORY");
pub(super) const MAX_PACKAGE: u64 = 256 << 20;

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    state: String,
    digest: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    body: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Clone, Debug)]
pub(super) struct Update {
    pub version: String,
    pub size: u64,
    pub notes: String,
    pub digest: Option<String>,
}

fn version(s: &str) -> Result<[u32; 3]> {
    let mut parts = s.split('.');
    let mut fields = [0; 3];
    for n in &mut fields {
        let part = parts.next().context("版本号不完整")?;
        *n = part.parse().context("版本号格式无效")?;
        ensure!(n.to_string() == part, "版本号格式无效");
    }
    ensure!(parts.next().is_none(), "仅支持三段正式版本号");
    Ok(fields)
}

fn summary(body: &str) -> String {
    let lines = body
        .lines()
        .map(str::trim)
        .filter(|s| {
            !s.is_empty() && !s.starts_with(['#', '[', '|', '!', '<']) && !s.contains("://")
        })
        .take(3)
        .map(|s| s.trim_start_matches("- ").replace("**", ""))
        .collect::<Vec<_>>();
    let text: String = lines
        .join("  ")
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(300)
        .collect();
    if text.is_empty() {
        "可在 GitHub 查看完整的版本说明。".into()
    } else {
        text
    }
}

fn parse(bytes: &[u8], current: &str) -> Result<Option<Update>> {
    let release: Release = serde_json::from_slice(bytes).context("GitHub 版本信息不完整")?;
    ensure!(!release.draft && !release.prerelease, "未获取到正式版本");
    let next = release.tag_name.strip_prefix('v').context("发行标签无效")?;
    if version(next)? <= version(current)? {
        return Ok(None);
    }
    let mut files = release
        .assets
        .into_iter()
        .filter(|asset| asset.name == "Moliu.exe");
    let file = files.next().context("新版程序尚未上传，请稍后重试")?;
    ensure!(
        files.next().is_none()
            && file.state == "uploaded"
            && (1..=MAX_PACKAGE).contains(&file.size),
        "发行文件状态或大小异常"
    );
    Ok(Some(Update {
        version: next.into(),
        size: file.size,
        notes: summary(release.body.as_deref().unwrap_or_default()),
        digest: file.digest,
    }))
}

fn asset_redirect(location: &str) -> Result<String> {
    let url = Url::parse(location).context("下载地址无效")?;
    ensure!(
        url.scheme() == "https"
            && url.port_or_known_default() == Some(443)
            && matches!(
                url.host_str(),
                Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
            )
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "已阻止非 GitHub 发行地址"
    );
    Ok(url.into())
}

fn get(
    mut address: String,
    limit: u64,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<Vec<u8>> {
    let metadata = address == LATEST;
    let agent = ureq::AgentBuilder::new()
        .user_agent(concat!("Moliu/", env!("CARGO_PKG_VERSION")))
        .try_proxy_from_env(true)
        .https_only(true)
        .redirects(0)
        .timeout_connect(Duration::from_secs(12))
        .timeout(Duration::from_secs(if metadata { 20 } else { 180 }))
        .build();
    let check = || {
        ensure!(!cancel.load(Ordering::Acquire), "已取消");
        Ok::<_, anyhow::Error>(())
    };
    for _ in 0..=3 {
        check()?;
        // CDN 地址可能带有临时签名。错误只展示状态码，不输出 URL 或响应正文。
        let response = agent.get(&address).call().map_err(|e| match e {
            ureq::Error::Status(403 | 429, _) => anyhow!("GitHub 已限制请求，请稍后重试"),
            ureq::Error::Status(status, _) => anyhow!("GitHub 请求失败（HTTP {status}）"),
            _ => anyhow!("无法连接 GitHub，请检查网络后重试"),
        })?;
        match response.status() {
            301 | 302 | 303 | 307 | 308 if !metadata => {
                address = asset_redirect(response.header("Location").context("下载地址缺失")?)?;
                continue;
            }
            200 => {}
            status => bail!("GitHub 响应异常（HTTP {status}）"),
        }
        let mut stream = response.into_reader();
        let mut bytes = Vec::with_capacity(limit as usize);
        let mut buf = [0; 64 * 1024];
        loop {
            check()?;
            let n = stream.read(&mut buf).context("网络中断，请重试")?;
            if n == 0 {
                check()?;
                return Ok(bytes);
            }
            ensure!((bytes.len() + n) as u64 <= limit, "响应超过预期大小");
            bytes.extend_from_slice(&buf[..n]);
            progress(bytes.len() as u64);
        }
    }
    bail!("GitHub 下载跳转次数过多")
}

pub(super) fn latest(cancel: &AtomicBool) -> Result<Option<Update>> {
    parse(&get(LATEST.into(), 512 << 10, cancel, |_| {})?, VERSION)
}

impl Update {
    pub fn download(&self, cancel: &AtomicBool, mut progress: impl FnMut(u8)) -> Result<Vec<u8>> {
        ensure!(
            version(&self.version)? > version(VERSION)? && (1..=MAX_PACKAGE).contains(&self.size),
            "无效的更新目标"
        );
        // 不信任元数据中的 browser_download_url。下载路径只来自固定仓库和已解析的正式标签。
        let url = format!("{REPO}/releases/download/v{}/Moliu.exe", self.version);
        let mut last = 0;
        let bytes = get(url, self.size, cancel, |received| {
            let percent = (received * 100 / self.size) as u8;
            if last != percent {
                last = percent;
                progress(percent);
            }
        })?;
        ensure!(bytes.len() as u64 == self.size, "下载未完成，请重试");
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selects_only_a_newer_complete_stable_exe() {
        let mut release = json!({"tag_name":"v0.10.0","draft":false,"prerelease":false,
            "body":"# 墨流\n- **新增** 更新提示\nhttps://example.com",
            "assets":[{"name":"Moliu.exe","size":4096,"state":"uploaded"}]});
        let read = |r: &serde_json::Value, v: &str| parse(&serde_json::to_vec(r).unwrap(), v);
        let u = read(&release, "0.9.9").unwrap().unwrap();
        assert_eq!(u.notes, "新增 更新提示");
        assert_eq!(u.size, 4096);
        for flag in ["draft", "prerelease"] {
            release[flag] = json!(true);
            assert!(read(&release, "0.9.9").is_err());
            release[flag] = json!(false);
        }
        let asset = release["assets"][0].clone();
        release["assets"] = json!([asset, asset]);
        assert!(read(&release, "0.9.9").is_err());
        release["assets"] = json!([asset]);
        for (field, value) in [
            ("size", json!(0)),
            ("size", json!(MAX_PACKAGE + 1)),
            ("state", json!("open")),
            ("name", json!("other.exe")),
        ] {
            release["assets"][0][field] = value;
            assert!(read(&release, "0.9.9").is_err());
            release["assets"][0] = asset.clone();
        }
        release["assets"] = json!([]);
        assert!(read(&release, "0.9.9").is_err());
        assert!(read(&release, "0.10.0").unwrap().is_none());
        assert!(read(&release, "1.0.0").unwrap().is_none());
    }

    #[test]
    fn rejects_untrusted_versions_and_redirects() {
        for s in [
            "1.2.3-beta",
            "2.0",
            "2.0.4.5",
            "2.0.4/other",
            "2.00.4",
            "2.0.+4",
            "v1.2.3",
        ] {
            assert!(version(s).is_err(), "{s}");
        }
        assert!(asset_redirect("https://release-assets.githubusercontent.com/a?x=1").is_ok());
        for url in [
            "https://objects.githubusercontent.com.evil.test/a",
            "https://github.com/a",
            "https://user@objects.githubusercontent.com/a",
            "https://objects.githubusercontent.com:444/a",
            "http://objects.githubusercontent.com/a",
        ] {
            assert!(asset_redirect(url).is_err(), "{url}");
        }
    }

    #[test]
    #[ignore = "仅读取 GitHub 的公开发行信息和小型校验文件"]
    fn live_github() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let release = parse(&get(LATEST.into(), 512 << 10, &cancel, |_| {})?, "0.0.0")?.unwrap();
        let url = format!(
            "{REPO}/releases/download/v{}/SHA256SUMS.txt",
            release.version
        );
        let sums = String::from_utf8(get(url, 4096, &cancel, |_| {})?)?;
        let digest = release.digest.unwrap();
        assert!(
            sums.lines()
                .any(|line| format!("sha256:{line}") == format!("{digest}  Moliu.exe"))
        );
        println!("GitHub v{} · 已核对公开摘要", release.version);
        Ok(())
    }
}
