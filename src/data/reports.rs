use super::{Query, Report, ledger::Revision, range};
use crate::{Column, SortKey, model::*};
use anyhow::{Result, ensure};
use rusqlite::{Connection, Row, ToSql, params};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering as AtomicOrder},
    },
};

pub struct ReportRequest {
    pub q: Query,
    pub t: i64,
    pub revision: Revision,
    pub generation: u64,
    pub cancel: Arc<AtomicU64>,
}
impl ReportRequest {
    pub fn new(q: Query, t: i64, revision: Revision) -> Self {
        Self {
            q,
            t,
            revision,
            generation: 0,
            cancel: Default::default(),
        }
    }
    pub fn current(&self) -> bool {
        self.cancel.load(AtomicOrder::Relaxed) == self.generation
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Period {
    first: i64,
    end: i64,
    days: usize,
    step: i64,
    count: usize,
}
impl Period {
    fn new(q: &Query, t: i64) -> Result<Self> {
        let (first, end, days) = range(q, t)?;
        Ok(Self {
            first,
            end,
            days,
            step: if days > 1 { 86400 } else { 3600 },
            count: if days > 1 {
                days
            } else {
                ((end - first) / 3600) as usize
            },
        })
    }
    fn label(&self, i: usize, format: &str) -> String {
        datetime(self.first + self.step * i as i64, format)
    }
}

struct Cached {
    query: Query,
    period: Period,
    seq: i64,
    report: Arc<Report>,
}
struct Prefix {
    query: Query,
    period: Period,
    until: i64,
    seq: i64,
    stable: Groups,
}
#[derive(Default)]
pub struct ReportCache {
    ready: VecDeque<Cached>,
    prefix: Option<Prefix>,
    #[cfg(test)]
    pub scans: Vec<(i64, i64)>,
}

impl ReportCache {
    pub fn read(&mut self, db: &Connection, req: &ReportRequest) -> Result<Arc<Report>> {
        let q = &req.q;
        let p = Period::new(q, req.t)?;
        let rev = &req.revision;
        // 完整查询（含分页、下钻及两个搜索词）和解析后的日历边界必须同时相同。
        self.ready.retain_mut(|c| {
            if rev.unchanged(c.seq, c.period.first, c.period.end) {
                c.seq = rev.seq;
                true
            } else {
                false
            }
        });
        if let Some(i) = self
            .ready
            .iter()
            .position(|c| c.query == *q && c.period == p)
        {
            let hit = self.ready.remove(i).unwrap();
            let result = hit.report.clone();
            self.ready.push_front(hit);
            return Ok(result);
        }
        let mut key = q.clone();
        key.offset = 0;
        let split = (req.t / 60 * 60).clamp(p.first, p.end);
        // 已封口的分钟保留聚合与排序索引。补记、时钟回拨、清空或裁剪涉及旧区间就重建。
        // 先取出再修改，查询失败或被取消时不留下算到一半的前缀。
        let mut prefix = self
            .prefix
            .take()
            .filter(|c| {
                c.query == key
                    && c.period == p
                    && c.until <= split
                    && rev.unchanged(c.seq, p.first, c.until)
            })
            .unwrap_or_else(|| Prefix {
                query: key,
                period: p,
                until: p.first,
                seq: rev.seq,
                stable: Groups::new(p),
            });
        if prefix.until < split {
            #[cfg(test)]
            self.scans.push((prefix.until, split));
            prefix.stable.scan(db, req, p, prefix.until, split)?;
            prefix.stable.sort(&q.sort);
            prefix.until = split;
        }
        prefix.seq = rev.seq;
        let mut tail = Groups::new(p);
        if split < p.end {
            #[cfg(test)]
            self.scans.push((split, p.end));
            tail.scan(db, req, p, split, p.end)?;
        }
        ensure!(req.current(), "报表请求已取消");
        let result = Arc::new(prefix.stable.finish(db, q, p, tail)?);
        self.prefix = Some(prefix);
        // 明细只保留可见页。大量域名的完整排行只让当前界面持有，避免缓存多份宽行。
        if result.rows.len() <= 4096 {
            self.ready.push_front(Cached {
                query: q.clone(),
                period: p,
                seq: rev.seq,
                report: result.clone(),
            });
            self.ready.truncate(8);
        }
        Ok(result)
    }
}

// 明细按 (id,route,node)，排行按 (app,host,route,node)。字段分别比较，不拼接有歧义的文本键。
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    name: Box<str>,
    host: Option<Box<str>>,
    route: Route,
    node: Arc<str>,
}
struct Item {
    key: Arc<Key>,
    bucket: i64,
    bytes: Bytes,
    start: i64,
    last: i64,
    // 明细只需当前排序列与代表行主键，等翻页完成后再取路径、规则等大字段。
    text: Option<Box<str>>,
    rank: Option<Box<Flow>>,
}
impl Item {
    fn id(&self) -> &str {
        self.rank.as_ref().map_or(&self.key.name, |f| &f.id)
    }
    fn compare(&self, other: &Self, sort: &SortKey) -> Ordering {
        let main = match sort.column {
            Column::Download => self.bytes.down.cmp(&other.bytes.down),
            Column::Upload => self.bytes.up.cmp(&other.bytes.up),
            Column::Last => self.last.cmp(&other.last),
            Column::Name | Column::Address | Column::Node => self.text.cmp(&other.text),
            Column::Route => self.key.route.cmp(&other.key.route),
            _ => self.bytes.total().cmp(&other.bytes.total()),
        };
        (if sort.ascending { main } else { main.reverse() })
            .then_with(|| {
                (self.id(), self.key.route, &self.key.node).cmp(&(
                    other.id(),
                    other.key.route,
                    &other.key.node,
                ))
            })
            .then_with(|| (&self.key.name, &self.key.host).cmp(&(&other.key.name, &other.key.host)))
    }
    fn absorb(&mut self, other: &Self) {
        self.bytes += other.bytes;
        self.start = self.start.min(other.start);
        // 旧查询的裸列取 max(last) 对应的第一条。两张表读出的先后不能改变并列结果。
        if other.last > self.last
            || (other.last == self.last && (other.bucket, other.id()) < (self.bucket, self.id()))
        {
            self.bucket = other.bucket;
            self.last = other.last;
            self.rank = other.rank.clone();
            self.text = other.text.clone();
        }
    }
    fn flow(&self, db: &Connection) -> Result<Flow> {
        let mut f = if let Some(rank) = &self.rank {
            (**rank).clone()
        } else {
            let mut stmt = db.prepare_cached(
                "SELECT app,path,host,ip,port,protocol,chain,rule FROM traffic
                 WHERE bucket=?1 AND id=?2 AND route=?3 AND node=?4 UNION ALL
                 SELECT app,path,host,coalesce(ip,host),port,protocol,chain,rule
                 FROM traffic_minute JOIN traffic_meta ON meta=key
                 WHERE bucket=?1 AND id=?2 AND route=?3 AND node=?4",
            )?;
            stmt.query_row(
                params![
                    self.bucket,
                    self.id(),
                    self.key.route as i32,
                    &*self.key.node
                ],
                |r| fields(r, 0, self.id(), self.key.route, &self.key.node),
            )?
        };
        f.bytes = self.bytes;
        f.start = self.start;
        f.last = self.last;
        Ok(f)
    }
}
fn fields(r: &Row<'_>, i: usize, id: &str, route: Route, node: &str) -> rusqlite::Result<Flow> {
    Ok(Flow {
        id: id.into(),
        route,
        node: node.into(),
        app: r.get(i)?,
        path: r.get(i + 1)?,
        host: r.get(i + 2)?,
        ip: r.get(i + 3)?,
        port: r.get(i + 4)?,
        protocol: r.get(i + 5)?,
        chain: r.get(i + 6)?,
        rule: r.get(i + 7)?,
        ..Default::default()
    })
}

struct Groups {
    totals: Totals,
    matched: Totals,
    points: Vec<Totals>,
    keys: HashMap<Arc<Key>, usize>,
    rows: Vec<Item>,
    order: Vec<usize>,
}
impl Groups {
    fn new(p: Period) -> Self {
        Self {
            totals: Default::default(),
            matched: Default::default(),
            points: vec![Totals::default(); p.count],
            keys: HashMap::new(),
            rows: vec![],
            order: vec![],
        }
    }
    fn scan(
        &mut self,
        db: &Connection,
        req: &ReportRequest,
        p: Period,
        from: i64,
        to: i64,
    ) -> Result<()> {
        let q = &req.q;
        let detail = q.page == 2;
        let rank = q.page == 1;
        // 短连接 ID 各自保留，常见的同一出口名只在本次扫描中分配一次。
        let mut nodes = HashSet::<Arc<str>>::new();
        let terms = [
            q.term.trim().to_lowercase(),
            q.list_term.trim().to_lowercase(),
        ];
        for compact in [false, true] {
            let mut args: Vec<&dyn ToSql> = vec![&from, &to];
            let mut predicate = String::from("1");
            let mut needs_meta = rank || (detail && q.sort.column == Column::Name);
            let ip = if compact { "coalesce(ip,host)" } else { "ip" };
            if detail {
                for (col, value) in [
                    ("app", &q.scope.app),
                    ("host", &q.scope.host),
                    ("node", &q.scope.node),
                    ("id", &q.scope.id),
                ] {
                    if !value.is_empty() {
                        predicate.push_str(&format!(" AND {col}=?{}", args.len() + 1));
                        args.push(value);
                        needs_meta |= col == "app";
                    }
                }
                for term in terms.iter().filter(|s| !s.is_empty()) {
                    // 沿用 SQLite lower/instr 的字面搜索语义，包含路径、端口及换行边界。
                    predicate.push_str(&format!(" AND instr(lower(app||char(10)||host||char(10)||node||char(10)||{ip}||char(10)||rule||char(10)||chain||char(10)||protocol||char(10)||path||char(10)||port),?{})>0",args.len()+1));
                    args.push(term);
                    needs_meta = true;
                }
            }
            let source = if !compact {
                "traffic"
            } else if needs_meta {
                "traffic_minute JOIN traffic_meta ON meta=key"
            } else {
                "traffic_minute"
            };
            let extra = if detail || rank {
                let order = match q.sort.column {
                    Column::Name => "lower(app)",
                    Column::Address => "lower(host)",
                    Column::Node => "lower(node)",
                    _ => "NULL",
                };
                let mut cols = format!(",id,node,start,last,{order}");
                if rank {
                    cols.push_str(&format!(",app,path,host,{ip},port,protocol,chain,rule"));
                }
                cols
            } else {
                String::new()
            };
            // 总量、筛选合计和趋势共用一次按分钟范围的扫描，避免 GROUP BY 宽字段落地临时 B 树。
            let mut stmt = db.prepare_cached(&format!(
                "SELECT bucket,route,up,down,({predicate}){extra}
                FROM {source} WHERE bucket>=?1 AND bucket<?2"
            ))?;
            let mut cursor = stmt.query(args.as_slice())?;
            let mut n = 0;
            while let Some(r) = cursor.next()? {
                if n % 1024 == 0 {
                    ensure!(req.current(), "报表请求已取消");
                }
                n += 1;
                let bucket: i64 = r.get(0)?;
                let route = Route::from_code(r.get(1)?);
                let bytes = Bytes {
                    up: r.get::<_, i64>(2)? as u64,
                    down: r.get::<_, i64>(3)? as u64,
                };
                let idx = route.index();
                self.totals[idx] += bytes;
                if (q.filter != 0 && q.filter != route as i32) || !r.get::<_, bool>(4)? {
                    continue;
                }
                self.matched[idx] += bytes;
                if let Some(point) = self.points.get_mut(((bucket - p.first) / p.step) as usize) {
                    point[idx] += bytes;
                }
                if !detail && !rank {
                    continue;
                }
                let id = r.get_ref(5)?.as_str()?;
                let node = r.get_ref(6)?.as_str()?;
                let key = Key {
                    name: Box::from(if rank { r.get_ref(10)?.as_str()? } else { id }),
                    host: if rank {
                        Some(Box::from(r.get_ref(12)?.as_str()?))
                    } else {
                        None
                    },
                    node: if let Some(shared) = nodes.get(node) {
                        shared.clone()
                    } else {
                        let value = Arc::<str>::from(node);
                        nodes.insert(value.clone());
                        value
                    },
                    route,
                };
                let start = r.get(7)?;
                let last = r.get(8)?;
                if let Some(&index) = self.keys.get(&key) {
                    let item = &mut self.rows[index];
                    item.bytes += bytes;
                    item.start = item.start.min(start);
                    if last < item.last
                        || last == item.last && (bucket, id) >= (item.bucket, item.id())
                    {
                        continue;
                    }
                    item.last = last;
                    item.bucket = bucket;
                    item.text = r.get::<_, Option<String>>(9)?.map(String::into_boxed_str);
                    if rank {
                        item.rank = Some(Box::new(fields(r, 10, id, route, node)?));
                    }
                } else {
                    let key = Arc::new(key);
                    self.keys.insert(key.clone(), self.rows.len());
                    self.rows.push(Item {
                        key,
                        bucket,
                        bytes,
                        start,
                        last,
                        text: r.get::<_, Option<String>>(9)?.map(String::into_boxed_str),
                        rank: if rank {
                            Some(Box::new(fields(r, 10, id, route, node)?))
                        } else {
                            None
                        },
                    });
                }
            }
        }
        Ok(())
    }
    fn sort(&mut self, sort: &SortKey) {
        self.order.extend(self.order.len()..self.rows.len());
        self.order
            .sort_unstable_by(|&a, &b| self.rows[a].compare(&self.rows[b], sort));
    }
    fn finish(&self, db: &Connection, q: &Query, p: Period, mut tail: Self) -> Result<Report> {
        let mut result = Report {
            totals: self.totals,
            matched: self.matched,
            range_label: format!(
                "{} 至 {}",
                datetime(p.first, "%Y-%m-%d"),
                datetime(p.end - 1, "%Y-%m-%d")
            ),
            ..Default::default()
        };
        for i in 0..4 {
            result.totals[i] += tail.totals[i];
            result.matched[i] += tail.matched[i];
        }
        if q.page == 2 || q.page == 3 {
            for (a, b) in tail.points.iter_mut().zip(&self.points) {
                for i in 0..4 {
                    a[i] += b[i];
                }
            }
            result.points = std::mem::take(&mut tail.points);
            result.labels = (0..p.count)
                .map(|i| p.label(i, if p.days > 1 { "%m-%d" } else { "%H:%M" }))
                .collect();
            if p.days > 1 {
                result.days = (0..p.count).map(|i| p.label(i, "%Y-%m-%d")).collect();
            }
        }
        // 只重排本分钟涉及的组。已封口的索引按原序与它合并，跳过被覆盖的旧位置。
        let mut changed = HashSet::new();
        for item in &mut tail.rows {
            if let Some(&index) = self.keys.get(&item.key) {
                changed.insert(index);
                item.absorb(&self.rows[index]);
            }
        }
        tail.sort(&q.sort);
        let mut fixed = self
            .order
            .iter()
            .filter(|i| !changed.contains(*i))
            .map(|&i| &self.rows[i])
            .peekable();
        let mut hot = tail.order.iter().map(|&i| &tail.rows[i]).peekable();
        let mut skip = if q.page == 2 {
            q.offset.max(0) as usize * 100
        } else {
            0
        };
        loop {
            let item = match (fixed.peek(), hot.peek()) {
                (None, None) => break,
                (Some(a), Some(b)) if a.compare(b, &q.sort).is_gt() => hot.next(),
                (Some(_), _) => fixed.next(),
                _ => hot.next(),
            }
            .unwrap();
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if q.page == 2 && result.rows.len() == 100 {
                result.next = true;
                break;
            }
            result.rows.push(item.flow(db)?);
        }
        Ok(result)
    }
}
