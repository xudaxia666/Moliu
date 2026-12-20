use crate::{
    Desktop,
    engine::State,
    model::{Bytes, Totals, bytes, datetime, speed},
};
use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString};
use tiny_skia::{
    Color, FillRule, GradientStop, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap, Point,
    SpreadMode, Stroke, Transform,
};

const ROUTES: [[u8; 3]; 4] = [
    [84, 183, 255],
    [73, 230, 173],
    [255, 179, 93],
    [176, 158, 230],
];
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
fn curve(pix: &mut Pixmap, data: &[f32], top: f32, rgb: [u8; 3]) {
    if data.len() < 2 || data.iter().all(|&n| n == 0.) {
        return;
    }
    let w = pix.width() as f32;
    let h = pix.height() as f32;
    let mut path = PathBuilder::new();
    for (i, &v) in data.iter().enumerate() {
        let x = w * i as f32 / (data.len() - 1) as f32;
        let y = (h - 3.) * (1. - v / top) + 1.;
        if i == 0 {
            path.move_to(x, y);
        } else {
            path.line_to(x, y);
        }
    }
    let [r, g, b] = rgb;
    let mut paint = Paint::default();
    let mut fill = path.clone();
    fill.line_to(w, h);
    fill.line_to(0., h);
    fill.close();
    paint.shader = LinearGradient::new(
        Point::from_xy(0., 0.),
        Point::from_xy(0., h),
        vec![
            GradientStop::new(0., Color::from_rgba8(r, g, b, 70)),
            GradientStop::new(1., Color::from_rgba8(r, g, b, 3)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )
    .unwrap();
    if let Some(p) = fill.finish() {
        pix.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
    }
    let stroke = Stroke {
        width: 3.6,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    if let Some(p) = path.finish() {
        for (width, alpha) in [(12., 15), (7., 28), (stroke.width, 255)] {
            paint.set_color_rgba8(r, g, b, alpha);
            pix.stroke_path(
                &p,
                &paint,
                &Stroke {
                    width,
                    ..stroke.clone()
                },
                Transform::identity(),
                None,
            );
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
    let mut pix = Pixmap::new(1700, if ui.get_page() == 2 { 192 } else { 372 }).unwrap();
    for (i, values) in series.iter().enumerate() {
        let c = if !real {
            ROUTES[i]
        } else if i == 0 {
            [84, 226, 228]
        } else {
            [255, 128, 109]
        };
        curve(&mut pix, values, top, c);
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
    let n = ticks.len().min(7);
    ui.set_x_labels(labels(
        (0..n)
            .map(|i| ticks[i * (ticks.len() - 1) / (n - 1).max(1)].clone())
            .collect(),
    ));
    ui.set_hints(labels(tips));
}
