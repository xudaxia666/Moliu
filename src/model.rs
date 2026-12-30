use chrono::{Local, TimeZone};
use std::ops::{AddAssign, Sub};

/// 编码同时用于本地历史和界面筛选，0 留给“全部”。未知流量不能当作绕行。
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[repr(i32)]
pub enum Route {
    Proxy = 1,
    Direct = 2,
    Outside = 3,
    #[default]
    Unknown = 4,
}
impl Route {
    pub fn from_code(n: i32) -> Self {
        match n {
            1 => Self::Proxy,
            2 => Self::Direct,
            3 => Self::Outside,
            _ => Self::Unknown,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Proxy => "代理",
            Self::Direct => "Clash 直连",
            Self::Outside => "未经过 Clash",
            Self::Unknown => "待确认",
        }
    }
    pub fn index(self) -> usize {
        self as usize - 1
    }
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Bytes {
    pub up: u64,
    pub down: u64,
}
impl Bytes {
    pub fn total(self) -> u64 {
        self.up.saturating_add(self.down)
    }
    pub fn rate(self, secs: f64) -> Self {
        Self {
            up: (self.up as f64 / secs) as u64,
            down: (self.down as f64 / secs) as u64,
        }
    }
}
impl AddAssign for Bytes {
    fn add_assign(&mut self, rhs: Self) {
        self.up = self.up.saturating_add(rhs.up);
        self.down = self.down.saturating_add(rhs.down);
    }
}
impl Sub for Bytes {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Self {
            up: self.up.saturating_sub(other.up),
            down: self.down.saturating_sub(other.down),
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Flow {
    pub id: String,
    pub route: Route,
    pub app: String,
    pub path: String,
    pub host: String,
    pub ip: String,
    pub port: String,
    pub protocol: String,
    pub node: String,
    pub chain: String,
    pub rule: String,
    pub bytes: Bytes,
    pub start: i64,
    pub last: i64,
}
impl Flow {
    pub fn dimension(&self, group: i32) -> &str {
        match group {
            1 => &self.host,
            2 => &self.node,
            _ => &self.app,
        }
    }
}
pub type Totals = [Bytes; 4];
pub fn sum(flows: &[Flow]) -> Totals {
    let mut totals = Totals::default();
    for f in flows {
        totals[f.route.index()] += f.bytes;
    }
    totals
}
pub fn bytes(n: u64) -> String {
    let mut x = n as f64;
    let mut unit = 0;
    while x >= 1024.0 && unit < 5 {
        x /= 1024.0;
        unit += 1;
    }
    let v = if x >= 100.0 || unit == 0 {
        format!("{x:.0}")
    } else if x >= 10.0 {
        format!("{x:.1}")
    } else {
        format!("{x:.2}")
    };
    format!("{} {}", v, ["B", "KB", "MB", "GB", "TB", "PB"][unit])
}
pub fn speed(b: u64) -> String {
    format!("{}/s", bytes(b))
}
pub fn datetime(ts: i64, format: &str) -> String {
    if ts <= 0 {
        return "未提供".into();
    }
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|d| d.format(format).to_string())
        .unwrap_or_else(|| "未提供".into())
}
pub fn now() -> i64 {
    Local::now().timestamp()
}
pub fn process_name(path: &str) -> String {
    let s = path.rsplit(['\\', '/']).next().unwrap_or("").trim();
    if s.is_empty() {
        return "未识别进程".into();
    }
    match s.to_ascii_lowercase().as_str() {
        "chrome.exe" => "Google Chrome".into(),
        "msedge.exe" => "Microsoft Edge".into(),
        "code.exe" => "Visual Studio Code".into(),
        "weixin.exe" | "wechat.exe" => "微信".into(),
        _ => s.strip_suffix(".exe").unwrap_or(s).to_string(),
    }
}
