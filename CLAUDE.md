# Lucent Obsidian C

Fork de [Ayoub-Yone/Lucent-Obsidian](https://github.com/Ayoub-Yone/Lucent-Obsidian): una barra de cristal que sustituye la barra de tareas de Windows. Rust 2024, `windows` crate, licencia MIT. Los cambios propios se hacen directamente sobre `main`.

## Normas del dueño

- Responder en español, breve.
- No añadir a Claude como autor ni coautor: nada de `Co-Authored-By` ni firmas en commits o PRs.
- No añadir nada de Discord.
- No cambiar el aspecto general por iniciativa propia: lo irá pidiendo él.
- Cuando un cambio que ha pedido esté listo y probado, subirlo para que se actualicen sus PCs, y avisar cuando la versión esté publicada.
- Decir siempre qué no se ha podido probar.
- El repo es público: ni claves, ni tokens, ni datos personales en el código, los commits o este archivo.

## ⚠️ Un push a `main` actualiza los PCs

`.github/workflows/build.yml` se ejecuta en cada push a `main`: tests → instalador → pruebas de actualización (sin Lucent, NSIS, MSI) → release → comprobación de que la versión anterior se actualiza sola. Tarda unos 10-20 minutos.

- **Versión** = parche original × 1000 + número de ejecución (3.0.17 → 3.0.17021). La pone el workflow; no tocar `version` en `Cargo.toml`, salvo al traer una versión nueva del original.
- **El mensaje del commit es el texto de la release.** En inglés y describiendo el cambio.
- Un push nuevo **cancela** la ejecución en curso. Esperar a que acabe la anterior.
- Para cambios que no afectan a la app (como este archivo), poner `[skip ci]` en el mensaje: no se compila ni se publica nada.
- Cada PC busca versión al arrancar y cada 30 min (`update.rs`, `updater.rs` apunta a las releases de este fork). La instala tras 15 s sin ratón ni teclado y sin juego ni pantalla completa delante. No hay firma: se fía de HTTPS, de este repo y del SHA-256.
- No renombrar el repo, ni cambiar el nombre del instalador, `latest.json` o las URLs de `updater.rs`: los PCs dejarían de actualizarse.

Seguimiento: `gh run watch`, y después `gh release view`. Si falla solo `self-update`, la release ya está publicada: mirar el log y repetir ese trabajo una vez (`gh run rerun <id> --failed`), porque justo tras publicar puede fallar por tiempos.

## Compilar y probar en Windows

Hace falta Rust estable (MSVC) y Visual Studio Build Tools con C++. NSIS solo para generar el instalador en local, que normalmente no hace falta.

```powershell
cargo test --workspace --exclude glyphon
cargo build --release -p lucent-app
```

La compilación va a `C:\BuildCache\lucent-optimized` (`.cargo/config.toml`), no a `target`.

### Probar una versión local

Solo puede haber una copia abierta, y la local usa **los mismos datos** que la instalada (`%APPDATA%\lucent-obsidian`). Pasos:

1. Copiar `%APPDATA%\lucent-obsidian` a otra carpeta si el cambio toca ajustes o la base de datos.
2. Cerrar la instalada: `& "$env:LOCALAPPDATA\Lucent Obsidian\lucent-obsidian.exe" --quit` (comprobar antes la ruta real del proceso).
3. Abrir `C:\BuildCache\lucent-optimized\release\lucent-obsidian.exe`.
4. Al terminar, cerrarla con `--quit` y **volver a abrir la instalada**.

Cuidado con:
- **El inicio con Windows** se registra con la ruta de la copia que se abre. Si no se vuelve a abrir la instalada, Windows arrancaría la local, que no es la que se actualiza.
- La copia local se cree la 3.0.17, más antigua que la publicada, así que puede descargar e instalar la release en mitad de una prueba.
- Si la barra de Windows no vuelve: **Ctrl + Alt + Mayús + R**.
- No usar a la vez que TranslucentTB.

Ayudas: `--open-settings`, `--demo-toasts`, `--setup-wizard`, `--lang es`, `--theme`; en debug, `LUCENT_OPEN_FLYOUT=<id del widget>`; `LUCENT_PERF=1` registra tiempos.

## Dónde está cada cosa

- `crates/lucent-core`: Windows, datos, servicios. `crates/lucent-app`: la barra, los widgets y Ajustes. `crates/lucent-render`: dibujo en GPU (todos los textos van por encima de todos los fondos).

| Función | Archivos |
|---|---|
| Esquina inferior derecha → escritorio | `lucent-app/src/corner.rs` |
| Barra visible si no hay ventanas; ocultarla con juegos a pantalla completa | `lucent-app/src/watch.rs`, `dock.rs` (`game_fullscreen`), `lucent-core/src/win32/apps_enum.rs` |
| «Reloj de juego»: reloj con baterías al borde de la pantalla libre (no sale por un Escritorio remoto, p. ej. PoliLabs) | `lucent-app/src/edge_clock.rs`, `watch.rs` |
| Carpetas ancladas con desplegable | `widgets/pinned_folder.rs`, `win32/folder_view.rs` |
| Batería de los HyperX Cloud Flight (aproximada, por voltaje) | `win32/hyperx.rs`, `widgets/devices.rs` |
| Widgets multimedia y Spotify | `widgets/media.rs`, `widgets/act.rs`, `win32/media_smtc.rs` |
| API de Spotify | `providers/spotify.rs` |
| Panel a la derecha de un desplegable | `widgets/mod.rs` (`side`, `side_width`, `place_side`) |
| Botones del reproductor en las miniventanas | `ui/preview.rs`, `dock.rs` |
| Copiar la configuración a un archivo | `storage/setup_file.rs`, `lucent-app/src/setup.rs` |
| Sincronizar la configuración por OneDrive | `storage/setup_sync.rs` |
| Cerrar y reabrir apps de la bandeja (WhatsApp) | `win32/tray_icons.rs`, `win32/apps_enum.rs` |
| Actualizaciones | `lucent-app/src/update.rs`, `lucent-core/src/updater.rs` |

### Al añadir algo

- **Textos:** inglés como clave en `lucent-core/i18n/native.txt` (15 columnas separadas por `|`, sin claves repetidas) o `(clave, en, fr)` en `NATIVE` de `src/i18n/dict.rs`. Los tests avisan si falta algo.
- **Servicio que hay que conectar:** añadir su fila en `row_of` (`settings.rs`), para que el botón "Conectar" lleve a su sitio.
- **Ajuste o dato nuevo:** decidir si debe ir en la copia de configuración (`KEYS` en `setup_file.rs`). Cuentas, claves, tareas y portapapeles no van.
- **Iconos:** `ui/lucide.rs` lo genera `scripts/gen-lucide.py`, que espera `lucide-react` en el `node_modules` de la carpeta superior.

### Spotify

- PKCE con el client ID del propio usuario, sin client secret. Redirect URI `http://127.0.0.1:43917/callback`. Necesita Premium. El refresh token se guarda cifrado con DPAPI, en cada PC.
- Si se añade un permiso (scope), hay que volver a iniciar sesión en cada PC.
- La API no deja activar el aleatorio inteligente (solo se muestra su estado) ni saber qué playlists están ancladas: se anclan en Lucent.
- Las playlists suenan en aleatorio, salvo las creadas por Spotify. Orden: ancladas y luego por última escucha.

## Traer novedades del original

```powershell
git remote add upstream https://github.com/Ayoub-Yone/Lucent-Obsidian.git
git fetch upstream
git merge upstream/main
```

Al resolver conflictos, conservar la versión del fork en `updater.rs`, `update.rs` y `.github/workflows/build.yml`. Hacerlo solo si el dueño lo pide.

## Pendiente de confirmar en los PCs

- Menú de Spotify de la 3.0.17021 (orden de playlists, bucle, aleatorio) con la cuenta real.
- Copia de la configuración y sincronización entre los dos PCs.
- Juegos: LoL en ventana y a pantalla completa, con la barra en la otra pantalla.
