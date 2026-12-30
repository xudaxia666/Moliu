//! MOL2 一批只保存一份相同文本，逐帧编码用量与时间。每个批次从空字典开始。
//! 帧在文件中的偏移和字典起点也参与校验，缺帧、乱序或非法引用不能生成看似正常的明细。
use super::{Balance, Frame, HEADER};
use crate::model::{Bytes, Flow, Route};
use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    io::{Read, Write},
};

// 只限制新格式单帧的解码开销。编码遇到超大帧时由上层走同步 SQLite 事务。
const MAX_PACKET: usize = 128 * 1024 * 1024;
const RAW: u8 = 0;
const ZLIB: u8 = 1;

// 以下字段顺序、走向编码和 bincode 变长整数设置共同定义 MOL2 线格式。
// Balance 和 Bytes 增改字段时也要保留旧版解码器。
#[derive(Serialize, Deserialize)]
struct Packet<'a> {
    offset: u64,
    first: u32,
    bucket: i64,
    #[serde(borrow)]
    words: Vec<&'a str>,
    rows: Vec<Row>,
    balances: Vec<(u32, Balance)>,
}
#[derive(Serialize, Deserialize)]
struct Row {
    fields: [u32; 10],
    route: u8,
    bytes: Bytes,
    start: i64,
    last: i64,
}

pub(super) fn fields(f: &Flow) -> [&str; 10] {
    [
        &f.id,
        &f.app,
        &f.path,
        &f.host,
        &f.ip,
        &f.port,
        &f.protocol,
        &f.node,
        &f.chain,
        &f.rule,
    ]
}

pub(super) fn encode<'a>(
    frame: &'a Frame,
    known: &HashMap<String, u32>,
    offset: u64,
) -> Result<(Vec<u8>, Vec<&'a str>)> {
    let first = u32::try_from(known.len())?;
    let mut indices = HashMap::new();
    let mut words = Vec::new();
    let mut intern = |s: &'a str| {
        if let Some(&index) = known.get(s) {
            return index;
        }
        *indices.entry(s).or_insert_with(|| {
            let index = first + words.len() as u32;
            words.push(s);
            index
        })
    };
    let rows = frame
        .rows
        .iter()
        .map(|f| Row {
            fields: fields(f).map(&mut intern),
            route: f.route as u8,
            bytes: f.bytes,
            start: f.start.wrapping_sub(frame.bucket),
            last: f.last.wrapping_sub(frame.bucket),
        })
        .collect();
    let balances = frame
        .balances
        .iter()
        .map(|(id, b)| (intern(id), b.clone()))
        .collect();
    let packet = Packet {
        offset,
        first,
        bucket: frame.bucket,
        words,
        rows,
        balances,
    };
    let raw = bincode::serde::encode_to_vec(&packet, bincode::config::standard())?;
    ensure!(raw.len() <= MAX_PACKET, "增量帧过大");
    // 大帧压缩，短帧省掉 zlib 包头和压缩成本。标志位和正文一起做 CRC。
    let mut out = vec![0; HEADER];
    if raw.len() >= 96 {
        out.push(ZLIB);
        let mut writer = ZlibEncoder::new(out, Compression::fast());
        writer.write_all(&raw)?;
        out = writer.finish()?;
        if out.len() < HEADER + 1 + raw.len() {
            return Ok((out, packet.words));
        }
        out.truncate(HEADER);
    }
    out.push(RAW);
    out.extend_from_slice(&raw);
    Ok((out, packet.words))
}

pub(super) fn decode(payload: &[u8], words: &mut Vec<String>, offset: u64) -> Result<Frame> {
    let (&flag, body) = payload.split_first().context("缺少增量内容")?;
    let mut unpacked = Vec::new();
    let raw = match flag {
        RAW => body,
        ZLIB => {
            ZlibDecoder::new(body)
                .take(MAX_PACKET as u64 + 1)
                .read_to_end(&mut unpacked)?;
            unpacked.as_slice()
        }
        _ => anyhow::bail!("增量压缩类型无效"),
    };
    ensure!(raw.len() <= MAX_PACKET, "增量帧过大");
    let (packet, len): (Packet<'_>, _) =
        bincode::serde::borrow_decode_from_slice(raw, bincode::config::standard())
            .map_err(|_| anyhow::anyhow!("无法解析用量增量日志"))?;
    ensure!(
        len == raw.len() && packet.offset == offset && packet.first as usize == words.len(),
        "增量日志帧不连续"
    );
    words.extend(packet.words.into_iter().map(str::to_owned));
    let lookup = |i: u32| {
        words
            .get(i as usize)
            .cloned()
            .context("增量日志字典引用无效")
    };
    let bucket = packet.bucket;
    let mut rows = Vec::with_capacity(packet.rows.len());
    for r in packet.rows {
        ensure!((1..=4).contains(&r.route), "增量日志走向无效");
        let [id, app, path, host, ip, port, protocol, node, chain, rule] = r.fields;
        rows.push(Flow {
            id: lookup(id)?,
            app: lookup(app)?,
            path: lookup(path)?,
            host: lookup(host)?,
            ip: lookup(ip)?,
            port: lookup(port)?,
            protocol: lookup(protocol)?,
            node: lookup(node)?,
            chain: lookup(chain)?,
            rule: lookup(rule)?,
            route: Route::from_code(i32::from(r.route)),
            bytes: r.bytes,
            start: r.start.wrapping_add(bucket),
            last: r.last.wrapping_add(bucket),
        });
    }
    let mut balances = BTreeMap::new();
    for (i, state) in packet.balances {
        ensure!(
            balances.insert(lookup(i)?, state).is_none(),
            "增量日志订阅重复"
        );
    }
    Ok(Frame {
        bucket,
        rows,
        balances,
    })
}

// v0.6.0 的余额快照是嵌套 JSON 字符串。恢复时只读本地快照，不重新计费或校准。
pub(super) fn legacy(payload: &[u8]) -> Result<Frame> {
    #[derive(Deserialize)]
    struct Legacy {
        bucket: i64,
        rows: Vec<Flow>,
        balances: BTreeMap<String, String>,
    }
    let mut raw = Vec::new();
    ZlibDecoder::new(payload).read_to_end(&mut raw)?;
    let legacy: Legacy =
        serde_json::from_slice(&raw).map_err(|_| anyhow::anyhow!("无法解析旧版用量增量日志"))?;
    let balances = legacy
        .balances
        .into_iter()
        .map(|(id, state)| {
            Ok((
                id,
                serde_json::from_str(&state).map_err(|_| anyhow::anyhow!("旧版余量记录损坏"))?,
            ))
        })
        .collect::<Result<_>>()?;
    Ok(Frame {
        bucket: legacy.bucket,
        rows: legacy.rows,
        balances,
    })
}
