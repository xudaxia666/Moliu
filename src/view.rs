use crate::{
    Column, Desktop, Entry, Period, PlanInfo, Rank, SortKey, Stat, chart,
    data::{Query, Settings},
    engine::{Command, State, Worker},
    model::*,
    platform,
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
        if q.range == 5 {
            q.date = ui.get_start_date().to_string();
            q.end_date = ui.get_end_date().to_string();
        }
        if page == 2 {
            q.term = ui.get_term().to_string();
            q.list_term = ui.get_list_term().to_string();
            q.filter = ui.get_route();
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

#[derive(Default)]
struct View {
    icons: HashMap<String, Option<Image>>,
    current: Option<Arc<State>>,
    requested: Query,
    version: u64,
    prev_detail: Option<Flow>,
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
            key: format!("{}\n{}\n{}", f.id, f.route as i32, f.node).into(),
            name: f.app.clone().into(),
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
        ui.set_ranks(model(groups.into_iter().map(|(key, (v, path))| {
            let icon = if group == 0 { self.icon(path) } else { None };
            let [x, y, z, other] = v.map(|n| n.total() as f32 / max);
            Rank {
                name: key.into(),
                a: bytes(v[0].total()).into(),
                b: bytes(v[1].total()).into(),
                c: if !state.system && v[2].total() == 0 {
                    "—".into()
                } else {
                    bytes(v[2].total()).into()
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
            ui.set_font_px(state.settings.font_size.into());
            ui.set_keep_tray(state.settings.tray);
            ui.set_auto_check(state.settings.auto);
            ui.set_budget(state.settings.budget.to_string().into());
            ui.set_spike(state.settings.spike.to_string().into());
            ui.set_watch(state.settings.watch.clone().into());
            ui.set_retention(state.settings.retention.to_string().into());
            ui.set_auto_launch(!state.preview && platform::startup());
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
            let sort = ui.get_live_sort();
            live.sort_by(|a, b| sort.compare_flow(a, b));
            let mut entries = live
                .into_iter()
                .map(|f| self.row(f, true))
                .collect::<Vec<_>>();
            if let Ok(i) = usize::try_from(ui.get_watched_index()) {
                keep_position(&mut entries, i, ui.get_watched_row());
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
            chart::render(ui, state);
            return;
        }
        if state.q != query(ui) {
            if state.error.is_empty() || state.q.page != page {
                ui.set_entries(Default::default());
                ui.set_ranks(Default::default());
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
            }
            return;
        }
        if !force
            && self
                .current
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(&old.report, &state.report))
        {
            // 窗口缩放时仅重画当前查询的曲线，不重新查询，也不重建列表和选中状态。
            let size = ui.get_plot().size();
            if matches!(page, 2 | 3) && (size.width, size.height) != chart::plot_size(ui) {
                chart::render(ui, state);
            }
            return;
        }
        ui.set_dates(state.report.range_label.clone().into());
        ui.set_summary(stats(state.report.totals, state.system));
        match page {
            1 => self.usage(ui, state),
            2 => {
                chart::render(ui, state);
                ui.set_has_next(state.report.next);
                let sel = ui.get_selected();
                let mut entries = vec![];
                // 查询切换后不能沿用上次选中行的进程和链路。无新增字节的活跃连接只存在于实时快照。
                self.prev_detail = None;
                for f in &state.report.rows {
                    let entry = self.row(f, false);
                    if entry.key == sel {
                        self.prev_detail = Some(f.clone());
                    }
                    entries.push(entry);
                }
                if !sel.is_empty() && self.prev_detail.is_none() && state.q.range == 0 {
                    self.prev_detail = state
                        .live
                        .iter()
                        .find(|f| {
                            format!("{}\n{}\n{}", f.id, f.route as i32, f.node) == sel.as_str()
                        })
                        .cloned();
                }
                if self.prev_detail.is_none() {
                    ui.set_selected(Default::default());
                }
                if let Some(f) = &self.prev_detail {
                    let chain = if f.chain.is_empty() {
                        f.route.label()
                    } else {
                        &f.chain
                    };
                    let rule = if f.rule.is_empty() {
                        "未提供"
                    } else {
                        &f.rule
                    };
                    let elapsed = (f.last - f.start).max(0);
                    ui.set_detail(Entry {
                        code: f.route as i32,
                        track: format!(
                            "{}     →     {}     →     {}:{}",
                            f.app, chain, f.host, f.port
                        )
                        .into(),
                        meta: format!(
                            "命中规则   {}       协议   {}       IP   {}",
                            rule, f.protocol, f.ip
                        )
                        .into(),
                        address: format!(
                            "开始   {}      最后活动   {}      活动跨度   {} 分 {} 秒",
                            datetime(f.start, "%m-%d %H:%M:%S"),
                            datetime(f.last, "%m-%d %H:%M:%S"),
                            elapsed / 60,
                            elapsed % 60
                        )
                        .into(),
                        name: if f.path.is_empty() {
                            "进程路径未提供".into()
                        } else {
                            f.path.clone().into()
                        },
                        ..Default::default()
                    });
                }
                ui.set_entries(model(entries));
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
        font_size: ui.get_font_px().into(),
        retention: retention as i32,
        budget: num(ui.get_budget())?,
        spike: num(ui.get_spike())?,
        watch,
        auto: ui.get_auto_check(),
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
    let worker = Worker::spawn(preview);
    let tx = worker.send.clone();
    let tray = Rc::new((!preview).then(platform::Tray::new));
    let visible = Rc::new(ViewVisible::default());
    let view = Rc::new(RefCell::new(View::default()));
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
    let weak = ui.as_weak();
    ui.on_pick(move |key| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_page() == 0 {
            if let Some(row) = ui.get_entries().iter().find(|row| row.key == key) {
                ui.set_page(2);
                ui.set_range(0);
                ui.set_page_num(0);
                ui.set_route(row.code);
                ui.set_list_term(Default::default());
                ui.set_term(row.address);
                ui.set_selected(key);
            }
        } else {
            ui.set_selected(if ui.get_selected() == key {
                Default::default()
            } else {
                key
            });
        }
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
    let v = view.clone();
    ui.window().on_close_requested(move || {
        if can_hide
            && v.borrow()
                .current
                .as_ref()
                .is_none_or(|state| state.settings.tray)
        {
            seen.0.set(false);
            if let Some(ui) = weak.upgrade() {
                let _ = ui.hide();
            }
            CloseRequestResponse::KeepWindowShown
        } else {
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        }
    });
    if !hidden || !can_hide {
        ui.show()?;
        visible.0.set(true);
    }
    let rendered = Cell::new(0);
    sync_brand(&ui, &rendered);
    let weak = ui.as_weak();
    let updates = worker.updates.clone();
    let refresh = Timer::default();
    refresh.start(TimerMode::Repeated, Duration::from_millis(145), move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let tr = tray.as_ref().as_ref();
        if let Some(tray) = tr {
            let action = tray.action();
            match action {
                1 | 2 => {
                    platform::show(&ui);
                    visible.0.set(true);
                    if action == 2 {
                        ui.invoke_navigate(4);
                    } else {
                        ui.invoke_update();
                    }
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
        }
    });
    let _test = if screens { Some(inspect(&ui)?) } else { None };
    slint::run_event_loop_until_quit()?;
    refresh.stop();
    drop(worker);
    Ok(())
}
#[derive(Default)]
struct ViewVisible(Cell<bool>);

/// 仅限 --screenshots 的独立进程。全程使用内存样本，不读取真实用户记录或触发 UAC。
fn inspect(ui: &Desktop) -> Result<Timer> {
    use slint::platform::{PointerEventButton, WindowEvent};
    let dest = std::env::current_dir()?.join(".qa");
    std::fs::create_dir_all(&dest)?;
    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut step: usize = 0;
    timer.start(TimerMode::Repeated, Duration::from_millis(720), move || {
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
        let nav = |x| {
            pointer(x, 30., true);
            pointer(162., 30., false);
        };
        if step == 3 {
            if let Some(row) = ui.get_entries().row_data(2) {
                ui.invoke_pick(row.key);
            }
            step += 1;
            return;
        }
        // 只在隔离截图中覆盖展示状态，验证未授权、空订阅不会压住操作入口。
        if matches!(step, 33 | 34 | 54 | 55) {
            ui.set_system_on(false);
            ui.set_system_pending(step == 55);
            ui.set_sys_status(
                if step == 55 {
                    "等待 Windows 授权"
                } else {
                    "需授权系统采集"
                }
                .into(),
            );
            ui.set_current_plan(PlanInfo::default());
        }
        if step == 56 {
            ui.set_system_auto(true);
            ui.set_system_on(true);
            ui.set_system_pending(false);
            ui.set_sys_status("系统采集中".into());
        }
        // 同一窗口连续渲染短值、长值与换单位的极端情况，便于检查四项指标是否横跳。
        if (36..=38).contains(&step) {
            let amounts = [
                ["0 B/s", "7 B/s", "0 B", "1"],
                ["1023 MB/s", "99.9 GB/s", "1023 GB", "99999"],
                ["1.48 KB/s", "633 B/s", "1.31 GB", "70"],
            ][step - 36];
            ui.set_metrics(model(
                ["下载速度", "上传速度", "今日已记录", "活跃连接"]
                    .into_iter()
                    .zip(amounts)
                    .map(|(title, n)| stat(title, n.to_owned(), 0, 0.)),
            ));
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
            0 => nav(311.),
            1 => nav(410.),
            2 => {}
            4 => nav(507.),
            5 => nav(605.),
            6 => nav(809.),
            7 => {
                ui.window().set_size(slint::LogicalSize::new(1000., 640.));
                ui.invoke_navigate(0);
            }
            8 => {
                ui.invoke_navigate(2);
                ui.set_route(3);
                ui.invoke_update();
            }
            9 => {
                ui.window().set_size(slint::LogicalSize::new(1220., 800.));
                ui.invoke_navigate(1);
            }
            10 => pointer(1010., 377., false),
            11 => ui.invoke_navigate(0),
            12 => pointer(284., 534., true),
            13 => pointer(1145., 500., true),
            14 => pointer(1145., 500., true),
            15 => ui.invoke_navigate(2),
            16 => {
                pointer(726., 365., true);
                for key in ["y", "o", "u"] {
                    ui.window()
                        .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
                    ui.window()
                        .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
                }
            }
            17 => pointer(932., 408., true),
            18 => pointer(740., 437., false),
            19 => ui.invoke_navigate(3),
            20 => pointer(1158., 454., true),
            21 => pointer(1158., 454., true),
            22 => {
                ui.window().set_size(slint::LogicalSize::new(1000., 640.));
                ui.invoke_navigate(1);
            }
            23 => ui.invoke_navigate(3),
            24 => ui.invoke_navigate(4),
            25 => ui.invoke_navigate(5),
            26 => {
                // 只验证表单校验和确认提示，演示进程也不执行清除。
                ui.set_retention("0".into());
                ui.invoke_save();
                ui.set_confirming(true);
            }
            27 => {
                ui.set_retention("30".into());
                ui.invoke_navigate(2);
                ui.set_range(5);
                ui.invoke_update();
            }
            28 => {
                ui.window().set_size(slint::LogicalSize::new(1220., 800.));
                ui.invoke_navigate(0);
                ui.set_route(1);
                ui.invoke_update();
            }
            29 => pointer(613., 270., false),
            30 => pointer(313., 533., true),
            31 => pointer(1133., 455., true),
            32 => ui.invoke_navigate(0),
            33 => ui.invoke_navigate(5),
            34 => pointer(421., 763., true),
            35 => {
                pointer(161., 30., true);
                ui.window().set_size(slint::LogicalSize::new(854., 560.));
                ui.invoke_navigate(0);
            }
            36 | 37 => {}
            38 => ui.invoke_navigate(5),
            39 => pointer(374., 301., true),
            40 => ui.invoke_save(),
            41 => ui.invoke_navigate(0),
            42 => ui.invoke_navigate(1),
            43 => ui.invoke_navigate(2),
            44 => ui.invoke_navigate(3),
            45 => ui.invoke_navigate(4),
            46 => ui.invoke_navigate(5),
            47 => pointer(207., 301., true),
            48 => ui.invoke_navigate(0),
            49 => ui.invoke_navigate(5),
            50 => pointer(319., 301., true),
            51 => ui.invoke_save(),
            52 => ui.invoke_navigate(0),
            53 => ui.invoke_navigate(5),
            54 | 55 => {}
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
