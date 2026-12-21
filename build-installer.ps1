# Fabrique MixeurSetup.exe (version finale, optimisée au maximum) dans ce dossier.
#
#   powershell -ExecutionPolicy Bypass -File .\build-installer.ps1
#
# 1. compile Mixeur et la DLL de l'APO avec le profil "dist" (LTO complet : 2-3 min) ;
# 2. compile l'installateur, qui embarque ces deux fichiers ;
# 3. copie MixeurSetup.exe dans tes Téléchargements. Un seul fichier à lancer (ou à donner).

$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

Write-Host "1/3  Compilation de Mixeur et de l'APO (profil dist)..." -ForegroundColor Cyan
cargo build --profile dist -p mixeur -p mixeur-apo
if ($LASTEXITCODE -ne 0) { throw "La compilation de Mixeur a échoué." }

Write-Host "2/3  Compilation de l'installateur..." -ForegroundColor Cyan
cargo build --profile dist -p mixeur-setup
if ($LASTEXITCODE -ne 0) { throw "La compilation de l'installateur a échoué." }

$target = (cargo metadata --no-deps --format-version 1 | ConvertFrom-Json).target_directory
$setup = Join-Path $target "dist\MixeurSetup.exe"
$downloads = (New-Object -ComObject Shell.Application).Namespace("shell:Downloads").Self.Path
$dest = Join-Path $downloads "MixeurSetup.exe"
Copy-Item $setup $dest -Force

$size = [math]::Round((Get-Item $dest).Length / 1MB, 1)
Write-Host "3/3  Prêt : $dest ($size Mo)" -ForegroundColor Green
