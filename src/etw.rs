//! Windows TCP/IP 事件只含地址、PID 和字节数，无需抓取报文或安装驱动。
use crate::{
    clash::LocalKey,
    etw_task::Task,
    model::{Bytes, Flow, Route, process_name},
};
use anyhow::{Result, bail, ensure};
#[cfg(test)]
use moliu_collector::decode;
use moliu_collector::{Batch, Packet, Session, channel};
pub use moliu_collector::{proc_path, wide};
use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::{BufRead, BufReader, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr::null,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        NetworkManagement::IpHelper::*,
        Networking::WinSock::{AF_INET, AF_INET6},
        Storage::FileSystem::*,
        System::{Diagnostics::ToolHelp::*, Pipes::*, Threading::*},
        UI::Shell::{
            SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
        },
    },
    core::w,
};
fn string(buf: &[u16]) -> String {
    String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())])
}
pub fn process_list() -> HashMap<u32, String> {
    let mut list = HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return list;
        }
        let mut item = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut item);
        while ok != 0 {
            list.insert(item.th32ProcessID, string(&item.szExeFile));
            ok = Process32NextW(snap, &mut item);
        }
        CloseHandle(snap);
    }
    list
}
#[derive(Default)]
struct Interfaces {
    local: HashSet<IpAddr>,
    tunnel: HashSet<IpAddr>,
}
fn interfaces(tun: Option<&str>) -> Interfaces {
    let mut list = Interfaces::default();
    let mut size = 16 * 1024;
    for _ in 0..3 {
        let mut arena = vec![0u64; (size as usize).div_ceil(8)];
        let mut p = arena.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // 地址和名称均由本次系统调用在 arena 中持有，仅在本轮遍历期间取值。
        unsafe {
            let code = GetAdaptersAddresses(
                0,
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                null(),
                p,
                &mut size,
            );
            if code == ERROR_BUFFER_OVERFLOW {
                continue;
            }
            if code != 0 {
                break;
            }
            while let Some(a) = p.as_ref() {
                let mut desc = String::new();
                for ptr in [a.FriendlyName, a.Description] {
                    if !ptr.is_null() {
                        let mut len = 0;
                        while *ptr.add(len) != 0 {
                            len += 1;
                        }
                        desc.push_str(&string(std::slice::from_raw_parts(ptr, len)).to_lowercase());
                        desc.push(' ');
                    }
                }
                let tunnel = ["mihomo", "clash", "wintun", "metacubex", "verge"]
                    .iter()
                    .any(|s| desc.contains(s))
                    || tun.is_some_and(|s| !s.is_empty() && desc.contains(&s.to_lowercase()));
                let mut q = a.FirstUnicastAddress;
                while let Some(u) = q.as_ref() {
                    let sa = u.Address.lpSockaddr;
                    if !sa.is_null() {
                        let raw = std::slice::from_raw_parts(
                            sa.cast::<u8>(),
                            u.Address.iSockaddrLength.max(0) as usize,
                        );
                        let ip = match (*sa).sa_family {
                            AF_INET if raw.len() >= 8 => {
                                Some(IpAddr::V4(Ipv4Addr::new(raw[4], raw[5], raw[6], raw[7])))
                            }
                            AF_INET6 if raw.len() >= 24 => Some(
                                IpAddr::V6(Ipv6Addr::from(
                                    <[u8; 16]>::try_from(&raw[8..24]).unwrap(),
                                ))
                                .to_canonical(),
                            ),
                            _ => None,
                        };
                        if let Some(ip) = ip {
                            list.local.insert(ip);
                            if tunnel {
                                list.tunnel.insert(ip);
                            }
                        }
                    }
                    q = u.Next;
                }
                p = a.Next;
            }
        }
        break;
    }
    list
}
pub fn local_addresses() -> HashSet<IpAddr> {
    interfaces(None).local
}
fn is_core(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let n = lower.trim_end_matches(".exe");
    n == "clash"
        || n.starts_with("mihomo")
        || n.starts_with("verge-mihomo")
        || n.starts_with("clash-meta")
        || n == "clash-win64"
}
fn map_packet(
    mut k: Packet,
    bytes: Bytes,
    apps: &HashMap<u32, String>,
    nets: &Interfaces,
    sources: &HashSet<LocalKey>,
    t: i64,
) -> Option<Flow> {
    if k.pid == std::process::id() {
        return None;
    }
    // 某些 Windows 版本的接收事件保留了本机源地址顺序，按网卡归属纠正端点。
    if nets.local.contains(&k.remote) {
        std::mem::swap(&mut k.remote, &mut k.local);
        std::mem::swap(&mut k.port, &mut k.source);
    }
    if nets.local.contains(&k.remote)
        || nets.tunnel.contains(&k.local)
        || k.local.is_loopback()
        || k.remote.is_loopback()
    {
        return None;
    }
    let protocol = if k.udp { "UDP" } else { "TCP" };
    let Some(name) = apps.get(&k.pid) else {
        // 进程已退出时无法排除内核转发，不能把它当作绕过 Clash。
        return None;
    };
    if is_core(name) || sources.contains(&(k.local.to_string(), k.source, protocol.into())) {
        return None;
    }
    let remote = k.remote.to_string();
    if !nets.local.contains(&k.local) || k.remote.is_unspecified() {
        return None;
    }
    let node = "系统网络".to_string();
    Some(Flow {
        id: format!(
            "os:{}:{protocol}:{}:{}:{}:{}",
            k.pid, k.local, k.source, k.remote, k.port
        ),
        route: Route::Outside,
        app: process_name(name),
        host: remote.clone(),
        ip: remote,
        port: k.port.to_string(),
        protocol: protocol.into(),
        node: node.clone(),
        chain: node,
        rule: "Windows TCP/IP · 未经过 Clash".into(),
        bytes,
        start: t,
        last: t,
        ..Default::default()
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Launch {
    Restore,
    Enable,
    Once,
}

fn check_source(pid: u32) -> Result<()> {
    ensure!(
        std::env::current_exe()?
            .to_string_lossy()
            .eq_ignore_ascii_case(&proc_path(pid)),
        "启动来源无效"
    );
    Ok(())
}

pub fn remove(pid: u32) -> Result<()> {
    check_source(pid)?;
    Task::current()?.remove(pid)
}

/// 提权进程只做 ETW，不能读取订阅、写入数据库或操作 Clash。父进程退出时管道断开并释放会话。
pub fn helper(pid: u32, launch: Launch) -> Result<()> {
    ensure!(
        launch != Launch::Restore,
        "自动采集仅由受保护的采集程序启动"
    );
    check_source(pid)?;
    moliu_collector::serve(
        pid,
        || check_source(pid),
        || {
            (launch == Launch::Enable).then(|| {
                Task::current()
                    .and_then(|task| task.install(pid))
                    .map_err(|e| e.to_string())
            })
        },
    )
}
fn prompt(action: &str) -> Result<OwnedHandle> {
    let path = wide(&std::env::current_exe()?.to_string_lossy());
    let params = wide(&format!("{action} {}", std::process::id()));
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: path.as_ptr(),
        lpParameters: params.as_ptr(),
        ..Default::default()
    };
    ensure!(
        unsafe { ShellExecuteExW(&mut launch) } != 0 && !launch.hProcess.is_null(),
        "未授予系统采集权限"
    );
    Ok(unsafe { OwnedHandle::from_raw_handle(launch.hProcess) })
}

enum Collector {
    Scheduled(Task),
    Manual(OwnedHandle),
}

fn bridge(tx: &mpsc::SyncSender<Batch>, launch: Launch) -> Result<()> {
    let pid = std::process::id();
    // 自动路径只能运行已授权的固定任务。任务缺失、被禁用、超时等都不能隐式发起 UAC。
    let worker = match launch {
        Launch::Restore => {
            let task = Task::current()?;
            task.run()?;
            Collector::Scheduled(task)
        }
        Launch::Enable => Collector::Manual(prompt("--etw-enable")?),
        Launch::Once => Collector::Manual(prompt("--etw")?),
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let file = loop {
        if let Ok(f) = OpenOptions::new()
            .read(true)
            .custom_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(channel(pid))
        {
            break f;
        }
        if let Collector::Manual(handle) = &worker {
            ensure!(
                unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } == WAIT_TIMEOUT,
                "授权采集进程已退出"
            );
        }
        ensure!(Instant::now() < deadline, "授权采集进程未就绪");
        thread::sleep(Duration::from_millis(100));
    };
    let mut peer = 0;
    ensure!(
        unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut peer) } != 0
            && peer != 0
            && match worker {
                Collector::Scheduled(task) => task.is_collector(peer),
                Collector::Manual(handle) =>
                    peer == unsafe { GetProcessId(handle.as_raw_handle()) },
            },
        "采集端身份不匹配"
    );
    let mut reader = BufReader::new(file);
    loop {
        let mut line = String::new();
        ensure!(
            reader
                .by_ref()
                .take(32 * 1024 * 1024)
                .read_line(&mut line)?
                > 0,
            "系统采集已断开"
        );
        let b: Batch = serde_json::from_str(&line)?;
        let done = !b.error.is_empty();
        if tx.send(b).is_err() || done {
            return Ok(());
        }
    }
}

enum Removal {
    Approved,
    Removed,
    CleanupPending,
    Failed,
}

fn needs_permission(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .and_then(|e| e.raw_os_error())
        .is_some_and(|code| matches!(code as u32, ERROR_ACCESS_DENIED | ERROR_PRIVILEGE_NOT_HELD))
}

#[derive(Default)]
pub struct Capture {
    session: Option<Session>,
    remote: Option<mpsc::Receiver<Batch>>,
    removal: Option<mpsc::Receiver<Removal>>,
    pub status: String,
    pub live: bool,
    pub automatic: bool,
    pub note: String,
    nets: Interfaces,
    prev: HashMap<u32, String>,
    paths: HashMap<u32, (String, String)>,
    refresh: i64,
    device: Option<String>,
    seen: HashMap<LocalKey, i64>,
    last_message: i64,
}
impl Capture {
    pub fn start() -> Self {
        Self::start_with(Session::start(), Self::connect)
    }
    fn start_with(session: Result<Session>, connect: impl FnOnce(&mut Self, Launch)) -> Self {
        let restore = session.as_ref().is_err_and(needs_permission);
        let status = match &session {
            Ok(_) => "系统采集中".into(),
            Err(e) => e.to_string(),
        };
        let mut capture = Self {
            live: session.is_ok(),
            session: session.ok(),
            status,
            ..Default::default()
        };
        if restore {
            connect(&mut capture, Launch::Restore);
        }
        capture
    }
    pub fn pending(&self) -> bool {
        self.removal.is_some() || (!self.live && self.remote.is_some())
    }
    pub fn connect(&mut self, launch: Launch) {
        if self.live || self.pending() {
            return;
        }
        self.note.clear();
        self.status = match launch {
            Launch::Restore => "正在恢复采集",
            Launch::Enable | Launch::Once => "等待 Windows 授权",
        }
        .into();
        let (tx, rx) = mpsc::sync_channel(4);
        self.remote = Some(rx);
        thread::spawn(move || {
            if let Err(e) = bridge(&tx, launch) {
                // 禁用、升级或连接失败不等于授权已删除，保留设置中的撤销入口。
                let registered = launch == Launch::Restore
                    && Task::current()
                        .and_then(|task| task.is_registered())
                        .unwrap_or(false);
                let _ = tx.send(Batch {
                    error: e.to_string(),
                    registration: registered.then_some(Ok(())),
                    ..Default::default()
                });
            }
        });
    }
    pub fn revoke(&mut self) {
        if !self.automatic || self.pending() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.removal = Some(rx);
        self.note = "请在 Windows 提示中确认撤销自动采集。".into();
        thread::spawn(move || {
            let Ok(child) = prompt("--etw-remove") else {
                return;
            };
            let _ = tx.send(Removal::Approved);
            let mut code = 1;
            let ok = unsafe {
                WaitForSingleObject(child.as_raw_handle(), 15000) == WAIT_OBJECT_0
                    && GetExitCodeProcess(child.as_raw_handle(), &mut code) != 0
                    && code == 0
            };
            let result = if ok {
                Removal::Removed
            } else if matches!(
                Task::current().and_then(|task| task.is_registered()),
                Ok(false)
            ) {
                Removal::CleanupPending
            } else {
                Removal::Failed
            };
            let _ = tx.send(result);
        });
    }
    fn poll_removal(&mut self) {
        while let Some(rx) = &self.removal {
            match rx.try_recv() {
                Ok(Removal::Approved) => {
                    // 确认后才断开旧通道，使受保护副本有机会正常退出，旧批次不能再写回。
                    self.remote = None;
                    self.live = false;
                    self.status = "正在撤销授权".into();
                }
                Ok(outcome) => {
                    self.removal = None;
                    self.automatic = matches!(outcome, Removal::Failed);
                    self.note.clear();
                    self.status = match outcome {
                        Removal::Removed => "已撤销自动采集",
                        Removal::CleanupPending => {
                            self.note = "已撤销自动采集，采集副本可能仍被占用。".into();
                            "已撤销自动采集"
                        }
                        Removal::Failed => "撤销未完成，请检查任务",
                        Removal::Approved => unreachable!(),
                    }
                    .into();
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.removal = None;
                    self.note = "未确认撤销，自动采集授权已保留。".into();
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
    }
    fn read(&mut self, t: i64) -> Result<Vec<Batch>> {
        self.poll_removal();
        if let Some(s) = &self.session {
            return Ok(vec![s.drain()?]);
        }
        let mut batches = vec![];
        if let Some(rx) = &self.remote {
            loop {
                match rx.try_recv() {
                    Ok(mut b) => {
                        if let Some(saved) = b.registration.take() {
                            self.automatic = saved.is_ok();
                            if let Err(e) = saved {
                                self.note = format!("仅本次采集，自动授权未保存 · {e}");
                            }
                        }
                        if !b.error.is_empty() {
                            bail!("{}", b.error);
                        }
                        self.last_message = t;
                        batches.push(b);
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(_) => bail!("系统采集已结束"),
                }
            }
            if self.live && t - self.last_message > 8 {
                self.status = "系统采集延迟".into();
            }
        }
        Ok(batches)
    }
    pub fn sample(
        &mut self,
        t: i64,
        tun: Option<&str>,
        sources: &HashSet<LocalKey>,
    ) -> (Vec<Flow>, usize) {
        let batches = match self.read(t) {
            Ok(b) => b,
            Err(e) => {
                self.status = e.to_string();
                self.live = false;
                self.session = None;
                self.remote = None;
                return (vec![], 0);
            }
        };
        // ETW 有约一秒缓冲，保留短期入站端点索引以去除系统代理和 TUN 对应事件。
        self.seen.retain(|_, seen| t - *seen <= 5);
        for key in sources {
            self.seen.insert(key.clone(), t);
        }
        if batches.is_empty() {
            return (vec![], 0);
        }
        let seen = self.seen.keys().cloned().collect::<HashSet<_>>();
        self.live = true;
        if self.refresh <= t || self.device.as_deref() != tun {
            self.nets = interfaces(tun);
            self.refresh = t + 5;
            self.device = tun.map(str::to_owned);
        }
        let mut flows = vec![];
        let mut apps = process_list();
        self.paths
            .retain(|pid, (name, _)| apps.get(pid) == Some(name));
        let current = apps.clone();
        for (id, name) in self.prev.drain() {
            apps.entry(id).or_insert(name);
        }
        self.prev = current;
        for b in batches {
            self.status = if self.nets.local.is_empty() {
                "网卡信息暂不可用".into()
            } else if b.lost > 0 {
                format!("系统丢失 {} 事件", b.lost)
            } else if !self.note.is_empty() && !self.automatic {
                "仅本次采集".into()
            } else {
                "系统采集中".into()
            };
            for (packet, (up, down)) in b.items {
                let pid = packet.pid;
                if let Some(mut f) =
                    map_packet(packet, Bytes { up, down }, &apps, &self.nets, &seen, t)
                {
                    let entry = self
                        .paths
                        .entry(pid)
                        .or_insert_with(|| (apps[&pid].clone(), proc_path(pid)));
                    f.path = entry.1.clone();
                    flows.push(f);
                }
            }
        }
        let n = flows.len();
        (flows, n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    #[test]
    fn startup_only_restores_for_permission_errors_and_never_prompts() {
        for code in [ERROR_ACCESS_DENIED, ERROR_PRIVILEGE_NOT_HELD] {
            let denied =
                anyhow!(std::io::Error::from_raw_os_error(code as i32)).context("需授权系统采集");
            let (tx, rx) = mpsc::channel();
            let mut cap = Capture::start_with(Err(denied), |cap, launch| {
                assert_eq!(launch, Launch::Restore);
                cap.remote = Some(rx);
            });
            assert!(cap.pending() && !cap.live);
            cap.connect(Launch::Enable);
            tx.send(Batch {
                error: "需授权系统采集".into(),
                ..Default::default()
            })
            .unwrap();
            cap.sample(1, None, &HashSet::new());
            assert!(!cap.pending() && !cap.live && !cap.automatic);
            assert_eq!(cap.status, "需授权系统采集");
        }
        let cap = Capture::start_with(Err(anyhow!("ETW 资源不足")), |_, _| panic!());
        assert_eq!(cap.status, "ETW 资源不足");
    }

    #[test]
    fn first_packet_separates_live_session_from_persistent_authorization() {
        for saved in [None, Some(Ok(())), Some(Err("计划任务不可用".to_string()))] {
            let (tx, rx) = mpsc::channel();
            let mut cap = Capture {
                remote: Some(rx),
                ..Default::default()
            };
            cap.sample(1, None, &HashSet::new());
            assert!(cap.pending() && !cap.live && !cap.automatic);
            let packet = Batch {
                registration: saved.clone(),
                ..Default::default()
            };
            tx.send(serde_json::from_slice(&serde_json::to_vec(&packet).unwrap()).unwrap())
                .unwrap();
            cap.sample(2, None, &HashSet::new());
            assert!(cap.live && !cap.pending());
            assert_eq!(cap.automatic, saved == Some(Ok(())));
            assert_eq!(
                cap.note.contains("仅本次"),
                saved.is_some_and(|r| r.is_err())
            );
            drop(tx);
            cap.sample(3, None, &HashSet::new());
            assert!(!cap.live && !cap.pending());
        }
    }

    #[test]
    fn revoke_cancellation_preserves_live_session_and_approval_discards_stale_packets() {
        let (tx, rx) = mpsc::channel();
        let (cancel, removal) = mpsc::channel();
        let mut cap = Capture {
            automatic: true,
            live: true,
            remote: Some(rx),
            removal: Some(removal),
            ..Default::default()
        };
        drop(cancel);
        cap.sample(1, None, &HashSet::new());
        assert!(cap.automatic && cap.live && !cap.pending());
        let (remove, removal) = mpsc::channel();
        cap.removal = Some(removal);
        tx.send(Batch {
            registration: Some(Ok(())),
            ..Default::default()
        })
        .unwrap();
        remove.send(Removal::Approved).unwrap();
        cap.sample(2, None, &HashSet::new());
        assert!(!cap.live && cap.pending() && cap.remote.is_none());
        remove.send(Removal::Removed).unwrap();
        cap.sample(3, None, &HashSet::new());
        assert!(!cap.automatic && !cap.pending() && !cap.live);
        assert!(tx.send(Batch::default()).is_err());
    }

    #[test]
    fn etw_local_remote_and_clash_exclusion() {
        let data = [
            42, 0, 0, 0, 80, 0, 0, 0, 203, 0, 113, 5, 192, 168, 1, 10, 1, 187, 4, 0,
        ];
        let (k, n, sent) = decode(&data, 10, false).unwrap();
        assert_eq!((n, sent, k.port, k.source), (80, true, 443, 1024));
        let mut nets = Interfaces::default();
        nets.local.insert(k.local);
        let apps = HashMap::from([(42, "app.exe".into()), (8, "verge-mihomo.exe".into())]);
        let get = |p, s: &HashSet<LocalKey>| {
            map_packet(p, Bytes { up: 80, down: 0 }, &apps, &nets, s, 100)
        };
        assert_eq!(
            get(k.clone(), &HashSet::new()).unwrap().route,
            Route::Outside
        );
        assert!(
            get(
                Packet {
                    pid: 8,
                    ..k.clone()
                },
                &HashSet::new()
            )
            .is_none()
        );
        assert!(
            get(
                k.clone(),
                &HashSet::from([(k.local.to_string(), 1024, "TCP".into())])
            )
            .is_none()
        );
        assert!(decode(&data, 14, false).is_none());
        assert!(decode(&data[..10], 11, false).is_none());
        let mut loopback = data;
        loopback[8] = 127;
        assert!(decode(&loopback, 10, false).is_none());
        nets.tunnel.insert(k.local);
        assert!(map_packet(k, Bytes::default(), &apps, &nets, &HashSet::new(), 100).is_none());
    }
    #[test]
    fn ipv6_udp_recv() {
        let mut data = [0u8; 44];
        data[4] = 32;
        data[8] = 0x20;
        data[24] = 0x21;
        data[43] = 53;
        let (k, n, sent) = decode(&data, 27, true).unwrap();
        assert!(k.udp && !sent && k.port == 53 && n == 32);
    }
}
