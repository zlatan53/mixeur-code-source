# Mixeur

Égaliseur, effets de voix, volume par appli et soundboard pour Windows, dans une seule appli libre écrite en Rust.
Mixeur se branche directement dans le moteur audio de Windows : pas de câble virtuel à installer.

*Mixeur is a free, open-source audio console for Windows, written in Rust: equalizer, voice effects, noise reduction,
per-app volume and soundboard. It plugs directly into the Windows audio engine, with no virtual audio cable.
The app is available in six languages.*

![L'égaliseur de Mixeur en mode avancé](https://raw.githubusercontent.com/zlatan53/mixeur-releases/main/images/egaliseur.png)

## Pourquoi

Pour ne plus dépendre d'applis fermées, mal optimisées, à qui il manque toujours une fonction.

## Ce qu'il fait

- **Égaliseur** : un mode simple avec des curseurs, un mode avancé à huit bandes, et une courbe par appli si on veut.
- **Micro** : réduction du bruit (souffle, ventilo, clavier), voix régulière, autotune, robot, radio, écho, réverb.
  Les effets s'entendent partout où passe le micro, même quand Mixeur est fermé.
- **Soundboard** : MP3, WAV, OGG, FLAC, M4A, avec des raccourcis qui marchent en jeu.
- **Son d'une appli dans le micro** : envoyer Spotify ou un jeu, mélangé à la voix.
- **Volume par appli**, et la musique qui baisse quand quelqu'un parle.
- **Couper le micro d'une touche**, avec un signe à l'écran.

## Installer

Télécharger `MixeurSetup.exe` depuis la [dernière version](https://github.com/zlatan53/mixeur-releases/releases/latest).
L'installateur n'a pas de certificat payant : Windows peut afficher un avertissement (Informations complémentaires,
puis Exécuter quand même). Les mises à jour, elles, sont signées, et Mixeur vérifie la signature avant de les installer.

## Compiler soi-même

Pour ne pas dépendre de l'installateur tout fait. Il faut Windows 10 ou 11, plusieurs Go libres et un peu de patience.

1. Installer les outils, une seule fois, dans PowerShell (Rust, Git et le compilateur C++ de Microsoft) :

   ```powershell
   winget install -e --id Rustlang.Rustup
   winget install -e --id Git.Git
   winget install -e --id Microsoft.VisualStudio.BuildTools --override "--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
   ```

2. Fermer PowerShell, le rouvrir, puis récupérer le code :

   ```powershell
   git clone https://github.com/zlatan53/mixeur-code-source.git
   cd mixeur-code-source
   ```

3. Compiler, puis lancer l'installateur obtenu :

   ```powershell
   cargo build --locked --profile dist -p mixeur -p mixeur-apo
   cargo build --locked --profile dist -p mixeur-setup
   .\target\dist\MixeurSetup.exe
   ```

Si Rust est déjà installé : `rustup update` (version 1.96 au moins). Pour mettre à jour Mixeur : `git pull`, puis l'étape 3.

Le « Contrôle intelligent des applications » de Windows 11, s'il est activé, peut aussi bloquer un programme compilé
sur le PC, car il n'est pas signé.

## Développer

- Lancer : `cargo run --release`
- Tests : `cargo test --workspace`
- Installateur signé : `build-installer.ps1` (demande la clé de signature privée ; sans elle, voir « Compiler soi-même »)

| Dossier | Rôle |
|---|---|
| `src/` | l'appli (interface egui, soundboard, raccourcis, mises à jour) |
| `dsp/` | le traitement du son, partagé entre l'appli et l'APO |
| `apo/` | la DLL que Windows charge dans son moteur audio |
| `setup/` | l'installateur |
| `release/` | la signature des versions |
| `lang/` | les traductions (six langues) |

L'appli et l'APO communiquent par une zone de mémoire partagée, sans verrou : le son est traité en temps réel, et le
thread audio ne doit jamais attendre. La ligne `//!` en tête de chaque fichier explique son rôle.

## Limites

- Windows seulement. Envoyer le son d'une appli dans le micro demande Windows 11, ou Windows 10 version 2004 au moins.
- Les effets du fabricant (Realtek, Nahimic) sont mis en pause sur les périphériques où Mixeur est branché.
- Un jeu en plein écran « exclusif » cache le signe du micro coupé.

## Licence

[GPL-3.0](LICENSE) : tu peux utiliser, modifier et partager ce code ; une version modifiée que tu distribues
doit rester sous la même licence, avec son code source.
