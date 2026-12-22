#![windows_subsystem = "windows"]
mod chart;
mod clash;
mod data;
mod engine;
mod etw;
mod etw_task;
mod model;
mod owners;
mod platform;
mod subscription;
mod view;
slint::include_modules!();
fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    if matches!(
        arg.as_str(),
        "--etw" | "--etw-auto" | "--etw-enable" | "--etw-remove"
    ) {
        // 计划任务只能进入固定采集分支。空参数、非 PID 或多余参数均退出，绝不启动主界面。
        let Some(pid) = client_pid(std::env::args().skip(2)) else {
            std::process::exit(2);
        };
        let result = match arg.as_str() {
            "--etw" => etw::helper(pid, etw::Launch::Once),
            "--etw-auto" => etw::helper(pid, etw::Launch::Restore),
            "--etw-enable" => etw::helper(pid, etw::Launch::Enable),
            "--etw-remove" => etw::remove(pid),
            _ => unreachable!(),
        };
        std::process::exit(i32::from(result.is_err()));
    }
    if matches!(arg.as_str(), "--check-system" | "--check-system-auto") {
        let mut cap = etw::Capture::start();
        let mut prompt = arg == "--check-system";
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
            } else if !cap.pending() {
                if !prompt {
                    break;
                }
                prompt = false;
                cap.connect(etw::Launch::Once);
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
        println!("system={} automatic={}", capture.status, capture.automatic);
        return;
    }
    let screens = arg == "--screenshots";
    if let Err(e) = view::run(screens || arg == "--demo", arg == "--tray", screens) {
        platform::fatal(&format!("启动失败：{e}"));
    }
}

fn client_pid(mut arguments: impl Iterator<Item = String>) -> Option<u32> {
    let value = arguments.next()?;
    if arguments.next().is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|pid| *pid > 0)
}

#[test]
fn scheduled_helper_only_takes_one_positive_pid() {
    let parse = |v: &[&str]| client_pid(v.iter().map(|s| s.to_string()));
    assert_eq!(parse(&["824"]), Some(824));
    for args in [
        &[][..],
        &["0"],
        &["-1"],
        &["+4"],
        &["$(Arg0)"],
        &["12 --demo"],
        &["12", "--tray"],
    ] {
        assert_eq!(parse(args), None);
    }
}
