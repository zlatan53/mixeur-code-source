//! Donne une vraie icône à mixeur.exe (Explorateur, raccourcis, "Applications installées") :
//! le logo est dessiné par `src/logo.rs`, encodé en .ico, puis intégré comme ressource Windows.

#[path = "src/logo.rs"]
mod logo;

fn main() {
    println!("cargo:rerun-if-changed=src/logo.rs");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico = out.join("mixeur.ico");
    std::fs::write(
        &ico,
        logo::ico_bytes(&[16, 20, 24, 32, 40, 48, 64, 256], [0xff, 0x6a, 0x3d]),
    )
    .expect("écriture de l'icône");
    let rc = out.join("mixeur.rc");
    let ico_path = ico.display().to_string().replace('\\', "\\\\");
    // La version de Cargo.toml, aussi dans les propriétés du fichier (Windows l'affiche).
    let version = env!("CARGO_PKG_VERSION");
    let nums = format!(
        "{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    std::fs::write(
        &rc,
        format!(
            "1 ICON \"{ico_path}\"\n\
             1 VERSIONINFO\n\
             FILEVERSION {nums}\n\
             PRODUCTVERSION {nums}\n\
             BEGIN\n\
               BLOCK \"StringFileInfo\"\n\
               BEGIN\n\
                 BLOCK \"040C04B0\"\n\
                 BEGIN\n\
                   VALUE \"FileDescription\", \"Mixeur\"\n\
                   VALUE \"ProductName\", \"Mixeur\"\n\
                   VALUE \"FileVersion\", \"{version}\"\n\
                   VALUE \"ProductVersion\", \"{version}\"\n\
                 END\n\
               END\n\
               BLOCK \"VarFileInfo\"\n\
               BEGIN\n\
                 VALUE \"Translation\", 0x040C, 1200\n\
               END\n\
             END\n"
        ),
    )
    .expect("écriture du .rc");
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_optional()
        .expect("compilation des ressources (rc.exe)");
}
