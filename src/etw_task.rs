//! 当前登录用户按需调用的 ETW 采集任务。只有用户确认的安装/撤销进程能改动任务。
use anyhow::{Context, Result, ensure};
use moliu_collector::{Installation, package};
use std::{
    fs::{self, File},
    io::{self, ErrorKind, Write},
    thread,
    time::Duration,
};
use windows::{
    Win32::System::{Com::*, TaskScheduler::*, Variant::VARIANT},
    core::{BSTR, Interface},
};

const ARGUMENTS: &str = "--etw-auto $(Arg0)";
const COLLECTOR: &[u8] = include_bytes!(env!("MOLIU_COLLECTOR"));

pub fn package_info() -> Result<String> {
    package::package_info(COLLECTOR)
}

// 所有调度器调用都在独立工作线程完成。先释放 COM 接口，再退出该线程的 COM 环境。
fn scheduler<T>(operation: impl FnOnce(&ITaskFolder) -> Result<T>) -> Result<T> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let _apartment = Apartment;
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let empty = VARIANT::default();
        // 刚登录时服务可能仍在启动。仅重试连接，绝不重发结果未知的注册或运行请求。
        for attempt in 0..=3 {
            match service.Connect(&empty, &empty, &empty, &empty) {
                Ok(()) => break,
                Err(e)
                    if attempt < 3
                        && matches!(e.code().0 as u32, 0x800706BA | 0x80041315 | 0x80070426) =>
                {
                    thread::sleep(Duration::from_millis(500 << attempt));
                }
                Err(e) => return Err(e.into()),
            }
        }
        operation(&service.GetFolder(&BSTR::from("\\"))?)
    }
}

pub struct Task {
    name: BSTR,
    target: Installation,
}

impl Task {
    pub fn current() -> Result<Self> {
        let target = Installation::current()?;
        let name = format!("Moliu.ETW.{}", target.sid);
        Ok(Self {
            name: name.as_str().into(),
            target,
        })
    }

    pub fn is_collector(&self, pid: u32) -> bool {
        self.target.is_collector(pid)
    }

    fn expected_image() -> Result<Vec<u8>> {
        package::expected_image(COLLECTOR, &std::env::current_exe()?)
    }

    fn xml(&self) -> String {
        let sid = &self.target.sid;
        let path = self
            .target
            .collector
            .to_string_lossy()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        // 不设开机触发器，保留墨流原有的自启开关。短时间重开时旧管道可能还在退出。
        format!(
            r#"<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>墨流系统流量采集，仅随当前用户的墨流按需运行。</Description></RegistrationInfo>
  <Principals><Principal id="User"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>Parallel</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
  </Settings>
  <Actions Context="User"><Exec><Command>{path}</Command><Arguments>{ARGUMENTS}</Arguments></Exec></Actions>
</Task>"#
        )
    }

    fn registered(&self, folder: &ITaskFolder) -> Result<Option<IRegisteredTask>> {
        // 同名任务不能直接执行、覆盖或删除，先核对唯一的固定操作和触发方式。
        unsafe {
            let task = match folder.GetTask(&self.name) {
                Ok(t) => t,
                Err(e) if e.code().0 as u32 == 0x80070002 => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            self.check_definition(&task.Definition()?)?;
            Ok(Some(task))
        }
    }

    fn check_definition(&self, def: &ITaskDefinition) -> Result<()> {
        unsafe {
            let actions = def.Actions()?;
            let (mut count, mut triggers) = (0, 0);
            actions.Count(&mut count)?;
            def.Triggers()?.Count(&mut triggers)?;
            ensure!(count == 1 && triggers == 0, "采集任务配置不符");
            let action: IExecAction = actions.get_Item(1)?.cast()?;
            let (mut path, mut args) = (BSTR::new(), BSTR::new());
            action.Path(&mut path)?;
            action.Arguments(&mut args)?;
            ensure!(
                path.to_string()
                    .eq_ignore_ascii_case(&self.target.collector.to_string_lossy())
                    && args == ARGUMENTS,
                "采集任务操作不符"
            );
            let principal = def.Principal()?;
            let mut logon = TASK_LOGON_NONE;
            let mut level = TASK_RUNLEVEL_LUA;
            principal.LogonType(&mut logon)?;
            principal.RunLevel(&mut level)?;
            ensure!(
                logon == TASK_LOGON_INTERACTIVE_TOKEN && level == TASK_RUNLEVEL_HIGHEST,
                "采集任务权限不符"
            );
            Ok(())
        }
    }

    pub fn install(&self, pid: u32) -> Result<()> {
        self.target.check_user(pid)?;
        scheduler(|folder| {
            let existing = self.registered(folder)?;
            let directory = self.target.collector.parent().unwrap();
            let created = match fs::create_dir(directory) {
                Ok(()) => true,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
                Err(e) => return Err(e.into()),
            };
            self.target.check_directory()?;
            let image = Self::expected_image()?;
            let present = self.target.collector.try_exists()?;
            let changed = !present || fs::read(&self.target.collector)? != image;
            ensure!(
                !present || !changed || existing.is_some(),
                "同名采集文件已存在"
            );
            if changed {
                // 先在受保护目录中创建新文件，完整写入后才替换旧版本，绝不沿用便携版文件权限。
                let stage = self
                    .target
                    .collector
                    .with_extension(format!("{}.tmp", std::process::id()));
                let mut out = File::create_new(&stage)?;
                let result = (|| -> io::Result<()> {
                    out.write_all(&image)?;
                    out.sync_all()?;
                    drop(out);
                    fs::rename(&stage, &self.target.collector)
                })();
                if result.is_err() {
                    let _ = fs::remove_file(&stage);
                }
                result?;
            }
            if let Some(task) = existing {
                unsafe { task.SetEnabled(true.into())? };
                return Ok(());
            }
            // 登录用户仅获读、执行权限，任务的修改和删除仍需管理员确认。禁止同名覆盖。
            let acl = format!(
                "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;{})",
                self.target.sid
            );
            let result = unsafe {
                folder.RegisterTask(
                    &self.name,
                    &self.xml().as_str().into(),
                    TASK_CREATE.0 | TASK_DONT_ADD_PRINCIPAL_ACE.0,
                    &VARIANT::from(self.target.sid.as_str()),
                    &VARIANT::default(),
                    TASK_LOGON_INTERACTIVE_TOKEN,
                    &VARIANT::from(acl.as_str()),
                )
            };
            match result {
                Ok(registered) => self.check_definition(&unsafe { registered.Definition()? }),
                Err(e) => {
                    // RPC 断开时可能实际已保存。先回读，确认没有任务才清理本次新建的文件。
                    if self.registered(folder)?.is_some() {
                        return Ok(());
                    }
                    if !present {
                        let _ = fs::remove_file(&self.target.collector);
                    }
                    if created {
                        let _ = fs::remove_dir(directory);
                    }
                    Err(e.into())
                }
            }
        })
    }

    pub fn is_registered(&self) -> Result<bool> {
        scheduler(|folder| Ok(self.registered(folder)?.is_some()))
    }

    pub fn run(&self) -> Result<()> {
        ensure!(self.target.collector.is_file(), "需授权系统采集");
        self.target.check_directory()?;
        // 仅对比独立采集映像和已确认的发布身份。旧整包、采集端更新或换签都先等待用户确认。
        ensure!(
            fs::read(&self.target.collector)? == Self::expected_image()?,
            "采集端需重新授权"
        );
        scheduler(|folder| {
            let task = self.registered(folder)?.context("需授权系统采集")?;
            ensure!(unsafe { task.Enabled()? }.as_bool(), "自动采集任务已禁用");
            // 唯一动态参数是主管道的 PID，任务受理不代表已经连通或拿到 ETW 数据。
            unsafe { task.Run(&VARIANT::from(std::process::id().to_string().as_str()))? };
            Ok(())
        })
    }

    pub fn remove(&self, pid: u32) -> Result<()> {
        self.target.check_user(pid)?;
        scheduler(|folder| {
            self.registered(folder)?.context("未找到采集任务")?;
            unsafe { folder.DeleteTask(&self.name, 0)? };
            Ok(())
        })?;
        // 主进程关闭管道后等待采集副本正常释放 ETW 和映像，避免强杀或递归删除。
        if !self.target.collector.try_exists()? {
            return Ok(());
        }
        self.target.check_directory()?;
        for _ in 0..60 {
            match fs::remove_file(&self.target.collector) {
                Ok(()) => break,
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    thread::sleep(Duration::from_millis(100))
                }
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(!self.target.collector.try_exists()?, "采集副本仍被占用");
        let _ = fs::remove_dir(self.target.collector.parent().unwrap());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_is_per_user_and_has_no_login_triggers() {
        let task = Task::current().unwrap();
        task.target.check_user(std::process::id()).unwrap();
        assert_eq!(
            task.target.collector,
            Installation::current().unwrap().collector
        );
        assert!(!task.is_collector(std::process::id()));
        assert!(task.target.verify_client(std::process::id()).is_err());
        let xml = task.xml();
        assert!(xml.contains(&format!("<UserId>{}</UserId>", task.target.sid)));
        assert!(!xml.contains("<Triggers>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<Arguments>--etw-auto $(Arg0)</Arguments>"));
        assert!(!xml.contains("--etw-enable"));
        assert!(!xml.contains("--tray"));
    }

    #[test]
    #[ignore = "使用本机 Windows 任务计划程序在内存中解析，不注册或启动任务"]
    fn windows_accepts_only_the_expected_collector_action() -> Result<()> {
        let task = Task::current()?;
        task.is_registered()?;
        scheduler(|_| unsafe {
            let service: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            service.Connect(&empty, &empty, &empty, &empty)?;
            let def = service.NewTask(0)?;
            def.SetXmlText(&task.xml().as_str().into())?;
            task.check_definition(&def)?;
            for changed in [
                task.xml().replace("Collector.exe", "Other.exe"),
                task.xml().replace(ARGUMENTS, "--tray"),
                task.xml().replace("HighestAvailable", "LeastPrivilege"),
            ] {
                def.SetXmlText(&changed.as_str().into())?;
                assert!(task.check_definition(&def).is_err());
            }
            Ok(())
        })
    }
}
