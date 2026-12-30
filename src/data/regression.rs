use super::*;
use crate::engine::{Command, State, review::Reviews};
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".qa");
        fs::create_dir_all(&base).unwrap();
        let path = base.join(format!(
            "ledger-{}-{}-{}",
            std::process::id(),
            now(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn db(&self) -> PathBuf {
        self.0.join("traffic.sqlite3")
    }
    fn log(&self) -> PathBuf {
        self.0.join("traffic.sqlite3.pending")
    }
    fn open(&self) -> Store {
        Store::at(&self.db()).unwrap()
    }
    fn profiles(&self, plans: &mut Subscriptions, store: &Store, current: &str) {
        let file = self.0.join("profiles.yaml");
        let contents = format!(
            "current: {current}\nitems:\n- uid: a\n  url: https://a.invalid/plan\n  updated: 101\n  extra: {{upload: 20, download: 50, total: 2000}}\n- uid: b\n  url: https://b.invalid/plan\n  updated: 102\n  extra: {{upload: 3, download: 7, total: 1000}}"
        );
        fs::write(file, contents).unwrap();
        plans.reload(&self.0, &store.db);
        assert!(plans.error.is_empty());
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn flow(id: usize, t: i64) -> Flow {
    Flow {
        id: format!("udp-{id:05}"),
        app: "Player".into(),
        path: r"C:\Apps\Player.exe".into(),
        route: Route::from_code((id % 4 + 1) as i32),
        node: format!("节点 {}", id % 4),
        chain: "入口 → 出口".into(),
        host: format!("192.0.2.{}", id % 64),
        ip: format!("192.0.2.{}", id % 64),
        protocol: "UDP".into(),
        port: format!("{}", 1000 + id % 17),
        rule: "规则 %_".into(),
        start: t - 1,
        last: t,
        bytes: Bytes { up: 7, down: 13 },
    }
}
fn amount(store: &Store) -> u64 {
    totals(&store.db, 0, i64::MAX)
        .unwrap()
        .into_iter()
        .map(Bytes::total)
        .sum()
}
fn charged(store: &Store) -> i64 {
    store
        .db
        .query_row(
            "SELECT coalesce(sum(json_extract(state,'$.metered')),0) FROM balances WHERE id<>?",
            [ledger::COMMIT_KEY],
            |r| r.get(0),
        )
        .unwrap()
}
fn cached(cache: &mut ReportCache, store: &Store, q: &Query, t: i64) -> Arc<Report> {
    cache
        .read(
            &store.db,
            &ReportRequest::new(q.clone(), t, store.revision.clone()),
        )
        .unwrap()
}

#[test]
fn abrupt_process_exit_preserves_sqlite_wal_and_unmerged_frames() {
    const CHILD: &str = "MOLIU_CRASH_TEST";
    if let Some(path) = std::env::var_os(CHILD) {
        let path = PathBuf::from(path);
        assert_eq!(
            path.parent().unwrap(),
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".qa")
        );
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("ledger-")
        );
        assert!(!path.join("traffic.sqlite3").exists());
        let scratch = Scratch(path);
        let mut store = scratch.open();
        let mut plans = Subscriptions::default();
        scratch.profiles(&mut plans, &store, "a");
        let id = plans.current().unwrap().to_owned();
        // 第一次 30 帧已经提交，第二次在 29 帧后中断。
        for i in 0..59 {
            plans.charge(Some(&id), 20);
            store.sample(now(), &[flow(i, now())], &mut plans).unwrap();
        }
        assert_eq!((amount(&store), charged(&store)), (600, 600));
        // 不执行 Rust 析构、正常合并或 SQLite close。
        std::process::exit(42);
    }
    let scratch = Scratch::new();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "data::regression::abrupt_process_exit_preserves_sqlite_wal_and_unmerged_frames",
        ])
        .env(CHILD, &scratch.0)
        .output()
        .unwrap();
    assert_eq!(
        child.status.code(),
        Some(42),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    for _ in 0..2 {
        let store = scratch.open();
        assert_eq!((amount(&store), charged(&store)), (1180, 1180));
    }
}

#[test]
fn recover_synced_frames_once_and_discard_only_incomplete_tail() {
    let scratch = Scratch::new();
    let t = now();
    let mut store = scratch.open();
    let mut plans = Subscriptions::default();
    scratch.profiles(&mut plans, &store, "a");
    let id = plans.current().unwrap().to_owned();
    for i in 0..4 {
        plans.charge(Some(&id), 20);
        store.sample(t + i, &[flow(0, t + i)], &mut plans).unwrap();
        assert_eq!(amount(&store), 0);
        assert_eq!(charged(&store), 0);
        assert_eq!(
            store.live_totals(0).unwrap()[0].total(),
            20 * (i as u64 + 1)
        );
    }
    drop(store);
    let mut log = fs::read(scratch.log()).unwrap();
    // 模拟最后一帧被截断和提交成功后尚未来得及截断的两处崩溃点。
    log.truncate(log.len() - 7);
    fs::write(scratch.log(), &log).unwrap();
    let store = scratch.open();
    assert_eq!((amount(&store), charged(&store)), (60, 60));
    drop(store);
    fs::write(scratch.log(), &log).unwrap();
    let store = scratch.open();
    assert_eq!((amount(&store), charged(&store)), (60, 60));
    drop(store);
    assert_eq!(fs::metadata(scratch.log()).unwrap().len(), 0);
    let other = Scratch::new();
    drop(other.open());
    fs::write(other.log(), &log).unwrap();
    assert!(Store::at(&other.db()).is_err());
    assert_eq!(fs::read(other.log()).unwrap(), log);
}

#[test]
fn damaged_frame_does_not_publish_partial_history() {
    let scratch = Scratch::new();
    let mut store = scratch.open();
    let mut plans = Subscriptions::default();
    for i in 0..2 {
        store.sample(now(), &[flow(i, now())], &mut plans).unwrap();
    }
    drop(store);
    let mut bytes = fs::read(scratch.log()).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(scratch.log(), &bytes).unwrap();
    assert!(Store::at(&scratch.db()).is_err());
    assert_eq!(fs::read(scratch.log()).unwrap(), bytes);
    let db = Connection::open(scratch.db()).unwrap();
    assert_eq!(totals(&db, 0, i64::MAX).unwrap(), Totals::default());
}

#[test]
fn journal_error_commits_directly_and_both_failures_keep_the_queue() {
    let scratch = Scratch::new();
    let mut store = scratch.open();
    let t = now();
    let blocked = scratch.0.join("read-only");
    fs::write(&blocked, []).unwrap();
    let mut plans = Subscriptions::default();
    scratch.profiles(&mut plans, &store, "a");
    let id = plans.current().unwrap().to_owned();
    let original = store.swap_log_for_test(fs::File::open(&blocked).unwrap());
    plans.charge(Some(&id), 20);
    store.sample(t, &[flow(0, t)], &mut plans).unwrap();
    assert_eq!((amount(&store), charged(&store)), (20, 20));
    store.db.execute_batch("CREATE TEMP TRIGGER blocked BEFORE INSERT ON traffic_minute BEGIN SELECT RAISE(ABORT,'full'); END;").unwrap();
    plans.charge(Some(&id), 20);
    assert!(store.sample(t + 1, &[flow(0, t + 1)], &mut plans).is_err());
    assert_eq!((amount(&store), charged(&store)), (20, 20));
    drop(store.swap_log_for_test(original));
    // 数据库仍不可写，退出时只剩日志可用。恢复后余额和历史均各有两帧。
    store.shutdown().unwrap();
    drop(store);
    let store = scratch.open();
    assert_eq!((amount(&store), charged(&store)), (40, 40));
}

#[test]
fn failed_balance_write_rolls_back_rows_and_retries_without_double_charging() {
    let scratch = Scratch::new();
    let t = now();
    let mut store = scratch.open();
    store.set_mode(FlushMode::Report).unwrap();
    let mut plans = Subscriptions::default();
    scratch.profiles(&mut plans, &store, "a");
    store.db.execute_batch("CREATE TEMP TRIGGER blocked BEFORE INSERT ON balances BEGIN SELECT RAISE(ABORT,'busy'); END;").unwrap();
    for i in 0..6 {
        let id = plans.current().unwrap().to_owned();
        plans.charge(Some(&id), 20);
        assert_eq!(
            store.sample(t + i, &[flow(0, t + i)], &mut plans).is_err(),
            i >= 4
        );
        assert_eq!((amount(&store), charged(&store)), (0, 0));
    }
    assert!(store.clear().is_err());
    assert!(store.prune(1, None).is_err());
    store.db.execute_batch("DROP TRIGGER blocked").unwrap();
    store.sample(t + 6, &[], &mut plans).unwrap();
    assert_eq!((amount(&store), charged(&store)), (120, 120));
    let seq = store.revision.seq;
    for _ in 0..8 {
        store.sample(t + 7, &[], &mut plans).unwrap();
    }
    assert_eq!(store.revision.seq, seq);
    drop(store);
    let store = scratch.open();
    assert_eq!((amount(&store), charged(&store)), (120, 120));
}

#[test]
fn subscription_disappears_then_switches_without_losing_in_flight_charge() {
    let scratch = Scratch::new();
    let t = now();
    let mut store = scratch.open();
    let mut plans = Subscriptions::default();
    scratch.profiles(&mut plans, &store, "a");
    let a = plans.current().unwrap().to_owned();
    plans.charge(Some(&a), 20);
    store.sample(t, &[flow(0, t)], &mut plans).unwrap();
    fs::write(scratch.0.join("profiles.yaml"), "[").unwrap();
    plans.reload(&scratch.0, &store.db);
    assert!(plans.current().is_none());
    scratch.profiles(&mut plans, &store, "b");
    let b = plans.current().unwrap().to_owned();
    plans.charge(Some(&a), 20);
    plans.charge(Some(&b), 20);
    store
        .sample(t + 1, &[flow(0, t + 1), flow(1, t + 1)], &mut plans)
        .unwrap();
    scratch.profiles(&mut plans, &store, "a");
    plans.charge(Some(&a), 20);
    store.sample(t + 2, &[flow(0, t + 2)], &mut plans).unwrap();
    store.flush().unwrap();
    for (id, expected) in [(a, 40), (b, 20)] {
        let json: String = store
            .db
            .query_row("SELECT state FROM balances WHERE id=?", [id], |r| r.get(0))
            .unwrap();
        assert!(!json.contains(".invalid"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap()["metered"],
            expected
        );
    }
    store.sample(t + 3, &[flow(2, t)], &mut plans).unwrap();
    store.clear().unwrap();
    drop(store);
    let store = scratch.open();
    assert_eq!((amount(&store), charged(&store)), (0, 60));
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM traffic_meta", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn merged_keys_calendar_boundaries_backfill_and_pruning_invalidate_only_changed_data() {
    let scratch = Scratch::new();
    let mut store = scratch.open();
    store.set_mode(FlushMode::Report).unwrap();
    let mut plans = Subscriptions::default();
    let t = start_today(now()) + 3600;
    let mut cache = ReportCache::default();
    let mut q = Query {
        page: 2,
        range: 1,
        ..Default::default()
    };
    let mut rows = (0..210).map(|i| flow(i, t - 86400)).collect::<Vec<_>>();
    let mut same = rows[0].clone();
    same.node = "另一个出口".into();
    rows.push(same.clone());
    same.route = Route::Unknown;
    rows.push(same);
    store.sample(t - 86400, &rows, &mut plans).unwrap();
    store.flush().unwrap();
    let yesterday = cached(&mut cache, &store, &q, t);
    assert!(yesterday.next);
    assert_eq!(yesterday.matched, sum(&rows));
    let scans = cache.scans.len();
    for i in 0..5 {
        store.sample(t + i, &[flow(0, t + i)], &mut plans).unwrap();
    }
    assert!(Arc::ptr_eq(
        &yesterday,
        &cached(&mut cache, &store, &q, t + 5)
    ));
    assert_eq!(cache.scans.len(), scans);
    q.range = 2;
    let week = cached(&mut cache, &store, &q, t + 5);
    assert_eq!(week.rows[0].bytes.total(), 120);
    let scans = cache.scans.len();
    store.sample(t + 9, &[flow(0, t + 9)], &mut plans).unwrap();
    assert!(Arc::ptr_eq(&week, &cached(&mut cache, &store, &q, t + 9)));
    store.flush().unwrap();
    let new = cached(&mut cache, &store, &q, t + 10);
    assert_eq!(new.rows[0].bytes.total(), 140);
    assert_eq!(cache.scans.len(), scans + 1);
    assert_eq!(cache.scans.last().unwrap().0, t);
    store
        .sample(t + 60, &[flow(0, t + 60)], &mut plans)
        .unwrap();
    store.flush().unwrap();
    assert_eq!(
        cached(&mut cache, &store, &q, t + 61).rows[0].bytes.total(),
        160
    );
    store
        .sample(t - 86400, &[flow(0, t - 86400)], &mut plans)
        .unwrap();
    store.flush().unwrap();
    assert_eq!(
        cached(&mut cache, &store, &q, t + 62).rows[0].bytes.total(),
        180
    );
    store.prune(1, None).unwrap();
    assert_eq!(
        cached(&mut cache, &store, &q, t + 63).rows[0].bytes.total(),
        140
    );
    q.range = 1;
    assert!(cached(&mut cache, &store, &q, t).rows.is_empty());
    store.clear().unwrap();
    q.range = 2;
    assert!(cached(&mut cache, &store, &q, t).rows.is_empty());
}

#[test]
fn hidden_reader_skips_queries_then_resumes_same_page_and_filter() {
    let scratch = Scratch::new();
    let mut store = scratch.open();
    let (tx, rx) = mpsc::channel();
    let mut reviews = Reviews::new(&store, tx);
    let t = start_today(now()) + 7200;
    let mut state = State::default();
    let query = Query {
        page: 2,
        offset: 1,
        filter: 3,
        term: "player".into(),
        list_term: "%_".into(),
        ..Default::default()
    };
    reviews.select(query.clone());
    store.set_mode(reviews.flush_mode()).unwrap();
    let mut plans = Subscriptions::default();
    for i in 0..20 {
        let rows = (0..25).map(|n| flow(n + i * 25, t)).collect::<Vec<_>>();
        store.sample(t + i as i64, &rows, &mut plans).unwrap();
        reviews.refresh(&store, t, &mut state, "");
    }
    assert!(rx.try_recv().is_err());
    assert_eq!(amount(&store), 0);
    for i in 0..2 {
        reviews.visible(true);
        store.set_mode(reviews.flush_mode()).unwrap();
        assert_eq!(amount(&store), 10_000 + 20 * i as u64);
        reviews.refresh(&store, t, &mut state, "");
        let Command::ReportReady(reply) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!()
        };
        reviews.complete(&mut state, reply);
        assert_eq!(state.q, query);
        assert_eq!(state.report.rows.len(), 25 + i);
        assert_eq!(state.report.matched[2].total(), 2500 + 20 * i as u64);
        reviews.visible(false);
        store.set_mode(reviews.flush_mode()).unwrap();
        store
            .sample(t, &[flow(502 + i * 4, t)], &mut plans)
            .unwrap();
        reviews.refresh(&store, t, &mut state, "");
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn commit_cadence_changes_only_the_database_and_catches_up_on_shorter_limits() {
    let t = start_today(now()) + 3600;
    let mut plans = Subscriptions::default();
    let (tx, _) = mpsc::channel();
    for (visible, page, seconds) in [
        (false, 2, 30),
        (true, 0, 15),
        (true, 4, 15),
        (true, 5, 15),
        (true, 1, 5),
        (true, 2, 5),
        (true, 3, 5),
    ] {
        let mut store = Store::open(true).unwrap();
        let mut reviews = Reviews::new(&store, tx.clone());
        reviews.select(Query {
            page,
            ..Default::default()
        });
        reviews.visible(visible);
        store.set_mode(reviews.flush_mode()).unwrap();
        for i in 1..=seconds * 2 {
            store.sample(t + i, &[flow(0, t + i)], &mut plans).unwrap();
            assert_eq!(store.live_totals(t).unwrap()[0].total(), 20 * i as u64);
            assert_eq!(committed_seq(&store.db).unwrap(), i / seconds);
            assert_eq!(amount(&store), 20 * (i / seconds * seconds) as u64);
        }
    }
    let mut store = Store::open(true).unwrap();
    for _ in 0..19 {
        store.sample(t, &[flow(2, t)], &mut plans).unwrap();
    }
    assert_eq!(amount(&store), 0);
    store.set_mode(FlushMode::Live).unwrap();
    assert_eq!(amount(&store), 380);
    store.sample(t + 1, &[flow(2, t)], &mut plans).unwrap();
    store.set_mode(FlushMode::Report).unwrap();
    assert_eq!(amount(&store), 400);
    // 仅切换排序或筛选时保持已提交快照，不因连续输入退化成逐帧提交。
    store.sample(t + 2, &[flow(2, t)], &mut plans).unwrap();
    store.set_mode(FlushMode::Report).unwrap();
    assert_eq!(amount(&store), 400);
    store.shutdown().unwrap();
    assert_eq!(amount(&store), 420);
}

#[test]
fn large_batches_flush_early_without_dropping_rows_or_coalescing_ids() {
    let t = now();
    let mut plans = Subscriptions::default();
    let mut store = Store::open(true).unwrap();
    let rows = (0..8192).map(|i| flow(i, t)).collect::<Vec<_>>();
    store.sample(t, &rows[..8191], &mut plans).unwrap();
    assert_eq!(amount(&store), 0);
    store.sample(t, &rows[8191..], &mut plans).unwrap();
    assert_eq!(amount(&store), 8192 * 20);
    let count = store
        .db
        .query_row("SELECT count(*) FROM traffic_minute", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(count, 8192);
    let many = (0..1024)
        .map(|i| Flow {
            path: "x".repeat(8192),
            ..flow(i, t)
        })
        .collect::<Vec<_>>();
    store.sample(t, &many, &mut plans).unwrap();
    assert_eq!(amount(&store), (8192 + 1024) * 20);
    assert_eq!(store.revision.seq, 2);
}

#[test]
fn failed_marker_rolls_back_and_retries_even_after_a_short_early_flush() {
    let scratch = Scratch::new();
    let mut store = scratch.open();
    let t = now();
    let mut plans = Subscriptions::default();
    scratch.profiles(&mut plans, &store, "a");
    let id = plans.current().unwrap().to_owned();
    store
        .db
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER fail_seq BEFORE INSERT ON balances WHEN new.id='{}'
         BEGIN SELECT RAISE(IGNORE); END;",
            ledger::COMMIT_KEY
        ))
        .unwrap();
    plans.charge(Some(&id), 20);
    store.sample(t, &[flow(0, t)], &mut plans).unwrap();
    assert!(store.set_mode(FlushMode::Report).is_err());
    assert_eq!(
        (
            amount(&store),
            charged(&store),
            committed_seq(&store.db).unwrap()
        ),
        (0, 0, 0)
    );
    assert!(store.set_mode(FlushMode::Tray).is_err());
    store.db.execute_batch("DROP TRIGGER fail_seq").unwrap();
    store.sample(t + 1, &[], &mut plans).unwrap();
    assert_eq!(
        (amount(&store), charged(&store), store.revision.seq),
        (20, 20, 1)
    );
    drop(store);
    let store = scratch.open();
    assert_eq!(
        (amount(&store), charged(&store), store.revision.seq),
        (20, 20, 1)
    );
}

#[test]
fn full_pending_recovery_reconstructs_distinct_metadata_and_all_routes_across_minutes() {
    let scratch = Scratch::new();
    let mut store = scratch.open();
    let mut plans = Subscriptions::default();
    let t = start_today(now()) + 3599;
    let mut expected = Vec::new();
    for i in 0..29 {
        let mut f = flow(i, t + i as i64);
        f.id = format!("os:482:UDP:[2001:db8::1]:{}:203.0.113.9:81", i + 4096);
        f.path = r"C:\应用\工具 A\player.exe".into();
        f.ip = "2001:db8::9".into();
        f.host = "独立地址.example".into();
        f.chain = "入口\n→ 节点".into();
        f.start = t - 86400;
        f.bytes.down = 1_000_000_000 + i as u64;
        store
            .sample(f.last, std::slice::from_ref(&f), &mut plans)
            .unwrap();
        expected.push(f);
    }
    assert_eq!(amount(&store), 0);
    drop(store);
    let raw = fs::read(scratch.log()).unwrap();
    assert_eq!(&raw[..4], b"MOL2");
    let store = scratch.open();
    let mut q = Query {
        page: 2,
        ..Default::default()
    };
    q.sort = SortKey {
        column: Column::Download,
        ascending: true,
    };
    let r = report(&store.db, &q, t + 30).unwrap();
    assert_eq!(r.rows, expected);
    assert_eq!(r.matched, sum(&expected));
    assert_eq!(r.points[0], sum(&expected[..1]));
    assert_eq!(r.points[1], sum(&expected[1..]));
    drop(store);
    fs::write(scratch.log(), raw).unwrap();
    let store = scratch.open();
    assert_eq!(report(&store.db, &q, t + 30).unwrap(), r);
}

#[test]
fn intact_frame_from_wrong_position_cannot_rebind_dictionary_entries() {
    let scratch = Scratch::new();
    let t = now();
    let mut store = scratch.open();
    let mut plans = Subscriptions::default();
    for i in 0..3 {
        store.sample(t, &[flow(i, t)], &mut plans).unwrap();
    }
    drop(store);
    let data = fs::read(scratch.log()).unwrap();
    let next = |at: usize| {
        at + 44 + u64::from_le_bytes(data[at + 28..at + 36].try_into().unwrap()) as usize
    };
    let second = next(0);
    let third = next(second);
    let missing = [&data[..second], &data[third..]].concat();
    fs::write(scratch.log(), &missing).unwrap();
    assert!(Store::at(&scratch.db()).is_err());
    assert_eq!(fs::read(scratch.log()).unwrap(), missing);
    fs::write(scratch.log(), data).unwrap();
    assert_eq!(amount(&scratch.open()), 60);
}

#[test]
fn dictionary_advances_only_on_sync_and_recovers_after_a_failed_retry() {
    let scratch = Scratch::new();
    let mut store = scratch.open();
    let t = start_today(now()) + 3600;
    let mut plans = Subscriptions::default();
    scratch.profiles(&mut plans, &store, "a");
    let id = plans.current().unwrap().to_owned();
    let first = flow(0, t);
    let second = Flow {
        node: "仅在重试帧出现".into(),
        ..flow(4, t)
    };
    let third = Flow {
        node: second.node.clone(),
        ..flow(8, t)
    };
    plans.charge(Some(&id), 20);
    store
        .sample(t, std::slice::from_ref(&first), &mut plans)
        .unwrap();
    let blocked = scratch.0.join("read-only");
    fs::write(&blocked, []).unwrap();
    let original = store.swap_log_for_test(fs::File::open(&blocked).unwrap());
    store.db.execute_batch("CREATE TEMP TRIGGER full BEFORE INSERT ON traffic_minute BEGIN SELECT RAISE(ABORT,'full'); END;").unwrap();
    plans.charge(Some(&id), 20);
    assert!(
        store
            .sample(t + 1, std::slice::from_ref(&second), &mut plans)
            .is_err()
    );
    drop(store.swap_log_for_test(original));
    plans.charge(Some(&id), 20);
    assert!(
        store
            .sample(t + 2, std::slice::from_ref(&third), &mut plans)
            .is_err()
    );
    assert_eq!(amount(&store), 0);
    drop(store);
    let recovered = scratch.open();
    assert_eq!((amount(&recovered), charged(&recovered)), (60, 60));
    let q = Query {
        page: 2,
        ..Default::default()
    };
    assert_eq!(
        report(&recovered.db, &q, t).unwrap().rows,
        vec![first, second, third]
    );
    let mut loaded = Subscriptions::default();
    scratch.profiles(&mut loaded, &recovered, "a");
    assert_eq!(loaded.cards()[0].remains, plans.cards()[0].remains);
}
