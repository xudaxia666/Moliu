use crate::{
    Desktop, PlotBounds,
    engine::State,
    model::{Bytes, Totals, bytes, datetime, speed},
};
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString};
use tiny_skia::{
    Color, FillRule, GradientStop, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap, Point,
    SpreadMode, Stroke, Transform,
};

const ROUTES: [[u8; 3]; 4] = [
    [18, 100, 242],
    [4, 191, 138],
    [247, 155, 49],
    [150, 131, 229],
];

// Slint 布局使用逻辑像素，位图和笔宽按窗口实际缩放比例绘制。
pub fn plot_size(ui: &Desktop) -> (u32, u32) {
    let bounds = ui.global::<PlotBounds>();
    let scale = ui.window().scale_factor();
    (
        (bounds.get_inner_width() * scale).round().clamp(1., 8192.) as u32,
        (bounds.get_inner_height() * scale).round().clamp(1., 2048.) as u32,
    )
}
pub fn selected(totals: Totals, code: i32) -> Bytes {
    if (1..=4).contains(&code) {
        return totals[code as usize - 1];
    }
    let mut n = Bytes::default();
    for b in totals {
        n += b;
    }
    n
}
fn curve(
    pix: &mut Pixmap,
    data: &[f32],
    top: f32,
    rgb: [u8; 3],
    shade: bool,
    live: bool,
    scale: f32,
) {
    if data.len() < 2 || data.iter().all(|&n| n == 0.) {
        return;
    }
    let w = pix.width() as f32;
    let h = pix.height() as f32;
    let radius = 3.6 * scale;
    let x_max = if live { w - radius } else { w };
    let at = |v: f32| (h - 2. * scale) * (1. - v / top) + scale;
    let mut path = PathBuilder::new();
    for (i, &v) in data.iter().enumerate() {
        let x = x_max * i as f32 / (data.len() - 1) as f32;
        let y = at(v);
        if i == 0 {
            path.move_to(x, y);
        } else {
            path.line_to(x, y);
        }
    }
    let [r, g, b] = rgb;
    let mut paint = Paint::default();
    // 浅色主题仅在主曲线下铺色，避免多条低流量曲线叠加后难以辨认。
    if shade {
        let mut fill = path.clone();
        fill.line_to(x_max, h);
        fill.line_to(0., h);
        fill.close();
        paint.shader = LinearGradient::new(
            Point::from_xy(0., 0.),
            Point::from_xy(0., h),
            vec![
                GradientStop::new(0., Color::from_rgba8(r, g, b, 55)),
                GradientStop::new(1., Color::from_rgba8(r, g, b, 4)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap();
        if let Some(p) = fill.finish() {
            pix.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
    paint.set_color_rgba8(r, g, b, 255);
    let stroke = Stroke {
        width: scale * if live && shade { 2.3 } else { 2.0 },
        line_join: LineJoin::Round,
        ..Default::default()
    };
    if let Some(p) = path.finish() {
        pix.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
    }
    if live {
        let y = at(data[data.len() - 1]);
        if let Some(end) = PathBuilder::from_circle(x_max, y, radius) {
            pix.fill_path(&end, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
}
fn labels(input: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(slint::VecModel::from(
        input
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}
pub fn render(ui: &Desktop, state: &State) {
    let real = ui.get_page() == 0;
    let mut series: [Vec<f32>; 4] = Default::default();
    let mut ticks = vec![];
    let mut tips = vec![];
    if real {
        let count = if ui.get_span() == 0 { 60 } else { 300 };
        let code = ui.get_route();
        for i in 0..count {
            let ts = state.t - (count - 1 - i) as i64;
            ticks.push(datetime(ts, "%H:%M:%S"));
            let n = (i + state.points.len())
                .checked_sub(count)
                .and_then(|idx| state.points.get(idx));
            let rate = n.map(|v| selected(*v, code)).unwrap_or_default();
            series[0].push(rate.down as f32);
            series[1].push(rate.up as f32);
            tips.push(if n.is_some() {
                format!(
                    "{}\n下载    {}\n上传    {}",
                    ticks[i],
                    speed(rate.down),
                    speed(rate.up)
                )
            } else {
                "尚未采样".into()
            });
        }
    } else {
        ticks.clone_from(&state.report.labels);
        for (i, b) in state.report.points.iter().enumerate() {
            for (v, n) in series.iter_mut().zip(b) {
                v.push(n.total() as f32);
            }
            tips.push(format!(
                "{}\n代理    {}\n直连    {}\n未经过    {}\n待确认    {}",
                ticks[i],
                bytes(b[0].total()),
                bytes(b[1].total()),
                bytes(b[2].total()),
                bytes(b[3].total())
            ));
        }
    }
    let max = series.iter().flatten().copied().fold(1024f32, f32::max);
    let step = if max > 1048576. { 1048576. } else { 1024. };
    let top = (max * 1.08 / step).ceil() * step;
    let (width, height) = plot_size(ui);
    let mut pix = Pixmap::new(width, height).unwrap();
    for (i, values) in series.iter().enumerate() {
        curve(
            &mut pix,
            values,
            top,
            ROUTES[i],
            i == 0,
            real,
            ui.window().scale_factor(),
        );
    }
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(pix.width(), pix.height());
    buffer.make_mut_bytes().copy_from_slice(pix.data());
    ui.set_plot(Image::from_rgba8_premultiplied(buffer));
    let steps = if ui.get_page() == 2 { 2 } else { 4 };
    ui.set_y_labels(labels(
        (0..=steps)
            .rev()
            .map(|i| {
                let n = (i as f32 * top / steps as f32) as u64;
                if n == 0 {
                    "0".to_owned()
                } else if real {
                    speed(n)
                } else {
                    bytes(n)
                }
            })
            .collect(),
    ));
    let n = ticks.len().min(if real { 6 } else { 7 });
    ui.set_x_labels(labels(
        (0..n)
            .map(|i| ticks[i * (ticks.len() - 1) / (n - 1).max(1)].clone())
            .collect(),
    ));
    ui.set_hints(labels(tips));
}
