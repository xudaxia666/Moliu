use image::{
    DynamicImage, ExtendedColorType,
    codecs::ico::{IcoEncoder, IcoFrame},
    imageops::FilterType,
};
use std::{
    env,
    fs::{self, File},
    path::PathBuf,
    process::Command,
};

fn build_collector() {
    // 采集端独立锁定依赖和编译目录。主程序升级、资源变化及 Slint 的特性不能改变授权副本。
    for path in [
        "collector/Cargo.toml",
        "collector/Cargo.lock",
        "collector/src",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let target = env::var("TARGET").unwrap();
    let cache = out.ancestors().nth(3).unwrap().join("moliu-collector");
    let mut cmd = Command::new(env::var_os("CARGO").unwrap());
    cmd.args(["rustc", "--locked", "--release", "--bin", "Collector"])
        .args(["--manifest-path", "collector/Cargo.toml", "--target-dir"])
        .arg(&cache)
        .args(["--target", &target])
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_MAKEFLAGS");
    if target.ends_with("-msvc") {
        // 去掉 PE 链接时间带来的无意义差异，让相同采集代码重建后仍可复用。
        cmd.args(["--", "-C", "link-arg=/Brepro"]);
    }
    assert!(
        cmd.status().expect("启动采集端构建失败").success(),
        "采集端构建失败"
    );
    let exe = cache.join(target).join("release/Collector.exe");
    println!("cargo:rustc-env=MOLIU_COLLECTOR={}", exe.display());
}

fn main() {
    println!("cargo:rustc-check-cfg=cfg(moliu_measure)");
    build_collector();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    // 应用窗口与托盘共用同一份源图，构建期生成不同 DPI 的资源。
    for name in ["moliu", "qingchuan"] {
        let path = format!("assets/{name}.png");
        println!("cargo:rerun-if-changed={path}");
        let mut image = image::open(&path).unwrap();
        if name == "moliu" {
            // 以高清原稿的红白分界和圆角遮罩生成双色图标。先处理透明像素，再从母版独立缩放各档，避免小尺寸出现杂色轮廓。
            let mut pixels = image.into_rgba8();
            let (width, height) = pixels.dimensions();
            for (x, y, pixel) in pixels.enumerate_pixels_mut() {
                let [_, g, b, a] = pixel.0;
                let edge_x = x.min(width - 1 - x);
                let edge_y = y.min(height - 1 - y);
                let inside = (edge_x > width / 12 && edge_y > height / 12)
                    || (edge_x > width / 45 && edge_y > height / 5)
                    || (edge_y > height / 40 && edge_x > width / 5);
                let alpha = if inside || a >= 128 { 255 } else { 0 };
                pixel.0 = if g.min(b) > 148 && a >= 128 {
                    [255, 255, 255, alpha]
                } else {
                    [229, 56, 39, alpha]
                };
            }
            image = DynamicImage::ImageRgba8(pixels);
        }
        let dim = if name == "moliu" { 256 } else { 1320 };
        image
            .resize(dim, dim, FilterType::Lanczos3)
            .save(out.join(format!("{name}.png")))
            .unwrap();
        if name == "moliu" {
            // 单独导出抗锯齿的高清图标，供桌面快捷方式和项目展示使用。
            image
                .resize_exact(1024, 1024, FilterType::Lanczos3)
                .save(out.join("moliu-hd.png"))
                .unwrap();
            let frames = [16, 20, 24, 28, 32, 36, 40, 42, 48, 56, 64, 84, 96, 128, 256].map(|n| {
                let rgba = image.resize_exact(n, n, FilterType::Lanczos3).to_rgba8();
                IcoFrame::as_png(&rgba, n, n, ExtendedColorType::Rgba8).unwrap()
            });
            IcoEncoder::new(File::create(out.join("moliu.ico")).unwrap())
                .encode_images(&frames)
                .unwrap();
        }
    }
    let rc = out.join("moliu.rc");
    fs::write(
        &rc,
        format!(
            "1 ICON \"{}\"\n",
            out.join("moliu.ico")
                .display()
                .to_string()
                .replace('\\', "/")
        ),
    )
    .unwrap();
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_required()
        .unwrap();
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent-light".into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
}
