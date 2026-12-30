use super::{Settings, cutoff, initialize, totals};
use crate::{model::*, subscription::Subscriptions};
use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    time::Instant,
};

const INTERVAL: usize = 5;

#[derive(Serialize, Deserialize)]
struct Frame {
    bucket: i64,
    rows: Vec<Flow>,
    balances: BTreeMap<String, String>,
}

// MOL1 | 数据库标识 | 目标事务号 | 压缩长度 | 正文 CRC | 头 CRC。
// 每条帧独立压缩、同步。只有尾部写到一半可忽略，完整帧损坏时保留原件并报错。
const HEADER: usize = 44;
struct Journal {
    file: File,
    origin: [u8; 16],
    offset: u64,
    #[cfg(test)]
    written: u64,
}
impl Journal {
    fn open(path: &Path, origin: [u8; 16]) -> Result<Self> {
        let mut name = path.as_os_str().to_owned();
        name.push(".pending");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(name)
            .context("无法独占打开用量增量日志")?;
        Ok(Self {
            file,
            origin,
            offset: 0,
            #[cfg(test)]
            written: 0,
        })
    }
    fn append(&mut self, seq: i64, frame: &Frame) -> Result<()> {
        let mut encoder = ZlibEncoder::new(vec![0u8; HEADER], Compression::fast());
        // 一帧交给压缩器一次，避免短连接高峰时每个 JSON 标记都单独进入压缩器。
        encoder.write_all(&serde_json::to_vec(frame)?)?;
        let mut data = encoder.finish()?;
        let size = (data.len() - HEADER) as u64;
        let crc = crc32fast::hash(&data[HEADER..]);
        data[..4].copy_from_slice(b"MOL1");
        data[4..20].copy_from_slice(&self.origin);
        data[20..28].copy_from_slice(&seq.to_le_bytes());
        data[28..36].copy_from_slice(&size.to_le_bytes());
        data[36..40].copy_from_slice(&crc.to_le_bytes());
        let header = crc32fast::hash(&data[..40]);
        data[40..HEADER].copy_from_slice(&header.to_le_bytes());
        // 上一次可能只写了半帧。始终从已同步的边界重试，不能在残帧后面追加。
        if self.file.metadata()?.len() != self.offset {
            self.file.set_len(self.offset)?;
        }
        self.file.seek(SeekFrom::Start(self.offset))?;
        self.file.write_all(&data)?;
        #[cfg(test)]
        {
            self.written += data.len() as u64;
        }
        self.file.sync_data()?;
        self.offset += data.len() as u64;
        Ok(())
    }
    fn recover(&mut self, seq: i64) -> Result<VecDeque<Frame>> {
        let mut frames = VecDeque::new();
        let len = self.file.metadata()?.len();
        while len - self.offset >= HEADER as u64 {
            let mut h = [0; HEADER];
            self.file.read_exact(&mut h)?;
            ensure!(
                &h[..4] == b"MOL1" && crc32fast::hash(&h[..40]).to_le_bytes() == h[40..],
                "用量增量日志头无效"
            );
            ensure!(h[4..20] == self.origin, "用量增量日志与数据库不匹配");
            let target = i64::from_le_bytes(h[20..28].try_into()?);
            // WAL 已提交、日志尚未截断时退出，整批均已生效。
            if target <= seq && self.offset == 0 {
                break;
            }
            ensure!(target == seq + 1, "用量增量日志事务号不连续");
            let size = u64::from_le_bytes(h[28..36].try_into()?);
            if size > len - self.offset - HEADER as u64 {
                break;
            }
            let mut payload = vec![0; usize::try_from(size)?];
            self.file.read_exact(&mut payload)?;
            ensure!(
                crc32fast::hash(&payload).to_le_bytes() == h[36..40],
                "用量增量日志校验失败"
            );
            let mut raw = Vec::new();
            ZlibDecoder::new(payload.as_slice()).read_to_end(&mut raw)?;
            let frame = serde_json::from_slice(&raw)
                .map_err(|_| anyhow::anyhow!("无法解析用量增量日志"))?;
            frames.push_back(frame);
            self.offset += HEADER as u64 + size;
        }
        Ok(frames)
    }
    fn reset(&mut self) -> Result<()> {
        self.offset = 0;
        if self.file.metadata()?.len() != 0 {
            self.file.set_len(0)?;
        }
        Ok(())
    }
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Revision {
    pub seq: i64,
    // 仅使用连续的提交证据。跨度过长、清除或裁剪后，读端自动重建。
    changes: VecDeque<(i64, i64, i64)>,
}
impl Revision {
    fn advance(&mut self, first: i64, last: i64) {
        self.seq += 1;
        self.changes.push_back((self.seq, first, last));
        if self.changes.len() > 128 {
            self.changes.pop_front();
        }
    }
    pub(super) fn unchanged(&self, since: i64, start: i64, end: i64) -> bool {
        self.seq == since
            || (self.seq > since
                && self.changes.front().is_some_and(|c| c.0 <= since + 1)
                && self
                    .changes
                    .iter()
                    .all(|&(seq, lo, hi)| seq <= since || hi < start || lo >= end))
    }
}

pub struct Store {
    pub db: Connection,
    pub revision: Revision,
    journal: Option<Journal>,
    frames: VecDeque<Frame>,
    synced: usize,
    attempted: usize,
    ticks: usize,
    started: Instant,
}
impl Store {
    #[cfg(test)]
    pub(super) fn swap_log_for_test(&mut self, file: File) -> File {
        std::mem::replace(&mut self.journal.as_mut().unwrap().file, file)
    }
    #[cfg(all(test, moliu_measure))]
    pub(super) fn journal_bytes(&self) -> u64 {
        self.journal.as_ref().map_or(0, |j| j.written)
    }
    pub fn open(preview: bool) -> Result<Self> {
        if preview {
            Self::connect(Connection::open_in_memory()?, None)
        } else {
            Self::at(&super::directory()?.join("traffic.sqlite3"))
        }
    }
    pub(super) fn at(path: &Path) -> Result<Self> {
        Self::connect(Connection::open(path)?, Some(path))
    }
    fn connect(db: Connection, path: Option<&Path>) -> Result<Self> {
        initialize(&db)?;
        let (origin, seq): ([u8; 16], i64) =
            db.query_row("SELECT origin,seq FROM ingest WHERE id=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let mut store = Self {
            db,
            revision: Revision {
                seq,
                ..Default::default()
            },
            journal: path.map(|path| Journal::open(path, origin)).transpose()?,
            frames: VecDeque::new(),
            synced: 0,
            attempted: 0,
            ticks: 0,
            started: Instant::now(),
        };
        if let Some(journal) = &mut store.journal {
            store.frames = journal.recover(seq)?;
            store.synced = store.frames.len();
            if store.frames.is_empty() {
                journal.reset()?;
            } else {
                store.flush().context("用量增量日志恢复失败")?;
            }
        }
        Ok(store)
    }
    pub fn sample(&mut self, t: i64, rows: &[Flow], plans: &mut Subscriptions) -> Result<()> {
        let frame = Frame {
            bucket: t / 60 * 60,
            rows: rows
                .iter()
                .filter(|f| f.bytes.total() != 0)
                .cloned()
                .collect(),
            balances: plans.changes()?,
        };
        if !frame.rows.is_empty() || !frame.balances.is_empty() {
            if self.frames.is_empty() {
                self.started = Instant::now();
            }
            self.frames.push_back(frame);
        }
        if self.frames.is_empty() {
            return Ok(());
        }
        self.ticks += 1;
        // COMMIT 结果不确定时先核对事务号，不能把新到的帧算进上次提交。
        self.resolve_commit()?;
        if self.sync().is_err() {
            // 日志写入受阻时直接走 FULL 事务。两条路径都失败才保留内存队列并告警。
            return self.flush().context("增量日志及数据库均未能保存，正在重试");
        }
        if self.ticks >= INTERVAL || self.started.elapsed().as_secs() >= INTERVAL as u64 {
            self.flush()?;
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        if let Some(log) = &mut self.journal {
            while self.synced < self.frames.len() {
                log.append(self.revision.seq + 1, &self.frames[self.synced])?;
                self.synced += 1;
            }
        }
        Ok(())
    }
    fn resolve_commit(&mut self) -> Result<()> {
        if self.attempted == 0 {
            return Ok(());
        }
        let current: i64 = self
            .db
            .query_row("SELECT seq FROM ingest WHERE id=1", [], |r| r.get(0))?;
        if current == self.revision.seq {
            // 上次事务已回滚，后续帧可以继续同步到同一批日志，不能被反复失败的提交阻塞。
            self.attempted = 0;
            Ok(())
        } else {
            ensure!(
                current == self.revision.seq + 1,
                "用量数据库已由其他实例更改"
            );
            self.finish_commit()
        }
    }
    pub fn flush(&mut self) -> Result<()> {
        self.resolve_commit()?;
        if self.frames.is_empty() {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        write_frames(&tx, &self.frames)?;
        ensure!(
            tx.execute(
                "UPDATE ingest SET seq=seq+1 WHERE id=1 AND seq=?",
                [self.revision.seq]
            )? == 1,
            "用量数据库已由其他实例更改"
        );
        self.attempted = self.frames.len();
        tx.commit()?;
        self.finish_commit()
    }
    pub fn shutdown(&mut self) -> Result<()> {
        // 退出和换版共用这一入口。若 SQLite 暂不可写，已同步的日志由下次启动继续提交。
        for _ in 0..3 {
            if self.flush().is_ok() {
                return Ok(());
            }
            if self.resolve_commit().is_ok()
                && self.sync().is_ok()
                && self.synced == self.frames.len()
            {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        self.flush().context("仍有流量记录未能写入数据库或增量日志")
    }
    fn finish_commit(&mut self) -> Result<()> {
        let count = self.attempted;
        let (mut first, mut last) = (i64::MAX, i64::MIN);
        for frame in self.frames.drain(..count) {
            if !frame.rows.is_empty() {
                first = first.min(frame.bucket);
                last = last.max(frame.bucket);
            }
        }
        self.revision.advance(first, last);
        self.attempted = 0;
        self.synced = 0;
        self.ticks = self.frames.len();
        if let Some(log) = &mut self.journal {
            log.reset().context("用量已保存，日志清理失败")?;
        }
        Ok(())
    }
    pub fn live_totals(&mut self, from: i64) -> Result<Totals> {
        self.resolve_commit()?;
        let mut stats = totals(&self.db, from, i64::MAX)?;
        for frame in self.frames.iter().filter(|f| f.bucket >= from) {
            for row in &frame.rows {
                stats[row.route.index()] += row.bytes;
            }
        }
        Ok(stats)
    }
    pub fn prune(&mut self, days: i32, settings: Option<&Settings>) -> Result<()> {
        self.flush()?;
        let before = cutoff(days)?;
        let tx = self.db.transaction()?;
        if let Some(s) = settings {
            s.save(&tx)?;
        }
        let changed = remove_before(&tx, Some(before))?;
        tx.commit()?;
        if changed {
            self.revision.advance(i64::MIN, before - 1);
        }
        Ok(())
    }
    pub fn clear(&mut self) -> Result<()> {
        self.flush()?;
        if let Some(log) = &mut self.journal {
            log.reset()?;
        }
        let tx = self.db.transaction()?;
        remove_before(&tx, None)?;
        tx.commit()?;
        self.revision.advance(i64::MIN, i64::MAX);
        self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }
    pub fn seed(&mut self, t: i64, rows: &[Flow]) -> Result<()> {
        let tx = self.db.transaction()?;
        insert_sample(&tx, t, rows)?;
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn insert_sample(db: &Connection, t: i64, rows: &[Flow]) -> Result<()> {
    write_frames(
        db,
        [&Frame {
            bucket: t / 60 * 60,
            rows: rows.to_vec(),
            balances: Default::default(),
        }],
    )
}

pub(super) fn remove_before(db: &Connection, before: Option<i64>) -> Result<bool> {
    let mut deleted = 0;
    for table in ["traffic", "traffic_minute"] {
        deleted += if let Some(ts) = before {
            db.execute(&format!("DELETE FROM {table} WHERE bucket<?"), [ts])?
        } else {
            db.execute(&format!("DELETE FROM {table}"), [])?
        };
    }
    if before.is_none() {
        db.execute("DELETE FROM traffic_meta", [])?;
    } else if deleted != 0 {
        db.execute(
            "DELETE FROM traffic_meta WHERE key NOT IN (SELECT meta FROM traffic_minute)",
            [],
        )?;
    }
    if deleted != 0 || before.is_none() {
        db.execute("UPDATE ingest SET seq=seq+1 WHERE id=1", [])?;
    }
    Ok(deleted != 0)
}

fn write_frames<'a>(db: &Connection, frames: impl IntoIterator<Item = &'a Frame>) -> Result<()> {
    let mut grouped = BTreeMap::new();
    let mut balances = BTreeMap::new();
    for frame in frames {
        for row in &frame.rows {
            if row.bytes.total() == 0 {
                continue;
            }
            // 与原主键和 UPSERT 一致。第一条提供元数据，末条提供 last，不能按应用或端点折叠。
            let key = (frame.bucket, row.id.as_str(), row.route, row.node.as_str());
            let (_, amount, start, last) =
                grouped
                    .entry(key)
                    .or_insert((row, Bytes::default(), row.start, row.last));
            *amount += row.bytes;
            *start = (*start).min(row.start);
            *last = row.last;
        }
        balances.extend(frame.balances.iter());
    }
    if !grouped.is_empty() {
        let mut legacy =
            db.prepare_cached("SELECT EXISTS(SELECT 1 FROM traffic WHERE bucket=?)")?;
        let mut old=db.prepare_cached("INSERT INTO traffic VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
            ON CONFLICT(bucket,id,route,node) DO UPDATE SET up=up+excluded.up,down=down+excluded.down,
            start=min(start,excluded.start),last=excluded.last")?;
        let mut lookup=db.prepare_cached("SELECT key FROM traffic_meta WHERE app=? AND path=? AND protocol=? AND chain=? AND rule=?")?;
        let mut create = db.prepare_cached(
            "INSERT INTO traffic_meta(app,path,protocol,chain,rule) VALUES(?,?,?,?,?)",
        )?;
        let mut insert=db.prepare_cached("INSERT INTO traffic_minute VALUES(?,?,?,?,?,?,nullif(?7,?6),?,?,?,?,?)
            ON CONFLICT(bucket,id,route,node) DO UPDATE SET up=up+excluded.up,down=down+excluded.down,
            start=min(start,excluded.start),last=excluded.last")?;
        let mut dictionary = HashMap::new();
        let mut previous = None;
        let mut use_old = false;
        for ((bucket, id, route, node), (row, amount, start, last)) in grouped {
            // 升级前已开始的分钟继续沿用旧表，不复制旧记录，也不会跨表拆开同一主键。
            if previous != Some(bucket) {
                use_old = legacy.query_row([bucket], |r| r.get(0))?;
                previous = Some(bucket);
            }
            let (up, down) = (i64::try_from(amount.up)?, i64::try_from(amount.down)?);
            if use_old {
                old.execute(params![
                    bucket,
                    id,
                    route as i32,
                    row.app,
                    row.path,
                    row.host,
                    row.ip,
                    row.port,
                    row.protocol,
                    node,
                    row.chain,
                    row.rule,
                    up,
                    down,
                    start,
                    last
                ])?;
                continue;
            }
            let fields = [&row.app, &row.path, &row.protocol, &row.chain, &row.rule];
            let meta = match dictionary.entry(fields) {
                std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    use rusqlite::OptionalExtension;
                    let key = match lookup.query_row(fields, |r| r.get(0)).optional()? {
                        Some(key) => key,
                        None => create.insert(fields)?,
                    };
                    *e.insert(key)
                }
            };
            insert.execute(params![
                bucket,
                id,
                route as i32,
                node,
                meta,
                row.host,
                row.ip,
                row.port,
                up,
                down,
                start,
                last
            ])?;
        }
    }
    if !balances.is_empty() {
        let mut update=db.prepare_cached("INSERT INTO balances VALUES(?,?) ON CONFLICT(id) DO UPDATE SET state=excluded.state WHERE state!=excluded.state")?;
        for (id, value) in balances {
            update.execute([id, value])?;
        }
    }
    Ok(())
}
