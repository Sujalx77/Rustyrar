param(
    [Parameter(Mandatory = $false)]
    [string]$ExecutablePath = "",

    [Parameter(Mandatory = $false)]
    [ValidateSet("en", "tr")]
    [string]$Language = "en"
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($ExecutablePath)) {
    $candidates = @(
        (Join-Path $PSScriptRoot "..\target\release\rustyrar-desktop.exe"),
        (Join-Path $PSScriptRoot "..\target\debug\rustyrar-desktop.exe"),
        (Join-Path $PSScriptRoot "..\target\release\rustyrar.exe"),
        (Join-Path $PSScriptRoot "..\target\debug\rustyrar.exe")
    )
    foreach ($c in $candidates) {
        if (Test-Path -LiteralPath $c) {
            $ExecutablePath = (Resolve-Path -LiteralPath $c).Path
            break
        }
    }
}

if ([string]::IsNullOrWhiteSpace($ExecutablePath) -or -not (Test-Path -LiteralPath $ExecutablePath)) {
    throw "RustyRAR executable not found. Build the project first or pass -ExecutablePath."
}

# This file is saved as UTF-8 with BOM so Windows PowerShell 5.1 reads these labels correctly.
if ($Language -eq "tr") {
    $labelCompress = "RustyRAR ile Sıkıştır"
    $labelOpen = "RustyRAR ile Aç"
    $labelHere = "Buraya Çıkart (RustyRAR)"
    $labelFolder = "Klasöre Çıkart (RustyRAR)"
} else {
    $labelCompress = "Compress with RustyRAR"
    $labelOpen = "Open with RustyRAR"
    $labelHere = "Extract Here (RustyRAR)"
    $labelFolder = "Extract to Folder (RustyRAR)"
}

$hkcu = [Microsoft.Win32.Registry]::CurrentUser
$icon = "$ExecutablePath,0"

function Set-ShellCommand([string]$subKey, [string]$label, [string]$cmd) {
    $key = $hkcu.CreateSubKey($subKey, $true)
    $key.SetValue("", $label)
    $key.SetValue("Icon", $icon)
    $key.Dispose()

    $cmdKey = $hkcu.CreateSubKey("$subKey\command", $true)
    $cmdKey.SetValue("", $cmd)
    $cmdKey.Dispose()
}

Set-ShellCommand "Software\Classes\*\shell\RustyRAR.Compress" $labelCompress "`"$ExecutablePath`" create `"%1.zip`" `"%1`""
Set-ShellCommand "Software\Classes\Directory\shell\RustyRAR.Compress" $labelCompress "`"$ExecutablePath`" create `"%1.zip`" `"%1`""

# Register in Windows native "Open with..." dialog for archive extensions
$appKey = $hkcu.CreateSubKey("Software\Classes\Applications\rustyrar-desktop.exe", $true)
$appKey.SetValue("FriendlyAppName", "RustyRAR")
$appKey.Dispose()
$appIcon = $hkcu.CreateSubKey("Software\Classes\Applications\rustyrar-desktop.exe\DefaultIcon", $true)
$appIcon.SetValue("", $icon)
$appIcon.Dispose()
$appCmd = $hkcu.CreateSubKey("Software\Classes\Applications\rustyrar-desktop.exe\shell\open\command", $true)
$appCmd.SetValue("", "`"$ExecutablePath`" `"%1`"")
$appCmd.Dispose()
Set-ShellCommand "Software\Classes\Applications\rustyrar-desktop.exe\shell\RustyRAR.ExtractHere" $labelHere "`"$ExecutablePath`" extract --here `"%1`""
Set-ShellCommand "Software\Classes\Applications\rustyrar-desktop.exe\shell\RustyRAR.ExtractFolder" $labelFolder "`"$ExecutablePath`" extract --to-folder `"%1`""
$supKey = $hkcu.CreateSubKey("Software\Classes\Applications\rustyrar-desktop.exe\SupportedTypes", $true)

foreach ($ext in @(".zip", ".rar", ".7z", ".tar", ".gz", ".tgz", ".zst")) {
    $supKey.SetValue($ext, "")
    Set-ShellCommand "Software\Classes\SystemFileAssociations\$ext\shell\RustyRAR.Open" $labelOpen "`"$ExecutablePath`" `"%1`""
    Set-ShellCommand "Software\Classes\SystemFileAssociations\$ext\shell\RustyRAR.ExtractHere" $labelHere "`"$ExecutablePath`" extract --here `"%1`""
    Set-ShellCommand "Software\Classes\SystemFileAssociations\$ext\shell\RustyRAR.ExtractFolder" $labelFolder "`"$ExecutablePath`" extract --to-folder `"%1`""
}
$supKey.Dispose()

Write-Host "Registered RustyRAR per-user Explorer context menus & Open With (HKCU) using $ExecutablePath"
