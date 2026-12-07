Idiomas: [English](how-it-works.md) · [Deutsch](how-it-works.de.md) · [Türkçe](how-it-works.tr.md) · **Español** · [Français](how-it-works.fr.md)

# Cómo funciona git2pkg

`git2pkg` crea un paquete nativo de Linux (`.pkg.tar.zst`, `.deb`, `.rpm`) o un
único programa a partir de un repositorio Git público. Toda la compilación se
ejecuta en un contenedor desechable, por lo que el sistema anfitrión no necesita
ni compilador ni bibliotecas de compilación. Todas las decisiones siguen reglas
fijas: detección de archivos, expresiones regulares sobre la salida del
compilador y el gestor de paquetes del contenedor. No hay IA, ni llamadas a
LLM, ni servicios externos.

Se admiten proyectos nativos de escritorio y de línea de comandos con CMake,
Meson, Autotools, Cargo, Go, Python, Make o qmake. Las cadenas de herramientas
para sistemas embebidos/microcontroladores, los plugins de IDE, las aplicaciones
móviles y las aplicaciones web quedan fuera del alcance. Un repositorio público
no implica por sí solo soporte de Linux: decide la declaración oficial del
proyecto.

## La compilación paso a paso

1. **Obtener el código.** El repositorio se clona en una caché duradera
   (`~/.cache/git2pkg/repos/repo-<hash>`) y se actualiza allí. La actualización
   falla cerrada: un fetch, reset o clean fallido detiene la compilación; se
   exigen `git fsck` y un `git status` limpio, y el árbol de trabajo debe
   coincidir con la confirmación verificada. Una referencia solicitada se
   compara con la confirmación descargada para ella. Con `--require-signature`,
   Git debe verificar la etiqueta o la confirmación con una clave de su llavero
   GPG. Con `--isolated-source`, la confirmación verificada se extrae con
   `git archive`, de modo que el árbol no contiene `.git`, ganchos ni
   configuración local de Git. La versión del paquete se resuelve desde la caché
   verificada antes de la extracción, de modo que una compilación aislada
   conserva la versión derivada de la etiqueta. Los proyectos que llaman a
   `git describe` durante la compilación necesitan el modo normal. La
   compilación trabaja sobre una copia independiente en `builds/build-<id>/src`.
2. **Tomar un perfil.** Un escáner registra la pista principal (sistema de
   compilación) y las pistas secundarias: un frontend web en `src-ui/` o
   `frontend/`, un generador de documentación, unidades systemd o
   autocompletados de shell. El resultado se escribe en el registro:
   `[profile] primary=python, side_tracks=[web-frontend:pnpm]`.
3. **Iniciar el contenedor.** Podman (preferido) o Docker ejecuta una imagen de
   la distribución destino, por ejemplo `debian:13`, `fedora:45` u
   `opensuse/tumbleweed`. La imagen se descarta al terminar.
4. **Preparar.** Se copia el proyecto, se instalan las herramientas del sistema
   de compilación y se instalan previamente los paquetes ya aprendidos.
5. **Compilar.** El paso generado configura y compila. Si falla, comienza la
   autocuración.
6. **Preparar el staging.** Las reglas de instalación del proyecto escriben en un
   directorio de staging; si no existen, los programas y bibliotecas compilados
   se colocan de forma genérica.
7. **Empaquetar.** El staging se convierte en el formato destino, con metadatos
   y dependencias de ejecución.
8. **Verificar.** Se comprueban el contenido y la capacidad de arranque: un
   paquete con entrada de escritorio debe contener el programa que esa entrada
   nombra.
9. **Limpiar.** La copia de trabajo y la caché de compilación desaparecen; la
   caché de código fuente se conserva salvo que se borre explícitamente.

## Pista principal y pistas secundarias

`git2pkg` no se detiene en el primer sistema de compilación que encuentra.
Registra una pista principal y todas las secundarias:

- **web-frontend**: `src-ui/` o `frontend/` con `package.json`; el gestor de
  paquetes proviene de `pnpm-lock.yaml`, `yarn.lock` o del campo
  `packageManager`.
- **docs**: Sphinx (`docs/conf.py`), MkDocs (`mkdocs.yml`) o Docusaurus.
- **systemd-units** y **shell-completions** de los directorios estándar
  `packaging/`.

Las recetas aprendidas se guardan bajo la clave combinada (por ejemplo
`tracks:python+web-frontend:pnpm:arch`) y además bajo la pista principal simple.
Un proyecto nuevo con la misma composición hereda la experiencia directamente;
un proyecto con otras pistas secundarias recurre a la principal.

## Opciones de compilación y verificación previa

Después de enviar la URL, la interfaz lee los manifiestos del proyecto y abre
una ventana de opciones de compilación antes de que empiece la compilación:

- **Características de Cargo** de `[features]` en `Cargo.toml`.
- **Opciones de CMake** de `option(...)` en `CMakeLists.txt`.
- **Opciones de Meson** de `meson.options` o `meson_options.txt` (opciones
  booleanas, de lista y de texto).

Los valores predeterminados del proyecto permanecen seleccionados. Solo se
transmiten los valores que difieren del predeterminado: Cargo recibe
`--features` (y `--no-default-features` cuando se desmarca una característica
predeterminada), CMake y Meson reciben `-DCLAVE=VALOR`. Los proyectos solo de
Cargo muestran únicamente sus casillas de características. Los proyectos Python
con `src-ui/package.json` o `frontend/package.json` reciben un interruptor
directo «Omitir el frontend de Python». El respaldo manual de CMake/Meson está
oculto tras un enlace y solo aparece cuando el proyecto puede consumir
definiciones `-D`.

La ventana se abre desde el clon en caché. **Actualizar** pone al día el clon
solo cuando se solicita, vuelve a leer los manifiestos y conserva las
elecciones de las opciones que aún existen. La imagen destino nunca se cambia y
no se mezcla ningún repositorio adicional.

La **verificación previa** (`--preflight`, o «Comprobar requisitos» en la
interfaz) lee las versiones mínimas declaradas en CMake, Meson, Cargo,
`pyproject.toml` y el `package.json` de un frontend, y después sondea el
contenedor destino. Informa de cada requisito con su archivo de origen y
termina con:

```text
0  se cumplen todos los requisitos declarados
3  un requisito declarado no se cumple
2  falló la propia verificación previa
```

El informe es orientativo. Una cadena de herramientas Rust demasiado antigua
puede curarse igualmente mediante Rustup durante la compilación; la verificación
previa informa de la cadena de herramientas base de la imagen destino, no del
estado posterior a la curación.

## Resolución de dependencias

Las cabeceras, módulos pkg-config, módulos CMake, herramientas y bibliotecas de
enlace que faltan se leen de la salida del compilador. `git2pkg` busca el paquete
de distribución adecuado dentro del contenedor, lo instala y comprueba que el
artefacto faltante exista realmente:

- Un paquete solo se aprende cuando proporciona de verdad el artefacto (cabecera,
  módulo, programa, biblioteca, configuración de CMake).
- Un paquete que solo arrastra al proveedor no cuenta como solución; se
  determina el propietario real.
- Los candidatos inexistentes o que fallan siempre se guardan en la caché
  negativa y se bloquean tras dos intentos.
- Las dependencias de Python (`[project].dependencies`) se asignan a paquetes de
  distribución mediante una tabla y una convención de nombres; antes de escribir
  los metadatos se pregunta a los repositorios configurados si los ofrecen. Las
  entradas no disponibles se eliminan y se registran, nunca se escriben como
  dependencia dura.

Los proyectos Python se compilan una vez como wheel y se instala ese wheel, sin
una segunda compilación del código fuente. Un frontend web se compila antes con
npm, pnpm o yarn en modo producción, se descartan los mapas de código y los
archivos se colocan en el paquete principal de la aplicación web de Python bajo
`static/frontend/` (o `usr/share/<paquete>/frontend/`). Un `conftest.py` de nivel
superior en el directorio del paquete se elimina para que dos paquetes no
colisionen.

## Autocuración

Cuando una compilación falla con un error que ningún paquete puede resolver,
`git2pkg` prueba hipótesis genéricas, solo dentro del contenedor y nunca por
adivinación:

- **Reglas declarativas** de `assets/healing_rules.json`: indicadores C
  heredados (`-std=gnu17 -fcommon` y diagnósticos suavizados), indicadores C++
  heredados, `autoreconf -fi`, la política mínima de CMake o un solo trabajo en
  carreras de paralelismo.
- **Conocimiento de estructura**: combinaciones verificadas de paquetes e
  indicadores por firma técnica (familia, sistema de compilación, rasgos,
  módulos), reutilizadas por proyectos con la misma estructura.
- **Recetas**: una estrategia exitosa con su lista de paquetes, exacta para el
  repositorio y genérica para firma y composición de pistas.
- **Características de Cargo**: cuando el propio mensaje de error nombra
  `cargo build --features sqlite` (o `--all-features`), la compilación se
  reintenta una vez con exactamente esos indicadores y se guardan en la receta.
  Un `cargo build --release` normal no cambia.
- **Cargo obsoleto**: un Cargo de la distribución demasiado antiguo para
  `edition2024` se trata como un problema de cadena de herramientas y se
  reintenta con Rust estable actual mediante Rustup. Los proyectos Cargo
  instalan `cargo`/`rustc` por adelantado.
- **Metadatos de SUSE obsoletos**: la preparación base actualiza los metadatos
  de zypper y solicita la capacidad `pkg-config`, que Leap 15.6 y las versiones
  más recientes ofrecen.

Una hipótesis que supera el error se abstrae (rutas, números y nombres entre
comillas se convierten en marcadores) y se guarda como regla verificada. Un
proyecto posterior con la misma clase de error la usa de inmediato.

### Esquemas y migración

Las recetas llevan una `recipe_schema_version`; todo el estado de aprendizaje
lleva una `schema_version`. Cuando `git2pkg` se actualiza y la versión cambia, la
carga migra el estado automáticamente:

```text
[learn] migrated learned state to schema v8 (kept 3 verified rules,
cleared stale recipes/failures)
```

Se conservan las reglas verificadas de herramienta a paquete y las reglas de
curación verificadas. Se descartan las recetas de compilación, los marcadores
guardados de «estrategia fallida», la caché negativa y las entradas no
verificadas u obviamente inválidas. No hace falta un reinicio manual tras una
actualización.

## Empaquetado

- **Arch/CachyOS**: `.pkg.tar.zst`, ensamblado directamente desde
  `.PKGINFO`/`.MTREE`; un `PKGBUILD` existente se usa con `makepkg`.
- **Debian/Ubuntu/Mint**: `.deb` con `dpkg-deb`, dependencias con
  `dpkg-shlibdeps`; un `debian/` propio del proyecto se usa con
  `dpkg-buildpackage`.
- **Fedora/RHEL y openSUSE**: `.rpm` con `rpmbuild`; se prefiere un `*.spec`
  propio del proyecto.
- **Independiente**: el programa compilado como un único archivo.

Los nombres de los paquetes incluyen la imagen destino, por ejemplo
`nombre_1.0_amd64-ubuntu-24.04.deb`,
`nombre-1.0-1.x86_64-fedora-45.rpm` o
`nombre-1.0-1-x86_64-opensuse-leap-16.1.pkg.tar.zst`, de modo que los
artefactos de distintas versiones no se sobrescriben entre sí.

Los metadatos (nombre, versión, descripción, licencia, URL) provienen de los
manifiestos del proyecto o de las etiquetas Git. Si `HEAD` no está exactamente en
una etiqueta, la versión recibe un sufijo de instantánea (`.r<cuenta>.g<hash>`).
La opción «Versión del paquete sin hash de Git» (CLI: `--release`, interfaz:
casilla, activada por defecto) elimina ese sufijo y un marcador de desarrollo
final.

Las dependencias de ejecución se determinan, no se adivinan: bibliotecas
enlazadas directamente, el tema de iconos para iconos `hicolor`, el intérprete
de Python para paquetes Python y bibliotecas cargadas con `dlopen` (solo como
recomendación). Los paquetes Python se comprueban contra los repositorios antes
de escribir los metadatos.

## Aprender y compartir

El estado de aprendizaje vive en `~/.config/git2pkg/learned_mappings.json` y
contiene reglas de dependencias verificadas, reglas de curación, bloques de
estructura, recetas y la caché negativa. Crece con cada ejecución y está
protegido frente a escritores concurrentes (interfaz y CLI); un archivo dañado
se conserva en lugar de sobrescribirse.

Las reglas genéricas se pueden compartir desde la interfaz o la CLI:

```bash
git2pkg --export-learning rules.json
git2pkg --import-learning rules.json
```

La exportación contiene solo conocimiento genérico —tabla de paquetes, reglas
de curación verificadas, bloques de estructura— sin hashes de repositorio, URL
ni rutas. La importación valida cada entrada y rechaza URL, sintaxis de shell y
comandos desconocidos.

## Cachés y ubicaciones

- `~/.cache/git2pkg/repos/repo-<hash>`: clones de código fuente duraderos,
  actualizados en cada ejecución y limpiados tras 14 días sin uso o por encima
  de 2 GB / 20 entradas.
- `~/.cache/git2pkg/builds/build-<id>`: copias de trabajo temporales; los
  directorios huérfanos de más de 24 horas se eliminan.
- `~/.config/git2pkg/learned_mappings.json`: el estado de aprendizaje, nunca
  tocado por la limpieza de caché.
- Salida: `~/Downloads/git2pkg` por defecto, configurable.

Tras una compilación correcta, la interfaz pregunta si se debe conservar o
eliminar la caché de código fuente de ese repositorio; se muestra el tamaño.

## La interfaz gráfica

- **Barra superior**: motor (Auto/Podman/Docker), idioma (EN/DE/TR/ES/FR), tema y
  un diálogo de información.
- **Formulario**: URL del repositorio, formato destino, versión destino (texto
  libre con ajustes para Debian, Ubuntu, Fedora, AlmaLinux/Rocky, openSUSE
  Leap/Tumbleweed y Arch), carpeta de salida, la opción «Versión del paquete sin
  hash de Git». La barra superior tiene un menú «Herramientas» con el número
  de reglas aprendidas y exportar, importar y restablecer. **Comprobar requisitos** ejecuta la verificación
  previa.
  **Iniciar compilación** abre la ventana de opciones de compilación antes de
  compilar.
- **Vista de compilación**: registro en vivo con líneas coloreadas, pasos y
  rondas.
- **Diálogo de éxito**: instalar el paquete (con actualización automática del
  índice y un aviso legible ante problemas de espejo), abrir la carpeta de
  salida o solo cerrar.
- **Diálogo de error**: probar la siguiente estrategia o eliminar directamente
  la caché del repositorio.
- **Inicio**: el formato y la versión destino son estado de sesión; la ventana
  siempre se abre con la distribución del equipo detectada.

## Línea de comandos

```text
git2pkg --cli <URL> [--format=package|binary] [--target=auto|arch|debian|
        fedora|opensuse] [--target=<familia>:<etiqueta>] [--ref=<tag|branch|
        commit>] [--release] [--define=CLAVE=VALOR] [--feature=NOMBRE]
        [--without-frontend] [--require-signature] [--isolated-source]
        [--preflight]
git2pkg --explain-learning
git2pkg --reset-learning
git2pkg --export-learning <archivo.json>
git2pkg --import-learning <archivo.json>
```

El modo sin interfaz escribe la ejecución completa en un registro
(`git2pkg-build-<repo>-<n>.log`) y termina con un código de salida. Los registros
de compilación son deliberadamente en inglés, para que un informe de error sea
legible con independencia del idioma del escritorio.

## Determinismo, límites y privacidad

- Sin IA, sin llamadas a LLM, sin API externas. Misma entrada, mismas reglas.
- Acceso a la red solo donde la compilación lo necesita: el clon de Git, los
  repositorios de la distribución dentro del contenedor y —solo para paquetes
  marcados explícitamente como `vendor`— PyPI.
- El contenedor es desechable; el sistema anfitrión no se modifica.
- Límites: sin proyectos embebidos, móviles, de IDE o de aplicaciones web, sin
  compilaciones entre arquitecturas. Lo que queda fuera de la matriz de soporte
  puede funcionar, pero no forma parte del alcance probado.

## En resumen

`git2pkg` toma un repositorio Git, detecta su forma de compilación y sus pistas
secundarias, lo compila de forma aislada para la distribución destino, resuelve
las dependencias que faltan con pruebas, cura los errores típicos con reglas
probadas y entrega un paquete instalable. Lo que aprende permanece local, es
rastreable y se puede compartir.
