# A setup loaded from a file, on the installed Lucent: what Settings leaves behind (`setup-pending.json`) and the restart
# it asks for. The running copy must close, the setup go in whole, and Lucent be up with it. Throw-away machines only (CI).
$ErrorActionPreference = "Stop"
if (-not $env:CI) { throw "throw-away machines only" }
$exe = "$env:LOCALAPPDATA\Lucent Obsidian\lucent-obsidian.exe"
$data = "$env:APPDATA\lucent-obsidian"
# The bar itself, not its guardian copy.
function Bar { Get-CimInstance Win32_Process -Filter "Name='lucent-obsidian.exe'" | Where-Object { $_.CommandLine -notmatch "--lucent-|--winkey" } | Select-Object -First 1 }
if (-not (Test-Path $exe)) {
    $setup = (Get-ChildItem setup -Filter "*-setup.exe" | Select-Object -First 1).FullName
    # Not -Wait: it would also wait for Lucent itself, which the installer starts.
    $p = Start-Process $setup "/S /RELAUNCH" -PassThru
    if (-not $p.WaitForExit(180000)) { throw "the installer does not end" }
}
for ($i = 0; $i -lt 15 -and -not (Bar); $i++) { Start-Sleep 1 }
if (-not (Bar)) { Start-Process $exe }
for ($i = 0; $i -lt 30 -and -not (Bar); $i++) { Start-Sleep 1 }
Start-Sleep 10
$old = (Bar).ProcessId
if (-not $old) { throw "Lucent does not run" }
$layout = '[{"instanceId":"apps-1","widgetId":"apps","span":"auto"},{"instanceId":"spotify-1","widgetId":"spotify","span":"2x1"}]'
$settings = '{"theme":"black","language":"es","hasCompletedSetup":true}'
$pending = @{ kv = @{ layout = $layout; settings = $settings }; notes = @{}; missing = @("Wallpaper Engine") } | ConvertTo-Json -Depth 5
[IO.File]::WriteAllText("$data\setup-pending.json", $pending)
Start-Process $exe "--restart"
for ($i = 0; $i -lt 40; $i++) {
    Start-Sleep 1
    $new = (Bar).ProcessId
    if ($new -and $new -ne $old -and -not (Get-Process -Id $old -ErrorAction SilentlyContinue)) { break }
}
Start-Sleep 12
Get-ChildItem $env:APPDATA -Recurse -Filter exit.log -ErrorAction SilentlyContinue | ForEach-Object { Get-Content $_.FullName -Tail 12 }
$new = (Bar).ProcessId
Write-Host "before: $old, after: $new"
if (-not $new -or $new -eq $old) { throw "Lucent did not start again" }
if (Test-Path "$data\setup-pending.json") { throw "the setup was not taken" }
$kv = python -c "import sqlite3,sys,json; print(json.dumps(dict(sqlite3.connect(sys.argv[1]).execute('select key,value from kv where key in (?,?)',('layout','settings')))))" "$data\lucent.db" | ConvertFrom-Json
if ($kv.layout -notmatch "spotify") { throw "the widgets did not change: $($kv.layout)" }
if (($kv.settings | ConvertFrom-Json).theme -ne "black") { throw "the settings did not change" }
Write-Host "ok: the setup went in and Lucent runs with it"
