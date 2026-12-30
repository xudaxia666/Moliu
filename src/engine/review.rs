use super::{Command, State};
use crate::data::{FlushMode, Query, Report, ReportCache, ReportRequest, Store, committed_seq};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

pub struct Reply {
    generation: u64,
    seq: i64,
    result: Result<Arc<Report>>,
}

pub(crate) struct Reviews {
    query: Query,
    visible: bool,
    generation: Arc<AtomicU64>,
    // 演示库只在原连接中可见。真实历史使用独立的只读快照，分页和排序不占用采样线程。
    local: ReportCache,
    tx: Option<mpsc::Sender<ReportRequest>>,
    reader: Option<thread::JoinHandle<()>>,
    submitted: Option<i64>,
    last_attempt: i64,
    error: String,
}

fn read(db: &Connection, cache: &mut ReportCache, request: &ReportRequest) -> Result<Arc<Report>> {
    let tx = db.unchecked_transaction()?;
    let seq = committed_seq(&tx)?;
    ensure!(seq == request.revision.seq, "正在刷新报表");
    cache.read(&tx, request)
}
impl Reviews {
    pub fn new(store: &Store, reply: mpsc::Sender<Command>) -> Self {
        let mut reviews = Self {
            query: Default::default(),
            visible: false,
            generation: Default::default(),
            local: Default::default(),
            tx: None,
            reader: None,
            submitted: None,
            last_attempt: 0,
            error: String::new(),
        };
        if let Some(path) = store.db.path().filter(|s| !s.is_empty()).map(str::to_owned) {
            let (tx, rx) = mpsc::channel::<ReportRequest>();
            reviews.tx = Some(tx);
            reviews.reader = Some(thread::spawn(move || {
                let mut cache = ReportCache::default();
                let mut db = None;
                while let Ok(mut request) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        request = newer;
                    }
                    if !request.current() {
                        continue;
                    }
                    let result = (|| {
                        let conn = match &db {
                            Some(c) => c,
                            None => db.insert(Connection::open_with_flags(
                                &path,
                                OpenFlags::SQLITE_OPEN_READ_ONLY,
                            )?),
                        };
                        read(conn, &mut cache, &request)
                    })();
                    if request.current()
                        && reply
                            .send(Command::ReportReady(Reply {
                                generation: request.generation,
                                seq: request.revision.seq,
                                result,
                            }))
                            .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        reviews
    }
    pub fn invalidate(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.submitted = None;
        self.error.clear();
    }
    pub fn visible(&mut self, shown: bool) {
        if self.visible != shown {
            self.visible = shown;
            self.invalidate();
        }
    }
    pub fn select(&mut self, q: Query) {
        self.query = q;
        self.invalidate();
    }
    pub fn active(&self) -> bool {
        self.visible && (1..=3).contains(&self.query.page)
    }
    pub fn flush_mode(&self) -> FlushMode {
        if !self.visible {
            FlushMode::Tray
        } else if self.active() {
            FlushMode::Report
        } else {
            // 实时、订阅和设置均读取采样线程的最新状态。
            FlushMode::Live
        }
    }
    pub fn complete(&mut self, state: &mut State, reply: Reply) {
        if self.active() && self.generation.load(Ordering::Relaxed) == reply.generation {
            match reply.result {
                Ok(report) => {
                    state.report = report;
                    state.q = self.query.clone();
                    self.error.clear();
                }
                Err(e) if Some(reply.seq) == self.submitted => {
                    self.error = e.to_string();
                }
                Err(_) => {}
            }
        }
    }
    pub fn refresh(&mut self, store: &Store, t: i64, state: &mut State, warning: &str) {
        let seq = store.revision.seq;
        let retry = !self.error.is_empty() && t - self.last_attempt >= 3;
        if self.active() && (self.submitted != Some(seq) || retry) {
            self.submitted = Some(seq);
            self.last_attempt = t;
            let mut req = ReportRequest::new(self.query.clone(), t, store.revision.clone());
            req.generation = self.generation.load(Ordering::Relaxed);
            req.cancel = self.generation.clone();
            if let Some(tx) = &self.tx {
                if tx.send(req).is_err() {
                    self.error = "报表线程已停止".into();
                }
            } else {
                let result = read(&store.db, &mut self.local, &req);
                self.complete(
                    state,
                    Reply {
                        generation: req.generation,
                        seq,
                        result,
                    },
                );
            }
        } else if !(1..=3).contains(&self.query.page) && state.q != self.query {
            state.q = self.query.clone();
            state.report = Default::default();
        }
        state.error = if warning.is_empty() {
            self.error.clone()
        } else {
            warning.to_owned()
        };
    }
}
impl Drop for Reviews {
    fn drop(&mut self) {
        self.invalidate();
        self.tx.take();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
