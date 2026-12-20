use crate::{
    Desktop, Entry, PlanInfo, Rank, Stat, chart,
    data::{Query, Settings},
    engine::{Command, State, Worker},
    model::*,
    platform,
};
use anyhow::{Result, anyhow, ensure};
use slint::{
    CloseRequestResponse, ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    SharedString, Timer, TimerMode, VecModel,
};
use std::{
    cell::{Cell, RefCell},
    cmp::Reverse,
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
            q.filter = ui.get_route();
            q.sort = ui.get_order();
            q.offset = ui.get_page_num();
        }
    }
    q
}
#[derive(Default)]
struct View {
    icons: HashMap<String, Option<Image>>,
    current: Option<Arc<State>>,
    requested: Query,
    version: u64,
    prev_detail: Option<Flow>,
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
        groups.sort_by_key(|(key, (a, _))| (Reverse(chart::selected(*a, 0).total()), *key));
        let max = groups
            .first()
            .map(|(_, v)| chart::selected(v.0, 0).total())
            .unwrap_or(0)
            .max(1) as f32;
        let selected = ui.get_selected();
        let focus = groups
            .iter()
            .find(|(k, _)| *k == selected.as_str())
            .or_else(|| groups.first())
            .map(|(k, _)| *k)
            .unwrap_or("");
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
                ..Default::default()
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
        items.sort_by_key(|((k, _, _), b)| (Reverse(b.total()), *k));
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
        ui.set_status(state.status.clone().into());
        ui.set_sys_status(state.sys_status.clone().into());
        ui.set_transport(state.transport.clone().into());
        ui.set_warning(state.error.clone().into());
        ui.set_notice(state.message.clone().into());
        ui.set_plan_error(state.plan_error.clone().into());
        ui.set_monthly(bytes(state.monthly).into());
        if self.version != state.settings_version {
            self.version = state.settings_version;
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
                .map(|p| {
                    format!(
                        "{}     剩余 {}（本机估算）     到期 {}",
                        p.name, p.remains, p.expiration
                    )
                })
                .unwrap_or_default()
                .into(),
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
                stat("↓  下载速度", measure(rate.down), 0, 0.),
                stat("↑  上传速度", measure(rate.up), 0, 0.),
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
            live.sort_by_key(|f| (Reverse(f.bytes.total()), &f.host));
            ui.set_entries(model(live.into_iter().map(|f| self.row(f, true))));
            chart::render(ui, state);
            return;
        }
        if state.q != query(ui) {
            if state.error.is_empty() || state.q.page != page {
                ui.set_entries(Default::default());
                ui.set_ranks(Default::default());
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
                ui.set_periods(model(
                    state
                        .report
                        .labels
                        .iter()
                        .zip(&state.report.points)
                        .rev()
                        .map(|(label, v)| Rank {
                            name: label.clone().into(),
                            a: bytes(v[0].total()).into(),
                            b: bytes(v[1].total()).into(),
                            c: if !state.system && v[2].total() == 0 {
                                "—".into()
                            } else {
                                bytes(v[2].total()).into()
                            },
                            alt: bytes(v[3].total()).into(),
                            icon_text: bytes(chart::selected(*v, 0).total()).into(),
                            ..Default::default()
                        }),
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
        "/river.png"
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
    let v = view.clone();
    ui.on_pick(move |key| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_page() == 0 {
            let current = v.borrow().current.clone();
            if let Some(data) = current
                && let Some(f) = data
                    .live
                    .iter()
                    .find(|f| key.as_str().split('\n').next() == Some(&f.id))
            {
                ui.set_page(2);
                ui.set_range(0);
                ui.set_page_num(0);
                ui.set_route(f.route as i32);
                ui.set_term(f.host.clone().into());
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
    use slint::Model;
    let dest = std::env::current_dir()?.join(".qa");
    std::fs::create_dir_all(&dest)?;
    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut step = 0;
    timer.start(TimerMode::Repeated, Duration::from_millis(720), move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if step == 3 {
            if let Some(row) = ui.get_entries().row_data(2) {
                ui.invoke_pick(row.key);
            }
            step += 1;
            return;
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
            0 => ui.invoke_navigate(1),
            1 => ui.invoke_navigate(2),
            2 => {}
            4 => ui.invoke_navigate(3),
            5 => ui.invoke_navigate(4),
            6 => ui.invoke_navigate(5),
            7 => {
                ui.window().set_size(slint::LogicalSize::new(1000., 640.));
                ui.invoke_navigate(0);
            }
            8 => {
                ui.invoke_navigate(2);
                ui.set_route(3);
                ui.invoke_update();
            }
            _ => {
                let _ = slint::quit_event_loop();
            }
        }
        step += 1;
    });
    Ok(timer)
}
