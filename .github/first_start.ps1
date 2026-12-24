# Opens Qlen.exe like a new user: from Downloads, on a PC without WebView2 and without Qlen.
# Removes WebView2 and Qlen's settings, so run it only on a throwaway PC.
param([Parameter(Mandatory)] [string] $Exe, [Parameter(Mandatory)] [string] $Pictures)
$ErrorActionPreference = "Stop"
if (!$env:CI) { throw "This removes WebView2. Run it only on a throwaway PC." }
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing

$download = "$HOME\Downloads\Qlen.exe"
$installed = "$env:LOCALAPPDATA\Qlen\Qlen.exe"
$config = "$env:APPDATA\Qlen\config.json"
$shortcut = [Environment]::GetFolderPath("Desktop") + "\Qlen.lnk"
$null = New-Item -ItemType Directory -Force $Pictures, "$HOME\Downloads"

function Check($what, $ok) {
    if (!$ok) { Save-Picture "failed"; throw "FAILED: $what" }
    Write-Host "ok: $what"
}
function Save-Picture($name) {
    $size = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $picture = New-Object System.Drawing.Bitmap $size.Width, $size.Height
    [System.Drawing.Graphics]::FromImage($picture).CopyFromScreen(0, 0, 0, 0, $picture.Size)
    $picture.Save("$Pictures\$name.png")
}
function Find-Window($title, $seconds) {
    $named = New-Object System.Windows.Automation.PropertyCondition ([System.Windows.Automation.AutomationElement]::NameProperty), $title
    $until = (Get-Date).AddSeconds($seconds)
    do {
        $window = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst("Children", $named)
        if ($window) { Start-Sleep -Milliseconds 500; return $window }
        Start-Sleep -Milliseconds 200
    } while ((Get-Date) -lt $until)
}
function Get-Parts($window) {
    $window.FindAll("Descendants", [System.Windows.Automation.Condition]::TrueCondition)
}
function Use-Part($window, $name, $pattern) {
    $part = Get-Parts $window | Where-Object { $_.Current.Name -eq $name } | Select-Object -First 1
    Check "the setup shows '$name'" $part
    $part.GetCurrentPattern($pattern::Pattern)
}
function Press($window, $name) { (Use-Part $window $name ([System.Windows.Automation.InvokePattern])).Invoke() }
function Get-Text($window) { (Get-Parts $window | ForEach-Object { $_.Current.Name }) -join "`n" }
function Stop-Qlen {
    if (Test-Path $installed) { $null = & $installed shutdown } else { $null = & $download shutdown }
    for ($i = 0; $i -lt 50 -and (Get-Process Qlen -ErrorAction Ignore); $i++) { Start-Sleep -Milliseconds 200 }
    Check "Qlen ended" (!(Get-Process Qlen -ErrorAction Ignore))
}
function Reset-Qlen {
    Remove-Item -Recurse -Force "$env:LOCALAPPDATA\Qlen", "$env:APPDATA\Qlen", $shortcut -ErrorAction Ignore
    Copy-Item $Exe $download -Force
}

Get-Process Qlen -ErrorAction Ignore | Stop-Process -Force
Get-ChildItem "${env:ProgramFiles(x86)}\Microsoft\EdgeWebView\Application\*\Installer\setup.exe" | ForEach-Object {
    Start-Process $_.FullName "--uninstall --msedgewebview --system-level --force-uninstall" -Wait
}
Reset-Qlen

Write-Host "`n1. Not now"
Start-Process $download
$setup = Find-Window "Qlen setup" 30
Check "the setup opens" $setup
Save-Picture "1-setup"
Get-Text $setup
Start-Process $download -Wait
$dialogs = [System.Windows.Automation.AutomationElement]::RootElement.FindAll("Children", [System.Windows.Automation.Condition]::TrueCondition)
Check "a second double-click opens no second setup" (@($dialogs | Where-Object { $_.Current.Name -eq "Qlen setup" }).Count -eq 1)
Check "it names WebView2" ((Get-Text $setup) -match "WebView2")
Check "it does not name the Media Feature Pack" ((Get-Text $setup) -notmatch "Media Feature Pack")
Press $setup "Not now"
Start-Sleep 2
Check "Qlen ended" (!(Get-Process Qlen -ErrorAction Ignore))
Check "nothing is on the Desktop" (!(Test-Path $shortcut))

Write-Host "`n2. Install"
Start-Process $download
$setup = Find-Window "Qlen setup" 30
$clock = [Diagnostics.Stopwatch]::StartNew()
Press $setup "Install"
Start-Sleep 2
Save-Picture "2-installing"
$window = Find-Window "Qlen" 300
Check "Qlen's window opens after $([int]$clock.Elapsed.TotalSeconds) s" $window
Start-Sleep 3
Save-Picture "2-window"
Check "it runs from its own folder" ((Get-Process Qlen).Path -notcontains $download)
Check "Qlen is on the Desktop" (Test-Path $shortcut)
$target = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut).TargetPath
Check "the icon starts the installed Qlen" ($target -eq $installed)
Check "Microsoft's installer is gone" (!(Test-Path "$env:LOCALAPPDATA\Qlen\MicrosoftEdge*"))
Stop-Qlen

Write-Host "`n3. The Desktop icon"
Remove-Item $download
Start-Process $shortcut
Check "Qlen's window opens" (Find-Window "Qlen" 30)
Check "the setup does not ask again" (!(Find-Window "Qlen setup" 1))

Write-Host "`n4. A newer download while Qlen records, and while it is only open"
$before = (Get-Process Qlen).Id
Copy-Item $Exe $download
(Get-Item $download).LastWriteTime = Get-Date
$null = & $installed record start
Start-Sleep 2
Start-Process $download -Wait
$saved = & $installed record stop | Out-String | ConvertFrom-Json
Check "the recording went on ($($saved.data.duration_ms) ms)" ($saved.data.duration_ms -gt 1500)
Check "the installed Qlen is still the old one" ((Get-Item $installed).LastWriteTime -lt (Get-Item $download).LastWriteTime)
Start-Process $download
for ($i = 0; $i -lt 100 -and (Get-Process -Id $before -ErrorAction Ignore); $i++) { Start-Sleep -Milliseconds 200 }
Check "the old Qlen ended" (!(Get-Process -Id $before -ErrorAction Ignore))
Check "Qlen's window opens" (Find-Window "Qlen" 30)
Check "the installed Qlen is the new one" ((Get-Item $installed).LastWriteTime -eq (Get-Item $download).LastWriteTime)
Check "it runs from its own folder" ((Get-Process Qlen).Path -notcontains $download)
Stop-Qlen

Write-Host "`n5. A PC that misses nothing, without the Desktop icon"
Reset-Qlen
Start-Process $download
$setup = Find-Window "Qlen setup" 30
Check "the setup opens" $setup
Save-Picture "5-setup"
Get-Text $setup
Check "it does not name WebView2" ((Get-Text $setup) -notmatch "WebView2")
(Use-Part $setup "Add Qlen to the Desktop" ([System.Windows.Automation.TogglePattern])).Toggle()
Press $setup "Start Qlen"
Check "Qlen's window opens" (Find-Window "Qlen" 30)
Check "nothing is on the Desktop" (!(Test-Path $shortcut))
Check "Qlen's window does not ask again" ((Get-Content $config | ConvertFrom-Json).desktop_shortcut_prompt_dismissed)
Stop-Qlen

Write-Host "`n6. A start with Windows never asks"
Reset-Qlen
Start-Process $download "--background"
Check "no setup opens" (!(Find-Window "Qlen setup" 5))
Check "Qlen runs" (Get-Process Qlen)
Stop-Qlen
