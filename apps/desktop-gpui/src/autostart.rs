//! "Start with Windows" for the shell.
//!
//! Two mechanisms claim the same intent so a broken login shell cannot leave
//! the app unstarted:
//!
//! * `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` — what Task Manager's
//!   Startup apps page lists, and the slot `mcl install` shares.
//! * A per-user Task Scheduler logon trigger with a short delay. Windows
//!   Explorer launches Run entries serially and can restart mid-enumeration
//!   (for example after a shell crash), skipping every later entry. The
//!   scheduled task is started by the Task Scheduler service and is immune to
//!   that. A 20-second delay lets the shell settle; if the Run entry did start
//!   the app, the second `--autostart` process exits quietly through the
//!   single-instance guard instead of opening the panel.

use std::path::Path;

use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE, WIN32_ERROR};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteKeyValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, ITaskService, TASK_ACTION_EXEC, TASK_CREATE_OR_UPDATE,
    TASK_INSTANCES_IGNORE_NEW, TASK_LOGON_INTERACTIVE_TOKEN, TASK_RUNLEVEL_LUA, TASK_TRIGGER_LOGON,
    TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, HSTRING, Interface, PCWSTR};

/// Task Scheduler task name (root folder, current user).
const LOGON_TASK_NAME: &str = "MILocalConnect Autostart";
/// Delay after logon so a restarting Explorer cannot race the task.
const LOGON_TASK_DELAY: &str = "PT20S";

fn run_key() -> HSTRING {
    HSTRING::from(mc_daemon::RUN_KEY)
}

fn value_name() -> HSTRING {
    HSTRING::from(mc_daemon::AUTOSTART_VALUE)
}

/// Command-line marker written into the Run entry and the logon task.
///
/// A login launch should stay in the notification area. A manual double-click
/// has no such marker and must present a window even when auto-start happens
/// to be enabled. Do not infer that from the Run key alone: an existing entry
/// (or a stale empty value) says nothing about who started this process.
pub const AUTOSTART_ARG: &str = "--autostart";

/// Whether this process was started by our login Run entry / logon task.
#[must_use]
pub fn is_autostart_launch() -> bool {
    std::env::args().any(|arg| arg == AUTOSTART_ARG)
}

/// Opens the Run key with `access`, closing it again after `body` runs.
fn with_run_key<T>(
    access: windows::Win32::System::Registry::REG_SAM_FLAGS,
    body: impl FnOnce(HKEY) -> T,
) -> Result<T, WIN32_ERROR> {
    unsafe {
        let mut key = HKEY::default();
        let status = RegOpenKeyExW(HKEY_CURRENT_USER, &run_key(), None, access, &mut key);
        if status == WIN32_ERROR(0) {
            let result = body(key);
            let _ = RegCloseKey(key);
            Ok(result)
        } else {
            Err(status)
        }
    }
}

/// Whether the Run value currently exists.
fn run_value_exists() -> bool {
    with_run_key(KEY_READ, |key| unsafe {
        // Size probe only: the value's presence is the answer.
        RegQueryValueExW(key, &value_name(), None, None, None, Some(&mut 0_u32)) == WIN32_ERROR(0)
    })
    .unwrap_or(false)
}

/// Whether the logon scheduled task currently exists.
fn logon_task_exists() -> bool {
    unsafe {
        with_task_service(|service| {
            let folder = service.GetFolder(&BSTR::from("\\"))?;
            unsafe { folder.GetTask(&BSTR::from(LOGON_TASK_NAME)) }?;
            Ok(())
        })
    }
    .is_ok()
}

/// Whether autostart is configured by either the Run value or the logon task.
#[must_use]
pub fn is_enabled() -> bool {
    run_value_exists() || logon_task_exists()
}

/// Runs `body` with a connected Task Scheduler service.
fn with_task_service<T>(
    body: impl FnOnce(&ITaskService) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    unsafe {
        // The shell thread may already have initialized COM with either model;
        // either way the service is usable once COM is initialized.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let empty = VARIANT::default();
        service.Connect(&empty, &empty, &empty, &empty)?;
        body(&service)
    }
}

/// `DOMAIN\User` for the current process, used for the task trigger/principal.
fn current_user_account() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    }
}

/// Registers the current-user logon task that runs `exe --autostart`.
fn install_logon_task(exe: &Path) -> Result<(), String> {
    let user = current_user_account();
    let exe_string = exe.to_string_lossy().into_owned();
    let work_dir = exe
        .parent()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    unsafe {
        with_task_service(|service| {
            let folder = service.GetFolder(&BSTR::from("\\"))?;
            let definition = service.NewTask(0)?;

            let info = definition.RegistrationInfo()?;
            info.SetDescription(&BSTR::from(
                "登录时在后台启动 MILocalConnect 并接收文件（由应用内「登录时自动启动」创建）",
            ))?;

            let principal = definition.Principal()?;
            if !user.is_empty() {
                principal.SetUserId(&BSTR::from(user.as_str()))?;
            }
            principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
            principal.SetRunLevel(TASK_RUNLEVEL_LUA)?;

            let triggers = definition.Triggers()?;
            let trigger = triggers.Create(TASK_TRIGGER_LOGON)?;
            let logon: ILogonTrigger = trigger.cast()?;
            if !user.is_empty() {
                logon.SetUserId(&BSTR::from(user.as_str()))?;
            }
            logon.SetDelay(&BSTR::from(LOGON_TASK_DELAY))?;

            let settings = definition.Settings()?;
            settings.SetEnabled(VARIANT_TRUE)?;
            settings.SetHidden(VARIANT_FALSE)?;
            settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
            settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
            settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
            settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;

            let actions = definition.Actions()?;
            let action = actions.Create(TASK_ACTION_EXEC)?;
            let exec: IExecAction = action.cast()?;
            exec.SetPath(&BSTR::from(exe_string.as_str()))?;
            exec.SetArguments(&BSTR::from(AUTOSTART_ARG))?;
            if !work_dir.is_empty() {
                exec.SetWorkingDirectory(&BSTR::from(work_dir.as_str()))?;
            }

            let empty = VARIANT::default();
            folder.RegisterTaskDefinition(
                &BSTR::from(LOGON_TASK_NAME),
                &definition,
                TASK_CREATE_OR_UPDATE.0,
                &empty,
                &empty,
                TASK_LOGON_INTERACTIVE_TOKEN,
                &empty,
            )?;
            Ok(())
        })
    }
    .map_err(|error| format!("{error}"))
}

/// Deletes the logon task if present; fails when a task remains afterwards.
fn remove_logon_task() -> Result<(), String> {
    let result = unsafe {
        with_task_service(|service| {
            let folder = service.GetFolder(&BSTR::from("\\"))?;
            unsafe { folder.DeleteTask(&BSTR::from(LOGON_TASK_NAME), 0) }
        })
    };
    // Deleting an absent task is fine: the goal state is "no task".
    if result.is_err() && logon_task_exists() {
        return Err(format!(
            "移除登录计划任务失败：{}",
            result
                .err()
                .map(|error| error.to_string())
                .unwrap_or_default()
        ));
    }
    Ok(())
}

/// Adds or removes both the Run value and the logon scheduled task so the
/// shell launches with this executable at login. The executable path is
/// quoted because `Program Files` has a space in it.
pub fn set_launch_at_login(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = std::env::current_exe().map_err(|error| format!("无法确定程序路径：{error}"))?;
        let command = format!("\"{}\" {AUTOSTART_ARG}", exe.to_string_lossy());
        let mut data: Vec<u8> = command.encode_utf16().flat_map(u16::to_le_bytes).collect();
        data.extend_from_slice(&[0, 0]);
        let status = with_run_key(KEY_SET_VALUE, |key| unsafe {
            RegSetValueExW(key, &value_name(), None, REG_SZ, Some(&data))
        });
        match status {
            Ok(code) if code == WIN32_ERROR(0) => {}
            Ok(code) => return Err(format!("更新启动项失败（Win32 {}）", code.0)),
            Err(code) => return Err(format!("打开启动项注册表失败（Win32 {}）", code.0)),
        }
        // The Run entry stays the primary, Task Manager-visible switch; the
        // logon task is the fallback that survives an aborted Run enumeration.
        if let Err(error) = install_logon_task(&exe) {
            crate::logger::write_line(
                "WARN",
                &format!("创建登录计划任务失败，将仅依赖注册表启动项：{error}"),
            );
        }
        Ok(())
    } else {
        let status = with_run_key(KEY_SET_VALUE, |key| unsafe {
            // Deleting an absent value is not an error: the goal state is
            // "no value", whichever way we get there.
            let status = RegDeleteKeyValueW(key, PCWSTR::null(), &value_name());
            if status == WIN32_ERROR(2) {
                WIN32_ERROR(0)
            } else {
                status
            }
        });
        match status {
            Ok(code) if code == WIN32_ERROR(0) => {}
            Ok(code) => return Err(format!("移除启动项失败（Win32 {}）", code.0)),
            Err(code) if code == WIN32_ERROR(2) => {}
            Err(code) => return Err(format!("打开启动项注册表失败（Win32 {}）", code.0)),
        }
        remove_logon_task()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-trips the real Run key of the current user and always leaves it
    /// removed again, so a test run never changes what starts at login.
    #[test]
    fn run_value_round_trips() {
        if run_value_exists() {
            return; // the user already asked for autostart: leave it alone
        }
        set_launch_at_login(true).expect("write the Run value");
        assert!(is_enabled());
        set_launch_at_login(false).expect("remove the Run value");
        assert!(!is_enabled());
    }
}
