use image::{
    ExtendedColorType,
    codecs::ico::{IcoEncoder, IcoFrame},
    imageops::FilterType,
};
use std::{
    env,
    fs::{self, File},
    path::PathBuf,
};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    // 应用窗口与托盘共用同一份源图，构建期生成不同 DPI 的资源。
    for name in ["moliu", "river"] {
        let path = format!("assets/{name}.png");
        println!("cargo:rerun-if-changed={path}");
        let image = image::open(&path).unwrap();
        let dim = if name == "river" { 480 } else { 144 };
        image
            .resize(dim, dim, FilterType::Lanczos3)
            .save(out.join(format!("{name}.png")))
            .unwrap();
        if name == "moliu" {
            let frames = [16, 20, 24, 32, 40, 48, 64, 128, 256].map(|n| {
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
