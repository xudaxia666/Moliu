#![windows_subsystem = "windows"]
mod chart;
mod clash;
mod data;
mod engine;
mod etw;
mod model;
mod owners;
mod platform;
mod subscription;
mod view;
slint::include_modules!();
fn main() {
    if std::env::args().nth(1).as_deref() == Some("--etw") {
        if let Some(pid) = std::env::args().nth(2).and_then(|p| p.parse().ok()) {
            let _ = etw::helper(pid);
        }
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--check-system") {
        let mut cap = etw::Capture::start();
        if !cap.live {
            cap.elevate();
        }
        let mut seconds = 0;
        for _ in 0..75 {
            let (flows, count) = cap.sample(model::now(), None, &Default::default());
            println!(
                "{} active={} outside={} tcp={} udp={}",
                cap.status,
                cap.live,
                count,
                flows.iter().filter(|f| f.protocol == "TCP").count(),
                flows.iter().filter(|f| f.protocol == "UDP").count()
            );
            if cap.live {
                seconds += 1;
            } else if cap.status != "等待 Windows 授权" {
                break;
            }
            if seconds >= 12 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        return;
    }
    if std::env::args().any(|arg| arg == "--diagnose") {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
        let dir = clash::verge_dir();
        let mut monitor = clash::Monitor::default();
        let mut capture = etw::Capture::start();
        println!("system={}", capture.status);
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("create table balances(id text primary key,state text)")
            .unwrap();
        let mut plans = subscription::Subscriptions::default();
        plans.reload(&dir, &db);
        println!(
            "subscriptions={} active={} error={}",
            plans.cards().len(),
            plans.current().is_some(),
            plans.error
        );
        for _ in 0..3 {
            match monitor.sample(&dir, model::now()) {
                Ok(frame) => {
                    let (outside, _) = capture.sample(model::now(), monitor.tun(), &frame.sources);
                    println!(
                        "named={} paths={}",
                        frame
                            .flows
                            .iter()
                            .filter(|f| f.app != "未识别进程" && f.id != "clash:residual")
                            .count(),
                        frame.flows.iter().filter(|f| !f.path.is_empty()).count()
                    );
                    println!(
                        "controller={} connections={} tun={} counts={:?} measured={:?} system_events={}",
                        monitor.transport(),
                        frame.connections,
                        monitor.tun().is_some(),
                        [1, 2, 3, 4].map(|i| frame
                            .flows
                            .iter()
                            .filter(|f| f.route as i32 == i)
                            .count()),
                        model::sum(&frame.flows).map(|n| n.total() > 0),
                        outside.len()
                    );
                }
                Err(e) => println!("controller: {e}"),
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        return;
    }
    let arg = std::env::args().nth(1).unwrap_or_default();
    let screens = arg == "--screenshots";
    if let Err(e) = view::run(screens || arg == "--demo", arg == "--tray", screens) {
        platform::fatal(&format!("启动失败：{e}"));
    }
}
