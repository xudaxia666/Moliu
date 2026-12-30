//! 仅由 scripts/measure-writes.ps1 在独立测试进程中启用。

use super::{Query, Report, ReportCache, ReportRequest, Scope, Store};
use crate::{
    Column, SortKey,
    engine::{Command, State, review::Reviews},
    model::*,
    subscription::Subscriptions,
};
use anyhow::Result;
use chrono::{Local, TimeZone};
use rusqlite::{Connection, ffi::*};
use std::{
    ffi::c_void,
    fs,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS};

#[allow(dead_code)]
mod old {
    use super::{Query, Report};
    use crate::{Column, model::*};
    use anyhow::{Result, anyhow, ensure};
    use chrono::{DateTime, Datelike, Days, Local, NaiveDate, TimeZone};
    use rusqlite::{Connection, params};
    use std::{path::PathBuf, time::Duration};
    pub mod plans {
        include!(concat!(env!("MOLIU_REFERENCE"), "/plans.rs"));
    }
    use plans::Subscriptions;
    include!(concat!(env!("MOLIU_REFERENCE"), "/old.rs"));
}

// 独立进程只注册一次透传 VFS。保留原文件实现、同步、锁和临时目录，成功的 xWrite 才计数。
// 方法表和 VFS 同测试进程等寿命，绝不写入 SQLite 的共享只读方法表。
static WRITES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static METHODS: [OnceLock<(sqlite3_io_methods, sqlite3_io_methods)>; 4] =
    [const { OnceLock::new() }; 4];

unsafe extern "C" fn count_write<const K: usize>(
    file: *mut sqlite3_file,
    buf: *const c_void,
    len: i32,
    off: i64,
) -> i32 {
    let write = METHODS[K].get().unwrap().0.xWrite.unwrap();
    let rc = unsafe { write(file, buf, len, off) };
    if rc == SQLITE_OK {
        WRITES[K].fetch_add(len as u64, Ordering::Relaxed);
    }
    rc
}
unsafe extern "C" fn count_open(
    vfs: *mut sqlite3_vfs,
    path: sqlite3_filename,
    file: *mut sqlite3_file,
    flags: i32,
    out: *mut i32,
) -> i32 {
    unsafe {
        let native = (*vfs).pAppData.cast::<sqlite3_vfs>();
        let rc = (*native).xOpen.unwrap()(native, path, file, flags, out);
        if rc != SQLITE_OK {
            return rc;
        }
        let kind = if flags & SQLITE_OPEN_MAIN_DB != 0 {
            0
        } else if flags & SQLITE_OPEN_WAL != 0 {
            1
        } else if flags & SQLITE_OPEN_MAIN_JOURNAL != 0 {
            2
        } else {
            3
        };
        let original = *(*file).pMethods;
        let table = METHODS[kind].get_or_init(|| {
            let mut wrapped = original;
            wrapped.xWrite = Some(match kind {
                0 => count_write::<0>,
                1 => count_write::<1>,
                2 => count_write::<2>,
                _ => count_write::<3>,
            });
            (original, wrapped)
        });
        (*file).pMethods = &table.1;
        rc
    }
}
fn instrument() {
    unsafe {
        let original = sqlite3_vfs_find(std::ptr::null());
        assert!(!original.is_null());
        let vfs = Box::leak(Box::new(*original));
        vfs.zName = c"moliu-count".as_ptr();
        vfs.pAppData = original.cast();
        vfs.xOpen = Some(count_open);
        vfs.pNext = std::ptr::null_mut();
        assert_eq!(sqlite3_vfs_register(vfs, 1), SQLITE_OK);
    }
}
fn process_written() -> u64 {
    let mut io = IO_COUNTERS::default();
    assert_ne!(
        unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut io) },
        0
    );
    io.WriteTransferCount
}
fn begin() -> (u64, Instant) {
    for n in &WRITES {
        n.store(0, Ordering::Relaxed);
    }
    (process_written(), Instant::now())
}
fn end(name: &str, start: (u64, Instant), journal: u64, reports: usize, tx: usize) -> u64 {
    let process = process_written() - start.0;
    let [main, wal, rollback, temp] = WRITES.each_ref().map(|n| n.load(Ordering::Relaxed));
    let bytes = main + wal + rollback + temp + journal;
    println!(
        "{name} main={main} wal={wal} rollback={rollback} temp={temp} journal={journal} bytes={bytes} process={process} reports={reports} commits={tx} ms={}",
        start.1.elapsed().as_millis()
    );
    assert!(main > 0 && wal > 0);
    bytes
}

fn udp(i: usize, t: i64) -> Flow {
    let host = format!("198.51.100.{}", 1 + i / 60000);
    let source = 2000 + (i * 7919) % 60000;
    let port = 7000 + i % 16;
    Flow {
        id: format!("os:4000:UDP:192.0.2.10:{source}:{host}:{port}"),
        route: Route::Outside,
        app: "SamplePlayer".into(),
        path: String::new(),
        host: host.clone(),
        ip: host,
        port: port.to_string(),
        protocol: "UDP".into(),
        node: "系统网络".into(),
        chain: "系统网络".into(),
        rule: "Windows TCP/IP · 未经过 Clash".into(),
        bytes: Bytes {
            up: 17 + i as u64 % 53,
            down: 53 + i as u64 % 71,
        },
        start: t,
        last: t,
    }
}
fn long(i: usize, t: i64) -> Flow {
    let route = Route::from_code((i % 4 + 1) as i32);
    let node = ["测试出口 A", "DIRECT", "系统网络", "待确认"][route.index()];
    Flow {
        id: format!("cx-{i:05}"),
        route,
        app: format!("App-{}", i % 7),
        path: format!(r"C:\Apps\Tool_{}\sample.exe", i % 7),
        host: format!("server-{}.example", i % 17),
        ip: format!("203.0.113.{}", i % 19 + 1),
        port: format!("{}", 443 + i % 9),
        protocol: "TCP".into(),
        node: node.into(),
        chain: format!("入口 → {node}"),
        rule: format!("RULE,service-{}%", i % 11),
        bytes: Bytes {
            up: i as u64 % 13 + 10,
            down: i as u64 % 17 + 203,
        },
        start: t - 30,
        last: t,
    }
}
fn profiles(root: &Path, uid: &str) -> Result<()> {
    fs::write(
        root.join("profiles.yaml"),
        format!(
            "current: {uid}\nitems:\n- uid: a\n  url: https://a.invalid/plan\n- uid: b\n  url: https://b.invalid/plan\n"
        ),
    )?;
    Ok(())
}
fn balances(db: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = db.prepare("SELECT id,state FROM balances ORDER BY id")?;
    Ok(stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}
fn check(
    old: &Connection,
    store: &Store,
    t: i64,
    q: &Query,
    cache: &mut ReportCache,
) -> Result<()> {
    let expected = old::report(old, q, t)?;
    let found = cache.read(
        &store.db,
        &ReportRequest::new(q.clone(), t, store.revision.clone()),
    )?;
    assert_eq!(expected.totals, found.totals, "{q:?}");
    assert_eq!(expected.matched, found.matched, "{q:?}");
    assert_eq!(expected.points, found.points, "{q:?}");
    assert_eq!(expected.rows.len(), found.rows.len(), "{q:?}");
    for (a, b) in expected.rows.iter().zip(&found.rows) {
        assert_eq!(a, b, "{q:?}");
    }
    assert_eq!(&expected, &*found, "{q:?}");
    Ok(())
}

fn compare(root: &Path) -> Result<()> {
    let mut before = old::open(false)?;
    let mut oldplans = old::plans::Subscriptions::default();
    let mut plans = Subscriptions::default();
    let mut cache = ReportCache::default();
    let midnight = Local
        .with_ymd_and_hms(2026, 2, 1, 0, 0, 0)
        .unwrap()
        .timestamp();
    let path = root.join("new.sqlite3");
    // 同一份合成旧库既用于原版，也作为新版的起点，包括升级当分钟部分重叠的主键。
    for t in [midnight - 86400, midnight - 31] {
        let rows = (0..125).map(|i| long(i, t)).collect::<Vec<_>>();
        old::record(&mut before, t, &rows, &oldplans)?;
    }
    drop(before);
    fs::copy(root.join("Moliu/traffic.sqlite3"), &path)?;
    before = old::open(false)?;
    let mut store = Store::at(&path)?;
    let mut prev = String::new();
    for step in 0..73 {
        let t = midnight - 3 + step;
        if matches!(step, 0 | 2 | 5 | 19 | 62) {
            profiles(root, if matches!(step, 2 | 19) { "b" } else { "a" })?;
            oldplans.reload(root, &before);
            plans.reload(root, &store.db);
        }
        let mut rows = (0..321).map(|i| long(i, t)).collect::<Vec<_>>();
        rows.push(Flow {
            node: "另一个出口".into(),
            ..rows[0].clone()
        });
        rows.push(Flow {
            route: Route::Unknown,
            ..rows[0].clone()
        });
        rows.push(Flow {
            bytes: Bytes::default(),
            ..rows[1].clone()
        });
        rows.push(Flow {
            app: "后续元数据".into(),
            start: t - 500,
            ..rows[2].clone()
        });
        if step >= 60 {
            rows[7].app = "重命名".into();
        }
        let n = sum(&rows)[0].total();
        assert_eq!(oldplans.current(), plans.current());
        if plans.current() == Some(&prev) {
            plans.charge(Some(&prev), n);
            oldplans.charge(Some(&prev), n);
        }
        prev = plans.current().unwrap().to_string();
        old::record(&mut before, t, &rows, &oldplans)?;
        if step == 9 {
            store.db.execute_batch("CREATE TEMP TRIGGER deny BEFORE INSERT ON balances BEGIN SELECT RAISE(ABORT,'busy'); END;")?;
        }
        if step == 11 {
            store.db.execute_batch("DROP TRIGGER deny")?;
        }
        let result = store.sample(t, &rows, &mut plans);
        if step == 9 || step == 10 {
            assert!(result.is_err());
        } else {
            result?;
        }
        if step == 17 {
            drop(store);
            store = Store::at(&path)?;
            plans = Subscriptions::default();
            plans.reload(root, &store.db);
        }
        if matches!(step, 4 | 11 | 17 | 22 | 64 | 72) {
            store.flush()?;
            assert_eq!(balances(&before)?, balances(&store.db)?);
            check(
                &before,
                &store,
                t,
                &Query {
                    page: 2,
                    range: 2,
                    ..Default::default()
                },
                &mut cache,
            )?;
        }
    }
    let t = midnight + 69;
    let mut queries = 0;
    for range in 0..=5 {
        for page in 1..=3 {
            for filter in 0..=4 {
                let q = Query {
                    page,
                    range,
                    filter,
                    date: "2026-01-30".into(),
                    end_date: "2026-02-01".into(),
                    ..Default::default()
                };
                check(&before, &store, t, &q, &mut cache)?;
                queries += 1;
            }
        }
    }
    for column in [
        Column::Total,
        Column::Download,
        Column::Upload,
        Column::Last,
        Column::Name,
        Column::Address,
        Column::Node,
        Column::Route,
    ] {
        for ascending in [false, true] {
            for offset in 0..5 {
                let q = Query {
                    page: 2,
                    range: 2,
                    offset,
                    sort: SortKey { column, ascending },
                    ..Default::default()
                };
                check(&before, &store, t, &q, &mut cache)?;
                queries += 1;
            }
        }
    }
    for (term, list_term) in [
        ("TOOL_", "%"),
        ("sample.exe", "TCP"),
        ("203.0.113", "入口"),
        (" ", "443"),
        ("cdn", "%"),
        ("server-0", "service-0"),
        ("TCP\nC:", "tcp"),
        ("", ""),
    ] {
        for scope in [
            Scope::default(),
            Scope {
                app: "App-0".into(),
                ..Default::default()
            },
            Scope {
                host: "server-0.example".into(),
                ..Default::default()
            },
            Scope {
                node: "测试出口 A".into(),
                ..Default::default()
            },
            Scope {
                id: "cx-00000".into(),
                ..Default::default()
            },
        ] {
            let q = Query {
                page: 2,
                term: term.into(),
                list_term: list_term.into(),
                range: 2,
                scope,
                ..Default::default()
            };
            check(&before, &store, t, &q, &mut cache)?;
            queries += 1;
        }
    }
    old::clear(&before)?;
    store.clear()?;
    check(
        &before,
        &store,
        t,
        &Query {
            page: 2,
            range: 2,
            ..Default::default()
        },
        &mut cache,
    )?;
    assert_eq!(balances(&before)?, balances(&store.db)?);
    println!(
        "compare queries={queries} + 6 intermediate + clear; balances, restart, failure and legacy overlap passed"
    );
    Ok(())
}

struct Case {
    name: String,
    seconds: usize,
    flows: usize,
    history: usize,
    t: i64,
}
impl Case {
    fn new(name: String) -> Self {
        let (seconds, flows, history) = match name.as_str() {
            "steady" => (204, 24, 0),
            "repeat" => (203, 1, 0),
            "short" => (60, 1000, 0),
            "hidden" | "visible" | "past" => (18, 24, 48_000),
            "large" => (6, 24, 440_000),
            "restart" => (47, 12, 0),
            _ => panic!("unknown case"),
        };
        Self {
            name,
            seconds,
            flows,
            history,
            t: Local
                .with_ymd_and_hms(2026, 2, 2, 12, 0, 0)
                .unwrap()
                .timestamp(),
        }
    }
    fn query(&self) -> Query {
        Query {
            page: 2,
            range: i32::from(self.name == "past"),
            ..Default::default()
        }
    }
    fn batches(&self) -> impl Iterator<Item = (i64, Vec<Flow>)> + '_ {
        let count = if self.history > 0 { 20 } else { 0 };
        let start = self.t - if self.name == "past" { 86400 } else { 0 };
        (0..count).map(move |i| {
            let t = start - (count - i) as i64 * 60;
            let n = self.history / count;
            (t, (i * n..(i + 1) * n).map(|j| udp(j, t)).collect())
        })
    }
    fn frame(&self, i: usize) -> (i64, Vec<Flow>) {
        let t = self.t + i as i64;
        (
            t,
            (0..self.flows)
                .map(|j| {
                    if self.name == "short" {
                        udp(i * self.flows + j, t)
                    } else {
                        long(j, t)
                    }
                })
                .collect(),
        )
    }
    fn reopen(&self, i: usize) -> bool {
        self.name == "restart" && (i + 1) % 7 == 0
    }
}

fn baseline(c: &Case, root: &Path) -> Result<u64> {
    let start = begin();
    let mut db = old::open(false)?;
    let mut plans = old::plans::Subscriptions::default();
    plans.reload(root, &db);
    let mut tx = 0;
    for (t, rows) in c.batches() {
        old::record(&mut db, t, &rows, &plans)?;
        tx += 1;
    }
    let mut reports = 0;
    let mut from = String::new();
    for i in 0..c.seconds {
        let (t, rows) = c.frame(i);
        if plans.current() == Some(&from) {
            plans.charge(Some(&from), sum(&rows)[0].total());
        }
        from = plans.current().unwrap().into();
        old::record(&mut db, t, &rows, &plans)?;
        tx += 1;
        if c.history > 0 && i % 3 == 0 {
            std::hint::black_box(old::report(&db, &c.query(), t)?);
            reports += 1;
        }
        if c.reopen(i) {
            drop(db);
            db = old::open(false)?;
            plans = old::plans::Subscriptions::default();
            plans.reload(root, &db);
            from.clear();
        }
    }
    if c.name == "hidden" {
        std::hint::black_box(old::report(&db, &c.query(), c.t + c.seconds as i64)?);
        reports += 1;
    }
    drop(db);
    Ok(end("before", start, 0, reports, tx))
}

fn optimized(c: &Case, root: &Path) -> Result<u64> {
    let path = root.join("new.sqlite3");
    let start = begin();
    let mut store = Store::at(&path)?;
    let mut plans = Subscriptions::default();
    plans.reload(root, &store.db);
    for (t, rows) in c.batches() {
        store.sample(t, &rows, &mut plans)?;
        store.flush()?;
    }
    let (tx, rx) = mpsc::channel();
    let mut reviews = Reviews::new(&store, tx.clone());
    let mut state = State::default();
    let mut reports = 0;
    let visible = c.history > 0 && c.name != "hidden";
    if c.history > 0 {
        reviews.select(c.query());
        reviews.visible(visible);
    }
    let mut from = String::new();
    let mut journal = 0;
    let mut requested = None;
    let mut reused = 0;
    for i in 0..c.seconds {
        let (t, rows) = c.frame(i);
        if plans.current() == Some(&from) {
            plans.charge(Some(&from), sum(&rows)[0].total());
        }
        from = plans.current().unwrap().into();
        store.sample(t, &rows, &mut plans)?;
        reviews.refresh(&store, t, &mut state, "");
        if visible && requested != Some(store.revision.seq) {
            let Command::ReportReady(reply) = rx.recv_timeout(Duration::from_secs(90))? else {
                panic!()
            };
            let previous = state.report.clone();
            reviews.complete(&mut state, reply);
            if std::sync::Arc::ptr_eq(&previous, &state.report) {
                reused += 1;
            }
            assert_eq!(state.q, c.query());
            assert!(state.report.next);
            requested = Some(store.revision.seq);
            reports += 1;
        } else {
            assert!(rx.try_recv().is_err());
        }
        if c.reopen(i) {
            drop(reviews);
            store.shutdown()?;
            journal += store.journal_bytes();
            drop(store);
            store = Store::at(&path)?;
            reviews = Reviews::new(&store, tx.clone());
            plans = Subscriptions::default();
            plans.reload(root, &store.db);
            from.clear();
        }
    }
    if c.name == "hidden" {
        assert_eq!(reports, 0);
        reviews.visible(true);
        store.flush()?;
        reviews.refresh(&store, c.t + c.seconds as i64, &mut state, "");
        let Command::ReportReady(reply) = rx.recv_timeout(Duration::from_secs(90))? else {
            panic!()
        };
        reviews.complete(&mut state, reply);
        assert!(state.report.next);
        reports += 1;
    }
    drop(reviews);
    store.shutdown()?;
    journal += store.journal_bytes();
    let commits = store.revision.seq as usize;
    drop(store);
    assert_eq!(fs::metadata(root.join("new.sqlite3.pending"))?.len(), 0);
    let bytes = end("after", start, journal, reports, commits);
    println!("reused={reused}");
    assert_eq!(reused, if c.name == "past" { reports - 1 } else { 0 });
    Ok(bytes)
}

fn verify(root: &Path) -> Result<usize> {
    // 落盘、关闭、复开后逐行对照，计量窗口外才读回结果。
    let a = Connection::open(root.join("Moliu/traffic.sqlite3"))?;
    let b = Connection::open(root.join("new.sqlite3"))?;
    assert_eq!(balances(&a)?, balances(&b)?);
    let mut old = a.prepare("SELECT * FROM traffic ORDER BY bucket,id,route,node")?;
    let mut new=b.prepare("SELECT bucket,id,route,app,path,host,coalesce(ip,host),port,protocol,node,chain,rule,up,down,start,last
        FROM traffic_minute JOIN traffic_meta ON meta=key ORDER BY bucket,id,route,node")?;
    let mut left = old.query([])?;
    let mut right = new.query([])?;
    let mut count = 0;
    while let Some(row) = left.next()? {
        let actual = right.next()?.unwrap();
        for i in 0..16 {
            assert_eq!(
                row.get_ref(i)?,
                actual.get_ref(i)?,
                "row={count} column={i}"
            );
        }
        count += 1;
    }
    assert!(right.next()?.is_none());
    Ok(count)
}
#[test]
#[ignore = "只在一次性目录和独立进程中对比真实写入"]
fn measure_writes() -> Result<()> {
    let root = PathBuf::from(std::env::var_os("MOLIU_TEST_ROOT").unwrap());
    assert_eq!(root, std::env::current_dir()?);
    assert_eq!(
        root,
        PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap())
    );
    assert!(
        root.parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("write-test-")
    );
    assert!(!root.join("Moliu").exists());
    let name = std::env::var("MOLIU_CASE")?;
    if name == "compare" {
        return compare(&root);
    }
    let c = Case::new(name);
    profiles(&root, "a")?;
    instrument();
    println!(
        "{} SQLite={} seconds={} flows={} history={}",
        c.name,
        rusqlite::version(),
        c.seconds,
        c.flows,
        c.history
    );
    let a = baseline(&c, &root)?;
    let b = optimized(&c, &root)?;
    let count = verify(&root)?;
    println!(
        "rows={count} reduction={:.3}%",
        100.0 * (1.0 - b as f64 / a as f64)
    );
    assert!(b < a);
    Ok(())
}
