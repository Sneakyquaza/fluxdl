//! Windows : raccourci de l'appli dans le menu Démarrer (trouvable par la recherche Windows,
//! touche Windows + nom), recréé au lancement s'il manque ou mène ailleurs ; raccourci du Bureau
//! sur demande. Ailleurs : rien.

use dlcore::APP_NAME;
use std::path::Path;

/// Le raccourci est à (ré)écrire : absent, ou il mène ailleurs que l'exe en cours (exe déplacé,
/// autre copie). Chemins Windows : casse ignorée.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn a_ecrire(cible: Option<&Path>, exe: &Path) -> bool {
    let bas = |p: &Path| p.to_string_lossy().to_lowercase();
    cible.is_none_or(|c| bas(c) != bas(exe))
}

/// Raccourci à nous : il mène à un `fluxdl*.exe` (celui d'un autre programme n'est jamais
/// supprimé).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn a_nous(cible: Option<&Path>) -> bool {
    cible
        .map(|c| c.to_string_lossy().to_lowercase())
        .and_then(|c| c.rsplit(['\\', '/']).next().map(str::to_string))
        .is_some_and(|n| n.starts_with(APP_NAME) && n.ends_with(".exe"))
}

/// Menu Démarrer : raccourci créé ou mis à jour (`montrer`), sinon le nôtre retiré. Dans un fil
/// (COM, disque) : jamais d'attente sur le fil de l'UI.
pub fn menu_demarrer(montrer: bool) {
    #[cfg(windows)]
    std::thread::spawn(move || {
        win::avec_com(|| {
            let (Some(d), Ok(exe)) = (
                win::dossier(&windows::Win32::UI::Shell::FOLDERID_Programs),
                std::env::current_exe(),
            ) else {
                return;
            };
            let lnk = d.join(format!("{APP_NAME}.lnk"));
            let cible = win::lire(&lnk);
            if montrer {
                if a_ecrire(cible.as_deref(), &exe) {
                    if let Err(e) = win::ecrire(&lnk, &exe) {
                        eprintln!("raccourci du menu Démarrer : {e}");
                    }
                }
            } else if a_nous(cible.as_deref()) {
                let _ = std::fs::remove_file(&lnk);
            }
        })
    });
    #[cfg(not(windows))]
    let _ = montrer;
}

/// Raccourci sur le Bureau (réécrit vers l'exe en cours).
pub fn bureau() {
    #[cfg(windows)]
    std::thread::spawn(|| {
        win::avec_com(|| {
            let (Some(d), Ok(exe)) = (
                win::dossier(&windows::Win32::UI::Shell::FOLDERID_Desktop),
                std::env::current_exe(),
            ) else {
                return;
            };
            if let Err(e) = win::ecrire(&d.join(format!("{APP_NAME}.lnk")), &exe) {
                eprintln!("raccourci du Bureau : {e}");
            }
        })
    });
}

#[cfg(windows)]
mod win {
    use super::APP_NAME;
    use std::path::{Path, PathBuf};
    use windows::core::{Interface, GUID, HSTRING};
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Shell::*;

    /// COM initialisé pour ce fil seulement (le fil de l'UI garde le sien).
    pub fn avec_com(f: impl FnOnce()) {
        let ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        f();
        if ok {
            unsafe { CoUninitialize() };
        }
    }

    /// Dossier connu (menu Démarrer\Programmes, Bureau) de l'utilisateur.
    pub fn dossier(id: &GUID) -> Option<PathBuf> {
        unsafe {
            let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as _));
            s.map(PathBuf::from)
        }
    }

    /// Cible d'un raccourci existant (`None` : absent ou illisible).
    pub fn lire(lnk: &Path) -> Option<PathBuf> {
        if !lnk.is_file() {
            return None;
        }
        unsafe {
            let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
            l.cast::<IPersistFile>()
                .ok()?
                .Load(&HSTRING::from(lnk), STGM_READ)
                .ok()?;
            let mut buf = vec![0u16; 32768];
            l.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
                .ok()?;
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            (n > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n])))
        }
    }

    /// Raccourci vers `exe` : dossier de travail = celui de l'exe, icône de l'exe.
    pub fn ecrire(lnk: &Path, exe: &Path) -> windows::core::Result<()> {
        unsafe {
            let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            l.SetPath(&HSTRING::from(exe))?;
            if let Some(d) = exe.parent() {
                l.SetWorkingDirectory(&HSTRING::from(d))?;
            }
            l.SetIconLocation(&HSTRING::from(exe), 0)?;
            l.SetDescription(&HSTRING::from(APP_NAME))?;
            l.cast::<IPersistFile>()?.Save(&HSTRING::from(lnk), true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raccourci_a_reecrire_et_a_nous() {
        let exe = Path::new(r"C:\Users\c\Apps\fluxdl.exe");
        assert!(a_ecrire(None, exe));
        assert!(!a_ecrire(Some(exe), exe));
        assert!(!a_ecrire(
            Some(Path::new(r"c:\users\C\apps\FLUXDL.EXE")),
            exe
        ));
        assert!(a_ecrire(
            Some(Path::new(r"C:\Users\c\Downloads\fluxdl.exe")),
            exe
        ));
        assert!(a_nous(Some(exe)));
        assert!(a_nous(Some(Path::new(
            r"C:\Users\c\Downloads\fluxdl (1).exe"
        ))));
        assert!(!a_nous(Some(Path::new(
            r"C:\Program Files\Autre\autre.exe"
        ))));
        assert!(!a_nous(Some(Path::new(r"C:\x\fluxdl.txt"))));
        assert!(!a_nous(None));
    }
}
