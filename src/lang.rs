//! Les langues de Mixeur.
//!
//! Dans le code, les textes sont en français et servent de clé : `tr("Réglages")` rend le texte
//! dans la langue choisie, `trf!("Version {}", v)` fait la même chose avec des valeurs. Les
//! traductions sont dans `lang/*.txt`. La langue peut changer à tout moment : elle est relue à
//! chaque image, donc toute la fenêtre suit immédiatement.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

/// Code (enregistré dans les réglages), nom affiché, identifiant Windows de la langue.
/// Même ordre que dans les fichiers, à part le français (la clé), qui vient en premier.
pub const LANGS: [(&str, &str, u16); 6] = [
    ("fr", "Français", 0x0c),
    ("en", "English", 0x09),
    ("es", "Español", 0x0a),
    ("de", "Deutsch", 0x07),
    ("it", "Italiano", 0x10),
    ("pt", "Português", 0x16),
];
const ENGLISH: usize = 1;

const FILES: [&str; 3] = [
    include_str!("../lang/ui.txt"),
    include_str!("../lang/studio.txt"),
    include_str!("../lang/setup.txt"),
];

/// La langue en cours (position dans `LANGS`). `set` est appelé au tout début de `main`.
static CURRENT: AtomicU8 = AtomicU8::new(0);

/// La langue de Windows, ou l'anglais si on ne l'a pas.
pub fn system() -> usize {
    let id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    from_windows(id)
}

/// Les 10 bits du bas donnent la langue, le reste le pays (français de France, du Canada…).
fn from_windows(id: u16) -> usize {
    LANGS
        .iter()
        .position(|l| l.2 == id & 0x3ff)
        .unwrap_or(ENGLISH)
}

/// Applique un choix enregistré (`None` ou inconnu = suivre Windows).
pub fn set(code: Option<&str>) {
    // (Debug : MIXEUR_LANG=de force une langue, pour les captures d'écran.)
    let forced = std::env::var("MIXEUR_LANG").ok().filter(|_| cfg!(debug_assertions));
    let i = forced
        .as_deref()
        .or(code)
        .and_then(|c| LANGS.iter().position(|l| l.0 == c))
        .unwrap_or_else(system);
    CURRENT.store(i as u8, Ordering::Relaxed);
}

pub fn current() -> usize {
    CURRENT.load(Ordering::Relaxed) as usize
}

type Catalog = HashMap<&'static str, [&'static str; LANGS.len() - 1]>;

fn catalog() -> &'static Catalog {
    static C: OnceLock<Catalog> = OnceLock::new();
    C.get_or_init(|| FILES.iter().flat_map(|f| parse(f)).collect())
}

/// Un bloc par texte : la clé en français, puis une ligne par langue.
fn parse(file: &'static str) -> Vec<(&'static str, [&'static str; LANGS.len() - 1])> {
    let mut out = Vec::new();
    let mut block: Vec<&'static str> = Vec::new();
    for line in file.lines().chain([""]) {
        if line.starts_with("# ") {
            continue;
        }
        if !line.is_empty() {
            block.push(unescape(line));
        } else if let Some((key, rest)) = block.split_first() {
            if let Ok(t) = rest.try_into() {
                out.push((*key, t));
            }
            block.clear();
        }
    }
    out
}

/// `\n` écrit dans le fichier → vrai retour à la ligne. (Gardé jusqu'à la fin du programme.)
fn unescape(line: &'static str) -> &'static str {
    if line.contains("\\n") {
        Box::leak(line.replace("\\n", "\n").into_boxed_str())
    } else {
        line
    }
}

/// Le texte dans la langue en cours. Sans traduction, on rend le français tel quel : ça permet
/// aussi de passer un texte qui n'en a pas besoin (un nom de préréglage tapé à la main…).
pub fn tr<'a>(s: &'a str) -> &'a str {
    match current() {
        0 => s,
        i => catalog().get(s).map_or(s, |t| t[i - 1]),
    }
}

/// Remplace les `{}` (dans l'ordre) ou `{0}`, `{1}` (si la langue change l'ordre).
pub fn fill(text: &str, args: &[&dyn Display]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(text.len() + 16);
    let (mut rest, mut next) = (text, 0);
    while let Some(i) = rest.find('{') {
        let Some(len) = rest[i..].find('}') else { break };
        let inside = &rest[i + 1..i + len];
        let index = if inside.is_empty() {
            next += 1;
            Some(next - 1)
        } else {
            inside.parse().ok()
        };
        out.push_str(&rest[..i]);
        match index.and_then(|k: usize| args.get(k)) {
            Some(a) => {
                let _ = write!(out, "{a}");
            }
            // Pas une valeur : une accolade du texte, comme dans "AltGr (@, #, {…)".
            None => out.push_str(&rest[i..=i + len]),
        }
        rest = &rest[i + len + 1..];
    }
    out + rest
}

/// `format!` traduit. Les valeurs sont formatées à part : `trf!("{} ms", format_args!("{x:.0}"))`.
#[macro_export]
macro_rules! trf {
    ($text:literal $(, $arg:expr)* $(,)?) => {
        $crate::lang::fill($crate::lang::tr($text), &[$(&$arg as &dyn std::fmt::Display),*])
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nombre de valeurs attendues par un texte.
    fn holes(s: &str) -> usize {
        s.matches("{}").count() + (0..4).filter(|k| s.contains(&format!("{{{k}}}"))).count()
    }

    #[test]
    fn every_block_is_complete() {
        for (n, f) in FILES.iter().enumerate() {
            let mut lines = 0;
            let mut key = "";
            for l in f.lines().chain([""]) {
                if l.starts_with("# ") {
                    continue;
                }
                assert_eq!(l, l.trim(), "fichier {n} : espace en trop");
                if l.is_empty() {
                    assert!(lines == 0 || lines == LANGS.len(), "{key} : {lines} lignes");
                    lines = 0;
                } else {
                    if lines == 0 {
                        key = l;
                    }
                    lines += 1;
                }
            }
        }
        let total: usize = FILES.iter().map(|f| parse(f).len()).sum();
        assert_eq!(total, catalog().len(), "un texte est là deux fois");
        for (k, t) in catalog() {
            for (l, s) in LANGS[1..].iter().zip(t) {
                assert_eq!(holes(k), holes(s), "{} : valeurs de {k:?}", l.0);
                assert_eq!(k.matches('\n').count(), s.matches('\n').count(), "{} : {k:?}", l.0);
            }
        }
    }

    /// Les textes d'un fichier source : (dans un `tr` ou `trf!`, le texte). Sans commentaires
    /// ni tests.
    fn literals(src: &str) -> Vec<(bool, String)> {
        let src = src.replace('\r', "");
        let src = src.split("\n#[cfg(test)]\nmod ").next().unwrap();
        let (mut out, mut i, b) = (Vec::new(), 0, src.as_bytes());
        while i < b.len() {
            if src[i..].starts_with("//") {
                i += src[i..].find('\n').unwrap_or(src.len() - i);
            } else if b[i] == b'\'' && b.get(i + 2) == Some(&b'\'') {
                i += 3; // un caractère, comme '"'
            } else if b[i] == b'"' {
                let start = i + 1;
                i = start;
                while b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                let before = src[..start - 1].trim_end();
                let used = before.ends_with("tr(") || before.ends_with("trf!(");
                // "\" en fin de ligne : le texte continue à la ligne suivante.
                let mut text = String::new();
                for (n, l) in src[start..i].split("\\\n").enumerate() {
                    text += if n == 0 { l } else { l.trim_start() };
                }
                out.push((used, text.replace("\\\"", "\"").replace("\\n", "\n")));
                i += 1;
            } else {
                i += 1;
                while !src.is_char_boundary(i) {
                    i += 1;
                }
            }
        }
        out
    }

    /// Relit tout le code : chaque texte affiché doit exister dans toutes les langues, et aucun
    /// texte en français ne doit avoir été oublié.
    #[test]
    fn nothing_is_left_untranslated() {
        // Jamais montrés à l'utilisateur, ou qui ne sont pas du français.
        const FINE: [&str; 9] = [
            "écouteur",
            "kopfhörer",
            "-∞ dB",
            "[maj] notification Windows : Mixeur {version}",
            "- Bouton de mise à jour dans la barre de titre\n- Rappels quand une version attend",
            "Réseau de microphones",
            "{apo}   ·   {engine}",
            "{mode} · {:.0} %",
            "APO · {}",
        ];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut missing = Vec::new();
        for dir in ["src", "setup/src"] {
            for e in std::fs::read_dir(root.join(dir)).into_iter().flatten().flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                // system.rs : journal technique de l'installation. lang.rs : ce fichier.
                if !name.ends_with(".rs") || name == "system.rs" || name == "lang.rs" {
                    continue;
                }
                for (used, t) in literals(&std::fs::read_to_string(e.path()).unwrap()) {
                    let known = catalog().contains_key(t.as_str());
                    let french = t.chars().any(|c| "éèêàùçôîûœÉÀÊ«»…·’".contains(c))
                        || [" de ", " le ", " la ", " un ", " ton ", " est ", " pas "]
                            .iter()
                            .any(|w| t.contains(w));
                    if !known && (used || french && !FINE.contains(&t.as_str())) {
                        missing.push(format!("{name} : {t:?}"));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "{}", missing.join("\n"));
    }

    #[test]
    fn fills_values_in_any_order() {
        assert_eq!(fill("a {} b {}", &[&1, &"x"]), "a 1 b x");
        assert_eq!(fill("{1} puis {0}", &[&1, &2]), "2 puis 1");
        assert_eq!(fill("AltGr (@, #, {…)", &[]), "AltGr (@, #, {…)");
    }

    #[test]
    fn follows_windows_and_falls_back_to_english() {
        let code = |id| LANGS[from_windows(id)].0;
        assert_eq!(code(0x040c), "fr"); // France
        assert_eq!(code(0x0c0c), "fr"); // Canada
        assert_eq!(code(0x0816), "pt"); // Portugal
        assert_eq!(code(0x0416), "pt"); // Brésil
        assert_eq!(code(0x0411), "en"); // japonais : pas encore traduit
    }
}
