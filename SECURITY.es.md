Idiomas: [English](SECURITY.md) · [Deutsch](SECURITY.de.md) · [Türkçe](SECURITY.tr.md) · **Español** · [Français](SECURITY.fr.md)

# Política de seguridad

`git2pkg` compila repositorios no confiables dentro de contenedores y genera
paquetes nativos. Los informes de seguridad se toman en serio, pero este es un
proyecto pequeño mantenido por sus autores: los plazos indicados son un objetivo
de buena fe, no una garantía comercial.

## Versiones compatibles

Se proporcionan correcciones de seguridad para la última versión publicada en la
página de [Releases](https://github.com/hyalcin70/git2pkg/releases), incluida la
serie beta actual. Las versiones alfa o beta anteriores no son compatibles;
comprueba si el problema sigue presente en la última versión antes de informar.

## Informar de una vulnerabilidad

**No abras un issue público para un problema de seguridad.**

Utiliza el informe privado de vulnerabilidades de GitHub:

1. Abre <https://github.com/hyalcin70/git2pkg/security/advisories/new>.
2. Describe el problema e incluye los datos que se indican abajo.
3. No adjuntes datos de terceros, credenciales ni información personal.

Los informes pueden escribirse en alemán, turco o inglés. Otros idiomas son
bienvenidos, pero pueden tardar más en procesarse.

Si el formulario privado no está disponible, abre un issue público mínimo
pidiendo un canal privado. No incluyas allí detalles de explotación, hosts
afectados ni código de prueba de concepto.

## Qué incluir

- la salida de `git2pkg --version`, la distribución anfitriona y su versión,
- el motor de contenedores (Podman o Docker) y su versión,
- el formato y la imagen de destino (por ejemplo `arch`, `debian:13`, `fedora:45`),
- una reproducción mínima: URL del repositorio o un pequeño repositorio sintético,
  la línea de comandos y el paso que falla,
- el comportamiento observado y el esperado,
- el impacto: ejecución de código, salto de ruta, escalada de privilegios,
  exposición de datos, denegación de servicio, integridad del paquete, etc.,
- las líneas de registro relevantes sin secretos, tokens ni rutas personales.

## Qué puedes esperar

- Un acuse de recibo en unos siete días.
- Una evaluación y los siguientes pasos después de reproducir el informe.
- Una corrección en la próxima versión adecuada; el calendario depende de la
  gravedad y la complejidad.
- Divulgación coordinada: el aviso se publica después de una corrección o de un
  plazo acordado.
- Mención en el aviso si así lo deseas.
- No se ofrece recompensa por errores.

## Alcance

Están en alcance las vulnerabilidades de `git2pkg`, por ejemplo:

- inyección de comandos a través de URL de repositorio, refs, nombres de paquetes,
  salida de compilación o scripts de shell generados,
- salto de ruta o manejo inseguro de enlaces simbólicos en espacios de trabajo,
  cachés, árboles de staging, archivos de registro o contenido de paquetes,
- archivos temporales o permisos inseguros,
- lagunas de validación en el almacén de aprendizaje, reglas exportadas o archivos
  importados,
- invocación de contenedores y montajes que expongan datos del anfitrión,
- filtración de archivos del anfitrión, credenciales o variables de entorno en
  registros o paquetes.

Fuera de alcance:

- vulnerabilidades del proyecto que se compila — infórmalas upstream,
- vulnerabilidades de Podman, Docker, el kernel o los paquetes de la distribución,
- problemas que requieran un anfitrión ya comprometido o acceso root,
- endurecimiento ausente que no cruce una frontera de confianza.

## Integridad de la fuente

La caché del repositorio se actualiza con fallo cerrado: un `fetch`, reset o
clean fallido detiene la compilación, `git fsck` y un `git status` limpio deben
pasar, y el árbol de compilación debe coincidir con la confirmación verificada.
Una referencia solicitada se compara con la confirmación descargada para ella, y
un identificador de confirmación completo debe coincidir carácter por carácter.
También se endurece Git en el host: los ganchos y un `core.fsmonitor`
controlado por el repositorio se desactivan
(`-c core.hooksPath=/dev/null -c core.fsmonitor=false`), y las claves de
configuración local que podrían ejecutar un comando (`core.sshCommand`,
`credential.helper`, `filter.*`, `submodule.*.update`, includes) se eliminan
antes de actualizar la caché.

Endurecimiento opcional:

- `--require-signature` (interfaz: «Exigir una etiqueta o confirmación
  firmada») rechaza la compilación salvo que `git verify-tag`/`git verify-commit`
  acepte la fuente con una clave de su llavero GPG.
- `--isolated-source` (interfaz: «Compilar desde un árbol de fuentes aislado»)
  extrae la confirmación verificada con `git archive`, de modo que el árbol de
  compilación no contiene `.git`, ganchos ni configuración local de Git. Los
  proyectos que llaman a `git describe` durante la compilación necesitan el modo
  normal.

Estas comprobaciones demuestran qué descargó git2pkg para la URL indicada. No
hacen fiable un origen comprometido ni sustituyen la firma del paquete
resultante.

## Importante: los scripts de compilación no son de confianza

`git2pkg` ejecuta los scripts de compilación del proyecto dentro de un contenedor.
El contenedor reduce el riesgo, pero no es una frontera de seguridad completa.
Usa Podman sin root cuando sea posible, compila solo repositorios en los que
confíes y no añadas montajes del anfitrión más allá de los que crea `git2pkg`.

## Puerto seguro

Se agradece la investigación de seguridad de buena fe. No accedas a datos que no
sean tuyos, no interrumpas servicios de terceros y no pruebes contra
infraestructura que no poseas o para la que no tengas permiso.
