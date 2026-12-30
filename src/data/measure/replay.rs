// 由两个版本的测试模块分别编译，确保负载、报告触发时点、重开与最终关闭的计数范围相同。
pub(super) fn replay(c: &Case, root: &Path, name: &str) -> Result<u64> {
    let path = root.join(format!("{name}.sqlite3"));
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
    let reporting = c.history > 0 || c.name == "report";
    let visible = reporting && c.name != "hidden";
    if reporting {
        reviews.select(c.query());
    }
    reviews.visible(visible || c.name == "live");
    apply_mode(&mut store, &reviews)?;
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
            assert_eq!(state.report.next, c.history > 100);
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
        apply_mode(&mut store, &reviews)?;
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
    assert_eq!(
        fs::metadata(root.join(format!("{name}.sqlite3.pending")))?.len(),
        0
    );
    let bytes = end(name, start, journal, reports, commits);
    println!("reused={reused}");
    assert_eq!(reused, if c.name == "past" { reports - 1 } else { 0 });
    Ok(bytes)
}
