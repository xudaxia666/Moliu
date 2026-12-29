# 墨流开发约定

## 运行链路

- `src/main.rs` 连接托盘、窗口、启动参数和后台任务。`ui/app.slint` 组合实时、报表、设置和更新页面，`src/view.rs` 提供界面数据。改动窗口时核对两套主题、系统缩放、托盘重新打开及未保存的设置。
- `src/clash.rs` 读取 Mihomo 数据，`src/etw.rs` 与 `src/etw_task.rs` 处理本机采集，`src/engine.rs` 和 `src/data.rs` 负责统计与记录。区分代理、直连、未经过 Clash 和待确认的流量，确保入口去重和计数器重置不会重复计量。
- `src/subscription.rs` 按订阅隔离用量基线，只扣可归属的代理增量。校准通过已核对的本机代理发送 HTTPS HEAD，失败保留原数据。不得回退直连、下载订阅内容或触发 Clash 重载。订阅地址和凭据不进入日志及样例。
- `collector/` 有独立的清单、锁文件和授权身份。采集未授权、取消或恢复失败时仍须支持 Clash 统计。核对用户、会话、进程与签名，不能为了测试自动提权或重建已有授权。
- `src/update/` 负责检查、下载和包校验。保持更新偏好与订阅校准独立。安装前处理设置草稿与在途任务，核对发布签名、版本和平台，保留原入口、历史、设置与失败恢复行为。

## 构建与验收

[README](README.md#从源码构建) 列出 Windows x64 MSVC 依赖和命令。`build.rs` 生成嵌入资源。修改 Slint、采集程序或资源时从源文件重建。

| 范围 | 建议检查 |
| --- | --- |
| 主程序 | `cargo fmt --all -- --check`、`cargo test --release --locked`，按影响运行对应 Clippy 或定向测试 |
| 采集与授权 | `cargo test --manifest-path collector/Cargo.toml --release --locked`，同时检查主程序与嵌入版本。分别记录本地测试和真实采集状态 |
| 签名便携版 | 用 PowerShell 执行 [scripts/build-release.ps1](scripts/build-release.ps1)，对 `target/dist/Moliu.exe` 分别运行 `--collector-info` 和 `--update-info` |

普通 `cargo build --release --locked` 生成开发版。制作正式包时沿用已有签名身份，不在日常构建时初始化密钥。核对 `signed`、`installed`、`official`、版本和架构，避免把采集端签名等同于更新资格。独立 EXE、ZIP 和摘要均取同一份签名后的文件。换版前核对原运行路径和任务状态，恢复后分别确认托盘、统计与采集。公开发布按 [README](README.md) 的资产清单核对，不原地替换已发布版本。
