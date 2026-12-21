//! Embarque dans l'installateur les fichiers de Mixeur compilés juste avant
//! (`mixeur.exe` et `mixeur_apo.dll`, même profil de compilation), plus son icône.
//!
//! S'ils n'existent pas encore (`cargo test --workspace`, par exemple), on embarque des
//! fichiers vides : l'installateur compile quand même et le signale au lancement.

use std::path::PathBuf;

#[path = "../src/logo.rs"]
mod logo;

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    // OUT_DIR = <target>/<profil>/build/…/out (le nombre de niveaux dépend de la version de
    // Cargo) : on remonte jusqu'au dossier "build", son parent est le dossier du profil.
    let profile_dir = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|b| b.parent())
        .expect("dossier du profil")
        .to_path_buf();
    for (name, env) in [
        ("mixeur.exe", "MIXEUR_PAYLOAD_EXE"),
        ("mixeur_apo.dll", "MIXEUR_PAYLOAD_DLL"),
    ] {
        let built = profile_dir.join(name);
        println!("cargo:rerun-if-changed={}", built.display());
        let path = if built.exists() {
            built
        } else {
            println!(
                "cargo:warning={name} introuvable : compile d'abord Mixeur (build-installer.ps1)"
            );
            let empty = out.join(format!("empty-{name}"));
            std::fs::write(&empty, []).unwrap();
            empty
        };
        println!("cargo:rustc-env={env}={}", path.display());
    }

    println!("cargo:rerun-if-changed=../src/logo.rs");
    let ico = out.join("setup.ico");
    std::fs::write(
        &ico,
        logo::ico_bytes(&[16, 24, 32, 48, 64, 256], [0xff, 0x6a, 0x3d]),
    )
    .unwrap();
    let rc = out.join("setup.rc");
    std::fs::write(
        &rc,
        format!(
            "1 ICON \"{}\"\n",
            ico.display().to_string().replace('\\', "\\\\")
        ),
    )
    .unwrap();
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
