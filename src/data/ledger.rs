use super::{Settings, cutoff, initialize, totals};
use crate::{
    model::*,
    subscription::{Balance, Subscriptions},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    time::Instant,
};

mod codec;

/// 仅决定 SQLite 合并时机。每个有变化的采样都要先同步到增量日志。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushMode {
    Tray,
    Live,
    Report,
}
impl FlushMode {
    fn seconds(self) -> usize {
        match self {
            Self::Tray => 30,
            Self::Live => 15,
            Self::Report => 5,
        }
    }
}
const ROW_LIMIT: usize = 8192;
const MEMORY_LIMIT: usize = 8 * 1024 * 1024;

// 订阅 ID 始终为 64 位十六进制摘要。保留独立的非订阅键，常见小表中与余额共享数据页。
// 数据库标识及 MOL1 的提交进度仍在 ingest 中，升级不搬迁旧数据，也不以套餐用量推算进度。
pub(super) const COMMIT_KEY: &str = "@moliu/commit-v2";
pub fn committed_seq(db: &Connection) -> Result<i64> {
    let (legacy, saved): (i64, Option<String>) = db.query_row(
        "SELECT seq,(SELECT state FROM balances WHERE id=?1) FROM ingest WHERE id=1",
        [COMMIT_KEY],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let seq = saved
        .map(|v| v.parse::<i64>())
        .transpose()
        .context("用量提交记录无效")?
        .unwrap_or(legacy);
    ensure!(seq >= 0 && legacy >= 0, "用量事务号无效");
    Ok(seq.max(legacy))
}
fn advance_seq(db: &Connection, expected: i64) -> Result<()> {
    // 调用者已持有 SQLite 写锁。序号比较、更新与明细/余额写入共享同一事务。
    ensure!(committed_seq(db)? == expected, "用量数据库已由其他实例更改");
    let next = expected.checked_add(1).context("用量事务号超出范围")?;
    let changed = db.execute(
        "INSERT INTO balances(id,state) VALUES(?1,?2)
        ON CONFLICT(id) DO UPDATE SET state=excluded.state",
        params![COMMIT_KEY, next.to_string()],
    )?;
    ensure!(changed == 1, "未能保存用量提交记录");
    Ok(())
}

struct Frame {
    bucket: i64,
    rows: Vec<Flow>,
    balances: BTreeMap<String, Balance>,
}

#[derive(Default)]
struct PendingSize {
    rows: usize,
    bytes: usize,
}
impl PendingSize {
    fn add(&mut self, frame: &Frame) {
        self.rows += frame.rows.len();
        self.bytes += frame.balances.len() * (size_of::<Balance>() + size_of::<String>() + 64);
        for row in &frame.rows {
            self.bytes +=
                size_of::<Flow>() + codec::fields(row).iter().map(|s| s.len()).sum::<usize>();
        }
    }
}

// MOL1/MOL2 | 数据库标识 | 目标事务号 | 正文长度 | 正文 CRC | 头 CRC。
// 完整帧损坏时保留原件并报错。只有尾部未写完整的帧可忽略。
const HEADER: usize = 44;
struct Journal {
    file: File,
    origin: [u8; 16],
    offset: u64,
    words: HashMap<String, u32>,
    legacy: bool,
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
            words: HashMap::new(),
            legacy: false,
            #[cfg(test)]
            written: 0,
        })
    }
    fn append(&mut self, seq: i64, frame: &Frame) -> Result<()> {
        let (mut data, added) = codec::encode(frame, &self.words, self.offset)?;
        let size = (data.len() - HEADER) as u64;
        let crc = crc32fast::hash(&data[HEADER..]);
        data[..4].copy_from_slice(b"MOL2");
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
        // 只有同步成功才分配可供下一帧引用的编号。半写重试时编号完全相同。
        for word in added {
            self.words.insert(word.to_owned(), self.words.len() as u32);
        }
        self.offset += data.len() as u64;
        Ok(())
    }
    fn recover(&mut self, seq: i64, legacy_seq: i64) -> Result<VecDeque<Frame>> {
        let mut frames = VecDeque::new();
        let mut dictionary = Vec::new();
        let len = self.file.metadata()?.len();
        while len - self.offset >= HEADER as u64 {
            let mut h = [0; HEADER];
            self.file.read_exact(&mut h)?;
            ensure!(
                matches!(&h[..4], b"MOL1" | b"MOL2")
                    && crc32fast::hash(&h[..40]).to_le_bytes() == h[40..],
                "用量增量日志头无效"
            );
            ensure!(h[4..20] == self.origin, "用量增量日志与数据库不匹配");
            let old = &h[..4] == b"MOL1";
            ensure!(
                self.offset == 0 || self.legacy == old,
                "用量增量日志格式不连续"
            );
            self.legacy = old;
            let current = if old { legacy_seq } else { seq };
            let target = i64::from_le_bytes(h[20..28].try_into()?);
            // WAL 已提交、日志尚未截断时退出，整批均已生效。
            if target <= current && self.offset == 0 {
                break;
            }
            ensure!(
                current.checked_add(1) == Some(target),
                "用量增量日志事务号不连续"
            );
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
            let frame = if self.legacy {
                codec::legacy(&payload)?
            } else {
                codec::decode(&payload, &mut dictionary, self.offset)?
            };
            frames.push_back(frame);
            self.offset += HEADER as u64 + size;
        }
        Ok(frames)
    }
    fn reset(&mut self) -> Result<()> {
        self.offset = 0;
        self.legacy = false;
        self.words.clear();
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
    retry: bool,
    ticks: usize,
    mode: FlushMode,
    pending: PendingSize,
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
        let (origin, legacy_seq): ([u8; 16], i64) =
            db.query_row("SELECT origin,seq FROM ingest WHERE id=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let seq = committed_seq(&db)?;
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
            retry: false,
            ticks: 0,
            mode: FlushMode::Tray,
            pending: PendingSize::default(),
            started: Instant::now(),
        };
        if let Some(journal) = &mut store.journal {
            store.frames = journal.recover(seq, legacy_seq)?;
            store.synced = store.frames.len();
            if store.frames.is_empty() {
                journal.reset()?;
            } else {
                store.flush().context("用量增量日志恢复失败")?;
            }
        }
        Ok(store)
    }
    pub fn set_mode(&mut self, mode: FlushMode) -> Result<()> {
        if self.mode != mode {
            self.mode = mode;
            if mode == FlushMode::Report || self.due() {
                self.flush()?;
            }
        }
        Ok(())
    }
    fn due(&self) -> bool {
        let seconds = self.mode.seconds();
        self.retry
            || self.ticks >= seconds
            || self.started.elapsed().as_secs() >= seconds as u64
            || self.pending.rows >= ROW_LIMIT
            || self.pending.bytes >= MEMORY_LIMIT
    }
    pub fn sample(&mut self, t: i64, rows: &[Flow], plans: &mut Subscriptions) -> Result<()> {
        let frame = Frame {
            bucket: t / 60 * 60,
            rows: rows
                .iter()
                .filter(|f| f.bytes.total() != 0)
                .cloned()
                .collect(),
            balances: plans.changes(),
        };
        if !frame.rows.is_empty() || !frame.balances.is_empty() {
            if self.frames.is_empty() {
                self.started = Instant::now();
            }
            self.pending.add(&frame);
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
        if self.due() {
            self.flush()?;
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        if let Some(log) = &mut self.journal {
            while self.synced < self.frames.len() {
                let next = self
                    .revision
                    .seq
                    .checked_add(1)
                    .context("用量事务号超出范围")?;
                log.append(next, &self.frames[self.synced])?;
                self.synced += 1;
            }
        }
        Ok(())
    }
    fn resolve_commit(&mut self) -> Result<()> {
        if self.attempted == 0 {
            return Ok(());
        }
        let current = committed_seq(&self.db)?;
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
        // 提前刷新失败时，即使又隐藏到托盘，也必须从下一次采样就开始重试。
        self.retry = true;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        write_frames(&tx, &self.frames)?;
        advance_seq(&tx, self.revision.seq)?;
        if self.journal.as_ref().is_some_and(|log| log.legacy) {
            // 旧版日志合并后若在截断前退出，旧版与新版均能识别它已提交。
            ensure!(
                tx.execute("UPDATE ingest SET seq=seq+1 WHERE id=1", [])? == 1,
                "未能保存旧版用量提交记录"
            );
        }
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
        self.retry = false;
        self.attempted = 0;
        self.synced = 0;
        self.ticks = self.frames.len();
        self.pending = PendingSize::default();
        for frame in &self.frames {
            self.pending.add(frame);
        }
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
        if changed {
            advance_seq(&tx, self.revision.seq)?;
        }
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
        advance_seq(&tx, self.revision.seq)?;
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
            ensure!(id != COMMIT_KEY, "非法订阅标识");
            update.execute(params![id, serde_json::to_string(value)?])?;
        }
    }
    Ok(())
}
