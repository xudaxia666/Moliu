#[cfg(test)]
use crate::{Column, subscription::Subscriptions};
use crate::{SortKey, model::*};
use anyhow::{Result, anyhow, ensure};
use chrono::{DateTime, Datelike, Days, Local, NaiveDate, TimeZone};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query {
    pub page: i32,
    pub range: i32,
    pub date: String,
    pub end_date: String,
    pub term: String,
    pub list_term: String,
    pub filter: i32,
    pub scope: Scope,
    pub sort: SortKey,
    pub offset: i32,
}
/// 来源页提供的字段需精确匹配，不能与两个模糊搜索词混用。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scope {
    pub app: String,
    pub host: String,
    pub node: String,
    pub id: String,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub totals: Totals,
    pub matched: Totals,
    pub days: Vec<String>,
    pub rows: Vec<Flow>,
    pub points: Vec<Totals>,
    pub labels: Vec<String>,
    pub next: bool,
    pub range_label: String,
}
/// 与墨影一致，保存 96 DPI 下的正文像素值，不保存可能变化的选项序号。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(from = "i32", into = "i32")]
#[repr(i32)]
pub enum UiFontSize {
    Small = 13,
    #[default]
    Standard = 14,
    Large = 16,
    ExtraLarge = 18,
}
impl From<i32> for UiFontSize {
    fn from(px: i32) -> Self {
        match px {
            13 => Self::Small,
            16 => Self::Large,
            18 => Self::ExtraLarge,
            _ => Self::Standard,
        }
    }
}
impl From<UiFontSize> for i32 {
    fn from(size: UiFontSize) -> Self {
        size as i32
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Appearance {
    #[default]
    #[serde(rename = "qingchuan")]
    Qingchuan,
    #[serde(rename = "night")]
    Night,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    pub font_size: UiFontSize,
    pub auto: bool,
    pub check_updates: bool,
    pub retention: i32,
    pub tray: bool,
    pub budget: u32,
    pub watch: String,
    pub spike: u32,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            font_size: UiFontSize::default(),
            auto: false,
            check_updates: true,
            retention: 30,
            tray: true,
            budget: 0,
            watch: String::new(),
            spike: 0,
        }
    }
}
pub fn directory() -> Result<PathBuf> {
    let dir =
        PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or_else(|| anyhow!("缺少本地数据目录"))?)
            .join("Moliu");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}
fn initialize(db: &Connection) -> Result<()> {
    db.busy_timeout(Duration::from_millis(1200))?;
    // 合并提交成功后才能截断已同步的增量日志。WAL 要先完成自身的耐久提交。
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;
    BEGIN IMMEDIATE;
    CREATE TABLE IF NOT EXISTS traffic (
      bucket INTEGER NOT NULL, id TEXT NOT NULL, route INTEGER NOT NULL,
      app TEXT NOT NULL,path TEXT NOT NULL,host TEXT NOT NULL,ip TEXT NOT NULL,
      port TEXT NOT NULL,protocol TEXT NOT NULL,node TEXT NOT NULL,chain TEXT NOT NULL,
      rule TEXT NOT NULL,up INTEGER NOT NULL,down INTEGER NOT NULL,start INTEGER NOT NULL,last INTEGER NOT NULL,
      PRIMARY KEY (bucket,id,route,node)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS balances(id TEXT PRIMARY KEY,state TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS preferences(id INTEGER PRIMARY KEY,settings TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS traffic_meta(
      key INTEGER PRIMARY KEY,app TEXT NOT NULL,path TEXT NOT NULL,protocol TEXT NOT NULL,
      chain TEXT NOT NULL,rule TEXT NOT NULL,UNIQUE(app,path,protocol,chain,rule));
    CREATE TABLE IF NOT EXISTS traffic_minute(
      bucket INTEGER NOT NULL,id TEXT NOT NULL,route INTEGER NOT NULL,node TEXT NOT NULL,
      meta INTEGER NOT NULL,host TEXT NOT NULL,ip TEXT,port TEXT NOT NULL,
      up INTEGER NOT NULL,down INTEGER NOT NULL,start INTEGER NOT NULL,last INTEGER NOT NULL,
      PRIMARY KEY(bucket,id,route,node)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS ingest(
      id INTEGER PRIMARY KEY,origin BLOB NOT NULL,seq INTEGER NOT NULL);
    INSERT OR IGNORE INTO ingest VALUES(1,randomblob(16),0);
    COMMIT;")?;
    Ok(())
}
impl Settings {
    pub fn load(db: &Connection) -> Result<Self> {
        let s: Option<String> = db
            .query_row("SELECT settings FROM preferences WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(s.map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default())
    }
    pub fn save(&self, db: &Connection) -> Result<()> {
        ensure!(
            (1..=365).contains(&self.retention),
            "保留天数须在 1 至 365 之间"
        );
        ensure!(
            self.watch.len() <= 253 && !self.watch.contains(['/', ':', '?', ' ']),
            "请输入单个域名，不要包含协议或路径"
        );
        db.execute(
            "INSERT INTO preferences VALUES (1,?1) ON CONFLICT(id) DO UPDATE SET settings=excluded.settings WHERE settings!=excluded.settings",
            [serde_json::to_string(self)?],
        )?;
        Ok(())
    }
}
fn cutoff(days: i32) -> Result<i64> {
    midnight(Local::now().date_naive() - Days::new(days.max(1) as u64 - 1))
}
fn midnight(date: NaiveDate) -> Result<i64> {
    let dt = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow!("时间无效"))?;
    Ok(Local
        .from_local_datetime(&dt)
        .earliest()
        .ok_or_else(|| anyhow!("本地时区无法解析此日期"))?
        .timestamp())
}
pub fn start_today(t: i64) -> i64 {
    midnight(
        DateTime::from_timestamp(t, 0)
            .unwrap()
            .with_timezone(&Local)
            .date_naive(),
    )
    .unwrap_or(t)
}
fn range(q: &Query, t: i64) -> Result<(i64, i64, usize)> {
    let today = DateTime::from_timestamp(t, 0)
        .unwrap()
        .with_timezone(&Local)
        .date_naive();
    let (first, last) = match q.range {
        1 => (today - Days::new(1), today - Days::new(1)),
        2 => (today - Days::new(6), today),
        3 => (today - Days::new(29), today),
        4 => (today.with_day(1).unwrap(), today),
        5 => {
            let parse = |v: &str| {
                NaiveDate::parse_from_str(v.trim(), "%Y-%m-%d")
                    .map_err(|_| anyhow!("日期请用 YYYY-MM-DD 格式"))
            };
            let (a, b) = (parse(&q.date)?, parse(&q.end_date)?);
            ensure!(
                a <= b && b <= today && (b - a).num_days() < 366,
                "请选择不超过 366 天且不晚于今天的日期范围"
            );
            (a, b)
        }
        _ => (today, today),
    };
    Ok((
        midnight(first)?,
        midnight(last + Days::new(1))?,
        (last - first).num_days() as usize + 1,
    ))
}
pub fn totals(db: &Connection, start: i64, end: i64) -> Result<Totals> {
    let mut stats = Totals::default();
    for table in ["traffic", "traffic_minute"] {
        let mut stmt = db.prepare_cached(&format!(
            "SELECT route, up, down FROM {table} WHERE bucket>=? AND bucket<?"
        ))?;
        let mut cursor = stmt.query([start, end])?;
        while let Some(row) = cursor.next()? {
            stats[Route::from_code(row.get(0)?).index()] += Bytes {
                up: row.get::<_, i64>(1)? as u64,
                down: row.get::<_, i64>(2)? as u64,
            };
        }
    }
    Ok(stats)
}

mod ledger;
#[cfg(all(test, moliu_measure))]
mod measure;
#[cfg(test)]
mod regression;
mod reports;
pub use ledger::{FlushMode, Store, committed_seq};
pub use reports::{ReportCache, ReportRequest};

#[cfg(test)]
fn open(memory: bool) -> Result<Connection> {
    assert!(memory);
    let db = Connection::open_in_memory()?;
    initialize(&db)?;
    Ok(db)
}
#[cfg(test)]
fn record(db: &mut Connection, t: i64, rows: &[Flow], plans: &Subscriptions) -> Result<()> {
    let tx = db.transaction()?;
    ledger::insert_sample(&tx, t, rows)?;
    plans.store(&tx)?;
    tx.commit()?;
    Ok(())
}
#[cfg(test)]
fn report(db: &Connection, q: &Query, t: i64) -> Result<Report> {
    let mut cache = reports::ReportCache::default();
    Ok((*cache.read(db, &ReportRequest::new(q.clone(), t, Default::default()))?).clone())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ui_font_size_loads_old_preferences_and_round_trips_logical_pixels() {
        let db = open(true).unwrap();
        db.execute("INSERT INTO preferences VALUES(1,?)", [r#"{"retention":90,"tray":false,"auto":true,"budget":55,"watch":"example.org","spike":8}"#]).unwrap();
        let mut settings = Settings::load(&db).unwrap();
        assert_eq!(settings.font_size, UiFontSize::Standard);
        assert_eq!(settings.appearance, Appearance::Qingchuan);
        assert!(settings.check_updates);
        settings.check_updates = false;
        settings.appearance = Appearance::Night;
        for px in [13, 14, 16, 18] {
            settings.font_size = UiFontSize::from(px);
            settings.save(&db).unwrap();
            let saved = Settings::load(&db).unwrap();
            assert_eq!(i32::from(saved.font_size), px);
            assert!(!saved.check_updates);
            assert_eq!((saved.retention, saved.tray, saved.auto), (90, false, true));
            assert_eq!(
                (saved.budget, saved.spike, saved.watch.as_str()),
                (55, 8, "example.org")
            );
        }
        assert_eq!(
            serde_json::from_str::<UiFontSize>("99").unwrap(),
            UiFontSize::Standard
        );
    }

    #[test]
    fn detail_search_and_numeric_order_precede_pagination() {
        let mut db = open(true).unwrap();
        let t = now();
        let mut rows = (1..=105)
            .map(|i| Flow {
                id: format!("conn-{i:03}"),
                route: Route::Proxy,
                app: "Toolbox".into(),
                host: format!("alpha-{i:03}.example"),
                node: "日本专线".into(),
                port: "8443".into(),
                rule: "service".into(),
                bytes: Bytes {
                    down: i * 1024,
                    up: 110 - i,
                },
                last: t - i as i64,
                start: t - 500,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        // 两个关键词必须同时命中一条记录，另一走向的同域名记录不能进入筛选结果。
        rows.push(Flow {
            route: Route::Direct,
            id: "other-route".into(),
            ..rows[0].clone()
        });
        rows.push(Flow {
            app: "another".into(),
            id: "other-app".into(),
            ..rows[0].clone()
        });
        record(&mut db, t, &rows, &Subscriptions::default()).unwrap();
        let mut q = Query {
            page: 2,
            term: "TOOL".into(),
            filter: 1,
            sort: SortKey {
                column: Column::Download,
                ascending: false,
            },
            ..Default::default()
        };
        let page = report(&db, &q, t).unwrap();
        assert!(page.next);
        assert_eq!(page.rows.len(), 100);
        assert_eq!(page.rows[0].id, "conn-105");
        q.offset = 1;
        let next = report(&db, &q, t).unwrap();
        assert_eq!(next.rows.len(), 5);
        assert_eq!(next.matched, page.matched);
        assert_eq!(
            page.matched[0].total(),
            rows[..105].iter().map(|r| r.bytes.total()).sum::<u64>()
        );
        assert_eq!(page.matched[1].total(), 0);
        assert_eq!(next.rows[4].id, "conn-001");
        q.offset = 0;
        q.list_term = " ALPHA-001 ".into();
        let matches = report(&db, &q, t).unwrap();
        assert_eq!(matches.rows.len(), 1);
        assert_eq!(matches.rows[0].id, "conn-001");
        assert_eq!(matches.totals, page.totals);
        assert_eq!(matches.matched[0], rows[0].bytes);
        assert_eq!(
            matches.points.iter().map(|p| p[0].total()).sum::<u64>(),
            rows[0].bytes.total()
        );
        q.list_term = "%".into();
        assert!(report(&db, &q, t).unwrap().rows.is_empty());
        q.list_term = "8443".into();
        q.sort.ascending = true;
        assert_eq!(report(&db, &q, t).unwrap().rows[0].id, "conn-001");
        q.sort.column = Column::Address;
        assert_eq!(report(&db, &q, t).unwrap().rows[0].id, "conn-001");
        q.sort.column = Column::Upload;
        assert_eq!(report(&db, &q, t).unwrap().rows[0].id, "conn-105");
    }

    #[test]
    fn exact_scope_keeps_the_origin_and_recomputes_filtered_totals() {
        let t = now();
        let mut db = open(true).unwrap();
        let base = Flow {
            app: "Chrome".into(),
            host: "github.com".into(),
            node: "香港 01".into(),
            route: Route::Proxy,
            id: "a".into(),
            bytes: Bytes { down: 82, up: 5 },
            start: t,
            last: t,
            ..Default::default()
        };
        let rows = [
            base.clone(),
            Flow {
                id: "b".into(),
                app: "Code".into(),
                bytes: Bytes { down: 530, up: 50 },
                ..base.clone()
            },
            Flow {
                id: "c".into(),
                host: "api.github.com".into(),
                ..base.clone()
            },
            Flow {
                id: "d".into(),
                node: "香港 02".into(),
                ..base.clone()
            },
            Flow {
                id: "a".into(),
                node: "日本 03".into(),
                ..base.clone()
            },
        ];
        record(&mut db, t, &rows, &Subscriptions::default()).unwrap();
        let mut q = Query {
            page: 2,
            filter: 1,
            scope: Scope {
                app: base.app,
                host: base.host,
                node: base.node,
                id: String::new(),
            },
            ..Default::default()
        };
        let focused = report(&db, &q, t).unwrap();
        assert_eq!(focused.rows.len(), 1);
        assert_eq!(focused.matched[0].total(), 87);
        q.scope.app.clear();
        let both = report(&db, &q, t).unwrap();
        assert_eq!(both.matched[0].total(), 667);
        assert_eq!(both.rows.len(), 2);
        q.scope.id = "a".into();
        assert_eq!(report(&db, &q, t).unwrap().matched[0].total(), 87);
        q.list_term = "Code".into();
        assert_eq!(report(&db, &q, t).unwrap().matched, Totals::default());
    }
    #[test]
    fn persistence_ranges_and_filter() {
        let mut db = open(true).unwrap();
        let t = now();
        let mut flows = vec![];
        for i in 1..=4 {
            flows.push(Flow {
                id: i.to_string(),
                route: Route::from_code(i),
                app: "A".into(),
                bytes: Bytes {
                    up: i as u64,
                    down: 100,
                },
                host: "t.example".into(),
                start: t,
                last: t,
                ..Default::default()
            });
        }
        let plans = Subscriptions::default();
        record(&mut db, t, &flows, &plans).unwrap();
        record(&mut db, t, &flows, &plans).unwrap();
        record(&mut db, t - 86400, &flows, &plans).unwrap();
        let q = Query {
            page: 2,
            filter: 3,
            term: "T.eX".into(),
            ..Default::default()
        };
        let result = report(&db, &q, t).unwrap();
        assert_eq!(result.totals.map(Bytes::total), [202, 204, 206, 208]);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].bytes.up, 6);
        let week = report(
            &db,
            &Query {
                page: 3,
                range: 2,
                ..Default::default()
            },
            t,
        )
        .unwrap();
        assert_eq!(week.points.len(), 7);
        assert_eq!(week.totals[0].total(), 303);
        ledger::remove_before(&db, None).unwrap();
        assert!(report(&db, &q, t).unwrap().rows.is_empty());
    }
}
