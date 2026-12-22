# Fabrique MixeurSetup.exe (version finale, optimisée au maximum), et le publie si on veut.
#
#   Juste fabriquer (copie dans Téléchargements) :
#     powershell -ExecutionPolicy Bypass -File .\build-installer.ps1
#
#   Publier une nouvelle version (les Mixeur installés la proposeront tout seuls) :
#     powershell -ExecutionPolicy Bypass -File .\build-installer.ps1 -Publish 0.2.0 -Notes "Ce qui change"
#
# Étapes : numéro de version → compilation (profil dist, LTO complet) → installateur →
# signature avec ta clé privée (%USERPROFILE%\.mixeur) → copie dans Téléchargements →
# (avec -Publish) mise en ligne sur le dépôt public indiqué dans release-repo.txt.

param(
    [string]$Publish = "",
    [string]$Notes = "",
    [string]$NotesFile = ""   # notes dans un fichier UTF-8 (pratique pour les accents)
)

$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

function Find-Gh {
    $cmd = Get-Command gh -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $default = "C:\Program Files\GitHub CLI\gh.exe"
    if (Test-Path $default) { return $default }
    throw "GitHub CLI (gh) introuvable : installe-le avec  winget install --id GitHub.cli -e"
}

# 0. Numéro de version (dans Cargo.toml : c'est lui que Mixeur compare aux versions publiées).
if ($Publish) {
    if ($Publish -notmatch '^\d+\.\d+\.\d+$') { throw "Version invalide : '$Publish' (attendu : 1.2.3)" }
    $cargo = Get-Content Cargo.toml -Raw -Encoding UTF8
    $current = [regex]::Match($cargo, '(?m)^version = "([^"]+)"').Groups[1].Value
    Write-Host "Version : $current -> $Publish" -ForegroundColor Cyan
    $cargo = ([regex]'(?m)^version = "[^"]+"').Replace($cargo, "version = `"$Publish`"", 1)
    [IO.File]::WriteAllText((Join-Path $PSScriptRoot "Cargo.toml"), $cargo, (New-Object Text.UTF8Encoding $false))
}

# Rust écrit dans l'exécutable le chemin des fichiers compilés, donc ton nom d'utilisateur
# Windows : on les remplace par des noms neutres. (Cette variable remplace les options de
# .cargo/config.toml, d'où leur répétition ici.)
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
$env:CARGO_ENCODED_RUSTFLAGS = @(
    "-Ctarget-feature=+crt-static",
    "-Clink-arg=/DEPENDENTLOADFLAG:0x800",
    "--remap-path-prefix=$env:USERPROFILE=~",
    "--remap-path-prefix=$cargoHome=cargo",
    "--remap-path-prefix=$PSScriptRoot=mixeur"
) -join [char]0x1f
try {

Write-Host "1/4  Compilation de Mixeur et de l'APO (profil dist)..." -ForegroundColor Cyan
cargo build --profile dist -p mixeur -p mixeur-apo
if ($LASTEXITCODE -ne 0) { throw "La compilation de Mixeur a échoué." }

Write-Host "2/4  Compilation de l'installateur..." -ForegroundColor Cyan
cargo build --profile dist -p mixeur-setup
if ($LASTEXITCODE -ne 0) { throw "La compilation de l'installateur a échoué." }

} finally { Remove-Item Env:CARGO_ENCODED_RUSTFLAGS }

$target = (cargo metadata --no-deps --format-version 1 | ConvertFrom-Json).target_directory
$setup = Join-Path $target "dist\MixeurSetup.exe"

# Rien de personnel ne doit partir en ligne : ni nom d'utilisateur, ni nom du PC, ni dossiers.
$version = [regex]::Match((Get-Content Cargo.toml -Raw -Encoding UTF8), '(?m)^version = "([^"]+)"').Groups[1].Value
$private = @("\Users\$env:USERNAME", "/Users/$env:USERNAME", $env:COMPUTERNAME, $PSScriptRoot, $PSScriptRoot.Replace("\", "/"))
foreach ($name in "mixeur.exe", "mixeur_apo.dll", "MixeurSetup.exe") {
    $bytes = [IO.File]::ReadAllBytes((Join-Path $target "dist\$name"))
    $text = [Text.Encoding]::GetEncoding(28591).GetString($bytes)
    $wide = $text.Replace("`0", "")   # les textes UTF-16 de Windows
    foreach ($p in $private) {
        if ($text.IndexOf($p, [StringComparison]::OrdinalIgnoreCase) -ge 0 -or
            $wide.IndexOf($p, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "$name contient une information personnelle ($p) : rien n'est publié."
        }
    }
    # Mixeur refuse une mise à jour qui ne porte pas son numéro de version.
    if ($name -eq "MixeurSetup.exe" -and -not $text.Contains("MixeurReleaseVersion=$version;")) {
        throw "La version $version n'est pas inscrite dans l'installateur."
    }
}

Write-Host "3/4  Signature..." -ForegroundColor Cyan
cargo run -q -p mixeur-release -- sign $setup
if ($LASTEXITCODE -ne 0) { throw "La signature a échoué." }
cargo run -q -p mixeur-release -- verify $setup
if ($LASTEXITCODE -ne 0) { throw "La signature ne correspond pas à release-key.pub." }

$downloads = (New-Object -ComObject Shell.Application).Namespace("shell:Downloads").Self.Path
$dest = Join-Path $downloads "MixeurSetup.exe"
Copy-Item $setup $dest -Force
$size = [math]::Round((Get-Item $dest).Length / 1MB, 1)
Write-Host "4/4  Prêt : $dest ($size Mo)" -ForegroundColor Green

if ($Publish) {
    $gh = Find-Gh
    $repo = (Get-Content release-repo.txt -Raw).Trim()
    # PowerShell 5.1 transforme la sortie d'erreur d'un programme redirigée en erreur
    # PowerShell : avec "Stop", un simple "dépôt introuvable" arrêterait tout le script.
    $ErrorActionPreference = "Continue"
    & $gh repo view $repo *> $null
    $exists = ($LASTEXITCODE -eq 0)
    $ErrorActionPreference = "Stop"
    if (-not $exists) {
        Write-Host "Création du dépôt public $repo (il ne contiendra que les installateurs)..." -ForegroundColor Cyan
        # --add-readme : GitHub refuse de créer une version dans un dépôt sans aucun commit.
        & $gh repo create $repo --public --add-readme --description "Versions de Mixeur (installateurs signés)"
        if ($LASTEXITCODE -ne 0) { throw "Création du dépôt impossible." }
    }
    if ($NotesFile) { $Notes = Get-Content $NotesFile -Raw -Encoding UTF8 }
    if (-not $Notes) { $Notes = "Mixeur $Publish" }
    Write-Host "Publication de Mixeur $Publish sur $repo..." -ForegroundColor Cyan
    & $gh release create "v$Publish" $setup "$setup.sig" --repo $repo --title "Mixeur $Publish" --notes $Notes
    if ($LASTEXITCODE -ne 0) { throw "La publication a échoué." }
    Write-Host "Publié ! Les Mixeur installés proposeront la mise à jour (au lancement ou au plus tard sous 6 h, ou tout de suite via Réglages > Vérifier maintenant)." -ForegroundColor Green
}
