<p align="center"><img src="assets/app_icon.png" alt="git2pkg" width="128"></p>

[English](README.md) | [Deutsch](README.de.md) | [Türkçe](README.tr.md) | [Español](README.es.md) | [Français](README.fr.md)

# git2pkg

[![CI](https://github.com/hyalcin70/git2pkg/actions/workflows/ci.yml/badge.svg)](https://github.com/hyalcin70/git2pkg/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/hyalcin70/git2pkg?include_prereleases&label=release)](https://github.com/hyalcin70/git2pkg/releases)

Una pequeña interfaz de escritorio Linux que compila **proyectos nativos Linux
compatibles** desde repositorios Git **dentro de un contenedor desechable
(Podman/Docker)** y coloca el resultado en una carpeta de salida visible
(`~/Downloads/git2pkg` por defecto). El sistema anfitrión nunca necesita una
cadena de compilación ni bibliotecas de compilación.

`git2pkg` funciona completamente en local, sigue reglas fijas y cada paso se puede seguir.
**No contiene IA, LLM ni llamadas a APIs externas.** Las decisiones de compilación
se toman mediante detección de archivos, expresiones regulares sobre la salida
del compilador y el gestor de paquetes del contenedor.

> [!WARNING]
> **Estado beta:** `git2pkg` está en fase beta: el alcance admitido está completo y el foco es la estabilidad. Pruebe en contenedores desechables, conserve copias de seguridad y notifique fallos con el registro de compilación completo.

## Capturas de pantalla

<p align="center">
  <img src="assets/screenshots/working-build-dark.png" alt="Una compilación en curso: registro en vivo del contenedor, sistema de compilación detectado y compilación" width="49%">
  <img src="assets/screenshots/finished-package-light.png" alt="Paquete terminado con su ruta de salida y el comando de instalación nativo" width="49%">
</p>
<p align="center">
  <img src="assets/screenshots/multi-distro-target.png" alt="Selección de otra versión de destino" width="49%">
  <img src="assets/screenshots/info-dialog.png" alt="El diálogo de información con versión, licencia y número de reglas aprendidas" width="49%">
</p>

## Alcance compatible

`git2pkg` está pensado para proyectos nativos de escritorio y CLI en Linux. **No
es un constructor universal**: los sistemas de compilación, formatos de destino
y distribuciones anfitrionas compatibles se enumeran abajo. Lo que quede fuera
de esta matriz puede funcionar, pero no forma parte del alcance de soporte
probado.

| Área | Compatible |
|---|---|
| Anfitrión | Linux x86_64 con Podman o Docker |
| Destinos | Arch/CachyOS `.pkg.tar.zst`, Debian/Ubuntu/Mint `.deb`, Fedora/RHEL y openSUSE `.rpm`, binario único |
| Versiones probadas | Debian 13, Ubuntu 24.04/26.04/26.10 (Linux Mint 22.x), Fedora 44/45, openSUSE Tumbleweed y Leap 16.x |
| Sistemas de compilación | CMake, Meson, Autotools, Cargo, Go, Python, Make, qmake |
| Búsqueda de dependencias | Paquetes de la distribución dentro del contenedor de destino, verificados tras la instalación |
| No compatible | Cadenas de herramientas embebidas/microcontroladores, apps móviles, apps web, complementos de IDE, módulos del kernel, compilaciones para otra arquitectura, SDK propietarios que no se puedan instalar en el contenedor, cumplimiento garantizado de las políticas de empaquetado de la distribución |

> **ⓘ Information**
>
> **« El código fuente público por sí solo no implica soporte para Linux. »**
>
> Pero: git2pkg admite proyectos que tienen Linux como objetivo oficial. Lo
> decisivo es la declaración de soporte del propio proyecto, no la disponibilidad
> de su código fuente.
>
> <details>
> <summary>Detalle: ¿Qué hay en la matriz de soporte?</summary>
>
> - ✓ **Proyectos oficiales con Linux como objetivo** (admitidos por git2pkg).
> - ✗ **Los proyectos exclusivos para Windows/macOS** y **los ports solo
>   comunitarios** quedan fuera de la matriz de soporte.
>
> </details>

`git2pkg` no sustituye al empaquetado de la distribución, AUR, Flatpak ni una
auditoría de seguridad. Compila lo que puede compilar de forma fiable, informa
claramente del resto y el paquete resultante debe probarse en la distribución
de destino.

## Por qué lo construí

Me encanta descubrir nuevas herramientas de código abierto en GitHub, GitLab y
otros sitios, pero no quería llenar mi sistema principal con decenas de
bibliotecas de compilación y cabeceras de desarrollo, ni depender a ciegas de
repositorios de terceros como AUR. Por eso construí `git2pkg`: la compilación se ejecuta en un contenedor temporal
desechable, el sistema anfitrión permanece completamente limpio y al final se
obtiene un paquete nativo (`.pkg.tar.zst`, `.deb`, `.rpm`) o un único binario,
utilizable desde una interfaz gráfica sencilla.

## Características

- Pegue la URL de un repositorio Git, elija el formato de destino y pulse
  **Iniciar compilación**.
- **Opciones de compilación antes de compilar:** git2pkg lee las características
  de Cargo y las opciones de CMake/Meson de los manifiestos del proyecto y las
  muestra en una ventana emergente. Los valores predeterminados permanecen
  seleccionados; solo se pasan a la compilación los valores que cambie. La
  acción Actualizar pone al día el clon en caché y conserva las elecciones de
  las opciones que aún existen.
- **Verificación previa:** `--preflight` en la CLI o **Comprobar requisitos** en
  la interfaz compara los mínimos declarados de CMake, Meson, Rust, Python y
  Node con la imagen destino. El código de salida 3 significa que un requisito
  declarado no se cumple.
- **Opciones de compilación explícitas:** `--define=CLAVE=VALOR` para
  CMake/Meson, `--feature=NOMBRE` para Cargo y `--without-frontend` para
  proyectos Python.
- **Integridad de la fuente (opcional):** el clon se actualiza con fallo
  cerrado, se comprueba con `git fsck` y un árbol de trabajo limpio, y el árbol
  de compilación debe coincidir con la confirmación verificada.
  `--require-signature` rechaza etiquetas y confirmaciones sin firma;
  `--isolated-source` compila desde un `git archive` sin `.git`, ganchos ni
  configuración local de Git. Ambas opciones también son casillas en la interfaz.
- **Tema automático**: detecta al inicio la preferencia clara/oscura del
  escritorio (mediante `dark-light`); si no se puede determinar, usa el tema
  claro. Un botón **Automático / Claro / Oscuro** arriba a la derecha lo anula.
- **Idioma automático**: alemán (`de*`), turco (`tr*`), español (`es*`) o
  francés (`fr*`) según `LC_ALL`, `LC_MESSAGES` o `LANG`; inglés en cualquier
  otro caso. Un desplegable **EN / DE / TR / ES / FR** permite cambiarlo.
- **Fuentes Noto Sans / Noto Sans Mono integradas**: muestran correctamente los
  caracteres turcos (İ, ı, ğ, Ğ, ş, Ş) y todos los acentos españoles y franceses.
- Detección automática del sistema desde `/etc/os-release` (Arch/CachyOS,
  Ubuntu/Debian, Fedora, openSUSE) con comandos de instalación adecuados
  (`pacman -U`, `apt install`, `dnf install`, `zypper install`).
- Detección automática del sistema de compilación (`Cargo.toml`, `CMakeLists.txt`,
  `meson.build`, Autotools (`configure.ac`), qmake (`.pro`), `go.mod`,
  `pyproject.toml`, `Makefile`).
- Los scripts de compilación del repositorio se eligen según la distribución
  de destino; los de otras distribuciones u otros sistemas operativos se ignoran.
- Registro de compilación en vivo y desplazable, con botón de copia.
- Al reintentar con otra estrategia se reutiliza el espacio de trabajo existente
  (sin un segundo clon) y se guarda automáticamente el registro fallido anterior.
- Resolución de dependencias: la salida del compilador se analiza en busca de
  cabeceras, paquetes pkg-config, módulos CMake, herramientas y bibliotecas de
  enlace faltantes; el paquete
  correspondiente se instala **dentro del contenedor desechable** y se verifica
  (la cabecera, el módulo o la biblioteca debe existir realmente) antes de
  reintentar la compilación (máx. 5 intentos). Solo se memorizan las
  coincidencias verificadas.
- Diagnóstico de fallos: las compilaciones se clasifican (dependencia ausente,
  desajuste de versión/ABI, código empaquetado, error del compilador, error de
  empaquetado). Los conflictos fatales de ABI o de finders incluidos detienen
  la compilación de inmediato con un diagnóstico claro de versión/ABI en lugar
  de probar paquetes al azar.
- Paquetes nativos: `.pkg.tar.zst` (Arch; generado directamente, `PKGBUILD` del
  repositorio mediante `makepkg` si existe), `.deb` (Debian/Ubuntu), `.rpm`
  (Fedora/openSUSE). Los proyectos que incluyen su propio `debian/` o `*.spec`
  se empaquetan con `dpkg-buildpackage`/`rpmbuild` usando esa receta. La
  versión objetivo puede elegirse (`--target=debian:13`,
  `--target=ubuntu:24.04`, `--target=fedora:45`); la interfaz ofrece la misma
  opción como «Versión objetivo». El campo es editable: los ajustes nombran la
  imagen oficial y las derivadas que sirve (Mint, Pop!_OS, CachyOS, Manjaro,
  AlmaLinux, Rocky, Slowroll), y se puede escribir cualquier etiqueta válida.
  Los nombres de los paquetes incluyen la imagen destino, por ejemplo
  `nombre_1.0_amd64-ubuntu-24.04.deb`, de modo que distintas versiones no se
  sobrescriben entre sí.
- Imágenes de compilación opcionales (`packaging/builders/build.sh`) aportan la
  cadena de herramientas completa de cada distribución y aceleran varias veces
  las compilaciones repetidas; sin ellas todo funciona como antes.
- **Carpeta de salida**: los resultados van a `~/Downloads/git2pkg` por defecto.
  Cámbiela en la GUI con el selector nativo (`rfd`) o escribiendo una ruta.
- Acciones de resultado: abrir la carpeta de salida, guardar la receta de
  compilación y ver el comando exacto de instalación antes de ejecutarlo. La
  instalación desde la interfaz actualiza primero el índice de paquetes
  (`pacman -Sy`, `apt-get update`, `dnf --refresh`, `zypper refresh`) para que
  los espejos obsoletos no bloqueen la descarga de dependencias; un error de
  espejo restante se informa con una pista.
- Modo headless opcional: `git2pkg --cli <url> [opciones]`. La interfaz compila
  siempre la rama predeterminada del repositorio; `--ref` solo está disponible
  en la CLI headless. `--release` elimina el sufijo de instantánea de Git de la
  versión del paquete (`2.2.4.g14e6df0` pasa a `2.2.4`); también se quita un
  marcador de desarrollo final como `devel` (`2.1.5devel` pasa a `2.1.5`). La
  interfaz ofrece el mismo ajuste como casilla «Versión del paquete sin hash de
  Git».
- Opciones de compilación explícitas en la CLI: `--define=CLAVE=VALOR`
  (repetible) para CMake/Meson, `--feature=NOMBRE` (repetible) para Cargo y
  `--without-frontend` para proyectos Python. `--require-signature` exige una
  firma de Git válida; `--isolated-source` compila desde un `git archive` sin
  `.git`. `--preflight` comprueba las
  versiones mínimas declaradas y termina con 0 (se cumplen), 3 (un requisito
  no se cumple) o 2 (falló la verificación previa).
- Proyectos de varias pistas: el escáner registra el sistema de compilación principal y las pistas
  secundarias encontradas (`[profile] primary=python, side_tracks=[web-frontend:pnpm]`). Un frontend web
  en `src-ui/` o `frontend/` se compila con npm, pnpm o yarn, y sus archivos compilados se incluyen en el
  paquete (`<paquete-python>/static/frontend/` o `usr/share/<paquete>/frontend/`).
  Se prefiere la compilación de producción, se eliminan los mapas de código y
  solo el paquete principal de la aplicación web recibe los archivos.
- La interfaz siempre arranca con el objetivo detectado del equipo; una versión
  o formato de una sesión anterior no se restaura. Una `cargo build` fallida
  cuyo error nombra `--features …` se reintenta una vez con esas banderas.
- Cómo funciona git2pkg paso a paso: [`docs/how-it-works.es.md`](docs/how-it-works.es.md).
- Política de seguridad y cómo informar de una vulnerabilidad: [`SECURITY.es.md`](SECURITY.es.md).
- El soporte del mantenedor está disponible en alemán, turco e inglés; la documentación también está traducida al alemán, turco, español y francés, pero el soporte en otros idiomas puede ser limitado.
- Restablece las asignaciones aprendidas con `git2pkg --reset-learning` (la caché del repositorio Git se conserva).
- Consulta las asignaciones de dependencias aprendidas con `git2pkg --explain-learning`.
- Incluye los archivos `.desktop`, iconos, páginas man y archivos estandarizados de `packaging/` del proyecto (udev, polkit, systemd, sysusers, modprobe); las unidades systemd sin ruta `Exec` se omiten.

## Requisitos

- Rust 1.89+ (para compilar desde el código fuente)
- Podman (preferido) o Docker
- Una sesión gráfica (Wayland o X11) para la GUI

## Compilación desde el código fuente

```sh
# una vez: cadena de Rust actual (la de la distribución suele ser antigua)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

git clone https://github.com/hyalcin70/git2pkg.git
cd git2pkg
rustup default stable
cargo build --release
```

`git2pkg` requiere Rust 1.89 o posterior. Linux Mint 22.3 (Ubuntu 24.04)
incluye 1.75 y Debian 13 incluye 1.85; `rustup default stable` proporciona una
cadena de herramientas suficientemente nueva.

Ejecute la GUI con `cargo run --release`, o la CLI con
`cargo run --release -- --cli https://github.com/user/repo`.

## Instalación de escritorio

Desde la raíz del repositorio, ejecute `./install.sh`. El script compila el
binario de release y pregunta **dónde** colocarlo: la carpeta del proyecto
(predeterminado), `~/Applications`, el escritorio o una ruta personalizada.
Después ofrece crear una entrada en el menú de aplicaciones. `./uninstall.sh`
elimina el binario y la entrada leyendo la ruta del archivo `.desktop`. La
entrada del usuario se llama `git2pkg (compilación local)`: si git2pkg ya está
instalado desde un paquete, su entrada sigue siendo la válida y no se crea una
segunda, de modo que el lanzador siempre abre la versión instalada.

## Paquetes nativos

Compile `git2pkg` como paquete del sistema para su distribución. Todas las
recetas compilan el checkout actual y requieren Rust 1.89 o superior.

### Arch / CachyOS

```sh
cd packaging
makepkg -sc      # compila el paquete y elimina src/ y pkg/
# makepkg -sic   # igual, pero instalándolo
```

### Debian / Ubuntu

```sh
sudo apt install debhelper dpkg-dev build-essential cargo rustc pkg-config \
  libxkbcommon-dev libwayland-dev libxcb1-dev libxrandr-dev libxi-dev \
  libxcursor-dev libx11-dev libgl1-mesa-dev libatk1.0-dev libgtk-3-dev \
  libasound2-dev
dpkg-buildpackage -us -uc -b
sudo apt install ../git2pkg_*.deb
```

Si el Rust de la distribución es anterior a 1.89, instale primero la cadena
estable actual con `rustup`.

### Fedora / RHEL

```sh
sudo dnf install rpm-build rpmdevtools cargo rust pkgconf-pkg-config dnf-plugins-core
sudo dnf builddep packaging/git2pkg.spec
./packaging/build-rpm.sh
sudo dnf install ~/rpmbuild/RPMS/*/git2pkg-*.rpm
```

### openSUSE

```sh
sudo zypper install rpm-build cargo rust pkgconf-pkg-config \
  libxkbcommon-devel wayland-devel libxcb-devel libXrandr-devel \
  libXi-devel libXcursor-devel Mesa-libGL-devel atk-devel gtk3-devel alsa-devel
./packaging/build-rpm.sh
sudo zypper install ~/rpmbuild/RPMS/*/git2pkg-*.rpm
```

## Estructura del proyecto

```
src/
  main.rs            punto de entrada, GUI frente a CLI
  cli.rs             modo headless
  core/              lógica pura, sin código de UI
    distro.rs        análisis de /etc/os-release
    detector.rs      detección del sistema de compilación
    resolver.rs      análisis regex de errores + comandos de búsqueda
    container.rs     orquestación de contenedores y empaquetado
    packaging/       backends de empaquetado Arch/Debian/RPM
  gui/
    app.rs           aplicación eframe/egui
    fonts.rs         fuentes Noto integradas
    i18n.rs          textos EN/DE/TR/ES/FR y detección de idioma/tema
    settings.rs      ajustes de la GUI (carpeta de salida, tema)
assets/              fuentes, icono, base de conocimiento de dependencias
scripts/             corpus de pruebas manual (URLs como argumentos)
packaging/           PKGBUILD de Arch, spec/script RPM y archivo .desktop
debian/              empaquetado Debian/Ubuntu (dpkg-buildpackage)
.github/workflows/   flujos de CI y release por etiquetas
.gitlab-ci.yml       compilación y empaquetado en GitLab CI
```

## CI / Releases

Al subir una etiqueta `v*` se ejecuta `.github/workflows/release.yml`. El job
compila el binario Linux `x86_64` en `ubuntu-24.04`, genera
`git2pkg-linux-x86_64.tar.gz` y su `.sha256`, y adjunta ambos al release de
GitHub. Las etiquetas alpha son instantáneas internas y se omiten; las
etiquetas beta, release candidate y estables se publican (beta/RC como
pre-releases). `.gitlab-ci.yml` genera el mismo tarball en GitLab y lo publica
como artefacto del trabajo.

## Contribuciones y traducciones

Se agradecen las contribuciones. Consulte [CONTRIBUTING.md](CONTRIBUTING.md)
para el flujo de pull requests, `cargo fmt` / `cargo clippy` y cómo añadir
nuevos sistemas de compilación.

### Añadir un idioma

Todas las cadenas visibles están en `src/gui/i18n.rs`:

1. Añada una variante a `Language` e inclúyala en `Language::ALL`; esa lista
   controla el desplegable de la barra de herramientas.
2. Amplíe `Language::detect()` con el prefijo de locale (`de`, `tr`, `es`, `fr`,
   ...) y su código y etiqueta.
3. Añada la traducción a **todas** las llamadas `Texts::get(...)`. El orden es
   siempre `EN, DE, TR, ES, FR, <nuevo idioma>`.
4. Verifique que las fuentes de `assets/` contengan los caracteres del nuevo
   idioma.
5. Ejecute `cargo fmt`, `cargo clippy` y `cargo test` antes del PR.

### Informar de un error de compilación

Pulse **Guardar registro** en la GUI para escribir
`git2pkg-build-<repositorio>-<intento>.log` en la carpeta que elija. Una
compilación CLI fallida deja `git2pkg-build-<repositorio>-1.log` en el espacio
de trabajo bajo `~/.cache/git2pkg/builds/`. Abra un issue con la plantilla
**Build failure** y pegue el registro **completo**, la URL del repositorio, la
**versión de destino** (por ejemplo `debian:13` o `fedora:45`), su
distribución anfitriona y si usa Podman o Docker. Indique brevemente qué es el proyecto y que es una aplicación nativa
de Linux: las aplicaciones web y Electron quedan fuera del alcance admitido.
Una captura de solo la última línea suele ser insuficiente para identificar
una dependencia que falta.

## Apoyo

El apoyo es totalmente voluntario. Si `git2pkg` le ahorra tiempo, dé una estrella
al repositorio, compártalo, informe de un error con el registro guardado o
contribuya con una traducción. No hay telemetría ni obligación: la herramienta
funciona exactamente igual con o sin todo ello.

> [!IMPORTANT]
> **Alcance del proyecto y desarrollo individual:** `git2pkg` es un proyecto independiente desarrollado en mi tiempo libre por una sola persona. No hay promesa de soporte ni tiempo de respuesta garantizado. A partir de la fase Beta, el soporte (según disponibilidad) se centrará estrictamente en las principales familias de distribuciones compatibles (**Arch / CachyOS**, **Debian / Ubuntu / Linux Mint**, **Fedora / Red Hat** y **openSUSE**). Otras distribuciones pueden funcionar, pero quedan fuera de la matriz de soporte probada.

## Créditos y transparencia

Tuve la idea de este proyecto, dirigí su rumbo, realicé las pruebas y analicé los errores, mientras que casi todo el código fuente fue escrito con la ayuda de herramientas de IA. Quiero decirlo de forma abierta y honesta.

## Licencia

GPL-3.0-or-later: consulte [LICENSE](LICENSE). Las fuentes Noto Sans y Noto Sans
Mono incluidas en `assets/` están bajo la SIL Open Font License 1.1.

## Agradecimientos

<a href="https://opencode.ai"><img src="assets/badges/opencode-deepseek.svg" alt="OpenCode con DeepSeek V4.1 Flash 1017" height="28"></a>

`git2pkg` se escribió con la ayuda de la herramienta de IA [OpenCode](https://opencode.ai) y el modelo **DeepSeek V4.1 Flash 1017**. Se ejecutó en local en el ordenador del desarrollador y ayudó a escribir el código y las pruebas.

El programa terminado no contiene IA: `git2pkg` trabaja con reglas fijas y siempre da el mismo resultado para la misma entrada.
