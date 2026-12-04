# Guía de trabajo de EmuSync

## Estado y alcance

EmuSync es una aplicación de escritorio Rust nativa para Linux y Windows (workspace Cargo en `rust/` y `xtask/`). La migración desde Kotlin/Compose terminó y el código Kotlin se retiró; su historial queda en Git. Linux está validado; Windows tiene validaciones nativas pendientes (ver «Pendientes Windows»).

Mantener los flujos y distribución visual de EmuSync, sin JVM ni WebView. No cambiar identidad, formatos, rutas, partidas, historial, backups, OAuth, Steam ni semántica de conflictos y cancelación: las instalaciones existentes deben seguir leyendo sus datos. No introducir un framework de aplicación o DI; usar bibliotecas Rust cuando hagan falta.

## Arquitectura

Workspace Cargo por capacidad: domain; application → domain; data-local, data-drive, data-updates y platform-desktop → domain; presentation → application + domain; desktop-app → todas las capas necesarias. Dominio no depende de UI, HTTP ni implementaciones de archivos/procesos. Adaptadores implementan contratos pequeños inyectados; DTO se convierten en sus límites. Composición, runtime y cierre de recursos pertenecen a desktop-app.

Las versiones de las dependencias están en `[workspace.dependencies]` del `Cargo.toml` raíz; cada crate las hereda con `workspace = true` y añade solo sus features. `[workspace.lints]` prohíbe `unsafe` (`unsafe_code = "deny"`): solo se usa donde una API de la plataforma no tiene envoltorio seguro, con `#[expect(unsafe_code, reason = "…")]` y un comentario `SAFETY`.

Interfaz con egui, winit y wgpu; Tokio para coordinación fuera de dominio, reqwest/Rustls para HTTP y Serde en adaptadores. Organizar por funcionalidad, con visibilidad mínima, errores tipados y estado observable de solo lectura. Mantener UI y operaciones bloqueantes separadas.

La interfaz solo se dibuja cuando egui (`repaint_delay`) o un evento lo pide. Enviar los eventos de fondo con `EventSender`, que despierta la ventana; un envío que no la despierta espera a una entrada ajena. No pedir un redibujado en cada frame ni hacer en el hilo de la interfaz trabajo de disco o de decodificación (las portadas se decodifican en hilos propios).

La interfaz está en inglés y español (`config.json` guarda `"language"`; sin la clave, inglés). Todo texto visible se define con ambas traducciones en `presentation/src/i18n/texts.rs` y se lee con `i18n::tr(ctx)`; no escribir literales visibles en el código. `application` emite `SyncMessage` del dominio, no texto, y `desktop-app` pone en palabras sus avisos y esos mensajes al enviarlos, con `CurrentLanguage` (`coordinator.t()`). Los detalles de capas inferiores (sistema operativo, Drive, diagnósticos) se muestran tal cual dentro de un texto traducido. Pendiente: los errores que `application` encadena como `Result<_, String>` (p. ej. cancelar la elección de carpetas en la restauración de carpetas antiguas, o errores de mapeo durante una migración) llegan en inglés; traducirlos exige tiparlos.

Los errores van al log de diagnóstico (`desktop-app/src/diagnostic_log.rs`, `<config>.log` junto a la configuración, rotado a `<config>.old.log` a 1 MiB): un error que el usuario ve se envía con `send_error_toast` o `send_error_status` (o `PlatformServices::log_error_toast`/`log_error_status`), que lo registran en inglés y lo muestran traducido con la indicación del log; un error que no se muestra se registra con `coordinator.log.error(...)` en vez de descartarlo. Registrar el `Display` de los errores (`error_chain`), nunca su `Debug` (el de `reqwest::Error` incluye la URL con su consulta); el log elimina consultas, contraseñas de URL y campos de tokens, pero no debe recibir secretos a propósito.

Cancelación de operaciones debe esperar limpieza y rollback asíncrono antes de liberar exclusión o cerrar recursos. No asumir que abortar un futuro o `Drop` realiza rollback remoto.

## Skills

- [rust-development](.agents/skills/rust-development/SKILL.md): diseño y desarrollo Rust de EmuSync.
- [rust-code-auditor](.agents/skills/rust-code-auditor/SKILL.md): auditoría profunda de código Rust (`src/`) en solo lectura (bugs, concurrencia, arquitectura y optimización) con entrega de prompt para otro agente (ejemplo: *"Usa la skill `rust-code-auditor` para auditar `rust/<crate>`"*).
- [rust-valuable-tests](.agents/skills/rust-valuable-tests/SKILL.md): pruebas por riesgos y contratos.
- [rust-adversarial-test-architect](.agents/skills/rust-adversarial-test-architect/SKILL.md): auditoría `src/` vs `tests/`, separación modular y diseño de pruebas adversariales en solo lectura con entrega de prompt para otro agente (ejemplo: *"Usa la skill `rust-adversarial-test-architect` para auditar `rust/<crate>`, los tests van en `rust/<crate>/tests/`"*).
- [rust-testing](.agents/skills/rust-testing/SKILL.md): técnicas de pruebas Rust; usar solo técnicas aplicables.
- [rust-concurrency](.agents/skills/rust-concurrency/SKILL.md): concurrencia, cancelación y ciclo de vida.
- [rust-style-clippy](.agents/skills/rust-style-clippy/SKILL.md): formato y análisis estático.
- [rust-change-workflow](.agents/skills/rust-change-workflow/SKILL.md): cierre de cada cambio de código Rust con subagentes (ver «Flujo de cambios con subagentes»).

Lectura obligatoria antes de editar (completa, en cada sesión y en cada subagente):

- Código Rust de producción (`rust/`, `xtask/`): `rust-development` y `rust-style-clippy`; además `rust-concurrency` si el cambio toca tareas, locks, atómicos, canales o cancelación.
- Pruebas (`tests/`, `*_tests.rs`, `tests.rs` o módulos `#[cfg(test)]`): `rust-valuable-tests` y `rust-testing`.

`.agents/hooks/require_skills.py` bloquea la edición hasta que se hayan leído, con la misma regla para Claude Code (`.claude/settings.json`), Codex (`.codex/hooks.json`), Antigravity (`.agents/hooks.json`) y OpenCode (`.opencode/plugins/`); sus pruebas están en `scripts/tests/agent-skill-hooks-test.sh`. Un agente sin hooks sigue obligado por esta regla.

Las skills externas proceden de [full-stack-skills/rust-skills](https://github.com/full-stack-skills/rust-skills) revisión `b8a6af74af28ee86b8cbbbc3075cde0b31a5155e`, Apache-2.0; cada copia incluye su licencia. Las reglas del usuario y esta guía prevalecen sobre ejemplos, cuotas, flujos automáticos y recomendaciones de las skills. No instalar herramientas, imponer cobertura ni ejecutar todas las combinaciones de features sin necesidad.

## Calidad y pruebas

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` y `cargo test --workspace --locked`, agregados con el verificador de arquitectura y el de la estructura de las pruebas de integración mediante `cargo xtask quality` (sin pruebas) y `cargo xtask check`. Los scripts tienen pruebas en `scripts/tests/`.

Al ejecutar localmente pruebas, Clippy o `cargo xtask`, limitar la CPU: anteponer `nice -n 19` (y `ionice -c3` si el disco se satura) y usar `CARGO_BUILD_JOBS=2`; para pruebas, `-- --test-threads=2`. Ejemplo: `CARGO_BUILD_JOBS=2 nice -n 19 cargo test --workspace --locked -- --test-threads=2`. Esto aplica también a agentes y subagentes; no es requisito de CI.

Mantener CI y resultados por plataforma, distinguir ejecución nueva de caché o informes históricos. Ejecutar pruebas y análisis afectados; ejecutar el check completo al cerrar integraciones. No agregar pruebas por movimientos mecánicos o documentación. Las pruebas deben proteger contratos y riesgos, no reflejar implementación ni cumplir cuotas.

Las pruebas de integración de cada crate se compilan en un solo binario: `rust/<crate>/tests/integration/main.rs` declara cada archivo de pruebas como módulo, y los fakes compartidos van en `tests/integration/common/` (`use crate::common;`). Un archivo suelto en `tests/` sería otro binario que vuelve a compilar `common` y se enlaza aparte, y un archivo de `tests/integration/` sin su `mod` en `main.rs` no se compila; un archivo nuevo se añade como `mod` en `main.rs`. `cargo xtask quality` rechaza ambos casos y un `tests/integration/` sin `main.rs`. Una suite se ejecuta con `cargo test -p <crate> --test integration <módulo>::`. Así, compilar desde cero las pruebas de los ocho crates con `CARGO_BUILD_JOBS=2` pasó de unos 48 s a unos 30 s (suma de las medidas de cada crate), y las pruebas lentas de archivos distintos se solapan al ejecutarse. Excepciones: `domain/tests/fixtures/` guarda datos, no pruebas, y `data-updates/tests/support/` son pruebas unitarias de `src/downloader.rs`, incluidas con `#[path]`.

- `common` no lleva `#![allow(dead_code)]`: un helper sin uso es código muerto y se borra, y uno que solo usan pruebas de una plataforma lleva su `#[cfg(...)]` (si no, Clippy falla en la otra). Por la misma razón, un archivo que solo usa `common` dentro de pruebas con `cfg` lo nombra como `crate::common::…` en vez de importarlo.
- Un módulo de una sola plataforma lo declara con `#![cfg(...)]` interno.
- Todas las pruebas comparten proceso: nada de estado global sin aislar (variables de entorno, directorio actual, puertos que se sueltan y se vuelven a enlazar; para esto último, `data-drive` usa puertos fuera del rango efímero).
- Una prueba que se relanza con `current_exe()` filtra por su nombre completo (`<módulo>::<prueba>`, con `module_path!()`) y comprueba que el hijo ejecutó la prueba.

El hook valida una exportación aislada del índice con `cargo xtask quality` y no formatea, prepara archivos ni ejecuta pruebas. No usar stash ni reset para hacerlo pasar.

### Flujo de cambios con subagentes

Todo cambio de código Rust se cierra con `rust-change-workflow`, aunque el usuario no lo pida: `cargo fmt` y Clippy; dos revisores independientes en paralelo (lógica y datos; concurrencia y diseño) que solo reciben el diff y la intención, nunca el contexto de la sesión; el agente principal verifica cada hallazgo en el código antes de aceptarlo o descartarlo con su razón; un escritor de pruebas adversariales (dos si el riesgo es alto) que solo toca pruebas y reporta como posible bug cada prueba que falla; y `cargo xtask check`. Los cambios solo de documentación o textos se quedan en formato y Clippy. En Claude Code los subagentes son `.claude/agents/rust-reviewer.md` y `.claude/agents/rust-adversarial-tester.md`. Los nombres de variables, funciones y pruebas siguen la regla de `rust-development`.

## Rendimiento

Medir antes y después de cada cambio que pueda afectar al rendimiento, en la misma máquina y sin carga pesada en paralelo. Las compilaciones siguen las limitaciones de CPU de arriba; las medidas se ejecutan sin `nice`. Comparar contra una referencia tomada con el mismo código de medición. Conservar una optimización solo si la medida la justifica. Medir cada variante con su propio binario (`--bin`) y no editar el código mientras se compila el binario que se va a medir. Renombrar un benchmark invalida sus referencias de Criterion: tomar la referencia otra vez.

- Benchmarks Criterion (`rust/data-local/benches/hashing.rs`, `rust/data-local/benches/history.rs`, `rust/presentation/benches/library_frame.rs`): `cargo bench -p <crate> --bench <nombre> -- --save-baseline <ref>` en la referencia y `-- --baseline <ref>` con el cambio; Criterion indica el cambio y si es significativo. Siempre con `--bench`, o la opción llega también a los tests y falla. No se ejecutan en CI (los runners compartidos dan demasiado ruido); Clippy con `--all-targets` los compila.
- App real (`cargo xtask perf`, solo Linux): `run --label <nombre> [--runs N] [--bin <binario>] [library|scroll|fling|spinner]` compila en release (salvo con `--bin`), ejecuta cada escenario sobre una biblioteca sintética de 200 juegos con portadas y guarda la mediana en `target/perf/<label>/`; `compare <a> <b>` imprime la tabla. La ventana se abre en el escritorio y debe quedar visible y sin tocar. Métricas útiles: `cpu_in_window_pct` (reposo o spinner), `slow_frames` y `ui_max_ms` (tirones), `covers_ready_ms`, `peak_rss_mib` y `texture_max_mib` (memoria de vídeo de las portadas, que `peak_rss_mib` no ve). Los percentiles con pocos frames (escenario `library`, que queda en reposo) no son comparables.
- Drive real (`cargo xtask perf drive --config <config> --entry <nombre> [--files N] [--runs N]`): copia la entrada y la conexión a una configuración aislada en `target/perf/drive`, mide subida inicial, sincronización sin cambios y diez archivos cambiados, y borra de Drive los archivos `perf/…` antes y después (con `curl`); la configuración copiada se elimina al terminar. Usar solo la entrada de pruebas «Test»; depende de la red, repetir y usar la mediana.
- La app solo registra métricas con `EMUSYNC_PERF_LOG=<archivo>` (una línea CSV por frame); `EMUSYNC_PERF_SCENARIO` (`spinner`, `scroll`, `fling`, `sync`) la conduce para que cada build mida el mismo trabajo.

## Empaquetado y publicación

- Linux: `scripts/build-appimage-container.sh` genera `EmuSync-x86_64.AppImage` íntegramente en Docker (Debian Bookworm, `Dockerfile` por etapas `build`, `tools` y `package`; `appimagetool` y runtime fijados por versión y SHA-256). El anfitrión solo necesita Docker y Git. `scripts/build-appimage.sh` empaqueta dentro del contenedor o con herramientas locales; usa `packaging/linux/AppRun`. Recursos en `packaging/assets/` y `packaging/linux/`.
- Windows: `scripts/build-windows-installers.sh` (WiX 4, `packaging/windows/`) genera `EmuSync-x86_64.msi` y `EmuSync-x86_64-portable.zip`; `scripts/verify-windows-installers.ps1` los instala, actualiza desde el MSI Kotlin 1.2.1, reinstala y desinstala en el runner. Forman parte de la release.
- `scripts/bump-version.sh` actualiza `workspace.package.version` y `Cargo.lock`. El workflow de release crea un borrador con el AppImage, `EmuSync-x86_64.msi` y `EmuSync-x86_64-portable.zip`, y no crea nada si falla la construcción o la verificación de Windows (`windows-packages.yml`). El mantenedor lo publica desde su equipo con `cargo xtask sign-and-publish-release <tag> <clave>`, que firma con la clave ed25519 offline `EmuSync-SHA256SUMS` (versión y SHA-256 de cada artefacto) en `EmuSync-SHA256SUMS.sig`; la clave se crea una vez con `cargo xtask release-key <ruta fuera del repositorio>` y nunca se versiona ni se sube a GitHub (`cargo xtask release-public-key <ruta>` vuelve a mostrar la pública). Conservar `io.github.ThEeLxD192.EmuSync`, el UpgradeCode Windows `a7b3c291-5f4e-4b28-98e1-d63f5e824c90` y los nombres de artefactos que busca el actualizador.

## Pendientes Windows

Ninguna validación Linux cierra Windows. Pendiente de validación nativa (no compilado ni ejecutado en Windows nativo; Wine no cuenta):

- Rutas UNC, nombres cortos 8.3 (`PROGRA~1`: la descarga confinada no los resuelve) y bloqueos de archivos de terceros (antivirus, indexador) en persistencia local y restauración.
- Identidad de rutas y mayúsculas: `data-local::path_identity` (candados, registro de `ConfigManager`, `RecoveryStore::has_unresolved`, comparación de destino de descargas de carpeta y `relative_to`), `is_excluded`, `canonical_cloud_files` y el emparejamiento local/nube de `manual.rs` pliegan mayúsculas solo cuando `cfg!(windows)`. Las pruebas `#[cfg(windows)]` de `recovery_store.rs` y `restore_paths.rs` pasan en CI, pero el emparejamiento de `manual.rs` y los candados no tienen prueba en Windows. Pendiente: la clave de `SyncHistoryStore::key` sigue dependiendo de la grafía de la ruta (cambiarla rompería el formato existente; hace falta migrar al leer) y `reserved_sibling_names` se compara con grafía exacta.
- Un fallo retenido que no es una subida incierta (p. ej. una descarga fallida) deja al supervisor con un fallo que impide cerrar la app («A sync operation needs recovery before closing»); `Coordinator::reconcile_active` no tiene llamador en la interfaz y solo entiende subidas, así que hay que matar el proceso. No es específico de Windows.
- Binario Windows: GUI en release, con icono, versión y manifiesto incrustados (`build.rs`) y CRT estático; validado salvo el icono de la ventana, corregido en `90444d3` y sin reverificar en Windows nativo.
- Procesos: búsqueda por nombre de imagen y comprobación de PID con una instantánea Toolhelp (`runner/windows_processes.rs`, `windows-sys`) en vez de lanzar `tasklist` en cada sondeo; sondeos en `spawn_blocking`; seguimiento de procesos de juego. El código Windows no se compila en Linux; el CI `windows-latest` lo compila y prueba, pero falta comprobar en Windows nativo que se detecta el cierre de un juego real y medir la CPU durante la partida.
- Selector `rfd` sin ventana padre (que no quede detrás de la app).
- Lanzadores Steam con PowerShell y manifiesto JSON.
- Instaladores WiX: la reapertura tras actualizar (`AUTOLAUNCH=1`) y el asistente con una versión más nueva que la instalada solo se prueban con dos versiones reales; falta firma de código (SmartScreen avisará). Nunca se ha publicado una release con el MSI nuevo.

Para distinguir versiones de un archivo en Windows usar volumen e índice de archivo (`GetFileInformationByHandle`, como `SyncHistoryStore`), no la fecha de creación: NTFS la hereda cuando otro archivo lo reemplaza con el mismo nombre poco después (*file tunneling*).

Registrar aquí fecha, comandos y resultado de cada validación Windows y retirar el punto cuando quede cerrado.

Validaciones Windows registradas:

- 2026-12-04, CI `windows-latest` (PR #25, run 47395122818, commit `4749497`): `Quality (Windows)` y `Tests (Windows)` pasan con el log de diagnóstico, incluidas sus pruebas multiplataforma (rotación, redacción y conexión con el coordinador; las de FIFO y carpeta borrada son solo Unix); `Windows Packages` (run 47395122785) construye y verifica el MSI y el ZIP portable. El run anterior (47393665964, commit `a463834`) falló en Clippy por un import solo usado en pruebas Unix. Falta comprobar en Windows nativo que «Abrir log» abre el archivo y que la rotación, si no puede renombrar, vacía el log. No es una validación nativa.
- 2026-12-04, CI `windows-latest` (PR #25, run 47284857906, commit `2e6af00`): `Quality (Windows)` y `Tests (Windows)` pasan con todas las dependencias al día, incluidos `windows-sys` 0.101 (Toolhelp y `GetFileInformationByHandle`, que no se compilan en Linux), aws-lc-rs en lugar de ring (aws-lc-sys desde el código fuente, con NASM precompilado y CRT estático) y `std::fs::set_times` en lugar de `filetime`; `Windows Packages` (run 47284857884) construye y verifica el MSI y el ZIP portable. No es una validación nativa.
- 2026-11-22, CI `windows-latest` (PR #24, run 45066494551, commit `f341d83`): `Quality (Windows)` y `Tests (Windows)` pasan con `[workspace.lints]` (`unsafe_code = "deny"`), incluidas las expectativas `#[expect(unsafe_code)]` de `data-local/src/history.rs` y `platform-desktop/src/runner/windows_processes.rs`, que no se compilan en Linux; `Windows Packages` (run 45066494611) construye y verifica el MSI y el ZIP portable con las dependencias heredadas del `Cargo.toml` raíz. No es una validación nativa.
- 2026-11-14, CI `windows-latest` (run 43548458487, commit `53d7d7b`): calidad y pruebas (`cargo xtask quality` y `cargo xtask test`) pasan, incluida la lista de procesos con Toolhelp (solo compilada; no hay prueba que lance un juego) y `a_history_replaced_with_the_same_size_and_time_is_read_again` sobre NTFS. El run anterior (43547850451, commit `a45ae58`) falló en esa prueba porque la caché del historial usaba la fecha de creación; corregido en `53d7d7b`.
- 2026-11-12, CI `windows-latest` (run 43309575999, commit `00e0662`): `scripts/verify-windows-installers.ps1` instala el MSI Kotlin 1.2.1, actualiza al MSI nuevo (un solo producto registrado, sin restos de la versión anterior), reinstala y desinstala conservando `%APPDATA%\emusync`; el ZIP portable trae `EmuSync.exe`, `portable.txt` y `LICENSE`; el ejecutable es GUI, con versión y CRT estático. En un PC Windows 11 nativo se instalaron, abrieron y desinstalaron el MSI y el ZIP portable sin problemas; la ventana carecía de icono propio (corregido en `90444d3`, sin reverificar).
- 2026-11-12, CI `windows-latest` (run 43304104505, commit `b3f11d5`): `cargo xtask check` y `cargo build --release --locked -p emusync-desktop-app` pasan, incluidas las pruebas `#[cfg(windows)]` de `pinned_path_windows.rs`, `recovery_store.rs`, `restore_paths.rs` y las de reemplazo del temporal de `staging.rs`. Es la primera ejecución de `xtask check` en Windows remoto.
- 2026-11-12, Windows 11 nativo (PC de prueba), `.exe` del job `windows-exe` del mismo run, con `--config` aislado y una raíz Drive sintética: se restauran desde la nube un archivo suelto borrado en local y subcarpetas de una partida de tipo carpeta; el reemplazo conserva la copia anterior en `.sync-backups`; la app cierra sin pedir recovery. Cierra la descarga de carpetas y el reemplazo del temporal en Windows. Un archivo creado a mano en Drive con la web no se lista (alcance `drive.file`, comportamiento esperado).

## Trabajo

Usar datos y Drive sintéticos aislados en desarrollo (`--config` y una cuenta o raíz Drive de prueba). El actualizador de desarrollo usa fuentes controladas. No versionar credenciales, configuración personal, partidas, historial ni backups.

Solicitar confirmación explícita antes de cada commit, mostrando cambios y mensaje propuesto en inglés. Una aprobación anterior no autoriza el siguiente commit. Antes de hacer commit, comprobar que la rama sigue abierta (`gh pr view`); si su PR ya se fusionó, crear una rama nueva desde `main` actualizado. No publicar releases ni hacer push sin autorización explícita.
