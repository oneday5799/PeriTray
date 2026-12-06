# test-local.ps1 —— 本机测试 MSIX（需开发者模式）
param(
    [string]$Version = "1.3.5.0",
    [string]$Target = "x64"
)

$ErrorActionPreference = "Stop"

$ScriptDir = $PSScriptRoot
$outputDir = Join-Path $ScriptDir "output"
$outputMsix = Join-Path $outputDir "PeriTray_${Version}_${Target}.msix"
$stageDir = Join-Path $ScriptDir "stage"

if (-not (Test-Path $outputMsix)) {
    Write-Error "MSIX file not found: $outputMsix"
    exit 1
}

# 检查开发者模式
$devMode = Get-ItemProperty -Path "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock" -Name "AllowDevelopmentWithoutDevLicense" -ErrorAction SilentlyContinue
if ($devMode.AllowDevelopmentWithoutDevLicense -ne 1) {
    Write-Host "Developer Mode not enabled, attempting to enable..." -ForegroundColor Yellow
    reg add "HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock" /v AllowDevelopmentWithoutDevLicense /t REG_DWORD /d 1 /f
    Write-Host "Developer Mode enabled (may require restart)" -ForegroundColor Green
}

# 卸载旧版本（若存在）
Write-Host "Uninstalling old version..." -ForegroundColor Cyan
Get-AppxPackage -Name "Oneday.PeriTray" | Remove-AppxPackage -ErrorAction SilentlyContinue

# 未签名的 MSIX 改用 -Register + AppxManifest.xml 注册
Write-Host "Installing MSIX (using Register method for unsigned package)..." -ForegroundColor Cyan
$manifestPath = Join-Path $stageDir "AppxManifest.xml"
if (-not (Test-Path $manifestPath)) {
    Write-Error "AppxManifest.xml not found in stage directory. Run stage.ps1 first."
    exit 1
}

Add-AppxPackage -Register $manifestPath

# 清理开始菜单里的重复项（-Register 会额外留下裸 EXE 条目）
$shortcutPath = Join-Path ([Environment]::GetFolderPath('StartMenu')) 'Programs\PeriTray.lnk'
if (Test-Path $shortcutPath) {
    Remove-Item $shortcutPath -Force
    Write-Host "Removed duplicate Start Menu shortcut" -ForegroundColor Cyan
}

Write-Host "Installation complete" -ForegroundColor Green
Write-Host ""
Write-Host "Test steps:" -ForegroundColor Yellow
Write-Host "  1. Find PeriTray in Start Menu" -ForegroundColor White
Write-Host "  2. Launch the app and verify functionality" -ForegroundColor White
Write-Host "  3. Uninstall: Get-AppxPackage -Name 'Oneday.PeriTray' | Remove-AppxPackage" -ForegroundColor White
