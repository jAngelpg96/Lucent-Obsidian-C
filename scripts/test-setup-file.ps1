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

# The same through the shared file, as another PC leaves it in OneDrive: taken by itself while nobody uses the PC, once.
$cloud = "$env:TEMP\cloud"
New-Item -ItemType Directory -Force "$cloud\Lucent" | Out-Null
$env:OneDriveConsumer = $cloud
$mode = '{"mode":"other"}'
python -c "import sqlite3,sys; c=sqlite3.connect(sys.argv[1],timeout=20); c.execute('insert or replace into kv(key,value,updated_at) values (?,?,0)',('setup_sync',sys.argv[2].replace(chr(39),chr(34)))); c.commit()" "$data\lucent.db" $mode.Replace('"', "'")
$shared = @{ kind = "lucent-obsidian-setup"; format = 1; revision = "1-TOWER"; folders = @{}; notes = @{}; images = @{}
    kv = @{ settings = $settings.Replace("black", "obsidian"); layout = $layout; pinned_apps = "[]" } } | ConvertTo-Json -Depth 5
[IO.File]::WriteAllText("$cloud\Lucent\setup.json", $shared)
Start-Process $exe "--restart"
function Theme { (python -c "import sqlite3,sys; print(sqlite3.connect(sys.argv[1],timeout=20).execute('select value from kv where key=?',('settings',)).fetchone()[0])" "$data\lucent.db" | ConvertFrom-Json).theme }
for ($i = 0; $i -lt 40 -and (Theme) -ne "obsidian"; $i++) { Start-Sleep 3 }
Write-Host "theme after $($i * 3) s: $(Theme)"
if ((Theme) -ne "obsidian") { throw "the shared setup was not taken" }
Start-Sleep 8
$one = (Bar).ProcessId
# Past the next looks: no second restart, and the shared file is left as it came.
Start-Sleep 60
$two = (Bar).ProcessId
Write-Host "process: $one, then $two"
if (-not $two -or $one -ne $two) { throw "it keeps starting again" }
if ((Get-Content -Raw "$cloud\Lucent\setup.json" | ConvertFrom-Json).revision -ne "1-TOWER") { throw "it wrote the setup back with no change" }
Write-Host "ok: the shared setup was taken once"
