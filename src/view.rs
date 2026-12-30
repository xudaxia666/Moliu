use crate::{
    Badge, Column, Desktop, Entry, Inspector, Location, Period, PlanInfo, Rank, SortKey, Stat,
    chart,
    data::{Appearance, Query, Scope, Settings},
    engine::{Command, State, Worker},
    model::*,
    platform,
    update::Updater,
};
use anyhow::{Result, anyhow, ensure};
use slint::{
    CloseRequestResponse, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    SharedString, Timer, TimerMode, VecModel,
};
use std::{
    cell::{Cell, RefCell},
    cmp::Ordering,
    collections::HashMap,
    rc::Rc,
    sync::{Arc, mpsc},
    time::Duration,
};

fn model<T: Clone + 'static>(list: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(list.into_iter().collect::<Vec<_>>()))
}
fn asset(raw: &[u8]) -> Image {
    let data = image::load_from_memory(raw).unwrap().to_rgba8();
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        data.as_raw(),
        data.width(),
        data.height(),
    ))
}
// 顶栏按实际屏幕像素预缩放，避免软件渲染器在高倍率缩小时直接抽样导致白色河流锯齿。
fn sync_brand(ui: &Desktop, rendered: &Cell<u32>) {
    let side = (ui.get_brand_side() * ui.window().scale_factor())
        .round()
        .max(1.) as u32;
    if rendered.replace(side) == side {
        return;
    }
    let source =
        image::load_from_memory(include_bytes!(concat!(env!("OUT_DIR"), "/moliu.png"))).unwrap();
    let data = source
        .resize_exact(side, side, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    ui.set_brand(Image::from_rgba8(
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(data.as_raw(), side, side),
    ));
}
fn stat(title: &str, n: String, code: i32, fraction: f32) -> Stat {
    let (a, b) = n.split_once(' ').unwrap_or((&n, ""));
    Stat {
        title: title.into(),
        amount: a.into(),
        unit: b.into(),
        code,
        fraction,
    }
}
fn stats(totals: Totals, system: bool) -> ModelRc<Stat> {
    let total = chart::selected(totals, 0).total().max(1) as f32;
    model(totals.into_iter().enumerate().map(|(i, n)| {
        let code = i as i32 + 1;
        let amount = if i == 2 && !system && n.total() == 0 {
            "—".into()
        } else {
            bytes(n.total())
        };
        stat(
            Route::from_code(code).label(),
            amount,
            code,
            n.total() as f32 / total,
        )
    }))
}
fn plan(c: &crate::subscription::Card) -> PlanInfo {
    PlanInfo {
        key: c.id.clone().into(),
        name: c.name.clone().into(),
        url: c.domain.clone().into(),
        active: c.active,
        usage: c.confirmed.clone().into(),
        left: c.remains.clone().into(),
        expires: c.expiration.clone().into(),
        checked: c.checked.clone().into(),
        progress: c.progress.clone().into(),
        message: c.note.clone().into(),
        fraction: c.fraction,
        remaining_ratio: c.remaining_ratio.unwrap_or(-1.),
        busy: c.busy,
        enabled: c.can_check,
        expired: c.expired,
    }
}
fn query(ui: &Desktop) -> Query {
    let page = ui.get_page();
    let mut q = Query {
        page,
        ..Default::default()
    };
    if (1..=3).contains(&page) {
        q.range = ui.get_range();
        q.filter = ui.get_route();
        if q.range == 5 {
            q.date = ui.get_start_date().to_string();
            q.end_date = ui.get_end_date().to_string();
        }
        if page == 2 {
            q.term = ui.get_term().to_string();
            q.list_term = ui.get_list_term().to_string();
            q.scope = Scope {
                app: ui.get_scope_app().to_string(),
                host: ui.get_scope_host().to_string(),
                node: ui.get_scope_node().to_string(),
                id: ui.get_scope_id().to_string(),
            };
            q.sort = ui.get_detail_sort();
            q.offset = ui.get_page_num();
        }
    }
    q
}
impl SortKey {
    fn direction(&self, order: Ordering) -> Ordering {
        if self.ascending {
            order
        } else {
            order.reverse()
        }
    }
    fn compare_flow(&self, a: &Flow, b: &Flow) -> Ordering {
        self.direction(match self.column {
            Column::Download => a.bytes.down.cmp(&b.bytes.down),
            Column::Upload => a.bytes.up.cmp(&b.bytes.up),
            Column::Name => a.app.to_lowercase().cmp(&b.app.to_lowercase()),
            Column::Address => a.host.to_lowercase().cmp(&b.host.to_lowercase()),
            Column::Route => (a.route as i32).cmp(&(b.route as i32)),
            Column::Node => a.node.to_lowercase().cmp(&b.node.to_lowercase()),
            _ => a.bytes.total().cmp(&b.bytes.total()),
        })
        .then_with(|| (&a.host, &a.id).cmp(&(&b.host, &b.id)))
    }
    fn amount(&self, row: &Totals) -> u64 {
        match self.column {
            Column::Proxy => row[0].total(),
            Column::Direct => row[1].total(),
            Column::Outside => row[2].total(),
            Column::Unknown => row[3].total(),
            _ => chart::selected(*row, 0).total(),
        }
    }
}
fn history_rows(report: &crate::data::Report, sort: SortKey, system: bool) -> ModelRc<Period> {
    // 时间轴始终按采样顺序绘制。表格只对索引排序，跨年也按实际时序比较。
    let mut indices = (0..report.points.len()).collect::<Vec<_>>();
    indices.sort_by(|&a, &b| {
        let order = if sort.column == Column::Time {
            a.cmp(&b)
        } else {
            sort.amount(&report.points[a])
                .cmp(&sort.amount(&report.points[b]))
        };
        sort.direction(order).then_with(|| b.cmp(&a))
    });
    let counts = |v: &Totals| {
        [
            v[0].total(),
            v[1].total(),
            v[2].total(),
            v[3].total(),
            chart::selected(*v, 0).total(),
        ]
    };
    let mut peaks = [0u64; 5];
    for v in &report.points {
        for (peak, n) in peaks.iter_mut().zip(counts(v)) {
            *peak = (*peak).max(n);
        }
    }
    model(indices.into_iter().map(|i| {
        Period {
            label: report.labels[i].clone().into(),
            date: report.days.get(i).cloned().unwrap_or_default().into(),
            values: model(
                counts(&report.points[i])
                    .into_iter()
                    .enumerate()
                    .map(|(j, n)| Stat {
                        amount: if j == 2 && n == 0 && !system {
                            "—".into()
                        } else {
                            bytes(n).into()
                        },
                        fraction: n as f32 / peaks[j].max(1) as f32,
                        code: if j == 4 { 0 } else { j as i32 + 1 },
                        ..Default::default()
                    }),
            ),
        }
    }))
}

fn keep_position(entries: &mut Vec<Entry>, index: usize, mut watched: Entry) {
    // 同名应用允许多条连接，只固定所选的连接身份。断流时不沿用旧速率。
    let entry = if let Some(pos) = entries.iter().position(|f| f.key == watched.key) {
        entries.remove(pos)
    } else {
        watched.down = "暂无活动".into();
        watched.up = "—".into();
        watched
    };
    entries.insert(index.min(entries.len()), entry);
}

// 只在系统图标缺失时显示应用名首字。同一应用在连接列表与排行中的颜色一致。
fn badge(name: &str) -> Badge {
    let colors = [
        (33, 110, 196),
        (31, 137, 111),
        (120, 90, 184),
        (35, 122, 161),
        (177, 86, 52),
        (66, 94, 152),
        (28, 132, 91),
    ];
    let index = name
        .bytes()
        .fold(0usize, |v, c| (v * 31 + usize::from(c)) % colors.len());
    let (r, g, b) = colors[index];
    Badge {
        letter: name
            .chars()
            .next()
            .unwrap_or('?')
            .to_uppercase()
            .to_string()
            .into(),
        tint: slint::Color::from_rgb_u8(r, g, b),
    }
}

fn flow_key(f: &Flow) -> String {
    format!("{}\n{}\n{}", f.id, f.route as i32, f.node)
}

fn inspect_flow(f: &Flow) -> Inspector {
    let elapsed = (f.last - f.start).max(0);
    let missing =
        |value: &str| SharedString::from(if value.is_empty() { "未提供" } else { value });
    Inspector {
        key: flow_key(f).into(),
        app: f.app.clone().into(),
        host: f.host.clone().into(),
        target: if f.port.is_empty() {
            f.host.clone()
        } else {
            format!("{}:{}", f.host, f.port)
        }
        .into(),
        code: f.route as i32,
        chain: if f.chain.is_empty() {
            f.route.label()
        } else {
            &f.chain
        }
        .into(),
        rule: missing(&f.rule),
        protocol: missing(&f.protocol),
        ip: missing(&f.ip),
        start: datetime(f.start, "%m-%d %H:%M:%S").into(),
        last: datetime(f.last, "%m-%d %H:%M:%S").into(),
        elapsed: format!("{} 分 {} 秒", elapsed / 60, elapsed % 60).into(),
        path: if f.path.is_empty() {
            "进程路径未提供".into()
        } else {
            f.path.clone().into()
        },
    }
}

fn live_matches(f: &Flow, app: &str, term: &str) -> bool {
    (app.is_empty() || f.app == app)
        && (term.is_empty()
            || [
                &f.app,
                &f.host,
                &f.node,
                &f.rule,
                &f.ip,
                &f.chain,
                &f.protocol,
                &f.path,
                &f.port,
            ]
            .iter()
            .any(|field| field.to_lowercase().contains(term)))
}

struct LiveApp<'a> {
    sample: &'a Flow,
    routes: Totals,
    rate: Bytes,
    count: usize,
}
fn live_apps<'a>(flows: &[&'a Flow], sort: SortKey) -> Vec<LiveApp<'a>> {
    // 只合并实时列表中的应用，不改变采样总数、趋势、订阅扣量或历史分组。
    let mut groups = HashMap::new();
    for f in flows {
        let item = groups.entry(&f.app).or_insert_with(|| LiveApp {
            sample: f,
            routes: Totals::default(),
            rate: Bytes::default(),
            count: 0,
        });
        item.routes[f.route.index()] += f.bytes;
        item.rate += f.bytes;
        if f.id != "clash:residual" {
            item.count += 1;
        }
    }
    let mut apps: Vec<_> = groups.into_values().collect();
    apps.sort_by(|a, b| {
        let order = match sort.column {
            Column::Name => a
                .sample
                .app
                .to_lowercase()
                .cmp(&b.sample.app.to_lowercase()),
            Column::Count => a.count.cmp(&b.count),
            Column::Upload => a.rate.up.cmp(&b.rate.up),
            Column::Download => a.rate.down.cmp(&b.rate.down),
            _ => a.rate.total().cmp(&b.rate.total()),
        };
        sort.direction(order)
            .then_with(|| a.sample.app.cmp(&b.sample.app))
    });
    apps
}

fn sync_form(ui: &Desktop, settings: &Settings, startup: bool) {
    ui.set_auto_launch(startup);
    ui.set_font_px(settings.font_size.into());
    ui.set_night(settings.appearance == Appearance::Night);
    ui.set_keep_tray(settings.tray);
    ui.set_auto_check(settings.auto);
    ui.set_check_updates(settings.check_updates);
    ui.set_budget(settings.budget.to_string().into());
    ui.set_spike(settings.spike.to_string().into());
    ui.set_watch(settings.watch.clone().into());
    ui.set_retention(settings.retention.to_string().into());
}

#[derive(Default)]
struct View {
    icons: HashMap<String, Option<Image>>,
    current: Option<Arc<State>>,
    requested: Query,
    waiting_for_report: bool,
    version: u64,
    startup: bool,
    restore_scroll: Option<(f32, f32)>,
    live_rows: Rc<VecModel<Entry>>,
}
impl View {
    fn icon(&mut self, path: &str) -> Option<Image> {
        if path.is_empty() {
            return None;
        }
        if self.icons.len() > 400 {
            self.icons.clear();
        }
        self.icons
            .entry(path.into())
            .or_insert_with(|| platform::icon(path))
            .clone()
    }
    fn row(&mut self, f: &Flow, live: bool) -> Entry {
        let icon = self.icon(&f.path);
        let amt = if live { speed } else { bytes };
        Entry {
            key: flow_key(f).into(),
            id: f.id.clone().into(),
            name: f.app.clone().into(),
            badge: if icon.is_none() {
                badge(&f.app)
            } else {
                Badge::default()
            },
            address: f.host.clone().into(),
            code: f.route as i32,
            via: f.node.clone().into(),
            down: amt(f.bytes.down).into(),
            up: amt(f.bytes.up).into(),
            stamp: datetime(
                f.last,
                if now() - f.last > 86400 {
                    "%m-%d %H:%M"
                } else {
                    "%H:%M:%S"
                },
            )
            .into(),
            has_icon: icon.is_some(),
            icon: icon.unwrap_or_default(),
            ..Default::default()
        }
    }
    fn usage(&mut self, ui: &Desktop, state: &State) {
        let group = ui.get_group();
        let term = ui.get_term().to_lowercase();
        let mut sums: HashMap<&str, (Totals, &str)> = HashMap::new();
        for f in &state.report.rows {
            let key = f.dimension(group);
            if !key.to_lowercase().contains(&term) {
                continue;
            }
            let e = sums.entry(key).or_insert(([Bytes::default(); 4], &f.path));
            e.0[f.route.index()] += f.bytes;
        }
        let mut groups = sums.into_iter().collect::<Vec<_>>();
        let sort = ui.get_rank_sort();
        groups.sort_by(|(a, (x, _)), (b, (y, _))| {
            let cmp = if sort.column == Column::Name {
                a.to_lowercase().cmp(&b.to_lowercase())
            } else {
                sort.amount(x).cmp(&sort.amount(y))
            };
            sort.direction(cmp).then_with(|| a.cmp(b))
        });
        let max = groups
            .iter()
            .map(|(_, v)| chart::selected(v.0, 0).total())
            .max()
            .unwrap_or(0)
            .max(1) as f32;
        let selected = ui.get_selected();
        let focused = groups
            .iter()
            .find(|(k, _)| *k == selected.as_str())
            .or_else(|| groups.first());
        let focus = focused.map(|(k, _)| *k).unwrap_or("");
        // 选中项与右侧标题共用同一个可执行文件图标，按域名和节点查看时不沿用应用图标。
        let icon = if group == 0 {
            focused.and_then(|(_, (_, path))| self.icon(path))
        } else {
            None
        };
        ui.set_has_focus_icon(icon.is_some());
        ui.set_focus_icon(icon.unwrap_or_default());
        ui.set_selected(focus.into());
        ui.set_focused_amounts(
            focused
                .map(|(_, (values, _))| stats(*values, state.system))
                .unwrap_or_default(),
        );
        ui.set_ranks(model(groups.into_iter().map(|(key, (v, path))| {
            let icon = if group == 0 { self.icon(path) } else { None };
            let [x, y, z, other] = v.map(|n| n.total() as f32 / max);
            Rank {
                name: key.into(),
                total: if sort.column == Column::Outside && !state.system && v[2].total() == 0 {
                    "—".into()
                } else {
                    bytes(sort.amount(&v)).into()
                },
                badge: if group == 0 && icon.is_none() {
                    badge(key)
                } else {
                    Badge::default()
                },
                x,
                y,
                z,
                other,
                has_icon: icon.is_some(),
                icon: icon.unwrap_or_default(),
            }
        })));
        let mut items = HashMap::<(&str, Route, &str), Bytes>::new();
        for f in state
            .report
            .rows
            .iter()
            .filter(|f| f.dimension(group) == focus)
        {
            let key = if group == 1 { &f.app } else { &f.host };
            *items.entry((key, f.route, &f.node)).or_default() += f.bytes;
        }
        let mut items = items.into_iter().collect::<Vec<_>>();
        let order = ui.get_breakdown_sort();
        items.sort_by(|((a, ar, an), av), ((b, br, bn), bv)| {
            let cmp = match order.column {
                Column::Address => a.to_lowercase().cmp(&b.to_lowercase()),
                Column::Node => an.to_lowercase().cmp(&bn.to_lowercase()),
                Column::Route => (*ar as i32).cmp(&(*br as i32)),
                _ => av.total().cmp(&bv.total()),
            };
            order
                .direction(cmp)
                .then_with(|| (a, an, *ar as i32).cmp(&(b, bn, *br as i32)))
        });
        ui.set_breakdown(model(items.into_iter().map(|((k, r, node), b)| Entry {
            address: k.into(),
            code: r as i32,
            via: node.into(),
            down: bytes(b.total()).into(),
            ..Default::default()
        })));
    }
    fn show(&mut self, ui: &Desktop, state: &State, force: bool) {
        ui.set_online(state.online);
        ui.set_system_on(state.system);
        ui.set_system_pending(state.system_pending);
        ui.set_system_auto(state.system_auto);
        ui.set_system_note(state.system_note.clone().into());
        ui.set_status(state.status.clone().into());
        ui.set_sys_status(state.sys_status.clone().into());
        ui.set_transport(state.transport.clone().into());
        ui.set_warning(state.error.clone().into());
        ui.set_notice(state.message.clone().into());
        ui.set_plan_error(state.plan_error.clone().into());
        ui.set_monthly(bytes(state.monthly).into());
        if self.version != state.settings_version {
            self.version = state.settings_version;
            // 仅使用已落盘的设置更新全局字号，普通采样刷新不覆盖正在预览的选项。
            ui.set_saved_font_px(state.settings.font_size.into());
            ui.set_saved_night(state.settings.appearance == Appearance::Night);
            ui.set_saved_auto_check(state.settings.auto);
            self.startup = !state.preview && platform::startup();
            sync_form(ui, &state.settings, self.startup);
        }
        ui.set_current_plan(
            state
                .plans
                .iter()
                .find(|p| p.active)
                .map(plan)
                .unwrap_or_default(),
        );
        let page = ui.get_page();
        if page == 4 {
            ui.set_plans(model(state.plans.iter().map(plan)));
            return;
        }
        if page == 5 {
            return;
        }
        if page == 0 {
            let rt = ui.get_route();
            let rate = chart::selected(state.points.back().copied().unwrap_or_default(), rt);
            let total = chart::selected(state.today, rt).total();
            let unavailable = rt == 3 && !state.system;
            let mut live = state
                .live
                .iter()
                .filter(|f| rt == 0 || rt == f.route as i32)
                .collect::<Vec<_>>();
            let count = if rt == 0 {
                state.active
            } else {
                live.iter().filter(|f| f.id != "clash:residual").count()
            };
            let measure = |n| if unavailable { "—".into() } else { speed(n) };
            ui.set_metrics(model([
                stat("下载速度", measure(rate.down), 0, 0.),
                stat("上传速度", measure(rate.up), 0, 0.),
                stat(
                    if rt == 0 {
                        "今日已记录"
                    } else {
                        "今日用量"
                    },
                    if total == 0 && unavailable {
                        "—".into()
                    } else {
                        bytes(total)
                    },
                    0,
                    0.,
                ),
                stat(
                    "活跃连接",
                    if unavailable {
                        "—".into()
                    } else {
                        count.to_string()
                    },
                    0,
                    0.,
                ),
            ]));
            let app = ui.get_scope_app();
            let term = ui.get_term().trim().to_lowercase();
            live.retain(|f| live_matches(f, &app, &term));
            if !app.is_empty() {
                let rate = live.iter().fold(Bytes::default(), |mut a, f| {
                    a += f.bytes;
                    a
                });
                ui.set_app_total(
                    format!("应用合计   ↓ {}   ↑ {}", speed(rate.down), speed(rate.up)).into(),
                );
            }
            let sort = ui.get_live_sort();
            let selected = ui.get_selected();
            let mut entries = if ui.get_by_app() {
                live_apps(&live, sort)
                    .into_iter()
                    .map(|v| {
                        let total = v.rate.total().max(1) as f32;
                        let [proxy, direct, outside, unknown] =
                            v.routes.map(|x| x.total() as f32 / total);
                        let via = v
                            .routes
                            .iter()
                            .enumerate()
                            .filter(|(_, n)| n.total() > 0)
                            .map(|(i, _)| Route::from_code(i as i32 + 1).label())
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let icon = self.icon(&v.sample.path);
                        Entry {
                            key: v.sample.app.clone().into(),
                            name: v.sample.app.clone().into(),
                            badge: if icon.is_none() {
                                badge(&v.sample.app)
                            } else {
                                Badge::default()
                            },
                            stamp: v.count.to_string().into(),
                            down: speed(v.rate.down).into(),
                            up: speed(v.rate.up).into(),
                            proxy,
                            direct,
                            outside,
                            unknown,
                            via: if via.is_empty() {
                                "暂无活动".into()
                            } else {
                                via.into()
                            },
                            has_icon: icon.is_some(),
                            icon: icon.unwrap_or_default(),
                            ..Default::default()
                        }
                    })
                    .collect::<Vec<_>>()
            } else {
                live.sort_by(|a, b| sort.compare_flow(a, b));
                live.iter().map(|f| self.row(f, true)).collect::<Vec<_>>()
            };
            if let Ok(i) = usize::try_from(ui.get_watched_index()) {
                keep_position(&mut entries, i, ui.get_watched_row());
            }
            if !selected.is_empty() {
                // 依据连接身份而非屏幕行号追踪。失活后保留刚才的详情，明确标为暂无活动。
                let index = entries.iter().position(|e| e.key == selected);
                ui.set_active_index(index.map_or(-1, |i| i as i32));
                let active = live.iter().find(|f| flow_key(f) == selected.as_str());
                ui.set_inactive(active.is_none());
                if let Some(f) = active {
                    ui.set_detail(inspect_flow(f));
                } else if ui.get_detail().key != selected {
                    ui.set_selected(Default::default());
                }
            } else {
                ui.set_active_index(-1);
            }
            // 增量更新模型，刷新速度时保留列表滚动位置和悬停状态。
            let rows = &self.live_rows;
            while rows.row_count() > entries.len() {
                rows.remove(rows.row_count() - 1);
            }
            for (i, row) in entries.into_iter().enumerate() {
                if i == rows.row_count() {
                    rows.push(row);
                } else if rows.row_data(i).as_ref() != Some(&row) {
                    rows.set_row_data(i, row);
                }
            }
            ui.set_entries(ModelRc::from(rows.clone()));
            self.apply_scroll(ui);
            if ui.get_selected().is_empty() {
                chart::render(ui, state);
            }
            return;
        }
        if state.q != query(ui) {
            self.waiting_for_report = true;
            // 即使新查询失败，也不能把旧数据当成当前条件的命中结果。
            ui.set_entries(Default::default());
            ui.set_matched_total("—".into());
            ui.set_detail(Inspector::default());
            ui.set_ranks(Default::default());
            ui.set_focused_amounts(Default::default());
            ui.set_has_focus_icon(false);
            ui.set_breakdown(Default::default());
            ui.set_periods(Default::default());
            ui.set_plot(Image::default());
            ui.set_summary(Default::default());
            ui.set_x_labels(Default::default());
            ui.set_y_labels(Default::default());
            ui.set_hints(Default::default());
            ui.set_has_next(false);
            ui.set_dates(Default::default());
            return;
        }
        if !force
            && !self.waiting_for_report
            && !(page == 2 && !state.q.scope.id.is_empty() && state.report.rows.is_empty())
            && self.current.as_ref().is_some_and(|old| {
                old.settings.appearance == state.settings.appearance
                    && old.system == state.system
                    && Arc::ptr_eq(&old.report, &state.report)
            })
        {
            // 窗口缩放时仅重画当前查询的曲线，不重新查询，也不重建列表和选中状态。
            let size = ui.get_plot().size();
            if (page == 3 || page == 2 && ui.get_show_chart())
                && (size.width, size.height) != chart::plot_size(ui)
            {
                chart::render(ui, state);
            }
            return;
        }
        self.waiting_for_report = false;
        ui.set_dates(state.report.range_label.clone().into());
        let matched = if page == 2 || state.q.filter != 0 {
            state.report.matched
        } else {
            state.report.totals
        };
        ui.set_summary(stats(matched, state.system));
        let n = chart::selected(matched, 0).total();
        ui.set_matched_total(
            if state.q.filter == Route::Outside as i32 && !state.system && n == 0 {
                "—".into()
            } else {
                bytes(n).into()
            },
        );
        match page {
            1 => self.usage(ui, state),
            2 => {
                if ui.get_show_chart() {
                    chart::render(ui, state);
                }
                ui.set_has_next(state.report.next);
                if ui.get_reveal_match() {
                    ui.set_reveal_match(false);
                    if let [only] = state.report.rows.as_slice() {
                        ui.set_selected(flow_key(only).into());
                    }
                }
                let sel = ui.get_selected();
                if !sel.is_empty() {
                    // 查询切换后不能沿用上次选中行的进程和链路。无新增字节的活跃连接只存在于实时快照。
                    let found = state
                        .report
                        .rows
                        .iter()
                        .find(|f| flow_key(f) == sel.as_str())
                        .or_else(|| {
                            (state.q.range == 0 && !state.q.scope.id.is_empty())
                                .then(|| state.live.iter().find(|f| flow_key(f) == sel.as_str()))
                                .flatten()
                        });
                    if let Some(f) = found {
                        ui.set_detail(inspect_flow(f));
                    } else {
                        ui.set_detail(Inspector::default());
                        ui.set_selected(Default::default());
                    }
                }
                ui.set_entries(model(state.report.rows.iter().map(|f| self.row(f, false))));
            }
            3 => {
                chart::render(ui, state);
                ui.set_periods(history_rows(
                    &state.report,
                    ui.get_history_sort(),
                    state.system,
                ));
            }
            _ => {}
        }
        self.apply_scroll(ui);
    }
    fn apply_scroll(&mut self, ui: &Desktop) {
        // 空模型会把 ListView 的偏移归零，等目标数据就绪后再恢复两栏的滚动位置。
        if let Some((primary, secondary)) = self.restore_scroll.take() {
            ui.set_scroll(primary);
            ui.set_side_scroll(secondary);
        }
    }
}
fn save(ui: &Desktop, tx: &mpsc::Sender<Command>) -> Result<()> {
    let num = |text: SharedString| {
        text.trim()
            .parse::<u32>()
            .map_err(|_| anyhow!("请输入非负整数"))
    };
    let retention = num(ui.get_retention())?;
    ensure!((1..=365).contains(&retention), "保留天数为 1 至 365");
    let watch = ui.get_watch().trim().to_string();
    ensure!(
        watch.len() <= 253 && !watch.contains(['/', ':', '?', ' ']),
        "请填写单个域名"
    );
    let cfg = Settings {
        appearance: if ui.get_night() {
            Appearance::Night
        } else {
            Appearance::Qingchuan
        },
        font_size: ui.get_font_px().into(),
        retention: retention as i32,
        budget: num(ui.get_budget())?,
        spike: num(ui.get_spike())?,
        watch,
        auto: ui.get_auto_check(),
        check_updates: ui.get_check_updates(),
        tray: ui.get_keep_tray(),
    };
    if !ui.get_preview() {
        platform::set_startup(ui.get_auto_launch())?;
    }
    tx.send(Command::Save(cfg))?;
    Ok(())
}
pub fn run(preview: bool, hidden: bool, screens: bool) -> Result<()> {
    let _lock = if !preview {
        let Some(l) = platform::Lock::acquire()? else {
            return Ok(());
        };
        Some(l)
    } else {
        None
    };
    let ui = Desktop::new()?;
    ui.set_preview(preview);
    ui.set_logo(asset(include_bytes!(concat!(
        env!("OUT_DIR"),
        "/moliu.png"
    ))));
    ui.set_river(asset(include_bytes!(concat!(
        env!("OUT_DIR"),
        "/qingchuan.png"
    ))));
    ui.set_start_date(datetime(now() - 86400 * 6, "%Y-%m-%d").into());
    ui.set_end_date(datetime(now(), "%Y-%m-%d").into());
    let mut worker = Worker::spawn(preview);
    let tx = worker.send.clone();
    let tray = Rc::new((!preview).then(platform::Tray::new));
    let visible = Rc::new(ViewVisible::default());
    let view = Rc::new(RefCell::new(View::default()));
    let updater = Rc::new(RefCell::new(Updater::default()));
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_repository_url(env!("CARGO_PKG_REPOSITORY").into());
    let weak = ui.as_weak();
    let controller = updater.clone();
    let v = view.clone();
    ui.on_update_action(move |action| {
        if let Some(ui) = weak.upgrade() {
            controller
                .borrow_mut()
                .action(&ui, action, v.borrow().current.as_deref());
        }
    });
    let weak = ui.as_weak();
    let v = view.clone();
    let c = tx.clone();
    ui.on_update(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let q = query(&ui);
        let mut view = v.borrow_mut();
        if q != view.requested {
            view.requested = q.clone();
            let _ = c.send(Command::Review(q));
        }
        if let Some(data) = view.current.clone() {
            view.show(&ui, &data, true);
        }
    });
    // 顶部切换不走整张设置表单。等工作线程成功保存后再同步两个主题和控件色板。
    let c = tx.clone();
    ui.on_switch_theme(move |night| {
        let _ = c.send(Command::Appearance(if night {
            Appearance::Night
        } else {
            Appearance::Qingchuan
        }));
    });
    let v = view.clone();
    let weak = ui.as_weak();
    ui.on_reset_form(move || {
        let v = v.borrow();
        if let (Some(ui), Some(state)) = (weak.upgrade(), &v.current) {
            sync_form(&ui, &state.settings, v.startup);
        }
    });
    let v = view.clone();
    let weak = ui.as_weak();
    ui.on_dirty(move || {
        let v = v.borrow();
        let (Some(ui), Some(state)) = (weak.upgrade(), &v.current) else {
            return false;
        };
        let cfg = &state.settings;
        ui.get_auto_launch() != v.startup
            || ui.get_font_px() != i32::from(cfg.font_size)
            || ui.get_night() != (cfg.appearance == Appearance::Night)
            || ui.get_keep_tray() != cfg.tray
            || ui.get_auto_check() != cfg.auto
            || ui.get_check_updates() != cfg.check_updates
            || ui.get_budget().as_str() != cfg.budget.to_string()
            || ui.get_spike().as_str() != cfg.spike.to_string()
            || ui.get_retention().as_str() != cfg.retention.to_string()
            || ui.get_watch().as_str() != cfg.watch
    });
    let stack = Rc::new(RefCell::new(Vec::<Location>::new()));
    let history = stack.clone();
    let weak = ui.as_weak();
    ui.on_push(move |point| {
        let mut history = history.borrow_mut();
        if history.len() >= 32 {
            history.remove(0);
        }
        history.push(point);
        if let Some(ui) = weak.upgrade() {
            ui.set_can_back(true);
        }
    });
    let history = stack.clone();
    let weak = ui.as_weak();
    let v = view.clone();
    ui.on_pop(move || {
        let mut history = history.borrow_mut();
        let point = history.pop().unwrap_or_default();
        v.borrow_mut().restore_scroll = (point.page <= 3).then_some((point.scroll, point.side));
        if let Some(ui) = weak.upgrade() {
            ui.set_can_back(!history.is_empty());
        }
        point
    });
    let weak = ui.as_weak();
    let v = view.clone();
    ui.on_clear_stack(move || {
        v.borrow_mut().restore_scroll = None;
        stack.borrow_mut().clear();
        if let Some(ui) = weak.upgrade() {
            ui.set_can_back(false);
        }
    });
    let weak = ui.as_weak();
    ui.on_pick(move |key| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_page() == 0 {
            if let Some(row) = ui.get_entries().iter().find(|row| row.key == key) {
                ui.invoke_trace(row);
            }
            return;
        }
        ui.set_selected(if ui.get_selected() == key {
            Default::default()
        } else {
            key
        });
        ui.invoke_update();
    });
    let c = tx.clone();
    ui.on_calibrate(move |key| {
        let _ = c.send(Command::Calibrate(key.to_string()));
    });
    let c = tx.clone();
    ui.on_clear_data(move || {
        let _ = c.send(Command::Clear);
    });
    let c = tx.clone();
    ui.on_reconnect(move || {
        let _ = c.send(Command::Reload);
    });
    let c = tx.clone();
    ui.on_authorize(move || {
        let _ = c.send(Command::Authorize);
    });
    let c = tx.clone();
    ui.on_authorize_once(move || {
        let _ = c.send(Command::AuthorizeOnce);
    });
    let c = tx.clone();
    ui.on_revoke(move || {
        let _ = c.send(Command::Revoke);
    });
    let weak = ui.as_weak();
    ui.on_save(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_form_notice(
                save(&ui, &tx)
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default()
                    .into(),
            );
        }
    });
    ui.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    let can_hide = tray.as_ref().as_ref().is_some_and(|t| t.ready);
    let weak = ui.as_weak();
    let seen = visible.clone();
    let visibility = worker.send.clone();
    let v = view.clone();
    ui.window().on_close_requested(move || {
        if can_hide
            && v.borrow()
                .current
                .as_ref()
                .is_none_or(|state| state.settings.tray)
        {
            if let Some(ui) = weak.upgrade()
                && ui.hide().is_ok()
            {
                seen.set(false, &visibility);
            }
            CloseRequestResponse::KeepWindowShown
        } else {
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        }
    });
    if !hidden || !can_hide {
        ui.show()?;
        visible.set(true, &worker.send);
    }
    let rendered = Cell::new(0);
    sync_brand(&ui, &rendered);
    let weak = ui.as_weak();
    let updates = worker.updates.clone();
    let visibility = worker.send.clone();
    let refresh = Timer::default();
    refresh.start(TimerMode::Repeated, Duration::from_millis(145), move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let tr = tray.as_ref().as_ref();
        if let Some(tray) = tr {
            let action = tray.action();
            match action {
                1 | 2 | 4 => {
                    platform::show(&ui);
                    if action == 2 {
                        ui.invoke_navigate(4);
                    } else if action == 4 {
                        ui.invoke_show_updates();
                        if matches!(
                            ui.get_update_info().phase,
                            crate::UpdatePhase::Idle
                                | crate::UpdatePhase::Current
                                | crate::UpdatePhase::Failed
                        ) {
                            ui.invoke_update_action(crate::UpdateAction::Check);
                        }
                    } else {
                        ui.invoke_update();
                    }
                    // 原导航、筛选和设置草稿全部留在窗口中。即使查询没变也要通知后台恢复。
                    visible.set(true, &visibility);
                }
                3 => {
                    let _ = slint::quit_event_loop();
                }
                _ => {}
            }
        }
        let data = updates.lock().ok().and_then(|mut v| v.take());
        if let Some(data) = data {
            if let Some(tray) = tr {
                let rate = chart::selected(data.points.back().copied().unwrap_or_default(), 0);
                let tip = format!(
                    "墨流   ↓ {}   ↑ {}\n今日代理 {} · 直连 {}\n未经过 Clash  {}",
                    speed(rate.down),
                    speed(rate.up),
                    bytes(data.today[0].total()),
                    bytes(data.today[1].total()),
                    if data.system {
                        bytes(data.today[2].total())
                    } else {
                        "未开启".into()
                    }
                );
                tray.update(&tip, &data.alert);
            }
            let mut v = view.borrow_mut();
            if visible.0.get() {
                sync_brand(&ui, &rendered);
                v.show(&ui, &data, false);
            }
            v.current = Some(data);
        } else if visible.0.get()
            && match ui.get_page() {
                0 => ui.get_selected().is_empty(),
                2 => ui.get_show_chart(),
                3 => true,
                _ => false,
            }
        {
            // 首次显示、切换主题或调整窗口后，图表尺寸会在布局完成后才确定。
            // 仅尺寸改变时复用当前快照重画，避免缩放旧位图使细线断裂。
            let size = ui.get_plot().size();
            if (size.width, size.height) != chart::plot_size(&ui)
                && let Some(state) = view.borrow().current.as_ref()
                && (ui.get_page() == 0 || state.q == query(&ui))
            {
                chart::render(&ui, state);
            }
        }
        updater
            .borrow_mut()
            .poll(&ui, tr, view.borrow().current.as_deref());
    });
    let _test = if screens { Some(inspect(&ui)?) } else { None };
    slint::run_event_loop_until_quit()?;
    refresh.stop();
    if let Err(e) = worker.shutdown() {
        platform::fatal(&format!("墨流采集或保存异常 · {e}"));
    }
    Ok(())
}
#[derive(Default)]
struct ViewVisible(Cell<bool>);
impl ViewVisible {
    fn set(&self, shown: bool, tx: &mpsc::Sender<Command>) {
        if self.0.replace(shown) != shown {
            let _ = tx.send(Command::Visible(shown));
        }
    }
}

/// 仅限 --screenshots 的独立进程。全程使用内存样本，不读取真实用户记录或触发 UAC。
fn inspect(ui: &Desktop) -> Result<Timer> {
    use slint::platform::{PointerEventButton, WindowEvent};
    let dest = std::env::current_dir()?.join(".qa");
    std::fs::create_dir_all(&dest)?;
    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut step: usize = 0;
    timer.start(TimerMode::Repeated, Duration::from_millis(420), move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let pointer = |x, y, click| {
            let position = slint::LogicalPosition::new(x, y);
            ui.window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            if click {
                ui.window().dispatch_event(WindowEvent::PointerPressed {
                    position,
                    button: PointerEventButton::Left,
                });
                ui.window().dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
            }
        };
        // 顶栏和表格使用窗口逻辑坐标，截图覆盖实际点击路径，不移动系统鼠标。
        let click = |x, y| {
            pointer(x, y, true);
            pointer(86., 24., false);
        };
        let key = |s: SharedString| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: s.clone() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: s });
        };
        // 仅在隔离截图中模拟权限与无订阅状态，不启动采集。
        if matches!(step, 33..=35 | 52) {
            ui.set_system_on(false);
            ui.set_system_pending(step == 35);
            ui.set_sys_status(
                if step == 35 {
                    "等待 Windows 授权"
                } else {
                    "需授权系统采集"
                }
                .into(),
            );
            ui.set_current_plan(PlanInfo::default());
        }
        if step == 36 {
            ui.set_system_auto(true);
            ui.set_system_on(true);
            ui.set_system_pending(false);
            ui.set_sys_status("系统采集中".into());
        }
        // 同一窗口连续渲染短值、长值与换单位的极端情况，便于检查四项指标是否横跳。
        if (40..=42).contains(&step) {
            let amounts = [
                ["0 B/s", "7 B/s", "0 B", "1"],
                ["1023 MB/s", "99.9 GB/s", "1023 GB", "99999"],
                ["1.48 KB/s", "633 B/s", "1.31 GB", "70"],
            ][step - 40];
            ui.set_metrics(model(
                ["下载速度", "上传速度", "今日已记录", "活跃连接"]
                    .into_iter()
                    .zip(amounts)
                    .map(|(title, n)| stat(title, n.to_owned(), 0, 0.)),
            ));
        }
        // 下载、校验和失败只注入截图的显示状态，演示进程不创建下载任务或安装包。
        if (85..=88).contains(&step) {
            let mut info = ui.get_update_info();
            if step == 85 || step == 86 {
                info.phase = crate::UpdatePhase::Downloading;
                info.percent = if step == 85 { 62 } else { 100 };
            } else if step == 87 {
                info.phase = crate::UpdatePhase::Ready;
                info.installable = true;
            } else {
                info.phase = crate::UpdatePhase::Failed;
                info.version = Default::default();
                info.message = "无法连接 GitHub，请检查网络后重试".into();
                info.error = true;
            }
            ui.set_update_info(info);
        }
        let bitmap = ui.window().take_snapshot().unwrap();
        image::save_buffer(
            dest.join(format!("page-{step}.png")),
            bitmap.as_bytes(),
            bitmap.width(),
            bitmap.height(),
            image::ColorType::Rgba8,
        )
        .unwrap();
        match step {
            0 => click(265., 26.),
            1 => ui.invoke_navigate(2),
            2 => {
                if let Some(row) = ui.get_entries().row_data(2) {
                    ui.invoke_pick(row.key);
                }
            }
            3 => ui.invoke_navigate(3),
            4 => click(382., 26.),
            5 => ui.invoke_navigate(5),
            6 => ui.invoke_navigate(0),
            7 => click(785., 26.),
            8 => click(383., 323.),
            9 => key(slint::platform::Key::DownArrow.into()),
            10 => key(slint::platform::Key::Return.into()),
            11 => ui.invoke_back(),
            12 => click(483., 90.),
            13 => click(375., 205.),
            14 => ui.invoke_navigate(1),
            15 => ui.invoke_navigate(2),
            16 => {
                ui.set_term("chrome".into());
                ui.set_second_search(true);
                ui.set_list_term("github".into());
                ui.set_show_chart(true);
                ui.invoke_arrange_detail(SortKey {
                    column: Column::Download,
                    ascending: false,
                });
            }
            17 => ui.invoke_navigate(3),
            18 => ui.invoke_navigate(4),
            19 => ui.invoke_navigate(5),
            20..=23 => ui.set_section((step - 19) as i32),
            24 => {
                ui.set_retention("0".into());
                ui.invoke_save();
                ui.set_confirming(true);
            }
            25 => {
                ui.invoke_reset_form();
                ui.invoke_navigate(0);
                ui.window().set_size(slint::LogicalSize::new(1220., 800.));
            }
            26 => {
                if let Some(row) = ui.get_entries().row_data(2) {
                    ui.invoke_watch_connection(row, 2);
                }
            }
            27 => pointer(247., 407., false),
            28 => ui.invoke_navigate(1),
            29 => ui.invoke_navigate(2),
            30 => {
                ui.set_range(5);
                ui.set_show_chart(true);
                ui.invoke_update();
            }
            31 => ui.invoke_navigate(4),
            32 => {
                ui.window().set_size(slint::LogicalSize::new(854., 560.));
                ui.invoke_switch_theme(false);
                ui.invoke_navigate(0);
            }
            33 => {
                ui.invoke_navigate(5);
                ui.set_section(1);
            }
            34 | 35 => {}
            36 => ui.set_section(2),
            37 => ui.set_section(3),
            38 => ui.set_section(4),
            39 => ui.invoke_navigate(0),
            40 | 41 => {}
            42 => ui.invoke_navigate(5),
            43 => {
                ui.set_font_px(18);
                ui.set_night(true);
            }
            44 => ui.invoke_save(),
            45 => ui.invoke_navigate(0),
            46 => ui.invoke_navigate(1),
            47 => ui.invoke_navigate(2),
            48 => ui.invoke_navigate(3),
            49 => ui.invoke_navigate(4),
            50 => ui.invoke_navigate(5),
            51 => ui.invoke_navigate(0),
            52 => {
                ui.window().set_size(slint::LogicalSize::new(1366., 768.));
                ui.invoke_switch_theme(false);
            }
            53 => {
                ui.window().set_size(slint::LogicalSize::new(1920., 1080.));
                ui.invoke_switch_theme(true);
            }
            // 还原标准字号后通过实际控件核对同域名下钻、日期返回与主题预览。
            54 => {
                ui.window().set_size(slint::LogicalSize::new(854., 560.));
                ui.invoke_navigate(5);
                ui.set_font_px(14);
                ui.set_night(false);
                ui.invoke_save();
            }
            55 => ui.invoke_navigate(1),
            56 => click(422., 473.),
            57 => click(782., 27.),
            58 => click(34., 81.),
            59 => ui.invoke_navigate(3),
            60 => click(87., 406.),
            61 => click(34., 81.),
            62 => ui.invoke_navigate(0),
            63 => {
                pointer(377., 314., true);
                pointer(377., 314., true);
            }
            64 => ui.invoke_navigate(0),
            65 => click(808., 213.),
            66 => click(766., 171.),
            67 => click(783., 26.),
            68 => click(825., 26.),
            69 => click(747., 179.),
            70 => click(34., 81.),
            71 => click(564., 323.),
            72 => ui.invoke_reset_form(),
            // 只走示例版数据和真实控件。覆盖更新入口、跳过后手动检查、草稿和双主题。
            73 => {
                ui.invoke_navigate(0);
                ui.invoke_switch_theme(false);
            }
            74 => click(825., 26.),
            75 => click(78., 389.),
            76 => click(765., 235.),
            77 => {
                ui.set_font_px(18);
                ui.set_night(true);
            }
            78 => ui.invoke_update_action(crate::UpdateAction::Skip),
            79 => ui.invoke_update_action(crate::UpdateAction::Check),
            80 => ui.invoke_back(),
            81 => click(458., 319.),
            82 => {
                ui.invoke_reset_form();
                ui.window().set_size(slint::LogicalSize::new(1220., 800.));
                ui.invoke_show_updates();
            }
            83 => ui.invoke_update_action(crate::UpdateAction::Later),
            84 => {
                ui.window().set_size(slint::LogicalSize::new(854., 560.));
                ui.invoke_update_action(crate::UpdateAction::Check);
            }
            85..=87 => {}
            _ => {
                let _ = slint::quit_event_loop();
            }
        }
        step += 1;
    });
    Ok(timer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_keeps_query_and_unsaved_form_at_both_scales() {
        use slint::platform::{
            Platform, PlatformError, WindowAdapter, WindowEvent,
            software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        };
        struct TestPlatform;
        impl Platform for TestPlatform {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        slint::platform::set_platform(Box::new(TestPlatform)).unwrap();
        let ui = Desktop::new().unwrap();
        ui.set_preview(true);
        let mut view = View::default();
        let (tx, rx) = mpsc::channel();
        let visible = ViewVisible::default();
        for (version, night, scale) in [(1, false, 1.0), (2, true, 1.5)] {
            ui.window().dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
            ui.show().unwrap();
            visible.set(true, &tx);
            assert!(matches!(rx.recv().unwrap(), Command::Visible(true)));
            ui.set_page(2);
            ui.set_route(2);
            ui.set_term("Player".into());
            ui.set_list_term("UDP".into());
            ui.set_page_num(3);
            ui.set_scope_node("DIRECT".into());
            let mut state = State {
                preview: true,
                settings_version: version,
                q: query(&ui),
                ..Default::default()
            };
            state.settings.appearance = if night {
                Appearance::Night
            } else {
                Appearance::Qingchuan
            };
            view.show(&ui, &state, true);
            ui.hide().unwrap();
            visible.set(false, &tx);
            assert!(matches!(rx.recv().unwrap(), Command::Visible(false)));
            ui.show().unwrap();
            visible.set(true, &tx);
            visible.set(true, &tx);
            assert!(matches!(rx.recv().unwrap(), Command::Visible(true)));
            assert!(rx.try_recv().is_err());
            view.show(&ui, &state, true);
            assert_eq!(query(&ui), state.q);
            assert_eq!(ui.get_visible_night(), night);
            assert_eq!(ui.window().scale_factor(), scale);
            ui.set_page(5);
            ui.set_retention("17".into());
            ui.set_night(!night);
            ui.set_font_px(18);
            ui.hide().unwrap();
            visible.set(false, &tx);
            ui.show().unwrap();
            visible.set(true, &tx);
            view.show(&ui, &state, false);
            assert_eq!(ui.get_page(), 5);
            assert_eq!(ui.get_retention(), "17");
            assert_eq!(ui.get_night(), !night);
            assert_eq!(ui.get_font_px(), 18);
            ui.hide().unwrap();
            visible.set(false, &tx);
            for expected in [false, true, false] {
                assert!(matches!(rx.recv().unwrap(),Command::Visible(shown) if shown==expected));
            }
        }
    }

    #[test]
    fn live_grouping_uses_all_matching_connections_and_excludes_residual_count() {
        let chrome = Flow {
            app: "Chrome".into(),
            route: Route::Proxy,
            host: "github.com".into(),
            bytes: Bytes { down: 100, up: 10 },
            id: "one".into(),
            ..Default::default()
        };
        let direct = Flow {
            id: "two".into(),
            route: Route::Direct,
            bytes: Bytes { down: 10, up: 20 },
            ..chrome.clone()
        };
        let other = Flow {
            id: "clash:residual".into(),
            app: "待确认".into(),
            route: Route::Unknown,
            bytes: Bytes { down: 14, up: 2 },
            ..Flow::default()
        };
        let apps = live_apps(
            &[&chrome, &direct, &other],
            SortKey {
                column: Column::Count,
                ascending: false,
            },
        );
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].count, 2);
        assert_eq!(apps[0].rate, Bytes { down: 110, up: 30 });
        assert_eq!(apps[0].routes[0], chrome.bytes);
        assert_eq!(apps[0].routes[1], direct.bytes);
        assert_eq!(apps[1].count, 0);
        assert!(live_matches(&chrome, "Chrome", "github"));
        assert!(!live_matches(&chrome, "Chrom", "github"));
        assert!(!live_matches(&chrome, "Chrome", "steam"));
    }
    #[test]
    fn pinned_row_follows_connection_not_application_or_sample_index() {
        let entry = |key: &str, n: &str| Entry {
            key: key.into(),
            name: "Chrome".into(),
            down: n.into(),
            ..Default::default()
        };
        let pinned = entry("B", "0 B/s");
        let mut rows = vec![
            entry("B", "2 MB/s"),
            entry("A", "1 MB/s"),
            entry("C", "110 B/s"),
        ];
        keep_position(&mut rows, 1, pinned.clone());
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].key, "B");
        assert_eq!(rows[1].down, "2 MB/s");
        rows.remove(1);
        keep_position(&mut rows, 1, pinned);
        assert_eq!(rows[1].down, "暂无活动");
        assert_eq!(rows[1].up, "—");
        assert_eq!(rows[2].key, "C");
    }

    #[test]
    fn history_uses_column_peaks_and_keeps_zero_empty() {
        let point = |proxy, direct| {
            [
                Bytes { down: proxy, up: 0 },
                Bytes {
                    down: direct,
                    up: 0,
                },
                Bytes::default(),
                Bytes::default(),
            ]
        };
        let report = crate::data::Report {
            labels: vec!["12-31".into(), "01-01".into(), "01-02".into()],
            points: vec![point(2000, 10), point(1000, 20), point(0, 0)],
            ..Default::default()
        };
        let order = SortKey {
            column: Column::Time,
            ascending: true,
        };
        let days = history_rows(&report, order, false);
        let row = days.row_data(0).unwrap();
        assert_eq!(row.label, "12-31");
        assert_eq!(row.values.row_data(0).unwrap().fraction, 1.);
        assert_eq!(row.values.row_data(1).unwrap().fraction, 0.5);
        assert_eq!(row.values.row_data(2).unwrap().amount, "—");
        assert!(
            days.row_data(2)
                .unwrap()
                .values
                .iter()
                .all(|cell| cell.fraction == 0.)
        );
        let sorted = history_rows(
            &report,
            SortKey {
                column: Column::Total,
                ascending: true,
            },
            true,
        );
        assert_eq!(sorted.row_data(0).unwrap().label, "01-02");
        assert_eq!(
            sorted
                .row_data(2)
                .unwrap()
                .values
                .row_data(4)
                .unwrap()
                .fraction,
            1.
        );
        assert_eq!(report.labels[0], "12-31");
    }
}
