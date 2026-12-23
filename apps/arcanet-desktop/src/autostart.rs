//! Login auto-start registration. The executable is always registered with
//! an absolute path and `--minimized`.

use auto_launch::AutoLaunchBuilder;

pub fn sync(enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("无法定位当前程序路径: {e}"))?
        .canonicalize()
        .unwrap_or_else(|_| std::env::current_exe().unwrap_or_default());
    let exe_text = exe.to_string_lossy().to_string();
    let mut builder = AutoLaunchBuilder::new();
    builder
        .set_app_name("ArcaNet")
        .set_app_path(&exe_text)
        .set_args(&["--minimized"]);

    #[cfg(windows)]
    builder.set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser);
    #[cfg(target_os = "macos")]
    builder.set_macos_launch_mode(auto_launch::MacOSLaunchMode::LaunchAgent);
    #[cfg(all(unix, not(target_os = "macos")))]
    builder.set_linux_launch_mode(auto_launch::LinuxLaunchMode::XdgAutostart);

    let auto = builder
        .build()
        .map_err(|e| format!("初始化开机自启配置失败: {e}"))?;
    if enabled {
        auto.enable()
            .map_err(|e| format!("注册开机自启失败: {e}"))?;
    } else {
        auto.disable()
            .map_err(|e| format!("关闭开机自启失败: {e}"))?;
    }
    Ok(())
}
