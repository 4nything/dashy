# Dashy — requisitos del rediseño / migración a Slint

Fuente: feedback de Luca (2026-12-06). **Mantener igual**: botón Split, ruta del servicio, comando que corre, tag de estado (running/stopped/...).

## Diseño
- Una sola fuente en toda la app (UI + terminal). Pendiente de elegir (opciones en el .pen: JetBrains Mono, IBM Plex Mono, Source Code Pro); provisoria: JetBrains Mono. Paleta: grises neutros (sin azul).
- Jerarquía clara en dropdowns/menús.
- Modales opacos (hoy tienen transparencia y se ve lo de atrás).
- Indicador claro de terminal activa (el borde que ya existe en splits funciona bien; extenderlo a todos los casos, también al cambiar de terminal).
- Botón de Settings arriba (reemplaza el botón de fuente).
- Toggle del sidebar dentro del sidebar; **colapsa** a una barra de iconos, no lo oculta.
- Context menu propio con acciones reales (copiar, pegar, seleccionar todo, limpiar, split, reiniciar, matar), no el del WebView.

## Terminal
- Ctrl+V pega (hoy hay que usar Shift+Insert). Ctrl+C copia con selección, interrumpe sin selección.
- Elegir shell por servicio/pane: PowerShell, CMD, Bash (Git Bash/WSL).
- Ctrl +/- ajusta la fuente de la terminal activa (no global).
- Matar una terminal mata todo el árbol de procesos (ya implementado con `taskkill /T /F`; en Slint usar job object para hacerlo atómico).
- Monitor de consumo por terminal (CPU / RAM del árbol de procesos). Feature nueva.
- Fix: el scroll se sale y queda cortada la mitad de la última fila (overflow vertical).

## Vista de grupo
- Hoy: solo lado a lado, o grilla fija. Quiero layouts intercambiables: grilla, columnas, filas y **foco** (agrandar uno, los otros chicos), tipo masonry bien hecho, con divisores redimensionables.

## Start / comandos guardados
- Botón Start como split-button: Start + flecha pegada con dropdown de comandos guardados (por nombre); click ejecuta ese comando.
- Diálogo de comandos guardados: el input del **comando** es grande (multilínea/ancho completo) y el del nombre es chico. Hoy está al revés y no se ve lo que se escribe.

## Stacks (nice-to-have, después de paridad)
- Un stack = conjunto de servicios que se levantan/paran juntos (api + desktop + mobile). Se parece a los Groups actuales; evaluar si Groups + "Start all" ya lo cubre o si hace falta una entidad aparte.
