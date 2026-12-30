use crate::{
    clash::{self, Monitor},
    data::{self, Query, Report, Settings},
    etw::{Capture, Launch},
    model::*,
    subscription::{Card, Subscriptions},
};
use anyhow::Result;
use chrono::{Datelike, Local, TimeZone};
pub(crate) mod review;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub struct State {
    pub t: i64,
    pub online: bool,
    pub system: bool,
    pub system_pending: bool,
    pub system_auto: bool,
    pub system_note: String,
    pub status: String,
    pub transport: String,
    pub sys_status: String,
    pub active: usize,
    pub today: Totals,
    pub points: VecDeque<Totals>,
    pub live: Vec<Flow>,
    pub plans: Vec<Card>,
    pub plan_error: String,
    pub error: String,
    pub storage_error: bool,
    pub q: Query,
    pub report: Arc<Report>,
    pub message: String,
    pub alert: String,
    pub monthly: u64,
    pub settings: Settings,
    pub settings_version: u64,
    pub preview: bool,
}
pub enum Command {
    Review(Query),
    Visible(bool),
    ReportReady(review::Reply),
    Save(Settings),
    Appearance(data::Appearance),
    Calibrate(String),
    Reload,
    Authorize,
    AuthorizeOnce,
    Revoke,
    Clear,
    Stop,
}
pub struct Worker {
    pub send: mpsc::Sender<Command>,
    pub updates: Arc<Mutex<Option<Arc<State>>>>,
    thread: Option<thread::JoinHandle<Result<()>>>,
}
impl Worker {
    pub fn spawn(preview: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let updates = Arc::new(Mutex::new(None::<Arc<State>>));
        let sink = updates.clone();
        let replies = tx.clone();
        let handle = thread::spawn(move || {
            let publish = |mut s: State| {
                if let Ok(mut o) = sink.lock() {
                    // 异步报表紧跟采样到达时，不能覆盖尚未送到托盘的告警。
                    if s.alert.is_empty()
                        && let Some(previous) = o.as_ref()
                    {
                        s.alert = previous.alert.clone();
                    }
                    *o = Some(Arc::new(s));
                }
            };
            let result = run(preview, rx, replies, &publish);
            if let Err(e) = &result {
                publish(State {
                    error: format!("采集停止 · {e}"),
                    ..Default::default()
                });
            }
            result
        });
        Self {
            send: tx,
            updates,
            thread: Some(handle),
        }
    }
    pub fn shutdown(&mut self) -> Result<()> {
        if let Some(t) = self.thread.take() {
            let _ = self.send.send(Command::Stop);
            return t.join().map_err(|_| anyhow::anyhow!("采集线程异常退出"))?;
        }
        Ok(())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
fn seed(store: &mut data::Store) -> Result<Vec<Flow>> {
    let t = now();
    let examples = [
        (
            "chrome.exe",
            "youtube.com",
            1,
            "香港 01 · 高速流媒体专线 · HK-01",
            3250,
            26,
        ),
        (
            "Steam.exe",
            "content-delivery.steamcontent.com",
            1,
            "日本 02",
            1480,
            48,
        ),
        ("chrome.exe", "bilibili.com", 2, "DIRECT", 820, 32),
        // 同域名、同节点由两个进程访问，验证从排行到明细的精确筛选，合计保持不变。
        ("Code.exe", "github.com", 1, "香港 01", 530, 50),
        ("Weixin.exe", "qq.com", 2, "DIRECT", 430, 46),
        ("OneDrive.exe", "203.0.113.18", 3, "系统网络", 286, 113),
        ("chrome.exe", "baidu.com", 2, "DIRECT", 153, 27),
        ("Telegram.exe", "telegram.org", 1, "新加坡 01", 126, 18),
        ("svchost.exe", "192.0.2.42", 3, "系统网络", 95, 20),
        ("chrome.exe", "github.com", 1, "香港 01", 82, 5),
        ("chrome.exe", "example.net", 4, "待确认", 8, 2),
    ];
    let mut rows = vec![];
    for (idx, (exe, host, r, node, d, u)) in examples.into_iter().enumerate() {
        let route = Route::from_code(r);
        let (rule, chain) = match route {
            Route::Direct => ("GEOSITE,cn".into(), "DIRECT".into()),
            Route::Proxy => (
                format!("DOMAIN-SUFFIX,{host}"),
                format!("节点选择 → {node}"),
            ),
            Route::Outside => ("Windows TCP/IP".into(), "系统网络".into()),
            _ => ("出口待确认".into(), "待确认".into()),
        };
        rows.push(Flow {
            id: idx.to_string(),
            app: process_name(exe),
            path: format!(r"C:\Apps\{exe}"),
            route,
            host: host.into(),
            ip: format!("203.0.113.{}", idx + 1),
            port: "443".into(),
            protocol: "TCP".into(),
            node: node.into(),
            chain,
            rule,
            bytes: Bytes {
                up: u * 1048576,
                down: d * 1048576,
            },
            start: t - 600 - idx as i64 * 90,
            last: t - idx as i64 * 28,
        });
    }
    for day in 0..30 {
        let mut past = rows.clone();
        for f in &mut past {
            f.start -= day * 86400;
            f.last -= day * 86400;
            if day > 0 {
                f.bytes = f.bytes.rate(0.6 + ((day * 13) % 21) as f64 / 10.0);
            }
        }
        let ts = t - day * 86400;
        let first = data::start_today(ts);
        let periods = ((ts - first) / 3600 + 1).clamp(1, 24);
        // 演示图按小时分布，合计来自同一批明细。与真实采集、真实订阅完全隔离。
        for hour in 0..periods {
            let mut part = past.clone();
            for (i, row) in part.iter_mut().enumerate() {
                let weight =
                    |h: i64| 1 + ((h * 3 + (i as i64) * 5) % 7) * (if h > 7 { 3 } else { 1 });
                let denom: i64 = (0..periods).map(weight).sum();
                row.bytes = row.bytes.rate(denom as f64 / weight(hour) as f64);
                row.start = first + hour * 3600;
                row.last = row.last.max(row.start).min(row.start + 3599);
            }
            store.seed(first + hour * 3600, &part)?;
        }
    }
    Ok(rows)
}
fn reset_totals(store: &mut data::Store, state: &mut State, t: i64) -> Result<()> {
    let day = data::start_today(t);
    let month = Local
        .timestamp_opt(t, 0)
        .single()
        .and_then(|dt| dt.date_naive().with_day(1))
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .and_then(|dt| dt.and_local_timezone(Local).earliest())
        .map_or(day, |dt| dt.timestamp());
    let today = store.live_totals(day)?;
    let monthly = if month == day {
        today[0]
    } else {
        store.live_totals(month)?[0]
    };
    state.today = today;
    state.monthly = monthly.total();
    Ok(())
}
fn run(
    preview: bool,
    rx: mpsc::Receiver<Command>,
    replies: mpsc::Sender<Command>,
    publish: &dyn Fn(State),
) -> Result<()> {
    let mut store = data::Store::open(preview)?;
    let mut settings = Settings::load(&store.db)?;
    let mut plans = Subscriptions::default();
    let dir = clash::verge_dir();
    let mut monitor = Monitor::default();
    let mut capture = (!preview).then(Capture::start);
    let sample = if preview { seed(&mut store)? } else { vec![] };
    let mut state = State {
        settings: settings.clone(),
        settings_version: 1,
        preview,
        ..Default::default()
    };
    let mut day = 0;
    let mut from = String::new();
    let mut since = Instant::now();
    let mut next = Instant::now();
    let mut reviews = review::Reviews::new(&store, replies);
    let mut msg_until = 0;
    let mut alerted = 0;
    let mut last_watch = None;
    let mut warned_budget = false;
    let mut offline_warning = String::new();
    let mut maintenance_warning = String::new();
    let mut conf_version = None;
    if preview {
        let t = now();
        for i in t - 299..t {
            let mut totals = Totals::default();
            let scale = demo_rate(i);
            for f in &sample {
                totals[f.route.index()] += f.bytes.rate(scale);
            }
            state.points.push_back(totals);
        }
    }
    loop {
        let msg = rx.recv_timeout(next.saturating_duration_since(Instant::now()));
        let t = now();
        state.alert.clear();
        if t >= msg_until {
            state.message.clear();
        }
        match msg {
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Command::Review(q)) => {
                let entering = !reviews.active();
                reviews.select(q);
                if entering
                    && reviews.active()
                    && let Err(e) = store.flush()
                {
                    offline_warning = format!("有采样未能保存 · {e}");
                }
            }
            Ok(Command::Visible(shown)) => {
                reviews.visible(shown);
                if reviews.active()
                    && let Err(e) = store.flush()
                {
                    offline_warning = format!("有采样未能保存 · {e}");
                }
            }
            Ok(Command::ReportReady(reply)) => reviews.complete(&mut state, reply),
            Ok(cmd) => {
                let handled = (|| -> Result<&str> {
                    match cmd {
                        Command::Appearance(appearance) => {
                            // 快捷切换仅保存主题，不提交设置页的草稿，也不触发清理或修改启动项。
                            let mut updated = settings.clone();
                            updated.appearance = appearance;
                            updated.save(&store.db)?;
                            settings = updated;
                            state.settings = settings.clone();
                            state.settings_version += 1;
                            // 切换结果直接体现在全窗口，避免长提示盖住正在查看的连接。
                            Ok("")
                        }
                        Command::Save(new) => {
                            store.prune(new.retention, Some(&new))?;
                            reviews.invalidate();
                            if let Err(e) = reset_totals(&mut store, &mut state, t) {
                                maintenance_warning = format!("未能刷新用量 · {e}");
                            }
                            if !settings.auto && new.auto {
                                plans.next_auto = t;
                            }
                            settings = new;
                            state.settings = settings.clone();
                            state.settings_version += 1;
                            last_watch = None;
                            warned_budget = false;
                            Ok("设置已保存")
                        }
                        Command::Authorize | Command::AuthorizeOnce | Command::Revoke => {
                            let Some(c) = capture.as_mut() else {
                                return Ok("演示模式不修改系统授权");
                            };
                            if c.pending() {
                                return Ok("正在处理系统采集");
                            }
                            match cmd {
                                Command::Revoke if c.automatic => c.revoke(),
                                Command::Authorize if !c.live => c.connect(Launch::Enable),
                                Command::AuthorizeOnce if !c.live => c.connect(Launch::Once),
                                _ => return Ok("采集状态已变化"),
                            }
                            state.system_pending = c.pending();
                            state.sys_status = c.status.clone();
                            Ok("请在 Windows 提示中确认")
                        }
                        Command::Calibrate(id) => {
                            if preview {
                                return Ok("演示模式不发起网络请求");
                            }
                            plans.check(&id)?;
                            Ok("正在查询用量，不刷新节点")
                        }
                        Command::Reload => {
                            monitor.reset();
                            conf_version = None;
                            next = Instant::now();
                            Ok("已重新读取本机配置")
                        }
                        Command::Clear => {
                            reviews.invalidate();
                            store.clear()?;
                            state.report = Default::default();
                            state.points.clear();
                            state.live.clear();
                            state.today = Totals::default();
                            state.monthly = 0;
                            offline_warning.clear();
                            monitor.reset();
                            Ok("已清除连接与用量历史，保留套餐余量")
                        }
                        _ => Ok(""),
                    }
                })();
                state.message = handled.map(str::to_owned).unwrap_or_else(|e| e.to_string());
                msg_until = t + 5;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if Instant::now() >= next {
            let elapsed = since.elapsed().as_secs_f64().max(0.5);
            since = Instant::now();
            next = since + Duration::from_secs(1);
            state.t = t;
            let d = data::start_today(t);
            if d != day || !maintenance_warning.is_empty() {
                if d != day {
                    reviews.invalidate();
                    day = d;
                    state.today = Totals::default();
                    state.monthly = 0;
                    warned_budget = false;
                }
                let pruned = store.prune(settings.retention, None);
                let refreshed = reset_totals(&mut store, &mut state, t);
                maintenance_warning = match pruned.and(refreshed) {
                    Ok(()) => String::new(),
                    Err(e) => format!("未能刷新历史 · {e}"),
                };
            }
            if let Some(cap) = capture.as_mut() {
                let modified = std::fs::metadata(dir.join("profiles.yaml"))
                    .and_then(|m| m.modified())
                    .ok();
                if modified != conf_version || conf_version.is_none() || !plans.error.is_empty() {
                    plans.reload(&dir, &store.db);
                    conf_version = modified;
                }
                plans.poll(settings.auto);
                let frame = match monitor.sample(&dir, t) {
                    Ok(f) => {
                        state.online = true;
                        state.status = "Clash 已连接".into();
                        state.transport = monitor.transport().into();
                        f
                    }
                    Err(e) => {
                        state.online = false;
                        state.status = e.to_string();
                        state.transport = "等待重连".into();
                        Default::default()
                    }
                };
                let (mut outside, extra) = cap.sample(t, monitor.tun(), &frame.sources);
                state.system = cap.live;
                state.system_pending = cap.pending();
                state.system_auto = cap.automatic;
                state.system_note = cap.note.clone();
                state.sys_status = cap.status.clone();
                state.active = frame.connections + extra;
                let mut rows = frame.flows;
                rows.append(&mut outside);
                let total = sum(&rows);
                if plans.current() == Some(&from) {
                    plans.charge(Some(&from), total[0].total());
                }
                from = plans.current().unwrap_or_default().into();
                // 每帧只计一次，落库重试不重放实时计数。历史读取仅使用已提交的快照。
                offline_warning = match store.sample(t, &rows, &mut plans) {
                    Ok(()) => String::new(),
                    Err(e) => format!("有采样未能保存，正在重试 · {e}"),
                };
                for (stat, n) in state.today.iter_mut().zip(total) {
                    *stat += n;
                }
                state.monthly = state.monthly.saturating_add(total[0].total());
                let per_second = total.map(|n| n.rate(elapsed));
                state.points.push_back(per_second);
                if settings.budget > 0
                    && !warned_budget
                    && state.monthly >= settings.budget as u64 * 1073741824
                {
                    state.alert = "本月记录的代理流量已达到预算".into();
                    warned_budget = true;
                }
                if settings.spike > 0
                    && t - alerted >= 60
                    && per_second[0].total() >= settings.spike as u64 * 1048576
                    && let Some(name) = top_proxy_app(&rows)
                {
                    state.alert = format!(
                        "代理速度 {}，当前用量最高的应用为 {}",
                        speed(per_second[0].total()),
                        name
                    );
                    alerted = t;
                }
                let watch = settings.watch.to_lowercase();
                for f in &mut rows {
                    if !watch.is_empty()
                        && f.route != Route::Unknown
                        && f.bytes.total() > 0
                        && f.host.eq_ignore_ascii_case(&watch)
                    {
                        if last_watch.is_some_and(|v| v != f.route) {
                            state.alert = format!("关注的域名当前走向为 {}", f.route.label());
                        }
                        last_watch = Some(f.route);
                    }
                    f.bytes = f.bytes.rate(elapsed);
                }
                state.live = rows;
                state.plans = plans.cards();
                state.plan_error = plans.error.clone();
            } else {
                state.online = true;
                state.system = true;
                state.transport = "示例数据".into();
                state.status = "模拟连接".into();
                state.sys_status = "模拟采集".into();
                state.live = sample.clone();
                state.active = sample.len();
                // 图表、应用排行与连接行使用同一份演示快照，避免示例合计与曲线末端不一致。
                let scale = demo_rate(t);
                for f in &mut state.live {
                    f.bytes = f.bytes.rate(scale);
                }
                state.points.push_back(sum(&state.live));
                // 两个演示订阅用于对照当前与非当前卡片。演示模式下校准不会发起网络请求。
                state.plans = vec![
                    Card {
                        id: "demo".into(),
                        name: "示例订阅".into(),
                        domain: "https://example.org/••••".into(),
                        active: true,
                        confirmed: "服务商已用 83.5 GB  /  总量 200 GB".into(),
                        remains: "116.2 GB".into(),
                        expiration: datetime(t + 86400 * 32, "%Y-%m-%d %H:%M"),
                        checked: format!("服务商 · {}", datetime(t - 2000, "%m-%d %H:%M")),
                        progress: "本机新增代理用量 312 MB".into(),
                        fraction: 0.419,
                        remaining_ratio: Some(0.581),
                        can_check: true,
                        ..Default::default()
                    },
                    Card {
                        id: "demo-backup".into(),
                        name: "备用订阅".into(),
                        domain: "https://example.net/••••".into(),
                        confirmed: "服务商已用 62.0 GB  /  总量 100 GB".into(),
                        remains: "38.0 GB".into(),
                        expiration: datetime(t + 86400 * 50, "%Y-%m-%d %H:%M"),
                        checked: format!("服务商 · {}", datetime(t - 86400, "%m-%d %H:%M")),
                        progress: "本机新增代理用量 0 B".into(),
                        fraction: 0.62,
                        remaining_ratio: Some(0.38),
                        can_check: true,
                        ..Default::default()
                    },
                ];
            }
            while state.points.len() > 300 {
                state.points.pop_front();
            }
        }
        let warning = if !offline_warning.is_empty() {
            &offline_warning
        } else {
            &maintenance_warning
        };
        state.storage_error = !warning.is_empty();
        reviews.refresh(&store, t, &mut state, warning);
        publish(state.clone());
    }
    drop(reviews);
    store.shutdown()
}
fn demo_rate(i: i64) -> f64 {
    let s = i as f64;
    let level = 4.0
        + (s * 0.08).sin() * 1.4
        + ((s * 0.023).cos() + 0.1).max(0.) * 6.0
        + (s * 0.97).cos() * 0.32
        + (s * 0.175).cos() * 0.81;
    4200.0 / level
}

fn top_proxy_app(rows: &[Flow]) -> Option<&str> {
    let mut by_app = std::collections::HashMap::<&str, u64>::new();
    for f in rows.iter().filter(|f| f.route == Route::Proxy) {
        *by_app.entry(&f.app).or_default() += f.bytes.total();
    }
    by_app
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(name, _)| name)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn live_budget_crosses_midnight_and_month_without_recounting_on_flush() {
        let mut store = data::Store::open(true).unwrap();
        let mut state = State::default();
        let mut plans = Subscriptions::default();
        let t = Local
            .with_ymd_and_hms(2026, 2, 1, 0, 0, 0)
            .unwrap()
            .timestamp();
        for (i, ts) in [t - 1, t, t + 86400].into_iter().enumerate() {
            let flow = Flow {
                id: "one".into(),
                route: Route::Proxy,
                bytes: Bytes { up: 10, down: 5 },
                ..Default::default()
            };
            store.sample(ts, &[flow], &mut plans).unwrap();
            reset_totals(&mut store, &mut state, ts).unwrap();
            assert_eq!(state.today[0].total(), 15);
            assert_eq!(state.monthly, [15, 15, 30][i]);
        }
        store.flush().unwrap();
        reset_totals(&mut store, &mut state, t + 86400).unwrap();
        assert_eq!(state.today[0].total(), 15);
        assert_eq!(state.monthly, 30);
    }
}
