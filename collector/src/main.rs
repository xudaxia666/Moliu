#![windows_subsystem = "windows"]
use moliu_collector::{Installation, client_pid, serve};

fn main() {
    // 受保护的程序只有一个固定入口，不能借任务启动界面、安装文件或修改授权。
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--etw-auto") {
        std::process::exit(2);
    }
    let Some(pid) = client_pid(args) else {
        std::process::exit(2);
    };
    let result = (|| -> anyhow::Result<()> {
        let target = Installation::current()?;
        target.verify_client(pid)?;
        serve(pid, || target.verify_client(pid), || Some(Ok(())))
    })();
    std::process::exit(i32::from(result.is_err()));
}
