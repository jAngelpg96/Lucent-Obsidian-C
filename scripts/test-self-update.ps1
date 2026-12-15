# Installs the release before -Version and waits for it to become -Version by itself, as on a real PC. Throw-away
# machines only (CI): it installs for real.
param([Parameter(Mandatory)][string]$Version)
$ErrorActionPreference = "Stop"
if (-not $env:CI) { throw "throw-away machines only" }
$tags = gh release list --limit 10 --json tagName --jq '.[].tagName'
$before = $tags | Where-Object { $_ -ne "v$Version" } | Select-Object -First 1
if (-not $before) { Write-Host "no earlier release: nothing to test"; exit 0 }
gh release download $before --pattern "*-setup.exe" --dir old
$setup = (Get-ChildItem old -Filter "*-setup.exe").FullName
# Not -Wait: it would also wait for Lucent itself, which the installer starts.
$p = Start-Process $setup "/S /RELAUNCH" -PassThru
if (-not $p.WaitForExit(180000)) { throw "the installer does not end" }
$exe = "$env:LOCALAPPDATA\Lucent Obsidian\lucent-obsidian.exe"
function Installed { (Get-Item $exe -ErrorAction SilentlyContinue).VersionInfo.ProductVersion }
Write-Host "installed $before ($(Installed))"
if ("v$(Installed)" -ne $before) { throw "the earlier release did not install" }
for ($i = 0; $i -lt 60 -and (Installed) -ne $Version; $i++) { Start-Sleep 5 }
Start-Sleep 15
Get-ChildItem "$env:APPDATA" -Recurse -Filter exit.log -ErrorAction SilentlyContinue | ForEach-Object { Get-Content $_.FullName -Tail 15 }
Write-Host "after $($i * 5) s: $(Installed)"
if ((Installed) -ne $Version) { throw "it did not update itself to $Version" }
if (-not (Get-Process lucent-obsidian -ErrorAction SilentlyContinue | Where-Object Path -eq $exe)) { throw "the new version does not run" }
Write-Host "ok: $before became v$Version by itself"
