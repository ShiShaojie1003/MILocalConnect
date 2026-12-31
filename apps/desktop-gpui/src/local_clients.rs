//! Detection of local desktop messaging clients whose phone notifications
//! should not also be mirrored to this PC (QQ and WeChat).

/// Android package for phone QQ.
pub(crate) const QQ_PACKAGE: &str = "com.tencent.mobileqq";
/// Android package for phone WeChat.
pub(crate) const WECHAT_PACKAGE: &str = "com.tencent.mm";

/// Desktop clients detected on this computer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LocalClients {
    /// A desktop `QQ.exe` process is running.
    pub qq: bool,
    /// A desktop `WeChat.exe` / `Weixin.exe` process is running.
    pub wechat: bool,
}

impl LocalClients {
    /// Android packages whose phone notifications should be suppressed while
    /// the matching desktop client is running locally.
    #[must_use]
    pub(crate) fn suppressed_packages(self) -> Vec<String> {
        let mut packages = Vec::new();
        if self.qq {
            packages.push(QQ_PACKAGE.to_owned());
        }
        if self.wechat {
            packages.push(WECHAT_PACKAGE.to_owned());
        }
        packages
    }

    /// Human-readable names of the detected desktop clients.
    #[must_use]
    pub(crate) fn labels(self) -> Vec<&'static str> {
        let mut labels = Vec::new();
        if self.qq {
            labels.push("QQ");
        }
        if self.wechat {
            labels.push("微信");
        }
        labels
    }

    /// Whether no supported desktop client is running.
    #[must_use]
    pub(crate) fn is_empty(self) -> bool {
        !self.qq && !self.wechat
    }
}

/// Maps one executable name to the desktop client it belongs to.
fn classify_exe(name: &str) -> LocalClients {
    match name.trim().to_ascii_lowercase().as_str() {
        "qq.exe" => LocalClients {
            qq: true,
            ..LocalClients::default()
        },
        "wechat.exe" | "weixin.exe" => LocalClients {
            wechat: true,
            ..LocalClients::default()
        },
        _ => LocalClients::default(),
    }
}

/// Scans running processes for the desktop QQ and WeChat clients.
#[must_use]
pub(crate) fn detect() -> LocalClients {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };

        let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
            return LocalClients::default();
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = LocalClients::default();
        unsafe {
            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    let end = entry
                        .szExeFile
                        .iter()
                        .position(|&unit| unit == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                    let client = classify_exe(&name);
                    found.qq |= client.qq;
                    found.wechat |= client.wechat;
                    if found.qq && found.wechat {
                        break;
                    }
                    if Process32NextW(snapshot, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
        }
        found
    }
    #[cfg(not(target_os = "windows"))]
    {
        LocalClients::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_main_clients_and_ignores_helpers() {
        assert_eq!(
            classify_exe("QQ.exe"),
            LocalClients {
                qq: true,
                wechat: false
            }
        );
        assert_eq!(
            classify_exe("Weixin.exe"),
            LocalClients {
                qq: false,
                wechat: true
            }
        );
        assert_eq!(
            classify_exe("wechat.exe"),
            LocalClients {
                qq: false,
                wechat: true
            }
        );
        assert!(classify_exe("QQKit.exe").is_empty());
        assert!(classify_exe("WeChatAppEx.exe").is_empty());
    }

    #[test]
    fn suppression_maps_to_phone_packages() {
        let both = LocalClients {
            qq: true,
            wechat: true,
        };
        assert_eq!(
            both.suppressed_packages(),
            vec![QQ_PACKAGE.to_owned(), WECHAT_PACKAGE.to_owned()]
        );
        assert_eq!(both.labels(), vec!["QQ", "微信"]);
    }
}
