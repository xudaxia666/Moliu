use crate::{Column, SortKey, model::*, subscription::Subscriptions};
use anyhow::{Result, anyhow, ensure};
use chrono::{DateTime, Datelike, Days, Local, NaiveDate, TimeZone};
use rusqlite::{Connection, OptionalExtension, params};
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
    pub sort: SortKey,
    pub offset: i32,
}
#[derive(Clone, Default)]
pub struct Report {
    pub totals: Totals,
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

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub font_size: UiFontSize,
    pub auto: bool,
    pub retention: i32,
    pub tray: bool,
    pub budget: u32,
    pub watch: String,
    pub spike: u32,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            font_size: UiFontSize::default(),
            auto: false,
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
pub fn open(memory: bool) -> Result<Connection> {
    let db = if memory {
        Connection::open_in_memory()?
    } else {
        Connection::open(directory()?.join("traffic.sqlite3"))?
    };
    db.busy_timeout(Duration::from_millis(1200))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA secure_delete=ON;
    CREATE TABLE IF NOT EXISTS traffic (
      bucket INTEGER NOT NULL, id TEXT NOT NULL, route INTEGER NOT NULL,
      app TEXT NOT NULL,path TEXT NOT NULL,host TEXT NOT NULL,ip TEXT NOT NULL,
      port TEXT NOT NULL,protocol TEXT NOT NULL,node TEXT NOT NULL,chain TEXT NOT NULL,
      rule TEXT NOT NULL,up INTEGER NOT NULL,down INTEGER NOT NULL,start INTEGER NOT NULL,last INTEGER NOT NULL,
      PRIMARY KEY (bucket,id,route,node)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS balances(id TEXT PRIMARY KEY,state TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS preferences(id INTEGER PRIMARY KEY,settings TEXT NOT NULL);")?;
    Ok(db)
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
            "INSERT OR REPLACE INTO preferences VALUES (1,?1)",
            [serde_json::to_string(self)?],
        )?;
        Ok(())
    }
}
pub fn record(db: &mut Connection, t: i64, rows: &[Flow], plans: &Subscriptions) -> Result<()> {
    // 明细和余量一起提交。分桶累加的是新增字节，不是反复写入连接的累计值。
    let tx = db.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO traffic VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
          ON CONFLICT(bucket,id,route,node) DO UPDATE SET up=up+excluded.up,down=down+excluded.down,
          start=min(start,excluded.start),last=excluded.last",
        )?;
        for f in rows.iter().filter(|f| f.bytes.total() > 0) {
            stmt.execute(params![
                t / 60 * 60,
                f.id,
                f.route as i32,
                f.app,
                f.path,
                f.host,
                f.ip,
                f.port,
                f.protocol,
                f.node,
                f.chain,
                f.rule,
                i64::try_from(f.bytes.up)?,
                i64::try_from(f.bytes.down)?,
                f.start,
                f.last
            ])?;
        }
    }
    plans.store(&tx)?;
    tx.commit()?;
    Ok(())
}
pub fn prune(db: &Connection, days: i32) -> Result<()> {
    db.execute(
        "DELETE FROM traffic WHERE bucket<?",
        [midnight(
            Local::now().date_naive() - Days::new(days.max(1) as u64 - 1),
        )?],
    )?;
    Ok(())
}
pub fn clear(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM traffic", [])?;
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    Ok(())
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
    let mut s = db.prepare_cached(
        "SELECT route,SUM(up),SUM(down) FROM traffic WHERE bucket>=? AND bucket<? GROUP BY route",
    )?;
    let mut r = s.query([start, end])?;
    while let Some(row) = r.next()? {
        stats[Route::from_code(row.get(0)?).index()] = Bytes {
            up: row.get::<_, i64>(1)? as u64,
            down: row.get::<_, i64>(2)? as u64,
        };
    }
    Ok(stats)
}
pub fn report(db: &Connection, q: &Query, t: i64) -> Result<Report> {
    let (first, end, days) = range(q, t)?;
    let mut result = Report {
        totals: totals(db, first, end)?,
        range_label: format!(
            "{} 至 {}",
            datetime(first, "%Y-%m-%d"),
            datetime(end - 1, "%Y-%m-%d")
        ),
        ..Default::default()
    };
    let step = if days > 1 { 86400 } else { 3600 };
    let count = if days > 1 {
        days
    } else {
        ((end - first) / 3600) as usize
    };
    let mut points = vec![Totals::default(); count];
    if q.page == 3 || q.page == 2 {
        let mut s=db.prepare_cached("SELECT (bucket-?1)/?3,route,sum(up),sum(down) FROM traffic WHERE bucket>=?1 AND bucket<?2 GROUP BY 1,2")?;
        let mut cursor = s.query(params![first, end, step])?;
        while let Some(row) = cursor.next()? {
            let i = row.get::<_, i64>(0)? as usize;
            let idx = Route::from_code(row.get(1)?).index();
            if let Some(pt) = points.get_mut(i) {
                pt[idx] = Bytes {
                    up: row.get::<_, i64>(2)? as u64,
                    down: row.get::<_, i64>(3)? as u64,
                };
            }
        }
        result.labels = (0..count)
            .map(|i| {
                datetime(
                    first + step * i as i64,
                    if days > 1 { "%m-%d" } else { "%H:%M" },
                )
            })
            .collect();
        result.points = points;
    }
    if q.page == 1 || q.page == 2 {
        let detail = q.page == 2;
        let grouping = if detail {
            "id,route,node"
        } else {
            "app,host,node,route"
        };
        let sort = match q.sort.column {
            Column::Download => "sum(down)",
            Column::Upload => "sum(up)",
            Column::Last => "max(last)",
            Column::Name => "app COLLATE NOCASE",
            Column::Address => "host COLLATE NOCASE",
            Column::Route => "route",
            Column::Node => "node COLLATE NOCASE",
            _ => "sum(down)+sum(up)",
        };
        let direction = if q.sort.ascending { "ASC" } else { "DESC" };
        // 两个条件取交集。对整个日期范围筛选、排序以后再分页，行数相等时保证翻页顺序稳定。
        let fields = "lower(app || char(10) || host || char(10) || node || char(10) || ip || char(10) || rule || char(10) || chain || char(10) || protocol || char(10) || path || char(10) || port)";
        // 排序和分组只来自内部固定枚举。用户输入按字面值查找，不作为 SQL 模式。
        let sql=format!("SELECT id,route,app,path,host,ip,port,protocol,node,chain,rule,sum(up),sum(down),min(start),max(last)
          FROM traffic WHERE bucket>=?1 AND bucket<?2 AND (?3=0 OR route=?3)
          AND (?4='' OR instr({fields},?4)>0)
          AND (?5='' OR instr({fields},?5)>0)
          GROUP BY {grouping} ORDER BY {sort} {direction},id,route,node LIMIT ?6 OFFSET ?7");
        let mut stmt = db.prepare_cached(&sql)?;
        let cursor = stmt.query_map(
            params![
                first,
                end,
                if detail { q.filter } else { 0 },
                if detail {
                    q.term.trim().to_lowercase()
                } else {
                    String::new()
                },
                if detail {
                    q.list_term.trim().to_lowercase()
                } else {
                    String::new()
                },
                if detail { 101 } else { -1 },
                if detail { q.offset.max(0) * 100 } else { 0 }
            ],
            |r| {
                Ok(Flow {
                    id: r.get(0)?,
                    route: Route::from_code(r.get(1)?),
                    app: r.get(2)?,
                    path: r.get(3)?,
                    host: r.get(4)?,
                    ip: r.get(5)?,
                    port: r.get(6)?,
                    protocol: r.get(7)?,
                    node: r.get(8)?,
                    chain: r.get(9)?,
                    rule: r.get(10)?,
                    bytes: Bytes {
                        up: r.get::<_, i64>(11)? as u64,
                        down: r.get::<_, i64>(12)? as u64,
                    },
                    start: r.get(13)?,
                    last: r.get(14)?,
                })
            },
        )?;
        result.rows = cursor.collect::<rusqlite::Result<Vec<_>>>()?;
        if detail && result.rows.len() > 100 {
            result.rows.pop();
            result.next = true;
        }
    }
    Ok(result)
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
        for px in [13, 14, 16, 18] {
            settings.font_size = UiFontSize::from(px);
            settings.save(&db).unwrap();
            let saved = Settings::load(&db).unwrap();
            assert_eq!(i32::from(saved.font_size), px);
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
        assert_eq!(next.rows[4].id, "conn-001");
        q.offset = 0;
        q.list_term = " ALPHA-001 ".into();
        let matches = report(&db, &q, t).unwrap();
        assert_eq!(matches.rows.len(), 1);
        assert_eq!(matches.rows[0].id, "conn-001");
        assert_eq!(matches.totals, page.totals);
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
        clear(&db).unwrap();
        assert!(report(&db, &q, t).unwrap().rows.is_empty());
    }
}
