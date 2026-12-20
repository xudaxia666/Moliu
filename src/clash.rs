use crate::model::{Bytes, Flow, Route, process_name};
use anyhow::{Result, anyhow, bail, ensure};
use chrono::DateTime;
use named_pipe::PipeClient;
use serde::{Deserialize, de::DeserializeOwned};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use windows_sys::Win32::{
    Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT},
    System::Pipes::GetNamedPipeServerProcessId,
};

pub fn verge_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default())
        .join("io.github.clash-verge-rev.clash-verge-rev")
}

fn proxy_port(config: &str) -> Option<u16> {
    // 只读顶层混合端口或 HTTP 端口，不能把节点端口、SOCKS 端口或控制器当作 HTTP 代理。
    ["mixed-port:", "port:"].into_iter().find_map(|key| {
        let raw = config.lines().find_map(|line| line.strip_prefix(key))?;
        let value = serde_yaml_ng::from_str::<String>(raw.trim()).ok()?;
        value.parse::<u16>().ok().filter(|&port| port != 0)
    })
}

pub fn subscription_proxy_port() -> Option<u16> {
    // 每次请求重新核对运行端口归属，避免内核退出后把订阅请求发给占用旧端口的其他程序。
    let config = fs::read_to_string(verge_dir().join("clash-verge.yaml")).ok()?;
    let port = proxy_port(&config)?;
    let pid = crate::owners::Owners::loopback_listener(port)?;
    is_mihomo_process(pid).then_some(port)
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
struct Config {
    external_controller_pipe: Option<String>,
    external_controller: Option<String>,
    secret: Option<String>,
    tun: Option<Tun>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Tun {
    enable: bool,
    device: String,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Snapshot {
    upload_total: u64,
    download_total: u64,
    connections: Option<Vec<Connection>>,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Connection {
    id: String,
    metadata: Meta,
    upload: u64,
    download: u64,
    chains: Vec<String>,
    rule: String,
    rule_payload: String,
    start: String,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Meta {
    host: String,
    sniff_host: String,
    process: String,
    process_path: String,
    network: String,
    #[serde(rename = "sourceIP")]
    source_ip: String,
    #[serde(rename = "destinationIP")]
    destination_ip: String,
    destination_port: serde_json::Value,
    source_port: serde_json::Value,
}
#[derive(Deserialize)]
struct Proxies {
    proxies: HashMap<String, Proxy>,
}
#[derive(Deserialize)]
struct Proxy {
    r#type: String,
}
fn port(p: &serde_json::Value) -> String {
    match p {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

const MAX: usize = 32 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_millis(1200);
fn decode<R: Read>(stream: R) -> Result<Vec<u8>> {
    let mut reader = BufReader::new(stream.take((MAX + 65536) as u64));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    match line.split_whitespace().nth(1) {
        Some("200") => (),
        Some("401" | "403") => bail!("Clash 授权失败"),
        _ => bail!("Clash 接口不可用"),
    }
    let (mut length, mut chunked) = (None, false);
    loop {
        line.clear();
        ensure!(reader.read_line(&mut line)? > 0, "Clash 响应中断");
        if line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                length = Some(v.trim().parse::<usize>()?);
            }
            if k.eq_ignore_ascii_case("transfer-encoding") {
                chunked = v.trim().eq_ignore_ascii_case("chunked");
            }
        }
    }
    let mut data = vec![];
    if chunked {
        loop {
            line.clear();
            reader.read_line(&mut line)?;
            let n = usize::from_str_radix(line.trim().split(';').next().unwrap_or(""), 16)?;
            if n == 0 {
                break;
            }
            ensure!(n <= MAX - data.len(), "连接列表过大");
            let old = data.len();
            data.resize(old + n, 0);
            reader.read_exact(&mut data[old..])?;
            let mut end = [0; 2];
            reader.read_exact(&mut end)?;
            ensure!(&end == b"\r\n", "响应格式不正确");
        }
    } else if let Some(n) = length {
        ensure!(n <= MAX, "连接列表过大");
        data.resize(n, 0);
        reader.read_exact(&mut data)?;
    } else {
        reader.read_to_end(&mut data)?;
        ensure!(data.len() <= MAX, "连接列表过大");
    }
    Ok(data)
}
fn request<S: Read + Write>(mut stream: S, path: &str, token: &str) -> Result<Vec<u8>> {
    ensure!(!token.contains(['\r', '\n']), "控制器密钥格式异常");
    let auth = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    write!(
        stream,
        "GET /{path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n"
    )?;
    stream.flush()?;
    decode(stream)
}
fn verified_pipe(name: &str) -> bool {
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
        .open(name)
    else {
        return false;
    };
    let mut pid = 0;
    if unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut pid) } == 0 {
        return false;
    }
    is_mihomo_process(pid)
}
fn is_mihomo_process(pid: u32) -> bool {
    let path = crate::etw::proc_path(pid);
    let exe = if path.is_empty() {
        crate::etw::process_list().remove(&pid).unwrap_or_default()
    } else {
        path.rsplit('\\').next().unwrap_or("").to_owned()
    }
    .to_ascii_lowercase();
    matches!(
        exe.as_str(),
        "verge-mihomo.exe" | "verge-mihomo-alpha.exe" | "mihomo.exe"
    )
}
fn discover_pipe() -> Option<String> {
    // 部分 Verge 运行模式会覆盖 YAML 中的 sidecar 管道，候选必须属于实际内核。
    let mut candidates = fs::read_dir(r"\\.\pipe\")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("verge-mihomo-"))
        .map(|n| format!(r"\\.\pipe\{n}"))
        .filter(|n| verified_pipe(n));
    let chosen = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    Some(chosen)
}
impl Config {
    fn load(dir: &Path) -> Result<Self> {
        let text = fs::read_to_string(dir.join("clash-verge.yaml"))
            .map_err(|_| anyhow!("未找到 Clash Verge 运行配置"))?;
        // 仅解析控制器与虚拟网卡字段，避免记录代理节点、凭证或完整配置。
        let mut src = String::new();
        let mut inside_tun = false;
        for s in text.lines() {
            if !s.starts_with([' ', '\t']) && !s.is_empty() && !s.starts_with('#') {
                inside_tun = s.starts_with("tun:");
                if !inside_tun
                    && !s.starts_with("external-controller:")
                    && !s.starts_with("external-controller-pipe:")
                    && !s.starts_with("secret:")
                {
                    continue;
                }
            } else if !inside_tun {
                continue;
            }
            src.push_str(s);
            src.push('\n');
        }
        let mut cfg: Config =
            serde_yaml_ng::from_str(&src).map_err(|_| anyhow!("运行配置暂不可读"))?;
        if !cfg
            .external_controller_pipe
            .as_ref()
            .is_some_and(|p| p.starts_with(r"\\.\pipe\") && verified_pipe(p))
        {
            cfg.external_controller_pipe = discover_pipe();
        }
        Ok(cfg)
    }
    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        // Verge 默认只开 Windows 本地管道。此入口无需凭证，不把密钥拼进 URL。
        let raw = if let Some(name) = self
            .external_controller_pipe
            .as_ref()
            .filter(|s| !s.is_empty())
        {
            ensure!(
                name.strip_prefix(r"\\.\pipe\")
                    .is_some_and(|n| !n.contains(['\\', '/', '\0'])),
                "控制管道格式不正确"
            );
            let mut client =
                PipeClient::connect_ms(name, 500).map_err(|_| anyhow!("未连接到 Clash 管道"))?;
            client.set_read_timeout(Some(TIMEOUT));
            client.set_write_timeout(Some(TIMEOUT));
            request(client, path, "")?
        } else {
            let addr: SocketAddr = self
                .external_controller
                .as_deref()
                .unwrap_or("")
                .parse()
                .map_err(|_| anyhow!("本机控制器未开启"))?;
            ensure!(addr.ip().is_loopback(), "仅允许本机控制器");
            let stream = TcpStream::connect_timeout(&addr, TIMEOUT)
                .map_err(|_| anyhow!("未连接到本机控制器"))?;
            stream.set_read_timeout(Some(TIMEOUT))?;
            stream.set_write_timeout(Some(TIMEOUT))?;
            request(stream, path, self.secret.as_deref().unwrap_or(""))?
        };
        serde_json::from_slice(&raw).map_err(|_| anyhow!("Clash 返回格式不兼容"))
    }
}
#[derive(Default)]
pub struct Monitor {
    owners: HashMap<String, (String, String)>,
    config: Option<Config>,
    modified: Option<SystemTime>,
    tracker: Tracker,
    proxies: HashMap<String, String>,
    refresh: i64,
}
#[derive(Default)]
struct Tracker {
    previous: HashMap<String, Bytes>,
    total: Option<Bytes>,
    last: i64,
}
pub type LocalKey = (String, u16, String);
#[derive(Default)]
pub struct Frame {
    pub flows: Vec<Flow>,
    pub sources: HashSet<LocalKey>,
    pub connections: usize,
}
impl Monitor {
    pub fn sample(&mut self, dir: &Path, t: i64) -> Result<Frame> {
        let modified = fs::metadata(dir.join("clash-verge.yaml"))
            .and_then(|x| x.modified())
            .ok();
        if self.config.is_none() || modified != self.modified {
            self.config = None;
            self.config = Some(Config::load(dir)?);
            self.modified = modified;
            self.refresh = 0;
            self.proxies.clear();
        }
        let c = self.config.as_ref().unwrap();
        let mut snapshot: Snapshot = match c.get("connections") {
            Ok(v) => v,
            Err(e) => {
                self.tracker = Tracker::default();
                self.refresh = 0;
                self.config = None;
                return Err(e);
            }
        };
        if t >= self.refresh {
            if let Ok(list) = c.get::<Proxies>("proxies") {
                self.proxies = list
                    .proxies
                    .into_iter()
                    .map(|(n, p)| (n, p.r#type.to_lowercase()))
                    .collect();
                self.refresh = t + 60;
            } else {
                self.refresh = t + 10;
            }
        }
        let mut cached = HashMap::new();
        let mut lookup = None;
        for conn in snapshot.connections.iter_mut().flatten() {
            let m = &mut conn.metadata;
            if !m.process.is_empty() || !m.process_path.is_empty() {
                continue;
            }
            let Ok(source) = port(&m.source_port).parse() else {
                continue;
            };
            // 优先保留内核提供的归属，补全结果仅对当前连接 ID 生效，不能跨连接沿用端口。
            let owner = self.owners.remove(&conn.id).or_else(|| {
                lookup
                    .get_or_insert_with(crate::owners::Owners::snapshot)
                    .resolve(&m.source_ip, source, &m.network)
            });
            if let Some((app, path)) = owner {
                m.process = app.clone();
                m.process_path = path.clone();
                cached.insert(conn.id.clone(), (app, path));
            }
        }
        self.owners = cached;
        Ok(self.tracker.observe(snapshot, t, &self.proxies))
    }
    pub fn tun(&self) -> Option<&str> {
        self.config
            .as_ref()?
            .tun
            .as_ref()
            .filter(|t| t.enable)
            .map(|t| t.device.as_str())
    }
    pub fn transport(&self) -> &str {
        if self
            .config
            .as_ref()
            .and_then(|c| c.external_controller_pipe.as_ref())
            .is_some_and(|p| !p.is_empty())
        {
            "Windows 本地管道"
        } else {
            "本机控制器"
        }
    }
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}
fn route(chains: &[String], proxies: &HashMap<String, String>) -> Route {
    // Mihomo 按实际出口、策略组的顺序构建 chains，不能用规则或组名猜路线。
    let Some(leaf) = chains.first() else {
        return Route::Unknown;
    };
    match proxies.get(leaf).map(String::as_str).unwrap_or("") {
        "direct" | "compatible" => Route::Direct,
        "reject" | "rejectdrop" | "pass" | "selector" | "urltest" | "fallback" | "loadbalance"
        | "dns" => Route::Unknown,
        "" => match leaf.as_str() {
            "DIRECT" | "COMPATIBLE" => Route::Direct,
            _ => Route::Unknown,
        },
        _ => Route::Proxy,
    }
}
impl Tracker {
    fn observe(&mut self, s: Snapshot, t: i64, proxies: &HashMap<String, String>) -> Frame {
        let mut out = Frame::default();
        let totals = Bytes {
            up: s.upload_total,
            down: s.download_total,
        };
        // 首帧、内核重启或长时间断采只建基线，历史字节不能计入当前时段。
        let valid = self
            .total
            .is_some_and(|p| totals.up >= p.up && totals.down >= p.down)
            && (0..=8).contains(&(t - self.last));
        let mut left = if valid {
            totals - self.total.unwrap()
        } else {
            Bytes::default()
        };
        let mut next = HashMap::new();
        for c in s.connections.unwrap_or_default() {
            let m = c.metadata;
            let net = m.network.to_ascii_uppercase();
            if let Ok(p) = port(&m.source_port).parse::<u16>() {
                out.sources.insert((m.source_ip, p, net.clone()));
            }
            out.connections += 1;
            let current = Bytes {
                up: c.upload,
                down: c.download,
            };
            let start = DateTime::parse_from_rfc3339(&c.start)
                .map(|d| d.timestamp())
                .unwrap_or(t);
            let delta = if valid {
                match self.previous.get(&c.id) {
                    Some(prev) => current - *prev,
                    None if start >= self.last => current,
                    _ => Bytes::default(),
                }
            } else {
                Bytes::default()
            };
            next.insert(c.id.clone(), current);
            // 连接与总计非原子读取，按方向限制可归属字节，防止双计。
            let bytes = Bytes {
                up: delta.up.min(left.up),
                down: delta.down.min(left.down),
            };
            left = left - bytes;
            let host = [m.host, m.sniff_host, m.destination_ip.clone()]
                .into_iter()
                .find(|x| !x.is_empty())
                .unwrap_or_else(|| "未知地址".into());
            let route = route(&c.chains, proxies);
            let node = c.chains.first().cloned().unwrap_or_else(|| "待确认".into());
            let app = process_name(if m.process.is_empty() {
                &m.process_path
            } else {
                &m.process
            });
            let rule = if c.rule_payload.is_empty() {
                c.rule
            } else {
                format!("{},{}", c.rule, c.rule_payload)
            };
            out.flows.push(Flow {
                id: c.id,
                route,
                app,
                path: m.process_path,
                host,
                ip: m.destination_ip,
                port: port(&m.destination_port),
                protocol: net,
                node,
                chain: c.chains.into_iter().rev().collect::<Vec<_>>().join("  →  "),
                rule,
                bytes,
                start,
                last: t,
            });
        }
        if left.total() > 0 {
            out.flows.push(Flow {
                id: "clash:residual".into(),
                route: Route::Unknown,
                app: "未归属流量".into(),
                host: "Clash 采样差额".into(),
                node: "待确认".into(),
                rule: "短连接或采样间隔内已结束，无法确认出口".into(),
                bytes: left,
                start: t,
                last: t,
                ..Default::default()
            });
        }
        self.total = Some(totals);
        self.previous = next;
        self.last = t;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sum;
    #[test]
    fn subscription_port_only_uses_http_capable_inbounds() {
        assert_eq!(
            proxy_port("port: 3128\nmixed-port: 8890 # active"),
            Some(8890)
        );
        assert_eq!(proxy_port("mixed-port: 0\nport: '8008'"), Some(8008));
        assert_eq!(
            proxy_port("mixed-port: 65536\nsocks-port: 7891\n  port: 443"),
            None
        );
        assert_eq!(proxy_port("external-controller: 127.0.0.1:9090"), None);
    }
    fn snap(total: u64, n: u64) -> Snapshot {
        serde_json::from_value(serde_json::json!({"downloadTotal":total,"connections":[
            {"id":"a","chains":["Tokyo","自动选择"],"download":n,"metadata":{"host":"example.org","destinationPort":"443","network":"tcp"}},
            {"id":"b","chains":["自定义直连","PROXY"],"download":n}
        ]})).unwrap()
    }
    #[test]
    fn separates_actual_routes_and_resets() {
        let mut s = Tracker::default();
        let p = HashMap::from([
            ("Tokyo".into(), "shadowsocks".into()),
            ("自定义直连".into(), "direct".into()),
        ]);
        assert_eq!(
            sum(&s.observe(snap(1000, 300), 9, &p).flows),
            crate::model::Totals::default()
        );
        let v = sum(&s.observe(snap(1100, 330), 10, &p).flows);
        assert_eq!(v.map(|x| x.down), [30, 30, 0, 40]);
        assert_eq!(
            sum(&s.observe(snap(10, 5), 11, &p).flows),
            crate::model::Totals::default()
        );
        assert_eq!(
            sum(&s.observe(snap(100, 40), 99, &p).flows),
            crate::model::Totals::default()
        );
        assert_eq!(
            route(&["unknown".into(), "DIRECT".into()], &p),
            Route::Unknown
        );
        assert_eq!(
            route(&["DIRECT".into(), "代理组".into()], &p),
            Route::Direct
        );
    }
    #[test]
    fn chunked_decode() {
        assert_eq!(decode(&b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n1\r\n}\r\n0\r\n\r\n"[..]).unwrap(),b"{}");
        assert!(decode(&b"HTTP/1.1 401 Unauthorized\r\n\r\n"[..]).is_err());
    }
}
