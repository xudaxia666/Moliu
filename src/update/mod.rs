//! 更新任务独立于采集线程。取消时丢弃当前接收端，旧任务的进度和结果不会覆盖新的检查。
mod github;
mod package;

use crate::{
    Desktop, UpdateAction as Action, UpdateInfo, UpdatePhase as Phase, data,
    engine::State,
    model::{bytes, now},
    platform::{self, Tray},
};
use anyhow::{Context, Result, ensure};
use github::Update;
use package::Package;
pub use package::wait_for_previous;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slint::ComponentHandle;
use std::{
    env, fs,
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DAY: Duration = Duration::from_secs(24 * 3600);

// 发布脚本用主程序实际编译出的版本和架构核对制品，不能仅凭 Cargo.toml 推断。
pub fn package_info() -> String {
    format!(
        "version={VERSION} arch={} official={}",
        env::consts::ARCH,
        package::official()
    )
}

#[derive(Serialize, Deserialize)]
struct Reminder {
    version: String,
    until: Option<i64>,
}

impl Reminder {
    fn muted(&self, version: &str, time: i64) -> bool {
        self.version == version && self.until.is_none_or(|end| end > time)
    }

    fn path() -> Result<PathBuf> {
        // 不同目录的便携副本各自记录跳过的版本，不随「清除历史」一起删除。
        let id = Sha256::digest(env::current_exe()?.as_os_str().as_encoded_bytes());
        Ok(data::directory()?
            .join("Updates")
            .join(format!("{id:x}.json")))
    }

    fn read() -> Option<Self> {
        let file = fs::File::open(Self::path().ok()?).ok()?;
        serde_json::from_reader(file).ok()
    }

    fn save(&self) -> Result<()> {
        let path = Self::path()?;
        fs::create_dir_all(path.parent().unwrap())?;
        let temp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = fs::File::create_new(&temp)?;
        let result = file
            .write_all(&serde_json::to_vec(self)?)
            .and_then(|_| file.sync_all());
        drop(file);
        if let Err(error) = result.and_then(|_| fs::rename(&temp, path)) {
            let _ = fs::remove_file(temp);
            return Err(error.into());
        }
        Ok(())
    }
}

enum Event {
    Checked(Result<Option<Update>>, bool, Option<Reminder>),
    Progress(u8),
    Downloaded(Result<Package>),
}

struct Job {
    cancel: Arc<AtomicBool>,
    events: Receiver<Event>,
}

impl Job {
    fn spawn(work: impl FnOnce(&AtomicBool, &Sender<Event>) -> Event + Send + 'static) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let (tx, events) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(work(&token, &tx));
        });
        Self { cancel, events }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub struct Updater {
    info: UpdateInfo,
    release: Option<Update>,
    package: Option<Package>,
    job: Option<Job>,
    automatic: bool,
    next_check: Option<Instant>,
    restart_on_finish: bool,
}

fn can_restart(ui: &Desktop, state: Option<&State>) -> Result<()> {
    ensure!(!ui.get_preview(), "示例模式不能安装更新");
    ensure!(
        ui.get_viewing_updates() && ui.window().is_visible() && !ui.window().is_minimized(),
        "请返回更新页安装"
    );
    let state = state.context("正在读取设置，请稍后再试")?;
    ensure!(
        state.settings_version != 0 && !ui.invoke_dirty(),
        "请先保存或放弃未提交的设置"
    );
    ensure!(!state.system_pending, "请等待系统采集操作完成");
    ensure!(!state.storage_error, "请等待流量记录保存成功");
    ensure!(
        !state.plans.iter().any(|plan| plan.busy),
        "请等待订阅校准完成"
    );
    Ok(())
}

impl Updater {
    fn reset(&mut self) {
        self.job = None;
        self.package = None;
        self.release = None;
        self.automatic = false;
        self.restart_on_finish = false;
        self.info = UpdateInfo::default();
    }

    fn check(&mut self, ui: &Desktop, automatic: bool) {
        if !automatic && self.automatic && self.info.phase == Phase::Checking {
            // 手动请求不受后台检查的发布身份门槛和静默提醒限制。
            self.reset();
        }
        if self.job.is_some() || self.package.is_some() {
            if !automatic {
                self.automatic = false;
            }
            return;
        }
        self.reset();
        self.automatic = automatic;
        self.info.phase = Phase::Checking;
        if ui.get_preview() {
            // 与 --screenshots 共用内存样本，不访问 GitHub、不读写实际提醒。
            self.available(
                Update {
                    version: "0.7.1".into(),
                    size: 26_843_545,
                    digest: None,
                    notes: "示例更新 · 优化连接列表的滚动体验，改进流量趋势图在高分屏上的显示。"
                        .into(),
                },
                false,
            );
            return;
        }
        self.job = Some(Job::spawn(move |cancel, _| {
            let official = package::official();
            if automatic && !official {
                return Event::Checked(Ok(None), false, None);
            }
            let result = github::latest(cancel);
            let reminder = if automatic { Reminder::read() } else { None };
            Event::Checked(result, official, reminder)
        }));
    }

    fn available(&mut self, release: Update, official: bool) {
        self.info = UpdateInfo {
            phase: Phase::Available,
            version: release.version.clone().into(),
            notes: release.notes.clone().into(),
            size: bytes(release.size).into(),
            installable: official,
            ..Default::default()
        };
        self.release = Some(release);
    }

    fn defer(&mut self, ui: &Desktop, skip: bool) -> Result<()> {
        ensure!(self.job.is_none(), "请先取消下载");
        let version = self
            .release
            .as_ref()
            .context("请先检查更新")?
            .version
            .clone();
        if !ui.get_preview() {
            Reminder {
                version,
                until: (!skip).then(|| now() + DAY.as_secs() as i64),
            }
            .save()
            .context("未能保存提醒选择，请重试")?;
        }
        self.reset();
        self.info.message = if skip {
            "已跳过此版本，仍可手动检查。"
        } else {
            if self.next_check.is_some() {
                self.next_check = Some(Instant::now() + DAY);
            }
            "明天再提醒你。"
        }
        .into();
        Ok(())
    }

    fn install(&mut self, ui: &Desktop, state: Option<&State>) -> Result<()> {
        ensure!(
            self.info.installable && self.job.is_none(),
            "当前无法安装更新"
        );
        can_restart(ui, state)?;
        self.automatic = false;
        if let Some(package) = self.package.take() {
            self.info.phase = Phase::Available;
            package.restart()?;
            slint::quit_event_loop()?;
            return Ok(());
        }
        let release = self.release.clone().context("请先检查更新")?;
        self.info.phase = Phase::Downloading;
        self.info.percent = 0;
        self.info.message = Default::default();
        self.info.error = false;
        self.restart_on_finish = true;
        self.job = Some(Job::spawn(move |cancel, tx| {
            Event::Downloaded(Package::download(&release, cancel, |p| {
                let _ = tx.send(Event::Progress(p));
            }))
        }));
        Ok(())
    }

    pub fn action(&mut self, ui: &Desktop, action: Action, state: Option<&State>) {
        let result = match action {
            Action::Check => {
                self.check(ui, false);
                Ok(())
            }
            Action::Install => self.install(ui, state),
            Action::Cancel => {
                if self.info.phase == Phase::Downloading {
                    self.job = None;
                    self.restart_on_finish = false;
                    self.info.phase = Phase::Available;
                    self.info.message = "已取消下载。".into();
                } else if self.info.phase == Phase::Checking {
                    self.reset();
                }
                Ok(())
            }
            Action::Later | Action::Skip => self.defer(ui, action == Action::Skip),
            Action::Notes => {
                let page = self
                    .release
                    .as_ref()
                    .filter(|_| !ui.get_preview())
                    .map_or_else(|| "latest".into(), |r| format!("tag/v{}", r.version));
                platform::open_release(&format!("{}/releases/{page}", github::REPO))
            }
        };
        if let Err(error) = result {
            self.fail(error);
        }
        ui.set_update_info(self.info.clone());
    }

    fn fail(&mut self, error: anyhow::Error) {
        self.info.message = error.to_string().into();
        self.info.error = true;
    }

    fn check_due(&mut self, enabled: bool, time: Instant) -> bool {
        if !enabled {
            self.next_check = None;
            if self.automatic {
                self.reset();
            }
            return false;
        }
        let next = self
            .next_check
            .get_or_insert(time + Duration::from_secs(15));
        if time < *next {
            return false;
        }
        *next = time + DAY;
        true
    }

    pub fn poll(&mut self, ui: &Desktop, tray: Option<&Tray>, state: Option<&State>) {
        let enabled = !ui.get_preview()
            && state.is_some_and(|s| s.settings_version != 0 && s.settings.check_updates);
        if self.check_due(enabled, Instant::now())
            && self.package.is_none()
            && !(self.release.is_some() && ui.get_viewing_updates() && ui.window().is_visible())
        {
            self.check(ui, true);
        }
        // 下载过程中一旦离开、隐藏窗口或开始其他操作，回到此页也需要再确认一次。
        if self.restart_on_finish && can_restart(ui, state).is_err() {
            self.restart_on_finish = false;
        }
        while let Some(job) = &self.job {
            match job.events.try_recv() {
                Ok(Event::Progress(percent)) => self.info.percent = percent.into(),
                Ok(Event::Checked(result, official, reminder)) => {
                    self.job = None;
                    match result {
                        Ok(None) if self.automatic && !official => self.reset(),
                        Ok(None) => {
                            self.info.phase = Phase::Current;
                            if !official {
                                self.info.message = "当前为非正式构建，仅支持手动检查。".into();
                            }
                        }
                        Ok(Some(release)) => {
                            if self.automatic
                                && reminder.is_some_and(|r| r.muted(&release.version, now()))
                            {
                                self.reset();
                            } else {
                                if self.automatic
                                    && let Some(tray) = tray
                                {
                                    tray.announce_update(&release.version);
                                }
                                self.available(release, official);
                                if !official {
                                    self.info.message = "当前为非正式构建，仅支持检查更新。".into();
                                }
                            }
                        }
                        Err(error) => {
                            self.info.phase = Phase::Failed;
                            self.fail(error);
                        }
                    }
                }
                Ok(Event::Downloaded(result)) => {
                    self.job = None;
                    match result {
                        Ok(package) => {
                            self.package = Some(package);
                            self.info.phase = Phase::Ready;
                            if self.restart_on_finish {
                                if let Err(error) = self.install(ui, state) {
                                    self.fail(error);
                                }
                            } else {
                                self.info.message = "已下载，方便时可在此安装。".into();
                            }
                        }
                        Err(error) => {
                            self.info.phase = Phase::Available;
                            self.fail(error);
                        }
                    }
                    self.restart_on_finish = false;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.job = None;
                    self.info.phase = if self.release.is_some() {
                        Phase::Available
                    } else {
                        Phase::Failed
                    };
                    self.fail(anyhow::anyhow!("更新任务意外中断，请重试"));
                }
            }
        }
        if let Some(tray) = tray {
            tray.update_menu(self.info.phase);
        }
        if ui.get_update_info() != self.info {
            ui.set_update_info(self.info.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_after_startup_then_daily_and_stops_when_disabled() {
        let mut updater = Updater::default();
        let start = Instant::now();
        let first = start + Duration::from_secs(15);
        assert!(!updater.check_due(true, start));
        assert!(!updater.check_due(true, first - Duration::from_millis(1)));
        assert!(updater.check_due(true, first));
        assert!(!updater.check_due(true, first + DAY - Duration::from_secs(1)));
        assert!(updater.check_due(true, first + DAY));
        updater.automatic = true;
        updater.info.phase = Phase::Checking;
        assert!(!updater.check_due(false, first + DAY * 2));
        assert_eq!(updater.info.phase, Phase::Idle);
        assert!(!updater.check_due(true, first + DAY * 3));
        assert!(updater.check_due(true, first + DAY * 3 + Duration::from_secs(15)));
    }

    #[test]
    fn cancelled_download_cannot_overwrite_an_immediate_retry() {
        let (finish, waiting) = mpsc::channel();
        let (done, result) = mpsc::channel();
        let old = Job::spawn(move |cancel, tx| {
            waiting.recv().unwrap();
            done.send(cancel.load(Ordering::Acquire) && tx.send(Event::Progress(90)).is_err())
                .unwrap();
            Event::Downloaded(Err(anyhow::anyhow!("已取消")))
        });
        drop(old);
        let retry = Job::spawn(|_, _| Event::Progress(20));
        finish.send(()).unwrap();
        assert!(result.recv_timeout(Duration::from_secs(3)).unwrap());
        assert!(matches!(retry.events.recv().unwrap(), Event::Progress(20)));
        assert!(retry.events.recv().is_err());
    }
    #[test]
    fn later_and_skip_mute_only_the_selected_version() {
        for until in [Some(20), None] {
            let r = Reminder {
                version: "0.5.1".into(),
                until,
            };
            assert!(r.muted("0.5.1", 19));
            assert_eq!(r.muted("0.5.1", 20), until.is_none());
            assert!(!r.muted("0.5.2", 19));
        }
    }
}
