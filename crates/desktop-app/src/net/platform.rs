use anyhow::{Context, Result};

#[cfg(unix)]
pub fn elevated() -> bool {
    // SAFETY: geteuid has no arguments or memory side effects.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(windows)]
pub fn elevated() -> bool {
    // SAFETY: this API queries the current process token.
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

#[cfg(windows)]
pub fn request_elevation() -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    let path = std::env::current_exe().context("locate LanBridge")?;
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let runas: Vec<_> = "runas".encode_utf16().chain(Some(0)).collect();
    // SAFETY: both strings are NUL terminated and outlive the synchronous call.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            runas.as_ptr(),
            path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    anyhow::ensure!(
        result as isize > 32,
        "Windows did not restart LanBridge as administrator (code {})",
        result as isize
    );
    Ok(())
}

#[cfg(windows)]
pub async fn configure(device: &tun_rs::AsyncDevice) -> Result<()> {
    use std::{
        ffi::OsString,
        os::windows::{ffi::OsStringExt, process::CommandExt},
    };
    use windows_sys::Win32::System::{
        SystemInformation::GetSystemDirectoryW, Threading::CREATE_NO_WINDOW,
    };
    let index = device.if_index().context("read Wintun interface index")?;
    let script = format!(
        "$ErrorActionPreference='Stop'; $issues=@(); \
         foreach ($prefix in '224.0.2.60/32','255.255.255.255/32') {{ \
            if (!(Get-NetRoute -InterfaceIndex {index} -DestinationPrefix $prefix -ErrorAction SilentlyContinue)) {{ \
               try {{ New-NetRoute -InterfaceIndex {index} -DestinationPrefix $prefix -NextHop '0.0.0.0' -RouteMetric 1 -PolicyStore ActiveStore | Out-Null }} \
               catch {{ $issues += $_.Exception.Message }} \
            }} \
         }}; \
         for ($i=0; $i -lt 20; $i++) {{ \
            $p=Get-NetConnectionProfile -InterfaceIndex {index} -ErrorAction SilentlyContinue; \
            if ($p) {{ break }}; Start-Sleep -Milliseconds 250 \
         }}; \
         if ($p) {{ \
            try {{ Set-NetConnectionProfile -InterfaceIndex {index} -NetworkCategory Private }} \
            catch {{ $issues += $_.Exception.Message }} \
         }} else {{ $issues += 'Windows did not assign a network profile to Wintun' }}; \
         if ($issues.Count) {{ throw ($issues -join '; ') }}"
    );
    let mut buffer = [0u16; 260];
    // SAFETY: the buffer has room for the specified number of UTF-16 code units.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    anyhow::ensure!(
        (1..buffer.len()).contains(&len),
        "could not locate the Windows system directory"
    );
    let powershell = std::path::PathBuf::from(OsString::from_wide(&buffer[..len]))
        .join(r"WindowsPowerShell\v1.0");
    let mut command = std::process::Command::new(powershell.join("powershell.exe"));
    command.creation_flags(CREATE_NO_WINDOW);
    command.env("PSModulePath", powershell.join("Modules"));
    command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    let output = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .output()
        .await
        .context("configure the Wintun firewall profile and discovery routes")?;
    anyhow::ensure!(
        output.status.success(),
        "Wintun firewall or discovery setup: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(target_os = "macos")]
pub async fn configure(device: &tun_rs::AsyncDevice) -> Result<()> {
    let name = device.name().context("read utun interface name")?;
    let mut failures = Vec::new();
    for destination in ["224.0.2.60", "255.255.255.255"] {
        let output = tokio::process::Command::new("/sbin/route")
            .args(["-n", "add", "-host", destination, "-interface", &name])
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("add utun route for {destination}"))?;
        if !output.status.success() {
            failures.push(format!(
                "{destination} ({})",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    anyhow::ensure!(
        failures.is_empty(),
        "could not add utun discovery route {}",
        failures.join(", ")
    );
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub async fn configure(device: &tun_rs::AsyncDevice) -> Result<()> {
    let name = device.name().context("read TUN interface name")?;
    for destination in ["224.0.2.60/32", "255.255.255.255/32"] {
        let output = tokio::process::Command::new("ip")
            .args(["route", "add", destination, "dev", &name])
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("add discovery route for {destination}"))?;
        anyhow::ensure!(
            output.status.success(),
            "could not add discovery route for {destination}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}
