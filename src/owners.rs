//! 当内核没有附带进程信息时，按本地端点查询 Windows IP Helper。
use crate::etw::{proc_path, process_list};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};
use windows_sys::Win32::{
    Foundation::ERROR_INSUFFICIENT_BUFFER,
    NetworkManagement::IpHelper::*,
    Networking::WinSock::{AF_INET, AF_INET6},
};

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct Socket {
    ip: IpAddr,
    port: u16,
    udp: bool,
}

#[derive(Clone, Copy)]
enum Table {
    TcpConnections,
    TcpListeners,
    Udp,
}

#[derive(Default)]
pub struct Owners {
    sockets: HashMap<Socket, Option<u32>>,
    names: HashMap<u32, String>,
    paths: HashMap<u32, String>,
    local: HashSet<IpAddr>,
}
impl Owners {
    fn insert(&mut self, ip: IpAddr, port: u32, udp: bool, pid: u32) {
        if pid == 0 {
            return;
        }
        let key = Socket {
            ip: ip.to_canonical(),
            port: u16::from_be(port as u16),
            udp,
        };
        self.sockets
            .entry(key)
            .and_modify(|slot| {
                if *slot != Some(pid) {
                    *slot = None;
                }
            })
            .or_insert(Some(pid));
    }
    fn load(&mut self, table: Table, v6: bool) {
        let udp = matches!(table, Table::Udp);
        let af = if v6 { AF_INET6 } else { AF_INET } as u32;
        let mut size = 32768;
        for _ in 0..3 {
            let mut buf = vec![0u32; (size as usize).div_ceil(4)];
            let ptr = buf.as_mut_ptr().cast();
            let code = unsafe {
                match table {
                    Table::Udp => {
                        GetExtendedUdpTable(ptr, &mut size, 0, af, UDP_TABLE_OWNER_PID, 0)
                    }
                    Table::TcpConnections => GetExtendedTcpTable(
                        ptr,
                        &mut size,
                        0,
                        af,
                        TCP_TABLE_OWNER_PID_CONNECTIONS,
                        0,
                    ),
                    Table::TcpListeners => {
                        GetExtendedTcpTable(ptr, &mut size, 0, af, TCP_TABLE_OWNER_PID_LISTENER, 0)
                    }
                }
            };
            if code == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if code != 0 {
                return;
            }
            // 四种表结构均为 DWORD 计数加对齐的行数组，按 SDK 结构偏移验证边界。
            macro_rules! collect {
                ($table:ty,$row:ty,$key:expr) => {{
                    let offset = std::mem::offset_of!($table, table);
                    let count = buf[0] as usize;
                    if count > (buf.len() * 4).saturating_sub(offset) / size_of::<$row>() {
                        return;
                    }
                    let rows = unsafe {
                        std::slice::from_raw_parts(
                            buf.as_ptr().byte_add(offset).cast::<$row>(),
                            count,
                        )
                    };
                    for row in rows {
                        self.insert(($key)(row), row.dwLocalPort, udp, row.dwOwningPid);
                    }
                }};
            }
            match (udp, v6) {
                (false, false) => collect!(
                    MIB_TCPTABLE_OWNER_PID,
                    MIB_TCPROW_OWNER_PID,
                    |v: &MIB_TCPROW_OWNER_PID| IpAddr::V4(Ipv4Addr::from(
                        v.dwLocalAddr.to_ne_bytes()
                    ))
                ),
                (false, true) => collect!(
                    MIB_TCP6TABLE_OWNER_PID,
                    MIB_TCP6ROW_OWNER_PID,
                    |v: &MIB_TCP6ROW_OWNER_PID| IpAddr::V6(Ipv6Addr::from(v.ucLocalAddr))
                ),
                (true, false) => collect!(
                    MIB_UDPTABLE_OWNER_PID,
                    MIB_UDPROW_OWNER_PID,
                    |v: &MIB_UDPROW_OWNER_PID| IpAddr::V4(Ipv4Addr::from(
                        v.dwLocalAddr.to_ne_bytes()
                    ))
                ),
                (true, true) => collect!(
                    MIB_UDP6TABLE_OWNER_PID,
                    MIB_UDP6ROW_OWNER_PID,
                    |v: &MIB_UDP6ROW_OWNER_PID| IpAddr::V6(Ipv6Addr::from(v.ucLocalAddr))
                ),
            }
            break;
        }
    }
    pub fn snapshot() -> Self {
        let mut result = Self {
            names: process_list(),
            local: crate::etw::local_addresses(),
            ..Default::default()
        };
        for table in [Table::TcpConnections, Table::Udp] {
            for v6 in [false, true] {
                result.load(table, v6);
            }
        }
        result
    }
    pub fn loopback_listener(port: u16) -> Option<u32> {
        // 只在校准时查询监听表。Clash 开放局域网时，回环地址可能由通配监听提供。
        let mut owners = Self::default();
        owners.load(Table::TcpListeners, false);
        owners.load(Table::TcpListeners, true);
        let mut pid = None;
        for (endpoint, owner) in owners.sockets {
            if endpoint.port == port
                && (endpoint.ip == Ipv4Addr::LOCALHOST || endpoint.ip.is_unspecified())
            {
                let current = owner?;
                if pid.is_some_and(|previous| previous != current) {
                    return None;
                }
                pid = Some(current);
            }
        }
        pid
    }
    fn owner(&self, key: Socket) -> Option<u32> {
        if !key.ip.is_loopback() && !self.local.contains(&key.ip) {
            return None;
        }
        let mut result = self.sockets.get(&key).copied();
        if key.udp {
            let any = if key.ip.is_ipv4() {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            } else {
                IpAddr::V6(Ipv6Addr::UNSPECIFIED)
            };
            if let Some(&other) = self.sockets.get(&Socket { ip: any, ..key }) {
                if result.is_some_and(|n| n != other) {
                    return None;
                }
                result = Some(other);
            }
        }
        result.flatten()
    }
    pub fn resolve(&mut self, ip: &str, port: u16, network: &str) -> Option<(String, String)> {
        let udp = match network.to_ascii_lowercase().as_str() {
            "tcp" => false,
            "udp" => true,
            _ => return None,
        };
        let ip = ip.parse::<IpAddr>().ok()?.to_canonical();
        let pid = self.owner(Socket { ip, port, udp })?;
        let name = self.names.get(&pid)?.clone();
        let path = self
            .paths
            .entry(pid)
            .or_insert_with(|| proc_path(pid))
            .clone();
        Some((name, path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_unique_local_pid_only() {
        let mut o = Owners::default();
        let key = Socket {
            ip: Ipv4Addr::LOCALHOST.into(),
            port: 51623,
            udp: false,
        };
        let wire = key.port.to_be() as u32;
        o.insert(key.ip, wire, false, 7);
        assert_eq!(o.owner(key), Some(7));
        o.insert(key.ip, wire, false, 8);
        assert_eq!(o.owner(key), None);
        o.insert(Ipv4Addr::UNSPECIFIED.into(), wire, true, 9);
        assert_eq!(o.owner(Socket { udp: true, ..key }), Some(9));
        assert_eq!(
            o.owner(Socket {
                ip: "192.0.2.6".parse().unwrap(),
                udp: true,
                ..key
            }),
            None
        );
        o.insert(key.ip, wire, true, 7);
        assert_eq!(o.owner(Socket { udp: true, ..key }), None);
    }
}
