//! Outil de publication de Mixeur (pour toi seulement, jamais livré aux utilisateurs).
//!
//!   mixeur-release keygen          crée ta clé de signature (une seule fois)
//!   mixeur-release sign <fichier>  écrit <fichier>.sig
//!   mixeur-release verify <fichier> vérifie <fichier>.sig avec la clé publique du projet
//!
//! La clé PRIVÉE est rangée dans %USERPROFILE%\.mixeur\release-signing.key, hors du projet :
//! elle ne part jamais sur GitHub. La clé PUBLIQUE va dans release-key.pub, à la racine du
//! projet : Mixeur l'embarque et refuse toute mise à jour qui n'est pas signée avec ta clé.
//!
//! Garde une copie de la clé privée en lieu sûr (clé USB…) : sans elle, tu ne pourras plus
//! publier de mises à jour acceptées par les Mixeur déjà installés.

use std::path::PathBuf;

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};

fn key_path() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").expect("USERPROFILE introuvable");
    PathBuf::from(home)
        .join(".mixeur")
        .join("release-signing.key")
}

fn project_pub_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("release-key.pub")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    let s = s.trim();
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hexadécimal invalide"))
        .collect()
}

fn load_signing_key() -> SigningKey {
    let text = std::fs::read_to_string(key_path()).unwrap_or_else(|_| {
        eprintln!(
            "Clé de signature introuvable ({}). Lance d'abord : mixeur-release keygen",
            key_path().display()
        );
        std::process::exit(2)
    });
    let seed: [u8; 32] = unhex(&text).try_into().expect("clé privée invalide");
    SigningKey::from_bytes(&seed)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("keygen") => {
            let path = key_path();
            if path.exists() {
                eprintln!(
                    "Une clé existe déjà ({}) : je ne l'écrase pas.",
                    path.display()
                );
                std::process::exit(1);
            }
            let mut seed = [0u8; 32];
            getrandom::fill(&mut seed).expect("générateur aléatoire indisponible");
            let key = SigningKey::from_bytes(&seed);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, hex(&seed)).unwrap();
            std::fs::write(project_pub_path(), hex(key.verifying_key().as_bytes())).unwrap();
            println!(
                "Clé privée : {} (garde-en une copie, ne la partage jamais)",
                path.display()
            );
            println!("Clé publique : {}", project_pub_path().display());
        }
        Some("sign") => {
            let file = PathBuf::from(args.get(2).expect("fichier à signer manquant"));
            let data = std::fs::read(&file).expect("lecture du fichier");
            let sig = load_signing_key().sign(&data);
            let out = PathBuf::from(format!("{}.sig", file.display()));
            std::fs::write(&out, hex(&sig.to_bytes())).unwrap();
            println!("Signé : {}", out.display());
        }
        Some("verify") => {
            let file = PathBuf::from(args.get(2).expect("fichier manquant"));
            let data = std::fs::read(&file).expect("lecture du fichier");
            let sig_hex = std::fs::read_to_string(format!("{}.sig", file.display()))
                .expect(".sig introuvable");
            let pub_bytes: [u8; 32] = unhex(&std::fs::read_to_string(project_pub_path()).unwrap())
                .try_into()
                .unwrap();
            let key = VerifyingKey::from_bytes(&pub_bytes).expect("clé publique invalide");
            let sig_bytes: [u8; 64] = unhex(&sig_hex).try_into().expect("signature invalide");
            match key.verify(&data, &Signature::from_bytes(&sig_bytes)) {
                Ok(()) => println!("Signature valide."),
                Err(_) => {
                    eprintln!("Signature INVALIDE.");
                    std::process::exit(1)
                }
            }
        }
        _ => {
            eprintln!("Usage : mixeur-release keygen | sign <fichier> | verify <fichier>");
            std::process::exit(2)
        }
    }
}
