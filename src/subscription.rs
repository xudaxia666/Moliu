use crate::model::{bytes, datetime, now};
use anyhow::{Result, anyhow, ensure};
#[cfg(test)]
use rusqlite::params;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::Path,
    sync::mpsc,
    time::Duration,
};
use url::Url;

#[derive(Deserialize, Serialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
struct Quota {
    upload: Option<u64>,
    download: Option<u64>,
    total: Option<u64>,
    expire: Option<i64>,
}
impl Quota {
    fn used(&self) -> Option<u64> {
        self.download?.checked_add(self.upload?)
    }
    fn size(&self) -> Option<u64> {
        self.total.filter(|x| *x > 0)
    }
    fn parse(header: &str) -> Option<Self> {
        let mut q = Self::default();
        for part in header.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                let v = v.trim();
                match k.trim().to_ascii_lowercase().as_str() {
                    "upload" => q.upload = Some(v.parse().ok()?),
                    "download" => q.download = Some(v.parse().ok()?),
                    "total" => q.total = Some(v.parse().ok()?),
                    "expire" => q.expire = Some(v.parse().ok()?),
                    _ => (),
                }
            }
        }
        q.used()?;
        Some(q)
    }
}
#[derive(Deserialize, Default)]
struct Profiles {
    current: Option<String>,
    #[serde(default)]
    items: Vec<Profile>,
}
#[derive(Deserialize)]
struct Profile {
    uid: Option<String>,
    name: Option<String>,
    url: Option<String>,
    extra: Option<Quota>,
    updated: Option<i64>,
}
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
struct Balance {
    quota: Quota,
    at: i64,
    metered: u64,
    since: i64,
    remote: bool,
}
#[derive(Default, Clone)]
pub struct Card {
    pub id: String,
    pub name: String,
    pub active: bool,
    pub domain: String,
    pub confirmed: String,
    pub remains: String,
    pub expiration: String,
    pub checked: String,
    pub fraction: f32,
    pub remaining_ratio: Option<f32>,
    pub note: String,
    pub busy: bool,
    pub can_check: bool,
    pub progress: String,
    pub expired: bool,
}
struct Plan {
    id: String,
    name: String,
    url: Url,
    active: bool,
    value: Balance,
    note: String,
}
struct Reply {
    id: String,
    started: i64,
    metered: u64,
    data: Result<Quota, &'static str>,
}
pub struct Subscriptions {
    plans: Vec<Plan>,
    // 交给写入队列的最后快照也可能还在增量日志中。配置短暂消失再恢复时不能读回旧余量。
    staged: HashMap<String, Balance>,
    pending: Option<String>,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
    pub error: String,
    pub next_auto: i64,
}
impl Default for Subscriptions {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            plans: vec![],
            staged: HashMap::new(),
            pending: None,
            tx,
            rx,
            error: String::new(),
            next_auto: now() + 60,
        }
    }
}

fn failed_check() -> &'static str {
    "服务商未提供完整用量响应头，已保留原数据"
}
fn fetch(url: &Url) -> Result<Quota, &'static str> {
    // 只向订阅本身发送 HEAD，不跟随重定向，不请求节点内容，也不调用 Verge 更新接口。
    if url.scheme() != "https" || url.password().is_some() || !url.username().is_empty() {
        return Err("仅支持 HTTPS 订阅");
    }
    // 手动与定时校准共用已验证的 Clash 出站，不可用时保留上次余额，不回退到直连。
    let port =
        crate::clash::subscription_proxy_port().ok_or("本机 Clash 代理不可用，已保留原数据")?;
    request_headers(url, port)
}
fn request_headers(url: &Url, port: u16) -> Result<Quota, &'static str> {
    let proxy = ureq::Proxy::new(format!("http://127.0.0.1:{port}"))
        .map_err(|_| "本机 Clash 代理配置无效")?;
    // 部分订阅只对兼容的客户端标识返回用量响应头，沿用实测通过的 Verge 标识。
    let agent = ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .proxy(proxy)
        .redirects(0)
        .timeout(Duration::from_secs(10))
        .user_agent("clash-verge/v2.6.0")
        .build();
    let res = agent.head(url.as_str()).call().map_err(|e| match e {
        ureq::Error::Status(405 | 501, _) => "服务商不支持 HEAD，已保留本机估算",
        ureq::Error::Status(_, _) => "服务商拒绝查询，稍后再试",
        _ => "查询失败，请检查网络或稍后重试",
    })?;
    if !(200..300).contains(&res.status()) {
        return Err("订阅发生重定向，已停止查询");
    }
    Quota::parse(
        res.header("subscription-userinfo")
            .ok_or_else(failed_check)?,
    )
    .ok_or_else(failed_check)
}
impl Subscriptions {
    pub fn reload(&mut self, dir: &Path, db: &Connection) {
        let result = fs::read(dir.join("profiles.yaml"))
            .ok()
            .and_then(|data| self.read(&data, db).ok());
        // 配置写入中的空窗不能把流量错误地记入上一个订阅。
        if result.is_none() {
            self.plans.clear();
            self.error = "暂时无法读取 Clash Verge 的订阅信息".into();
        }
    }
    fn read(&mut self, data: &[u8], db: &Connection) -> Result<()> {
        let profiles: Profiles =
            serde_yaml_ng::from_slice(data).map_err(|_| anyhow!("订阅格式不兼容"))?;
        let mut plans = vec![];
        for p in profiles.items {
            let (Some(uid), Some(raw)) = (p.uid, p.url) else {
                continue;
            };
            let Ok(url) = Url::parse(&raw) else {
                continue;
            };
            if !matches!(url.scheme(), "http" | "https") {
                continue;
            }
            // 主键仅存摘要，同一配置换地址后不继承旧套餐，避免泄露订阅凭证。
            let id = format!("{:x}", Sha256::digest(format!("{uid}\0{raw}").as_bytes()));
            let previous = self.plans.iter().find(|p| p.id == id);
            let mut v = if let Some(old) = previous {
                old.value.clone()
            } else if let Some(value) = self.staged.get(&id) {
                value.clone()
            } else {
                let saved: Option<String> = db
                    .query_row("select state from balances where id=?", [&id], |r| r.get(0))
                    .optional()?;
                let loaded: Option<Balance> =
                    saved.map(|json| serde_json::from_str(&json)).transpose()?;
                if let Some(value) = &loaded {
                    self.staged.insert(id.clone(), value.clone());
                }
                loaded.unwrap_or_default()
            };
            let updated = p.updated.unwrap_or_default();
            if let Some(q) = p.extra {
                // 重读同一份缓存绝不清空累计量。新快照覆盖旧基线时才重新起算。
                if (v.since == 0 || updated > v.at) && q.used().is_some() {
                    v = Balance {
                        quota: q,
                        at: updated,
                        since: now(),
                        ..Default::default()
                    };
                } else if v.since == 0 {
                    v.quota = q;
                    v.since = now();
                    v.at = updated;
                }
            }
            let name = p
                .name
                .filter(|n| {
                    !n.contains("://")
                        && !n.contains('?')
                        && !n.contains('/')
                        && !n.trim().is_empty()
                        && n.chars().count() <= 48
                })
                .unwrap_or_else(|| format!("订阅 {}", plans.len() + 1));
            let note = previous.map(|p| p.note.clone()).unwrap_or_default();
            plans.push(Plan {
                id,
                name,
                url,
                active: profiles.current.as_ref() == Some(&uid),
                value: v,
                note,
            });
        }
        plans.sort_by_key(|p| !p.active);
        self.error.clear();
        self.plans = plans;
        Ok(())
    }
    pub(crate) fn changes(&mut self) -> Result<BTreeMap<String, String>> {
        let mut changes = BTreeMap::new();
        for p in &self.plans {
            if self.staged.get(&p.id) != Some(&p.value) {
                changes.insert(p.id.clone(), serde_json::to_string(&p.value)?);
            }
        }
        for p in &self.plans {
            if changes.contains_key(&p.id) {
                self.staged.insert(p.id.clone(), p.value.clone());
            }
        }
        Ok(changes)
    }
    #[cfg(test)]
    pub fn store(&self, db: &Connection) -> Result<()> {
        for p in &self.plans {
            db.execute("insert into balances(id,state) values(?,?) on conflict(id) do update set state=excluded.state where state!=excluded.state",params![&p.id,serde_json::to_string(&p.value)?])?;
        }
        Ok(())
    }
    pub fn current(&self) -> Option<&str> {
        self.plans.iter().find(|p| p.active).map(|p| p.id.as_str())
    }
    pub fn charge(&mut self, id: Option<&str>, n: u64) {
        // 仅计当前订阅、明确走代理的上下行增量，不将直连、旁路或采样差额扣入。
        if let Some(p) = self
            .plans
            .iter_mut()
            .find(|p| p.active && Some(p.id.as_str()) == id)
        {
            p.value.metered = p.value.metered.saturating_add(n);
        }
    }
    pub fn check(&mut self, id: &str) -> Result<()> {
        ensure!(self.pending.is_none(), "正在校准，请稍候");
        let p = self
            .plans
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| anyhow!("订阅已切换，请重试"))?;
        ensure!(p.url.scheme() == "https", "仅支持 HTTPS 订阅");
        self.pending = Some(p.id.clone());
        p.note.clear();
        let (tx, id, url, metered) = (
            self.tx.clone(),
            p.id.clone(),
            p.url.clone(),
            p.value.metered,
        );
        std::thread::spawn(move || {
            let started = now();
            let data = fetch(&url);
            let _ = tx.send(Reply {
                id,
                started,
                metered,
                data,
            });
        });
        Ok(())
    }
    pub fn poll(&mut self, auto: bool) {
        if let Ok(r) = self.rx.try_recv() {
            self.pending = None;
            if let Some(p) = self
                .plans
                .iter_mut()
                .find(|p| p.id == r.id && p.value.at <= r.started)
            {
                match r.data {
                    Ok(mut q) => {
                        if q.total.is_none() {
                            q.total = p.value.quota.total;
                        }
                        if q.expire.is_none() {
                            q.expire = p.value.quota.expire;
                        }
                        // 校准期间采到的增量仍保留，以发出查询时的累计值为边界。
                        p.value = Balance {
                            quota: q,
                            at: r.started,
                            since: r.started,
                            metered: p.value.metered.saturating_sub(r.metered),
                            remote: true,
                        };
                        p.note = "已从服务商校准，未更新节点".into();
                    }
                    Err(msg) => p.note = msg.into(),
                }
            }
            self.next_auto = now() + 900;
        }
        if auto && self.pending.is_none() && now() >= self.next_auto {
            self.next_auto = now() + 900;
            if let Some(id) = self.current().map(str::to_owned) {
                let _ = self.check(&id);
            }
        }
    }
    pub fn cards(&self) -> Vec<Card> {
        self.plans
            .iter()
            .map(|p| {
                let v = &p.value;
                let q = &v.quota;
                let used = q.used();
                let size = q.size();
                let estimated = used.map(|n| n.saturating_add(v.metered));
                let display = |n: Option<u64>| n.map(bytes).unwrap_or_else(|| "未提供".into());
                let remaining = size.zip(estimated).map(|(s, u)| s.saturating_sub(u));
                let expire = q.expire.unwrap_or_default();
                let domain = p.url.host_str().unwrap_or("已隐藏");
                Card {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    active: p.active,
                    domain: format!("{}://{domain}/••••", p.url.scheme()),
                    confirmed: format!("服务商已用 {}  /  总量 {}", display(used), display(size)),
                    // 套餐通常数百 GB，保留到约 1 MB，避免新扣用量被整数舍入掩盖。
                    remains: match remaining {
                        Some(n) if n >= 1073741824 => format!("{:.3} GB", n as f64 / 1073741824.0),
                        _ => display(remaining),
                    },
                    fraction: estimated
                        .zip(size)
                        .map(|(u, n)| (u as f32 / n as f32).min(1.))
                        .unwrap_or_default(),
                    // 额度或已用量缺失时不画余量，避免把缺失值解释为满额。
                    remaining_ratio: remaining
                        .zip(size)
                        .map(|(n, total)| n as f32 / total as f32),
                    expiration: datetime(expire, "%Y-%m-%d %H:%M"),
                    expired: expire > 0 && expire <= now(),
                    checked: format!(
                        "{} · {}",
                        if v.remote {
                            "独立校准"
                        } else {
                            "Verge 缓存"
                        },
                        datetime(v.at, "%Y-%m-%d %H:%M")
                    ),
                    progress: format!(
                        "自 {} 起记录代理用量 {}",
                        datetime(v.since, "%m-%d %H:%M"),
                        bytes(v.metered)
                    ),
                    note: p.note.clone(),
                    busy: self.pending.as_ref() == Some(&p.id),
                    can_check: p.url.scheme() == "https" && self.pending.is_none(),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> (Subscriptions, Connection) {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("create table balances(id text primary key,state text)")
            .unwrap();
        (Subscriptions::default(), db)
    }
    const SAMPLE:&[u8]=b"current: a\nitems:\n- uid: a\n  name: Alpha\n  url: https://demo.example/path?token=private\n  updated: 101\n  extra: {upload: 20, download: 50, total: 200, expire: 0}\n- uid: b\n  url: https://beta.example/data\n";
    #[test]
    fn keeps_estimate_through_reopen_and_switch() {
        let (mut s, db) = setup();
        s.read(SAMPLE, &db).unwrap();
        let id = s.current().unwrap().to_owned();
        s.charge(Some(&id), 40);
        s.store(&db).unwrap();
        let mut t = Subscriptions::default();
        t.read(SAMPLE, &db).unwrap();
        assert_eq!(t.cards()[0].remains, "90 B");
        assert!(!t.cards()[0].domain.contains("private"));
        assert_eq!(t.cards()[0].expiration, "未提供");
        assert_eq!(t.cards()[1].remains, "未提供");
        t.read(
            String::from_utf8_lossy(SAMPLE)
                .replace("current: a", "current: b")
                .as_bytes(),
            &db,
        )
        .unwrap();
        t.charge(Some(&id), 30);
        assert_eq!(t.cards()[1].remains, "90 B");
        assert_eq!(t.plans[0].value.metered, 0);
    }
    #[test]
    fn calibration_replaces_only_its_baseline_inside_an_uncommitted_batch() {
        let mut store = crate::data::Store::open(true).unwrap();
        let mut s = Subscriptions::default();
        s.read(SAMPLE, &store.db).unwrap();
        let id = s.current().unwrap().to_owned();
        let row = crate::model::Flow {
            id: "synthetic".into(),
            route: crate::model::Route::Proxy,
            bytes: crate::model::Bytes { up: 5, down: 5 },
            ..Default::default()
        };
        let t = now();
        for i in 0..2 {
            s.charge(Some(&id), 10);
            store
                .sample(t + i, std::slice::from_ref(&row), &mut s)
                .unwrap();
        }
        // 首帧后发出请求，第二帧后收到响应。校准只覆盖请求发出前的 10 字节。
        s.tx.send(Reply {
            id: id.clone(),
            started: t,
            metered: 10,
            data: Ok(Quota::parse("upload=15;download=25;total=200;").unwrap()),
        })
        .unwrap();
        s.poll(false);
        store.sample(t + 2, &[], &mut s).unwrap();
        s.charge(Some(&id), 10);
        store.sample(t + 3, &[row], &mut s).unwrap();
        store.shutdown().unwrap();
        let mut restored = Subscriptions::default();
        restored.read(SAMPLE, &store.db).unwrap();
        assert_eq!(restored.cards()[0].remains, "140 B");
        assert_eq!(
            crate::data::totals(&store.db, 0, i64::MAX).unwrap()[0].total(),
            30
        );
    }
    #[test]
    fn header_and_stale_replies() {
        assert!(Quota::parse("download=5;total=500;").is_none());
        let q = Quota::parse("upload=2; download=5; total=200; expire=0;").unwrap();
        let (mut s, db) = setup();
        s.read(SAMPLE, &db).unwrap();
        let id = s.current().unwrap().to_owned();
        s.charge(Some(&id), 15);
        s.tx.send(Reply {
            id: id.clone(),
            started: 120,
            metered: 10,
            data: Ok(q.clone()),
        })
        .unwrap();
        s.poll(false);
        assert_eq!(s.cards()[0].remains, "188 B");
        s.tx.send(Reply {
            id,
            started: 110,
            metered: 0,
            data: Ok(q),
        })
        .unwrap();
        s.poll(false);
        s.read(SAMPLE, &db).unwrap();
        assert_eq!(s.cards()[0].remains, "188 B");
    }
    #[test]
    fn head_only_never_follows_or_retries_as_get() {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
        };
        for (status, header, expected) in [
            (
                "200 OK",
                "Subscription-Userinfo: upload=2; download=30; total=80; expire=2300000000",
                Some(32),
            ),
            ("200 OK", "Content-Length: 20000", None),
            ("405 Method Not Allowed", "Allow: GET", None),
            ("302 Found", "Location: /nodes", None),
        ] {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            // 虚拟目标与测试代理分开，只有显式走代理才会命中下面的监听器。
            let port = server.local_addr().unwrap().port();
            let url = Url::parse("http://subscription.invalid/plan").unwrap();
            assert!(fetch(&url).is_err());
            let handle = std::thread::spawn(move || {
                let (mut client, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&mut client);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("HEAD http://subscription.invalid/plan "));
                let mut ua = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("user-agent")
                    {
                        ua = value.trim().to_owned();
                    }
                }
                write!(
                    client,
                    "HTTP/1.1 {status}\r\n{header}\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                drop(client);
                server.set_nonblocking(true).unwrap();
                std::thread::sleep(Duration::from_millis(60));
                assert!(server.accept().is_err());
                assert_eq!(ua, "clash-verge/v2.6.0");
            });
            assert_eq!(
                request_headers(&url, port).ok().and_then(|q| q.used()),
                expected
            );
            handle.join().unwrap();
        }
    }
    #[test]
    fn receiving_new_provider_snapshot_replaces_baseline() {
        let (mut s, db) = setup();
        s.read(SAMPLE, &db).unwrap();
        let id = s.current().unwrap().to_owned();
        s.charge(Some(&id), 90);
        assert_eq!(s.cards()[0].remains, "40 B");
        s.read(
            String::from_utf8_lossy(SAMPLE)
                .replace("updated: 101", "updated: 202")
                .replace("download: 50", "download: 151")
                .as_bytes(),
            &db,
        )
        .unwrap();
        assert_eq!(s.cards()[0].remains, "29 B");
        s.charge(Some(&id), 100);
        assert_eq!(s.cards()[0].remains, "0 B");
        s.store(&db).unwrap();
        let json: String = db
            .query_row("SELECT state FROM balances WHERE id=?", [id], |r| r.get(0))
            .unwrap();
        assert!(!json.contains("private") && !json.contains("demo.example"));
    }
}
