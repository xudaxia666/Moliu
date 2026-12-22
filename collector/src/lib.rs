//! 采集端专用的 ETW 会话、协议与本地管道。这里不链接界面、数据库和任务调度器。
mod identity;
pub mod package;
use anyhow::{Result, anyhow, ensure};
pub use identity::{Installation, proc_path, wide};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::File,
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::windows::io::FromRawHandle,
    ptr::{null, null_mut},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::{Diagnostics::Etw::*, Pipes::*},
    },
    core::GUID,
};

fn same_guid(a: GUID, b: GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}
#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct Packet {
    pub pid: u32,
    pub udp: bool,
    pub local: IpAddr,
    pub remote: IpAddr,
    pub port: u16,
    pub source: u16,
}
pub fn decode(data: &[u8], opcode: u8, udp: bool) -> Option<(Packet, u64, bool)> {
    let v6 = matches!(opcode, 26 | 27);
    let sent = matches!(opcode, 10 | 26);
    if !matches!(opcode, 10 | 11 | 26 | 27) || data.len() < if v6 { 44 } else { 20 } {
        return None;
    }
    let pid = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let n = u32::from_le_bytes(data[4..8].try_into().ok()?) as u64;
    let addr = |pos: usize| -> IpAddr {
        if v6 {
            IpAddr::V6(Ipv6Addr::from(
                <[u8; 16]>::try_from(&data[pos..pos + 16]).unwrap(),
            ))
            .to_canonical()
        } else {
            IpAddr::V4(Ipv4Addr::new(
                data[pos],
                data[pos + 1],
                data[pos + 2],
                data[pos + 3],
            ))
        }
    };
    let dst = addr(8);
    let src = addr(if v6 { 24 } else { 12 });
    if n == 0 || src.is_loopback() || dst.is_loopback() || src == dst {
        return None;
    }
    let i = if v6 { 40 } else { 16 };
    let to = u16::from_be_bytes([data[i], data[i + 1]]);
    let from = u16::from_be_bytes([data[i + 2], data[i + 3]]);
    let (local, remote, source, port) = if sent {
        (src, dst, from, to)
    } else {
        (dst, src, to, from)
    };
    Some((
        Packet {
            pid,
            udp,
            local,
            remote,
            port,
            source,
        },
        n,
        sent,
    ))
}
type Bucket = Mutex<HashMap<Packet, (u64, u64)>>;
unsafe extern "system" fn receive(record: *mut EVENT_RECORD) {
    // ProcessTrace 同步回调，UserContext 所属 Arc 由消费线程持有到退出。
    let Some(e) = (unsafe { record.as_ref() }) else {
        return;
    };
    let udp = same_guid(e.EventHeader.ProviderId, UdpIpGuid);
    if (!udp && !same_guid(e.EventHeader.ProviderId, TcpIpGuid))
        || e.UserData.is_null()
        || e.UserContext.is_null()
    {
        return;
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(e.UserData.cast::<u8>(), e.UserDataLength as usize) };
    if let Some((k, n, sent)) = decode(bytes, e.EventHeader.EventDescriptor.Opcode, udp) {
        let bucket = unsafe { &*e.UserContext.cast::<Bucket>() };
        if let Ok(mut items) = bucket.lock() {
            if items.len() >= 65536 && !items.contains_key(&k) {
                return;
            }
            let v = items.entry(k).or_default();
            if sent {
                v.0 = v.0.saturating_add(n);
            } else {
                v.1 = v.1.saturating_add(n);
            }
        }
    }
}
#[repr(C)]
struct Properties {
    base: EVENT_TRACE_PROPERTIES,
    name: [u16; 256],
}
fn props() -> Properties {
    let mut p = Properties {
        base: EVENT_TRACE_PROPERTIES::default(),
        name: [0; 256],
    };
    p.base.Wnode.BufferSize = size_of::<Properties>() as u32;
    p.base.Wnode.ClientContext = 1;
    p.base.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    p.base.LogFileMode = EVENT_TRACE_SYSTEM_LOGGER_MODE | EVENT_TRACE_REAL_TIME_MODE;
    p.base.EnableFlags = EVENT_TRACE_FLAG_NETWORK_TCPIP;
    p.base.FlushTimer = 1;
    p.base.BufferSize = 64;
    p.base.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    p
}
pub struct Session {
    control: CONTROLTRACE_HANDLE,
    thread: Option<JoinHandle<u32>>,
    bucket: Arc<Bucket>,
}
impl Session {
    pub fn start() -> Result<Self> {
        let mut name = wide(&format!("Moliu.Network.{}", std::process::id()));
        let mut control = CONTROLTRACE_HANDLE::default();
        // 独立实时会话，与 Windows 诊断工具并存。仅停止由本进程成功创建的句柄。
        let code = unsafe { StartTraceW(&mut control, name.as_ptr(), &mut props().base) };
        if code == ERROR_ACCESS_DENIED || code == ERROR_PRIVILEGE_NOT_HELD {
            return Err(
                anyhow!(std::io::Error::from_raw_os_error(code as i32)).context("需授权系统采集")
            );
        }
        ensure!(code == 0, "系统采集启动失败 ({code})");
        let bucket = Arc::new(Bucket::default());
        let mut session = Self {
            control,
            thread: None,
            bucket: bucket.clone(),
        };
        let mut log = EVENT_TRACE_LOGFILEW {
            LoggerName: name.as_mut_ptr(),
            Context: Arc::as_ptr(&bucket).cast_mut().cast(),
            ..Default::default()
        };
        log.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_REAL_TIME;
        log.Anonymous2.EventRecordCallback = Some(receive);
        let consumer = unsafe { OpenTraceW(&mut log) };
        ensure!(
            consumer.Value != u64::MAX,
            "无法打开采集会话 ({})",
            unsafe { GetLastError() }
        );
        session.thread = Some(thread::spawn(move || {
            let code = unsafe { ProcessTrace(&consumer, 1, null(), null()) };
            unsafe {
                CloseTrace(consumer);
            }
            drop(bucket);
            code
        }));
        Ok(session)
    }
    pub fn drain(&self) -> Result<Batch> {
        ensure!(
            !self.thread.as_ref().is_some_and(|h| h.is_finished()),
            "系统采集已停止"
        );
        let mut p = props();
        let code =
            unsafe { ControlTraceW(self.control, null(), &mut p.base, EVENT_TRACE_CONTROL_QUERY) };
        ensure!(code == 0, "系统采集失联 ({code})");
        let map = std::mem::take(&mut *self.bucket.lock().map_err(|_| anyhow!("系统采集异常"))?);
        Ok(Batch {
            items: map.into_iter().collect(),
            lost: p.base.EventsLost.saturating_add(p.base.RealTimeBuffersLost),
            ..Default::default()
        })
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let code = unsafe {
            ControlTraceW(
                self.control,
                null(),
                &mut props().base,
                EVENT_TRACE_CONTROL_STOP,
            )
        };
        if code == 0
            && let Some(th) = self.thread.take()
        {
            let _ = th.join();
        }
    }
}
#[derive(Serialize, Deserialize, Default)]
pub struct Batch {
    pub items: Vec<(Packet, (u64, u64))>,
    pub lost: u32,
    pub error: String,
    // 只随第一次成功采样回传。任务写入失败时，本次手动会话仍可继续统计。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration: Option<Result<(), String>>,
}

pub fn channel(pid: u32) -> String {
    format!(r"\\.\pipe\Moliu.Traffic.{pid}")
}

pub fn serve(
    pid: u32,
    verify_peer: impl FnOnce() -> Result<()>,
    mut register: impl FnMut() -> Option<Result<(), String>>,
) -> Result<()> {
    let handle = unsafe {
        CreateNamedPipeW(
            wide(&channel(pid)).as_ptr(),
            PIPE_ACCESS_OUTBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            262144,
            0,
            1000,
            null(),
        )
    };
    ensure!(handle != INVALID_HANDLE_VALUE, "采集通道不可用");
    let mut file = unsafe { File::from_raw_handle(handle) };
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut peer = 0;
    loop {
        // 非阻塞管道首次进入监听也可能返回成功，必须确认实际客户端已经连接。
        unsafe {
            ConnectNamedPipe(handle, null_mut());
        }
        if unsafe { GetNamedPipeClientProcessId(handle, &mut peer) } != 0 && peer > 0 {
            break;
        }
        ensure!(Instant::now() < deadline, "主程序未连接");
        thread::sleep(Duration::from_millis(100));
    }
    ensure!(peer == pid, "主程序身份不匹配");
    let mode = PIPE_WAIT;
    ensure!(
        unsafe { SetNamedPipeHandleState(handle, &mode, null(), null()) } != 0,
        "管道状态异常"
    );
    // 连接和 PID 核对完成后再复核对端，校验失败不能开启 ETW 或发送统计。
    verify_peer()?;
    let session = Session::start();
    let mut first = true;
    loop {
        let result = match &session {
            Ok(s) => s.drain(),
            Err(e) => Err(anyhow!(e.to_string())),
        };
        let mut packet = result.unwrap_or_else(|e| Batch {
            error: e.to_string(),
            ..Default::default()
        });
        if first && packet.error.is_empty() {
            // 仅在主程序已接入、首次 ETW 查询成功后保存本次明确授权，静默恢复不写任务。
            packet.registration = register();
            first = false;
        }
        let mut line = serde_json::to_vec(&packet)?;
        line.push(b'\n');
        if file.write_all(&line).is_err() || !packet.error.is_empty() {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

pub fn client_pid(mut arguments: impl Iterator<Item = String>) -> Option<u32> {
    let value = arguments.next()?;
    if arguments.next().is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|pid| *pid > 0)
}

#[test]
fn scheduled_helper_only_takes_one_positive_pid() {
    let parse = |v: &[&str]| client_pid(v.iter().map(|s| s.to_string()));
    assert_eq!(parse(&["824"]), Some(824));
    for args in [
        &[][..],
        &["0"],
        &["-1"],
        &["+4"],
        &["$(Arg0)"],
        &["12 --demo"],
        &["12", "--tray"],
    ] {
        assert_eq!(parse(args), None);
    }
}
