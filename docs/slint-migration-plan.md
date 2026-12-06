# Dashy: Tauri 2 → Slint — plan de migración

## Qué hay hoy (~5.900 líneas)
- **Backend Rust (~500 líneas)**: `pty.rs` (portable-pty, registro de sesiones, `kill_tree` con taskkill), `config.rs` (JSON atómico), `tray.rs`, `lib.rs` (single-instance, close-to-tray, kill_all al salir). Plugins: dialog, fs, notification, os, autostart.
- **Frontend SolidJS (~5.400 líneas)**: Sidebar (1.020, con drag & drop), stores, `service-runner.ts` (321), `terminal-manager.ts` (624), diálogos Kobalte, TitleBar propia (sin decoraciones), CSS Tailwind.
- **Terminal = xterm.js**, y la lógica de "busy/idle" (detectar prompt de cmd leyendo la línea del cursor), el auto-respondido de "Terminate batch job (Y/N)?" y el stash de terminales dependen de su buffer.

## Partes difíciles
1. **Renderizado de terminal** (el grueso). Slint no tiene widget de terminal. Hay que: parsear VT (crate `alacritty_terminal` o `vt100`/`termwiz`), y dibujar la grilla. Opciones en Slint: (a) renderizar la grilla a un `Image` (SharedPixelBuffer) con `fontdue`/`cosmic-text` en cada frame con cambios; (b) un `Text` por fila (lento con 5000 líneas de scrollback y colores por celda); (c) componente propio con `Path`/`Rectangle` por run. Recomiendo (a) con dirty-rows. Además hay que reimplementar: selección y copiar/pegar, scroll, cursor, teclado→bytes VT (flechas, Ctrl+*, IME), resize→cols/rows, colores 16/256/truecolor, wide chars.
2. **Detección de actividad / prompt**: hoy se lee `buffer.getLine`. Con `alacritty_terminal` es equivalente (grid + cursor), se porta casi 1:1 a Rust.
3. **Drag & drop del sidebar** (ya fue frágil en Tauri): Slint tiene `DragArea`/`DropArea`, hay que rehacer la lógica de reordenado.
4. **Ventana sin decoraciones + tray + single-instance + autostart + notificaciones**: Slint no trae nada de eso. Usar `tray-icon`, `single-instance`, `auto-launch`, `notify-rust`/`winrt-notification`, `rfd` (diálogo de carpeta). Barra de título propia: `no-frame` + `drag` por winit.
5. **Estado reactivo**: Solid stores → modelos Slint (`VecModel`) + estructuras Rust con `Rc<RefCell>`; sin el modelo fino de señales hay que cuidar qué se refresca.
6. **Diseño**: Tailwind/CSS → `.slint` (temas, fuentes JetBrains/Geist/Inter embebidas, iconos Phosphor → SVG).
7. **Sin webview** = se pierde devtools; ganancia: ~menos RAM, binario único, sin `unsafe-eval`.

## Plan por fases (cada una compila y corre)
0. Workspace: crate `dashy-core` (pty, config, tipos, runner, detección de actividad; sin UI) + crate `dashy-slint`. Se saca `pty.rs`/`config.rs` de Tauri (cambiar `AppHandle.emit` por canal `mpsc`/callbacks). Esto también se puede probar sin UI.
1. **Spike de terminal** (el riesgo): ventana Slint con un solo pane cmd: PTY → `alacritty_terminal` → render a imagen, teclado, resize, scroll. Decidir acá si el rendimiento alcanza antes de seguir.
2. Port de `service-runner` + `terminal-manager` a Rust (estados stopped/starting/running/…, Start/Stop/Restart, kill_tree, auto-respuesta batch, busy/idle).
3. UI estática: TitleBar, Sidebar (apps/servicios/grupos, colapsar), GroupView/TerminalSplit (splits con divisores).
4. Diálogos (App/Service/Group/Confirm), saved commands, Appearance (fuentes, tamaño).
5. Drag & drop, selección/copiado, "Jump to bottom".
6. Tray, close-to-tray, single-instance, autostart, notificaciones, kill_all al salir, icono/instalador (cargo-packager o WiX).
7. Paridad + borrar `src/`, `src-tauri/`, Vite, npm.

## Rediseño (con Pencil / .pen)
Sí, usaría pen: diseñar las pantallas en un `.pen` (sidebar, vista de grupo con splits, diálogos, tema de terminal, tokens de color/tipografía/espaciado) y traducirlo a `.slint`. Slint no importa .pen, así que los tokens van a un `global Theme` y el diseño se porta a mano. Orden: rediseño en pen antes de la Fase 3 (UI estática), así se construye una sola vez. La Fase 1 (spike de terminal) no depende del diseño y arranca ya.

## Decisiones que necesito de vos
- Licencia: Slint royalty-free con atribución "Made with Slint" (decidido por Luca; vale para Dashy y Talkium).
- ¿Renderer: `femtovg` (GPU) o `skia`? Para el spike usaría el por defecto (femtovg) y pruebo.
- ¿Mantengo Tauri en paralelo hasta paridad (yo recomiendo sí, en rama), o corte directo?
- ¿Solo Windows (como hoy: shell `cmd`) o apuntamos a multiplataforma?

## Estimación
Fase 1 (spike) es 40% del riesgo; el resto es portado mecánico. Rama: `claude/project-thread-ibwcon`.
