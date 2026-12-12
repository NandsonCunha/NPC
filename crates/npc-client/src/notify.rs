//! Notificações do sistema (quando alguém te menciona).
//!
//! - Windows: notificação nativa (WinRT). Para aparecer com o nome e o ícone do NPC, o app se
//!   registra uma vez em `HKCU\Software\Classes\AppUserModelId\NPC.App` (só do usuário, sem
//!   pedir administrador).
//! - Linux: `notify-send`, se estiver instalado.

/// O app está em primeiro plano (a janela ativa é deste processo)?
pub fn app_focused() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return false;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            pid == std::process::id()
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Mostra uma notificação (em segundo plano; erro só vai para o registro de erros).
pub fn show(title: &str, body: &str) {
    let (title, body) = (title.to_string(), body.to_string());
    std::thread::Builder::new()
        .name("npc-notificacao".into())
        .spawn(move || {
            if let Err(e) = platform::show(&title, &body) {
                crate::errlog::note(format!("Não consegui mostrar a notificação: {e:#}"));
            }
        })
        .ok();
}

/// Corta textos longos para caber na notificação.
pub fn short(text: &str, max: usize) -> String {
    let t: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= max { t } else { format!("{}…", t.chars().take(max).collect::<String>()) }
}

#[cfg(windows)]
mod platform {
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
        RegSetValueExW,
    };
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::{HSTRING, PCWSTR};

    const AUMID: &str = "NPC.App";
    const ICON: &[u8] = include_bytes!("../ui/brand/app-icon.png");

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Registra o nome e o ícone das notificações (só do usuário atual).
    fn register() -> anyhow::Result<()> {
        let icon = npc_common::identity::data_dir().join("notify-icon.png");
        if !icon.exists() {
            std::fs::create_dir_all(npc_common::identity::data_dir())?;
            std::fs::write(&icon, ICON)?;
        }
        let key = wide(&format!(r"Software\Classes\AppUserModelId\{AUMID}"));
        unsafe {
            let mut h = HKEY::default();
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut h,
                None,
            )
            .ok()?;
            for (name, value) in [("DisplayName", "NPC".to_string()), ("IconUri", icon.display().to_string())] {
                let v = wide(&value);
                let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
                let _ = RegSetValueExW(h, PCWSTR(wide(name).as_ptr()), None, REG_SZ, Some(bytes));
            }
            let _ = RegCloseKey(h);
        }
        Ok(())
    }

    fn escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }

    pub fn show(title: &str, body: &str) -> anyhow::Result<()> {
        static REGISTERED: std::sync::Once = std::sync::Once::new();
        REGISTERED.call_once(|| {
            if let Err(e) = register() {
                crate::errlog::note(format!("Não consegui registrar as notificações: {e:#}"));
            }
        });
        unsafe {
            // Pode já estar iniciado nesta thread: tanto faz
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        let xml = format!(
            "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
            escape(title),
            escape(body)
        );
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?.Show(&toast)?;
        Ok(())
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn show(title: &str, body: &str) -> anyhow::Result<()> {
        std::process::Command::new("notify-send").args(["-a", "NPC", title, body]).status()?;
        Ok(())
    }
}
