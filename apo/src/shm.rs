//! Côté APO : création de la zone partagée avec Mixeur, et lecture des réglages sauvegardés.
//! (Hors temps réel : appelé depuis `Initialize`.)

use std::ffi::c_void;

use mixeur_dsp::shared::{ApoSettings, settings_path};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
    LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::{HSTRING, w};

/// Une zone partagée ouverte. Se ferme toute seule (Drop).
pub struct Mapping {
    handle: HANDLE,
    view: *mut c_void,
}

impl Mapping {
    pub fn block<T>(&self) -> *const T {
        self.view as *const T
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view });
            let _ = CloseHandle(self.handle);
        }
    }
}

fn program_data() -> String {
    std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into())
}

/// Réglages sauvegardés par Mixeur pour ce périphérique (ou réglages neutres).
pub fn load_settings(endpoint_guid: &str) -> ApoSettings {
    std::fs::read_to_string(settings_path(&program_data(), endpoint_guid))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Crée (ou rejoint) la zone partagée du périphérique.
///
/// audiodg tourne en "Service local" (session 0) et Mixeur dans ta session : il faut
/// une zone `Global\…` et des droits explicites pour que les deux puissent l'ouvrir :
///  - Système, Service local, Administrateurs : tout ;
///  - la personne devant le PC (Mixeur) : lecture/écriture ;
///  - étiquette d'intégrité "moyenne" : un programme normal a le droit d'écrire, pas un programme
///    enfermé dans un bac à sable (onglet de navigateur…).
pub fn open_or_create<T>(name: &str) -> Option<(Mapping, bool)> {
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)(A;;GRGW;;;IU)S:(ML;;NW;;;ME)"),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .ok()?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let name = HSTRING::from(name);
        let size = size_of::<T>() as u32;
        let handle = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            Some(&sa),
            PAGE_READWRITE,
            0,
            size,
            &name,
        );
        let existed = GetLastError() == ERROR_ALREADY_EXISTS;
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        let handle = handle.ok()?;
        let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size as usize);
        if view.Value.is_null() {
            let _ = CloseHandle(handle);
            return None;
        }
        Some((
            Mapping {
                handle,
                view: view.Value,
            },
            existed,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Memory::{FILE_MAP_READ, FILE_MAP_WRITE, OpenFileMappingW};

    /// Mixeur (programme normal, sans admin) doit pouvoir rejoindre la zone et y écrire.
    #[test]
    fn a_normal_program_can_join_the_zone() {
        let name = format!("Local\\Mixeur.Test.{}", std::process::id());
        let (zone, existed) = open_or_create::<[u32; 4]>(&name).unwrap();
        assert!(!existed);
        unsafe {
            let access = FILE_MAP_READ | FILE_MAP_WRITE;
            let h = OpenFileMappingW(access.0, false, &HSTRING::from(&name)).unwrap();
            let view = MapViewOfFile(h, access, 0, 0, size_of::<[u32; 4]>());
            assert!(!view.Value.is_null());
            (view.Value as *mut u32).write_volatile(42);
            assert_eq!((zone.block::<u32>()).read_volatile(), 42);
            let _ = UnmapViewOfFile(view);
            let _ = CloseHandle(h);
        }
        // … mais pas en prendre le contrôle (changer ses droits, par exemple).
        assert!(open_or_create::<[u32; 4]>(&name).is_none());
    }
}
